//! The route table: which cache answers a Host and path (R16).

use std::collections::BTreeSet;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cachedaddy_api::{AuthScheme, CacheName, JobTokenValidator, Protocol};
use opentelemetry::KeyValue;

use crate::hashing::ConfigMap;
use crate::net::{AddrPrefix, Host, PathPrefix};
use crate::settings::{Docs, Fetch, HttpVersion};

/// One cache as the router sees it: where it answers, who may use it, and its protocol.
pub struct Route {
    /// Its name.
    pub name: CacheName,
    /// Its protocol's `type` (`npm`, `oci`...), the `ecosystem` of its metrics.
    pub ecosystem: String,
    /// The hostnames it answers to; more than one are aliases.
    pub hosts: Vec<Host>,
    /// The path it answers under on those hosts.
    pub path_prefix: PathPrefix,
    /// The listeners it answers on, by their configured addresses (what identifies a listener
    /// across a reload); `None` for every listener. On any other listener it does not exist: a
    /// request there routes as if it were not configured.
    pub listeners: Option<Vec<SocketAddr>>,
    /// Client address prefixes allowed, besides the listener's; empty allows all.
    pub allow: Vec<AddrPrefix>,
    /// The largest request body read, in bytes; larger gets 413.
    pub max_request_body: u64,
    /// The protocol plugin.
    pub protocol: Arc<dyn Protocol>,
    /// Its auth schemes by their `[[auth]]` names (the `scheme` of the auth metric); empty for
    /// anonymous access. A request passes when any allows it.
    pub auth: Vec<(String, Arc<dyn AuthScheme>)>,
    /// Client address prefixes whose requests without a credential are admitted as
    /// [`cachedaddy_api::Principal::ANONYMOUS`]; empty for none. Only with `auth`: a credential
    /// sent from them is still checked.
    pub anonymous_from: Vec<AddrPrefix>,
    /// Verifies the job tokens of its writes (the Actions cache); `None` refuses every write
    /// that carries a token, since tokens are never trusted unverified.
    pub validator: Option<Arc<dyn JobTokenValidator>>,
    /// How it talks to its upstreams.
    pub fetch: Fetch,
    /// Its minimum release age, if it holds versions back (see [`crate::min_age`]).
    pub min_age: Option<Arc<crate::min_age::Policy>>,
    /// Its version denylist, if it has one (see [`crate::deny`]).
    pub deny: Option<Arc<crate::deny::DenyList>>,
    /// The most bytes its uploads in progress may hold (a writing cache's); `None` for no cap.
    pub uploads_cap: Option<UploadsCap>,
    /// The HTTP versions offered by ALPN on its TLS listeners to clients whose SNI names one of
    /// its hosts; `None` leaves the listener's `tls.http_version`.
    pub http_version: Option<HttpVersion>,
    /// Its metrics' attributes, made on first use: `Labels::default()`.
    pub labels: Labels,
}

/// The most bytes a writing cache's uploads in progress may hold before it refuses a new
/// reservation. An upload in progress is never evicted, so without a cap a burst of large saves
/// could pin more than the cache's size and evict every committed entry to make room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UploadsCap {
    /// Over the whole cache; `None` for no cap.
    pub cache: Option<u64>,
    /// For each repository; `None` for no cap.
    pub repository: Option<u64>,
}

/// A route's `cache` and `ecosystem` metric attributes, made once. Their strings are
/// [`interned`], so the clones a request's counters and histograms take are copies of a pointer:
/// a shared reference count would be one cache line every core's requests write to. Also the
/// route's request counts, found once ([`crate::metrics::Tallies`]).
#[derive(Debug, Default)]
pub struct Labels {
    made: OnceLock<Made>,
    tally: crate::metrics::TallySlot,
}

#[derive(Debug)]
struct Made {
    attributes: [KeyValue; 2],
    /// The interned name and ecosystem: one pointer each per distinct string, for ever.
    names: (&'static str, &'static str),
}

/// `name`, kept for the life of the process: each distinct name is leaked once, the first time
/// it is seen, so configurations reloaded again and again leak no more than their names.
pub(crate) fn interned(name: &str) -> &'static str {
    static NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&kept) = names.get(name) {
        return kept;
    }
    let kept: &'static str = Box::leak(name.into());
    names.insert(kept);
    kept
}

impl Route {
    /// Its `cache` and `ecosystem` metric attributes.
    pub(crate) fn labels(&self) -> &[KeyValue; 2] {
        &self.made().attributes
    }

    /// The interned `cache` and `ecosystem` of [`Route::labels`]: equal strings are one pointer.
    pub(crate) fn label_names(&self) -> (&'static str, &'static str) {
        self.made().names
    }

    /// Where its request counts are kept, once found.
    pub(crate) fn tally_slot(&self) -> &crate::metrics::TallySlot {
        &self.labels.tally
    }

    fn made(&self) -> &Made {
        self.labels.made.get_or_init(|| {
            let cache = interned(self.name.as_str());
            let ecosystem = interned(self.ecosystem.as_str());
            Made {
                attributes: [
                    KeyValue::new("cache", cache),
                    KeyValue::new("ecosystem", ecosystem),
                ],
                names: (cache, ecosystem),
            }
        })
    }

    /// Whether it answers on the listener configured at `listener`.
    #[must_use]
    pub fn on(&self, listener: SocketAddr) -> bool {
        self.listeners
            .as_ref()
            .is_none_or(|listeners| listeners.contains(&listener))
    }
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("name", &self.name)
            .field("ecosystem", &self.ecosystem)
            .field("hosts", &self.hosts)
            .field("path_prefix", &self.path_prefix)
            .field("listeners", &self.listeners)
            .field("allow", &self.allow)
            .field("max_request_body", &self.max_request_body)
            .field("auth", &self.auth.len())
            .field("anonymous_from", &self.anonymous_from)
            .field("fetch", &self.fetch)
            .field("min_age", &self.min_age)
            .field("deny", &self.deny.as_ref().map(|d| d.tag().to_owned()))
            .field("uploads_cap", &self.uploads_cap)
            .field("http_version", &self.http_version)
            .finish_non_exhaustive()
    }
}

/// Every cache by host, each host's caches longest prefix first. Immutable: a reload builds a new
/// table and swaps it in whole.
#[derive(Debug)]
pub struct RouteTable {
    /// Fixed by the configuration (each cache's hosts): foldhash. A client's `Host` is only
    /// looked up, never added.
    by_host: ConfigMap<String, Vec<Arc<Route>>>,
    caches: usize,
    docs: Docs,
    /// The configured addresses of the TLS listeners, in the configuration's order: where a
    /// plain listener's `redirect_to_https` sends a client.
    secure: Vec<SocketAddr>,
    /// Whether a cache's answers carry `Cache-Status` (the top-level `cache_status`).
    cache_status: bool,
}

impl Default for RouteTable {
    /// No caches.
    fn default() -> Self {
        Self {
            by_host: ConfigMap::default(),
            caches: 0,
            docs: Docs::default(),
            secure: Vec::new(),
            cache_status: true,
        }
    }
}

impl RouteTable {
    /// Builds the table.
    ///
    /// # Errors
    ///
    /// If two caches claim one host and prefix; the configuration's validation already refuses
    /// that, so this is a bug guard.
    pub fn new(routes: Vec<Route>) -> Result<Self, String> {
        let mut by_host: ConfigMap<String, Vec<Arc<Route>>> = ConfigMap::default();
        let caches = routes.len();
        for route in routes {
            let route = Arc::new(route);
            for host in &route.hosts {
                let entries = by_host.entry(host.as_str().to_owned()).or_default();
                if let Some(other) = entries
                    .iter()
                    .find(|other| other.path_prefix == route.path_prefix)
                {
                    return Err(format!(
                        "{host}{} is both cache {} and cache {}",
                        route.path_prefix, other.name, route.name
                    ));
                }
                entries.push(Arc::clone(&route));
            }
        }
        for entries in by_host.values_mut() {
            entries.sort_by_key(|route| std::cmp::Reverse(route.path_prefix.as_str().len()));
        }
        Ok(Self {
            by_host,
            caches,
            ..Self::default()
        })
    }

    /// The table serving the documents `docs` turns on (`[docs]`; every one by default).
    #[must_use]
    pub fn with_docs(mut self, docs: Docs) -> Self {
        self.docs = docs;
        self
    }

    /// The table with `secure` as the configured addresses of the TLS listeners.
    #[must_use]
    pub fn with_secure(mut self, secure: Vec<SocketAddr>) -> Self {
        self.secure = secure;
        self
    }

    /// The table with `cache_status` saying whether a cache's answers carry `Cache-Status` (on
    /// by default).
    #[must_use]
    pub fn with_cache_status(mut self, cache_status: bool) -> Self {
        self.cache_status = cache_status;
        self
    }

    /// Whether a cache's answers carry `Cache-Status`.
    #[must_use]
    pub fn cache_status(&self) -> bool {
        self.cache_status
    }

    /// The configured addresses of the TLS listeners.
    #[must_use]
    pub fn secure(&self) -> &[SocketAddr] {
        &self.secure
    }

    /// Which documents the client listeners serve.
    #[must_use]
    pub fn docs(&self) -> Docs {
        self.docs
    }

    /// The caches answering on `host` (a name as [`Authority::host`] gives it), longest prefix
    /// first; none for a host no cache names.
    #[must_use]
    pub fn on_host(&self, host: &str) -> &[Arc<Route>] {
        self.by_host.get(host).map_or(&[], Vec::as_slice)
    }

    /// [`RouteTable::on_host`], only the caches on the listener configured at `listener`.
    #[must_use]
    pub fn on_listener(&self, listener: SocketAddr, host: &str) -> Vec<&Arc<Route>> {
        self.on_host(host)
            .iter()
            .filter(|route| route.on(listener))
            .collect()
    }

    /// The cache for `host` (a name as [`Authority::host`] gives it) and `path` on the listener
    /// configured at `listener`, and the path below its prefix. A cache not on that listener is
    /// passed over as if it were not configured, so a shorter prefix on the same host may answer.
    #[must_use]
    pub fn route<'p>(
        &self,
        listener: SocketAddr,
        host: &str,
        path: &'p str,
    ) -> Option<(&Arc<Route>, &'p str)> {
        self.by_host.get(host)?.iter().find_map(|route| {
            if !route.on(listener) {
                return None;
            }
            route.path_prefix.strip(path).map(|rest| (route, rest))
        })
    }

    /// The hosts whose caches on the listener configured at `listener` take another HTTP version
    /// than `default` (the listener's `tls.http_version`): what its TLS offers by ALPN to a
    /// client whose SNI names one of them. The caches on one host agree (the configuration's
    /// check); were they not to, the longest prefix's would decide.
    #[must_use]
    pub fn http_overrides(&self, listener: SocketAddr, default: HttpVersion) -> Vec<String> {
        self.by_host
            .iter()
            .filter(|(_, routes)| {
                routes
                    .iter()
                    .find(|route| route.on(listener))
                    .is_some_and(|route| route.http_version.unwrap_or(default) != default)
            })
            .map(|(host, _)| host.clone())
            .collect()
    }

    /// The number of caches.
    #[must_use]
    pub fn len(&self) -> usize {
        self.caches
    }

    /// Whether there are no caches.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.caches == 0
    }
}

/// A request's authority (its `Host`, HTTP/2 `:authority` or a trusted proxy's forwarded host),
/// normalised once at the edge, for both the route and `base_url`, so that one name spelled
/// several ways is one name: the host lowercase, without one trailing dot, an IPv6 address in
/// its canonical form; the port dropped when it is the scheme's default (80 for `http`, 443 for
/// `https`), kept otherwise, since another port can be another public endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    host: String,
    port: Option<u16>,
}

impl Authority {
    /// Parses and normalises `text` as the authority of a request made with `scheme`. `None` if
    /// it has no host, a port that is not a number up to 65535, or an IPv6 address that does not
    /// parse. A non-ASCII name never gets here: hyper refuses one in an HTTP/2 authority, and a
    /// `Host` or forwarded host that is not visible ASCII is treated as absent; IDNs are routed
    /// by their ASCII (`xn--`) form, which is what clients send and what `hosts` holds.
    #[must_use]
    pub fn parse(text: &str, scheme: &str) -> Option<Self> {
        let (name, port) = if let Some(rest) = text.strip_prefix('[') {
            let (address, rest) = rest.split_once(']')?;
            let address: std::net::Ipv6Addr = address.parse().ok()?;
            let port = match rest {
                "" => None,
                _ => Some(rest.strip_prefix(':')?),
            };
            (address.to_string(), port)
        } else {
            let (name, port) = match text.rsplit_once(':') {
                Some((name, port)) => (name, Some(port)),
                None => (text, None),
            };
            if name.contains(':') {
                return None;
            }
            let name = name.strip_suffix('.').unwrap_or(name);
            (name.to_ascii_lowercase(), port)
        };
        if name.is_empty() {
            return None;
        }
        let port = match port {
            None | Some("") => None,
            Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => Some(port.parse().ok()?),
            Some(_) => return None,
        };
        let default = match scheme {
            "https" => 443,
            _ => 80,
        };
        Some(Self {
            host: name,
            port: port.filter(|&port| port != default),
        })
    }

    /// The host name, as the route table holds names: lowercase, without brackets.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The same port on another host: how a client reaches an alias of a cache through the
    /// listener it used.
    #[must_use]
    pub fn with_host(&self, host: &str) -> Self {
        Self {
            host: host.to_owned(),
            port: self.port,
        }
    }
}

impl Authority {
    /// Appends the authority to `out`, as [`fmt::Display`] writes it, without the formatting
    /// machinery: a hit's base URL is made of it.
    pub(crate) fn push_to(&self, out: &mut String) {
        if self.host.contains(':') {
            out.push('[');
            out.push_str(&self.host);
            out.push(']');
        } else {
            out.push_str(&self.host);
        }
        if let Some(port) = self.port {
            out.push(':');
            let mut digits = [0u8; 5];
            let mut at = digits.len();
            let mut n = port;
            loop {
                at -= 1;
                digits[at] = b'0' + u8::try_from(n % 10).unwrap_or(0);
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            out.extend(digits[at..].iter().map(|&digit| char::from(digit)));
        }
    }
}

impl fmt::Display for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        match self.port {
            Some(port) => write!(f, ":{port}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Authority, interned};

    #[test]
    fn an_authority_is_appended_as_displayed() {
        for (text, scheme) in [
            ("npm.example.org", "https"),
            ("npm.example.org:8443", "https"),
            ("npm.example.org:1", "http"),
            ("npm.example.org:65535", "http"),
            ("[2001:db8::1]:8080", "http"),
            ("[2001:db8::1]", "https"),
        ] {
            let authority = Authority::parse(text, scheme).unwrap();
            let mut out = String::from("x");
            authority.push_to(&mut out);
            assert_eq!(out, format!("x{authority}"), "{text}");
        }
    }

    #[test]
    fn a_name_is_kept_once() {
        let first = interned("npm-interned");
        let again = interned(&String::from("npm-interned"));
        assert_eq!(first, "npm-interned");
        assert!(std::ptr::eq(first, again));
        assert!(!std::ptr::eq(first, interned("pypi-interned")));
    }

    fn normal(text: &str, scheme: &str) -> Option<String> {
        Authority::parse(text, scheme).map(|a| a.to_string())
    }

    #[test]
    fn spellings_of_one_authority_are_one() {
        for spelling in [
            "npm.example.org",
            "NPM.Example.ORG",
            "npm.example.org.",
            "npm.example.org:80",
            "npm.example.org.:080",
            "npm.example.org:",
        ] {
            assert_eq!(
                normal(spelling, "http").as_deref(),
                Some("npm.example.org"),
                "{spelling}"
            );
        }
        assert_eq!(
            normal("NPM.example.org.:443", "https").as_deref(),
            Some("npm.example.org")
        );
        assert_eq!(
            normal("[2001:DB8:0:0::1]:443", "https").as_deref(),
            Some("[2001:db8::1]")
        );
        assert_eq!(
            Authority::parse("[2001:DB8::1]:8443", "https")
                .unwrap()
                .host(),
            "2001:db8::1"
        );
        assert_eq!(normal("192.0.2.1:80", "http").as_deref(), Some("192.0.2.1"));
    }

    #[test]
    fn other_ports_stay_distinct() {
        assert_eq!(
            normal("npm.example.org:8080", "http").as_deref(),
            Some("npm.example.org:8080")
        );
        assert_eq!(
            normal("npm.example.org:443", "http").as_deref(),
            Some("npm.example.org:443")
        );
        assert_eq!(
            normal("npm.example.org:80", "https").as_deref(),
            Some("npm.example.org:80")
        );
        assert_eq!(
            normal("[2001:db8::1]:8443", "https").as_deref(),
            Some("[2001:db8::1]:8443")
        );
    }

    #[test]
    fn malformed_authorities_are_none() {
        for text in [
            "",
            ":80",
            ".",
            "npm.example.org:65536",
            "npm.example.org:http",
            "2001:db8::1",
            "[2001:db8::1",
            "[2001:db8::1]x",
            "[fe80::1%25eth0]",
            "[npm.example.org]",
        ] {
            assert_eq!(normal(text, "http"), None, "{text:?}");
        }
    }
}
