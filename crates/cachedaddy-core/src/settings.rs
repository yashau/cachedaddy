//! The configuration the core reads: listeners, the admin listener, the spool, touches and each
//! cache's `fetch` table. The binary's configuration embeds these tables as they are.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration, InstanceName, Secret};
pub use cachedaddy_tls::KeyExchange;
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

/// `[admin]`: the listener for health checks, `/metrics` and the stats API, never a client
/// listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Admin {
    /// Where it listens; local only by default.
    pub address: SocketAddr,
    /// Client address prefixes allowed; empty allows all (the default address is local).
    pub allow: Vec<AddrPrefix>,
    /// The `[[auth]]` schemes whose principals may read `/metrics` and the stats API (R43);
    /// empty (the default) leaves them to `allow` alone. The probes never need credentials.
    pub auth: Vec<InstanceName>,
    /// The limit on refused credentials per client address, as a client listener's.
    pub auth_failures: AuthFailures,
}

impl Default for Admin {
    fn default() -> Self {
        Self {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, 9464)),
            allow: Vec::new(),
            auth: Vec::new(),
            auth_failures: AuthFailures::default(),
        }
    }
}

/// `[internal]`: the listener other replicas stream in-flight fetches from (design.md,
/// *Coalescing*, *Streaming between replicas*), never a client listener. Off unless configured;
/// only for replicas (`[coordination] type = "postgres"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Internal {
    /// Where it listens, such as `0.0.0.0:9465`.
    pub address: SocketAddr,
    /// The `host:port` other replicas dial, recorded in the fetch leases this replica holds:
    /// its pod IP on Kubernetes. An IPv6 address with a port is bracketed
    /// (`[2001:db8::5]:9465`); a bare IP address of either family (`2001:db8::5`, as the
    /// downward API gives `status.podIP`) takes `address`'s port. Default: `address`, unless
    /// that is a wildcard or port 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<String>,
    /// The cluster's shared secret, at least 32 bytes: requests between replicas are signed
    /// with it (HMAC-SHA256). Every replica has the same one.
    pub secret: Secret,
    /// A second secret accepted beside `secret` but never signed with: the one being rotated
    /// in or out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotating_secret: Option<Secret>,
    /// How far a signed request's time may be from this replica's clock (default `30s`); its
    /// nonce is remembered for twice that, so a request is accepted once.
    #[serde(default = "default_window")]
    pub window: HumanDuration,
    /// Peer address prefixes allowed; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// TLS from files for the listener, and the roots replicas verify each other by; plain
    /// HTTP if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<InternalTls>,
}

/// `[internal.tls]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalTls {
    /// This replica's certificate chain.
    pub cert: PathBuf,
    /// Its private key.
    pub key: PathBuf,
    /// The CA certificates other replicas' certificates are verified by; the Mozilla roots if
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// The name other replicas' certificates are verified for, when it is not their advertised
    /// host (a pod IP no certificate names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

const fn default_window() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}

/// The shortest shared secret accepted, in bytes: HMAC-SHA256's output size.
pub const MIN_SECRET: usize = 32;

impl Internal {
    /// The address other replicas dial: `advertise`, or `address` unless it is a wildcard or
    /// port 0.
    #[must_use]
    pub fn advertised(&self) -> Option<String> {
        match &self.advertise {
            // A bare IP address (a pod's, from the downward API, of either family) takes the
            // listener's port, an IPv6 one in brackets.
            Some(advertise) => Some(advertise.parse::<std::net::IpAddr>().map_or_else(
                |_| advertise.clone(),
                |ip| SocketAddr::new(ip, self.address.port()).to_string(),
            )),
            None if self.address.ip().is_unspecified() || self.address.port() == 0 => None,
            None => Some(self.address.to_string()),
        }
    }

    /// What this replica's fetch leases name as their owner: its internal endpoint's URL.
    #[must_use]
    pub fn owner(&self) -> Option<String> {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        self.advertised().map(|host| format!("{scheme}://{host}"))
    }

    /// What is wrong with it, as `(key, message)` pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        match self.advertised() {
            None => problems.push((
                "advertise",
                format!(
                    "missing: {} is not an address other replicas can dial; set the host:port \
                     they reach this one at",
                    self.address
                ),
            )),
            Some(host) => {
                let valid = host
                    .parse::<http::uri::Authority>()
                    .is_ok_and(|a| a.port_u16().is_some_and(|p| p != 0) && a.as_str() == host);
                if !valid {
                    problems.push(("advertise", format!("{host:?} is not a host:port")));
                }
            }
        }
        for (key, secret) in [
            ("secret", Some(&self.secret)),
            ("rotating_secret", self.rotating_secret.as_ref()),
        ] {
            if let Some(secret) = secret
                && secret.expose().len() < MIN_SECRET
            {
                problems.push((
                    key,
                    format!(
                        "too short: at least {MIN_SECRET} bytes (`openssl rand -hex 32` makes one)"
                    ),
                ));
            }
        }
        if self.window.0 < Duration::from_secs(1) || self.window.0 > Duration::from_mins(10) {
            problems.push(("window", "must be from 1s to 10m".to_owned()));
        }
        problems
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

/// Which access lines (target `cachedaddy::access`) an exporter that takes logs ships.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessLines {
    /// Only those of requests that went wrong: a 5xx, no response (`client_gone`), a body that
    /// did not go out whole, and with `access_slow` the slow ones. A 4xx is not an error: a
    /// cache answers 404 to probes all day.
    #[default]
    Errors,
    /// Every one (thinned by `access_sample`; errors always go).
    All,
    /// None.
    None,
}

/// The keys of an `[[exporter]]` the core reads: how its telemetry is queued and sent. Every
/// other key is the exporter plugin's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Export {
    /// Signals held per signal (logs, spans, metric collections) while they wait to be sent;
    /// past it new ones are dropped and counted.
    pub queue_size: usize,
    /// Signals sent per batch at most.
    pub batch_size: usize,
    /// How long a signal may wait for its batch to fill before the batch is sent anyway.
    pub batch_interval: HumanDuration,
    /// How long one push may take, from connecting to the end of the answer.
    pub timeout: HumanDuration,
    /// PEM certificates trusted for an `https` endpoint besides the Mozilla roots built in: a
    /// private collector's CA.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// Which access lines it ships, if it takes logs at `info`: decided before a line is queued,
    /// and those left out are counted (`cachedaddy.exporter.access_filtered`). Other log lines
    /// follow the exporter's level alone.
    pub access: AccessLines,
    /// With `access = "all"`, the share of requests whose line is shipped, from 0.0 to 1.0, by
    /// trace id (as a trace sampled by the same ratio is, so a kept line's trace is kept too).
    /// Errors always go.
    pub access_sample: f64,
    /// A request taking at least this long counts as an error for `access`. Off if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_slow: Option<HumanDuration>,
}

impl Default for Export {
    fn default() -> Self {
        Self {
            queue_size: 2048,
            batch_size: 512,
            batch_interval: HumanDuration(Duration::from_secs(5)),
            timeout: HumanDuration(Duration::from_secs(10)),
            ca_file: None,
            access: AccessLines::Errors,
            access_sample: 1.0,
            access_slow: None,
        }
    }
}

impl Export {
    /// What is wrong with these settings, as (key, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        for (key, value) in [
            ("queue_size", self.queue_size),
            ("batch_size", self.batch_size),
        ] {
            if value == 0 {
                problems.push((key.to_owned(), "must be at least 1".to_owned()));
            }
        }
        for (key, value) in [
            ("batch_interval", self.batch_interval),
            ("timeout", self.timeout),
        ] {
            if value.0.is_zero() {
                problems.push((key.to_owned(), "must be longer than 0ms".to_owned()));
            }
        }
        if let Some(path) = &self.ca_file
            && !path.is_absolute()
        {
            problems.push(("ca_file".to_owned(), "must be an absolute path".to_owned()));
        }
        if !(0.0..=1.0).contains(&self.access_sample) {
            problems.push((
                "access_sample".to_owned(),
                "must be from 0.0 to 1.0".to_owned(),
            ));
        }
        if self.access_slow.is_some_and(|slow| slow.0.is_zero()) {
            problems.push((
                "access_slow".to_owned(),
                "must be longer than 0ms".to_owned(),
            ));
        }
        problems
    }
}

/// `[spool]`: where fetched bodies land while they arrive, before they are verified and
/// committed. Each spool file is unlinked as soon as it is created, so a crash leaves nothing
/// behind and no sweep is needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spool {
    /// A directory on local disk (never a RAM-backed one); created if absent.
    pub path: PathBuf,
}

impl Default for Spool {
    fn default() -> Self {
        Self {
            path: PathBuf::from("/var/lib/cachedaddy/spool"),
        }
    }
}

/// `[docs]`: the documents a deployment serves about itself, each on by default (design.md,
/// *Self-description*). Applied by a reload on the client listeners; the admin listener reads it
/// at start, as the rest of `[admin]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Docs {
    /// `/llms.txt` on the client listeners: each cache of the host, its URL and its clients'
    /// settings, generated from the configuration.
    pub llms_txt: bool,
    /// `/openapi.json` and its page, `/openapi`: on the client listeners the host's caches, on
    /// the admin listener the admin API.
    pub openapi: bool,
}

impl Default for Docs {
    fn default() -> Self {
        Self {
            llms_txt: true,
            openapi: true,
        }
    }
}

/// `[touches]`: how last-used times reach the metadata store (R33).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Touches {
    /// How often the touches collected in memory are written, in one batch; they are also
    /// written at shutdown. A crash loses at most this much, which only makes eviction a little
    /// early.
    pub interval: HumanDuration,
}

impl Default for Touches {
    fn default() -> Self {
        Self {
            interval: HumanDuration(Duration::from_secs(60)),
        }
    }
}

/// `[stats]`: the stats history (R38) the admin listener's `/stats` serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Stats {
    /// How often the counts kept in memory are added to the metadata store, in one transaction;
    /// also at every bucket's end and at shutdown. A crash loses at most this much.
    pub interval: HumanDuration,
    /// How long hourly buckets are kept.
    pub hourly_retention: HumanDuration,
    /// How long daily buckets are kept.
    pub daily_retention: HumanDuration,
    /// The most stats groups a cache counts on their own in one hourly bucket; the rest count
    /// together as the group `~other`, so a client cannot fill the store with made-up names.
    pub max_groups: usize,
    /// Named client address prefixes, each counted on its own: `{ ci = ["10.1.0.0/16"] }`. A
    /// client in several counts under the longest prefix; one in none is in the cache's totals
    /// only.
    pub clients: BTreeMap<String, Vec<AddrPrefix>>,
    /// The length of an "hour": `1h`. A day is 24 of them. Shorter only to watch buckets roll
    /// over in a test; it must divide an hour into whole seconds.
    pub bucket: HumanDuration,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            interval: HumanDuration(Duration::from_secs(60)),
            hourly_retention: HumanDuration(Duration::from_hours(24 * 7)),
            daily_retention: HumanDuration(Duration::from_hours(24 * 90)),
            max_groups: 1000,
            clients: BTreeMap::new(),
            bucket: HumanDuration(Duration::from_hours(1)),
        }
    }
}

impl Stats {
    /// What is wrong with these settings, as (key within the table, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        if self.interval.0 < Duration::from_secs(1) {
            problems.push(("interval".to_owned(), "must be at least 1s".to_owned()));
        }
        let bucket = self.bucket.0;
        if bucket.subsec_nanos() != 0 || bucket.is_zero() || 3600 % bucket.as_secs() != 0 {
            problems.push((
                "bucket".to_owned(),
                "must divide an hour into whole seconds (1h, 30m, 1m, 10s...)".to_owned(),
            ));
        }
        for (key, retention) in [
            ("hourly_retention", self.hourly_retention),
            ("daily_retention", self.daily_retention),
        ] {
            if retention.0 < bucket {
                problems.push((
                    key.to_owned(),
                    format!("must be at least bucket ({bucket:?})"),
                ));
            }
        }
        if self.max_groups == 0 {
            problems.push(("max_groups".to_owned(), "must be at least 1".to_owned()));
        }
        for (name, prefixes) in &self.clients {
            if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
                problems.push((
                    format!("clients.{name}"),
                    "a name is 1 to 64 printable characters".to_owned(),
                ));
            }
            if prefixes.is_empty() {
                problems.push((
                    format!("clients.{name}"),
                    "names no address prefix".to_owned(),
                ));
            }
        }
        problems
    }
}

/// `[eviction]`: how the evictor runs (R31). The limits themselves are `[limits] max_size` and
/// each cache's `max_size` and `max_idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Eviction {
    /// How often every policy runs and the orphan sweep deletes what is past its grace. A commit
    /// that may push a size limit over, or a full disk, runs it sooner (at most once a second).
    pub interval: HumanDuration,
    /// Once a size limit is passed, usage is brought down to this percentage of it, so the next
    /// commits do not each evict again. From 1 to 100 (100: just under the limit).
    pub low_water: u8,
    /// How long an unreferenced blob is kept before it is deleted, if nothing refers to it again
    /// by then, while the blob store has room (see `free_space_low`).
    pub orphan_grace: HumanDuration,
    /// The shortest the orphan grace gets while the blob store is short of room (below
    /// `free_space_low`, or after a write found the disk full): then the oldest orphans go
    /// first, as soon as this old, until there is room again. With replicas it also bounds
    /// reads, as the shortest grace any sweep may use: a read from the blob store that lasts
    /// half of it is leased where every replica's sweep sees it, and the hot index serves an
    /// entry for at most a quarter of it (and a minute) before reading the metadata store again.
    /// At least 1s; an `orphan_grace` shorter than it is the floor instead. A single node (a
    /// metadata store one process holds, over a filesystem) has no floor: short of room, any
    /// orphan nothing in the process uses may go.
    pub orphan_grace_min: HumanDuration,
    /// Below this much room in the blob store, orphans are deleted before their grace is out
    /// (down to `orphan_grace_min`), oldest first, until the room is back: a percentage of the
    /// store's size (`"10%"`) or a size (`"20GiB"`). The room is what the filesystem holding the
    /// store has left; for a store that cannot tell (S3), `capacity` less what is stored. `"0%"`
    /// turns it off; a full disk still sweeps early.
    pub free_space_low: SpaceMark,
    /// How much the blob store may hold, orphans included, for a store that cannot report its
    /// room (an S3 bucket with a quota), or to keep a filesystem store from filling its disk: its
    /// room is then this less every stored blob's bytes (the lesser of that and the disk's own,
    /// on a filesystem). Unset: the store's own report only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<ByteSize>,
}

impl Default for Eviction {
    fn default() -> Self {
        Self {
            interval: HumanDuration(Duration::from_mins(5)),
            low_water: 95,
            orphan_grace: HumanDuration(Duration::from_mins(10)),
            orphan_grace_min: HumanDuration(Duration::from_mins(1)),
            free_space_low: SpaceMark::Percent(10),
            capacity: None,
        }
    }
}

impl Eviction {
    /// The shortest grace the sweep ever gives an orphan: `orphan_grace_min`, or `orphan_grace`
    /// if that is shorter. The bounds on reads across replicas derive from it.
    #[must_use]
    pub fn grace_floor(&self) -> Duration {
        self.orphan_grace_min.0.min(self.orphan_grace.0)
    }

    /// What is wrong with these settings, as (key within the table, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        if self.interval.0 < Duration::from_secs(1) {
            problems.push(("interval".to_owned(), "must be at least 1s".to_owned()));
        }
        if !(1..=100).contains(&self.low_water) {
            problems.push((
                "low_water".to_owned(),
                "must be a percentage from 1 to 100".to_owned(),
            ));
        }
        if self.orphan_grace_min.0 < Duration::from_secs(1) {
            problems.push((
                "orphan_grace_min".to_owned(),
                "must be at least 1s: it is what keeps a read on another replica from losing its bytes".to_owned(),
            ));
        }
        match self.free_space_low {
            SpaceMark::Percent(percent) if percent > 50 => problems.push((
                "free_space_low".to_owned(),
                "must be a percentage from 0 to 50, or a size".to_owned(),
            )),
            SpaceMark::Bytes(mark) => {
                if let Some(capacity) = self.capacity
                    && mark >= capacity
                {
                    problems.push((
                        "free_space_low".to_owned(),
                        format!("must be less than capacity ({capacity})"),
                    ));
                }
            }
            SpaceMark::Percent(_) => {}
        }
        if self.capacity == Some(ByteSize(0)) {
            problems.push((
                "capacity".to_owned(),
                "must be more than 0 (leave it out for none)".to_owned(),
            ));
        }
        problems
    }
}

/// How little room is too little: a percentage of the whole, or a size. Written `"10%"` (a whole
/// number from 0 to 50) or as a size (`"20GiB"`, or bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceMark {
    /// A percentage of the store's size (or `capacity`).
    Percent(u8),
    /// A size.
    Bytes(ByteSize),
}

impl SpaceMark {
    /// The mark in bytes, for a store of `total` bytes; zero when off.
    #[must_use]
    pub fn of(self, total: u64) -> u64 {
        match self {
            Self::Percent(percent) => {
                u64::try_from(u128::from(total) * u128::from(percent) / 100).unwrap_or(total)
            }
            Self::Bytes(ByteSize(bytes)) => bytes,
        }
    }

    /// Whether it is off (`"0%"` or `0`).
    #[must_use]
    pub fn is_off(self) -> bool {
        matches!(self, Self::Percent(0) | Self::Bytes(ByteSize(0)))
    }
}

impl std::str::FromStr for SpaceMark {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.strip_suffix('%') {
            Some(number) => number
                .parse::<u8>()
                .ok()
                .filter(|_| number.bytes().all(|b| b.is_ascii_digit()))
                .map(Self::Percent)
                .ok_or_else(|| format!("invalid percentage {text:?}: write a whole number and %")),
            None => text.parse().map(Self::Bytes),
        }
    }
}

impl std::fmt::Display for SpaceMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Percent(percent) => write!(f, "{percent}%"),
            Self::Bytes(size) => write!(f, "{size}"),
        }
    }
}

impl Serialize for SpaceMark {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SpaceMark {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = SpaceMark;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a percentage such as \"10%\", or a size such as \"20GiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, bytes: u64) -> Result<SpaceMark, E> {
                Ok(SpaceMark::Bytes(ByteSize(bytes)))
            }

            fn visit_i64<E: serde::de::Error>(self, bytes: i64) -> Result<SpaceMark, E> {
                u64::try_from(bytes)
                    .map(|bytes| SpaceMark::Bytes(ByteSize(bytes)))
                    .map_err(|_| E::custom(format!("size {bytes} is negative")))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<SpaceMark, E> {
                text.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A cache's `fetch` table: how it talks to its upstreams (R13, R19, R22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fetch {
    /// How long a TCP connection (and TLS handshake) to an upstream may take.
    pub connect_timeout: HumanDuration,
    /// How long an upstream may take to send its response head once asked.
    pub response_timeout: HumanDuration,
    /// How long an upstream body may go without a byte before the fetch fails.
    pub read_timeout: HumanDuration,
    /// Redirects followed per request at most; one more is an error.
    pub max_redirects: u32,
    /// Hosts a redirect may lead to besides the upstream's own: exact names, or `*.example.com`
    /// for any name below `example.com`. A redirect anywhere else, or from HTTPS to HTTP, fails
    /// the fetch.
    pub redirect_hosts: Vec<String>,
    /// Address prefixes a redirect to another host, or a token realm on another host, may still
    /// connect to although they are not public: loopback, private, link-local and the other
    /// ranges [`crate::net::not_public`] names. A hop whose host resolves to such addresses alone
    /// fails the fetch, so an upstream cannot point the cache at its own network (SSRF). Empty by
    /// default.
    pub redirect_private: Vec<crate::net::AddrPrefix>,
    /// The network's NAT64 prefixes besides the well-known `64:ff9b::/96` (RFC 6052 lengths:
    /// /32, /40, /48, /56, /64 or /96): an address in one, reached by a redirect or token realm
    /// on another host, is judged as the IPv4 address it translates to, so a public one is
    /// reached and a private one refused. Empty by default; the local-use prefix
    /// `64:ff9b:1::/48` is refused as a whole unless the prefix used inside it is listed.
    pub nat64_prefixes: Vec<crate::net::AddrPrefix>,
    /// How long an upstream 404 or 410 is remembered; `0ms` turns it off. Absent: the protocol's
    /// default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub negative_ttl: Option<HumanDuration>,
    /// How long past its freshness a mutable entry may still be served, marked stale, while
    /// every upstream fails (R19); `0ms` never serves a stale copy.
    pub stale_if_error: HumanDuration,
    /// How long a revalidation may take, to its response head, before a request waiting for it
    /// is served the stale copy instead (while `stale_if_error` allows one), the revalidation
    /// going on in the background. Absent: requests wait for the revalidation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revalidate_timeout: Option<HumanDuration>,
    /// How long an upstream origin is held after it answers 429 Too Many Requests without a
    /// `Retry-After`: nothing is sent to it meanwhile (stale copies are served, misses are
    /// answered 503 with `Retry-After`).
    pub rate_limit_hold: HumanDuration,
    /// The longest hold an upstream's `Retry-After`, on a 429 or a 503, or its rate-limit
    /// fields can start; `0ms` turns holds off.
    pub max_hold: HumanDuration,
    /// How long a request may wait for its upstream's request budget (`upstreams.<prefix>.budget`
    /// or the protocol's) to have room: a per-second window, or a concurrent slot. One that would
    /// wait longer is answered as if the upstream were held.
    pub budget_wait: HumanDuration,
    /// Text added to the `User-Agent` sent upstream, after `cachedaddy/<version>` and a space:
    /// a contact some registries ask heavy users for (`(+mailto:ops@example.org)`). Empty by
    /// default.
    pub user_agent_suffix: String,
    /// Header fields sent to the upstream's own origin with every request, such as
    /// `authorization`: the cache's upstream credentials. Never sent to a redirect's other
    /// origin, never logged, printed redacted.
    pub headers: BTreeMap<String, Secret>,
    /// Whether requests to the upstream's own origin carry the W3C `traceparent` of the span
    /// that sends them, so an upstream that traces joins the trace. Off by default: it tells a
    /// third-party upstream the cache's trace ids and sampling decisions, and a fetch coalesced
    /// from many clients belongs to the first one's trace. Needs an exporter that takes spans;
    /// never sent on a redirect to another origin.
    pub trace_context: bool,
    /// How many connections fetch one huge object in parts (R20): its parts are asked with
    /// `Range` at once over this many, at most [`MAX_PARTS`]. `1` fetches every object whole.
    pub parts: u32,
    /// The size of each part of an object fetched in parts.
    pub part_size: ByteSize,
    /// The smallest object fetched in parts; smaller ones, and any object whose upstream does
    /// not offer ranges with a strong validator, are fetched whole.
    pub parts_above: ByteSize,
    /// Settings for particular upstreams, by URL prefix (`"https://mirror.example.org"`, or with
    /// a path): each key set replaces the table's own (or for `key_exchange`, `[outbound]`'s)
    /// for requests to an upstream whose URL it prefixes (the longest prefix wins), and for that
    /// request's redirects and parts. Keys left out are the table's. For a cache that lists
    /// several upstreams or mirrors, a slow far one given longer, a near one shorter.
    pub upstreams: BTreeMap<String, UpstreamSettings>,
}

/// One upstream's settings in a cache's `fetch.upstreams`; each one left out is the cache's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<HumanDuration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_timeout: Option<HumanDuration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_timeout: Option<HumanDuration>,
    /// The key exchange offered to it: `pq-only` refuses a server without X25519MLKEM768
    /// rather than falling back to classical groups. Absent: `[outbound] key_exchange`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_exchange: Option<KeyExchange>,
    /// Its request budget, in place of the protocol's: `requests` per `window`, and `concurrent`
    /// at once. An empty table sets none, the protocol's default included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSettings>,
}

/// A request budget in a cache's `fetch.upstreams` (design.md, *Upstreams that ask the cache to
/// slow down*).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSettings {
    /// At most this many requests in any span of `window`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    /// The span `requests` are counted over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<HumanDuration>,
    /// At most this many requests at once, each from its send to its body's end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrent: Option<u32>,
}

/// The longest window a budget may count over.
pub const MAX_BUDGET_WINDOW: Duration = Duration::from_hours(24 * 7);

impl BudgetSettings {
    /// The budget it sets for requests to `origin`, which they share with every cache's budget
    /// of the same origin and figures; `None` for an empty table.
    #[must_use]
    pub fn budget(&self, origin: &str) -> Option<cachedaddy_api::Budget> {
        let requests = self.requests.zip(self.window).map(|(n, w)| (n, w.0));
        (requests.is_some() || self.concurrent.is_some()).then(|| cachedaddy_api::Budget {
            scope: std::borrow::Cow::Owned(origin.to_owned()),
            requests,
            concurrent: self.concurrent,
        })
    }

    /// What is wrong with it, as (key, message) pairs.
    fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if self.requests.is_some() != self.window.is_some() {
            problems.push(("requests", "requests and window go together".to_owned()));
        }
        if self.requests == Some(0) {
            problems.push(("requests", "must be at least 1".to_owned()));
        }
        if self.concurrent == Some(0) {
            problems.push(("concurrent", "must be at least 1".to_owned()));
        }
        if let Some(window) = self.window
            && !(Duration::from_secs(1)..=MAX_BUDGET_WINDOW).contains(&window.0)
        {
            problems.push(("window", "must be from 1s to 7d".to_owned()));
        }
        problems
    }
}

/// The timeouts one upstream request is made with ([`Fetch::timeouts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// For a TCP connection and its TLS handshake.
    pub connect: Duration,
    /// For the response head, once asked.
    pub response: Duration,
    /// Between two bytes of the body.
    pub read: Duration,
}

/// The most connections one object may be fetched over.
pub const MAX_PARTS: u32 = 16;

/// The smallest part an object may be split into.
pub const MIN_PART_SIZE: u64 = 1 << 20;

impl Default for Fetch {
    fn default() -> Self {
        Self {
            connect_timeout: HumanDuration(Duration::from_secs(10)),
            response_timeout: HumanDuration(Duration::from_secs(30)),
            read_timeout: HumanDuration(Duration::from_secs(60)),
            max_redirects: 5,
            redirect_hosts: Vec::new(),
            redirect_private: Vec::new(),
            nat64_prefixes: Vec::new(),
            negative_ttl: None,
            stale_if_error: HumanDuration(Duration::from_hours(24)),
            revalidate_timeout: None,
            rate_limit_hold: HumanDuration(Duration::from_mins(1)),
            max_hold: HumanDuration(Duration::from_hours(1)),
            budget_wait: HumanDuration(Duration::from_secs(2)),
            user_agent_suffix: String::new(),
            headers: BTreeMap::new(),
            trace_context: false,
            parts: 4,
            part_size: ByteSize(16 << 20),
            parts_above: ByteSize(64 << 20),
            upstreams: BTreeMap::new(),
        }
    }
}

/// The most redirects a cache may be configured to follow.
pub const MAX_REDIRECTS: u32 = 20;

impl Fetch {
    /// What is wrong with these settings, as (key within the table, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        // `revalidate_timeout` may be left out (wait for every revalidation), never zero.
        for (key, value) in [
            ("connect_timeout", Some(self.connect_timeout)),
            ("response_timeout", Some(self.response_timeout)),
            ("read_timeout", Some(self.read_timeout)),
            ("revalidate_timeout", self.revalidate_timeout),
        ] {
            if value.is_some_and(|value| value.0.is_zero()) {
                problems.push((key.to_owned(), "must be longer than 0ms".to_owned()));
            }
        }
        if !(1..=MAX_PARTS).contains(&self.parts) {
            problems.push((
                "parts".to_owned(),
                format!("must be from 1 (every object whole) to {MAX_PARTS}"),
            ));
        }
        if self.part_size.0 < MIN_PART_SIZE {
            problems.push((
                "part_size".to_owned(),
                format!("must be at least {}", ByteSize(MIN_PART_SIZE)),
            ));
        }
        if self.max_redirects > MAX_REDIRECTS {
            problems.push((
                "max_redirects".to_owned(),
                format!("must be at most {MAX_REDIRECTS}"),
            ));
        }
        problems.extend(self.redirect_problems());
        if self.user_agent_suffix.len() > 256
            || http::HeaderValue::from_str(&self.user_agent_suffix).is_err()
        {
            problems.push((
                "user_agent_suffix".to_owned(),
                "must be at most 256 characters of visible ASCII and spaces".to_owned(),
            ));
        }
        for name in self.headers.keys() {
            if http::HeaderName::from_bytes(name.as_bytes()).is_err()
                || name.bytes().any(|b| b.is_ascii_uppercase())
            {
                problems.push((
                    format!("headers.{name}"),
                    "not a lowercase header name".to_owned(),
                ));
            } else if crate::fetch::hygiene::never_sent(name) {
                problems.push((
                    format!("headers.{name}"),
                    "the core sets or strips this field itself".to_owned(),
                ));
            }
        }
        for (name, value) in &self.headers {
            if http::HeaderValue::from_str(value.expose()).is_err() {
                problems.push((
                    format!("headers.{name}"),
                    "not a valid header value".to_owned(),
                ));
            }
        }
        for (prefix, timeouts) in &self.upstreams {
            if let Some(problem) = prefix_problem(prefix) {
                problems.push((format!("upstreams.{prefix:?}"), problem));
            }
            let set = [
                ("connect_timeout", timeouts.connect_timeout),
                ("response_timeout", timeouts.response_timeout),
                ("read_timeout", timeouts.read_timeout),
            ];
            if set.iter().all(|(_, value)| value.is_none())
                && timeouts.key_exchange.is_none()
                && timeouts.budget.is_none()
            {
                problems.push((
                    format!("upstreams.{prefix:?}"),
                    "sets nothing: give connect_timeout, response_timeout, read_timeout, \
                     key_exchange or budget"
                        .to_owned(),
                ));
            }
            for (key, problem) in timeouts.budget.iter().flat_map(BudgetSettings::problems) {
                problems.push((format!("upstreams.{prefix:?}.budget.{key}"), problem));
            }
            for (key, value) in set {
                if value.is_some_and(|value| value.0.is_zero()) {
                    problems.push((
                        format!("upstreams.{prefix:?}.{key}"),
                        "must be longer than 0ms".to_owned(),
                    ));
                }
            }
        }
        problems
    }

    /// What is wrong with `nat64_prefixes` and `redirect_hosts`.
    fn redirect_problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        for (i, prefix) in self.nat64_prefixes.iter().enumerate() {
            if !prefix.address.is_ipv6() || !crate::net::NAT64_LENGTHS.contains(&prefix.len) {
                problems.push((
                format!("nat64_prefixes[{i}]"),
                format!(
                    "{} is not a NAT64 prefix: an IPv6 prefix of length 32, 40, 48, 56, 64 or 96",
                    String::from(*prefix)
                ),
            ));
            }
        }
        for (i, pattern) in self.redirect_hosts.iter().enumerate() {
            let name = pattern.strip_prefix("*.").unwrap_or(pattern);
            // An IP address, in its canonical form (as a redirect's host is compared).
            let address = pattern
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.to_string() == *pattern);
            let valid = address
                || !name.is_empty()
                    && name.split('.').all(|label| {
                        !label.is_empty()
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    });
            if !valid {
                problems.push((
                    format!("redirect_hosts[{i}]"),
                    format!(
                        "{pattern:?} is not a lowercase host name, `*.` and one (`*.example.com`), \
                     or an IP address in its canonical form, without brackets (`2001:db8::1`)"
                    ),
                ));
            }
        }
        problems
    }

    /// The timeouts for a request to the upstream at `url`: the cache's, with those of the
    /// longest `upstreams` prefix of it in their place.
    #[must_use]
    pub fn timeouts(&self, url: &str) -> Timeouts {
        let own = self.upstream(url);
        let pick = |own: Option<HumanDuration>, cache: HumanDuration| own.unwrap_or(cache).0;
        Timeouts {
            connect: pick(own.and_then(|t| t.connect_timeout), self.connect_timeout),
            response: pick(own.and_then(|t| t.response_timeout), self.response_timeout),
            read: pick(own.and_then(|t| t.read_timeout), self.read_timeout),
        }
    }

    /// The key exchange offered to the upstream at `url`: that of the longest `upstreams`
    /// prefix of it, if it sets one, else `[outbound]`'s ([`cachedaddy_tls::outbound`]).
    #[must_use]
    pub fn key_exchange(&self, url: &str) -> KeyExchange {
        self.upstream(url)
            .and_then(|own| own.key_exchange)
            .unwrap_or_else(cachedaddy_tls::outbound)
    }

    /// The budget table of the `upstreams` entry for `url` (the longest prefix of it), if it
    /// has one.
    #[must_use]
    pub fn budget(&self, url: &str) -> Option<&BudgetSettings> {
        self.upstream(url).and_then(|own| own.budget.as_ref())
    }

    /// The `upstreams` entry for `url`: the longest prefix of it.
    fn upstream(&self, url: &str) -> Option<&UpstreamSettings> {
        self.upstreams
            .iter()
            .filter(|(prefix, _)| prefixes(prefix, url))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, own)| own)
    }

    /// Whether a redirect may lead to `host` (lowercase, no port): one of `redirect_hosts`.
    #[must_use]
    pub fn redirect_allowed(&self, host: &str) -> bool {
        host_matches(&self.redirect_hosts, host)
    }
}

/// Whether the `fetch.upstreams` key `prefix` prefixes `url` at a boundary: the whole URL, or
/// followed by `/` or `?` (or by `:` and a port, for a key that is a bare origin without one),
/// so `https://a.example` neither matches `https://a.example.org` nor `https://a.example/xy`
/// for a key ending `/x`; a key ending with `/` matches anything below it.
fn prefixes(prefix: &str, url: &str) -> bool {
    let Some(rest) = url
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
    else {
        return false;
    };
    let rest = &url[rest.len()..];
    // A bracketed IPv6 literal's colons are not a port's.
    let bare_origin = prefix.split_once("://").is_some_and(|(_, authority)| {
        let host_end = authority.rfind(']').map_or(0, |end| end + 1);
        !authority.contains('/') && !authority[host_end..].contains(':')
    });
    prefix.ends_with('/')
        || rest.is_empty()
        || rest.starts_with(['/', '?'])
        || (bare_origin && rest.starts_with(':'))
}

/// What is wrong with a `fetch.upstreams` key, if anything: it must be an `http://` or
/// `https://` URL with a host, without a query or fragment.
fn prefix_problem(prefix: &str) -> Option<String> {
    let valid = prefix.parse::<http::Uri>().is_ok_and(|uri| {
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.host().is_some_and(|host| !host.is_empty())
            && uri.query().is_none()
    }) && !prefix.contains('#');
    (!valid).then(|| "not an http:// or https:// URL prefix with a host (and no query)".to_owned())
}

/// Whether `host` (lowercase, no port) is one of `patterns`: exact names, or `*.example.com` for
/// any name below `example.com`.
#[must_use]
pub fn host_matches(patterns: &[String], host: &str) -> bool {
    patterns.iter().any(|pattern| {
        pattern
            .strip_prefix("*.")
            .map_or(pattern == host, |suffix| {
                host.strip_suffix(suffix)
                    .is_some_and(|label| label.ends_with('.') && label.len() > 1)
            })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{BudgetSettings, Fetch, KeyExchange, Timeouts, UpstreamSettings, prefixes};

    fn secs(n: u64) -> HumanDuration {
        HumanDuration(Duration::from_secs(n))
    }

    #[test]
    fn an_upstream_prefix_matches_at_a_boundary() {
        assert!(prefixes("https://a.example", "https://a.example"));
        assert!(prefixes("https://a.example", "https://a.example/x/y"));
        assert!(prefixes("https://a.example", "https://a.example?q"));
        assert!(prefixes("https://a.example", "https://a.example:8443/x"));
        assert!(prefixes("HTTPS://A.example", "https://a.example/x"));
        assert!(!prefixes("https://a.example", "https://a.example.org/x"));
        assert!(!prefixes("https://a.example", "http://a.example/x"));
        assert!(!prefixes(
            "https://a.example:8443",
            "https://a.example:84430/"
        ));
        assert!(prefixes("https://a.example/x", "https://a.example/x/y"));
        assert!(!prefixes("https://a.example/x", "https://a.example/xy"));
        assert!(prefixes("https://a.example/x/", "https://a.example/x/y"));
        assert!(!prefixes("https://a.example/x/y", "https://a.example/x"));
    }

    #[test]
    fn an_upstream_prefix_with_an_ipv6_literal_matches_its_ports_and_paths() {
        assert!(prefixes("http://[2001:db8::1]", "http://[2001:db8::1]/x"));
        assert!(prefixes(
            "http://[2001:db8::1]",
            "http://[2001:db8::1]:8080/x"
        ));
        assert!(prefixes(
            "http://[2001:db8::1]:8080",
            "http://[2001:db8::1]:8080"
        ));
        assert!(!prefixes(
            "http://[2001:db8::1]:8080",
            "http://[2001:db8::1]:80800/"
        ));
        assert!(!prefixes("http://[2001:db8::1]", "http://[2001:db8::10]/x"));
        assert!(prefixes(
            "http://[2001:db8::1]/x",
            "http://[2001:db8::1]/x/y"
        ));
    }

    #[test]
    fn nat64_prefixes_and_ip_literal_redirect_hosts_are_checked() {
        let fetch = |nat64: &[&str], hosts: &[&str]| Fetch {
            nat64_prefixes: nat64
                .iter()
                .map(|p| crate::net::AddrPrefix::try_from((*p).to_owned()).unwrap())
                .collect(),
            redirect_hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            ..Fetch::default()
        };
        assert_eq!(
            fetch(
                &["64:ff9b:1::/96", "2001:db8::/32"],
                &["2001:db8::1", "192.0.2.1"]
            )
            .problems(),
            []
        );
        let keys = |fetch: Fetch| {
            fetch
                .problems()
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(fetch(&["2001:db8::/33", "10.0.0.0/8"], &[])),
            ["nat64_prefixes[0]", "nat64_prefixes[1]"]
        );
        assert_eq!(
            keys(fetch(
                &[],
                &["[2001:db8::1]", "2001:DB8::1", "2001:db8:0::1"]
            )),
            [
                "redirect_hosts[0]",
                "redirect_hosts[1]",
                "redirect_hosts[2]"
            ]
        );
    }

    #[test]
    fn an_upstream_takes_its_longest_prefix_and_inherits_the_rest() {
        let fetch = Fetch {
            upstreams: BTreeMap::from([
                (
                    "https://far.example".to_owned(),
                    UpstreamSettings {
                        connect_timeout: Some(secs(20)),
                        response_timeout: Some(secs(90)),
                        read_timeout: None,
                        key_exchange: None,
                        budget: None,
                    },
                ),
                (
                    "https://far.example/slow".to_owned(),
                    UpstreamSettings {
                        read_timeout: Some(secs(300)),
                        ..UpstreamSettings::default()
                    },
                ),
            ]),
            ..Fetch::default()
        };
        let cache = Timeouts {
            connect: Duration::from_secs(10),
            response: Duration::from_secs(30),
            read: Duration::from_secs(60),
        };
        assert_eq!(fetch.timeouts("https://near.example/a"), cache);
        assert_eq!(
            fetch.timeouts("https://far.example/a"),
            Timeouts {
                connect: Duration::from_secs(20),
                response: Duration::from_secs(90),
                ..cache
            }
        );
        // The longest prefix alone: what it leaves out is the cache's, not the shorter key's.
        assert_eq!(
            fetch.timeouts("https://far.example/slow/b"),
            Timeouts {
                read: Duration::from_secs(300),
                ..cache
            }
        );
    }

    #[test]
    fn an_upstream_may_be_held_to_post_quantum_key_exchange() {
        let fetch = Fetch {
            upstreams: BTreeMap::from([
                (
                    "https://pq.example".to_owned(),
                    UpstreamSettings {
                        key_exchange: Some(KeyExchange::PqOnly),
                        ..UpstreamSettings::default()
                    },
                ),
                (
                    "https://pq.example/slow".to_owned(),
                    UpstreamSettings {
                        read_timeout: Some(secs(300)),
                        ..UpstreamSettings::default()
                    },
                ),
            ]),
            ..Fetch::default()
        };
        assert!(fetch.problems().is_empty(), "{:?}", fetch.problems());
        assert_eq!(
            fetch.key_exchange("https://pq.example/a"),
            KeyExchange::PqOnly
        );
        // `[outbound]`'s, pq-first unless the process set another.
        assert_eq!(
            fetch.key_exchange("https://other.example/a"),
            cachedaddy_tls::outbound()
        );
        // The longest prefix alone, as for the timeouts.
        assert_eq!(
            fetch.key_exchange("https://pq.example/slow/b"),
            cachedaddy_tls::outbound()
        );
        let empty = Fetch {
            upstreams: BTreeMap::from([(
                "https://pq.example".to_owned(),
                UpstreamSettings::default(),
            )]),
            ..Fetch::default()
        };
        assert_eq!(
            empty.problems(),
            [(
                "upstreams.\"https://pq.example\"".to_owned(),
                "sets nothing: give connect_timeout, response_timeout, read_timeout, \
                 key_exchange or budget"
                    .to_owned()
            )]
        );
    }

    #[test]
    fn budgets_are_checked_and_shared_by_origin_and_figures() {
        let fetch = |budget: BudgetSettings| Fetch {
            upstreams: BTreeMap::from([(
                "https://api.example.org/v1".to_owned(),
                UpstreamSettings {
                    budget: Some(budget),
                    ..UpstreamSettings::default()
                },
            )]),
            ..Fetch::default()
        };
        let hourly = BudgetSettings {
            requests: Some(60),
            window: Some(HumanDuration(Duration::from_hours(1))),
            concurrent: Some(4),
        };
        let good = fetch(hourly);
        assert_eq!(good.problems(), []);
        let set = good
            .budget("https://api.example.org/v1/x")
            .unwrap()
            .budget("https://api.example.org:443")
            .unwrap();
        assert_eq!(set.scope, "https://api.example.org:443");
        assert_eq!(set.requests, Some((60, Duration::from_hours(1))));
        assert_eq!(set.concurrent, Some(4));
        assert_eq!(good.budget("https://api.example.org/v2"), None);
        // An empty table: no budget at all (the protocol's dropped too).
        let empty = BudgetSettings::default();
        assert_eq!(fetch(empty).problems(), []);
        assert_eq!(empty.budget("https://api.example.org:443"), None);
        let key = |key: &str| format!("upstreams.\"https://api.example.org/v1\".budget.{key}");
        for (budget, wrong, message) in [
            (
                BudgetSettings {
                    window: None,
                    ..hourly
                },
                "requests",
                "requests and window go together",
            ),
            (
                BudgetSettings {
                    requests: Some(0),
                    ..hourly
                },
                "requests",
                "must be at least 1",
            ),
            (
                BudgetSettings {
                    concurrent: Some(0),
                    ..hourly
                },
                "concurrent",
                "must be at least 1",
            ),
            (
                BudgetSettings {
                    window: Some(HumanDuration(Duration::from_millis(500))),
                    ..hourly
                },
                "window",
                "must be from 1s to 7d",
            ),
            (
                BudgetSettings {
                    window: Some(HumanDuration(Duration::from_hours(24 * 8))),
                    ..hourly
                },
                "window",
                "must be from 1s to 7d",
            ),
        ] {
            assert_eq!(
                fetch(budget).problems(),
                [(key(wrong), message.to_owned())],
                "{budget:?}"
            );
        }
    }

    #[test]
    fn the_user_agent_suffix_is_one_header_value() {
        let with = |suffix: &str| Fetch {
            user_agent_suffix: suffix.to_owned(),
            ..Fetch::default()
        };
        assert_eq!(with("(+mailto:ops@example.org)").problems(), []);
        for wrong in ["a\nb".to_owned(), "x".repeat(257)] {
            assert_eq!(
                with(&wrong).problems(),
                [(
                    "user_agent_suffix".to_owned(),
                    "must be at most 256 characters of visible ASCII and spaces".to_owned()
                )]
            );
        }
    }
}
