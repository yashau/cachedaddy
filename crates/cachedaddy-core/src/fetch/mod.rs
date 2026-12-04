//! The fetcher: the core's [`Handler`]. Given a request and its plan it serves from storage,
//! revalidates, or fetches upstream, coalescing concurrent misses into one fetch (design.md, *A
//! request, end to end*, steps 5 to 9).
//!
//! - **Look up.** The hot index, then the metadata store. A fresh entry is served from the blob
//!   store, with ranges, HEAD and client conditionals, and touched in memory.
//! - **Miss or stale.** One fetch per key ([`flight`]): the first request starts it on its own
//!   task, so no client leaving cancels it; everyone else joins and reads the spool from byte 0.
//! - **Fetch.** The plan's upstreams in order ([`upstream`]), with the stale entry's validators.
//!   A 304 renews the entry; a 404 or 410 is remembered for the negative TTL; failure with a stale
//!   copy serves the copy, marked stale.
//! - **Tee and commit.** The body goes to a spool file, hashed as it lands, and every waiter
//!   reads it from there. Complete, it is checked against its length and expected digest; then
//!   put in the blob store from the spool, then recorded with `put_entry`.
//! - **Pins.** A fetch pins its key (and the entry it may renew), a client streaming from the
//!   blob store pins the entry and its blob, and a commit pins its digest from before the put to
//!   the hot index, so the evictor leaves them alone ([`crate::pins`]). A write that finds the
//!   disk full fails that fetch's commit, is counted, and wakes the evictor.

mod aged;
mod checksums;
mod coded;
mod coding;
mod dependent;
mod flight;
mod hold;
pub(crate) mod hygiene;
pub(crate) mod memory;
mod parts;
pub(crate) mod range;
mod remote;
mod spool;
pub(crate) mod stream;
pub(crate) mod upstream;
pub(crate) mod write;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{
    Acquired, Algorithm, BlobStore, BoxFuture, ByteRange, ByteStream, CacheKey, CacheName,
    Checksum, Class, Coordinator, Digest, Document, Entry, EntryKey, Error, Freshness, Headers,
    Lease, LeaseKey, MetadataStore, Method, Plan, Request, Result, Secret, UpstreamRequest,
    Validators,
};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use opentelemetry::KeyValue;
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::field::Empty;
use tracing::{Instrument as _, debug, error, info, info_span, warn};

use self::flight::{End, Flight, Guard, Head, Settled, State, Streaming};
use self::memory::{Cached, Memory, Missing};
use self::range::Wanted;
pub use self::remote::Endpoint;
use self::spool::Spool;
use self::stream::{next, unfold};
use self::upstream::{Answer, Client, Failure};
use crate::body::Body;
use crate::handler::{Handler, Outcome, Response, Served, Verbatim};
use crate::leases::{Holding, ReadMark, ReadMarks};
use crate::metrics::{CacheMetrics, Metrics};
use crate::pins::{Pin, Pins};
use crate::route::Route;
use crate::settings;
use crate::telemetry::SPANS;

/// Memory each fetch reserves while its body arrives: the client connection's read buffer and
/// the chunk on its way to the spool.
const FETCH_BUFFER: u64 = 512 * 1024;

/// The longest upstream body for a 404 or 410 that is passed on and remembered: an
/// explanation, not a page (GitHub's HTML 404 is 9 KB and is not kept).
const MAX_MISSING: usize = 4 * 1024;

/// How long a shutdown past its grace waits for the leases of the fetches it stopped to be
/// released.
const RELEASE_WAIT: Duration = Duration::from_secs(5);

/// The longest the hot index serves an entry without reading the metadata store again.
const RECHECK_MAX: Duration = Duration::from_mins(1);

/// How soon a fetch whose lease another replica holds asks again, at first; the wait doubles up
/// to [`HELD_POLL_MAX`].
const HELD_POLL: Duration = Duration::from_millis(50);

/// The longest wait between two asks for a lease another replica holds.
const HELD_POLL_MAX: Duration = Duration::from_secs(1);

/// The shortest wait between two renewals of a lease, so a coordinator that keeps failing is not
/// asked in a tight loop once the lease's expiry has passed.
const RENEW_FLOOR: Duration = Duration::from_millis(250);

/// Memory each client connection may hold, set aside for every listener's connection cap: its
/// request head, and a chunk of response body read and another queued to send.
const CONNECTION_BUFFER: u64 = 128 * 1024;

/// At most one warning per cache and upstream host this often, for failures answered with an
/// error because nothing was cached.
const WARN_EVERY: Duration = Duration::from_mins(1);

/// Warnings of one kind, at most one per cache and host every [`WARN_EVERY`]: when each was last
/// given, and how many there have been in that period (the first, and those left out).
#[derive(Debug, Default)]
pub(crate) struct Warned(Mutex<HashMap<(String, String), (Instant, u64)>>);

impl Warned {
    /// Whether a warning for `cache` and `host` is due now: if so, how many were left out since
    /// the last one given; `None` within the quiet period (this one is counted as left out).
    pub(crate) fn due(&self, cache: &str, host: &str) -> Option<u64> {
        let now = Instant::now();
        let mut warned = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let last = warned
            .entry((cache.to_owned(), host.to_owned()))
            .or_insert((now, 0));
        if last.1 > 0 && now < last.0 + WARN_EVERY {
            last.1 += 1;
            return None;
        }
        // The first warning for this host, or the first after the quiet period.
        let suppressed = last.1.saturating_sub(1);
        *last = (now, 1);
        Some(suppressed)
    }
}

/// Whose lookup a request served from the cache is, for the request counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// A client's request: counted in `cachedaddy.hits`, `cachedaddy.misses` and the other
    /// request counters.
    Client,
    /// A document the cache reads for another request, of `kind`: `dependency` (the document a
    /// [`Class::Dependent`] request is planned from), `release_time` (a listing dating an
    /// artefact, or a further document of release times) or `checksum` (a document naming a
    /// download's digest). Counted in `cachedaddy.lookups` alone, so each client request counts
    /// once in the request counters and a hit ratio from them is the clients'.
    For(&'static str),
}

/// What a lookup came to, as the request counters count it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Counted {
    Hit,
    Miss,
    Coalesced,
    Negative,
    Stale,
    Revalidation,
    NotModified,
    RevalidateTimeout,
}

impl Counted {
    /// Its `result` in `cachedaddy.lookups`.
    const fn name(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Coalesced => "coalesced",
            Self::Negative => "negative",
            Self::Stale => "stale",
            Self::Revalidation => "revalidation",
            Self::NotModified => "not_modified",
            Self::RevalidateTimeout => "revalidate_timeout",
        }
    }
}

/// How long an immutable object is fresh, for the `Cache-Control` of a document filtered from
/// one.
const IMMUTABLE_LEFT: Duration = cachedaddy_api::IMMUTABLE_MAX_AGE;

/// A rewrite holds the document, its parse and its result at once: this many times its size.
const REWRITE_FACTOR: u64 = 3;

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

/// The memory set aside for listeners' connection buffers: each listener's connection cap times
/// its largest request head and two body chunks.
#[must_use]
pub fn connection_memory(listeners: &[settings::Listener]) -> u64 {
    listeners
        .iter()
        .map(|l| l.max_connections as u64 * (l.max_header_size.0 + CONNECTION_BUFFER))
        .sum()
}

/// How a [`Fetcher`] is set up.
#[derive(Debug)]
pub struct Options {
    /// The spool directory (`[spool] path`).
    pub spool: PathBuf,
    /// The memory cap (`[limits] memory`).
    pub memory: u64,
    /// Memory set aside out of the cap before the index and buffers get any: the listeners'
    /// connection buffers ([`connection_memory`]). The metadata store's own is added.
    pub set_aside: u64,
    /// How often touches are flushed (`[touches] interval`).
    pub touch_interval: Duration,
    /// Roots to verify upstream TLS against; `None` for the Mozilla roots built in.
    pub upstream_roots: Option<rustls::RootCertStore>,
}

/// What the evictor shares with a [`Fetcher`].
pub(crate) struct EvictionParts {
    pub(crate) blob: Arc<dyn BlobStore>,
    pub(crate) metadata: Arc<dyn MetadataStore>,
    pub(crate) coordinator: Arc<dyn Coordinator>,
    pub(crate) pins: Arc<Pins>,
    pub(crate) memory: Arc<Memory>,
}

/// The request pipeline behind the router: hot index, coalescing, fetching, spooling, commit.
pub struct Fetcher {
    inner: Arc<Inner>,
    flusher: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fetcher")
            .field("spool", &self.inner.spool)
            .finish_non_exhaustive()
    }
}

struct Inner {
    blob: Arc<dyn BlobStore>,
    metadata: Arc<dyn MetadataStore>,
    coordinator: Arc<dyn Coordinator>,
    client: Client,
    memory: Arc<Memory>,
    flights: Mutex<HashMap<EntryKey, Arc<Flight>>>,
    /// Told each time a fetch leaves `flights`.
    left: watch::Sender<()>,
    pins: Arc<Pins>,
    /// The reads of blobs going on, marked on the coordinator once they last.
    reads: ReadMarks,
    spool: PathBuf,
    metrics: CacheMetrics,
    /// Upstream hosts' failures warned of, per cache.
    warned: Warned,
    stop: tokio::sync::Notify,
    /// How many leases of stopped fetches are being released on tasks of their own.
    releasing: watch::Sender<usize>,
    /// Derivations of coded variants that may run at once: half the CPUs, at least one.
    derivations: tokio::sync::Semaphore,
    /// What the minimum release age policy keeps across requests.
    aged: aged::AgedState,
    /// Streams fetches other replicas lead, when this one runs an internal listener.
    peer: OnceLock<crate::replica::Peer>,
    /// Makes every spool write fail with this error, to test a full disk.
    #[cfg(test)]
    spool_fault: Mutex<Option<std::io::ErrorKind>>,
}

impl Fetcher {
    /// A fetcher over these stores. Creates the spool directory and starts the task that
    /// flushes touches; call it within a Tokio runtime.
    ///
    /// # Errors
    ///
    /// If the spool directory cannot be created, or the memory cap leaves nothing once the set
    /// aside memory and the stores' own memory are counted.
    pub fn new(
        blob: Arc<dyn BlobStore>,
        metadata: Arc<dyn MetadataStore>,
        coordinator: Arc<dyn Coordinator>,
        metrics: &Metrics,
        options: Options,
    ) -> std::result::Result<Self, String> {
        std::fs::create_dir_all(&options.spool).map_err(|error| {
            format!(
                "cannot create the spool directory {}: {error}",
                options.spool.display()
            )
        })?;
        let memory = Memory::new(
            options.memory,
            options.set_aside + metadata.memory() + blob.memory(),
        )?;
        let client = Client::new(metrics.cache.clone(), options.upstream_roots)
            .with_holds(hold::Holds::new(Some(Arc::clone(&metadata))));
        let inner = Arc::new(Inner {
            blob,
            metadata,
            reads: ReadMarks::new(Arc::clone(&coordinator)),
            coordinator,
            client,
            memory,
            flights: Mutex::new(HashMap::new()),
            left: watch::Sender::new(()),
            pins: Pins::new(),
            spool: options.spool,
            metrics: metrics.cache.clone(),
            warned: Warned::default(),
            stop: tokio::sync::Notify::new(),
            releasing: watch::Sender::new(0),
            derivations: tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)),
            ),
            aged: aged::AgedState::default(),
            peer: OnceLock::new(),
            #[cfg(test)]
            spool_fault: Mutex::new(None),
        });
        let flusher = tokio::spawn(Arc::clone(&inner).flush_every(options.touch_interval));
        Ok(Self {
            inner,
            flusher: Mutex::new(Some(flusher)),
        })
    }

    /// Writes the touches collected so far to the metadata store, and says how many.
    ///
    /// # Errors
    ///
    /// The metadata store's; those touches are lost, which only makes eviction a little early.
    pub async fn flush(&self) -> Result<usize> {
        self.inner.flush().await
    }

    /// Streams between replicas (`[internal]`): from now on a fetch whose lease another replica
    /// holds streams that replica's fetch in flight from its internal endpoint, and the
    /// [`Endpoint`] returned serves this replica's fetches to the others (once
    /// [`crate::Server::start_internal`] listens with it). Call it once, before serving.
    ///
    /// # Errors
    ///
    /// If `internal` has no address other replicas can dial, its CA file cannot be read, or it
    /// was called before.
    pub fn stream_between_replicas(
        &self,
        internal: &settings::Internal,
    ) -> std::result::Result<Endpoint, String> {
        let endpoint = Endpoint::new(Arc::clone(&self.inner), internal)?;
        let peer = crate::replica::Peer::new(internal)?;
        self.inner
            .peer
            .set(peer)
            .map_err(|_| "streaming between replicas is set up already".to_owned())?;
        Ok(endpoint)
    }

    /// Stops the periodic flush and flushes once more: call it once the server has drained.
    pub async fn shutdown(&self) {
        self.inner.stop.notify_one();
        let flusher = self
            .flusher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(flusher) = flusher {
            let _ = flusher.await;
        }
        if let Err(error) = self.inner.flush().await {
            warn!(%error, "the last touches could not be written");
        }
    }

    /// Waits until no fetch is in flight: every body committed or refused.
    #[cfg(test)]
    pub(crate) async fn idle(&self) {
        self.inner.idle().await;
    }

    /// Whether a fetch of `key` is in flight.
    #[cfg(test)]
    pub(crate) fn fetching(&self, key: &EntryKey) -> bool {
        self.inner.in_flight(key).is_some()
    }

    /// The hot index's size: entries, bytes, and entries evicted so far.
    #[cfg(test)]
    pub(crate) fn index_stats(&self) -> (usize, u64, u64) {
        self.inner.memory.index_stats()
    }

    /// What the evictor shares with the fetcher: the stores, the pins and the hot index.
    pub(crate) fn eviction_parts(&self) -> EvictionParts {
        EvictionParts {
            blob: Arc::clone(&self.inner.blob),
            metadata: Arc::clone(&self.inner.metadata),
            coordinator: Arc::clone(&self.inner.coordinator),
            pins: Arc::clone(&self.inner.pins),
            memory: Arc::clone(&self.inner.memory),
        }
    }

    /// Whether the hot index holds `key`.
    #[cfg(test)]
    pub(crate) fn indexed(&self, key: &EntryKey) -> bool {
        self.inner.memory.get(key).is_some()
    }

    /// Makes every spool write fail with `fault` from now on, or none again.
    #[cfg(test)]
    pub(crate) fn fail_spool_writes(&self, fault: Option<std::io::ErrorKind>) {
        *self
            .inner
            .spool_fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = fault;
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) {
        if let Some(flusher) = self
            .flusher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            flusher.abort();
        }
    }
}

impl Handler for Fetcher {
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.serve(route, request, plan).await })
    }

    /// Every fetch in flight finished: committed, refused or failed. A fetch runs on after its
    /// clients have left or have every byte, until its entry is recorded.
    fn idle(&self) -> BoxFuture<'static, ()> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.idle().await })
    }

    fn abort(&self) -> BoxFuture<'static, usize> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.abort().await })
    }

    fn upload(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        body: ByteStream,
    ) -> BoxFuture<'static, Result<Response>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if plan.class != Class::Write {
                return Err(Error::Invalid("only a write's body is streamed".to_owned()));
            }
            inner.write(route, request, Some(body)).await
        })
    }
}

/// A plain-text response.
fn plain(status: StatusCode, message: &str) -> Response {
    let mut response = Response::new(Body::full(format!("{message}\n")));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// The answer a remembered 404 or 410 (or refusal) gives: upstream's own if it was kept, else
/// its message.
fn remembered(negative: &Cached) -> Response {
    let Cached::Negative {
        status,
        message,
        answer,
        ..
    } = negative
    else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "not a remembered status");
    };
    let status = StatusCode::from_u16(*status).unwrap_or(StatusCode::NOT_FOUND);
    match answer {
        Some(answer) => missing(status, answer),
        None => plain(
            status,
            message
                .as_deref()
                .unwrap_or("not found upstream (remembered)"),
        ),
    }
}

/// Upstream's own answer for a missing object, as it came: marked [`Verbatim`], so the
/// protocol's error wording leaves it alone.
fn missing(status: StatusCode, answer: &Missing) -> Response {
    let mut response = Response::new(Body::full(answer.body.clone()));
    *response.status_mut() = status;
    if let Some(content_type) = &answer.content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type.clone());
    }
    for (name, value) in &answer.fields {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response.extensions_mut().insert(Verbatim);
    response
}

/// Names the entry a cached answer is about, for its access line ([`Served`]).
fn with_served(
    mut response: Response,
    key: &EntryKey,
    fetched_at: Option<SystemTime>,
    stale_fetched_at: Option<SystemTime>,
) -> Response {
    response.extensions_mut().insert(Served {
        key: key.key.as_str().to_owned(),
        fetched_at,
        stale_fetched_at,
    });
    response
}

fn with_outcome(
    mut response: Response,
    result: &'static str,
    upstream: Option<Duration>,
) -> Response {
    response
        .extensions_mut()
        .insert(Outcome { result, upstream });
    response
}

/// Whether `entry`, stale under `plan`, may still be served stale at `now`: a mutable entry no
/// older than its TTL and the cache's `stale_if_error` (R19).
fn stale_allowed(route: &Route, plan: &Plan, entry: &Entry, now: SystemTime) -> bool {
    let Class::Mutable { ttl } = plan.class else {
        return false;
    };
    let limit = route.fetch.stale_if_error.0;
    !limit.is_zero()
        && entry
            .fetched_at
            .checked_add(ttl + limit)
            .is_some_and(|until| now <= until)
}

/// The longest `Retry-After` a client is told while an upstream is held, whatever is left of the
/// hold: clients that honour it (pip sleeps it before each retry) ask again within a minute, and
/// are answered at once while the hold lasts.
const MAX_CLIENT_RETRY_AFTER: u64 = 60;

/// A 503 for a request whose upstreams are held until `until`, with a `Retry-After` of the
/// whole seconds left (at least one), at most [`MAX_CLIENT_RETRY_AFTER`].
fn held_response(until: SystemTime, message: &str) -> Response {
    let left = until.duration_since(SystemTime::now()).unwrap_or_default();
    let seconds =
        (left.as_secs() + u64::from(left.subsec_nanos() > 0)).clamp(1, MAX_CLIENT_RETRY_AFTER);
    let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, message);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
}

fn length(value: u64) -> HeaderValue {
    HeaderValue::from(value)
}

fn attributes(route: &Route) -> [KeyValue; 2] {
    route.labels().clone()
}

/// The upstream fields an entry keeps.
/// The fields of an upstream answer kept with an entry: the core's [`STORED`], then the
/// protocol's own (`extra`, [`cachedaddy_api::Protocol::stored_fields`]).
fn stored_headers(headers: &HeaderMap, extra: &[&str]) -> Headers {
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
fn renewed_headers(stored: &Headers, answer: &HeaderMap, extra: &[&str]) -> Headers {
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
fn entry_headers(headers: &HeaderMap, extra: &[&str], coded: bool) -> Headers {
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
fn kept_headers(route: &Route, plan: &Plan, headers: &HeaderMap) -> Headers {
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
fn with_kept(mut headers: Headers, kept: &Headers) -> Headers {
    let missing: Vec<(&str, &str)> = kept
        .iter()
        .filter(|(name, _)| headers.get(name).is_none())
        .collect();
    for (name, value) in missing {
        headers.append(name, value);
    }
    headers
}

/// Every digest a fetched body must match: the plan's SHA-256, the job's (from the request and
/// a checksum document), and those the protocol reads from the answer's fields
/// ([`cachedaddy_api::Protocol::answer_checksums`]).
fn expected_checksums(job: &Job, answer: &HeaderMap) -> Vec<Checksum> {
    let mut fields = Headers::new();
    for (name, value) in answer {
        if let Ok(value) = value.to_str() {
            fields.append(name.as_str(), value);
        }
    }
    let mut all: Vec<Checksum> = job
        .plan
        .expected_digest
        .map(Checksum::from)
        .into_iter()
        .collect();
    for checksum in job
        .checksums
        .iter()
        .cloned()
        .chain(job.route.protocol.answer_checksums(&job.plan, &fields))
    {
        if !all.contains(&checksum) {
            all.push(checksum);
        }
    }
    all
}

/// `expected` and the digests the checksum documents being read for the job name, once read.
async fn with_later(
    job: &Job,
    mut expected: Vec<Checksum>,
    later: Option<JoinHandle<Vec<Checksum>>>,
) -> Vec<Checksum> {
    let Some(later) = later else {
        return expected;
    };
    match later.await {
        Ok(more) => {
            for checksum in more {
                if !expected.contains(&checksum) {
                    expected.push(checksum);
                }
            }
        }
        Err(error) => {
            warn!(cache = %job.route.name, key = %job.key.key, %error, "reading the checksum documents failed; the object is not verified by them");
        }
    }
    expected
}

/// The body's hashes in every algorithm some expected checksum is in, as it streams: SHA-256
/// always (the content address), SHA-1 and SHA-512 only when asked for, or while expected
/// checksums may still arrive.
struct Hashes {
    sha256: Sha256,
    sha1: Option<sha1::Sha1>,
    sha512: Option<sha2::Sha512>,
}

impl Hashes {
    fn new(expected: &[Checksum], every: bool) -> Self {
        let wants = |algorithm| every || expected.iter().any(|c| c.algorithm == algorithm);
        Self {
            sha256: Sha256::new(),
            sha1: wants(Algorithm::Sha1).then(sha1::Sha1::new),
            sha512: wants(Algorithm::Sha512).then(sha2::Sha512::new),
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        self.sha256.update(chunk);
        if let Some(sha1) = &mut self.sha1 {
            sha1.update(chunk);
        }
        if let Some(sha512) = &mut self.sha512 {
            sha512.update(chunk);
        }
    }

    /// The content address, and the first expected checksum the body does not match.
    fn finish(self, expected: &[Checksum]) -> (Digest, Option<Checksum>) {
        let digest = Digest::from_bytes(self.sha256.finalize().into());
        let sha1 = self.sha1.map(|h| h.finalize().to_vec());
        let sha512 = self.sha512.map(|h| h.finalize().to_vec());
        let wrong = expected.iter().find(|checksum| {
            let actual = match checksum.algorithm {
                Algorithm::Sha256 => Some(digest.as_bytes().to_vec()),
                Algorithm::Sha1 => sha1.clone(),
                Algorithm::Sha512 => sha512.clone(),
            };
            actual.as_deref() != Some(checksum.value.as_slice())
        });
        (digest, wrong.cloned())
    }
}

fn validators(headers: &HeaderMap) -> Validators {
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
fn served_etag(entry: &Entry, rewritten: bool) -> String {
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

/// Replaces the upstream's `Cache-Control` in `headers` with the protocol's for an object of
/// `plan` fetched or revalidated at `fetched_at`: a mutable one is fresh for what is left of its
/// TTL (none when stale), an immutable one for good.
fn set_cache_control(headers: &mut HeaderMap, route: &Route, plan: &Plan, fetched_at: SystemTime) {
    // Usually one value or none: joined only when there are more.
    let mut values = headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok());
    let upstream = match (values.next(), values.next()) {
        (None, _) => None,
        (Some(one), None) => Some(std::borrow::Cow::Borrowed(one)),
        (Some(first), Some(second)) => {
            let mut joined = format!("{first}, {second}");
            for value in values {
                joined.push_str(", ");
                joined.push_str(value);
            }
            Some(std::borrow::Cow::Owned(joined))
        }
    };
    let freshness = match plan.class {
        Class::Mutable { ttl } => Freshness::Remaining(
            fetched_at
                .checked_add(ttl)
                .and_then(|until| until.duration_since(SystemTime::now()).ok())
                .unwrap_or_default(),
        ),
        _ => Freshness::Immutable,
    };
    let value = route
        .protocol
        .cache_control(plan, freshness, upstream.as_deref())
        .and_then(|value| HeaderValue::from_str(&value).ok());
    headers.remove(header::CACHE_CONTROL);
    if let Some(value) = value {
        headers.insert(header::CACHE_CONTROL, value);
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
fn streaming_head(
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
fn none_match(value: &str, etag: &str) -> bool {
    let bare = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    value.trim() == "*" || value.split(',').any(|tag| bare(tag) == bare(etag))
}

/// Whether an entry last modified at `last_modified` (its upstream's `Last-Modified`, kept for a
/// rewritten document too) is unchanged since a client's `If-Modified-Since` (RFC 9110 13.1.3):
/// its time is at or before the client's. A client's date that is not an HTTP-date, or is later
/// than now, is ignored, as is an entry with no `Last-Modified`.
fn unmodified_since(last_modified: Option<&str>, since: &str) -> bool {
    let (Some(modified), Ok(since)) = (
        last_modified.and_then(|value| httpdate::parse_http_date(value).ok()),
        httpdate::parse_http_date(since.trim()),
    ) else {
        return false;
    };
    since <= SystemTime::now() && modified <= since
}

/// The fields an entry is served with: its stored ones but those the core keeps for itself
/// (`cachedaddy-*`: a coded variant's source, a filtered document's, an artefact's release
/// time), which are never served.
fn served_headers(entry: &Entry) -> HeaderMap {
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

fn header_map(headers: &Headers) -> HeaderMap {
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

/// Whether an error is, or was caused by, a full disk or an exhausted quota (`ENOSPC`,
/// `EDQUOT`).
fn disk_full(error: &Error) -> bool {
    match error {
        Error::Io(error) => io_full(error),
        Error::Other(error) => io_full(&**error),
        _ => false,
    }
}

/// [`disk_full`] for any error and its causes.
fn io_full(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(io) = error.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        {
            return true;
        }
        cause = error.source();
    }
    false
}

/// A body that holds a pin until it ends or is dropped (the client left).
struct Held {
    stream: ByteStream,
    _pin: Pin,
    /// Marks the read where every replica's sweep sees it, once it has lasted long.
    _read: Option<ReadMark>,
}

impl cachedaddy_api::Stream for Held {
    type Item = std::io::Result<Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.stream).poll_next(cx)
    }
}

/// The body a cached fetch sends upstream: a `POST`'s own (git's `upload-pack`, which the
/// protocol keys by its body, so every request one fetch serves asked the same), else none.
fn upstream_body(request: &Request) -> Bytes {
    if request.method == Method::Post {
        request.body.clone()
    } else {
        Bytes::new()
    }
}

/// A body of one chunk.
fn once(bytes: Bytes) -> ByteStream {
    unfold(Some(bytes), |chunk: Option<Bytes>| async move {
        chunk.map(|bytes| (Ok(bytes), None))
    })
}

/// The whole spool, `size` bytes, as a body.
fn spool_body(spool: Spool, size: u64) -> ByteStream {
    unfold((spool, 0u64), move |(spool, offset)| async move {
        if offset >= size {
            return None;
        }
        let read = spool.read_at(offset, size - offset).await;
        let offset = offset + read.as_ref().map_or(size, |chunk| chunk.len() as u64);
        Some((read, (spool, offset)))
    })
}

/// Takes a fetch out of the in-flight map when its task ends, however it ends, and says so.
struct Leave {
    inner: Arc<Inner>,
    key: EntryKey,
    flight: Arc<Flight>,
}

impl Drop for Leave {
    fn drop(&mut self) {
        {
            let mut flights = self
                .inner
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if flights
                .get(&self.key)
                .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
            {
                flights.remove(&self.key);
            }
        }
        self.inner.left.send_replace(());
    }
}

/// A task stopped when this is dropped: a fetch's lease renewal, with the fetch.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A fetch's lease while the fetch runs. The renewal task keeps `latest` the latest renewal, and
/// that is what is released (the coordinator names a lease by its token, so the grant itself
/// would do too, but nothing relies on it): when the fetch ends, or, when its task is stopped (a
/// shutdown past its grace, a panic) before it released, from a task of its own that the shutdown
/// waits for. So another replica never waits for a stopped fetch's lease to lapse.
struct HeldLease {
    inner: Arc<Inner>,
    latest: Arc<Mutex<Lease>>,
    released: bool,
}

impl HeldLease {
    fn latest(&self) -> Lease {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn release(mut self, cache: &CacheName) {
        let result = self.inner.coordinator.release(self.latest()).await;
        self.released = true;
        if let Err(error) = result {
            warn!(%cache, %error, "cannot release the fetch's lease");
        }
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lease = self.latest();
        let inner = Arc::clone(&self.inner);
        inner.releasing.send_modify(|n| *n += 1);
        runtime.spawn(async move {
            if let Err(error) = inner.coordinator.release(lease).await {
                warn!(%error, "cannot release a stopped fetch's lease");
            }
            inner.releasing.send_modify(|n| *n -= 1);
        });
    }
}

/// How a revalidation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Renewal {
    /// The flight is settled: renewed, or failed with the stale copy served.
    Settled,
    /// Upstream has something else: the usual `GET` follows.
    Changed,
    /// Upstream confirmed the stale copy, but its bytes are gone from the blob store: nothing is
    /// settled, and a `GET` without validators follows.
    Gone,
}

/// What the fetch task needs.
struct Job {
    route: Arc<Route>,
    request: Request,
    plan: Plan,
    /// Whose request leads the fetch, for the request counters.
    lookup: Lookup,
    key: EntryKey,
    stale: Option<Entry>,
    /// Digests the body must match besides the plan's SHA-256: the request's
    /// ([`cachedaddy_api::Protocol::request_checksums`]).
    checksums: Vec<Checksum>,
    /// When the request names none, the checksum documents' being read
    /// ([`cachedaddy_api::Protocol::checksum_documents`]): awaited before the last byte, their
    /// digests joining the expected ones.
    later: Mutex<Option<JoinHandle<Vec<Checksum>>>>,
    /// An artefact's release time, recorded with its entry ([`aged::RELEASED`]).
    released: Option<SystemTime>,
    /// The key, and the stale entry's blob, pinned while the fetch runs.
    _pin: Pin,
}

impl Inner {
    /// How long the hot index serves an entry before reading the metadata store again: a
    /// quarter of the shortest orphan grace, at most a minute. Another replica's eviction reaches this
    /// one's index within it, so no read here starts on a blob orphaned longer ago than this
    /// (design.md, *Eviction*, *Across replicas*).
    fn recheck(&self) -> Duration {
        (self.pins.orphan_grace() / 4).min(RECHECK_MAX)
    }

    /// A read of `digest` from the blob store, to be marked where every replica's sweep sees it
    /// once it has lasted half the shortest orphan grace ([`ReadMark`]).
    fn read_mark(&self, digest: Digest) -> ReadMark {
        self.reads.start(digest, self.pins.orphan_grace() / 2)
    }

    async fn serve(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> Result<Response> {
        // A cache's minimum release age and denylist judge the request first: a listing is
        // served filtered, a held or denied artefact refused.
        let mut released = None;
        if let Some(deny) = &route.deny
            && let Some(refused) = self.denied_artefact(&route, &request, &plan, deny)
        {
            return Ok(refused);
        }
        if route.min_age.is_some() || route.deny.is_some() {
            let (policy, deny) = (route.min_age.clone(), route.deny.clone());
            match self
                .aged(&route, &request, &plan, policy.as_deref(), deny.as_deref())
                .await?
            {
                aged::Judged::Answer(response) => return Ok(response),
                aged::Judged::Serve(at) => released = at,
            }
        }
        let plan = if plan.class == Class::Dependent {
            match self.resolve(&route, &request).await? {
                Ok(plan) => plan,
                Err(response) => return Ok(response),
            }
        } else {
            plan
        };
        match plan.class {
            // Refused by `resolve`: one dependency, never a chain.
            Class::Dependent => Err(Error::NotFound),
            Class::Synthesised => Self::synthesised(&route, &request),
            Class::PassThrough => Ok(self.pass_through(&route, &request, &plan).await),
            Class::Write => self.write(route, request, None).await,
            Class::Immutable | Class::Mutable { .. } => {
                self.cached_released(route, request, plan, released, Lookup::Client)
                    .await
            }
        }
    }

    fn synthesised(route: &Route, request: &Request) -> Result<Response> {
        let document = route.protocol.synthesise(request)?;
        let mut headers = header_map(&document.headers);
        headers.insert(header::CONTENT_LENGTH, length(document.body.len() as u64));
        let body = if request.method == Method::Head {
            Body::empty()
        } else {
            Body::full(document.body)
        };
        let mut response = Response::new(body);
        *response.headers_mut() = headers;
        Ok(with_outcome(response, "synthesised", None))
    }

    /// Forwards a request upstream and streams the answer back, storing nothing.
    async fn pass_through(&self, route: &Route, request: &Request, plan: &Plan) -> Response {
        // Client credentials never go upstream (R22), but for a protocol that must forward them
        // to its own upstream (the Actions cache's artifact calls), and then only to its origin;
        // never on a cache with auth schemes, whose `Authorization` is a credential of this cache.
        let forwarded = (route.auth.is_empty()
            && route.protocol.forwards_authorization(request, plan))
        .then(|| request.headers.get("authorization").map(Secret::new))
        .flatten();
        let answer = self
            .client
            .first_as(
                (route, plan.group.as_deref()),
                &plan.upstreams,
                None,
                &request.body,
                "identity",
                forwarded.as_ref(),
            )
            .await;
        if forwarded.is_some() {
            let (result, status) = match &answer {
                Ok(answer) => ("answered", Some(answer.status.as_u16())),
                Err(Failure::Held { .. }) => ("failed_fast", None),
                Err(_) => ("unreachable", None),
            };
            let mut labels = vec![
                KeyValue::new("cache", route.name.as_str().to_owned()),
                KeyValue::new("result", result),
            ];
            if let Some(status) = status {
                labels.push(KeyValue::new("status", i64::from(status)));
            }
            self.metrics.upstream.forwarded.add(1, &labels);
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(Failure::Held { message, until }) => {
                self.metrics.upstream.held.add(1, &attributes(route));
                return with_outcome(
                    held_response(
                        until,
                        &format!("service unavailable: {message}; try again later"),
                    ),
                    "pass",
                    None,
                );
            }
            Err(failure) => {
                let upstream = plan.upstreams.last().map_or("", |u| u.url.as_str());
                self.unanswered(route, upstream, failure.message(), StatusCode::BAD_GATEWAY);
                return with_outcome(
                    plain(
                        StatusCode::BAD_GATEWAY,
                        &format!("bad gateway: {}", failure.message()),
                    ),
                    "pass",
                    None,
                );
            }
        };
        let upstream = Some(answer.elapsed);
        let status = answer.status;
        let mut headers = header_map(&stored_headers(
            &answer.headers,
            route.protocol.stored_fields(),
        ));
        // `Retry-After` too: a 429 or a 503 passed back tells its client when to come again.
        for name in [
            header::CONTENT_LENGTH,
            header::ETAG,
            header::LAST_MODIFIED,
            header::RETRY_AFTER,
        ] {
            if let Some(value) = answer.headers.get(&name) {
                headers.insert(name, value.clone());
            }
        }
        let body = if request.method == Method::Head {
            Body::empty()
        } else {
            Body::stream(ByteStream::new(answer.into_stream(&self.metrics)))
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        with_outcome(response, "pass", upstream)
    }

    /// The index's value for `key`, falling through to the metadata store. An entry read from
    /// the store joins the index only if no eviction ran meanwhile, so an entry read just before
    /// its eviction never outlives it in the index. One the index has held for longer than
    /// [`Inner::recheck`] is read from the store again: another replica may have evicted it.
    async fn lookup(&self, key: &EntryKey) -> Result<Option<Cached>> {
        if let Some(cached) = self.memory.get_within(key, self.recheck()) {
            return Ok(Some(cached));
        }
        let epoch = self.pins.epoch();
        let entry = self.metadata.get_entry(key.clone()).await?;
        Ok(entry.map(|entry| {
            let cached = Cached::Entry(Arc::new(entry));
            self.pins.unchanged(epoch, || {
                self.memory.insert(key.clone(), cached.clone());
            });
            cached
        }))
    }

    /// [`Inner::lookup`] in a `lookup` span saying what it found.
    async fn traced_lookup(&self, route: &Route, key: &EntryKey) -> Result<Option<Cached>> {
        let span = info_span!(
            target: SPANS,
            "lookup",
            cachedaddy.cache = route.name.as_str(),
            cachedaddy.found = Empty,
        );
        let found = self.lookup(key).instrument(span.clone()).await?;
        span.record(
            "cachedaddy.found",
            match &found {
                Some(Cached::Entry(_)) => "entry",
                Some(Cached::Negative { .. }) => "negative",
                None => "none",
            },
        );
        Ok(found)
    }

    /// Whether an entry fetched at `fetched_at` is no older than every entry of `keys` that is
    /// cached ([`Plan::fresh_after`]): true for no keys, false when none of them is cached, and
    /// false while one of them is being fetched: its new copy reaches the index only once it is
    /// committed, after its clients already have it, and a client that has the new release may
    /// ask for its index before that.
    async fn after(
        &self,
        route: &Route,
        keys: &[CacheKey],
        fetched_at: SystemTime,
    ) -> Result<bool> {
        let mut any = keys.is_empty();
        for key in keys {
            let key = EntryKey {
                cache: route.name.clone(),
                key: key.clone(),
            };
            if self
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&key)
            {
                return Ok(false);
            }
            if let Some(Cached::Entry(other)) = self.lookup(&key).await? {
                if other.fetched_at > fetched_at {
                    return Ok(false);
                }
                any = true;
            }
        }
        Ok(any)
    }

    /// Counts what a lookup came to: in the request counters for a client's request, in
    /// `cachedaddy.lookups` (by `kind` and `result`) for a document read for another request.
    fn count(&self, route: &Route, lookup: Lookup, outcome: Counted) {
        let attributes = attributes(route);
        let requests = &self.metrics.requests;
        match lookup {
            Lookup::Client => {
                let counter = match outcome {
                    Counted::Hit => &requests.hits,
                    Counted::Miss => &requests.misses,
                    Counted::Coalesced => &requests.coalesced,
                    Counted::Negative => &requests.negative_hits,
                    Counted::Stale => &requests.stale,
                    Counted::Revalidation => &requests.revalidations,
                    Counted::NotModified => &requests.not_modified,
                    Counted::RevalidateTimeout => &requests.revalidate_timeouts,
                };
                counter.add(1, &attributes);
            }
            Lookup::For(kind) => {
                let [cache, ecosystem] = attributes;
                requests.lookups.add(
                    1,
                    &[
                        cache,
                        ecosystem,
                        KeyValue::new("kind", kind),
                        KeyValue::new("result", outcome.name()),
                    ],
                );
            }
        }
    }

    /// Serves a document the cache reads for another request (a dependency, release times, a
    /// checksum document, or the listing a filtered one is made from) as it serves a client:
    /// looked up, coalesced, revalidated, stale on upstream failure; counted as `lookup` says.
    async fn cached(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        lookup: Lookup,
    ) -> Result<Response> {
        self.cached_released(route, request, plan, None, lookup)
            .await
    }

    /// [`Inner::cached`], recording `released` (an artefact's release time, see [`aged`]) with
    /// the entry a fetch it leads commits.
    async fn cached_released(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        released: Option<SystemTime>,
        lookup: Lookup,
    ) -> Result<Response> {
        // A rewritten document names the cache as the client reached it, so each base URL (each
        // alias) has its own entry.
        let key = EntryKey {
            cache: route.name.clone(),
            key: if plan.rewrite {
                CacheKey::new(format!("{}#base={}", plan.key, request.base_url))
            } else {
                plan.key.clone()
            },
        };
        // Whatever is found is pinned before it is used; a pin that had to wait for an eviction
        // of it looks again, since what was found may be gone. A miss joins the key's fetch in
        // flight, or leads one.
        let (flight, leader, stale, pin) = loop {
            // A fetch leaves only after its commit: see `join_or_lead`.
            let was_in_flight = self.in_flight(&key).is_some();
            let now = SystemTime::now();
            let found = self.traced_lookup(&route, &key).await?;
            let mut stale = None;
            let mut current = None;
            match found {
                Some(negative @ Cached::Negative { .. }) => {
                    self.count(&route, lookup, Counted::Negative);
                    let response = with_outcome(remembered(&negative), "negative", None);
                    return Ok(with_served(response, &key, None, None));
                }
                Some(Cached::Entry(entry))
                    if plan
                        .expected_digest
                        .is_none_or(|digest| digest == entry.digest) =>
                {
                    let fresh = match plan.class {
                        Class::Mutable { ttl } => {
                            entry
                                .fetched_at
                                .checked_add(ttl)
                                .is_some_and(|until| now < until)
                                && self
                                    .after(&route, &plan.fresh_after, entry.fetched_at)
                                    .await?
                        }
                        _ => true,
                    };
                    if fresh {
                        let (pin, waited) = self.pins.pin(Some(&key), Some(entry.digest)).await;
                        if waited {
                            continue;
                        }
                        if let Some(response) = self
                            .serve_entry(&route, &request, &plan, &key, &entry, None, pin)
                            .await?
                        {
                            self.count(&route, lookup, Counted::Hit);
                            let response = with_outcome(response, "hit", None);
                            return Ok(with_served(response, &key, Some(entry.fetched_at), None));
                        }
                        // Its blob is gone: fetch again.
                        self.memory.remove(&key);
                    } else {
                        current = Some(entry.digest);
                        stale = Some(Arc::unwrap_or_clone(entry));
                    }
                }
                // An entry of another digest than the plan expects: replaced by the fetch.
                Some(Cached::Entry(entry)) => current = Some(entry.digest),
                None => {}
            }
            // The fetch, if this request leads it, holds this pin for its life: its key, and the
            // stale entry it may renew.
            let (pin, waited) = self.pins.pin(Some(&key), current).await;
            if waited {
                continue;
            }
            if let Some((flight, leader)) = self.join_or_lead(&key, stale.as_ref(), was_in_flight) {
                break (flight, leader, stale, pin);
            }
        };
        let stale_copy = stale.clone();
        if leader {
            let job = Job {
                route: Arc::clone(&route),
                request: request.clone(),
                plan: plan.clone(),
                lookup,
                key: key.clone(),
                checksums: route.protocol.request_checksums(&request, &plan),
                later: Mutex::new(None),
                released,
                stale,
                _pin: pin,
            };
            let task = Arc::clone(&self).spawn_fetch(Arc::clone(&flight), job);
            let _ = flight.task.set(task.abort_handle());
        } else {
            self.count(&route, lookup, Counted::Coalesced);
        }
        self.serve_flight(
            &route, &request, &plan, &key, &flight, leader, lookup, stale_copy,
        )
        .await
    }

    /// The fetch in flight for `key` to join, or a new one this request leads (renewing `stale`,
    /// if any), and whether it leads; `None` if a fetch that `was_in_flight` before the lookup
    /// has left since: it committed (or failed) after the lookup began, so the request looks
    /// again rather than fetch the key a second time.
    fn join_or_lead(
        &self,
        key: &EntryKey,
        stale: Option<&Entry>,
        was_in_flight: bool,
    ) -> Option<(Arc<Flight>, bool)> {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = flights.get(key) {
            return Some((Arc::clone(flight), false));
        }
        if was_in_flight {
            return None;
        }
        let flight = Flight::new();
        if let Some(stale) = stale {
            let _ = flight.stale_fetched_at.set(stale.fetched_at);
        }
        flights.insert(key.clone(), Arc::clone(&flight));
        Some((flight, true))
    }

    /// What the fetch has got to, once it has started; or, when the fetch revalidates `stale`
    /// and takes longer than the cache's `revalidate_timeout`, the stale copy's response
    /// ([`Inner::revalidation_late`]), while `stale_if_error` allows one.
    async fn started_or_late(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &EntryKey,
        (flight, lookup): (&Flight, Lookup),
        stale: Option<Entry>,
    ) -> Result<std::result::Result<State, Response>> {
        let late = route
            .fetch
            .revalidate_timeout
            .zip(stale)
            .filter(|(_, entry)| stale_allowed(route, plan, entry, SystemTime::now()));
        let Some((limit, entry)) = late else {
            return Ok(Ok(flight.started().await));
        };
        if let Ok(started) = tokio::time::timeout(limit.0, flight.started()).await {
            return Ok(Ok(started));
        }
        if let Some(response) = self
            .revalidation_late(route, request, plan, key, &entry, (limit.0, lookup))
            .await?
        {
            return Ok(Err(response));
        }
        Ok(Ok(flight.started().await))
    }

    /// A revalidation has taken longer than `limit` (the cache's `revalidate_timeout`): the
    /// stale `entry` is served now, marked stale, while the revalidation goes on and renews or
    /// replaces it for later requests. `None` if its bytes are gone, and the request waits for
    /// the revalidation after all.
    async fn revalidation_late(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &EntryKey,
        entry: &Entry,
        (limit, lookup): (Duration, Lookup),
    ) -> Result<Option<Response>> {
        let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
        let Some(response) = self
            .serve_entry(
                route,
                request,
                plan,
                key,
                entry,
                Some("110 cachedaddy \"Response is Stale\""),
                pin,
            )
            .await?
        else {
            return Ok(None);
        };
        debug!(cache = %route.name, key = %key.key, ?limit, "the revalidation is taking longer than revalidate_timeout; serving the stale copy");
        self.count(route, lookup, Counted::RevalidateTimeout);
        self.count(route, lookup, Counted::Stale);
        let response = with_outcome(response, "stale", None);
        Ok(Some(with_served(
            response,
            key,
            Some(entry.fetched_at),
            None,
        )))
    }

    /// Starts the fetch `job` leads, in a `fetch` span, a child of the request's.
    fn spawn_fetch(self: Arc<Self>, flight: Arc<Flight>, job: Job) -> JoinHandle<()> {
        let span = info_span!(
            target: SPANS,
            "fetch",
            cachedaddy.cache = job.route.name.as_str(),
            cachedaddy.key = job.key.key.as_str(),
            cachedaddy.revalidation = job.stale.is_some(),
        );
        tokio::spawn(self.run(flight, job).instrument(span))
    }

    /// Serves a request from the fetch it started or joined; a revalidation of `stale` slower
    /// than the cache's `revalidate_timeout` serves the stale copy.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its key and plan, and the fetch it is served from"
    )]
    async fn serve_flight(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &EntryKey,
        flight: &Arc<Flight>,
        leader: bool,
        lookup: Lookup,
        stale: Option<Entry>,
    ) -> Result<Response> {
        let progress = match self
            .started_or_late(route, request, plan, key, (flight, lookup), stale)
            .await?
        {
            Ok(progress) => progress,
            Err(response) => return Ok(response),
        };
        let upstream = flight.upstream.get().copied();
        let result = |own: &'static str| if leader { own } else { "coalesced" };
        let replaced = flight.stale_fetched_at.get().copied();
        let served = |response, fetched_at| with_served(response, key, fetched_at, replaced);
        let response = match progress {
            State::Pending => plain(StatusCode::BAD_GATEWAY, "bad gateway: the fetch stopped"),
            State::Streaming(streaming) => {
                let response = if streaming.head.coded {
                    self.coded_spool_response(request, flight, streaming).await
                } else {
                    Self::spool_response(request, flight, streaming).await
                };
                return Ok(served(
                    with_outcome(response, result("miss"), upstream),
                    None,
                ));
            }
            State::Settled(Settled::Entry { entry, result: own }) => {
                let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
                match self
                    .serve_entry(route, request, plan, key, &entry, None, pin)
                    .await?
                {
                    Some(response) => {
                        let response = with_outcome(response, result(own), upstream);
                        return Ok(served(response, Some(entry.fetched_at)));
                    }
                    None => plain(
                        StatusCode::BAD_GATEWAY,
                        "bad gateway: the fetched object is gone from storage",
                    ),
                }
            }
            State::Settled(Settled::Stale(entry)) => {
                self.count(route, lookup, Counted::Stale);
                let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
                match self
                    .serve_entry(
                        route,
                        request,
                        plan,
                        key,
                        &entry,
                        Some("110 cachedaddy \"Response is Stale\", 111 cachedaddy \"Revalidation Failed\""),
                        pin,
                    )
                    .await?
                {
                    Some(response) => {
                        let response = with_outcome(response, "stale", upstream);
                        return Ok(served(response, Some(entry.fetched_at)));
                    }
                    None => plain(
                        StatusCode::BAD_GATEWAY,
                        "bad gateway: upstream failed and the stale copy is gone from storage",
                    ),
                }
            }
            State::Settled(Settled::Status(status, message)) => plain(status, &message),
            State::Settled(Settled::Missing(status, answer)) => missing(status, &answer),
            State::Settled(Settled::Held(until, message)) => {
                self.metrics.upstream.held.add(1, &attributes(route));
                held_response(until, &message)
            }
        };
        Ok(served(
            with_outcome(response, result("miss"), upstream),
            None,
        ))
    }

    /// A response streamed from a fetch's spool, for the whole body or one range of it.
    async fn spool_response(
        request: &Request,
        flight: &Arc<Flight>,
        streaming: Streaming,
    ) -> Response {
        let head = Arc::clone(&streaming.head);
        let mut headers = head.headers.clone();
        let if_range_holds = request.headers.get("if-range").is_none_or(|value| {
            [header::ETAG, header::LAST_MODIFIED]
                .iter()
                .any(|name| headers.get(name).is_some_and(|v| v == value))
        });
        let range = (request.method == Method::Get && if_range_holds)
            .then(|| request.headers.get("range").and_then(range::parse))
            .flatten();
        let Some(spec) = range else {
            if let Some(len) = head.length {
                headers.insert(header::CONTENT_LENGTH, length(len));
            }
            let body = if request.method == Method::Head {
                Body::empty()
            } else {
                Body::stream(flight.reader(streaming.spool, 0, None))
            };
            let mut response = Response::new(body);
            *response.headers_mut() = headers;
            return response;
        };
        // A range needs the total: upstream's length, or the whole body once it has arrived.
        let total = match head.length {
            Some(len) => len,
            None => match flight.finished().await {
                Ok(len) => len,
                Err(reason) => {
                    return plain(StatusCode::BAD_GATEWAY, &format!("bad gateway: {reason}"));
                }
            },
        };
        match spec.resolve(total) {
            Wanted::Unsatisfiable | Wanted::Full => {
                let mut response =
                    plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                response
            }
            Wanted::Part { start, end } => {
                headers.insert(header::CONTENT_LENGTH, length(end - start + 1));
                if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
                    headers.insert(header::CONTENT_RANGE, value);
                }
                headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                let mut response = Response::new(Body::stream(flight.reader(
                    streaming.spool,
                    start,
                    Some(end + 1),
                )));
                *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                *response.headers_mut() = headers;
                response
            }
        }
    }

    /// A response for a stored entry, from the blob store; `None` if its blob is gone. `pin`
    /// (the entry and its blob) is held until the body is sent or the client leaves.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its plan and the entry, each needed"
    )]
    async fn serve_entry(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &EntryKey,
        entry: &Entry,
        warning: Option<&'static str>,
        pin: Pin,
    ) -> Result<Option<Response>> {
        if Self::coded(route, plan) {
            return self
                .serve_coded(route, request, plan, key, entry, warning, pin)
                .await;
        }
        let etag = served_etag(entry, plan.rewrite);
        let mut headers = served_headers(entry);
        set_cache_control(&mut headers, route, plan, entry.fetched_at);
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
        if let Some(warning) = warning {
            headers.insert(header::WARNING, HeaderValue::from_static(warning));
        }
        self.memory.touch(key, SystemTime::now());

        let not_modified = match request.headers.get("if-none-match") {
            Some(value) => none_match(value, &etag),
            // Only without `If-None-Match`, which takes precedence (RFC 9110 13.2.2).
            None => {
                matches!(request.method, Method::Get | Method::Head)
                    && request
                        .headers
                        .get("if-modified-since")
                        .is_some_and(|since| {
                            unmodified_since(entry.validators.last_modified.as_deref(), since)
                        })
            }
        };
        if not_modified {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            headers.remove(header::ACCEPT_RANGES);
            *response.headers_mut() = headers;
            return Ok(Some(response));
        }

        let size = entry.size;
        let if_range_holds = request.headers.get("if-range").is_none_or(|value| {
            value == etag || entry.validators.last_modified.as_deref() == Some(value)
        });
        let wanted = match request.headers.get("range").and_then(range::parse) {
            Some(spec) if request.method == Method::Get && if_range_holds => spec.resolve(size),
            _ => Wanted::Full,
        };
        let (status, byte_range) = match wanted {
            Wanted::Full => {
                headers.insert(header::CONTENT_LENGTH, length(size));
                (StatusCode::OK, ByteRange::FULL)
            }
            Wanted::Part { start, end } => {
                headers.insert(header::CONTENT_LENGTH, length(end - start + 1));
                if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                    headers.insert(header::CONTENT_RANGE, value);
                }
                (
                    StatusCode::PARTIAL_CONTENT,
                    ByteRange {
                        start,
                        end: Some(end + 1),
                    },
                )
            }
            Wanted::Unsatisfiable => {
                let mut response =
                    plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                return Ok(Some(response));
            }
        };
        let body = if request.method == Method::Head {
            match self.blob.head(entry.digest).await? {
                Some(_) => Body::empty(),
                None => return Ok(None),
            }
        } else {
            match self.entry_body(entry.digest, size, byte_range, pin).await? {
                Some(body) => body,
                None => return Ok(None),
            }
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(Some(response))
    }

    /// The body of `range` of a stored object of `size` bytes, holding `pin` and a read mark
    /// while it is sent; `None` if the blob is gone. From the object's local file when the store
    /// keeps one (see `Body::file`), else streamed from the store.
    async fn entry_body(
        &self,
        digest: Digest,
        size: u64,
        range: ByteRange,
        pin: Pin,
    ) -> Result<Option<Body>> {
        match self.blob.open_local(digest).await {
            Ok(Some(blob)) if blob.size == size => {
                let end = range.end.unwrap_or(size);
                let guard = (pin, self.read_mark(digest));
                Ok(Some(Body::file(
                    blob.file,
                    range.start,
                    end - range.start,
                    Box::new(guard),
                )))
            }
            // Not the object the entry names: as if it were gone, so it is fetched again.
            Ok(Some(_)) | Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
            Ok(None) => match self.blob.get(digest, range).await {
                Ok(stream) => Ok(Some(Body::stream(ByteStream::new(Held {
                    stream,
                    _pin: pin,
                    _read: Some(self.read_mark(digest)),
                })))),
                Err(Error::NotFound) => Ok(None),
                Err(error) => Err(error),
            },
        }
    }

    /// Waits until no fetch is in flight.
    async fn idle(&self) {
        let mut left = self.left.subscribe();
        while !self
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
        {
            // The sender lives in `self`: this only waits.
            let _ = left.changed().await;
        }
    }

    /// Stops every fetch in flight and waits until each has left: past the shutdown's grace
    /// period. A stopped fetch stores nothing: its spool file is already unlinked and closes
    /// with it, and a blob put it was making removes its temporary file. Returns how many were
    /// stopped.
    async fn abort(&self) -> usize {
        let mut left = self.left.subscribe();
        let mut stopped = 0;
        loop {
            let flights: Vec<Arc<Flight>> = self
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            if flights.is_empty() {
                break;
            }
            stopped = stopped.max(flights.len());
            for flight in &flights {
                if let Some(task) = flight.task.get() {
                    task.abort();
                }
            }
            // A fetch whose task handle is not set yet is caught on the next round.
            let _ = tokio::time::timeout(Duration::from_millis(10), left.changed()).await;
        }
        // A stopped fetch's lease is released from a task of its own, so other replicas need not
        // wait for it to lapse; the process stays up for those, within a bound.
        let mut releasing = self.releasing.subscribe();
        if tokio::time::timeout(RELEASE_WAIT, releasing.wait_for(|n| *n == 0))
            .await
            .is_err()
        {
            warn!(
                left = *self.releasing.borrow(),
                "the leases of stopped fetches were not all released; they lapse instead"
            );
        }
        stopped
    }

    /// The fetch task: lease, fetch, settle, release, and leave the in-flight map (also when
    /// it panics or is stopped at shutdown).
    async fn run(self: Arc<Self>, flight: Arc<Flight>, mut job: Job) {
        let _leave = Leave {
            inner: Arc::clone(&self),
            key: job.key.clone(),
            flight: Arc::clone(&flight),
        };
        let guard = Guard(Arc::clone(&flight));
        let lease_key = LeaseKey::fetch(job.key.clone());
        // Another replica holding the lease is fetching the key. With an internal listener this
        // fetch streams that replica's body as it lands (once per owner; the holder commits).
        // Otherwise, or if that fails before a body starts, it waits for that lease to be
        // released (the owner releases only after its commit) or to lapse, then takes it: if
        // the owner committed, the entry is served from the shared stores; if it did not (its
        // fetch failed, or it died), this replica fetches. So a key is fetched once across
        // replicas, and no client gets a 503 for it.
        let mut waited = false;
        let mut pause = HELD_POLL;
        let mut asked: Option<String> = None;
        loop {
            match self.coordinator.acquire(lease_key.clone()).await {
                Ok(Acquired::Granted(lease)) => {
                    // Declared first, so dropped last: a stopped task's renewal stops before
                    // its lease is released.
                    let held = HeldLease {
                        inner: Arc::clone(&self),
                        latest: Arc::new(Mutex::new(lease)),
                        released: false,
                    };
                    if waited && let Some(entry) = self.committed_elsewhere(&job).await {
                        held.release(&job.route.name).await;
                        flight.settle(Settled::Entry {
                            entry,
                            result: "coalesced",
                        });
                        break;
                    }
                    let renewing = AbortOnDrop(tokio::spawn({
                        let inner = Arc::clone(&self);
                        let latest = Arc::clone(&held.latest);
                        async move { inner.renew(&latest).await }
                    }));
                    // Read beside the object's own request, so a checksum file fetched from
                    // upstream costs no round trip before it.
                    if job.stale.is_none()
                        && job.plan.expected_digest.is_none()
                        && job.checksums.is_empty()
                        && !job
                            .route
                            .protocol
                            .checksum_documents(&job.request, &job.plan)
                            .is_empty()
                    {
                        let object = checksums::Wanted {
                            route: Arc::clone(&job.route),
                            request: job.request.clone(),
                            plan: job.plan.clone(),
                            key: job.key.clone(),
                        };
                        job.later = Mutex::new(Some(tokio::spawn(
                            Arc::clone(&self).document_checksums(object),
                        )));
                    }
                    self.fetch(&flight, &job).await;
                    // Checksum documents the object never needed (it was not found, or its
                    // fetch failed before its body) are still waited for: the fetch leaves only
                    // once nothing it started is running, so an idle fetcher has nothing in
                    // flight, and a shutdown's drain covers them.
                    let unused = job
                        .later
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(unused) = unused {
                        let _ = unused.await;
                    }
                    drop(renewing);
                    held.release(&job.route.name).await;
                    break;
                }
                Ok(Acquired::Held { owner }) => {
                    if let Some(peer) = self.peer.get()
                        && asked.as_deref() != Some(owner.as_str())
                    {
                        asked = Some(owner.clone());
                        match self.stream_from(peer, &flight, &job, &owner).await {
                            Ok(()) => break,
                            Err(fallback) => self.fell_back(&job, &owner, &fallback),
                        }
                    }
                    if !waited {
                        debug!(cache = %job.route.name, key = %job.key.key, %owner, "another replica is fetching this; waiting for its commit");
                    }
                    waited = true;
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(HELD_POLL_MAX);
                }
                Err(error) => {
                    flight.settle(Settled::Status(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("service unavailable: no lease: {error}").into(),
                    ));
                    break;
                }
            }
        }
        drop(guard);
    }

    /// The entry another replica committed for the job while this one waited for its lease, if
    /// it did: one the job's plan accepts (its expected digest), newer than the stale entry the
    /// job would have revalidated.
    async fn committed_elsewhere(&self, job: &Job) -> Option<Entry> {
        let entry = match self.metadata.get_entry(job.key.clone()).await {
            Ok(entry) => entry?,
            Err(error) => {
                warn!(cache = %job.route.name, %error, "cannot look up another replica's commit; fetching");
                return None;
            }
        };
        let expected = job
            .plan
            .expected_digest
            .is_none_or(|digest| digest == entry.digest);
        let newer = job
            .stale
            .as_ref()
            .is_none_or(|stale| entry.fetched_at > stale.fetched_at);
        (expected && newer).then_some(entry)
    }

    /// Renews a lease well before it lapses, until aborted or the lease is lost, keeping `latest`
    /// the latest renewal.
    async fn renew(&self, latest: &Mutex<Lease>) {
        loop {
            let lease = latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let left = lease
                .expires_at
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            tokio::time::sleep((left / 3).max(RENEW_FLOOR)).await;
            match self.coordinator.renew(lease).await {
                Ok(Some(renewed)) => {
                    *latest.lock().unwrap_or_else(PoisonError::into_inner) = renewed;
                }
                Ok(None) => {
                    warn!("a fetch's lease was lost: it lapsed and another replica took it over");
                    return;
                }
                Err(error) => warn!(%error, "cannot renew a fetch's lease"),
            }
        }
    }

    /// Fetches and settles.
    async fn fetch(&self, flight: &Arc<Flight>, job: &Job) {
        let route = &job.route;
        let Some(_buffers) = self.memory.reserve(FETCH_BUFFER).await else {
            flight.settle(Settled::Status(
                StatusCode::SERVICE_UNAVAILABLE,
                "service unavailable: the memory cap leaves no room for a fetch".into(),
            ));
            return;
        };
        let mut stale = job.stale.as_ref();
        if stale.is_some() {
            self.count(route, job.lookup, Counted::Revalidation);
        }
        if let Some(old) = stale
            && let Some(field) = route.protocol.head_validator(&job.plan)
        {
            match self.renewed_by_head(flight, job, old, field).await {
                Renewal::Settled => return,
                Renewal::Changed => {}
                Renewal::Gone => stale = None,
            }
        }
        loop {
            // A 304 for a copy whose bytes turn out to be gone asks again without validators.
            if self.fetch_once(flight, job, stale).await {
                return;
            }
            stale = None;
        }
    }

    /// One `GET` of the plan's upstreams, with `stale`'s validators, settled; `false` only for a
    /// 304 whose stale copy's bytes are gone from the blob store (another replica's sweep
    /// deleted them), so nothing is settled and the caller asks again without validators.
    async fn fetch_once(&self, flight: &Arc<Flight>, job: &Job, stale: Option<&Entry>) -> bool {
        let route = &job.route;
        let answer = self
            .client
            .first(
                (route, job.plan.group.as_deref()),
                &job.plan.upstreams,
                stale.map(|entry| &entry.validators),
                &upstream_body(&job.request),
                Self::accept_encoding(route, &job.plan),
            )
            .await;
        if let Ok(answer) = &answer {
            let _ = flight.upstream.set(answer.elapsed);
        }
        match answer {
            // A 204 to a plan that rewrites is a document with no body: the rewrite makes it what
            // clients are served (a module registry's download step names its answer in a field).
            Ok(answer)
                if answer.status == StatusCode::OK
                    || (answer.status == StatusCode::NO_CONTENT && job.plan.rewrite) =>
            {
                if let Some(old) = stale
                    && route.protocol.older(
                        &job.plan,
                        &old.headers,
                        &kept_headers(route, &job.plan, &answer.headers),
                    )
                {
                    // A lagging upstream: the newer entry stays, served as stale, not renewed.
                    info!(cache = %route.name, key = %job.key.key, "upstream answered with an older document than the cached one; keeping the cached one");
                    flight.settle(Settled::Stale(old.clone()));
                    return true;
                }
                self.count(route, job.lookup, Counted::Miss);
                if job.plan.rewrite {
                    self.rewrite(flight, job, answer).await;
                } else {
                    self.stream(flight, job, answer).await;
                }
            }
            Ok(answer) if answer.status == StatusCode::NOT_MODIFIED && stale.is_some() => {
                self.count(route, job.lookup, Counted::NotModified);
                if let Some(old) = stale
                    && self.renew_entry(flight, job, old, &answer.headers).await == Renewal::Gone
                {
                    return false;
                }
            }
            Ok(answer) if matches!(answer.status, StatusCode::NOT_FOUND | StatusCode::GONE) => {
                let status = answer.status;
                let kept = self
                    .missing_answer(answer, job.route.protocol.stored_fields())
                    .await;
                self.remember_missing(flight, job, status, None, kept);
            }
            // Still refused once the token flow ran.
            Ok(answer)
                if matches!(
                    answer.status,
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                self.refused(flight, job, answer.status);
            }
            Ok(answer) if answer.status.is_server_error() => {
                let failure = format!("upstream answered {}", answer.status);
                self.failed(flight, job, &failure, StatusCode::BAD_GATEWAY);
            }
            Ok(answer) => {
                let failure = format!("upstream answered {}", answer.status);
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: {failure}").into(),
                ));
            }
            Err(Failure::Unreachable(message)) => {
                let status = if message.contains("no response within") {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                self.failed(flight, job, &message, status);
            }
            Err(Failure::Held { message, until }) => Self::held(flight, job, &message, until),
            Err(Failure::Refused(message)) => {
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: {message}").into(),
                ));
            }
        }
        true
    }

    /// Asks the plan's upstreams with `HEAD` whether a stale entry still holds, for a protocol
    /// whose upstream counts `GET`s ([`cachedaddy_api::Protocol::head_validator`]): a `304`, or
    /// a `200` whose `field` equals the entry's, renews it; an unreachable upstream or a 5xx
    /// fails it as a `GET` would (the stale copy is served). Either way the flight is settled.
    /// Otherwise (it changed, a 404, a refused token flow) the usual `GET` follows; and if the
    /// stale copy's bytes are gone, a `GET` without its validators.
    async fn renewed_by_head(
        &self,
        flight: &Flight,
        job: &Job,
        old: &Entry,
        field: &str,
    ) -> Renewal {
        let route = &job.route;
        let heads: Vec<UpstreamRequest> = job
            .plan
            .upstreams
            .iter()
            .map(|upstream| UpstreamRequest {
                method: Method::Head,
                ..upstream.clone()
            })
            .collect();
        let answer = match self
            .client
            .first(
                (route, job.plan.group.as_deref()),
                &heads,
                Some(&old.validators),
                &Bytes::new(),
                Self::accept_encoding(route, &job.plan),
            )
            .await
        {
            Ok(answer) if answer.status.is_server_error() => {
                let failure = format!("upstream answered {}", answer.status);
                self.failed(flight, job, &failure, StatusCode::BAD_GATEWAY);
                return Renewal::Settled;
            }
            Ok(answer) => answer,
            // Unreachable: a GET would fare no better, so the stale copy is served now.
            Err(Failure::Unreachable(message)) => {
                let status = if message.contains("no response within") {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                self.failed(flight, job, &message, status);
                return Renewal::Settled;
            }
            Err(Failure::Held { message, until }) => {
                Self::held(flight, job, &message, until);
                return Renewal::Settled;
            }
            Err(Failure::Refused(_)) => return Renewal::Changed,
        };
        let unchanged = answer.status == StatusCode::NOT_MODIFIED
            || (answer.status == StatusCode::OK
                && answer
                    .headers
                    .get(field)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|value| old.headers.get(field) == Some(value)));
        if !unchanged {
            return Renewal::Changed;
        }
        let _ = flight.upstream.set(answer.elapsed);
        let headers = answer.headers.clone();
        // A HEAD has no body; reading its end records the call's duration.
        let _ = answer.read_whole(0, &self.metrics).await;
        self.metrics
            .requests
            .not_modified
            .add(1, &attributes(route));
        self.renew_entry(flight, job, old, &headers).await
    }

    /// A 304: the stale entry is fresh again, with any validators the answer brought; or, if its
    /// bytes are gone from the blob store, [`Renewal::Gone`] and nothing settled. The renewal
    /// refers to the bytes again, so it is recorded under the blob's lease once they are seen to
    /// be there, as a commit is: another replica may have evicted the stale entry, and its sweep
    /// may be deleting them.
    async fn renew_entry(
        &self,
        flight: &Flight,
        job: &Job,
        old: &Entry,
        headers: &HeaderMap,
    ) -> Renewal {
        let fresh = validators(headers);
        let now = SystemTime::now();
        // A rewritten document's fields came out of `Protocol::rewrite` with its body (an API
        // listing's `Link` pointed at the cache), so they stay as stored.
        let renewed: &[&str] = if job.plan.rewrite {
            &[]
        } else {
            job.route.protocol.stored_fields()
        };
        let entry = Entry {
            headers: renewed_headers(&old.headers, headers, renewed),
            validators: Validators {
                etag: fresh.etag.or_else(|| old.validators.etag.clone()),
                last_modified: fresh
                    .last_modified
                    .or_else(|| old.validators.last_modified.clone()),
            },
            fetched_at: now,
            last_used: now,
            ..old.clone()
        };
        let recorded = async {
            let blob = Holding::acquire(&self.coordinator, LeaseKey::Blob(entry.digest)).await?;
            if self.blob.head(entry.digest).await?.is_none() {
                return Ok(false);
            }
            self.metadata
                .put_entry(job.key.clone(), entry.clone())
                .await?;
            blob.release().await;
            Ok::<_, Error>(true)
        }
        .await;
        match recorded {
            Ok(true) => {}
            Ok(false) => {
                info!(cache = %job.route.name, key = %job.key.key, "the copy upstream confirmed is gone from the blob store; fetching it whole");
                self.memory.remove(&job.key);
                return Renewal::Gone;
            }
            Err(error) => {
                error!(cache = %job.route.name, key = %job.key.key, %error, "cannot renew an entry");
            }
        }
        self.memory
            .insert(job.key.clone(), Cached::Entry(Arc::new(entry.clone())));
        flight.settle(Settled::Entry {
            entry,
            result: "revalidated",
        });
        Renewal::Settled
    }

    /// A 401 or 403 that remains after the token flow: the protocol says what the client is
    /// told ([`cachedaddy_api::Protocol::upstream_refused`]), remembered like a 404; by default
    /// a 502. Never the upstream's challenge, which would send the client to log in to the cache.
    fn refused(&self, flight: &Flight, job: &Job, upstream: StatusCode) {
        let refusal = job
            .route
            .protocol
            .upstream_refused(&job.plan, upstream.as_u16())
            .and_then(|refusal| {
                StatusCode::from_u16(refusal.status)
                    .ok()
                    .filter(StatusCode::is_client_error)
                    .map(|status| (status, refusal.message))
            });
        match refusal {
            Some((status, message)) => {
                self.remember_missing(flight, job, status, Some(message), None);
            }
            None => flight.settle(Settled::Status(
                StatusCode::BAD_GATEWAY,
                format!("bad gateway: upstream answered {upstream}").into(),
            )),
        }
    }

    /// Upstream's body for a 404 or 410, kept to answer with when it is small (at most
    /// [`MAX_MISSING`] once decoded, coded or not) and says something; else `None`, and the core
    /// words the answer. It costs no more than the round trip already made, and it is what the
    /// ecosystem's clients show: Go prints a `text/plain` answer's first lines (`unknown
    /// revision`), npm and cargo a JSON error's message, OCI clients `{"errors":[...]}`. The
    /// protocol's stored fields (`extra`) it carries are kept with it, for clients that read the
    /// reason from them (the Hugging Face Hub's `X-Error-Code`), also when its body is empty.
    async fn missing_answer(&self, answer: Answer, extra: &[&str]) -> Option<Arc<Missing>> {
        let content_type = answer.headers.get(header::CONTENT_TYPE).cloned();
        let fields: Vec<(HeaderName, HeaderValue)> = extra
            .iter()
            .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
            .flat_map(|name| {
                answer
                    .headers
                    .get_all(&name)
                    .iter()
                    .map(|value| (name.clone(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let value = answer
            .headers
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap_or("?"));
        let coding = match coding::Form::of(value) {
            coding::Form::Identity => None,
            coding::Form::Coded(coding) => Some(coding),
            // A coding the cache does not decode: not kept.
            coding::Form::Other => return None,
        };
        let body = answer.read_whole(MAX_MISSING, &self.metrics).await.ok()?;
        let body = match coding {
            None => body,
            Some(coding) => {
                let _decoder = self.memory.try_reserve(coding.decoder_memory())?;
                let mut decoded = coding::decode(coding, once(body));
                let mut all = BytesMut::new();
                while let Some(chunk) = next(&mut decoded).await {
                    all.extend_from_slice(&chunk.ok()?);
                    if all.len() > MAX_MISSING {
                        return None;
                    }
                }
                all.freeze()
            }
        };
        if body.iter().all(u8::is_ascii_whitespace) && fields.is_empty() {
            return None;
        }
        Some(Arc::new(Missing {
            content_type,
            body,
            fields,
        }))
    }

    /// A 404 or 410 (with upstream's own `answer` if it was kept), or a protocol's answer to a
    /// final 401 or 403 (with its `message`): remembered for the negative TTL (R5), and
    /// answered.
    fn remember_missing(
        &self,
        flight: &Flight,
        job: &Job,
        status: StatusCode,
        message: Option<String>,
        answer: Option<Arc<Missing>>,
    ) {
        let route = &job.route;
        let ttl = route
            .fetch
            .negative_ttl
            .map_or_else(|| route.protocol.negative_ttl(), |ttl| ttl.0);
        if !ttl.is_zero()
            && let Some(until) = Instant::now().checked_add(ttl)
        {
            self.memory.insert(
                job.key.clone(),
                Cached::Negative {
                    status: status.as_u16(),
                    message: message.as_deref().map(Arc::from),
                    answer: answer.clone(),
                    until,
                },
            );
        }
        if let Some(answer) = answer {
            flight.settle(Settled::Missing(status, answer));
            return;
        }
        let message = message.unwrap_or_else(|| {
            format!(
                "{}: upstream has no such object",
                status.canonical_reason().unwrap_or("not found")
            )
            .to_lowercase()
        });
        flight.settle(Settled::Status(status, message.into()));
    }

    /// Every upstream of the plan is held until `until` ([`hold`]): serve the stale copy if
    /// there is one still allowed, else 503 with a `Retry-After` of what is left of the hold.
    fn held(flight: &Flight, job: &Job, failure: &str, until: SystemTime) {
        if let Some(entry) = job
            .stale
            .as_ref()
            .filter(|entry| stale_allowed(&job.route, &job.plan, entry, SystemTime::now()))
        {
            debug!(cache = %job.route.name, key = %job.key.key, error = failure, "the upstream is held; serving the stale copy");
            flight.settle(Settled::Stale(entry.clone()));
            return;
        }
        debug!(cache = %job.route.name, key = %job.key.key, error = failure, "the upstream is held; answering 503");
        flight.settle(Settled::Held(
            until,
            format!("service unavailable: {failure}; try again later").into(),
        ));
    }

    /// Every upstream failed: serve the stale copy if there is one still allowed (R19), else
    /// `status`.
    fn failed(&self, flight: &Flight, job: &Job, failure: &str, status: StatusCode) {
        let allowed = job
            .stale
            .as_ref()
            .is_some_and(|entry| stale_allowed(&job.route, &job.plan, entry, SystemTime::now()));
        if allowed && let Some(entry) = &job.stale {
            warn!(cache = %job.route.name, key = %job.key.key, error = failure, "upstream failed; serving the stale copy");
            flight.settle(Settled::Stale(entry.clone()));
        } else {
            let upstream = job.plan.upstreams.last().map_or("", |u| u.url.as_str());
            self.unanswered(&job.route, upstream, failure, status);
            flight.settle(Settled::Status(
                status,
                format!(
                    "{}: {failure}",
                    status.canonical_reason().unwrap_or("error")
                )
                .to_lowercase()
                .into(),
            ));
        }
    }

    /// Downloads a body into a new spool, hashing it; publishes it to waiters when `publish`.
    /// The digest and size once complete and checked, or `None` after the flight was settled or
    /// failed.
    async fn download(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        publish: bool,
    ) -> Option<(Spool, Digest, u64, HeaderMap)> {
        let route = &job.route;
        let spool = match Spool::create(&self.spool) {
            Ok(spool) => spool,
            Err(error) => {
                self.spool_failed(route, &error, "cannot create a spool file");
                flight.settle(Settled::Status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error: no spool".into(),
                ));
                return None;
            }
        };
        let declared = answer
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let upstream_headers = answer.headers.clone();
        let expected = expected_checksums(job, &upstream_headers);
        if publish {
            flight.state.send_replace(State::Streaming(Streaming {
                head: Arc::new(streaming_head(
                    route,
                    &job.plan,
                    &upstream_headers,
                    declared,
                    expected.clone(),
                )),
                spool: spool.clone(),
                written: 0,
                end: End::Open,
            }));
        }
        let fail = |reason: String| {
            if publish {
                flight.end(End::Failed(reason.into()));
            } else {
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: {reason}").into(),
                ));
            }
        };
        // Checksum documents still being read may name any algorithm: every one is hashed.
        let later = job
            .later
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let all = later.is_some();
        let fetched = self
            .fetch_body(
                flight,
                job,
                answer,
                &spool,
                (expected.as_slice(), all),
                publish,
            )
            .await;
        let (hasher, written) = match fetched {
            Ok(fetched) => fetched,
            Err(reason) => {
                fail(reason);
                // The checksum work this fetch started is waited for even so: a fetch leaves
                // only once nothing it started runs (an idle fetcher has nothing in flight).
                if let Some(later) = later {
                    let _ = later.await;
                }
                return None;
            }
        };
        let expected = with_later(job, expected, later).await;
        let (digest, wrong) = hasher.finish(&expected);
        let mismatch = if declared.is_some_and(|declared| declared != written) {
            Some(format!(
                "{written} bytes arrived, not the {} upstream declared",
                declared.unwrap_or_default()
            ))
        } else {
            wrong.map(|expected| format!("the body does not hash to {expected:?}"))
        };
        if let Some(reason) = mismatch {
            self.metrics
                .upstream
                .verification_failures
                .add(1, &attributes(route));
            error!(cache = %route.name, key = %job.key.key, reason, "verification failed; nothing stored");
            fail(format!("verification failed: {reason}"));
            return None;
        }
        if publish {
            flight.end(End::Verified);
        }
        Some((spool, digest, written, upstream_headers))
    }

    /// Reads `answer`'s body into `spool` in order, hashing it (in every algorithm when `all`,
    /// beside the expected digests' own), and publishes each chunk to
    /// `flight`'s waiters when `publish`. Its hashes and length, or why it failed (logged).
    async fn fetch_whole(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        spool: &Spool,
        (expected, all): (&[Checksum], bool),
        publish: bool,
    ) -> std::result::Result<(Hashes, u64), String> {
        let route = &job.route;
        let mut body = answer.into_stream(&self.metrics);
        let mut hasher = Hashes::new(expected, all);
        let mut written = 0u64;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.map_err(|error| {
                warn!(cache = %route.name, key = %job.key.key, %error, "upstream body failed");
                error.to_string()
            })?;
            hasher.update(&chunk);
            let len = chunk.len() as u64;
            if let Err(error) = self.spool_write(spool, written, chunk).await {
                self.spool_failed(route, &error, "cannot write the spool");
                return Err(format!("cannot spool: {error}"));
            }
            written += len;
            if publish {
                flight.wrote(len);
            }
        }
        Ok((hasher, written))
    }

    /// Warns that upstream failed and a client got `status` for it, with nothing cached to
    /// serve: at most once per cache and upstream host every [`WARN_EVERY`], saying how many
    /// were left out since, so a dead upstream cannot flood the log.
    fn unanswered(&self, route: &Route, upstream: &str, failure: &str, status: StatusCode) {
        let host = upstream
            .parse::<http::Uri>()
            .ok()
            .and_then(|uri| uri.host().map(str::to_owned))
            .unwrap_or_default();
        let Some(suppressed) = self.warned.due(route.name.as_str(), &host) else {
            return;
        };
        warn!(
            cache = %route.name,
            host,
            status = status.as_u16(),
            error = failure,
            suppressed,
            "upstream failed and nothing is cached to serve instead"
        );
    }

    /// Logs a spool error, or handles it as a full disk.
    fn spool_failed(&self, route: &Route, error: &std::io::Error, message: &'static str) {
        if io_full(error) {
            self.disk_full(route, "spool", error);
        } else {
            error!(cache = %route.name, %error, message);
        }
    }

    /// Writes a chunk to a spool, or fails as a test asked.
    async fn spool_write(&self, spool: &Spool, offset: u64, chunk: Bytes) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(kind) = *self
            .spool_fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(std::io::Error::from(kind));
        }
        spool.write_at(offset, chunk).await
    }

    /// Streams a body to every waiter through the spool, then commits it.
    async fn stream(&self, flight: &Arc<Flight>, job: &Job, answer: Answer) {
        let Some((spool, digest, size, headers)) = self.download(flight, job, answer, true).await
        else {
            return;
        };
        let now = SystemTime::now();
        let coded = Self::coded(&job.route, &job.plan);
        let mut stored = with_kept(
            entry_headers(&headers, job.route.protocol.stored_fields(), coded),
            &kept_headers(&job.route, &job.plan, &headers),
        );
        if let Some(released) = job.released {
            let ms = released
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis());
            stored.append(aged::RELEASED, ms.to_string());
        }
        let entry = Entry {
            digest,
            size,
            headers: stored,
            validators: validators(&headers),
            fetched_at: now,
            last_used: now,
            group: job.plan.group.clone(),
        };
        let also = job.route.protocol.digest_key(&job.plan, &digest);
        let committed = self
            .commit(
                &job.route,
                &job.key,
                entry.clone(),
                spool_body(spool.clone(), size),
                also,
            )
            .await;
        if committed && coded {
            self.derive(
                &job.route,
                &job.key,
                &entry,
                coded::Source::Spool(spool, size),
            )
            .await;
        }
    }

    /// Stores the blob, then the entry (and under `also`, the protocol's
    /// [`cachedaddy_api::Protocol::digest_key`], too); the index learns it. A failure is logged:
    /// the clients already have verified bytes, and the next request fetches again.
    ///
    /// The digest is pinned from before the put until the entry is in the index, so the orphan
    /// sweep cannot delete the bytes between a put that found them already stored and the
    /// `put_entry` that refers to them again; if the sweep is deleting them right now, the pin
    /// waits for it and the put writes them anew. The blob's lease on the coordinator does the
    /// same against every other replica's sweep.
    async fn commit(
        &self,
        route: &Route,
        at: &EntryKey,
        entry: Entry,
        body: ByteStream,
        also: Option<CacheKey>,
    ) -> bool {
        let span = info_span!(
            target: SPANS,
            "write",
            cachedaddy.cache = route.name.as_str(),
            cachedaddy.bytes = entry.size,
            cachedaddy.digest = %entry.digest,
            otel.status_message = Empty,
        );
        let stored = self
            .commit_work(route, at, entry, body, also)
            .instrument(span.clone())
            .await;
        if !stored {
            span.record("otel.status_message", "not stored");
        }
        stored
    }

    /// [`Inner::commit`]'s work, in its span.
    async fn commit_work(
        &self,
        route: &Route,
        at: &EntryKey,
        entry: Entry,
        body: ByteStream,
        also: Option<CacheKey>,
    ) -> bool {
        let (_pin, _) = self.pins.pin(None, Some(entry.digest)).await;
        // Held until the entry refers to the bytes, so no replica's sweep deletes them between a
        // put that finds them stored and the `put_entry`; dropped (released) on every return.
        let _blob = match Holding::acquire(&self.coordinator, LeaseKey::Blob(entry.digest)).await {
            Ok(held) => held,
            Err(error) => {
                error!(cache = %route.name, key = %at.key, %error, "cannot store the blob: no lease on it");
                return false;
            }
        };
        if let Err(error) = self.blob.put(entry.digest, entry.size, body).await {
            if disk_full(&error) {
                self.disk_full(route, "blob", &error);
            } else {
                error!(cache = %route.name, key = %at.key, %error, "cannot store the blob");
            }
            return false;
        }
        if let Err(error) = self.metadata.put_entry(at.clone(), entry.clone()).await {
            error!(cache = %route.name, key = %at.key, %error, "cannot record the entry");
            return false;
        }
        if let Some(key) = also.filter(|key| *key != at.key) {
            let key = EntryKey {
                cache: route.name.clone(),
                key,
            };
            match self.metadata.put_entry(key.clone(), entry.clone()).await {
                Ok(()) => self
                    .memory
                    .insert(key, Cached::Entry(Arc::new(entry.clone()))),
                Err(error) => {
                    error!(cache = %route.name, key = %key.key, %error, "cannot record the entry under its digest");
                }
            }
        }
        self.memory
            .insert(at.clone(), Cached::Entry(Arc::new(entry)));
        self.pins.committed();
        true
    }

    /// A write found the disk full: logged, counted, and the evictor woken to make room. The
    /// fetch fails; nothing else does.
    fn disk_full(&self, route: &Route, stage: &'static str, error: &dyn std::fmt::Display) {
        error!(cache = %route.name, stage, %error, "the disk is full; this fetch is not stored, and eviction runs now");
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .disk_full
            .add(1, &[cache, ecosystem, KeyValue::new("stage", stage)]);
        self.pins.disk_full();
    }

    /// Downloads a document, rewrites it on the blocking pool within the memory cap, commits the
    /// result and settles the waiters on it.
    #[expect(
        clippy::too_many_lines,
        reason = "download, decode, rewrite, commit and derive, each with its failure"
    )]
    async fn rewrite(&self, flight: &Arc<Flight>, job: &Job, answer: Answer) {
        let Some((spool, _, size, upstream_headers)) =
            self.download(flight, job, answer, false).await
        else {
            return;
        };
        let coded = Self::coded(&job.route, &job.plan);
        // A compressible document is rewritten decoded; the result is stored plain, and its
        // codings derived from it.
        let coding = if coded {
            let value = upstream_headers
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok());
            match coding::Form::of(value) {
                coding::Form::Identity => None,
                coding::Form::Coded(coding) => Some(coding),
                coding::Form::Other => {
                    flight.settle(Settled::Status(
                        StatusCode::BAD_GATEWAY,
                        format!(
                            "bad gateway: the upstream document is in a coding the cache does not decode ({})",
                            value.unwrap_or_default()
                        )
                        .into(),
                    ));
                    return;
                }
            }
        } else {
            None
        };
        let mut body = spool_body(spool, size);
        if let Some(coding) = coding {
            body = coding::decode(coding, body);
        }
        // Reserved as the document grows: three times its decoded size.
        let mut held = Vec::new();
        let mut reserved = 0u64;
        let mut whole = BytesMut::with_capacity(usize::try_from(size).unwrap_or(0));
        while let Some(chunk) = next(&mut body).await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    let (status, what) = if coding.is_some() {
                        (
                            StatusCode::BAD_GATEWAY,
                            "bad gateway: decoding the upstream document",
                        )
                    } else {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal server error: reading the spool",
                        )
                    };
                    flight.settle(Settled::Status(status, format!("{what}: {error}").into()));
                    return;
                }
            };
            let needed = ((whole.len() + chunk.len()) as u64).saturating_mul(REWRITE_FACTOR);
            if needed > reserved {
                let more = (needed - reserved).max(size.saturating_mul(REWRITE_FACTOR));
                let Some(reservation) = self.memory.try_reserve(more) else {
                    flight.settle(Settled::Status(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!(
                            "service unavailable: a document of more than {} bytes is too large to rewrite within the memory cap",
                            whole.len()
                        )
                        .into(),
                    ));
                    return;
                };
                held.push(reservation);
                reserved += more;
            }
            whole.extend_from_slice(&chunk);
        }
        // The protocol's own fields go to the rewrite too, which keeps what still holds of
        // them (a `Link` it points at the cache) in what it returns.
        let document = Document {
            headers: entry_headers(&upstream_headers, job.route.protocol.stored_fields(), false),
            body: whole.freeze(),
        };
        let protocol = Arc::clone(&job.route.protocol);
        let request = job.request.clone();
        let rewritten =
            tokio::task::spawn_blocking(move || protocol.rewrite(&request, document)).await;
        let document = match rewritten {
            Ok(Ok(document)) => document,
            Ok(Err(error)) => {
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: the upstream document cannot be rewritten: {error}")
                        .into(),
                ));
                return;
            }
            Err(error) => {
                flight.settle(Settled::Status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("internal server error: the rewrite failed: {error}").into(),
                ));
                return;
            }
        };
        let now = SystemTime::now();
        let entry = Entry {
            digest: Digest::from_bytes(Sha256::digest(&document.body).into()),
            size: document.body.len() as u64,
            headers: with_kept(
                document.headers,
                &kept_headers(&job.route, &job.plan, &upstream_headers),
            ),
            validators: validators(&upstream_headers),
            fetched_at: now,
            last_used: now,
            group: job.plan.group.clone(),
        };
        if self
            .commit(
                &job.route,
                &job.key,
                entry.clone(),
                once(document.body.clone()),
                None,
            )
            .await
        {
            drop(held);
            // Derived before the waiters are served, so a cold client gets a coding it accepts
            // too; a document's codings take milliseconds (design.md, *Compression*).
            if coded {
                self.derive(
                    &job.route,
                    &job.key,
                    &entry,
                    coded::Source::Bytes(document.body),
                )
                .await;
            }
            flight.settle(Settled::Entry {
                entry,
                result: "miss",
            });
        } else {
            flight.settle(Settled::Status(
                StatusCode::SERVICE_UNAVAILABLE,
                "service unavailable: the rewritten document could not be stored".into(),
            ));
        }
    }

    /// Writes pending touches to the metadata store.
    async fn flush(&self) -> Result<usize> {
        let touches = self.memory.take_touches();
        let count = touches.len();
        if count > 0 {
            self.metadata.touch(touches).await?;
        }
        Ok(count)
    }

    /// Flushes touches every `interval`, or sooner when they pass their share of the memory cap,
    /// until stopped.
    async fn flush_every(self: Arc<Self>, interval: Duration) {
        loop {
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = self.memory.flush_soon.notified() => {}
                () = self.stop.notified() => return,
            }
            if let Err(error) = self.flush().await {
                warn!(%error, "touches could not be written");
            }
        }
    }
}
