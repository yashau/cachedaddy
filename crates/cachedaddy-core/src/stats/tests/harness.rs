//! The harness the stats history's tests share: a clock the test sets, a redb store whose
//! flushes can be made to fail, the history wired to them with a metrics registry, and helpers
//! that record requests and read the rows and the answers back.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobSummary, BoxFuture, BoxStream, ByteSize, CacheKey, CacheName, Digest, Dimension, Entry,
    EntryKey, EntrySummary, Error, EvictionView, MetadataStore, Orphan, Period, Result,
    StatsCounts, StatsFlush, StatsQuery, StatsRow, Touch, Victims,
};
use cachedaddy_meta_redb::RedbMetadataStore;
use serde_json::Value;

use crate::Metrics;
use crate::net::AddrPrefix;
use crate::settings;
use crate::stats::{Clock, Finished, Params, Stats};

/// A clock the test sets.
#[derive(Debug)]
pub(super) struct Manual(Mutex<SystemTime>);

impl Manual {
    pub(super) fn at(time: SystemTime) -> Arc<Self> {
        Arc::new(Self(Mutex::new(time)))
    }

    pub(super) fn set(&self, time: SystemTime) {
        *self.0.lock().unwrap() = time;
    }
}

impl Clock for Manual {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

/// 2026-11-29T00:00:00Z.
pub(super) const MIDNIGHT: u64 = 1_795_910_400;

/// `h` hours, `m` minutes and `s` seconds after [`MIDNIGHT`].
pub(super) fn t(h: u64, m: u64, s: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(MIDNIGHT + h * 3600 + m * 60 + s)
}

/// A redb store whose `add_stats` can be made to fail.
#[derive(Debug)]
pub(super) struct Store {
    inner: RedbMetadataStore,
    pub(super) fail: AtomicBool,
}

impl EvictionView for Store {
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

impl MetadataStore for Store {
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
        self.inner.get_entry(key)
    }
    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        self.inner.put_entry(key, entry)
    }
    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        self.inner.insert_entry(key, entry)
    }
    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        self.inner.entries_with_prefix(cache, prefix)
    }
    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        self.inner.touch(touches)
    }
    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        self.inner.evict(victims, now)
    }
    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        self.inner.orphans(before)
    }
    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        self.inner.forget_orphan(digest)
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
    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<cachedaddy_api::Bytes>>> {
        self.inner.state(key)
    }
    fn put_state(&self, key: String, value: cachedaddy_api::Bytes) -> BoxFuture<'_, Result<()>> {
        self.inner.put_state(key, value)
    }
    fn add_stats(&self, flush: StatsFlush) -> BoxFuture<'_, Result<()>> {
        if self.fail.load(Ordering::SeqCst) {
            return Box::pin(async { Err(Error::Unavailable("the database is down".to_owned())) });
        }
        self.inner.add_stats(flush)
    }
    fn stats(&self, query: StatsQuery) -> BoxFuture<'_, Result<Vec<StatsRow>>> {
        self.inner.stats(query)
    }
    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        self.inner.prune_stats(hours_before, days_before)
    }
    fn stats_start(
        &self,
        period: Period,
        cache: Option<CacheName>,
    ) -> BoxFuture<'_, Result<Option<SystemTime>>> {
        self.inner.stats_start(period, cache)
    }
}

pub(super) struct Harness {
    _dir: tempfile::TempDir,
    pub(super) store: Arc<Store>,
    pub(super) metrics: Metrics,
    pub(super) clock: Arc<Manual>,
    pub(super) stats: Arc<Stats>,
}

pub(super) fn prefix(text: &str) -> AddrPrefix {
    AddrPrefix::try_from(text.to_owned()).unwrap()
}

pub(super) fn name(cache: &str) -> CacheName {
    CacheName::new(cache).unwrap()
}

pub(super) async fn harness(settings: settings::Stats, start: SystemTime) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store {
        inner: RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(1 << 20))
            .await
            .unwrap(),
        fail: AtomicBool::new(false),
    });
    let metrics = Metrics::new().unwrap();
    let clock = Manual::at(start);
    let stats = Stats::new(
        &metrics,
        Arc::clone(&store) as Arc<dyn MetadataStore>,
        settings,
        vec![
            (name("npm"), "npm".to_owned()),
            (name("pypi"), "pypi".to_owned()),
        ],
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    Harness {
        _dir: dir,
        store,
        metrics,
        clock,
        stats,
    }
}

pub(super) fn apps() -> settings::Stats {
    let mut settings = settings::Stats::default();
    settings
        .clients
        .insert("apps".to_owned(), vec![prefix("10.0.0.0/8")]);
    settings
        .clients
        .insert("ci".to_owned(), vec![prefix("10.1.0.0/16")]);
    settings
}

impl Harness {
    pub(super) fn request(
        &self,
        cache: &str,
        group: Option<&str>,
        client: &str,
        result: &str,
        bytes: u64,
    ) {
        self.request_status(cache, group, client, result, Some(200), bytes);
    }

    pub(super) fn request_status(
        &self,
        cache: &str,
        group: Option<&str>,
        client: &str,
        result: &str,
        status: Option<u16>,
        bytes: u64,
    ) {
        self.metrics.stats.request(&Finished {
            cache,
            group,
            kind: None,
            client: client.parse::<IpAddr>().unwrap(),
            result,
            stale: false,
            status,
            bytes,
        });
    }

    /// A request of the type `kind` (`Plan::stats_type`), answered `status` (200 if `None`);
    /// `stale` when a stale copy was asked upstream again for it.
    pub(super) fn request_typed(
        &self,
        cache: &str,
        group: Option<&str>,
        kind: &str,
        (result, stale, status): (&str, bool, Option<u16>),
        bytes: u64,
    ) {
        self.metrics.stats.request(&Finished {
            cache,
            group,
            kind: Some(kind),
            client: "192.0.2.1".parse::<IpAddr>().unwrap(),
            result,
            stale,
            status: Some(status.unwrap_or(200)),
            bytes,
        });
    }

    pub(super) async fn rows(&self, period: Period) -> Vec<StatsRow> {
        self.store
            .stats(StatsQuery {
                period,
                from: UNIX_EPOCH,
                to: t(24 * 400, 0, 0),
                cache: None,
                kind: None,
                name: None,
            })
            .await
            .unwrap()
    }

    /// The stored counts of one row in one bucket.
    pub(super) async fn row(
        &self,
        period: Period,
        start: SystemTime,
        cache: &str,
        dim: &Dimension,
    ) -> StatsCounts {
        self.rows(period)
            .await
            .into_iter()
            .find(|row| row.start == start && row.cache.as_str() == cache && row.dimension == *dim)
            .map_or_else(StatsCounts::default, |row| row.counts)
    }

    pub(super) async fn at_flush(&self, time: SystemTime) {
        self.clock.set(time);
        self.stats.flush().await.unwrap();
    }
}

pub(super) fn group(name: &str) -> Dimension {
    Dimension::Group(name.to_owned())
}

pub(super) fn client(name: &str) -> Dimension {
    Dimension::Client(name.to_owned())
}

pub(super) fn kind(name: &str) -> Dimension {
    Dimension::Type(name.to_owned())
}

/// Checks an answer against the admin API's schema of it, strictly: what the code answers and
/// what `/openapi.json` says it answers cannot drift apart.
#[track_caller]
pub(super) fn schema(value: &Value, name: &str) {
    if let Err(mismatch) = crate::docs::schema::check_named(value, name) {
        panic!("the answer does not match the schema {name}: {mismatch}\n{value:#}");
    }
}

pub(super) fn get<'a>(value: &'a Value, path: &str) -> &'a Value {
    path.split('.')
        .fold(value, |value, key| match key.parse::<usize>() {
            Ok(i) => &value[i],
            Err(_) => &value[key],
        })
}

/// One request to `cache` flushed at the clock's time.
pub(super) async fn harness_add(h: &Harness, cache: &str) {
    h.store
        .add_stats(StatsFlush {
            hour: h.clock.now(),
            day: h.clock.now(),
            rows: vec![StatsRow {
                start: UNIX_EPOCH,
                cache: name(cache),
                dimension: Dimension::Cache,
                counts: StatsCounts {
                    requests: 1,
                    ..StatsCounts::default()
                },
            }],
        })
        .await
        .unwrap();
}

pub(super) fn params(query: &str) -> Params {
    Params::parse(Some(query)).unwrap()
}

/// An entry of `cache` at `key` in blob `n` of `size` bytes, in `group`.
pub(super) async fn store_entry(
    h: &Harness,
    cache: &str,
    key: &str,
    n: u8,
    size: u64,
    group: Option<&str>,
) {
    h.store
        .put_entry(
            EntryKey {
                cache: name(cache),
                key: CacheKey::new(key),
            },
            Entry {
                digest: Digest::from_bytes([n; 32]),
                size,
                headers: cachedaddy_api::Headers::new(),
                validators: cachedaddy_api::Validators::default(),
                fetched_at: t(9, 0, 0),
                last_used: t(9, 0, 0),
                group: group.map(str::to_owned),
            },
        )
        .await
        .unwrap();
}
