//! Digests a fetch reads from another document of its cache
//! ([`cachedaddy_api::Protocol::checksum_documents`]): a Maven repository's `.sha512` file,
//! fetched through the cache like any client request for it, the packument an npm tarball's
//! `dist.integrity` is in, read only when it is stored or being fetched already, or a document
//! planned from another one ([`Class::Dependent`]: a conda package's shard, named by its subdir's
//! shard index, which is fetched as any dependency is). Each is read whole within the
//! memory cap and handed to [`cachedaddy_api::Protocol::document_checksums`] on a blocking-task
//! pool. A document not at hand leaves the object unverified by it; only a document that waits
//! on the fetch itself fails the fetch ([`super::waits`]).

use std::sync::Arc;

use bytes::BytesMut;
use cachedaddy_api::{
    ByteRange, Checksum, ChecksumDocument, Class, Document, EntryKey, Headers, Plan, Request,
};
use http::{StatusCode, header};
use http_body_util::BodyExt as _;
use tracing::{debug, error, warn};

use super::hot::Hot;
use super::memory::{Cached, Reservation};
use super::stream::next;
use super::waits::{Waiting, document_request, entry_key};
use super::{Inner, Lookup};
use crate::hashing::HashedKey;
use crate::route::Route;

/// The object a fetch is about to fetch, for its checksum documents.
pub(super) struct Wanted {
    pub(super) route: Arc<Route>,
    pub(super) request: Request,
    pub(super) plan: Plan,
    pub(super) key: EntryKey,
}

impl Inner {
    /// The digests the first of the object's checksum documents at hand names, if any. Run
    /// beside the object's own fetch, which waits for it only before its last byte. Why the
    /// fetch fails instead, when a document waits on the fetch itself ([`super::waits`]).
    pub(super) async fn document_checksums(
        self: Arc<Self>,
        job: Wanted,
    ) -> std::result::Result<Vec<Checksum>, String> {
        let job = &job;
        let route = &job.route;
        let protocol = &route.protocol;
        for source in protocol.checksum_documents(&job.request, &job.plan) {
            let Some((document, held)) = self.checksum_document(job, &source).await? else {
                continue;
            };
            let path = source.path.clone();
            let protocol = Arc::clone(protocol);
            let request = job.request.clone();
            let size = document.body.len() as u64;
            let read = self
                .heavy
                .run(size, move || {
                    protocol.document_checksums(&request, &source, document)
                })
                .await;
            drop(held);
            return Ok(match read {
                Ok(checksums) => {
                    if checksums.is_empty() {
                        debug!(cache = %route.name, key = %job.key.key, document = %path, "the checksum document names no digest of this object");
                    } else {
                        debug!(cache = %route.name, key = %job.key.key, document = %path, digests = checksums.len(), "verifying against a checksum document");
                    }
                    checksums
                }
                Err(error) => {
                    warn!(cache = %route.name, key = %job.key.key, %error, "reading a checksum document failed; the object is not verified by it");
                    Vec::new()
                }
            });
        }
        Ok(Vec::new())
    }

    /// Records that the job's fetch waits on the document at `key`, read for `source`; or, when
    /// that document waits, through other fetches, on this one, why the fetch fails (logged).
    fn wait_for<'a>(
        &'a self,
        job: &Wanted,
        source: &ChecksumDocument,
        key: &EntryKey,
    ) -> std::result::Result<Waiting<'a>, String> {
        self.wait_on(&job.key, key).ok_or_else(|| {
            let route = &job.route;
            error!(cache = %route.name, ecosystem = %route.ecosystem, key = %job.key.key, document = %source.path, waits_on = %key.key, "the protocol's checksum document waits, through other fetches, on this fetch itself; the fetch fails");
            format!(
                "the checksum document {} waits on this fetch itself",
                source.path
            )
        })
    }

    /// The document `source` names, whole, with the reservation holding its room; `None` when it
    /// is not at hand. Why the fetch fails instead, when the document waits on it.
    async fn checksum_document(
        self: &Arc<Self>,
        job: &Wanted,
        source: &ChecksumDocument,
    ) -> std::result::Result<Option<(Document, Vec<Reservation>)>, String> {
        let route = &job.route;
        let request = document_request(&job.request, source.path.clone(), source.headers.clone());
        let plan = match route.protocol.classify(&request) {
            // Planned from another document (a conda package's shard, named by its subdir's
            // shard index): that one is fetched as any request's dependency is.
            Ok(plan) if plan.class == Class::Dependent => {
                match self.resolved(job, source, &request).await? {
                    Some(plan) => plan,
                    None => return Ok(None),
                }
            }
            Ok(plan) if matches!(plan.class, Class::Immutable | Class::Mutable { .. }) => plan,
            Ok(plan) => {
                warn!(cache = %route.name, path = %source.path, class = ?plan.class, "a checksum document must be a cached document; skipped");
                return Ok(None);
            }
            Err(error) => {
                warn!(cache = %route.name, path = %source.path, %error, "a checksum document the protocol named does not classify; skipped");
                return Ok(None);
            }
        };
        let key = entry_key(route, &request, &plan);
        // Held while the document is read, so a fetch that would wait on this one sees it.
        let _waiting = self.wait_for(job, source, &key)?;
        Ok(self
            .read_checksum_document(job, source, request, plan, &key)
            .await)
    }

    /// The checksum document at `key`, for `request` planned as `plan`: read from storage, or
    /// served to the core as to a client; `None` when it is not at hand.
    async fn read_checksum_document(
        self: &Arc<Self>,
        job: &Wanted,
        source: &ChecksumDocument,
        request: Request,
        plan: Plan,
        key: &EntryKey,
    ) -> Option<(Document, Vec<Reservation>)> {
        let route = &job.route;
        let cache = route.name.as_str();
        let path = source.path.as_str();
        if !source.fetch {
            // A fetch leaves only after its commit: one in flight before the lookup and gone
            // after it committed (or failed) meanwhile, so the document is looked up again.
            let was_in_flight = self.in_flight(key).is_some();
            if let Some(found) = self.stored_document(cache, path, key).await {
                return Some(found);
            }
            // Not stored, but perhaps on its way: a client asked for it a moment before. That
            // fetch is joined, as a client would join it; none is started.
            if self.in_flight(key).is_none() {
                if was_in_flight && let Some(found) = self.stored_document(cache, path, key).await {
                    return Some(found);
                }
                debug!(cache, path, "the checksum document is not cached");
                return None;
            }
        }
        let response = match Arc::clone(self)
            .cached(Arc::clone(route), request, plan, Lookup::For("checksum"))
            .await
        {
            Ok(response) => response,
            Err(error) => {
                debug!(cache, path, %error, "no checksum document");
                return None;
            }
        };
        let status = response.status();
        if status != StatusCode::OK {
            debug!(cache, path, %status, "no checksum document");
            return None;
        }
        if response.headers().contains_key(header::CONTENT_ENCODING) {
            debug!(
                cache,
                path, "the checksum document is held in a coding; skipped"
            );
            return None;
        }
        let (parts, mut body) = response.into_parts();
        let mut headers = Headers::new();
        for (name, value) in &parts.headers {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        let mut whole = Whole::new(self, cache, path);
        while let Some(frame) = body.frame().await {
            match frame.map(http_body::Frame::into_data) {
                Ok(Ok(chunk)) => whole.push(&chunk)?,
                Ok(Err(_)) => {}
                Err(error) => {
                    debug!(cache, path, %error, "the checksum document failed as it was read");
                    return None;
                }
            }
        }
        Some(whole.finish(headers))
    }

    /// The plan of a checksum document classified [`Class::Dependent`], made from its
    /// dependency (fetched as for a client's request); `None` when that is out of reach, names
    /// nothing, or plans anything but a cached document. Why the fetch fails instead, when the
    /// dependency waits on it.
    async fn resolved(
        self: &Arc<Self>,
        job: &Wanted,
        source: &ChecksumDocument,
        request: &Request,
    ) -> std::result::Result<Option<Plan>, String> {
        let route = &job.route;
        let (cache, path) = (route.name.as_str(), source.path.as_str());
        // The dependency's key, for the wait on it; one that does not plan fails `resolve` too.
        let dependency = route.protocol.dependency(request).ok().and_then(|path| {
            let dependency = document_request(&job.request, path, Headers::new());
            let plan = route.protocol.classify(&dependency).ok()?;
            Some(entry_key(route, &dependency, &plan))
        });
        let _waiting = match &dependency {
            Some(key) => Some(self.wait_for(job, source, key)?),
            None => None,
        };
        Ok(match self.resolve(route, request).await {
            Ok(Ok(plan)) if matches!(plan.class, Class::Immutable | Class::Mutable { .. }) => {
                Some(plan)
            }
            Ok(Ok(plan)) => {
                warn!(cache, path, class = ?plan.class, "a checksum document must be a cached document; skipped");
                None
            }
            Ok(Err(answer)) => {
                debug!(cache, path, status = %answer.status(), "the checksum document's dependency is out of reach");
                None
            }
            Err(error) => {
                debug!(cache, path, %error, "no checksum document");
                None
            }
        })
    }

    /// The stored copy of the document at `key`, fresh or not, read from the blob store; `None`
    /// when there is none or it is held in a coding. Upstream is never asked.
    async fn stored_document(
        &self,
        cache: &str,
        path: &str,
        key: &EntryKey,
    ) -> Option<(Document, Vec<Reservation>)> {
        let entry = match self.lookup(&HashedKey::new(key.clone())).await {
            Ok(Some(Cached::Entry(entry))) => Hot::into_entry(entry),
            Ok(_) => return None,
            Err(error) => {
                warn!(cache, path, %error, "cannot look up a checksum document; the object is not verified by it");
                return None;
            }
        };
        if entry.headers.get("content-encoding").is_some() {
            debug!(
                cache,
                path, "the checksum document is held in a coding; skipped"
            );
            return None;
        }
        // Pinned while it is read, so an eviction leaves its blob alone; one that just ran may
        // have taken it.
        let (_pin, waited) = self
            .pins
            .pin(Some(&HashedKey::new(key.clone())), Some(entry.digest))
            .await;
        if waited {
            return None;
        }
        let mut stream = match self.blob.get(entry.digest, ByteRange::FULL).await {
            Ok(stream) => stream,
            Err(error) => {
                debug!(cache, path, %error, "the checksum document's blob cannot be read");
                return None;
            }
        };
        let mut whole = Whole::new(self, cache, path);
        while let Some(chunk) = next(&mut stream).await {
            match chunk {
                Ok(chunk) => whole.push(&chunk)?,
                Err(error) => {
                    debug!(cache, path, %error, "the checksum document failed as it was read");
                    return None;
                }
            }
        }
        Some(whole.finish(entry.headers))
    }
}

/// A document read whole, its room reserved from the memory cap as it grows: its size, since
/// [`cachedaddy_api::Protocol::document_checksums`] reads it without a copy of its own.
struct Whole<'a> {
    inner: &'a Inner,
    cache: &'a str,
    path: &'a str,
    held: Vec<Reservation>,
    bytes: BytesMut,
}

impl<'a> Whole<'a> {
    fn new(inner: &'a Inner, cache: &'a str, path: &'a str) -> Self {
        Self {
            inner,
            cache,
            path,
            held: Vec::new(),
            bytes: BytesMut::new(),
        }
    }

    /// Adds a chunk; `None` when the memory cap has no room for it.
    fn push(&mut self, chunk: &[u8]) -> Option<()> {
        let Some(reservation) = self.inner.memory.try_reserve(chunk.len() as u64) else {
            debug!(
                cache = self.cache,
                path = self.path,
                "no room in the memory cap for the checksum document; skipped"
            );
            return None;
        };
        self.held.push(reservation);
        self.bytes.extend_from_slice(chunk);
        Some(())
    }

    fn finish(self, headers: Headers) -> (Document, Vec<Reservation>) {
        let document = Document {
            headers,
            body: self.bytes.freeze(),
        };
        (document, self.held)
    }
}
