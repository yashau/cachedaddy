//! Holds on upstream origins that asked the cache to slow down.
//!
//! An upstream that answers 429 Too Many Requests, or 503 Service Unavailable with a
//! `Retry-After` (RFC 9110 15.5.20, 15.6.4, 10.2.3), is held: until the hold ends, no request
//! goes to that origin (scheme, host and port) from any cache. Stale copies are served meanwhile,
//! and misses are answered 503 with the `Retry-After` that is left, rather than sending the
//! origin more of what it refused.
//!
//! A hold is kept in this process and written to the metadata store as the state document
//! `hold/<origin>`, so replicas sharing the store honour it too: a replica reads an origin's
//! document before it sends to the origin, at most once per [`SHARED_RECHECK`], and a restarted
//! single node keeps honouring a `Retry-After` it was given before.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cachedaddy_api::MetadataStore;
use http::StatusCode;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::settings::Fetch;

/// How long a replica trusts what it last read of an origin's shared hold before it reads it
/// again; a hold another replica starts reaches this one within it.
pub(crate) const SHARED_RECHECK: Duration = Duration::from_secs(5);

/// Origins remembered at most; past it, those neither held nor read recently are forgotten.
const MAX_ORIGINS: usize = 4096;

/// The state document key of `origin`'s hold.
fn state_key(origin: &str) -> String {
    format!("hold/{origin}")
}

/// The origin a hold is kept for: `scheme://host:port`, lowercase, the port always written.
/// `None` for a URL that is not `http` or `https` with a host.
pub(crate) fn origin(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = uri.host()?.to_ascii_lowercase();
    Some(format!(
        "{scheme}://{host}:{}",
        uri.port_u16().unwrap_or(default)
    ))
}

/// A `Retry-After` value as a delay from `now`: delay-seconds, or an HTTP-date (RFC 9110
/// 10.2.3). `None` when it is neither, or names no time after `now`.
#[must_use]
pub(crate) fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // A number too large for a u64 is a very long time.
        Duration::from_secs(value.parse::<u64>().unwrap_or(u64::MAX))
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(now)
            .ok()?
    };
    (!delay.is_zero()).then_some(delay)
}

/// How long an answer with `status` and `retry_after` (the field's value, if sent) holds its
/// origin under `fetch`, or `None` for no hold: a 429 holds for its `Retry-After`, else for
/// `rate_limit_hold`; a 503 only with a `Retry-After`; either at most `max_hold`, and nothing
/// when that is `0ms`.
#[must_use]
pub(crate) fn hold_for(
    status: StatusCode,
    retry_after_value: Option<&str>,
    now: SystemTime,
    fetch: &Fetch,
) -> Option<Duration> {
    let max = fetch.max_hold.0;
    if max.is_zero() {
        return None;
    }
    let asked = retry_after_value.and_then(|value| retry_after(value, now));
    let hold = match status {
        StatusCode::TOO_MANY_REQUESTS => asked.unwrap_or(fetch.rate_limit_hold.0),
        StatusCode::SERVICE_UNAVAILABLE => asked?,
        _ => return None,
    };
    let hold = hold.min(max);
    (!hold.is_zero()).then_some(hold)
}

/// Encodes a hold's end for its state document: nanoseconds since the Unix epoch, in decimal.
fn encode(until: SystemTime) -> Bytes {
    let nanos = until
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    Bytes::from(nanos.to_string())
}

/// Decodes a hold's state document; `None` if it is not one.
fn decode(value: &[u8]) -> Option<SystemTime> {
    let nanos: u64 = std::str::from_utf8(value).ok()?.trim().parse().ok()?;
    UNIX_EPOCH.checked_add(Duration::from_nanos(nanos))
}

/// What this process knows of an origin's hold.
#[derive(Debug, Clone, Copy)]
struct Known {
    /// When its hold ends, if one was seen.
    until: Option<SystemTime>,
    /// When the shared document was last read (or written).
    checked: Instant,
}

/// The holds on upstream origins, in this process and in the metadata store.
pub(crate) struct Holds {
    /// Where holds are shared; `None` keeps them in this process alone.
    metadata: Option<Arc<dyn MetadataStore>>,
    known: Mutex<HashMap<String, Known>>,
}

impl std::fmt::Debug for Holds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Holds").finish_non_exhaustive()
    }
}

impl Holds {
    pub(crate) fn new(metadata: Option<Arc<dyn MetadataStore>>) -> Self {
        Self {
            metadata,
            known: Mutex::new(HashMap::new()),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<String, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// When `origin`'s hold ends, if it is held now: as this process knows it, or, once what it
    /// read is older than [`SHARED_RECHECK`], as the metadata store has it. A store that cannot
    /// be read holds nothing (the origin is asked as usual), and is not asked again before the
    /// recheck.
    pub(crate) async fn held(&self, origin: &str) -> Option<SystemTime> {
        let now = SystemTime::now();
        if let Some(known) = self.known().get(origin) {
            if known.until.is_some_and(|until| until > now) {
                return known.until;
            }
            if known.checked.elapsed() < SHARED_RECHECK {
                return None;
            }
        }
        let Some(metadata) = &self.metadata else {
            return None;
        };
        let shared = match metadata.state(state_key(origin)).await {
            Ok(value) => value.as_deref().and_then(decode),
            Err(error) => {
                debug!(%origin, %error, "cannot read the upstream's shared hold; asking it");
                None
            }
        };
        let mut known = self.known();
        if known.len() >= MAX_ORIGINS {
            known.retain(|_, k| {
                k.until.is_some_and(|until| until > now) || k.checked.elapsed() < SHARED_RECHECK
            });
        }
        let slot = known.entry(origin.to_owned()).or_insert(Known {
            until: None,
            checked: Instant::now(),
        });
        slot.checked = Instant::now();
        slot.until = slot.until.max(shared);
        slot.until.filter(|until| *until > now)
    }

    /// Holds `origin` until `until`, here and in the metadata store, unless it is held as long
    /// already. Says whether the hold is new or longer than the one known.
    pub(crate) async fn hold(&self, origin: &str, until: SystemTime) -> bool {
        {
            let mut known = self.known();
            let slot = known.entry(origin.to_owned()).or_insert(Known {
                until: None,
                checked: Instant::now(),
            });
            if slot.until.is_some_and(|known| known >= until) {
                return false;
            }
            slot.until = Some(until);
            slot.checked = Instant::now();
        }
        if let Some(metadata) = &self.metadata
            && let Err(error) = metadata.put_state(state_key(origin), encode(until)).await
        {
            warn!(%origin, %error, "cannot share the upstream's hold with other replicas; it holds here");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use http::StatusCode;

    use super::{decode, encode, hold_for, origin, retry_after};
    use cachedaddy_api::HumanDuration;

    use crate::settings::Fetch;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        // 1994-11-06T08:49:37Z, RFC 9110's example date.
        let now = at(784_111_777);
        assert_eq!(retry_after("120", now), Some(Duration::from_secs(120)));
        assert_eq!(retry_after(" 7 ", now), Some(Duration::from_secs(7)));
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:50:07 GMT", now),
            Some(Duration::from_secs(30))
        );
        // RFC 850 and asctime forms are HTTP-dates too.
        assert_eq!(
            retry_after("Sunday, 06-Nov-94 08:50:37 GMT", now),
            Some(Duration::from_mins(1))
        );
        // Nothing to wait for, or not a value at all.
        assert_eq!(retry_after("0", now), None);
        assert_eq!(retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now), None);
        assert_eq!(retry_after("Sat, 05 Nov 1994 08:49:37 GMT", now), None);
        assert_eq!(retry_after("-5", now), None);
        assert_eq!(retry_after("1.5", now), None);
        assert_eq!(retry_after("soon", now), None);
        assert_eq!(retry_after("", now), None);
        assert_eq!(
            retry_after("99999999999999999999999", now),
            Some(Duration::from_secs(u64::MAX))
        );
    }

    #[test]
    fn holds_follow_429_and_503_with_retry_after() {
        let now = at(1_000_000);
        let fetch = Fetch::default();
        let hold = |status, value| hold_for(status, value, now, &fetch);
        assert_eq!(
            hold(StatusCode::TOO_MANY_REQUESTS, Some("30")),
            Some(Duration::from_secs(30))
        );
        // A 429 without one holds for `rate_limit_hold`.
        assert_eq!(
            hold(StatusCode::TOO_MANY_REQUESTS, None),
            Some(Duration::from_mins(1))
        );
        assert_eq!(
            hold(StatusCode::TOO_MANY_REQUESTS, Some("later")),
            Some(Duration::from_mins(1))
        );
        assert_eq!(
            hold(StatusCode::SERVICE_UNAVAILABLE, Some("12")),
            Some(Duration::from_secs(12))
        );
        // A plain 503 is an ordinary failure, and other statuses never hold.
        assert_eq!(hold(StatusCode::SERVICE_UNAVAILABLE, None), None);
        assert_eq!(hold(StatusCode::BAD_GATEWAY, Some("30")), None);
        assert_eq!(hold(StatusCode::OK, Some("30")), None);
        // At most `max_hold`.
        assert_eq!(
            hold(StatusCode::TOO_MANY_REQUESTS, Some("86400")),
            Some(Duration::from_hours(1))
        );
        // `max_hold = "0ms"` turns holds off.
        let off = Fetch {
            max_hold: HumanDuration(Duration::ZERO),
            ..Fetch::default()
        };
        assert_eq!(
            hold_for(StatusCode::TOO_MANY_REQUESTS, Some("30"), now, &off),
            None
        );
        let none = Fetch {
            rate_limit_hold: HumanDuration(Duration::ZERO),
            ..Fetch::default()
        };
        assert_eq!(
            hold_for(StatusCode::TOO_MANY_REQUESTS, None, now, &none),
            None
        );
    }

    #[test]
    fn origins_are_scheme_host_and_port() {
        assert_eq!(
            origin("https://Registry.NPMJS.org/left-pad").as_deref(),
            Some("https://registry.npmjs.org:443")
        );
        assert_eq!(
            origin("http://mirror.example:8080/x?y").as_deref(),
            Some("http://mirror.example:8080")
        );
        assert_eq!(origin("http://[::1]/x").as_deref(), Some("http://[::1]:80"));
        assert_eq!(origin("ftp://example.org/x"), None);
        assert_eq!(origin("/relative"), None);
    }

    #[test]
    fn shared_documents_round_trip() {
        let until = UNIX_EPOCH + Duration::from_nanos(1_764_000_000_123_456_789);
        assert_eq!(decode(&encode(until)), Some(until));
        assert_eq!(decode(b"not a time"), None);
    }
}
