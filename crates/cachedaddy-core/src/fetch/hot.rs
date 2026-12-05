//! An entry in the hot index, with the response head its hits share.
//!
//! A hit used to build its response's fields from the entry's stored ones on every request:
//! each name and value parsed into a `HeaderMap`, the core's internal fields taken out, then the
//! `ETag`, `Last-Modified`, `Accept-Ranges` and `Content-Length` parsed and inserted. All of that
//! depends on the entry alone (and on whether the plan rewrites it, which changes the `ETag`), so
//! it is made once per entry, on its first hit, and each hit clones it and sets what changes
//! with time: `Cache-Control`.

use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use cachedaddy_api::{Entry, Plan};
use http::{HeaderMap, HeaderValue, header};

use crate::route::Route;

/// An entry as the hot index holds it.
#[derive(Debug)]
pub(crate) struct Hot {
    entry: Entry,
    /// The head of a full answer, made on first use: for a plan that does not rewrite the
    /// entry, and for one that does.
    heads: [OnceLock<ServedHead>; 2],
}

impl Hot {
    pub(crate) fn new(entry: Entry) -> Arc<Self> {
        Arc::new(Self {
            entry,
            heads: Default::default(),
        })
    }

    /// The entry, taken out if nothing else holds it, else copied.
    pub(crate) fn into_entry(this: Arc<Self>) -> Entry {
        Arc::try_unwrap(this).map_or_else(|this| this.entry.clone(), |hot| hot.entry)
    }

    /// The head of a full answer to a plan that rewrites the entry or does not.
    pub(crate) fn head(&self, rewritten: bool) -> &ServedHead {
        self.heads[usize::from(rewritten)].get_or_init(|| ServedHead::new(&self.entry, rewritten))
    }
}

impl Deref for Hot {
    type Target = Entry;

    fn deref(&self) -> &Entry {
        &self.entry
    }
}

impl PartialEq for Hot {
    fn eq(&self, other: &Self) -> bool {
        self.entry == other.entry
    }
}

impl Eq for Hot {}

/// What a full answer from an entry says, but for its `Cache-Control`.
#[derive(Debug)]
pub(crate) struct ServedHead {
    /// The entry's fields (none of the core's internal ones), a `Cache-Control` placeholder
    /// where the answer's goes, then `ETag`, `Last-Modified` (if stored), `Accept-Ranges` and
    /// `Content-Length`, then a hit's `Cache-Status`: the order a hit's fields go out in.
    pub(crate) headers: HeaderMap,
    /// Upstream's `Cache-Control`, its values joined, for the protocol's own.
    pub(crate) upstream_cache_control: Option<String>,
    /// The `ETag` served.
    pub(crate) etag: String,
}

impl ServedHead {
    /// The head made as a hit made it per request (see `serve_entry`).
    pub(crate) fn new(entry: &Entry, rewritten: bool) -> Self {
        let mut headers = super::served_headers(entry);
        let upstream_cache_control = super::cache_control::upstream_cache_control(&headers);
        headers.remove(header::CACHE_CONTROL);
        // Room for what a hit adds: the head is cloned with its capacity.
        headers.reserve(8);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(""));
        let etag = super::served_etag(entry, rewritten);
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, value);
        }
        if let Some(value) = entry
            .validators
            .last_modified
            .as_deref()
            .and_then(|v| HeaderValue::from_str(v).ok())
        {
            headers.insert(header::LAST_MODIFIED, value);
        }
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(entry.size));
        // A hit's `Cache-Status`, so a hit adds no field to its clone; the router replaces it
        // for any other answer from the entry (`crate::cache_status`).
        headers.insert(
            crate::cache_status::NAME.clone(),
            crate::cache_status::HIT.clone(),
        );
        Self {
            headers,
            upstream_cache_control,
            etag,
        }
    }
}

/// A full answer's fields from `entry`'s shared `head`: its `Cache-Control` for now, and a
/// `warning` (before `Content-Length`, where it always went).
pub(super) fn hit_headers(
    route: &Route,
    plan: &Plan,
    entry: &Entry,
    head: &ServedHead,
    warning: Option<&'static str>,
) -> HeaderMap {
    let mut headers = head.headers.clone();
    let upstream = head.upstream_cache_control.as_deref();
    if let Some(value) =
        super::cache_control::cache_control(route, plan, entry.fetched_at, upstream)
    {
        headers.insert(header::CACHE_CONTROL, value);
    } else {
        headers.remove(header::CACHE_CONTROL);
    }
    if let Some(warning) = warning {
        headers.remove(header::CONTENT_LENGTH);
        headers.insert(header::WARNING, HeaderValue::from_static(warning));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(entry.size));
    }
    headers
}

#[cfg(test)]
mod tests;
