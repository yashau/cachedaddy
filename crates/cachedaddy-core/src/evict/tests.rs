//! The evictor, in process. First the policies alone and combined, the sweep and
//! reconciliation, over a real redb store and filesystem blobs; then, through the fetcher's
//! harness, that what is in use is kept, the orphan race, a full disk and the hot index.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    BlobStore, BlobSummary, BoxFuture, BoxStream, ByteSize, CacheKey, CacheName, Digest, Entry,
    EntryKey, EntrySummary, Error, EvictionView, Headers, MetadataStore, Orphan, Result, Stream,
    Touch, Validators, Victims,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_conformance::support::{body_of, data, sha256};
use cachedaddy_meta_redb::RedbMetadataStore;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::TokioIo;
use tokio::sync::{Notify, Semaphore};

use super::{CacheLimits, Evictor, Limits, Pass, built_in, next};
use crate::fetch::tests::Harness;
use crate::fetch::{Fetcher, Options};
use crate::{InProcessCoordinator, Metrics, settings};

mod capacity;
mod full_disk;
mod in_use;
mod metadata_full;
mod orphan_race;
mod policies;
mod purge;
mod replicas;
mod room;
mod sweep;

// ---------------------------------------------------------------------------------------------
// Helpers.

fn name(cache: &str) -> CacheName {
    CacheName::new(cache).unwrap()
}

fn key(cache: &str, k: &str) -> EntryKey {
    EntryKey {
        cache: name(cache),
        key: CacheKey::new(k),
    }
}

fn limits(caches: Vec<CacheLimits>, max_size: Option<u64>, low_water: u8) -> Limits {
    Limits {
        caches,
        max_size,
        low_water,
    }
}

fn cache(cache: &str, max_size: Option<u64>, max_idle: Option<Duration>) -> CacheLimits {
    CacheLimits {
        name: name(cache),
        ecosystem: "proto".to_owned(),
        max_size,
        max_idle,
        max_size_per_repository: None,
        outside_budget: false,
        uploads: false,
    }
}

fn mins(n: u64) -> Duration {
    Duration::from_secs(60 * n)
}

/// An evictor over `fetcher` for `limits`, with `grace` as the orphan grace and no early sweep
/// for want of room (whatever room the machine running the tests has).
async fn evictor(
    fetcher: &Fetcher,
    metrics: &Metrics,
    limits: &Limits,
    grace: Duration,
) -> Evictor {
    let settings = settings::Eviction {
        low_water: limits.low_water,
        orphan_grace: cachedaddy_api::HumanDuration(grace),
        free_space_low: settings::SpaceMark::Percent(0),
        ..settings::Eviction::default()
    };
    evictor_with(fetcher, metrics, limits, settings).await
}

/// An evictor over `fetcher` for `limits`, with `settings`.
async fn evictor_with(
    fetcher: &Fetcher,
    metrics: &Metrics,
    limits: &Limits,
    settings: settings::Eviction,
) -> Evictor {
    let caches = limits
        .caches
        .iter()
        .map(|c| (c.name.clone(), c.ecosystem.clone()))
        .collect();
    Evictor::new(
        fetcher,
        metrics,
        settings,
        built_in(limits).await.unwrap(),
        caches,
    )
}

/// The sum of a metric's series whose labels include every one of `labels`.
fn metric(metrics: &Metrics, name: &str, labels: &[(&str, &str)]) -> u64 {
    metrics
        .render()
        .unwrap()
        .lines()
        .filter(|line| line.starts_with(name) && !line.starts_with('#'))
        .filter(|line| {
            labels
                .iter()
                .all(|(label, value)| line.contains(&format!("{label}=\"{value}\"")))
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// Waits up to five seconds for `done`.
async fn eventually(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within five seconds");
}

// ---------------------------------------------------------------------------------------------
// The store fixture: redb and filesystem blobs, and a fetcher for the pins and the hot index.

struct Store {
    _dir: tempfile::TempDir,
    blob: Arc<dyn BlobStore>,
    metadata: Arc<dyn MetadataStore>,
    fetcher: Fetcher,
    metrics: Arc<Metrics>,
}

impl Store {
    async fn new() -> Self {
        Self::with(|blob| blob).await
    }

    /// A store whose filesystem blob store is wrapped by `wrap`.
    async fn with(wrap: impl FnOnce(Arc<dyn BlobStore>) -> Arc<dyn BlobStore>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let blob: Arc<dyn BlobStore> = wrap(Arc::new(
            FsBlobStore::open(dir.path().join("blobs")).await.unwrap(),
        ));
        let metadata: Arc<dyn MetadataStore> = Arc::new(
            RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(1 << 20))
                .await
                .unwrap(),
        );
        let metrics = Arc::new(Metrics::new().unwrap());
        let fetcher = Fetcher::new(
            Arc::clone(&blob),
            Arc::clone(&metadata),
            Arc::new(InProcessCoordinator::new()),
            &metrics,
            Options {
                spool: dir.path().join("spool"),
                memory: 64 << 20,
                set_aside: 0,
                touch_interval: Duration::from_hours(1),
                upstream_roots: None,
            },
        )
        .unwrap();
        Self {
            _dir: dir,
            blob,
            metadata,
            fetcher,
            metrics,
        }
    }

    /// Stores `size` bytes made from `seed`, and an entry for them last used `idle` ago.
    async fn put(&self, cache: &str, k: &str, seed: u64, size: u64, idle: Duration) -> Digest {
        let bytes = data(usize::try_from(size).unwrap(), seed);
        let digest = sha256(&bytes);
        self.blob
            .put(digest, size, body_of(&bytes, 64 << 10))
            .await
            .unwrap();
        self.entry(cache, k, digest, size, idle).await;
        digest
    }

    /// An entry for `digest`, last used `idle` ago; its bytes are not stored.
    async fn entry(&self, cache: &str, k: &str, digest: Digest, size: u64, idle: Duration) {
        let at = SystemTime::now() - idle;
        let entry = Entry {
            digest,
            size,
            headers: Headers::new(),
            validators: Validators::default(),
            fetched_at: at,
            last_used: at,
            group: None,
        };
        self.metadata.put_entry(key(cache, k), entry).await.unwrap();
    }

    async fn keys(&self, cache: &str) -> Vec<String> {
        let mut keys = Vec::new();
        let mut entries = self.metadata.entries_by_last_used(name(cache));
        while let Some(entry) = next(&mut entries).await {
            keys.push(entry.unwrap().key.key.as_str().to_owned());
        }
        keys
    }

    async fn size(&self, cache: &str) -> u64 {
        self.metadata.cache_size(name(cache)).await.unwrap()
    }

    async fn evictor(&self, limits: &Limits, grace: Duration) -> Evictor {
        evictor(&self.fetcher, &self.metrics, limits, grace).await
    }

    fn evictions(&self, cache: &str, reason: &str) -> u64 {
        metric(
            &self.metrics,
            "cachedaddy_evictions_total",
            &[("cache", cache), ("reason", reason)],
        )
    }
}

/// An evictor for the harness's cache `test`.
async fn harness_evictor(h: &Harness, limits: &Limits, grace: Duration) -> Evictor {
    evictor(&h.fetcher, &h.metrics, limits, grace).await
}

fn test_cache(max_size: Option<u64>, max_idle: Option<Duration>) -> Vec<CacheLimits> {
    vec![cache("test", max_size, max_idle)]
}

/// Whether a GET of `path` is answered 200 and its body then fails: the head always arrives.
async fn aborted(h: &Harness, path: &str) -> bool {
    let stream = tokio::net::TcpStream::connect(h.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.expect("a response head");
    response.status() == 200 && response.into_body().collect().await.is_err()
}

/// `/data/<len>`'s body.
fn data_of(len: u64) -> Vec<u8> {
    crate::fetch::tests::data(len)
}

/// Allows the token `ops-token`, as the principal `ops`.
#[derive(Debug)]
struct Ops;

impl cachedaddy_api::AuthScheme for Ops {
    fn authenticate<'a>(
        &'a self,
        credential: &'a cachedaddy_api::Credential,
    ) -> BoxFuture<'a, cachedaddy_api::AuthDecision> {
        let allowed =
            matches!(credential, cachedaddy_api::Credential::Token(token) if token == "ops-token");
        Box::pin(async move {
            if allowed {
                cachedaddy_api::AuthDecision::Allow(cachedaddy_api::Principal::configured("ops"))
            } else {
                cachedaddy_api::AuthDecision::Deny
            }
        })
    }
}

/// The admin listener's status and JSON body for `POST <path>` with `ops-token`.
async fn post_admin(h: &Harness, path: &str) -> (u16, serde_json::Value) {
    let stream = tokio::net::TcpStream::connect(h.server().admin_address())
        .await
        .unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::post(path)
        .header("host", "localhost")
        .header("authorization", "Bearer ops-token")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    // Every answer is what the admin API's document says it is.
    let route = path.split('?').next().unwrap_or(path);
    if let Err(mismatch) = crate::docs::schema::check_answer(route, status, &body) {
        panic!("{route} answered {status} off its schema: {mismatch}\n{body:#}");
    }
    (status, body)
}

// ---------------------------------------------------------------------------------------------
// The orphan race.

/// Where the gated store stops, once each when armed.
#[derive(Debug)]
pub(crate) struct Gate {
    /// `orphans` collects its listing, then stops before handing it over.
    at_listing: AtomicBool,
    /// `forget_orphan` forgets, then stops before answering `true`.
    at_forget: AtomicBool,
    /// `get_entry` reads, then stops before answering.
    pub(crate) at_get: AtomicBool,
    /// `get_entry` of this key reads, then stops before answering.
    pub(crate) at_get_of: std::sync::Mutex<Option<EntryKey>>,
    /// Every listing and eviction fails as unavailable, as a store handed over to another
    /// process does; `listings_left` listings still succeed first.
    handed_over: AtomicBool,
    listings_left: AtomicUsize,
    pub(crate) arrived: Notify,
    pub(crate) release: Semaphore,
    put_entries: AtomicUsize,
    /// `put_entry` fails with no space left, as the redb store with its disk full does.
    pub(crate) metadata_full: AtomicBool,
    /// `touch` fails as unavailable, as a store out of service does.
    pub(crate) touch_fails: AtomicBool,
}

impl Gate {
    pub(crate) fn new() -> Self {
        Self {
            at_listing: AtomicBool::new(false),
            at_forget: AtomicBool::new(false),
            at_get: AtomicBool::new(false),
            at_get_of: std::sync::Mutex::new(None),
            handed_over: AtomicBool::new(false),
            listings_left: AtomicUsize::new(0),
            arrived: Notify::new(),
            release: Semaphore::new(0),
            put_entries: AtomicUsize::new(0),
            metadata_full: AtomicBool::new(false),
            touch_fails: AtomicBool::new(false),
        }
    }

    async fn stop(&self) {
        self.arrived.notify_one();
        self.release.acquire().await.unwrap().forget();
    }
}

/// What a store handed over to another process answers.
fn handed_over() -> Error {
    Error::Unavailable("the metadata store is handed over".to_owned())
}

/// A stream of one item.
fn futures_once<T: Send + Unpin + 'static>(item: T) -> impl Stream<Item = T> + Send {
    struct Once<T>(Option<T>);
    impl<T: Unpin> Stream for Once<T> {
        type Item = T;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<T>> {
            Poll::Ready(self.0.take())
        }
    }
    Once(Some(item))
}

/// The redb store with a gate in the orphan sweep's two steps.
#[derive(Debug)]
pub(crate) struct Gated {
    pub(crate) inner: Arc<dyn MetadataStore>,
    pub(crate) gate: Arc<Gate>,
}

/// A listing handed over only after a future resolves.
struct Later<'a> {
    pending: Option<BoxFuture<'a, Result<Vec<Orphan>>>>,
    items: VecDeque<Orphan>,
}

impl Stream for Later<'_> {
    type Item = Result<Orphan>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(pending) = self.pending.as_mut() {
            let listed = std::task::ready!(pending.as_mut().poll(cx));
            self.pending = None;
            match listed {
                Ok(items) => self.items = items.into(),
                Err(error) => return Poll::Ready(Some(Err(error))),
            }
        }
        Poll::Ready(self.items.pop_front().map(Ok))
    }
}

impl EvictionView for Gated {
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        self.inner.cache_size(cache)
    }
    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        self.inner.total_size()
    }
    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        self.inner.orphaned_size()
    }
    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        self.inner.entries_by_last_used(cache)
    }
    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        self.inner.blobs_by_last_used()
    }
    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        self.inner.blob_caches(blob)
    }
}

impl MetadataStore for Gated {
    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        self.inner.cache_objects(cache)
    }
    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: cachedaddy_api::UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>> {
        self.inner.top_groups(cache, order, limit)
    }
    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>> {
        self.inner.group_usage(groups)
    }
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        Box::pin(async move {
            let entry = self.inner.get_entry(key.clone()).await;
            let of = {
                let mut at = self.gate.at_get_of.lock().unwrap();
                if at.as_ref() == Some(&key) {
                    at.take()
                } else {
                    None
                }
            };
            if of.is_some() || self.gate.at_get.swap(false, Ordering::SeqCst) {
                self.gate.stop().await;
            }
            entry
        })
    }
    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.gate.metadata_full.load(Ordering::SeqCst) {
                return Err(Error::Io(std::io::Error::from(
                    std::io::ErrorKind::StorageFull,
                )));
            }
            let result = self.inner.put_entry(key, entry).await;
            self.gate.put_entries.fetch_add(1, Ordering::SeqCst);
            result
        })
    }
    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        self.inner.insert_entry(key, entry)
    }
    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<cachedaddy_api::Bytes>>> {
        self.inner.state(key)
    }
    fn put_state(&self, key: String, value: cachedaddy_api::Bytes) -> BoxFuture<'_, Result<()>> {
        self.inner.put_state(key, value)
    }
    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        let left = self.gate.listings_left.load(Ordering::SeqCst);
        if self.gate.handed_over.load(Ordering::SeqCst) {
            if left == 0 {
                return Box::pin(futures_once(Err(handed_over())));
            }
            self.gate.listings_left.store(left - 1, Ordering::SeqCst);
        }
        self.inner.entries_with_prefix(cache, prefix)
    }
    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        if self.gate.touch_fails.load(Ordering::SeqCst) {
            return Box::pin(async { Err(handed_over()) });
        }
        self.inner.touch(touches)
    }
    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        if self.gate.handed_over.load(Ordering::SeqCst)
            && self.gate.listings_left.load(Ordering::SeqCst) == 0
        {
            return Box::pin(async { Err(handed_over()) });
        }
        self.inner.evict(victims, now)
    }
    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        if !self.gate.at_listing.swap(false, Ordering::SeqCst) {
            return self.inner.orphans(before);
        }
        Box::pin(Later {
            pending: Some(Box::pin(async move {
                let mut listed = Vec::new();
                let mut orphans = self.inner.orphans(before);
                while let Some(digest) = next(&mut orphans).await {
                    listed.push(digest?);
                }
                self.gate.stop().await;
                Ok(listed)
            })),
            items: VecDeque::new(),
        })
    }
    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            let forgot = self.inner.forget_orphan(digest).await?;
            if forgot && self.gate.at_forget.swap(false, Ordering::SeqCst) {
                self.gate.stop().await;
            }
            Ok(forgot)
        })
    }
    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        self.inner.known_blobs(digests)
    }
    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        self.inner.adopt_orphans(blobs, now)
    }
    fn add_stats(&self, flush: cachedaddy_api::StatsFlush) -> BoxFuture<'_, Result<()>> {
        self.inner.add_stats(flush)
    }
    fn stats(
        &self,
        query: cachedaddy_api::StatsQuery,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::StatsRow>>> {
        self.inner.stats(query)
    }
    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        self.inner.prune_stats(hours_before, days_before)
    }
}
