//! Which HTTP versions a TLS connection is offered by ALPN: its listener's `tls.http_version`,
//! or, for a client whose SNI names a host whose caches set another `http_version`, theirs (the
//! docs, *TLS and listeners*).
//!
//! Both server configurations are built once, when the listener's settings are (startup and
//! every reload). A listener on which no cache asks for another version accepts as it always
//! has, with one configuration and no look at the `ClientHello` first.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};

use crate::settings::HttpVersion;

/// A TLS listener's handshakes, with the ALPN protocols each connection is offered.
#[derive(Clone)]
pub(super) enum Acceptor {
    /// Every connection offered the listener's versions.
    One(TlsAcceptor),
    /// Chosen by the name the client asks for (SNI): `hosts` are offered `other`'s versions,
    /// every other name, and a client that names none, `listener`'s.
    ByName {
        listener: Arc<ServerConfig>,
        other: Arc<ServerConfig>,
        hosts: Arc<HashSet<String, foldhash::fast::RandomState>>,
    },
}

impl Acceptor {
    /// Handshakes offering `version` (built by `config`), or `version`'s opposite to a client
    /// naming one of `hosts` (lowercase names).
    pub(super) fn new(
        version: HttpVersion,
        hosts: Vec<String>,
        config: impl Fn(HttpVersion) -> ServerConfig,
    ) -> Self {
        let listener = Arc::new(config(version));
        if hosts.is_empty() {
            return Self::One(TlsAcceptor::from(listener));
        }
        let other = match version {
            HttpVersion::Http2 => HttpVersion::Http1,
            HttpVersion::Http1 => HttpVersion::Http2,
        };
        Self::ByName {
            listener,
            other: Arc::new(config(other)),
            hosts: Arc::new(hosts.into_iter().collect()),
        }
    }

    /// The server's side of a handshake on `io`.
    pub(super) async fn accept<IO>(&self, io: IO) -> io::Result<TlsStream<IO>>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        match self {
            Self::One(acceptor) => acceptor.accept(io).await,
            Self::ByName {
                listener,
                other,
                hosts,
            } => {
                let start =
                    LazyConfigAcceptor::new(rustls::server::Acceptor::default(), io).await?;
                // rustls gives the name lowercase, as the hosts are.
                let config = match start.client_hello().server_name() {
                    Some(name) if hosts.contains(name) => Arc::clone(other),
                    _ => Arc::clone(listener),
                };
                start.into_stream(config).await
            }
        }
    }
}
