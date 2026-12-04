//! An answer's body: read whole, or streamed as an [`Upstream`] that counts its bytes and
//! records the call when it ends.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::Stream;
use http_body::Body as _;
use hyper::body::Incoming;
use opentelemetry::KeyValue;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, Sleep};

use super::{Answer, chain};
use crate::metrics::CacheMetrics;

impl Answer {
    /// The body as a stream of chunks: each must arrive within its upstream's `read_timeout`; received bytes
    /// are counted; the call's duration is recorded when it ends.
    pub(crate) fn into_stream(self, metrics: &CacheMetrics) -> Upstream {
        let read_timeout = self.read_timeout;
        // The cache, for the stats history: the fourth attribute (see `exchange`).
        let cache = self
            .attributes
            .get(3)
            .map_or_else(String::new, |kv| kv.value.as_str().into_owned());
        Upstream {
            cache,
            group: self.group,
            bytes: 0,
            counted: false,
            body: self.body,
            read_timeout,
            sleep: Box::pin(tokio::time::sleep(read_timeout)),
            metrics: metrics.clone(),
            attributes: self.attributes,
            started: self.started,
            recorded: self.recorded,
            done: false,
            limit: None,
            slot: self.slot,
        }
    }

    /// The whole body, refused past `limit` bytes.
    pub(crate) async fn read_whole(
        self,
        limit: usize,
        metrics: &CacheMetrics,
    ) -> io::Result<Bytes> {
        let mut stream = self.into_stream(metrics);
        let mut all = BytesMut::new();
        while let Some(chunk) = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
        {
            let chunk = chunk?;
            if all.len() + chunk.len() > limit {
                return Err(io::Error::other(format!(
                    "the answer is longer than {limit} bytes"
                )));
            }
            all.extend_from_slice(&chunk);
        }
        Ok(all.freeze())
    }
}

/// An upstream body as a stream of chunks.
pub(crate) struct Upstream {
    /// The cache the body is fetched for.
    cache: String,
    /// The stats group of the request whose fetch it is.
    group: Option<String>,
    /// The body's bytes so far.
    bytes: u64,
    /// The stats history has its bytes.
    counted: bool,
    body: Incoming,
    read_timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    metrics: CacheMetrics,
    attributes: Vec<KeyValue>,
    started: Instant,
    recorded: bool,
    done: bool,
    /// The bytes the reader takes, if it stops before the body's end ([`Upstream::up_to`]).
    limit: Option<u64>,
    /// The concurrent slot of the upstream's request budget, given back at the body's end.
    slot: Option<OwnedSemaphorePermit>,
}

impl Upstream {
    /// The body read only to its first `limit` bytes: a chunk running past them is cut there, the
    /// bytes past them are not counted as received, and the call ends as a success when they
    /// are in. For the first answer of a parts fetch, the whole object's `200`, of which only
    /// the first part is used: the rest is asked by range, so what arrived of it with the
    /// part's last bytes (up to the HTTP client's read buffer, a few hundred KiB) is dropped.
    pub(crate) fn up_to(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        if self.bytes >= limit {
            self.end(None);
        }
        self
    }

    /// The reader has all it asked for: the call ends as a success, though its body may run
    /// on (a part read to its length before the body's end was polled, or the first answer of
    /// a parts fetch, which is read only to its part's end). Dropped without this before its
    /// end, the call counts as cancelled.
    pub(crate) fn finished(&mut self) {
        self.end(None);
    }

    fn end(&mut self, error: Option<&'static str>) {
        self.done = true;
        self.slot = None;
        if !std::mem::replace(&mut self.counted, true) {
            // A body nobody reads any more is no upstream failure.
            let failed = error.is_some_and(|kind| kind != "cancelled");
            self.metrics
                .stats
                .upstream(&self.cache, self.group.as_deref(), self.bytes, failed);
        }
        if self.recorded {
            return;
        }
        self.recorded = true;
        if let Some(kind) = error {
            self.attributes.push(KeyValue::new("error.type", kind));
        }
        self.metrics
            .upstream
            .client_duration
            .record(self.started.elapsed().as_secs_f64(), &self.attributes);
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.end(Some("cancelled"));
    }
}

impl Stream for Upstream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    let Ok(mut data) = frame.into_data() else {
                        // Trailers carry nothing stored.
                        continue;
                    };
                    let deadline = Instant::now() + this.read_timeout;
                    this.sleep.as_mut().reset(deadline);
                    if let Some(limit) = this.limit {
                        let room = limit.saturating_sub(this.bytes);
                        if data.len() as u64 > room {
                            data.truncate(usize::try_from(room).unwrap_or(usize::MAX));
                        }
                    }
                    this.metrics
                        .upstream
                        .upstream_bytes
                        .add(data.len() as u64, &this.attributes[3..5]);
                    this.bytes += data.len() as u64;
                    if this.limit.is_some_and(|limit| this.bytes >= limit) {
                        this.end(None);
                    }
                    return Poll::Ready(Some(Ok(data)));
                }
                Poll::Ready(Some(Err(error))) => {
                    this.end(Some("body"));
                    return Poll::Ready(Some(Err(io::Error::other(format!(
                        "the upstream body failed: {}",
                        chain(&error)
                    )))));
                }
                Poll::Ready(None) => {
                    this.end(None);
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    if this.sleep.as_mut().poll(cx).is_ready() {
                        this.end(Some("timeout"));
                        return Poll::Ready(Some(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "the upstream body sent nothing for {}s",
                                this.read_timeout.as_secs_f64()
                            ),
                        ))));
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}
