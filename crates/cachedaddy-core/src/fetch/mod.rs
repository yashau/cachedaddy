//! The fetcher: the core's [`Handler`]. Given a request and its plan it serves from storage,
//! revalidates, or fetches upstream, coalescing concurrent misses into one fetch (the docs, *A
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
mod answers;
mod append;
mod cache_control;
mod checksums;
mod coded;
mod coding;
mod dependent;
mod fields;
mod flight;
mod flying;
mod heavy;
mod hold;
mod hot;
pub(crate) mod hygiene;
pub(crate) mod memory;
mod parts;
pub(crate) mod range;
mod remote;
mod resolved;
mod rewritten;
mod room;
mod run;
mod serve;
mod spool;
pub(crate) mod stream;
mod tail;
mod tee;
mod uncached;
pub(crate) mod upstream;
mod waits;
pub(crate) mod write;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Algorithm, BlobStore, BoxFuture, ByteStream, Checksum, Class, Coordinator, Digest, Entry,
    EntryKey, Error, Headers, MetadataStore, Method, Plan, Request, Result,
};
use http::HeaderMap;
use opentelemetry::KeyValue;
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use self::answers::{
    held_response, missing, plain, remembered, with_forward, with_outcome, with_served,
};
use self::cache_control::set_cache_control;
use self::fields::{
    entry_headers, header_map, kept_headers, length, none_match, renewed_headers, served_etag,
    served_headers, stored_headers, streamed_not_modified, streaming_head, unmodified_since,
    validators, with_kept,
};
use self::flight::Flight;
use self::hot::Hot;
use self::memory::Memory;
pub use self::remote::Endpoint;
use self::spool::Spool;
use self::stream::unfold;
use self::upstream::Client;
use crate::handler::{Handler, Response};
#[cfg(test)]
use crate::hashing::HashedKey;
use crate::leases::{ReadMark, ReadMarks};
use crate::metrics::{CacheMetrics, Metrics};
use crate::pins::{Pin, Pins};
use crate::route::Route;
use crate::settings;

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
    /// How many fetches `flights` holds, and which have left, set under its lock whenever it
    /// changes: a lookup that finds none in flight (a hit, mostly) need not take the lock (see
    /// [`Inner::in_flight`]).
    flying: flying::Flying,
    /// Told each time a fetch leaves `flights`.
    left: watch::Sender<()>,
    /// The documents being read whole for requests planned from them ([`dependent`]).
    dependencies: dependent::Reads,
    /// What requests planned from another document were resolved to ([`resolved`]).
    resolved: resolved::Resolved,
    /// The documents each fetch's own work waits on ([`waits`]).
    waits: waits::Waits,
    pins: Arc<Pins>,
    /// The reads of blobs going on, marked on the coordinator once they last.
    reads: ReadMarks,
    spool: PathBuf,
    metrics: CacheMetrics,
    /// Upstream hosts' failures warned of, per cache.
    warned: Warned,
    /// The objects to fetch whole next time, not in parts ([`parts::Drifted`]).
    drifted: parts::Drifted,
    stop: tokio::sync::Notify,
    /// How many leases of stopped fetches are being released on tasks of their own.
    releasing: watch::Sender<usize>,
    /// Derivations of coded variants of small documents that may run at once: half the CPUs,
    /// at least one. A big document's take a [`heavy`] slot instead.
    derivations: tokio::sync::Semaphore,
    /// Slots for CPU-heavy work on big documents.
    heavy: heavy::Heavy,
    /// What the minimum release age policy keeps across requests.
    aged: aged::AgedState,
    /// Streams fetches other replicas lead, when this one runs an internal listener.
    peer: OnceLock<crate::replica::Peer>,
    /// Where fetches run: the runtime the fetcher was made on, shared by every CPU, not the
    /// connection worker of the request that started one (the docs, *Connection workers*).
    runtime: tokio::runtime::Handle,
    /// Makes every spool write fail with this error, to test a full disk.
    #[cfg(test)]
    spool_fault: Mutex<Option<std::io::ErrorKind>>,
    /// Holds the next cold request after its lookup, to test what happens meanwhile.
    #[cfg(test)]
    after_lookup: Mutex<Option<tests::Hold>>,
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
        let client =
            Client::new(metrics.cache.clone(), options.upstream_roots).shared_through(&metadata);
        let inner = Arc::new(Inner {
            blob,
            metadata,
            reads: ReadMarks::new(&coordinator),
            coordinator,
            client,
            memory,
            flights: Mutex::new(HashMap::new()),
            flying: flying::Flying::default(),
            left: watch::Sender::new(()),
            dependencies: dependent::Reads::default(),
            resolved: resolved::Resolved::default(),
            waits: waits::Waits::default(),
            pins: Pins::new(),
            spool: options.spool,
            metrics: metrics.cache.clone(),
            warned: Warned::default(),
            drifted: parts::Drifted::default(),
            stop: tokio::sync::Notify::new(),
            releasing: watch::Sender::new(0),
            derivations: tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)),
            ),
            heavy: heavy::Heavy::new(),
            aged: aged::AgedState::default(),
            peer: OnceLock::new(),
            runtime: tokio::runtime::Handle::current(),
            #[cfg(test)]
            spool_fault: Mutex::new(None),
            #[cfg(test)]
            after_lookup: Mutex::new(None),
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
    pub(crate) fn indexed(&self, key: &HashedKey) -> bool {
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

    /// Holds the next cold request after its lookup: says when it got there, and lets it go on
    /// when the sender is used or dropped.
    #[cfg(test)]
    pub(crate) fn hold_after_lookup(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, resume) = tokio::sync::oneshot::channel();
        *self
            .inner
            .after_lookup
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(tests::Hold { reached, resume });
        (at, go)
    }
}

impl Inner {
    /// Where [`Fetcher::hold_after_lookup`] holds a request.
    #[cfg(test)]
    async fn held_after_lookup(&self) {
        let hold = self
            .after_lookup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(tests::Hold { reached, resume }) = hold {
            let _ = reached.send(());
            let _ = resume.await;
        }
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
        // The future itself, boxed: a block around it would be a second copy of its whole state
        // per request, moved when it is first polled.
        let inner = Arc::clone(&self.inner);
        Box::pin(heavy::timed(&self.inner, inner.serve(route, request, plan)))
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

fn attributes(route: &Route) -> [KeyValue; 2] {
    route.labels().clone()
}

/// Every digest a fetched body must match: the plan's SHA-256, the job's (from the request and
/// a checksum document), and those the protocol reads from the answer's fields
/// ([`cachedaddy_api::Protocol::answer_checksums`]), each but the plan's only in an algorithm
/// the protocol lists for the plan ([`checksum_allowed`]).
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
        if checksum_allowed(job, &checksum) && !all.contains(&checksum) {
            all.push(checksum);
        }
    }
    all
}

/// Whether `checksum` is in an algorithm the protocol lists for the job's plan
/// ([`checksum_listed`]).
fn checksum_allowed(job: &Job, checksum: &Checksum) -> bool {
    checksum_listed(&job.route, &job.plan, checksum)
}

/// Whether `checksum` is in an algorithm the route's protocol lists for `plan`
/// ([`cachedaddy_api::Protocol::checksum_algorithms`]): MD5 only where it asks for it. One that
/// is not is dropped, logged.
fn checksum_listed(route: &Route, plan: &Plan, checksum: &Checksum) -> bool {
    let listed = route
        .protocol
        .checksum_algorithms(plan)
        .contains(&checksum.algorithm);
    if !listed {
        debug!(cache = %route.name, key = %plan.key.as_str(), ?checksum, "a checksum in an algorithm the protocol does not list for this object; not checked");
    }
    listed
}

/// The algorithms a body is hashed in while its checksum documents are still being read
/// (`every`), beside the expected digests' own: those the protocol lists for the plan.
fn every_algorithm(job: &Job, every: bool) -> &'static [Algorithm] {
    if every {
        job.route.protocol.checksum_algorithms(&job.plan)
    } else {
        &[]
    }
}

/// The checksum documents' being read for a fetch: their digests, or why the fetch fails (a
/// document waits on the fetch itself, see [`waits`]).
type Later = JoinHandle<std::result::Result<Vec<Checksum>, String>>;

/// `expected` and the digests the checksum documents being read for the job name, once read;
/// or why the fetch fails.
async fn with_later(
    job: &Job,
    mut expected: Vec<Checksum>,
    later: Option<Later>,
) -> std::result::Result<Vec<Checksum>, String> {
    let Some(later) = later else {
        return Ok(expected);
    };
    match later.await {
        Ok(Err(why)) => return Err(why),
        Ok(Ok(more)) => {
            for checksum in more {
                if checksum_allowed(job, &checksum) && !expected.contains(&checksum) {
                    expected.push(checksum);
                }
            }
        }
        Err(error) => {
            warn!(cache = %job.route.name, key = %job.key.key, %error, "reading the checksum documents failed; the object is not verified by them");
        }
    }
    Ok(expected)
}

/// The body's hashes in every algorithm some expected checksum is in, as it streams: SHA-256
/// always (the content address), SHA-1, SHA-512 and MD5 only when asked for, or while expected
/// checksums may still arrive in them.
struct Hashes {
    sha256: Sha256,
    sha1: Option<sha1::Sha1>,
    sha512: Option<sha2::Sha512>,
    md5: Option<md5::Md5>,
}

impl Hashes {
    /// Hashes for `expected`, and for every algorithm in `every` (the protocol's, while its
    /// checksum documents are still being read: [`every_algorithm`]).
    fn new(expected: &[Checksum], every: &[Algorithm]) -> Self {
        let wants = |algorithm| {
            every.contains(&algorithm) || expected.iter().any(|c| c.algorithm == algorithm)
        };
        Self {
            sha256: Sha256::new(),
            sha1: wants(Algorithm::Sha1).then(sha1::Sha1::new),
            sha512: wants(Algorithm::Sha512).then(sha2::Sha512::new),
            md5: wants(Algorithm::Md5).then(md5::Md5::new),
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
        if let Some(md5) = &mut self.md5 {
            md5.update(chunk);
        }
    }

    /// The content address, and the first expected checksum the body does not match.
    fn finish(self, expected: &[Checksum]) -> (Digest, Option<Checksum>) {
        let digest = Digest::from_bytes(self.sha256.finalize().into());
        let sha1 = self.sha1.map(|h| h.finalize().to_vec());
        let sha512 = self.sha512.map(|h| h.finalize().to_vec());
        let md5 = self.md5.map(|h| h.finalize().to_vec());
        let wrong = expected.iter().find(|checksum| {
            let actual = match checksum.algorithm {
                Algorithm::Sha256 => Some(digest.as_bytes().to_vec()),
                Algorithm::Sha1 => sha1.clone(),
                Algorithm::Sha512 => sha512.clone(),
                Algorithm::Md5 => md5.clone(),
            };
            actual.as_deref() != Some(checksum.value.as_slice())
        });
        (digest, wrong.cloned())
    }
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

/// A body of `bytes`, in chunks a store hashes one poll each ([`heavy::chunked`]).
fn once(bytes: Bytes) -> ByteStream {
    heavy::chunked(bytes)
}

/// The whole spool, `size` bytes, as a body; each chunk after the first a poll of its own, as
/// [`heavy::chunked`]'s.
fn spool_body(spool: Spool, size: u64) -> ByteStream {
    unfold((spool, 0u64), move |(spool, offset)| async move {
        if offset >= size {
            return None;
        } else if offset > 0 {
            tokio::task::yield_now().await;
        }
        let read = spool.read_at(offset, size - offset).await;
        let offset = offset + read.as_ref().map_or(size, |chunk| chunk.len() as u64);
        Some((read, (spool, offset)))
    })
}

/// The whole spool as [`spool_body`] gives it, read on the thread that polls it: for work on
/// the blocking pool that drives the body with `block_on`, which must never wait for a thread
/// of the pool's own ([`Spool::read_at_here`]).
fn spool_body_here(spool: Spool, size: u64) -> ByteStream {
    unfold((spool, 0u64), move |(spool, offset)| async move {
        if offset >= size {
            return None;
        }
        let read = spool.read_at_here(offset, size - offset).await;
        let offset = offset + read.as_ref().map_or(size, |chunk| chunk.len() as u64);
        Some((read, (spool, offset)))
    })
}

/// A task stopped when this is dropped: a fetch's lease renewal, with the fetch.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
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
    later: Mutex<Option<Later>>,
    /// An artefact's release time, recorded with its entry ([`aged::RELEASED`]).
    released: Option<SystemTime>,
    /// The key, and the stale entry's blob, pinned while the fetch runs.
    _pin: Pin,
}

impl Inner {
    /// How long the hot index serves an entry before reading the metadata store again: a
    /// quarter of the shortest orphan grace, at most a minute. Another replica's eviction reaches this
    /// one's index within it, so no read here starts on a blob orphaned longer ago than this
    /// (the docs, *Eviction*, *Across replicas*).
    fn recheck(&self) -> Duration {
        (self.pins.orphan_grace() / 4).min(RECHECK_MAX)
    }

    /// A read of `digest` from the blob store, to be marked where every replica's sweep sees it
    /// once it has lasted half the shortest orphan grace ([`ReadMark`]).
    fn read_mark(&self, digest: Digest) -> ReadMark {
        self.reads.start(digest, self.pins.orphan_grace() / 2)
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

    /// Writes pending touches to the metadata store. If it fails (the store is out of service),
    /// they are put back for the next flush: eviction chooses by them, and a full disk is when it
    /// must not take entries in use for cold ones.
    async fn flush(&self) -> Result<usize> {
        let touches = self.memory.take_touches();
        let count = touches.len();
        if count > 0
            && let Err(error) = self.metadata.touch(touches.clone()).await
        {
            self.memory.put_back_touches(touches);
            return Err(error);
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
