//! A cache's `fetch` table: timeouts, redirects and where they may go, negative and stale
//! answers, rate-limit holds, headers, parallel parts, and each upstream's own settings, chosen
//! by URL prefix.

use std::collections::BTreeMap;
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration, Secret};
use cachedaddy_tls::KeyExchange;
use serde::{Deserialize, Serialize};

use super::BudgetSettings;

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
    /// The longest a request waits for room in its upstream's request budget; past it, held.
    pub budget_wait: HumanDuration,
    /// Added to the `User-Agent` sent upstream after a space: a contact, which some ask for.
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
    /// How long a part of an object fetched in parts may go without a byte before the same
    /// bytes are asked again beside it (twice at most per part), the first of the two to send
    /// carrying on; `0ms` never asks beside a part, which then waits out `read_timeout`.
    pub part_stall: HumanDuration,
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
    /// Its request budget, in place of the protocol's; an empty table sets none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSettings>,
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
            part_stall: HumanDuration(Duration::from_secs(10)),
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
        problems.extend(self.upstream_problems());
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

    /// The `upstreams` entry for `url`: the longest prefix of it.
    pub(super) fn upstream(&self, url: &str) -> Option<&UpstreamSettings> {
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
pub(super) fn prefix_problem(prefix: &str) -> Option<String> {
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

    use super::{Fetch, KeyExchange, Timeouts, UpstreamSettings, prefixes};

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
}
