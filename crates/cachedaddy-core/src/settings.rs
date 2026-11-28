//! The configuration the core reads for listeners and the admin listener. The binary's
//! configuration embeds these tables as they are.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration};
use serde::{Deserialize, Serialize};

use crate::net::AddrPrefix;

/// One `[[listener]]`: a socket clients connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    /// Where it listens, such as `[::]:443`.
    pub address: SocketAddr,
    /// Client address prefixes allowed; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// Proxies whose forwarded headers are trusted for the client address and scheme (R44).
    #[serde(default)]
    pub trusted_proxies: Vec<AddrPrefix>,
    /// TLS from certificate files; plain HTTP if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<Tls>,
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
}

/// A listener's TLS certificate and key, PEM files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// The certificate chain.
    pub cert: PathBuf,
    /// The private key.
    pub key: PathBuf,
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
            address,
            allow: Vec::new(),
            trusted_proxies: Vec::new(),
            tls: None,
            max_connections: default_max_connections(),
            max_header_size: default_max_header_size(),
            header_timeout: default_header_timeout(),
            body_timeout: default_body_timeout(),
            idle_timeout: default_idle_timeout(),
        }
    }
}

/// `[admin]`: the listener for health checks and `/metrics`, never a client listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Admin {
    /// Where it listens; local only by default.
    pub address: SocketAddr,
    /// Client address prefixes allowed; empty allows all (the default address is local).
    pub allow: Vec<AddrPrefix>,
}

impl Default for Admin {
    fn default() -> Self {
        Self {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, 9464)),
            allow: Vec::new(),
        }
    }
}

/// `[shutdown]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shutdown {
    /// How long in-flight requests may run after SIGTERM before their connections are cut.
    pub grace: HumanDuration,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            grace: HumanDuration(Duration::from_secs(30)),
        }
    }
}
