//! Response bodies: a small whole buffer, or a stream that is never collected (R24).

use std::fmt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use cachedaddy_api::{ByteStream, Stream};
use http_body::{Frame, SizeHint};

/// A response body. [`Body::stream`] passes chunks through as they arrive; nothing here buffers a
/// stream.
pub struct Body {
    kind: Kind,
    tap: Option<Box<dyn Tap>>,
}

enum Kind {
    Full(Option<Bytes>),
    Stream(ByteStream),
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

    /// A streamed body: each chunk is sent as it arrives. An error item aborts the response.
    #[must_use]
    pub fn stream(stream: ByteStream) -> Self {
        Self::from_kind(Kind::Stream(stream))
    }

    /// The bytes of a body held whole (empty for none); `None` for a stream.
    pub(crate) fn whole(&self) -> Option<Bytes> {
        match &self.kind {
            Kind::Full(bytes) => Some(bytes.clone().unwrap_or_default()),
            Kind::Stream(_) => None,
        }
    }

    fn from_kind(kind: Kind) -> Self {
        Self { kind, tap: None }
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
            Kind::Stream(_) => f.write_str("Body::stream"),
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
            Kind::Stream(stream) => Pin::new(stream).poll_next(cx),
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
            Kind::Stream(_) => SizeHint::default(),
        }
    }
}
