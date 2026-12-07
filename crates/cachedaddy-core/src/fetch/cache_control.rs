//! The `Cache-Control` an answer goes out with: the protocol's, for what is left of the entry's
//! freshness, given upstream's.

use std::time::SystemTime;

use cachedaddy_api::{Class, Freshness, Plan};
use http::{HeaderMap, HeaderValue, header};

use crate::route::Route;

/// Replaces the upstream's `Cache-Control` in `headers` with the protocol's for an object of
/// `plan` fetched or revalidated at `fetched_at`: a mutable one is fresh for what is left of its
/// TTL (none when stale), an immutable one for good.
pub(super) fn set_cache_control(
    headers: &mut HeaderMap,
    route: &Route,
    plan: &Plan,
    fetched_at: SystemTime,
) {
    let upstream = upstream_cache_control(headers);
    let value = cache_control(route, plan, fetched_at, upstream.as_deref());
    headers.remove(header::CACHE_CONTROL);
    if let Some(value) = value {
        headers.insert(header::CACHE_CONTROL, value);
    }
}

/// Upstream's `Cache-Control` in `headers`, its values joined.
pub(super) fn upstream_cache_control(headers: &HeaderMap) -> Option<String> {
    let mut joined: Option<String> = None;
    for value in headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        match &mut joined {
            Some(joined) => {
                joined.push_str(", ");
                joined.push_str(value);
            }
            None => joined = Some(value.to_owned()),
        }
    }
    joined
}

/// The protocol's `Cache-Control` for an object of `plan` fetched or revalidated at
/// `fetched_at`, given upstream's.
pub(super) fn cache_control(
    route: &Route,
    plan: &Plan,
    fetched_at: SystemTime,
    upstream: Option<&str>,
) -> Option<HeaderValue> {
    let freshness = match plan.class {
        Class::Mutable { ttl } => Freshness::Remaining(
            fetched_at
                .checked_add(ttl)
                .and_then(|until| until.duration_since(SystemTime::now()).ok())
                .unwrap_or_default(),
        ),
        _ => Freshness::Immutable,
    };
    route
        .protocol
        .cache_control(plan, freshness, upstream)
        // The string's own buffer, not a copy of it: made for every hit.
        .and_then(|value| HeaderValue::from_maybe_shared(bytes::Bytes::from(value)).ok())
}
