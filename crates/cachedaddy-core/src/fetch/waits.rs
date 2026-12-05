//! What a fetch's own work waits on: the checksum documents it reads beside its object
//! ([`super::checksums`]), and the documents those are planned from. A protocol that names the
//! object itself as one, or a document whose fetch in turn waits on this one, would have the
//! fetch wait on itself forever: its last byte waits for the document, which waits for the
//! fetch's last byte. That is a bug of the protocol's, refused here with a log line naming it.
//!
//! - **The object itself**, directly or as the document a checksum document is planned from, is
//!   seen before the fetch starts ([`refused`]): the request is answered
//!   500, and nothing is fetched.
//! - **A longer cycle** (a document whose fetch, through others, reads this object) is seen as
//!   the wait that would close it is about to begin ([`Inner::wait_on`]): every fetch records
//!   the documents it waits on, and a wait whose document leads back to the fetch is refused,
//!   failing that fetch rather than every fetch in the cycle hanging.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use bytes::Bytes;
use cachedaddy_api::{CacheKey, ChecksumDocument, Class, EntryKey, Headers, Method, Plan, Request};
use http::StatusCode;
use tracing::error;

use super::flight::{Flight, Settled};
use super::{Inner, Job};
use crate::route::Route;

/// The documents each fetch in flight waits on, by the fetch's key.
pub(super) type Waits = Mutex<HashMap<EntryKey, Vec<EntryKey>>>;

/// A fetch's wait on a document, recorded until it is dropped.
pub(super) struct Waiting<'a> {
    waits: &'a Waits,
    from: EntryKey,
    to: EntryKey,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(on) = waits.get_mut(&self.from) {
            if let Some(at) = on.iter().position(|key| *key == self.to) {
                on.swap_remove(at);
            }
            if on.is_empty() {
                waits.remove(&self.from);
            }
        }
    }
}

/// The entry a plan for `request` is stored as.
pub(super) fn entry_key(route: &Route, request: &Request, plan: &Plan) -> EntryKey {
    EntryKey {
        cache: route.name.clone(),
        key: if plan.rewrite {
            CacheKey::new(format!("{}#base={}", plan.key, request.base_url))
        } else {
            plan.key.clone()
        },
    }
}

/// The `GET` the core makes of the document at `path` for `request`.
pub(super) fn document_request(request: &Request, path: String, headers: Headers) -> Request {
    Request {
        method: Method::Get,
        path,
        query: None,
        headers,
        base_url: request.base_url.clone(),
        body: Bytes::new(),
    }
}

impl Inner {
    /// Records that the fetch of `from` waits on the document at `to`; `None`, recording
    /// nothing, when that would close a cycle: `to` is `from`, or the fetch of `to` waits,
    /// through others, on `from`.
    pub(super) fn wait_on(&self, from: &EntryKey, to: &EntryKey) -> Option<Waiting<'_>> {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = vec![to];
        let mut seen: Vec<&EntryKey> = Vec::new();
        while let Some(key) = next.pop() {
            if key == from {
                return None;
            }
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            if let Some(on) = waits.get(key) {
                next.extend(on);
            }
        }
        waits.entry(from.clone()).or_default().push(to.clone());
        Some(Waiting {
            waits: &self.waits,
            from: from.clone(),
            to: to.clone(),
        })
    }
}

/// Whether the job's fetch is refused before it starts: one of `documents`, its checksum
/// documents, is the job's own object, or is planned from it. If so, `flight` is settled with a
/// 500 and the protocol's bug logged.
pub(super) fn refused(flight: &Flight, job: &Job, documents: &[ChecksumDocument]) -> bool {
    let Some(document) = own_checksum_document(&job.route, &job.request, &job.key, documents)
    else {
        return false;
    };
    let route = &job.route;
    error!(cache = %route.name, ecosystem = %route.ecosystem, key = %job.key.key, %document, "the protocol names the object as its own checksum document; refused");
    flight.settle(Settled::Status(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "internal error: the protocol names {document} as this object's checksum document, \
             which is the object itself"
        )
        .into(),
    ));
    true
}

/// The path of the first of `documents`, the checksum documents of `request` (stored at `key`),
/// that is that object itself, or is planned from it; `None` when none is.
pub(super) fn own_checksum_document(
    route: &Route,
    request: &Request,
    key: &EntryKey,
    documents: &[ChecksumDocument],
) -> Option<String> {
    let protocol = &route.protocol;
    let own = |request: &Request, plan: &Plan| entry_key(route, request, plan) == *key;
    documents.iter().find_map(|source| {
        let document = document_request(request, source.path.clone(), source.headers.clone());
        let plan = protocol.classify(&document).ok()?;
        let named = match plan.class {
            Class::Immutable | Class::Mutable { .. } => own(&document, &plan),
            Class::Dependent => {
                let path = protocol.dependency(&document).ok()?;
                let dependency = document_request(request, path, Headers::new());
                let plan = protocol.classify(&dependency).ok()?;
                own(&dependency, &plan)
            }
            _ => false,
        };
        named.then(|| source.path.clone())
    })
}
