//! Response bodies: a small whole buffer, or a stream that is never collected (R24).

use std::fmt;
use std::fs::File;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use cachedaddy_api::{ByteStream, Stream};
use http_body::{Frame, SizeHint};

use crate::file::FileStream;
use crate::handler::Note;

/// A response body. [`Body::stream`] passes chunks through as they arrive; nothing here buffers a
/// stream.
pub struct Body {
    kind: Kind,
    tap: Option<Box<dyn Tap>>,
    note: Note,
}

enum Kind {
    Full(Option<Bytes>),
    Stream {
        stream: Source,
        /// Whether the last poll of the stream was pending.
        paused: bool,
        /// An error the stream gave, held for the next poll.
        held: Option<io::Error>,
    },
}

/// Where a streamed body's bytes come from.
enum Source {
    /// Any stream: a fetch's spool, a coding, another store's object.
    Bytes(ByteStream),
    /// A span of a local file (a blob store's object), which a plain connection sends without
    /// reading it into memory (`sendfile`), and others read in large steps.
    File {
        file: FileStream,
        /// Kept until the body ends or is dropped: the pins that keep the file's object from
        /// eviction while it is sent.
        _guard: Box<dyn Send>,
    },
}

impl Source {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Bytes>>> {
        match self {
            Self::Bytes(stream) => Pin::new(stream).poll_next(cx),
            Self::File { file, .. } => Pin::new(file).poll_next(cx),
        }
    }
}

/// Watches a body as it is sent: the router's access log and request metrics.
pub(crate) trait Tap: Send {
    /// A chunk of `len` bytes went out.
    fn sent(&mut self, len: usize);
    /// The body ended: `complete` if every byte went out, not if it failed or the client left.
    fn finished(&mut self, complete: bool);
}

impl Body {
    /// No bytes.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_kind(Kind::Full(None))
    }

    /// A body held whole: an error message, a synthesised or rewritten document.
    #[must_use]
    pub fn full(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        Self::from_kind(Kind::Full((!bytes.is_empty()).then_some(bytes)))
    }

    /// A streamed body: each chunk is sent as it arrives. An error item aborts the response,
    /// after the head and every chunk before it went out.
    #[must_use]
    pub fn stream(stream: ByteStream) -> Self {
        Self::from_kind(Kind::Stream {
            stream: Source::Bytes(stream),
            paused: false,
            held: None,
        })
    }

    /// `len` bytes of `file` from `offset`, holding `guard` until the body ends or is dropped.
    /// The file must not change while it is sent. Like [`Body::stream`], a failed read aborts
    /// the response after its head.
    pub(crate) fn file(file: Arc<File>, offset: u64, len: u64, guard: Box<dyn Send>) -> Self {
        Self::from_kind(Kind::Stream {
            stream: Source::File {
                file: FileStream::new(file, offset, len),
                _guard: guard,
            },
            paused: false,
            held: None,
        })
    }

    /// The file and span a body would send next, if it is a file's and nothing of it has been
    /// read: `(file, offset, len)`. A caller that sends those bytes itself reports them with
    /// [`Body::sent_elsewhere`].
    pub(crate) fn file_span(&self) -> Option<(&Arc<File>, u64, u64)> {
        match &self.kind {
            Kind::Stream {
                stream: Source::File { file, .. },
                held: None,
                ..
            } => file.remaining(),
            _ => None,
        }
    }

    /// Says that `len` bytes of the body went out by another way than [`http_body::Body`]
    /// (`sendfile`), and that it ended there: `complete` if every byte went out.
    pub(crate) fn sent_elsewhere(mut self, len: u64, complete: bool) {
        if let Some(mut tap) = self.tap.take() {
            tap.sent(usize::try_from(len).unwrap_or(usize::MAX));
            tap.finished(complete);
        }
    }

    /// The bytes of a body held whole (empty for none); `None` for a stream.
    pub(crate) fn whole(&self) -> Option<Bytes> {
        match &self.kind {
            Kind::Full(bytes) => Some(bytes.clone().unwrap_or_default()),
            Kind::Stream { .. } => None,
        }
    }

    fn from_kind(kind: Kind) -> Self {
        Self {
            kind,
            tap: None,
            note: Note::default(),
        }
    }

    /// What the router and the handler said about the response.
    #[must_use]
    pub fn note(&self) -> &Note {
        &self.note
    }

    /// What the router and the handler say about the response, to add to.
    pub fn note_mut(&mut self) -> &mut Note {
        &mut self.note
    }

    /// Calls `tap` as the body is sent, and once when it ends or is dropped.
    pub(crate) fn tapped(mut self, tap: Box<dyn Tap>) -> Self {
        self.tap = Some(tap);
        self
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        if let Some(mut tap) = self.tap.take() {
            // A whole body that was handed over (or was empty) is complete even if hyper never
            // polled for its end; a stream dropped early is not.
            tap.finished(matches!(self.kind, Kind::Full(None)));
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::Full(bytes) => f
                .debug_tuple("Body::full")
                .field(&bytes.as_ref().map_or(0, Bytes::len))
                .finish(),
            Kind::Stream { .. } => f.write_str("Body::stream"),
        }
    }
}

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = &mut *self;
        let polled = match &mut this.kind {
            Kind::Full(bytes) => Poll::Ready(bytes.take().map(Ok)),
            Kind::Stream {
                stream,
                paused,
                held,
            } => {
                if let Some(error) = held.take() {
                    Poll::Ready(Some(Err(error)))
                } else {
                    let polled = stream.poll_next(cx);
                    match polled {
                        // hyper writes what it is given into a buffer and flushes it only once
                        // the body is pending, so an error in the same turn would close the
                        // connection with the head (and the chunks before) unsent: a small body
                        // that failed verification before its first read reached the client as
                        // a connection closed before any answer. An error is held for one turn,
                        // so it always aborts a body whose head went out.
                        Poll::Ready(Some(Err(error))) if !*paused => {
                            *paused = true;
                            *held = Some(error);
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        polled => {
                            *paused = polled.is_pending();
                            polled
                        }
                    }
                }
            }
        };
        let chunk = ready!(polled);
        match &chunk {
            Some(Ok(bytes)) => {
                if let Some(tap) = &mut this.tap {
                    tap.sent(bytes.len());
                }
            }
            Some(Err(_)) => {}
            None => {
                if let Some(mut tap) = this.tap.take() {
                    tap.finished(true);
                }
            }
        }
        Poll::Ready(chunk.map(|chunk| chunk.map(Frame::data)))
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.kind, Kind::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.kind {
            Kind::Full(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Kind::Stream {
                stream: Source::File { file, .. },
                held: None,
                ..
            } => SizeHint::with_exact(file.len()),
            Kind::Stream { .. } => SizeHint::default(),
        }
    }
}

/// A request's body as the services get it: hyper's, or none, for a request the core's own
/// HTTP/1 path parsed (it takes only requests without a body).
#[derive(Debug)]
pub(crate) enum RequestBody {
    Hyper(hyper::body::Incoming),
    Empty,
}

impl http_body::Body for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        match self.get_mut() {
            Self::Hyper(body) => Pin::new(body).poll_frame(cx),
            Self::Empty => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Hyper(body) => body.is_end_stream(),
            Self::Empty => true,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Hyper(body) => body.size_hint(),
            Self::Empty => SizeHint::with_exact(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use bytes::Bytes;
    use cachedaddy_api::{ByteStream, Stream};
    use http_body_util::{BodyExt, Empty};
    use hyper_util::rt::TokioIo;

    use super::Body;

    /// A stream of items all ready at once.
    struct Items(VecDeque<io::Result<Bytes>>);

    impl Stream for Items {
        type Item = io::Result<Bytes>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    /// A streamed body of these items, in order.
    fn items(items: Vec<io::Result<&'static str>>) -> Body {
        let items = items
            .into_iter()
            .map(|item| item.map(Bytes::from))
            .collect();
        Body::stream(ByteStream::new(Items(items)))
    }

    /// Serves `body`, declared `length` bytes long, on one HTTP/1.1 connection and asks for it:
    /// the status if the head arrived, and the body or why it failed.
    async fn served(body: Body, length: u64) -> (Option<u16>, Result<Bytes, String>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let body = Arc::new(Mutex::new(Some(body)));
        let service = hyper::service::service_fn(move |_| {
            let body = body.lock().unwrap().take().unwrap_or_else(Body::empty);
            async move {
                let mut response = http::Response::new(body);
                response
                    .headers_mut()
                    .insert(http::header::CONTENT_LENGTH, length.into());
                Ok::<_, Infallible>(response)
            }
        });
        tokio::spawn(
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server), service),
        );
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::get("/x")
            .header("host", "cache.test")
            .body(Empty::<Bytes>::new())
            .unwrap();
        match sender.send_request(request).await {
            Err(error) => (None, Err(error.to_string())),
            Ok(response) => {
                let status = response.status().as_u16();
                let body = response.into_body().collect().await;
                (
                    Some(status),
                    body.map(http_body_util::Collected::to_bytes)
                        .map_err(|e| e.to_string()),
                )
            }
        }
    }

    #[tokio::test]
    async fn a_stream_that_fails_sends_its_head_then_aborts() {
        // At its first read (a small body that failed verification before a reader got to it):
        // the head still goes out, then the body is aborted.
        let failed = || Err(io::Error::other("bad digest"));
        let (status, body) = served(items(vec![failed()]), 10).await;
        assert_eq!(status, Some(200), "the head arrived: {body:?}");
        assert!(body.is_err(), "an aborted body");
        // After some bytes: the same.
        let (status, body) = served(items(vec![Ok("012345678"), failed()]), 10).await;
        assert_eq!(status, Some(200), "the head arrived: {body:?}");
        assert!(body.is_err(), "an aborted body, not a complete one");

        let (status, body) = served(items(vec![Ok("0123456789")]), 10).await;
        assert_eq!(status, Some(200));
        assert_eq!(body.unwrap(), Bytes::from_static(b"0123456789"));
    }
}
