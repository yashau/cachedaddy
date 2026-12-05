//! Fields: those an entry keeps from upstream's answer, those it is served with (its
//! validators and `ETag`, a streamed body's head), and a client's conditionals against them.

use std::time::SystemTime;

use cachedaddy_api::{Checksum, Entry, Headers, Method, Plan, Request, Validators};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};

use super::Inner;
use super::cache_control::set_cache_control;
use super::flight::Head;
use crate::body::Body;
use crate::route::Route;

/// Upstream fields stored with an entry and replayed to clients. Validators are kept apart, and
/// lengths and ranges are the core's. `cache-control` is served as the protocol words it from
/// the cache's own freshness ([`cachedaddy_api::Protocol::cache_control`]).
const STORED: [&str; 7] = [
    "cache-control",
    "content-type",
    "content-encoding",
    "content-language",
    "content-disposition",
    "docker-content-digest",
    "docker-distribution-api-version",
];

pub(super) fn length(value: u64) -> HeaderValue {
    HeaderValue::from(value)
}

/// The upstream fields an entry keeps.
/// The fields of an upstream answer kept with an entry: the core's [`STORED`], then the
/// protocol's own (`extra`, [`cachedaddy_api::Protocol::stored_fields`]).
pub(super) fn stored_headers(headers: &HeaderMap, extra: &[&str]) -> Headers {
    let mut stored = Headers::new();
    for name in STORED.iter().chain(extra) {
        for value in headers.get_all(*name) {
            if let Ok(value) = value.to_str() {
                stored.append(name, value);
            }
        }
    }
    stored
}

/// An entry's fields once an answer (a `304`, or a `HEAD` that matched) renewed it: each of the
/// protocol's own fields (`extra`) the answer carries replaces the stored one, as a `304`
/// updates a stored response (RFC 9111 4.3.4). A Hex repository signs its `x-hex-freshness`
/// again on every answer, and clients refuse a registry file whose signature has expired. Not
/// for a rewritten document, whose fields are the rewrite's.
pub(super) fn renewed_headers(stored: &Headers, answer: &HeaderMap, extra: &[&str]) -> Headers {
    let fresh: Vec<&str> = extra
        .iter()
        .copied()
        .filter(|name| answer.contains_key(*name))
        .collect();
    let mut headers = Headers::new();
    for (name, value) in stored.iter() {
        if !fresh.contains(&name) {
            headers.append(name, value);
        }
    }
    for (name, value) in stored_headers(answer, &fresh).iter() {
        if fresh.contains(&name) {
            headers.append(name, value);
        }
    }
    headers
}

/// The upstream fields an entry of a plan keeps: [`stored_headers`], without `content-encoding`
/// unless the plan is a compressible document. The cache asked for no coding, so the bytes are
/// the object itself, and a client that decoded them by a wrong `Content-Encoding` (a static
/// file server's for `.tar.gz`) would unpack the file it asked for.
pub(super) fn entry_headers(headers: &HeaderMap, extra: &[&str], coded: bool) -> Headers {
    let mut stored = Headers::new();
    for (name, value) in stored_headers(headers, extra).iter() {
        if coded || name != "content-encoding" {
            stored.append(name, value);
        }
    }
    stored
}

/// The fields of an upstream answer the protocol keeps with an entry of `plan`
/// ([`cachedaddy_api::Protocol::kept_headers`]).
pub(super) fn kept_headers(route: &Route, plan: &Plan, headers: &HeaderMap) -> Headers {
    let mut kept = Headers::new();
    for name in route.protocol.kept_headers(plan) {
        for value in headers.get_all(*name) {
            if let Ok(value) = value.to_str() {
                kept.append(name, value);
            }
        }
    }
    kept
}

/// `headers`, then each kept field it does not have already.
pub(super) fn with_kept(mut headers: Headers, kept: &Headers) -> Headers {
    let missing: Vec<(&str, &str)> = kept
        .iter()
        .filter(|(name, _)| headers.get(name).is_none())
        .collect();
    for (name, value) in missing {
        headers.append(name, value);
    }
    headers
}

pub(super) fn validators(headers: &HeaderMap) -> Validators {
    let text = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
            .map(str::to_owned)
    };
    Validators {
        etag: text(header::ETAG),
        last_modified: text(header::LAST_MODIFIED),
    }
}

/// The `ETag` served for an entry: upstream's, for its bytes unchanged; else one made of the
/// digest, which names the bytes exactly.
pub(super) fn served_etag(entry: &Entry, rewritten: bool) -> String {
    match &entry.validators.etag {
        Some(etag) if !rewritten => etag.clone(),
        _ => {
            let mut etag = String::with_capacity(73);
            etag.push_str("\"sha256-");
            entry.digest.push_hex(&mut etag);
            etag.push('"');
            etag
        }
    }
}

/// The fields of upstream's answer another replica streaming its body is sent: what an entry
/// stores (`content-encoding` too: the other replica drops it as this one does) and the
/// validators. Never upstream's other fields, such as a cookie.
fn forwarded(route: &Route, plan: &Plan, upstream: &HeaderMap) -> HeaderMap {
    let mut headers = header_map(&with_kept(
        stored_headers(upstream, route.protocol.stored_fields()),
        &kept_headers(route, plan, upstream),
    ));
    for name in [header::ETAG, header::LAST_MODIFIED] {
        if let Some(value) = upstream.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    headers
}

/// The head a body streamed from its spool is served with, from upstream's fields, and the
/// digests it is verified against.
pub(super) fn streaming_head(
    route: &Route,
    plan: &Plan,
    upstream: &HeaderMap,
    length: Option<u64>,
    checksums: Vec<Checksum>,
) -> Head {
    let coded = Inner::coded(route, plan);
    let mut headers = header_map(&with_kept(
        entry_headers(upstream, route.protocol.stored_fields(), coded),
        &kept_headers(route, plan, upstream),
    ));
    set_cache_control(&mut headers, route, plan, SystemTime::now());
    for name in [header::ETAG, header::LAST_MODIFIED] {
        if let Some(value) = upstream.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    if coded {
        // Served in a coding each client accepts, whole.
        headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    } else {
        // A range of this body is served with or without upstream's length: from the spool as
        // it lands, or once the whole body has arrived.
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    Head {
        headers,
        length,
        coded,
        forward: forwarded(route, plan, upstream),
        checksums,
    }
}

/// Whether a client's `If-None-Match` matches `etag` (weak comparison, RFC 9110 13.1.2).
pub(super) fn none_match(value: &str, etag: &str) -> bool {
    let bare = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    value.trim() == "*" || value.split(',').any(|tag| bare(tag) == bare(etag))
}

/// Whether an entry last modified at `last_modified` (its upstream's `Last-Modified`, kept for a
/// rewritten document too) is unchanged since a client's `If-Modified-Since` (RFC 9110 13.1.3):
/// its time is at or before the client's. A client's date that is not an HTTP-date, or is later
/// than now, is ignored, as is an entry with no `Last-Modified`.
pub(super) fn unmodified_since(last_modified: Option<&str>, since: &str) -> bool {
    let (Some(modified), Ok(since)) = (
        last_modified.and_then(|value| httpdate::parse_http_date(value).ok()),
        httpdate::parse_http_date(since.trim()),
    ) else {
        return false;
    };
    since <= SystemTime::now() && modified <= since
}

/// A `304` for `request` if its conditionals hold against `headers`, the fields a body still
/// arriving is served with: `If-None-Match` against their `ETag`, or, without it, a GET's or
/// HEAD's `If-Modified-Since` against their `Last-Modified`, as for a stored entry. The head is
/// known before the body, so the client waits for neither the rest of it nor its commit.
pub(super) fn streamed_not_modified(
    request: &Request,
    headers: &HeaderMap,
) -> Option<http::Response<Body>> {
    let field = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let holds = match request.headers.get("if-none-match") {
        Some(value) => field(header::ETAG).is_some_and(|etag| none_match(value, etag)),
        None => {
            matches!(request.method, Method::Get | Method::Head)
                && request
                    .headers
                    .get("if-modified-since")
                    .is_some_and(|since| unmodified_since(field(header::LAST_MODIFIED), since))
        }
    };
    if !holds {
        return None;
    }
    let mut headers = headers.clone();
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::ACCEPT_RANGES);
    let mut response = http::Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    *response.headers_mut() = headers;
    Some(response)
}

/// The fields an entry is served with: its stored ones but those the core keeps for itself
/// (`cachedaddy-*`: a coded variant's source, a filtered document's, an artefact's release
/// time), which are never served.
pub(super) fn served_headers(entry: &Entry) -> HeaderMap {
    let mut headers = header_map(&entry.headers);
    let internal: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("cachedaddy-"))
        .cloned()
        .collect();
    for name in internal {
        headers.remove(name);
    }
    headers
}

pub(super) fn header_map(headers: &Headers) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers.iter() {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.append(name, value);
        }
    }
    map
}
