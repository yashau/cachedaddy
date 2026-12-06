//! Requests planned from another document of their cache ([`Class::Dependent`]): a Composer
//! dist mirror's archive, whose origin is in its package's metadata. The document is served to
//! the fetcher as to any client (looked up, coalesced, revalidated, stale on upstream failure),
//! and the plan is made from it on the protocol's side; that plan is then served as if the
//! request had been classified so. A dependency out of reach (not found, refused, failed with
//! nothing cached) answers the client, unless the protocol has a plan without it
//! ([`cachedaddy_api::Protocol::unresolved`]). A dependency not found, or naming no such object,
//! gives way to the protocol's fallback document when it has one
//! ([`cachedaddy_api::Protocol::fallback_dependency`]). A request the protocol serves as another
//! path ([`cachedaddy_api::Protocol::resolves_to_path`]: a Composer dist URL without a version)
//! is served as that path, from the top, so it is judged, planned and stored as that path is.
//!
//! What the plan is made from (the docs, *Client writes and uploads*, *Dependent*):
//! - **The document's digest**, for a protocol that plans from it alone
//!   ([`cachedaddy_api::Protocol::resolves_by_digest`]: a database's detached signature, keyed by
//!   the database it signs): the SHA-256 its entry was stored under, computed once as it was
//!   written. No byte of it is read and nothing is hashed, however often it is asked for.
//! - **Its bytes**, read whole within the memory cap and handed to
//!   [`cachedaddy_api::Protocol::resolve`] on a blocking-task pool. The requests waiting on one
//!   document at once share one read of it, and one reservation of its room. What each request
//!   was resolved to is kept while the document's entry is the same ([`super::resolved`]), so
//!   a warm request reads nothing.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{
    CacheKey, Class, Digest, Document, EntryKey, Error, Headers, Method, Plan, Request, Result,
};
use http::{HeaderValue, StatusCode, header};
use http_body_util::BodyExt as _;
use sha2::{Digest as _, Sha256};
use tokio::sync::OnceCell;

use super::hot::Hot;
use super::memory::{Cached, Reservation};
use super::resolved::ResolvedKey;
use super::{Inner, Lookup, REWRITE_FACTOR, plain, with_outcome};
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::route::Route;

/// A plan, or the answer a client gets instead of one.
type Resolved<T> = Result<std::result::Result<T, Response>>;

/// A dependency read whole, with the reservations that hold its room and when the entry it was
/// read from was fetched (`None` when it was read from a fetch): shared by the requests that
/// waited on it at once, its room held until the last of them is done with it.
type Read = Arc<(Document, Vec<Reservation>, Option<SystemTime>)>;

/// The reads of dependencies going on, by the dependency's entry: a request for a document
/// being read joins its read.
pub(super) type Reads = std::sync::Mutex<HashMap<EntryKey, Arc<OnceCell<Got<Read>>>>>;

/// A dependency, or why it is out of reach.
type Got<T> = std::result::Result<T, Unread>;

/// Why a dependency is out of reach: what each request that waited on it answers.
#[derive(Debug, Clone)]
pub(super) enum Unread {
    /// Not found upstream (404, 410): 404, unless the protocol has a plan without it.
    NotFound,
    /// The answer the client gets: the dependency failed upstream, was held, or cannot be read.
    Answer {
        status: StatusCode,
        message: Arc<str>,
        retry_after: Option<HeaderValue>,
    },
    /// The lookup itself failed.
    Failed(Arc<Error>),
}

impl Unread {
    /// The 502 for the dependency at `path`, which `why`.
    fn bad_gateway(path: &str, why: &str) -> Self {
        Self::Answer {
            status: StatusCode::BAD_GATEWAY,
            message: format!("bad gateway: the document this request depends on, {path}, {why}")
                .into(),
            retry_after: None,
        }
    }

    /// The client's answer, or the error the request fails with.
    fn answer<T>(self) -> Resolved<T> {
        match self {
            Self::NotFound => Err(Error::NotFound),
            Self::Answer {
                status,
                message,
                retry_after,
            } => {
                let mut answer = plain(status, &message);
                if let Some(retry_after) = retry_after {
                    answer
                        .headers_mut()
                        .insert(header::RETRY_AFTER, retry_after);
                }
                Ok(Err(with_outcome(answer, "error", None)))
            }
            Self::Failed(error) => Err(again(&error)),
        }
    }
}

/// `error` again, for each request that waited on one lookup.
fn again(error: &Error) -> Error {
    match error {
        Error::NotFound => Error::NotFound,
        Error::Invalid(why) => Error::Invalid(why.clone()),
        Error::Unsupported(why) => Error::Unsupported(why.clone()),
        Error::Unauthenticated(why) => Error::Unauthenticated(why.clone()),
        Error::Unavailable(why) => Error::Unavailable(why.clone()),
        Error::Io(error) => Error::Io(std::io::Error::new(error.kind(), error.to_string())),
        Error::Other(error) => Error::Other(error.to_string().into()),
    }
}

/// A protocol broke the contract of [`Class::Dependent`]: answered 500 and logged.
fn broken(message: String) -> Error {
    Error::Other(message.into())
}

/// What a request classified [`Class::Dependent`] is served as.
#[derive(Debug, Clone)]
pub(super) enum Resolution {
    /// The plan made from its dependency.
    Plan(Plan),
    /// Another path of its cache, served in its place as if the client had asked for it.
    Path(String),
}

/// What a plan is made from.
enum Source {
    /// The SHA-256 of the document's bytes as served.
    Digest(Digest),
    /// The document, read whole.
    Read(Read),
    /// What the request was resolved to before, from the same document.
    Kept(Resolution),
}

impl Inner {
    /// The plan for `request`, classified [`Class::Dependent`], from its dependency; or the
    /// answer the client gets instead (the dependency failed upstream, or cannot be read). A
    /// dependency upstream does not have, or a document that names no such object, is
    /// [`Error::NotFound`]. A request the protocol serves as another path
    /// ([`cachedaddy_api::Protocol::resolves_to_path`]) cannot be planned here: only a client's
    /// request is served so ([`Inner::resolve_any`]).
    pub(super) async fn resolve(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
    ) -> Resolved<Plan> {
        match self.resolve_any(route, request).await? {
            Ok(Resolution::Plan(plan)) => Ok(Ok(plan)),
            Ok(Resolution::Path(path)) => Err(broken(format!(
                "{} is served as {path}, another path: only a client's request may be",
                request.path
            ))),
            Err(answer) => Ok(Err(answer)),
        }
    }

    /// What `request`, classified [`Class::Dependent`], is served as: a plan, or another path of
    /// its cache; from its dependency, or the fallback one when the first is not found or names
    /// no such object ([`cachedaddy_api::Protocol::fallback_dependency`]).
    pub(super) async fn resolve_any(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
    ) -> Resolved<Resolution> {
        let protocol = &route.protocol;
        let first = protocol.dependency(request)?;
        let Some(fallback) = protocol.fallback_dependency(request) else {
            return self.resolve_from(route, request, first, true).await;
        };
        match self.resolve_from(route, request, first, false).await {
            Err(Error::NotFound) => self.resolve_from(route, request, fallback, true).await,
            resolved => resolved,
        }
    }

    /// `request` served as `path`, the path its dependency named
    /// ([`cachedaddy_api::Protocol::resolve_path`]), from the top: classified, judged by the
    /// cache's `min_age` and `deny`, planned and stored as that path is.
    pub(super) async fn serve_as(
        self: Arc<Self>,
        route: Arc<Route>,
        mut request: Request,
        path: String,
    ) -> Result<Response> {
        let from = std::mem::replace(&mut request.path, path);
        let plan = route.protocol.classify(&request)?;
        if plan.class == Class::Dependent && route.protocol.resolves_to_path(&request) {
            return Err(broken(format!(
                "{from} is served as {}, which is served as another path in turn: only one may be",
                request.path
            )));
        }
        Box::pin(self.serve(route, request, plan)).await
    }

    /// What `request` is served as, from the document at `path`. Only the `last` document tried
    /// gives way to the protocol's plan without it ([`cachedaddy_api::Protocol::unresolved`]).
    async fn resolve_from(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        path: String,
        last: bool,
    ) -> Resolved<Resolution> {
        let protocol = &route.protocol;
        let dependency = Request {
            method: Method::Get,
            path,
            query: None,
            headers: Headers::new(),
            base_url: request.base_url.clone(),
            body: Bytes::new(),
        };
        let plan = protocol.classify(&dependency)?;
        if !matches!(plan.class, Class::Immutable | Class::Mutable { .. }) {
            return Err(broken(format!(
                "the document {} a request depends on is classified {:?}: only a cached document \
                 may be depended on",
                dependency.path, plan.class
            )));
        }
        let path = dependency.path.clone();
        let key = HashedKey::new(EntryKey {
            cache: route.name.clone(),
            key: if plan.rewrite {
                CacheKey::new(format!("{}#base={}", plan.key, dependency.base_url))
            } else {
                plan.key.clone()
            },
        });
        let to_path = protocol.resolves_to_path(request);
        // A rewritten document is stored as upstream sent it, not as it is served: its bytes
        // are read.
        let by_digest = !plan.rewrite && !to_path && protocol.resolves_by_digest(request);
        let kept = (!by_digest).then(|| ResolvedKey::new(&key, request));
        let source = match self
            .dependency_source(route, dependency, plan, &key, by_digest, kept.as_ref())
            .await
        {
            Ok(source) => source,
            Err(Unread::Failed(error)) => return Err(again(&error)),
            Err(Unread::NotFound) if !last => return Err(Error::NotFound),
            // Out of reach: the protocol's plan without it, if it has one.
            Err(unread) => {
                let Some(plan) = protocol.unresolved(request) else {
                    return unread.answer();
                };
                if plan.class == Class::Dependent {
                    return Err(broken(format!(
                        "the plan made without {path} depends on a document: only one may be \
                         depended on"
                    )));
                }
                return Ok(Ok(Resolution::Plan(plan)));
            }
        };
        let resolved = match source {
            Source::Digest(digest) => protocol
                .resolve_digest(request, &digest)
                .map(Resolution::Plan),
            Source::Kept(resolution) => Ok(resolution),
            Source::Read(read) => self
                .resolve_read(route, request, read, to_path, &key, kept)
                .await
                .map_err(|error| broken(format!("resolving from {path} failed: {error}")))?,
        };
        match resolved {
            Ok(Resolution::Plan(plan)) if plan.class == Class::Dependent => Err(broken(format!(
                "the plan made from {path} depends on another document: only one may be \
                 depended on"
            ))),
            Ok(Resolution::Path(served)) if !served.starts_with('/') => Err(broken(format!(
                "the path made from {path}, {served}, is not a path below the cache's prefix"
            ))),
            Ok(resolution) => Ok(Ok(resolution)),
            Err(Error::Invalid(why)) => {
                Unread::bad_gateway(&path, &format!("cannot be read: {why}")).answer()
            }
            Err(error) => Err(error),
        }
    }

    /// What the protocol resolves `request` to from the dependency `read` (under `key`), on the
    /// blocking pool; kept under `kept` when it is resolved and the bytes are its entry's
    /// ([`super::resolved`]). Fails when the work on it panicked.
    async fn resolve_read(
        &self,
        route: &Route,
        request: &Request,
        read: Read,
        to_path: bool,
        key: &HashedKey,
        kept: Option<ResolvedKey>,
    ) -> std::result::Result<Result<Resolution>, tokio::task::JoinError> {
        let protocol = Arc::clone(&route.protocol);
        let original = request.clone();
        let document = read.0.clone();
        let served_at = read.2;
        let size = document.body.len() as u64;
        let (digest, resolved) = self
            .heavy
            .run(size, move || {
                // Hashed here, off the runtime, so the resolution is kept against the bytes it
                // was made from.
                let digest = Digest::from_bytes(Sha256::digest(&document.body).into());
                let resolved = if to_path {
                    protocol
                        .resolve_path(&original, document)
                        .map(Resolution::Path)
                } else {
                    protocol.resolve(&original, document).map(Resolution::Plan)
                };
                (digest, resolved)
            })
            .await?;
        drop(read);
        if let (Some(kept), Ok(resolution)) = (kept, &resolved) {
            // A document just fetched is read as it streams to its commit.
            self.landed(key).await;
            let entry = match self.lookup(key).await {
                Ok(Some(Cached::Entry(entry))) => Some(entry),
                _ => None,
            };
            let entry = entry.as_deref().map(|hot| &**hot);
            self.resolved
                .keep(kept, entry, digest, served_at, resolution);
        }
        Ok(resolved)
    }

    /// What a plan is made from: the digest of the dependency's entry when the protocol plans
    /// `by_digest` and the entry gives it; what the request was resolved to before, `kept`
    /// under that key, while the dependency's entry is the one it was made from; otherwise the
    /// document read whole (shared with the requests reading it at once, when none is kept).
    async fn dependency_source(
        self: &Arc<Self>,
        route: &Arc<Route>,
        dependency: Request,
        plan: Plan,
        key: &HashedKey,
        by_digest: bool,
        kept: Option<&ResolvedKey>,
    ) -> Got<Source> {
        if by_digest
            && let Some(entry) = self
                .dependency_entry(route, dependency.clone(), plan.clone(), key)
                .await?
        {
            return Ok(Source::Digest(entry.digest));
        }
        if let Some(kept) = kept.filter(|kept| self.resolved.has(kept)) {
            return self.kept_or_read(route, dependency, plan, key, kept).await;
        }
        self.shared_read(route, dependency, plan, key)
            .await
            .map(Source::Read)
    }

    /// What `kept` was resolved to, if the dependency, once served, is still the entry it was
    /// resolved from; else the document as it was served, read whole (one serving of it either
    /// way: a document revalidated on every request is asked for once).
    async fn kept_or_read(
        self: &Arc<Self>,
        route: &Arc<Route>,
        dependency: Request,
        plan: Plan,
        key: &HashedKey,
        kept: &ResolvedKey,
    ) -> Got<Source> {
        let path = dependency.path.clone();
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                dependency,
                plan,
                Lookup::For("dependency"),
            )
            .await
            .map_err(|error| Unread::Failed(Arc::new(error)))?;
        answered(&path, &response)?;
        // Served from its entry, not from a fetch (whose bytes are new).
        if served_at(&response).is_some()
            && let Ok(Some(Cached::Entry(entry))) = self.lookup(key).await
            && let Some(resolution) = self.resolved.get(kept, &entry)
        {
            return Ok(Source::Kept(resolution));
        }
        self.read_served(&path, response).await.map(Source::Read)
    }

    /// [`Inner::read_whole`], with when the entry it was served from was fetched.
    async fn read_served(&self, path: &str, response: Response) -> Got<Read> {
        let at = served_at(&response);
        let (document, held) = self.read_whole(path, response).await?;
        Ok(Arc::new((document, held, at)))
    }

    /// The dependency's entry, once it is served (fresh, revalidated, or stale on upstream
    /// failure); `None` when there is no entry to take it from (its fetch stored nothing) or the
    /// entry is held in a coding, whose digest is not that of the bytes a client is served: then
    /// the document is read.
    async fn dependency_entry(
        self: &Arc<Self>,
        route: &Arc<Route>,
        dependency: Request,
        plan: Plan,
        key: &HashedKey,
    ) -> Got<Option<Arc<Hot>>> {
        let path = dependency.path.clone();
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                dependency,
                plan,
                Lookup::For("dependency"),
            )
            .await
            .map_err(|error| Unread::Failed(Arc::new(error)))?;
        answered(&path, &response)?;
        // Served from its entry; otherwise from a fetch, which leaves once it has committed.
        let stored = served_at(&response).is_some();
        drop(response);
        if !stored {
            self.landed(key).await;
        }
        match self.lookup(key).await {
            Ok(Some(Cached::Entry(entry))) if entry.headers.get("content-encoding").is_none() => {
                Ok(Some(entry))
            }
            Ok(_) => Ok(None),
            Err(error) => Err(Unread::Failed(Arc::new(error))),
        }
    }

    /// Waits until no fetch of `key` is in flight: each leaves only after its commit.
    async fn landed(&self, key: &EntryKey) {
        let mut left = self.left.subscribe();
        while self.in_flight(key).is_some() {
            // The sender lives in `self`: this only waits.
            let _ = left.changed().await;
        }
    }

    /// The dependency read whole: joined, if another request is reading it now.
    async fn shared_read(
        self: &Arc<Self>,
        route: &Arc<Route>,
        dependency: Request,
        plan: Plan,
        key: &EntryKey,
    ) -> Got<Read> {
        let cell = Arc::clone(
            self.dependencies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(key.clone())
                .or_default(),
        );
        // If the request reading it goes away first, a waiting one reads it instead.
        let read = cell
            .get_or_init(|| async {
                let path = dependency.path.clone();
                let response = Arc::clone(self)
                    .cached(
                        Arc::clone(route),
                        dependency,
                        plan,
                        Lookup::For("dependency"),
                    )
                    .await
                    .map_err(|error| Unread::Failed(Arc::new(error)))?;
                self.read_served(&path, response).await
            })
            .await
            .clone();
        // Done: a request from now on reads the document as it is then.
        let mut reads = self
            .dependencies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if reads
            .get(key)
            .is_some_and(|other| Arc::ptr_eq(other, &cell))
        {
            reads.remove(key);
        }
        read
    }

    /// The document at `path`, as `response` served it, read whole within the memory cap, with
    /// the reservations that hold its room; or the answer the client gets instead. A document
    /// upstream does not have is [`Error::NotFound`].
    pub(super) async fn read(
        &self,
        path: &str,
        response: Response,
    ) -> Resolved<(Document, Vec<Reservation>)> {
        match self.read_whole(path, response).await {
            Ok(read) => Ok(Ok(read)),
            Err(unread) => unread.answer(),
        }
    }

    /// [`Inner::read`], saying why the document is out of reach.
    async fn read_whole(
        &self,
        path: &str,
        response: Response,
    ) -> Got<(Document, Vec<Reservation>)> {
        answered(path, &response)?;
        let (parts, mut body) = response.into_parts();
        let mut headers = Headers::new();
        for (name, value) in &parts.headers {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        // Reserved as the document grows, as a rewrite's is: three times its size.
        let mut held = Vec::new();
        let mut reserved = 0u64;
        let mut whole = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let chunk = match frame {
                Ok(frame) => match frame.into_data() {
                    Ok(chunk) => chunk,
                    Err(_) => continue,
                },
                Err(error) => {
                    let why = format!("failed as it was read: {error}");
                    return Err(Unread::bad_gateway(path, &why));
                }
            };
            let needed = ((whole.len() + chunk.len()) as u64).saturating_mul(REWRITE_FACTOR);
            if needed > reserved {
                let Some(reservation) = self.memory.try_reserve(needed - reserved) else {
                    return Err(Unread::Answer {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        message: format!(
                            "service unavailable: the document this request depends on, {path}, \
                             is too large to read within the memory cap"
                        )
                        .into(),
                        retry_after: None,
                    });
                };
                held.push(reservation);
                reserved = needed;
            }
            whole.extend_from_slice(&chunk);
        }
        let document = Document {
            headers,
            body: whole.freeze(),
        };
        Ok((document, held))
    }
}

/// When the entry `response` was served from was fetched; `None` for an answer from a fetch.
fn served_at(response: &Response) -> Option<SystemTime> {
    response.body().note().served.as_ref()?.fetched_at
}

/// Whether `response` served the dependency at `path` whole and uncoded; else why it is out of
/// reach.
fn answered(path: &str, response: &Response) -> Got<()> {
    let status = response.status();
    if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
        return Err(Unread::NotFound);
    }
    // Its upstream is held: the client is told when to come back, as for the document.
    if status == StatusCode::SERVICE_UNAVAILABLE
        && let Some(retry_after) = response.headers().get(header::RETRY_AFTER)
    {
        return Err(Unread::Answer {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: format!(
                "service unavailable: the document this request depends on, {path}, is held \
                 upstream; try again later"
            )
            .into(),
            retry_after: Some(retry_after.clone()),
        });
    }
    if status != StatusCode::OK {
        return Err(Unread::bad_gateway(path, &format!("was answered {status}")));
    }
    if let Some(coding) = response.headers().get(header::CONTENT_ENCODING) {
        let why = format!(
            "is held in a coding the cache does not decode ({})",
            coding.to_str().unwrap_or_default()
        );
        return Err(Unread::bad_gateway(path, &why));
    }
    Ok(())
}
