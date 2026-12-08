//! Connections served by the core's own HTTP/1 path ([`super::h1`]): plain ones, and TLS ones
//! the kernel can take. HTTP/1 requests without a body are served there; a plain connection, or
//! one the kernel encrypts, on a connection worker, if the server has them. HTTP/2, and HTTP/1
//! from the first request hyper takes over (a request body), go on on the shared runtime, where
//! their work can take any CPU (the docs, *Connection workers*). A TLS connection stays in
//! rustls, on the shared runtime, until it first sends a file large enough to move into the
//! kernel for (the docs, *Kernel TLS*).

use std::sync::Arc;

use tokio::io::AsyncRead;
use tracing::debug;

use super::kernel::Lazy;
use super::workers::Workers;
use super::{
    Conn, Held, IdleIo, Io, Phase, Prefixed, Service, Watch, h1, hyper_serve, sniff_from, stopping,
};
use crate::linger::Linger;

/// Where a connection runs, and what it holds until it ends.
pub(super) struct Place {
    /// The server's connection workers, if it has them.
    pub(super) workers: Option<Arc<Workers>>,
    /// Whether it runs on one of them now.
    pub(super) on_worker: bool,
    /// Its slot under the listener's cap and its count in the tracker.
    pub(super) _held: Held,
}

/// Serves a plain connection.
pub(super) async fn plain(
    mut stream: IdleIo<Linger>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let Some((seen, http2)) = sniff(&mut stream, &conn, &phase).await else {
        return;
    };
    if http2 {
        hyper_on(Box::new(stream), seen, true, conn, service, phase, place).await;
        return;
    }
    on_worker(stream, seen, None, conn, service, phase, place).await;
}

/// Serves a TLS connection the kernel can take, its handshake done; `http2` says whether
/// HTTP/2 was agreed (ALPN), else the first bytes tell.
pub(super) async fn tls(
    mut stream: Lazy,
    http2: Option<bool>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let (seen, http2) = match http2 {
        Some(http2) => (Vec::new(), http2),
        None => match sniff(&mut stream, &conn, &phase).await {
            Some(sniffed) => sniffed,
            None => return,
        },
    };
    if http2 {
        if let Some(counts) = stream.counts() {
            counts.fell_back(cachedaddy_tls::kernel::Fallback::Http2);
        }
        hyper_on(Box::new(stream), seen, true, conn, service, phase, place).await;
        return;
    }
    let ended = tokio::select! {
        biased;
        () = phase.reached(Phase::Abort) => return,
        ended = h1::serve(&mut stream, seen, None, &conn, &service, &phase) => ended,
    };
    match ended {
        h1::Ended::Closed => {}
        h1::Ended::HandOff(rest) => {
            hyper_on(Box::new(stream), rest, false, conn, service, phase, place).await;
        }
        h1::Ended::Moved(rest, pending) => {
            if let Some(stream) = stream.into_kernel_stream() {
                on_worker(stream, rest, Some(pending), conn, service, phase, place).await;
            }
        }
    }
}

/// The first bytes of `stream`, as many as tell HTTP/2's preface from anything else, and
/// whether they are it; `None` if the connection ends first.
async fn sniff(
    stream: &mut (impl AsyncRead + Unpin),
    conn: &Conn,
    phase: &Watch,
) -> Option<(Vec<u8>, bool)> {
    let peer = conn.peer;
    let sniff = tokio::time::timeout(conn.settings.header_timeout, sniff_from(Vec::new(), stream));
    let sniffed = tokio::select! {
        biased;
        () = stopping(phase) => return None,
        sniffed = sniff => sniffed,
    };
    match sniffed {
        Ok(Ok(sniffed)) => Some(sniffed),
        Ok(Err(error)) => {
            debug!(%peer, %error, "connection closed before its first request");
            None
        }
        Err(_) => {
            debug!(%peer, "connection closed: no request head in time");
            None
        }
    }
}

/// Serves HTTP/1 with [`http1`] on a connection worker, if the server has them.
async fn on_worker(
    stream: IdleIo<Linger>,
    seen: Vec<u8>,
    pending: Option<Box<h1::Pending>>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    if !place.on_worker
        && let Some(workers) = place.workers.clone()
    {
        let place = Place {
            on_worker: true,
            ..place
        };
        workers.to_worker(stream, move |stream| {
            http1(stream, seen, pending, conn, service, phase, place)
        });
        return;
    }
    http1(stream, seen, pending, conn, service, phase, place).await;
}

/// Serves HTTP/1 requests with the core's own path, then hyper from the first it hands over
/// (on the shared runtime).
async fn http1(
    mut stream: IdleIo<Linger>,
    seen: Vec<u8>,
    pending: Option<Box<h1::Pending>>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let ended = tokio::select! {
        biased;
        () = phase.reached(Phase::Abort) => return,
        ended = h1::serve(&mut stream, seen, pending, &conn, &service, &phase) => ended,
    };
    let rest = match ended {
        // Moved: never, as it is not in rustls.
        h1::Ended::Closed | h1::Ended::Moved(..) => return,
        h1::Ended::HandOff(rest) => rest,
    };
    if place.on_worker
        && let Some(workers) = place.workers.clone()
    {
        let place = Place {
            on_worker: false,
            ..place
        };
        workers.to_shared(stream, move |stream| {
            hyper_on(Box::new(stream), rest, false, conn, service, phase, place)
        });
        return;
    }
    hyper_on(Box::new(stream), rest, false, conn, service, phase, place).await;
}

/// Serves the rest of the connection with hyper, `seen` read of it already.
async fn hyper_on(
    stream: Box<dyn Io>,
    seen: Vec<u8>,
    http2: bool,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let peer = conn.peer;
    let io = Prefixed::new(seen, stream);
    hyper_serve(io, http2, conn, service, &phase, peer).await;
    drop(place);
}
