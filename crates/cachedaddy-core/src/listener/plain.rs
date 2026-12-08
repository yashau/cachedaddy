//! A connection whose bytes the process reads and writes as they are: plain HTTP, or TLS the
//! kernel encrypts. Its HTTP/1 requests without a body are served by the core's own path
//! ([`super::h1`]) on a connection worker, if the server has them; HTTP/2, and HTTP/1 from the
//! first request hyper takes over (a request body), go on on the shared runtime, where their
//! work can take any CPU (the docs, *Connection workers*).

use std::sync::Arc;

use tracing::debug;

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

/// Serves `stream`, `seen` its bytes read already; `http2` says whether HTTP/2 was agreed (ALPN),
/// else the first bytes tell.
pub(super) async fn plain(
    mut stream: IdleIo<Linger>,
    seen: Vec<u8>,
    http2: Option<bool>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let peer = conn.peer;
    let (seen, http2) = if let Some(http2) = http2 {
        (seen, http2)
    } else {
        let sniff =
            tokio::time::timeout(conn.settings.header_timeout, sniff_from(seen, &mut stream));
        let sniffed = tokio::select! {
            biased;
            () = stopping(&phase) => return,
            sniffed = sniff => sniffed,
        };
        match sniffed {
            Ok(Ok(sniffed)) => sniffed,
            Ok(Err(error)) => {
                debug!(%peer, %error, "connection closed before its first request");
                return;
            }
            Err(_) => {
                debug!(%peer, "connection closed: no request head in time");
                return;
            }
        }
    };
    if http2 {
        hyper_on(stream, seen, true, conn, service, phase, place).await;
        return;
    }
    if !place.on_worker
        && let Some(workers) = place.workers.clone()
    {
        let place = Place {
            on_worker: true,
            ..place
        };
        workers.to_worker(stream, move |stream| {
            http1(stream, seen, conn, service, phase, place)
        });
        return;
    }
    http1(stream, seen, conn, service, phase, place).await;
}

/// Serves HTTP/1 requests with the core's own path, then hyper from the first it hands over
/// (on the shared runtime).
async fn http1(
    mut stream: IdleIo<Linger>,
    seen: Vec<u8>,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let ended = tokio::select! {
        biased;
        () = phase.reached(Phase::Abort) => return,
        ended = h1::serve(&mut stream, seen, &conn, &service, &phase) => ended,
    };
    let rest = match ended {
        h1::Ended::Closed => return,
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
            hyper_on(stream, rest, false, conn, service, phase, place)
        });
        return;
    }
    hyper_on(stream, rest, false, conn, service, phase, place).await;
}

/// Serves the rest of the connection with hyper, `seen` read of it already.
async fn hyper_on(
    stream: IdleIo<Linger>,
    seen: Vec<u8>,
    http2: bool,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: Watch,
    place: Place,
) {
    let peer = conn.peer;
    let io = Prefixed::new(seen, Box::new(stream) as Box<dyn Io>);
    hyper_serve(io, http2, conn, service, &phase, peer).await;
    drop(place);
}
