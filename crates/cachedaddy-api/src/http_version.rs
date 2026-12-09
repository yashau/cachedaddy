//! The HTTP versions a TLS listener offers its clients by ALPN: a listener's choice, a cache's,
//! or a protocol plugin's (the docs, *TLS and listeners*).

use serde::{Deserialize, Serialize};

/// The HTTP versions a TLS connection is offered by ALPN, chosen in its handshake, before any
/// request (the docs, *TLS and listeners*). A client that offers no ALPN, or only `http/1.1`,
/// gets HTTP/1.1 under either.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HttpVersion {
    /// `h2` first, then `http/1.1`: HTTP/2 for every client that offers it.
    Http2,
    /// `http/1.1` first, then `h2`: HTTP/1.1 for every client that offers it, so a hit can go out
    /// with `sendfile` under kernel TLS (the docs, *Kernel TLS*), at the cost of HTTP/2's
    /// multiplexing; HTTP/2 for a client that offers `h2` alone. The default: clients that offer
    /// both cost about half the CPU per byte or request this way.
    #[default]
    Http1,
}

impl HttpVersion {
    /// The ALPN protocols offered, in the server's order of preference.
    #[must_use]
    pub fn alpn(self) -> Vec<Vec<u8>> {
        match self {
            Self::Http2 => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            Self::Http1 => vec![b"http/1.1".to_vec(), b"h2".to_vec()],
        }
    }
}

impl std::fmt::Display for HttpVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http2 => "http2",
            Self::Http1 => "http1",
        })
    }
}
