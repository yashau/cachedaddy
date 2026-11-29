//! Stats history (R38): counts per cache, per stats group and per named client address prefix,
//! rolled up in hourly and daily buckets in the metadata store, and the JSON the admin listener
//! serves from them (`/stats`, `/stats/top`).
//!
//! **On a request's path** only atomics move: the router adds a finished request to the
//! [`Accumulator`] (a read lock and a few relaxed adds; a write lock only the first time a group
//! is seen in a bucket), the upstream body its bytes when it ends, the evictor what it dropped.
//! The counts are the same events the OpenTelemetry instruments count, at the same call sites,
//! and kept apart from them: `/metrics` and OTLP export the instruments, never these rows, so
//! nothing is counted twice.
//!
//! **Flushes.** [`Stats`] adds what accumulated to the store every `[stats] interval`, at every
//! bucket's end and at shutdown, as one `add_stats` call, so a crash loses at most one interval.
//! A flush's counts belong to the bucket the previous flush happened in (every bucket ends with a
//! flush, so an interval lies in one bucket). A flush that fails puts its counts back, to go with
//! the next one. Replicas sharing a store each add their own counts, and the rows hold the sum.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    CacheName, Dimension, DimensionKind, GroupUsage, MetadataStore, Period, Result, StatsCounts,
    StatsFlush, StatsQuery, StatsRow, UsageOrder,
};
use serde_json::{Map, Value, json};

use crate::net::AddrPrefix;
use crate::settings;

/// The group the groups past `[stats] max_groups` count under, in a bucket, and those whose names
/// are longer than [`MAX_GROUP_NAME`].
pub const OTHER_GROUP: &str = "~other";

/// The longest group name counted under its own name, in bytes: longer than any package, image,
/// module or crate name the protocols make (npm's 214, an OCI repository's 255 with its
/// registry), so only made-up names count as [`OTHER_GROUP`]. With `max_groups` it bounds the
/// accumulator's memory ([`memory_bound`]).
pub const MAX_GROUP_NAME: usize = 512;

/// What one row of the accumulator can take, at most, in bytes: its name (at most
/// [`MAX_GROUP_NAME`]), the map's slot (a `String` and twelve `AtomicU64`s, 120 bytes, at the
/// hash map's 7/8 load and its control byte), the allocator's rounding of the name, and the copy
/// a flush takes (cache and row names, a [`Dimension`], the counts) and the API's live peek holds.
const ROW_BOUND: u64 = 2048;

/// The most memory the stats accumulator holds (R28), counted against the memory cap: per cache,
/// its totals, at most `max_groups` groups and one row per named client, each at most
/// [`ROW_BOUND`] bytes. With the defaults (1000 groups) that is about 2 MiB a cache; a reload
/// that adds caches is not counted again until a restart.
#[must_use]
pub fn memory_bound(settings: &settings::Stats, caches: usize) -> u64 {
    let rows = 1 + settings.max_groups as u64 + settings.clients.len() as u64;
    caches as u64 * rows * ROW_BOUND
}

/// Where the time comes from: the system clock, or a test's.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Now.
    fn now(&self) -> SystemTime;
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// The index of each count in [`StatsCounts::counts`].
mod slot {
    pub(super) const REQUESTS: usize = 0;
    pub(super) const HITS: usize = 1;
    pub(super) const MISSES: usize = 2;
    pub(super) const REVALIDATED: usize = 3;
    pub(super) const STALE: usize = 4;
    pub(super) const COALESCED: usize = 5;
    pub(super) const NEGATIVE: usize = 6;
    pub(super) const ERRORS: usize = 7;
    pub(super) const BYTES_SERVED: usize = 8;
    pub(super) const UPSTREAM_BYTES: usize = 9;
    pub(super) const UPSTREAM_ERRORS: usize = 10;
    pub(super) const EVICTIONS: usize = 11;
}

/// One row's counts in memory.
#[derive(Debug, Default)]
struct Counters([AtomicU64; 12]);

impl Counters {
    fn add(&self, slot: usize, n: u64) {
        if n > 0 {
            self.0[slot].fetch_add(n, Ordering::Relaxed);
        }
    }

    /// The counts, reset to zero.
    fn take(&self) -> StatsCounts {
        StatsCounts::from_counts(
            std::array::from_fn(|i| self.0[i].swap(0, Ordering::Relaxed)),
            None,
        )
    }

    /// The counts, left as they are.
    fn peek(&self) -> StatsCounts {
        StatsCounts::from_counts(
            std::array::from_fn(|i| self.0[i].load(Ordering::Relaxed)),
            None,
        )
    }

    fn put_back(&self, counts: &StatsCounts) {
        for (slot, n) in counts.counts().into_iter().enumerate() {
            self.add(slot, n);
        }
    }
}

/// One cache's counters: its totals, its groups and its named clients seen this bucket.
#[derive(Debug, Default)]
struct CacheCounters {
    total: Counters,
    groups: HashMap<String, Counters>,
    clients: HashMap<String, Counters>,
}

impl CacheCounters {
    /// A group's counters, made if absent: past `max_groups` this bucket, or for a name longer
    /// than [`MAX_GROUP_NAME`], those of [`OTHER_GROUP`].
    fn group(&mut self, group: &str, max_groups: usize) -> &Counters {
        let name = if self.groups.contains_key(group)
            || (self.groups.len() < max_groups && group.len() <= MAX_GROUP_NAME)
        {
            group
        } else {
            OTHER_GROUP
        };
        self.groups.entry(name.to_owned()).or_default()
    }
}

/// What the accumulator needs of the configuration.
#[derive(Debug)]
struct Shape {
    /// Named prefixes, longest first, so the first that contains a client is its name.
    clients: Vec<(String, AddrPrefix)>,
    max_groups: usize,
}

impl Shape {
    fn of(settings: &settings::Stats) -> Self {
        let mut clients: Vec<(String, AddrPrefix)> = settings
            .clients
            .iter()
            .flat_map(|(name, prefixes)| prefixes.iter().map(|p| (name.clone(), *p)))
            .collect();
        clients.sort_by_key(|(_, prefix)| std::cmp::Reverse(prefix.len));
        Self {
            clients,
            max_groups: settings.max_groups,
        }
    }

    fn client(&self, address: IpAddr) -> Option<&str> {
        self.clients
            .iter()
            .find(|(_, prefix)| prefix.contains(address))
            .map(|(name, _)| name.as_str())
    }
}

/// The counts since the last flush, in memory: what the request path adds to.
#[derive(Debug, Default)]
pub(crate) struct Accumulator {
    caches: RwLock<HashMap<String, CacheCounters>>,
    shape: OnceLock<Shape>,
    /// The history flushing these counts, for the admin listener (weak: the history holds the
    /// accumulator).
    stats: OnceLock<Weak<Stats>>,
}

/// One finished request, as the router saw it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Finished<'a> {
    pub(crate) cache: &'a str,
    pub(crate) group: Option<&'a str>,
    pub(crate) client: IpAddr,
    /// The access line's `result`.
    pub(crate) result: &'a str,
    pub(crate) status: Option<u16>,
    pub(crate) bytes: u64,
}

impl Accumulator {
    /// The history flushing these counts, if one was started and is still running.
    pub(crate) fn history(&self) -> Option<Arc<Stats>> {
        self.stats.get().and_then(Weak::upgrade)
    }

    /// Adds a finished request to its cache, its group and its named client.
    pub(crate) fn request(&self, request: &Finished<'_>) {
        let outcome = match request.result {
            "hit" => Some(slot::HITS),
            "miss" => Some(slot::MISSES),
            "revalidated" => Some(slot::REVALIDATED),
            "stale" => Some(slot::STALE),
            "coalesced" => Some(slot::COALESCED),
            "negative" => Some(slot::NEGATIVE),
            _ => None,
        };
        let error = request.status.is_some_and(|status| status >= 500);
        let add = |counters: &Counters| {
            counters.add(slot::REQUESTS, 1);
            if let Some(outcome) = outcome {
                counters.add(outcome, 1);
            }
            counters.add(slot::ERRORS, u64::from(error));
            counters.add(slot::BYTES_SERVED, request.bytes);
        };
        let shape = self.shape.get();
        let client = shape.and_then(|shape| shape.client(request.client));
        let max_groups = self.max_groups();
        {
            let caches = self.read();
            if let Some(cache) = caches.get(request.cache) {
                let group = request.group.map(|g| cache.groups.get(g));
                let named = client.map(|c| cache.clients.get(c));
                // Every row this request adds to exists: the common case, under the read lock.
                if !matches!(group, Some(None)) && !matches!(named, Some(None)) {
                    add(&cache.total);
                    if let Some(Some(group)) = group {
                        add(group);
                    }
                    if let Some(Some(named)) = named {
                        add(named);
                    }
                    return;
                }
            }
        }
        let mut caches = self.write();
        let cache = caches.entry(request.cache.to_owned()).or_default();
        add(&cache.total);
        if let Some(group) = request.group {
            add(cache.group(group, max_groups));
        }
        if let Some(client) = client {
            add(cache.clients.entry(client.to_owned()).or_default());
        }
    }

    /// Adds an upstream body's bytes, and whether its call failed, to a cache and to the group
    /// of the request whose fetch it is (a coalesced fetch's: the first request's, whose key the
    /// others share, and so its group).
    pub(crate) fn upstream(&self, cache: &str, group: Option<&str>, bytes: u64, failed: bool) {
        let add = |counters: &Counters| {
            counters.add(slot::UPSTREAM_BYTES, bytes);
            counters.add(slot::UPSTREAM_ERRORS, u64::from(failed));
        };
        let Some(group) = group else {
            self.total(cache, add);
            return;
        };
        {
            let caches = self.read();
            if let Some(counters) = caches.get(cache)
                && let Some(grouped) = counters.groups.get(group)
            {
                add(&counters.total);
                add(grouped);
                return;
            }
        }
        let max_groups = self.max_groups();
        let mut caches = self.write();
        let counters = caches.entry(cache.to_owned()).or_default();
        add(&counters.total);
        add(counters.group(group, max_groups));
    }

    /// `[stats] max_groups`, or its default before a history is started.
    fn max_groups(&self) -> usize {
        self.shape
            .get()
            .map_or(settings::Stats::default().max_groups, |s| s.max_groups)
    }

    /// Adds evicted entries to a cache.
    pub(crate) fn evicted(&self, cache: &str, entries: u64) {
        self.total(cache, |counters| counters.add(slot::EVICTIONS, entries));
    }

    fn total(&self, cache: &str, add: impl Fn(&Counters)) {
        if let Some(counters) = self.read().get(cache) {
            add(&counters.total);
            return;
        }
        add(&self.write().entry(cache.to_owned()).or_default().total);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, CacheCounters>> {
        self.caches.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, CacheCounters>> {
        self.caches.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every non-zero row, reset to zero. With `new_bucket`, the groups and clients seen are
    /// forgotten too, so each bucket has its own `max_groups`.
    fn take(&self, new_bucket: bool) -> Vec<(String, Dimension, StatsCounts)> {
        let mut caches = self.write();
        let rows = rows(&caches, Counters::take);
        if new_bucket {
            for cache in caches.values_mut() {
                cache.groups.clear();
                cache.clients.clear();
            }
        }
        rows
    }

    /// A cache's totals so far, for tests.
    #[cfg(test)]
    pub(crate) fn totals(&self, cache: &str) -> StatsCounts {
        self.read()
            .get(cache)
            .map_or_else(StatsCounts::default, |c| c.total.peek())
    }

    /// Every non-zero row, left as it is.
    fn peek(&self) -> Vec<(String, Dimension, StatsCounts)> {
        rows(&self.read(), Counters::peek)
    }

    /// Adds rows a failed flush took back in.
    fn put_back(&self, rows: &[(String, Dimension, StatsCounts)]) {
        let mut caches = self.write();
        for (cache, dimension, counts) in rows {
            let cache = caches.entry(cache.clone()).or_default();
            let counters = match dimension {
                Dimension::Cache => &cache.total,
                Dimension::Group(name) => cache.group(name, usize::MAX),
                Dimension::Client(name) => cache.clients.entry(name.clone()).or_default(),
            };
            counters.put_back(counts);
        }
    }
}

fn rows(
    caches: &HashMap<String, CacheCounters>,
    read: impl Fn(&Counters) -> StatsCounts,
) -> Vec<(String, Dimension, StatsCounts)> {
    let mut rows = Vec::new();
    for (name, cache) in caches {
        let mut push = |dimension: Dimension, counters: &Counters| {
            let counts = read(counters);
            if !counts.is_empty() {
                rows.push((name.clone(), dimension, counts));
            }
        };
        push(Dimension::Cache, &cache.total);
        for (group, counters) in &cache.groups {
            push(Dimension::Group(group.clone()), counters);
        }
        for (client, counters) in &cache.clients {
            push(Dimension::Client(client.clone()), counters);
        }
    }
    rows
}

/// The stats history: flushes the accumulator to the metadata store, prunes past retention,
/// and answers the admin listener's `/stats` and `/stats/top`.
pub struct Stats {
    accumulator: Arc<Accumulator>,
    store: Arc<dyn MetadataStore>,
    settings: settings::Stats,
    clock: Arc<dyn Clock>,
    caches: RwLock<Vec<(CacheName, String)>>,
    state: tokio::sync::Mutex<State>,
    task: Mutex<Option<(tokio::task::JoinHandle<()>, Arc<tokio::sync::Notify>)>>,
}

/// What flushes remember.
#[derive(Debug)]
struct State {
    /// When the last flush happened (or the history started): the counts since belong to its
    /// bucket.
    last_flush: SystemTime,
    /// The bucket retention last pruned for, in seconds.
    pruned_for: Option<u64>,
    /// Whether the last flush failed, so the next good one says it recovered.
    failing: bool,
}

impl fmt::Debug for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stats")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// A bucket length's whole seconds.
fn seconds(length: Duration) -> u64 {
    length.as_secs().max(1)
}

/// The start of the bucket of `length` seconds that `time` lies in.
fn floor(time: SystemTime, length: u64) -> u64 {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    secs / length * length
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

impl Stats {
    /// The history for the caches given (name, ecosystem), counting what `metrics`' instruments
    /// count, kept in `store`. Registers itself with `metrics`, so the admin listener serves it;
    /// a second history for the same metrics is not registered.
    pub fn new(
        metrics: &crate::Metrics,
        store: Arc<dyn MetadataStore>,
        settings: settings::Stats,
        caches: Vec<(CacheName, String)>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        let accumulator = Arc::clone(&metrics.stats);
        let _ = accumulator.shape.set(Shape::of(&settings));
        let now = clock.now();
        let stats = Arc::new(Self {
            accumulator: Arc::clone(&accumulator),
            store,
            settings,
            clock,
            caches: RwLock::new(caches),
            state: tokio::sync::Mutex::new(State {
                last_flush: now,
                pruned_for: None,
                failing: false,
            }),
            task: Mutex::new(None),
        });
        let _ = accumulator.stats.set(Arc::downgrade(&stats));
        stats
    }

    /// The caches (name, ecosystem) after a reload: whose storage is recorded, and which the
    /// summary lists.
    pub fn reconfigure(&self, caches: Vec<(CacheName, String)>) {
        *self.caches.write().unwrap_or_else(PoisonError::into_inner) = caches;
    }

    fn bucket(&self) -> u64 {
        seconds(self.settings.bucket.0)
    }

    fn day(&self) -> u64 {
        self.bucket() * 24
    }

    /// Adds what accumulated since the last flush to the store, to the bucket the last flush
    /// happened in, with each cache's storage; then, once per bucket, prunes what is past
    /// retention. On failure the counts are kept for the next flush.
    ///
    /// # Errors
    ///
    /// The store's error.
    pub async fn flush(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let now = self.clock.now();
        let (bucket, day) = (self.bucket(), self.day());
        let start = floor(state.last_flush, bucket);
        let new_bucket = floor(now, bucket) != start;
        let taken = self.accumulator.take(new_bucket);
        let mut rows: BTreeMap<(String, Dimension), StatsCounts> = taken
            .iter()
            .map(|(cache, dimension, counts)| ((cache.clone(), dimension.clone()), *counts))
            .collect();
        let caches = self
            .caches
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for (cache, _) in &caches {
            match self.store.cache_size(cache.clone()).await {
                Ok(size) => {
                    rows.entry((cache.as_str().to_owned(), Dimension::Cache))
                        .or_default()
                        .storage_bytes = Some(size);
                }
                Err(error) => {
                    tracing::debug!(%cache, %error, "stats: cannot read the cache's size");
                }
            }
        }
        let flush = StatsFlush {
            hour: at(start),
            day: at(floor(state.last_flush, day)),
            rows: rows
                .into_iter()
                .filter_map(|((cache, dimension), counts)| {
                    Some(StatsRow {
                        start: at(start),
                        cache: CacheName::new(&cache).ok()?,
                        dimension,
                        counts,
                    })
                })
                .collect(),
        };
        if let Err(error) = self.store.add_stats(flush).await {
            self.accumulator.put_back(&taken);
            if !std::mem::replace(&mut state.failing, true) {
                tracing::warn!(%error, "stats: cannot write the flush; its counts are kept for the next one");
            }
            return Err(error);
        }
        if std::mem::replace(&mut state.failing, false) {
            tracing::info!("stats: flushes written again");
        }
        state.last_flush = now;
        let current = floor(now, bucket);
        if state.pruned_for != Some(current) {
            let hours = now.checked_sub(self.settings.hourly_retention.0);
            let days = now.checked_sub(self.settings.daily_retention.0);
            let hours = hours.map_or(UNIX_EPOCH, |t| at(floor(t, bucket)));
            let days = days.map_or(UNIX_EPOCH, |t| at(floor(t, day)));
            match self.store.prune_stats(hours, days).await {
                Ok(pruned) => {
                    state.pruned_for = Some(current);
                    if pruned > 0 {
                        tracing::debug!(pruned, "stats: rows past retention deleted");
                    }
                }
                Err(error) => tracing::warn!(%error, "stats: cannot delete rows past retention"),
            }
        }
        Ok(())
    }

    /// How long until the next flush is due: `interval`, or the end of the current bucket if
    /// that is sooner.
    fn until_next(&self) -> Duration {
        let now = self.clock.now();
        let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let bucket = Duration::from_secs(self.bucket());
        let into =
            Duration::from_nanos(u64::try_from(since.as_nanos() % bucket.as_nanos()).unwrap_or(0));
        self.settings.interval.0.min(bucket.saturating_sub(into))
    }

    /// Flushes on a schedule (every `interval` and at each bucket's end) until
    /// [`Stats::shutdown`].
    pub fn spawn(self: &Arc<Self>) {
        let stop = Arc::new(tokio::sync::Notify::new());
        let stats = Arc::clone(self);
        let stopped = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tokio::time::sleep(stats.until_next()) => {}
                    () = stopped.notified() => return,
                }
                // Failures are logged and their counts kept.
                let _ = stats.flush().await;
            }
        });
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some((task, stop));
    }

    /// Stops the schedule and flushes once more: at shutdown, after the last request.
    pub async fn shutdown(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((task, stop)) = task {
            stop.notify_one();
            let _ = task.await;
        }
        let _ = self.flush().await;
    }

    /// The rows of `query`, with the counts not flushed yet added to the current bucket's.
    async fn rows(&self, query: StatsQuery) -> Result<Vec<StatsRow>> {
        let mut rows = self.store.stats(query.clone()).await?;
        let length = match query.period {
            Period::Hour => self.bucket(),
            Period::Day => self.day(),
        };
        let start = at(floor(self.clock.now(), length));
        for (cache, dimension, counts) in self.accumulator.peek() {
            let Ok(cache) = CacheName::new(&cache) else {
                continue;
            };
            let row = StatsRow {
                start,
                cache,
                dimension,
                counts,
            };
            if query.matches(&row) {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// `/stats`: per cache and in total, the counts of the last 24 hours (hourly buckets) and of
    /// the last 7 and 30 days (daily buckets, today's included), with each cache's storage now.
    ///
    /// # Errors
    ///
    /// The store's error.
    pub async fn summary(&self) -> Result<Value> {
        let now = self.clock.now();
        let (bucket, day) = (self.bucket(), self.day());
        let windows = [
            (
                "24h",
                Period::Hour,
                floor(now, bucket).saturating_sub(23 * bucket),
            ),
            ("7d", Period::Day, floor(now, day).saturating_sub(6 * day)),
            ("30d", Period::Day, floor(now, day).saturating_sub(29 * day)),
        ];
        let caches = self
            .caches
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut per_cache: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut total = Map::new();
        for (window, period, from) in windows {
            let rows = self
                .rows(StatsQuery {
                    period,
                    from: at(from),
                    to: now + Duration::from_secs(day),
                    cache: None,
                    kind: Some(DimensionKind::Cache),
                    name: None,
                })
                .await?;
            let mut sums: BTreeMap<String, StatsCounts> = caches
                .iter()
                .map(|(name, _)| (name.as_str().to_owned(), StatsCounts::default()))
                .collect();
            let mut all = StatsCounts::default();
            for row in &rows {
                let counts = StatsCounts {
                    storage_bytes: None,
                    ..row.counts
                };
                sums.entry(row.cache.as_str().to_owned())
                    .or_default()
                    .add(&counts);
                all.add(&counts);
            }
            for (cache, counts) in sums {
                per_cache
                    .entry(cache)
                    .or_default()
                    .insert(window.to_owned(), json!(counts));
            }
            total.insert(window.to_owned(), json!(all));
        }
        let mut storage_total = 0u64;
        let mut objects_total = 0u64;
        let mut listed = Vec::new();
        for (cache, mut fields) in per_cache {
            let configured = caches.iter().find(|(name, _)| name.as_str() == cache);
            let mut item = Map::new();
            item.insert("cache".to_owned(), json!(cache));
            item.insert(
                "ecosystem".to_owned(),
                configured.map_or(Value::Null, |(_, ecosystem)| json!(ecosystem)),
            );
            item.insert("configured".to_owned(), json!(configured.is_some()));
            if let Some((name, _)) = configured {
                let size = self.store.cache_size(name.clone()).await?;
                let objects = self.store.cache_objects(name.clone()).await?;
                storage_total += size;
                objects_total += objects;
                item.insert("storage_bytes".to_owned(), json!(size));
                item.insert("objects".to_owned(), json!(objects));
            }
            item.append(&mut fields);
            listed.push(Value::Object(item));
        }
        total.insert(
            "storage_bytes".to_owned(),
            json!(self.store.total_size().await?),
        );
        total.insert("storage_bytes_cached".to_owned(), json!(storage_total));
        total.insert("objects".to_owned(), json!(objects_total));
        Ok(json!({
            "generated_at": rfc3339(now),
            "bucket_seconds": bucket,
            "caches": listed,
            "total": total,
        }))
    }

    /// `/stats?period=hour|day`: one point per bucket from `from` to `to` (zeros included), for
    /// every cache together or one, and for a whole cache or one group or client.
    ///
    /// # Errors
    ///
    /// [`cachedaddy_api::Error::Invalid`] for a bad parameter; the store's error.
    #[expect(
        clippy::too_many_lines,
        reason = "the parameters, the query and the points, read in one place"
    )]
    pub async fn series(&self, params: &Params) -> Result<Value> {
        let now = self.clock.now();
        let invalid = |message: String| cachedaddy_api::Error::Invalid(message);
        let period = match params.get("period") {
            Some("hour") => Period::Hour,
            Some("day") => Period::Day,
            other => {
                return Err(invalid(format!(
                    "period must be hour or day, not {:?}",
                    other.unwrap_or("")
                )));
            }
        };
        let length = match period {
            Period::Hour => self.bucket(),
            Period::Day => self.day(),
        };
        let current = floor(now, length);
        let to = match params.get("to") {
            Some(to) => floor(
                parse_time(to).ok_or_else(|| invalid(format!("to: {to:?} is not a time")))?,
                length,
            ),
            None => current,
        };
        let from = match params.get("from") {
            Some(from) => floor(
                parse_time(from).ok_or_else(|| invalid(format!("from: {from:?} is not a time")))?,
                length,
            ),
            None => to.saturating_sub(length * if period == Period::Hour { 23 } else { 29 }),
        };
        if from > to {
            return Err(invalid("from is after to".to_owned()));
        }
        let points = (to - from) / length + 1;
        if points > MAX_POINTS {
            return Err(invalid(format!(
                "{points} buckets asked for; at most {MAX_POINTS} at once"
            )));
        }
        let cache = params
            .get("cache")
            .map(|name| {
                CacheName::new(name)
                    .map_err(|_| invalid(format!("cache: {name:?} is not a cache name")))
            })
            .transpose()?;
        let (kind, name) = match (params.get("group"), params.get("client")) {
            (Some(_), Some(_)) => {
                return Err(invalid("give group or client, not both".to_owned()));
            }
            (Some(group), None) => (DimensionKind::Group, Some(group.to_owned())),
            (None, Some(client)) => (DimensionKind::Client, Some(client.to_owned())),
            (None, None) => (DimensionKind::Cache, None),
        };
        let rows = self
            .rows(StatsQuery {
                period,
                from: at(from),
                to: at(to + length),
                cache: cache.clone(),
                kind: Some(kind),
                name: name.clone(),
            })
            .await?;
        let mut sums: BTreeMap<u64, StatsCounts> = (0..points)
            .map(|i| (from + i * length, StatsCounts::default()))
            .collect();
        // Storage is a level per cache: summed across caches, the latest level of each.
        let mut levels: BTreeMap<u64, BTreeMap<String, u64>> = BTreeMap::new();
        for row in rows {
            let start = floor(row.start, length);
            if let Some(level) = row.counts.storage_bytes {
                levels
                    .entry(start)
                    .or_default()
                    .insert(row.cache.as_str().to_owned(), level);
            }
            if let Some(sum) = sums.get_mut(&start) {
                sum.add(&StatsCounts {
                    storage_bytes: None,
                    ..row.counts
                });
            }
        }
        let points: Vec<Value> = sums
            .into_iter()
            .map(|(start, mut counts)| {
                counts.storage_bytes = levels.get(&start).map(|l| l.values().sum());
                let mut point = Map::new();
                point.insert("start".to_owned(), json!(rfc3339(at(start))));
                if let Value::Object(mut fields) = json!(counts) {
                    point.append(&mut fields);
                }
                Value::Object(point)
            })
            .collect();
        Ok(json!({
            "period": match period { Period::Hour => "hour", Period::Day => "day" },
            "bucket_seconds": length,
            "from": rfc3339(at(from)),
            "to": rfc3339(at(to)),
            "cache": cache.as_ref().map(CacheName::as_str),
            "group": (kind == DimensionKind::Group).then_some(name.as_deref()).flatten(),
            "client": (kind == DimensionKind::Client).then_some(name.as_deref()).flatten(),
            "points": points,
        }))
    }

    /// `/stats/top`: the groups or named clients with the most of one count over the last 24
    /// hours, 7 or 30 days, for every cache or one; or the groups holding the most storage or
    /// objects now. Groups carry their storage and objects now beside their counts.
    ///
    /// # Errors
    ///
    /// [`cachedaddy_api::Error::Invalid`] for a bad parameter; the store's error.
    #[expect(
        clippy::too_many_lines,
        reason = "the parameters, the two rankings and the items, read in one place"
    )]
    pub async fn top(&self, params: &Params) -> Result<Value> {
        let now = self.clock.now();
        let invalid = |message: String| cachedaddy_api::Error::Invalid(message);
        let kind = match params.get("by").unwrap_or("group") {
            "group" => DimensionKind::Group,
            "client" => DimensionKind::Client,
            other => {
                return Err(invalid(format!(
                    "by must be group or client, not {other:?}"
                )));
            }
        };
        let (bucket, day) = (self.bucket(), self.day());
        let window = params.get("window").unwrap_or("24h");
        let (period, from) = match window {
            "24h" => (Period::Hour, floor(now, bucket).saturating_sub(23 * bucket)),
            "7d" => (Period::Day, floor(now, day).saturating_sub(6 * day)),
            "30d" => (Period::Day, floor(now, day).saturating_sub(29 * day)),
            other => {
                return Err(invalid(format!(
                    "window must be 24h, 7d or 30d, not {other:?}"
                )));
            }
        };
        let sort = params.get("sort").unwrap_or("requests");
        let usage = match sort {
            "storage_bytes" => Some(UsageOrder::Bytes),
            "objects" => Some(UsageOrder::Objects),
            _ => None,
        };
        let index = SORTS.iter().position(|name| *name == sort);
        if index.is_none() && usage.is_none() {
            return Err(invalid(format!(
                "sort must be one of {}, storage_bytes, objects, not {sort:?}",
                SORTS.join(", ")
            )));
        }
        if usage.is_some() && kind != DimensionKind::Group {
            return Err(invalid(format!(
                "sort={sort} ranks groups by what they hold: it needs by=group"
            )));
        }
        let limit = match params.get("limit") {
            Some(limit) => limit
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=MAX_TOP).contains(n))
                .ok_or_else(|| invalid(format!("limit must be from 1 to {MAX_TOP}")))?,
            None => 20,
        };
        let cache = params
            .get("cache")
            .map(|name| {
                CacheName::new(name)
                    .map_err(|_| invalid(format!("cache: {name:?} is not a cache name")))
            })
            .transpose()?;
        let rows = self
            .rows(StatsQuery {
                period,
                from: at(from),
                to: now + Duration::from_secs(day),
                cache: cache.clone(),
                kind: Some(kind),
                name: None,
            })
            .await?;
        let mut sums: BTreeMap<(String, String), StatsCounts> = BTreeMap::new();
        for row in rows {
            sums.entry((
                row.cache.as_str().to_owned(),
                row.dimension.name().to_owned(),
            ))
            .or_default()
            .add(&row.counts);
        }
        // Ranked by what the groups hold now (the store keeps it with the entries), or by a
        // count over the window; most first, ties by cache and name, so the order is stable.
        let (items, held): (Vec<((String, String), StatsCounts)>, Vec<GroupUsage>) =
            if let Some(order) = usage {
                let held = self.store.top_groups(cache.clone(), order, limit).await?;
                let items = held
                    .iter()
                    .map(|usage| {
                        let key = (usage.cache.as_str().to_owned(), usage.group.clone());
                        let counts = sums.get(&key).copied().unwrap_or_default();
                        (key, counts)
                    })
                    .collect();
                (items, held)
            } else {
                let index = index.unwrap_or_default();
                let mut items: Vec<((String, String), StatsCounts)> = sums.into_iter().collect();
                items.sort_by(|a, b| {
                    b.1.counts()[index]
                        .cmp(&a.1.counts()[index])
                        .then(a.0.cmp(&b.0))
                });
                items.truncate(limit);
                let held = if kind == DimensionKind::Group {
                    let groups = items
                        .iter()
                        .filter_map(|((cache, name), _)| {
                            Some((CacheName::new(cache).ok()?, name.clone()))
                        })
                        .collect();
                    self.store.group_usage(groups).await?
                } else {
                    Vec::new()
                };
                (items, held)
            };
        let items: Vec<Value> = items
            .into_iter()
            .map(|((cache, name), counts)| {
                let mut item = Map::new();
                if let Value::Object(mut fields) = json!(counts) {
                    item.append(&mut fields);
                }
                if kind == DimensionKind::Group {
                    let now = held
                        .iter()
                        .find(|u| u.cache.as_str() == cache && u.group == name);
                    item.insert(
                        "storage_bytes".to_owned(),
                        json!(now.map_or(0, |u| u.bytes)),
                    );
                    item.insert("objects".to_owned(), json!(now.map_or(0, |u| u.objects)));
                }
                let mut named = Map::new();
                named.insert("cache".to_owned(), json!(cache));
                named.insert("name".to_owned(), json!(name));
                named.append(&mut item);
                Value::Object(named)
            })
            .collect();
        Ok(json!({
            "by": kind.as_str(),
            "window": window,
            "sort": sort,
            "cache": cache.as_ref().map(CacheName::as_str),
            "items": items,
        }))
    }
}

/// The counts `/stats/top` sorts by, in [`StatsCounts::counts`] order.
const SORTS: [&str; 12] = [
    "requests",
    "hits",
    "misses",
    "revalidated",
    "stale",
    "coalesced",
    "negative",
    "errors",
    "bytes_served",
    "upstream_bytes",
    "upstream_errors",
    "evictions",
];

/// The most buckets one `/stats?period=` answer has.
const MAX_POINTS: u64 = 10_000;

/// The most items `/stats/top` lists.
const MAX_TOP: usize = 1000;

/// A query string's parameters, percent-decoded; a repeated one keeps its first value.
#[derive(Debug, Default)]
pub struct Params(Vec<(String, String)>);

impl Params {
    /// Parses `query` (`a=1&b=x%2Fy`); `None` if an escape is broken or not UTF-8.
    #[must_use]
    pub fn parse(query: Option<&str>) -> Option<Self> {
        let mut params = Vec::new();
        for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            params.push((decode(name)?, decode(value)?));
        }
        Some(Self(params))
    }

    /// The first value of `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
    }

    /// The names given that are not in `known`.
    #[must_use]
    pub fn unknown(&self, known: &[&str]) -> Vec<&str> {
        self.0
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| !known.contains(name))
            .collect()
    }
}

/// Percent-decodes `text`, `+` as a space.
fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut input = text.bytes();
    while let Some(byte) = input.next() {
        match byte {
            b'%' => {
                let hex = [input.next()?, input.next()?];
                let hex = std::str::from_utf8(&hex).ok()?;
                bytes.push(u8::from_str_radix(hex, 16).ok()?);
            }
            b'+' => bytes.push(b' '),
            byte => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).ok()
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian), and back: Howard Hinnant's
/// algorithms.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `time` as RFC 3339 in UTC, to the second: `2026-11-29T10:00:00Z`.
#[must_use]
pub fn rfc3339(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// A time as the stats API takes it: seconds since the Unix epoch, or RFC 3339 in UTC to the
/// second (`2026-11-29T10:00:00Z`), or a date (`2026-11-29`, its midnight UTC).
#[must_use]
pub fn parse_time(text: &str) -> Option<SystemTime> {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text.parse().ok().map(at);
    }
    let (date, clock) = match text.split_once('T') {
        Some((date, clock)) => (date, Some(clock.strip_suffix('Z')?)),
        None => (text, None),
    };
    let number = |s: &str, len: usize| -> Option<u32> {
        (s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let mut parts = date.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hour, minute, second) = match clock {
        Some(clock) => {
            let mut parts = clock.split(':');
            let parsed = (
                number(parts.next()?, 2)?,
                number(parts.next()?, 2)?,
                number(parts.next()?, 2)?,
            );
            if parts.next().is_some() {
                return None;
            }
            parsed
        }
        None => (0, 0, 0),
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(i64::from(year), month, day);
    // A day past the month's end (2026-02-30) is not a date.
    if civil_from_days(days) != (i64::from(year), month, day) {
        return None;
    }
    let secs = u64::try_from(days).ok()? * 86_400
        + u64::from(hour) * 3600
        + u64::from(minute) * 60
        + u64::from(second);
    Some(at(secs))
}

#[cfg(test)]
mod tests;
