//! The stats history in process: an injected clock moves across bucket ends (nothing sleeps),
//! and a redb store in a scratch directory keeps the rows.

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

use super::{
    Clock, Finished, MAX_GROUP_NAME, OTHER_GROUP, Params, Stats, memory_bound, parse_time, rfc3339,
};
use crate::Metrics;
use crate::net::AddrPrefix;
use crate::settings;

/// A clock the test sets.
#[derive(Debug)]
struct Manual(Mutex<SystemTime>);

impl Manual {
    fn at(time: SystemTime) -> Arc<Self> {
        Arc::new(Self(Mutex::new(time)))
    }

    fn set(&self, time: SystemTime) {
        *self.0.lock().unwrap() = time;
    }
}

impl Clock for Manual {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

/// 2026-11-29T00:00:00Z.
const MIDNIGHT: u64 = 1_795_910_400;

/// `h` hours, `m` minutes and `s` seconds after [`MIDNIGHT`].
fn t(h: u64, m: u64, s: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(MIDNIGHT + h * 3600 + m * 60 + s)
}

/// A redb store whose `add_stats` can be made to fail.
#[derive(Debug)]
struct Store {
    inner: RedbMetadataStore,
    fail: AtomicBool,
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
}

struct Harness {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    metrics: Metrics,
    clock: Arc<Manual>,
    stats: Arc<Stats>,
}

fn prefix(text: &str) -> AddrPrefix {
    AddrPrefix::try_from(text.to_owned()).unwrap()
}

fn name(cache: &str) -> CacheName {
    CacheName::new(cache).unwrap()
}

async fn harness(settings: settings::Stats, start: SystemTime) -> Harness {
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

fn office() -> settings::Stats {
    let mut settings = settings::Stats::default();
    settings
        .clients
        .insert("office".to_owned(), vec![prefix("10.0.0.0/8")]);
    settings
        .clients
        .insert("ci".to_owned(), vec![prefix("10.1.0.0/16")]);
    settings
}

impl Harness {
    fn request(&self, cache: &str, group: Option<&str>, client: &str, result: &str, bytes: u64) {
        self.request_status(cache, group, client, result, Some(200), bytes);
    }

    fn request_status(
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
            client: client.parse::<IpAddr>().unwrap(),
            result,
            status,
            bytes,
        });
    }

    async fn rows(&self, period: Period) -> Vec<StatsRow> {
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
    async fn row(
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

    async fn at_flush(&self, time: SystemTime) {
        self.clock.set(time);
        self.stats.flush().await.unwrap();
    }
}

fn group(name: &str) -> Dimension {
    Dimension::Group(name.to_owned())
}

fn client(name: &str) -> Dimension {
    Dimension::Client(name.to_owned())
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn requests_count_per_cache_group_and_named_client() {
    let h = harness(office(), t(10, 0, 5)).await;
    h.request("npm", Some("lodash"), "10.1.2.3", "hit", 100);
    h.request("npm", Some("lodash"), "10.9.9.9", "miss", 200);
    h.request("npm", Some("react"), "192.0.2.1", "coalesced", 300);
    h.request("npm", None, "::ffff:10.1.0.1", "revalidated", 1);
    h.request("npm", Some("react"), "10.1.0.2", "stale", 2);
    h.request("npm", Some("react"), "10.1.0.2", "negative", 0);
    h.request_status("npm", None, "192.0.2.1", "error", Some(502), 0);
    h.request_status("npm", None, "192.0.2.1", "client_gone", None, 0);
    h.request("pypi", Some("numpy"), "192.0.2.1", "pass", 5);
    h.metrics.stats.upstream("npm", None, 4096, false);
    h.metrics.stats.upstream("npm", None, 0, true);
    h.metrics.stats.evicted("npm", 3);
    h.at_flush(t(10, 1, 0)).await;

    let hour = t(10, 0, 0);
    let npm = h.row(Period::Hour, hour, "npm", &Dimension::Cache).await;
    assert_eq!(
        npm,
        StatsCounts {
            requests: 8,
            hits: 1,
            misses: 1,
            revalidated: 1,
            stale: 1,
            coalesced: 1,
            negative: 1,
            errors: 1,
            bytes_served: 603,
            upstream_bytes: 4096,
            upstream_errors: 1,
            evictions: 3,
            storage_bytes: Some(0),
        }
    );
    let lodash = h.row(Period::Hour, hour, "npm", &group("lodash")).await;
    assert_eq!(
        (
            lodash.requests,
            lodash.hits,
            lodash.misses,
            lodash.bytes_served
        ),
        (2, 1, 1, 300)
    );
    assert_eq!(
        lodash.upstream_bytes, 0,
        "a fetch without a group counts in the cache only"
    );
    let react = h.row(Period::Hour, hour, "npm", &group("react")).await;
    assert_eq!((react.requests, react.coalesced, react.stale), (3, 1, 1));
    // The longest prefix names the client: 10.1/16 is ci, the rest of 10/8 office; an IPv4
    // client seen through a dual-stack socket is its IPv4 address.
    let ci = h.row(Period::Hour, hour, "npm", &client("ci")).await;
    assert_eq!((ci.requests, ci.hits, ci.revalidated), (4, 1, 1));
    let office = h.row(Period::Hour, hour, "npm", &client("office")).await;
    assert_eq!((office.requests, office.misses), (1, 1));
    let pypi = h.row(Period::Hour, hour, "pypi", &Dimension::Cache).await;
    assert_eq!((pypi.requests, pypi.hits, pypi.bytes_served), (1, 0, 5));
    // Every row went to the day too.
    let day = h
        .row(Period::Day, t(0, 0, 0), "npm", &Dimension::Cache)
        .await;
    assert_eq!(day, npm);
    assert_eq!(
        h.rows(Period::Hour).await.len(),
        h.rows(Period::Day).await.len()
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn each_flush_lands_in_the_bucket_it_was_counted_in() {
    let h = harness(settings::Stats::default(), t(22, 59, 0)).await;
    h.request("npm", Some("a"), "192.0.2.1", "hit", 1);
    h.clock.set(t(22, 59, 59));
    h.request("npm", Some("a"), "192.0.2.1", "hit", 1);
    // The flush at the bucket's end, a moment late: still 22:00's.
    h.at_flush(t(23, 0, 0) + Duration::from_millis(400)).await;
    h.request("npm", Some("a"), "192.0.2.1", "miss", 1);
    h.at_flush(t(23, 1, 0)).await;
    h.request("npm", Some("a"), "192.0.2.1", "miss", 1);
    h.clock.set(t(23, 59, 59));
    h.request("npm", Some("a"), "192.0.2.1", "miss", 1);
    // Midnight: the new day's first flush still belongs to the old day.
    h.at_flush(t(24, 0, 1)).await;
    h.request("npm", Some("a"), "192.0.2.1", "hit", 1);
    h.at_flush(t(24, 0, 30)).await;

    let cache = Dimension::Cache;
    let at22 = h.row(Period::Hour, t(22, 0, 0), "npm", &cache).await;
    let at23 = h.row(Period::Hour, t(23, 0, 0), "npm", &cache).await;
    let at00 = h.row(Period::Hour, t(24, 0, 0), "npm", &cache).await;
    assert_eq!((at22.requests, at22.hits, at22.misses), (2, 2, 0));
    assert_eq!((at23.requests, at23.hits, at23.misses), (3, 0, 3));
    assert_eq!((at00.requests, at00.hits), (1, 1));
    let today = h.row(Period::Day, t(0, 0, 0), "npm", &cache).await;
    let tomorrow = h.row(Period::Day, t(24, 0, 0), "npm", &cache).await;
    assert_eq!((today.requests, tomorrow.requests), (5, 1));
    let a = h.row(Period::Day, t(0, 0, 0), "npm", &group("a")).await;
    assert_eq!(a.requests, 5);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn groups_past_the_cap_count_as_other_until_the_bucket_ends() {
    let settings = settings::Stats {
        max_groups: 2,
        ..settings::Stats::default()
    };
    let h = harness(settings, t(10, 0, 0)).await;
    for g in ["a", "b", "c", "d", "a"] {
        h.request("npm", Some(g), "192.0.2.1", "hit", 1);
    }
    // A flush within the bucket keeps the groups seen: "c" is still past the cap.
    h.at_flush(t(10, 1, 0)).await;
    h.request("npm", Some("c"), "192.0.2.1", "hit", 1);
    h.at_flush(t(11, 0, 0)).await;
    // A new bucket counts anew.
    h.request("npm", Some("c"), "192.0.2.1", "hit", 1);
    h.at_flush(t(11, 1, 0)).await;

    let at10 = t(10, 0, 0);
    let count = |dim: Dimension, start| {
        let h = &h;
        async move { h.row(Period::Hour, start, "npm", &dim).await.requests }
    };
    assert_eq!(count(group("a"), at10).await, 2);
    assert_eq!(count(group("b"), at10).await, 1);
    assert_eq!(count(group(OTHER_GROUP), at10).await, 3, "c, d and c again");
    assert_eq!(count(group("c"), at10).await, 0);
    assert_eq!(
        count(Dimension::Cache, at10).await,
        6,
        "every request in the total"
    );
    assert_eq!(count(group("c"), t(11, 0, 0)).await, 1);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn a_failed_flush_keeps_its_counts_for_the_next() {
    let h = harness(settings::Stats::default(), t(10, 0, 0)).await;
    h.request("npm", Some("a"), "192.0.2.1", "hit", 10);
    h.store.fail.store(true, Ordering::SeqCst);
    h.clock.set(t(10, 1, 0));
    assert!(h.stats.flush().await.is_err());
    h.request("npm", Some("a"), "192.0.2.1", "hit", 10);
    h.store.fail.store(false, Ordering::SeqCst);
    h.at_flush(t(10, 2, 0)).await;
    let counts = h.row(Period::Hour, t(10, 0, 0), "npm", &group("a")).await;
    assert_eq!((counts.requests, counts.bytes_served), (2, 20));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn retention_prunes_each_period_once_per_bucket() {
    let mut settings = settings::Stats::default();
    settings.hourly_retention.0 = Duration::from_hours(2);
    settings.daily_retention.0 = Duration::from_hours(48);
    let h = harness(settings, t(0, 30, 0)).await;
    for hour in 1..=50 {
        h.request("npm", None, "192.0.2.1", "hit", 1);
        h.at_flush(t(hour, 0, 0)).await;
    }
    let hours: Vec<u64> = h
        .rows(Period::Hour)
        .await
        .iter()
        .filter(|row| row.cache.as_str() == "npm")
        .map(|row| (row.start.duration_since(t(0, 0, 0)).unwrap().as_secs()) / 3600)
        .collect();
    // At 50:00, two hours back is 48:00; the 49:00 flush wrote 48:00's row, 50:00 wrote 49:00's.
    assert_eq!(hours, [48, 49]);
    let days: Vec<u64> = h
        .rows(Period::Day)
        .await
        .iter()
        .filter(|row| row.cache.as_str() == "npm")
        .map(|row| (row.start.duration_since(t(0, 0, 0)).unwrap().as_secs()) / 86_400)
        .collect();
    assert_eq!(
        days,
        [0, 1, 2],
        "48 hours back from 50:00 is day 0's 02:00, so day 0 stays"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn a_short_bucket_rolls_over_like_an_hour() {
    let mut settings = settings::Stats::default();
    settings.bucket.0 = Duration::from_secs(60);
    let h = harness(settings, t(10, 0, 0)).await;
    h.request("npm", None, "192.0.2.1", "hit", 1);
    h.at_flush(t(10, 1, 0)).await;
    h.request("npm", None, "192.0.2.1", "miss", 1);
    h.at_flush(t(10, 2, 0)).await;
    let minutes: Vec<(SystemTime, u64)> = h
        .rows(Period::Hour)
        .await
        .into_iter()
        .filter(|row| row.cache.as_str() == "npm")
        .map(|row| (row.start, row.counts.requests))
        .collect();
    assert_eq!(minutes, [(t(10, 0, 0), 1), (t(10, 1, 0), 1)]);
    // A "day" is 24 buckets: 24 minutes, from a multiple of 24 minutes since the epoch.
    let days: Vec<StatsRow> = h
        .rows(Period::Day)
        .await
        .into_iter()
        .filter(|row| row.cache.as_str() == "npm")
        .collect();
    assert_eq!(days.len(), 1);
    assert_eq!(
        days[0].start,
        t(10, 0, 0),
        "10:00 is 25 such days after midnight"
    );
    assert_eq!(days[0].counts.requests, 2);
    assert_eq!(h.stats.until_next(), Duration::from_secs(60));
    h.clock.set(t(10, 2, 45));
    assert_eq!(
        h.stats.until_next(),
        Duration::from_secs(15),
        "the bucket's end"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn the_next_flush_is_due_at_the_interval_or_the_bucket_end() {
    let h = harness(settings::Stats::default(), t(10, 0, 0)).await;
    assert_eq!(h.stats.until_next(), Duration::from_secs(60));
    h.clock.set(t(10, 59, 30) + Duration::from_millis(250));
    assert_eq!(h.stats.until_next(), Duration::from_millis(29_750));
}

/// Checks an answer against the admin API's schema of it, strictly: what the code answers and
/// what `/openapi.json` says it answers cannot drift apart.
#[track_caller]
fn schema(value: &Value, name: &str) {
    if let Err(mismatch) = crate::docs::schema::check_named(value, name) {
        panic!("the answer does not match the schema {name}: {mismatch}\n{value:#}");
    }
}

fn get<'a>(value: &'a Value, path: &str) -> &'a Value {
    path.split('.')
        .fold(value, |value, key| match key.parse::<usize>() {
            Ok(i) => &value[i],
            Err(_) => &value[key],
        })
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn the_summary_counts_windows_and_what_is_not_flushed_yet() {
    let h = harness(office(), t(10, 0, 0)).await;
    h.request("npm", Some("lodash"), "10.0.0.1", "hit", 100);
    h.at_flush(t(10, 1, 0)).await;
    // Unflushed: counted in every window as the current bucket's.
    h.clock.set(t(10, 2, 0));
    h.request("npm", Some("lodash"), "10.0.0.1", "miss", 50);
    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(get(&summary, "generated_at"), "2026-11-29T10:02:00Z");
    assert_eq!(get(&summary, "bucket_seconds"), 3600);
    assert_eq!(get(&summary, "caches.0.cache"), "npm");
    assert_eq!(get(&summary, "caches.0.ecosystem"), "npm");
    assert_eq!(get(&summary, "caches.0.storage_bytes"), 0);
    for window in ["24h", "7d", "30d"] {
        assert_eq!(
            get(&summary, &format!("caches.0.{window}.requests")),
            2,
            "{window}"
        );
        assert_eq!(get(&summary, &format!("caches.0.{window}.hits")), 1);
        assert_eq!(
            get(&summary, &format!("caches.0.{window}.bytes_served")),
            150
        );
        assert_eq!(get(&summary, &format!("total.{window}.requests")), 2);
        assert!(
            get(&summary, &format!("caches.0.{window}"))
                .get("storage_bytes")
                .is_none(),
            "a window has no storage level: {summary}"
        );
    }
    assert_eq!(get(&summary, "caches.1.cache"), "pypi");
    assert_eq!(get(&summary, "caches.1.24h.requests"), 0);
    assert_eq!(get(&summary, "total.storage_bytes"), 0);

    // An old day is in the 30 days only.
    h.clock.set(t(10, 2, 0) - Duration::from_hours(24 * 10));
    harness_add(&h, "pypi").await;
    h.clock.set(t(10, 2, 0));
    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(get(&summary, "caches.1.24h.requests"), 0);
    assert_eq!(get(&summary, "caches.1.7d.requests"), 0);
    assert_eq!(get(&summary, "caches.1.30d.requests"), 1);
}

/// One request to `cache` flushed at the clock's time.
async fn harness_add(h: &Harness, cache: &str) {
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

fn params(query: &str) -> Params {
    Params::parse(Some(query)).unwrap()
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn a_series_has_a_point_per_bucket() {
    let h = harness(office(), t(8, 30, 0)).await;
    h.request("npm", Some("@types/node"), "10.0.0.1", "hit", 10);
    h.at_flush(t(9, 0, 0)).await;
    h.request("npm", Some("@types/node"), "10.0.0.1", "miss", 20);
    h.request("pypi", None, "192.0.2.1", "miss", 5);
    h.at_flush(t(10, 0, 0)).await;
    h.request("npm", None, "192.0.2.1", "hit", 1);
    h.clock.set(t(10, 30, 0));

    let series = h
        .stats
        .series(&params(
            "period=hour&from=2026-11-29T07:00:00Z&to=2026-11-29T10:00:00Z",
        ))
        .await
        .unwrap();
    schema(&series, "Series");
    assert_eq!(get(&series, "period"), "hour");
    assert_eq!(get(&series, "from"), "2026-11-29T07:00:00Z");
    let points = series["points"].as_array().unwrap();
    let requests: Vec<(&str, u64)> = points
        .iter()
        .map(|p| {
            (
                p["start"].as_str().unwrap(),
                p["requests"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        requests,
        [
            ("2026-11-29T07:00:00Z", 0),
            ("2026-11-29T08:00:00Z", 1),
            ("2026-11-29T09:00:00Z", 2),
            ("2026-11-29T10:00:00Z", 1),
        ],
        "zeros included; the current bucket has what is not flushed yet"
    );
    assert_eq!(
        points[0].get("storage_bytes"),
        None,
        "no level before the first flush"
    );
    assert_eq!(points[1]["storage_bytes"], 0, "both caches' levels, summed");

    let group = h
        .stats
        .series(&params(
            "period=hour&cache=npm&group=%40types%2Fnode&from=1795939200",
        ))
        .await
        .unwrap();
    schema(&group, "Series");
    assert_eq!(get(&group, "group"), "@types/node");
    let requests: Vec<u64> = group["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["requests"].as_u64().unwrap())
        .collect();
    assert_eq!(requests, [1, 1, 0], "from 08:00 to the current bucket");

    let days = h.stats.series(&params("period=day")).await.unwrap();
    schema(&days, "Series");
    let points = days["points"].as_array().unwrap();
    assert_eq!(points.len(), 30, "the last 30 days by default");
    assert_eq!(points[29]["start"], "2026-11-29T00:00:00Z");
    assert_eq!(points[29]["requests"], 4);
    let client = h
        .stats
        .series(&params("period=day&client=office"))
        .await
        .unwrap();
    schema(&client, "Series");
    assert_eq!(client["points"][29]["requests"], 2);

    for (query, error) in [
        ("period=week", "period must be hour or day"),
        (
            "period=hour&from=yesterday",
            "from: \"yesterday\" is not a time",
        ),
        (
            "period=hour&from=2026-11-29&to=2026-11-28",
            "from is after to",
        ),
        ("period=hour&group=a&client=b", "not both"),
        ("period=hour&from=0", "at most 10000"),
    ] {
        let failed = h.stats.series(&params(query)).await.unwrap_err();
        assert!(
            matches!(&failed, Error::Invalid(message) if message.contains(error)),
            "{query}: {failed}"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn top_lists_the_most_first() {
    let h = harness(office(), t(10, 0, 0)).await;
    for (g, n, bytes) in [("a", 1, 900), ("b", 3, 30), ("c", 2, 20)] {
        for _ in 0..n {
            h.request("npm", Some(g), "10.0.0.1", "hit", bytes);
        }
    }
    h.request("pypi", Some("b"), "10.1.0.1", "miss", 1);
    h.at_flush(t(10, 1, 0)).await;
    h.request("npm", Some("c"), "10.0.0.1", "hit", 1);

    let top = h.stats.top(&params("cache=npm")).await.unwrap();
    schema(&top, "Top");
    let names: Vec<(&str, u64)> = top["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["name"].as_str().unwrap(), i["requests"].as_u64().unwrap()))
        .collect();
    assert_eq!(names, [("b", 3), ("c", 3), ("a", 1)], "ties by name");
    let by_bytes = h
        .stats
        .top(&params("sort=bytes_served&limit=1&window=7d"))
        .await
        .unwrap();
    schema(&by_bytes, "Top");
    assert_eq!(get(&by_bytes, "items.0.name"), "a");
    assert_eq!(get(&by_bytes, "items.0.cache"), "npm");
    assert_eq!(by_bytes["items"].as_array().unwrap().len(), 1);
    let clients = h.stats.top(&params("by=client&window=30d")).await.unwrap();
    schema(&clients, "Top");
    let names: Vec<(&str, &str, u64)> = clients["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["cache"].as_str().unwrap(),
                i["name"].as_str().unwrap(),
                i["requests"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(names, [("npm", "office", 7), ("pypi", "ci", 1)]);
    for (query, error) in [
        ("by=package", "by must be group or client"),
        ("window=1y", "window must be"),
        ("sort=fun", "sort must be one of"),
        ("sort=storage_bytes&by=client", "needs by=group"),
        ("limit=0", "limit must be"),
    ] {
        let failed = h.stats.top(&params(query)).await.unwrap_err();
        assert!(
            matches!(&failed, Error::Invalid(message) if message.contains(error)),
            "{query}: {failed}"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn upstream_bytes_count_in_the_group_of_the_fetch() {
    let settings = settings::Stats {
        max_groups: 2,
        ..settings::Stats::default()
    };
    let h = harness(settings, t(10, 0, 0)).await;
    h.request("npm", Some("lodash"), "192.0.2.1", "miss", 10);
    h.metrics.stats.upstream("npm", Some("lodash"), 4096, false);
    h.metrics.stats.upstream("npm", Some("lodash"), 0, true);
    // A group the requests have not named yet in this bucket is made by its fetch; past the cap,
    // a fetch's group is `~other` as a request's is.
    h.metrics.stats.upstream("npm", Some("react"), 100, false);
    h.metrics.stats.upstream("npm", Some("vue"), 7, false);
    h.metrics.stats.upstream("npm", None, 1, false);
    h.at_flush(t(10, 1, 0)).await;

    let hour = t(10, 0, 0);
    let lodash = h.row(Period::Hour, hour, "npm", &group("lodash")).await;
    assert_eq!(
        (
            lodash.requests,
            lodash.upstream_bytes,
            lodash.upstream_errors
        ),
        (1, 4096, 1)
    );
    let react = h.row(Period::Hour, hour, "npm", &group("react")).await;
    assert_eq!((react.requests, react.upstream_bytes), (0, 100));
    let other = h.row(Period::Hour, hour, "npm", &group(OTHER_GROUP)).await;
    assert_eq!(other.upstream_bytes, 7);
    let npm = h.row(Period::Hour, hour, "npm", &Dimension::Cache).await;
    assert_eq!(
        (npm.upstream_bytes, npm.upstream_errors),
        (4096 + 100 + 7 + 1, 1),
        "the cache counts every fetch, grouped or not"
    );
    let day = h
        .row(Period::Day, t(0, 0, 0), "npm", &group("lodash"))
        .await;
    assert_eq!(day.upstream_bytes, 4096);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn a_group_name_past_the_longest_counts_as_other() {
    let h = harness(settings::Stats::default(), t(10, 0, 0)).await;
    let long = "x".repeat(MAX_GROUP_NAME + 1);
    let longest = "y".repeat(MAX_GROUP_NAME);
    h.request("npm", Some(&long), "192.0.2.1", "hit", 1);
    h.request("npm", Some(&longest), "192.0.2.1", "hit", 1);
    h.metrics.stats.upstream("npm", Some(&long), 5, false);
    h.at_flush(t(10, 1, 0)).await;
    let hour = t(10, 0, 0);
    let other = h.row(Period::Hour, hour, "npm", &group(OTHER_GROUP)).await;
    assert_eq!((other.requests, other.upstream_bytes), (1, 5));
    assert_eq!(
        h.row(Period::Hour, hour, "npm", &group(&longest))
            .await
            .requests,
        1
    );
    assert_eq!(
        h.row(Period::Hour, hour, "npm", &group(&long))
            .await
            .requests,
        0
    );
}

#[test]
fn the_accumulator_s_memory_bound_grows_with_groups_clients_and_caches() {
    let defaults = settings::Stats::default();
    // A cache's totals and 1000 groups at 2 KiB each: about 2 MiB a cache.
    assert_eq!(memory_bound(&defaults, 1), 1001 * 2048);
    assert_eq!(memory_bound(&defaults, 20), 20 * 1001 * 2048);
    assert_eq!(memory_bound(&office(), 2), 2 * 1003 * 2048);
    assert_eq!(memory_bound(&defaults, 0), 0);
}

/// An entry of `cache` at `key` in blob `n` of `size` bytes, in `group`.
async fn store_entry(h: &Harness, cache: &str, key: &str, n: u8, size: u64, group: Option<&str>) {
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

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn top_and_the_summary_show_what_groups_and_caches_hold() {
    let h = harness(office(), t(10, 0, 0)).await;
    // big: one 900-byte blob under two keys; many: three small blobs; pypi's b: one.
    store_entry(&h, "npm", "/big/1", 1, 900, Some("big")).await;
    store_entry(&h, "npm", "/big/2", 1, 900, Some("big")).await;
    for (i, key) in ["/many/1", "/many/2", "/many/3"].into_iter().enumerate() {
        store_entry(
            &h,
            "npm",
            key,
            10 + u8::try_from(i).unwrap(),
            30,
            Some("many"),
        )
        .await;
    }
    store_entry(&h, "npm", "/loose", 20, 5, None).await;
    store_entry(&h, "pypi", "/b", 30, 50, Some("b")).await;
    for _ in 0..4 {
        h.request("npm", Some("big"), "10.0.0.1", "hit", 900);
    }
    h.request("npm", Some("many"), "10.0.0.1", "hit", 30);
    h.at_flush(t(10, 1, 0)).await;

    let items = |top: &Value| -> Vec<(String, u64, u64, u64)> {
        top["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    format!(
                        "{}/{}",
                        i["cache"].as_str().unwrap(),
                        i["name"].as_str().unwrap()
                    ),
                    i["storage_bytes"].as_u64().unwrap(),
                    i["objects"].as_u64().unwrap(),
                    i["requests"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let by_storage = h.stats.top(&params("sort=storage_bytes")).await.unwrap();
    schema(&by_storage, "Top");
    assert_eq!(get(&by_storage, "sort"), "storage_bytes");
    assert_eq!(
        items(&by_storage),
        [
            ("npm/big".to_owned(), 900, 2, 4),
            ("npm/many".to_owned(), 90, 3, 1),
            ("pypi/b".to_owned(), 50, 1, 0),
        ],
        "each blob once per group; the window's counts beside, zero for a quiet group"
    );
    let by_objects = h
        .stats
        .top(&params("sort=objects&cache=npm&limit=1"))
        .await
        .unwrap();
    schema(&by_objects, "Top");
    assert_eq!(items(&by_objects), [("npm/many".to_owned(), 90, 3, 1)]);
    // Ranked by a count, groups still carry what they hold.
    let by_requests = h.stats.top(&params("cache=npm")).await.unwrap();
    schema(&by_requests, "Top");
    assert_eq!(
        items(&by_requests),
        [
            ("npm/big".to_owned(), 900, 2, 4),
            ("npm/many".to_owned(), 90, 3, 1),
        ]
    );
    // Clients hold nothing.
    let clients = h.stats.top(&params("by=client")).await.unwrap();
    schema(&clients, "Top");
    assert!(
        clients["items"][0].get("storage_bytes").is_none(),
        "{clients}"
    );
    let failed = h
        .stats
        .top(&params("by=client&sort=objects"))
        .await
        .unwrap_err();
    assert!(
        matches!(&failed, Error::Invalid(message) if message.contains("needs by=group")),
        "{failed}"
    );

    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(get(&summary, "caches.0.cache"), "npm");
    assert_eq!(get(&summary, "caches.0.storage_bytes"), 900 + 90 + 5);
    assert_eq!(get(&summary, "caches.0.objects"), 6);
    assert_eq!(get(&summary, "caches.1.objects"), 1);
    assert_eq!(get(&summary, "total.objects"), 7);
}

#[test]
fn times_format_and_parse() {
    assert_eq!(rfc3339(t(0, 0, 0)), "2026-11-29T00:00:00Z");
    assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    assert_eq!(
        rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400 + 86_399)),
        "2000-02-29T23:59:59Z"
    );
    for text in [
        "2026-11-29T10:11:12Z",
        "2000-02-29T00:00:00Z",
        "1999-12-31T23:59:59Z",
    ] {
        assert_eq!(rfc3339(parse_time(text).unwrap()), text);
    }
    assert_eq!(parse_time("2026-11-29"), Some(t(0, 0, 0)));
    assert_eq!(parse_time("1795910400"), Some(t(0, 0, 0)));
    for bad in [
        "",
        "2026-02-30",
        "2026-13-01",
        "2026-11-29T24:00:00Z",
        "2026-11-29T10:00:00",
        "2026-11-29T10:00:00+05:00",
        "26-11-29",
        "-5",
        "2026-11-29T1:00:00Z",
    ] {
        assert_eq!(parse_time(bad), None, "{bad:?}");
    }
}

#[test]
fn query_strings_decode() {
    let p = params("group=%40types%2Fnode&cache=npm&cache=other&x");
    assert_eq!(p.get("group"), Some("@types/node"));
    assert_eq!(p.get("cache"), Some("npm"), "the first value");
    assert_eq!(p.get("x"), Some(""));
    assert_eq!(p.unknown(&["group", "cache"]), ["x"]);
    assert!(Params::parse(Some("a=%zz")).is_none());
    assert!(Params::parse(Some("a=%ff")).is_none(), "not UTF-8");
    assert!(Params::parse(None).unwrap().get("a").is_none());
}
