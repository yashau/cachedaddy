//! `[[listener]]` and `[outbound]`: the sockets clients connect to, how each reads forwarded
//! headers and limits refused credentials, and the TLS cachedaddy serves and connects with.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration, InstanceName};
use cachedaddy_tls::KeyExchange;
use serde::{Deserialize, Serialize};

use crate::net::AddrPrefix;

/// One `[[listener]]`: a socket clients connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    /// What caches' `listeners` call it; its address (as [`Listener::name`] writes it) when
    /// left out. Unique among listeners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<InstanceName>,
    /// Where it listens, such as `[::]:443`. Unique among listeners, so it is also what
    /// identifies a listener across a reload. `[::]` takes IPv4 clients too (as
    /// `::ffff:a.b.c.d`, matched by their IPv4 prefixes), whatever the system's
    /// `net.ipv6.bindv6only`, unless `ipv6_only`.
    pub address: SocketAddr,
    /// For an IPv6 address: take IPv6 clients alone (`IPV6_V6ONLY`), so a separate listener on
    /// `0.0.0.0` and the same port can take IPv4. Off by default: one `[::]` listener serves
    /// both families. A change needs a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ipv6_only: bool,
    /// Client address prefixes allowed; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// Proxies whose forwarded headers are trusted for the client address and scheme (R44).
    #[serde(default)]
    pub trusted_proxies: Vec<AddrPrefix>,
    /// The header family the trusted proxies set; the other family is ignored entirely.
    #[serde(default)]
    pub forwarded_headers: ForwardedHeaders,
    /// TLS from certificate files or a certificate ACME keeps; plain HTTP if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<Tls>,
    /// On a plain-HTTP listener: a request no cache on it answers is answered `308` to the same
    /// URL over HTTPS when a TLS listener serves that URL, else 404 as before (the docs, *TLS
    /// and listeners*). Caches on the listener answer as ever.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redirect_to_https: bool,
    /// The port the redirect names; by default that of the TLS listener serving the URL, left
    /// out of it when 443. For a TLS listener clients reach at another port (a port mapping).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_port: Option<u16>,
    /// Open connections at most; past it the listener stops accepting until one closes, so
    /// further clients wait in the kernel's backlog.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// The largest request head (request line and header fields; HTTP/2's header list). Larger
    /// gets 431. From 1 KiB to 1 MiB.
    #[serde(default = "default_max_header_size")]
    pub max_header_size: ByteSize,
    /// How long a client has to send a whole request head, from the moment the server waits for
    /// one; also how long an idle HTTP/1 keep-alive connection is kept, and the limit on the TLS
    /// handshake. Slow-loris protection.
    #[serde(default = "default_header_timeout")]
    pub header_timeout: HumanDuration,
    /// How long a request body (bounded by the cache's `max_request_body`) may take to arrive;
    /// past it the client gets 408.
    #[serde(default = "default_body_timeout")]
    pub body_timeout: HumanDuration,
    /// A connection on which no byte moves in either direction for this long is closed: an
    /// HTTP/2 connection with nothing to do, a client that stopped reading.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout: HumanDuration,
    /// How many refused client credentials an address may send (R42): `max` at once, then one
    /// more every `per / max`; past it, its requests with credentials get 429.
    #[serde(default)]
    pub auth_failures: AuthFailures,
}

/// Which forwarded headers a listener's trusted proxies set (R44). Only that family is read;
/// the other is ignored, since proxies pass on what a client sent in a field they do not set
/// themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForwardedHeaders {
    /// `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host`: what Envoy, nginx's usual
    /// configuration, Caddy, Traefik and ingress-nginx set.
    #[default]
    XForwarded,
    /// `Forwarded` (RFC 7239).
    Forwarded,
}

/// A limit on refused client credentials per client address, as a token bucket: `max` refusals
/// at once, refilled at `max` per `per`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AuthFailures {
    /// Refusals at once (at least 1; default 10).
    pub max: u32,
    /// The time in which `max` refusals refill (default `1m`).
    pub per: HumanDuration,
}

impl Default for AuthFailures {
    fn default() -> Self {
        Self {
            max: 10,
            per: HumanDuration(Duration::from_mins(1)),
        }
    }
}

impl AuthFailures {
    /// What is wrong with it, as (key, message).
    #[must_use]
    pub fn problems(&self) -> Vec<(&'static str, &'static str)> {
        let mut problems = Vec::new();
        if self.max == 0 {
            problems.push(("max", "must be at least 1"));
        }
        if self.per.0.is_zero() {
            problems.push(("per", "must be longer than 0ms"));
        }
        problems
    }
}

/// A listener's TLS: a certificate and key in PEM files (`cert` and `key`), or a certificate
/// ACME keeps (`certificate`, a `[[certificate]]` by name), never both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// The certificate chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<PathBuf>,
    /// The private key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<PathBuf>,
    /// The name of a certificate ACME keeps, swapped in on every renewal without a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// The key exchange clients must offer: `pq-only` (the default: X25519MLKEM768, over TLS
    /// 1.3; a client without it fails the handshake) or `pq-first` (X25519MLKEM768 for clients
    /// that offer it, else X25519, P-256 or P-384, and TLS 1.2), the escape hatch for clients
    /// whose TLS library has no ML-KEM yet.
    #[serde(default = "pq_only")]
    pub key_exchange: KeyExchange,
    /// Whether an HTTP/1.1 connection's records go to the kernel after the handshake (Linux's
    /// `tls` module), so a hit is sent with `sendfile` (the docs, *Kernel TLS*); default on. A
    /// connection the kernel cannot take stays in user space, counted.
    #[serde(default = "yes")]
    pub kernel: bool,
    /// The HTTP versions offered by ALPN to clients whose SNI names no cache with an
    /// `http_version` of its own: `http1` (the default: `http/1.1`, then `h2`, so a client that
    /// offers both gets HTTP/1.1, which kernel TLS can carry, and one that offers `h2` alone
    /// still gets HTTP/2) or `http2` (`h2`, then `http/1.1`). The docs, *TLS and listeners*.
    #[serde(default)]
    pub http_version: HttpVersion,
}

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

pub(crate) const fn yes() -> bool {
    true
}

const fn pq_only() -> KeyExchange {
    KeyExchange::PqOnly
}

/// `[outbound]`: the TLS of every connection cachedaddy makes (upstreams, the S3 and
/// PostgreSQL stores, ACME and its DNS providers, exporters, issuers' keys), unless a setting
/// of its own says otherwise (a cache's `fetch.upstreams`). Restart-only: clients take it when
/// they are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Outbound {
    /// `pq-first` (the default: X25519MLKEM768 offered first, classical groups for a server
    /// without it, each such fallback counted and warned of once per host) or `pq-only` (a
    /// server without X25519MLKEM768 is refused).
    pub key_exchange: KeyExchange,
}

impl Default for Outbound {
    fn default() -> Self {
        Self {
            key_exchange: KeyExchange::PqFirst,
        }
    }
}

/// Where a listener's certificate comes from, once [`Tls`] is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsSource<'a> {
    /// PEM files, read at startup and on every reload.
    Files {
        /// The certificate chain.
        cert: &'a Path,
        /// The private key.
        key: &'a Path,
    },
    /// A certificate ACME keeps, by name.
    Certificate(&'a str),
}

impl Tls {
    /// TLS from PEM files.
    #[must_use]
    pub fn files(cert: PathBuf, key: PathBuf) -> Self {
        Self {
            cert: Some(cert),
            key: Some(key),
            certificate: None,
            key_exchange: KeyExchange::PqOnly,
            kernel: true,
            http_version: HttpVersion::Http1,
        }
    }

    /// TLS with the certificate ACME keeps under `name`.
    #[must_use]
    pub fn certificate(name: impl Into<String>) -> Self {
        Self {
            cert: None,
            key: None,
            certificate: Some(name.into()),
            key_exchange: KeyExchange::PqOnly,
            kernel: true,
            http_version: HttpVersion::Http1,
        }
    }

    /// Where the certificate comes from.
    ///
    /// # Errors
    ///
    /// Unless exactly one of the two ways is given whole: `cert` with `key`, or `certificate`.
    pub fn source(&self) -> Result<TlsSource<'_>, &'static str> {
        match (&self.cert, &self.key, &self.certificate) {
            (Some(cert), Some(key), None) => Ok(TlsSource::Files { cert, key }),
            (None, None, Some(name)) => Ok(TlsSource::Certificate(name)),
            (_, _, Some(_)) => Err("give either `certificate` or `cert` and `key`, not both"),
            (Some(_), None, None) => Err("`cert` needs `key`"),
            (None, Some(_), None) => Err("`key` needs `cert`"),
            (None, None, None) => Err(
                "give `cert` and `key` (PEM files) or `certificate` (a [[certificate]] ACME keeps)",
            ),
        }
    }
}

const fn default_max_connections() -> usize {
    1024
}

const fn default_max_header_size() -> ByteSize {
    ByteSize(64 << 10)
}

const fn default_header_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}

const fn default_body_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(60))
}

const fn default_idle_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(120))
}

impl Listener {
    /// A listener on `address` with every other key at its default.
    #[must_use]
    pub fn new(address: SocketAddr) -> Self {
        Self {
            name: None,
            address,
            ipv6_only: false,
            allow: Vec::new(),
            trusted_proxies: Vec::new(),
            forwarded_headers: ForwardedHeaders::default(),
            tls: None,
            redirect_to_https: false,
            https_port: None,
            max_connections: default_max_connections(),
            max_header_size: default_max_header_size(),
            header_timeout: default_header_timeout(),
            body_timeout: default_body_timeout(),
            idle_timeout: default_idle_timeout(),
            auth_failures: AuthFailures::default(),
        }
    }

    /// Its name: `name`, else its address (`0.0.0.0:80`, `[::]:443`).
    #[must_use]
    pub fn name(&self) -> String {
        self.name
            .as_ref()
            .map_or_else(|| self.address.to_string(), |name| name.as_str().to_owned())
    }
}
