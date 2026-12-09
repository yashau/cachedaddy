//! The configuration the core reads: listeners, the admin listener, the spool, touches and each
//! cache's `fetch` table. The binary's configuration embeds these tables as they are.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{HumanDuration, InstanceName, Secret};
pub use cachedaddy_tls::KeyExchange;
use serde::{Deserialize, Serialize};

use crate::net::AddrPrefix;

mod eviction;
mod fetch;
mod listener;
mod upstreams;

pub use eviction::{Eviction, SpaceMark};
use fetch::prefix_problem;
pub use fetch::{
    Fetch, MAX_PARTS, MAX_REDIRECTS, MIN_PART_SIZE, Timeouts, UpstreamSettings, host_matches,
};
pub use listener::{
    AuthFailures, ForwardedHeaders, HttpVersion, Listener, Outbound, Tls, TlsSource,
};
pub use upstreams::{BudgetSettings, MAX_BUDGET_WINDOW};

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

/// `[internal]`: the listener other replicas stream in-flight fetches from (the docs,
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
    /// Whether connections from other replicas go to the kernel's TLS after the handshake, as
    /// a listener's `tls.kernel`; default on.
    #[serde(default = "listener::yes")]
    pub kernel: bool,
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
    /// Which access lines its level passes it ships (each counts at its status's level): decided
    /// before a line is queued, and those left out are counted
    /// (`cachedaddy.exporter.access_filtered`). Other log lines follow the exporter's level alone.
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

/// `[docs]`: the documents a deployment serves about itself, each on by default (the docs,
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
