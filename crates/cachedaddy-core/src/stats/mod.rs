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

mod accumulator;
mod query;
mod report;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    CacheName, Dimension, MetadataStore, Result, StatsCounts, StatsFlush, StatsRow,
};

use crate::settings;

use accumulator::Shape;
pub(crate) use accumulator::{Accumulator, Finished};
pub use accumulator::{MAX_GROUP_NAME, MAX_TYPES, OTHER_GROUP, memory_bound};
pub use query::{Params, parse_time, rfc3339};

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
}

#[cfg(test)]
mod tests;
