//! The evictor (R31): the built-in policies and any others, the orphan sweep, startup
//! reconciliation, and what to do when a disk fills up.
//!
//! **A pass**, every `[eviction] interval` and soon after a commit or a full disk (at most once a
//! second): write the pending touches, so the policies see current last-used times; run each
//! policy in order, applying its victims (less anything pinned, see [`crate::pins`]) with one
//! `MetadataStore::evict` call and dropping what it returns from the hot index before the next
//! policy reads the view; after a full disk, one emergency round; then the orphan sweep; then
//! the storage gauges.
//!
//! **The orphan sweep** lists `orphans(now - grace)` and for each blob not in use blocks it,
//! asks `forget_orphan`, and only on `true` deletes the bytes, then lifts the block. A commit
//! that refers to the blob again either pinned it first, so the sweep skipped it, or waits for
//! the block and then puts the bytes again; either way no entry refers to bytes that are gone.

mod policy;
mod reconcile;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobStore, CacheName, EntryKey, EvictionPolicy, EvictionView, MetadataStore, Result, Stream,
    Victims,
};
use opentelemetry::KeyValue;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

pub use self::policy::{
    Budget, BudgetConfig, BudgetFactory, CacheLimits, IdleAge, IdleAgeConfig, IdleAgeFactory,
    Limits, MaxSize, MaxSizeConfig, MaxSizeFactory, NamedPolicy, built_in,
};
pub use self::reconcile::Reconciled;
use crate::fetch::memory::Memory;
use crate::fetch::{EvictionParts, Fetcher};
use crate::metrics::{EvictionMetrics, Metrics};
use crate::pins::Pins;
use crate::settings;

/// The most rounds a policy, the emergency or the sweep runs in one pass; each round is at most
/// [`Victims::MAX`] victims.
const MAX_ROUNDS: usize = 64;

/// The least time between two passes a commit or a full disk asks for.
const WAKE_SPACING: Duration = Duration::from_secs(1);

/// The next item of a stream.
pub(crate) async fn next<S: Stream + Unpin + ?Sized>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pass {
    /// Entries evicted.
    pub evicted: u64,
    /// Orphaned blobs deleted.
    pub deleted: u64,
}

/// The evictor. Build it with [`Evictor::new`], then [`Evictor::spawn`] its periodic task and
/// [`Evictor::spawn_reconcile`] the startup reconciliation; [`Evictor::shutdown`] stops both.
pub struct Evictor {
    inner: Arc<Inner>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl fmt::Debug for Evictor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Evictor")
            .field("settings", &self.inner.settings)
            .finish_non_exhaustive()
    }
}

/// The policies, and the caches whose sizes are reported, as configured now.
#[derive(Debug)]
struct Config {
    policies: Vec<NamedPolicy>,
    /// Each configured cache and its ecosystem.
    caches: BTreeMap<CacheName, String>,
}

struct Inner {
    blob: Arc<dyn BlobStore>,
    metadata: Arc<dyn MetadataStore>,
    pins: Arc<Pins>,
    memory: Arc<Memory>,
    metrics: EvictionMetrics,
    settings: settings::Eviction,
    config: Mutex<Arc<Config>>,
    /// One pass at a time.
    passing: tokio::sync::Mutex<()>,
    last_emergency: Mutex<Option<Instant>>,
    stop: tokio::sync::Notify,
}

impl Evictor {
    /// An evictor over the fetcher's stores, pins and hot index, running `policies` (see
    /// [`built_in`]) and reporting the sizes of `caches` (name and ecosystem).
    #[must_use]
    pub fn new(
        fetcher: &Fetcher,
        metrics: &Metrics,
        settings: settings::Eviction,
        policies: Vec<NamedPolicy>,
        caches: Vec<(CacheName, String)>,
    ) -> Self {
        let EvictionParts {
            blob,
            metadata,
            pins,
            memory,
        } = fetcher.eviction_parts();
        Self {
            inner: Arc::new(Inner {
                blob,
                metadata,
                pins,
                memory,
                metrics: metrics.eviction.clone(),
                settings,
                config: Mutex::new(Arc::new(Config {
                    policies,
                    caches: caches.into_iter().collect(),
                })),
                passing: tokio::sync::Mutex::new(()),
                last_emergency: Mutex::new(None),
                stop: tokio::sync::Notify::new(),
            }),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// Replaces the policies and the caches reported, as a reload does. A size limit's
    /// hysteresis starts afresh.
    pub fn reconfigure(&self, policies: Vec<NamedPolicy>, caches: Vec<(CacheName, String)>) {
        *self
            .inner
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(Config {
            policies,
            caches: caches.into_iter().collect(),
        });
    }

    /// Starts the periodic task: a pass at once, then every interval, and soon after a commit or
    /// a full disk wakes it.
    pub fn spawn(&self) {
        let task = tokio::spawn(Arc::clone(&self.inner).run());
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }

    /// Starts startup reconciliation in the background (see [`Reconciled`]).
    pub fn spawn_reconcile(&self) {
        let inner = Arc::clone(&self.inner);
        let task = tokio::spawn(async move {
            match inner.reconcile().await {
                Ok(found) => info!(
                    stray_blobs = found.strays,
                    missing_blobs = found.missing,
                    "storage reconciled with the metadata store"
                ),
                Err(error) => warn!(%error, "storage reconciliation stopped"),
            }
        });
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }

    /// Runs one pass now.
    ///
    /// # Errors
    ///
    /// The first store error; what was evicted before it stays evicted.
    pub async fn pass(&self) -> Result<Pass> {
        self.inner.pass().await
    }

    /// Runs startup reconciliation now and waits for it.
    ///
    /// # Errors
    ///
    /// The first store error.
    pub async fn reconcile(&self) -> Result<Reconciled> {
        self.inner.reconcile().await
    }

    /// Stops both tasks; a pass in progress is abandoned between store calls.
    pub async fn shutdown(&self) {
        self.inner.stop.notify_waiters();
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Evictor {
    fn drop(&mut self) {
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }
}

impl Inner {
    fn config(&self) -> Arc<Config> {
        Arc::clone(&self.config.lock().unwrap_or_else(PoisonError::into_inner))
    }

    async fn run(self: Arc<Self>) {
        let interval = self.settings.interval.0;
        let mut due = Instant::now();
        let mut last: Option<Instant> = None;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(due) => due = Instant::now() + interval,
                () = self.pins.wake.notified() => {
                    if let Some(last) = last {
                        tokio::time::sleep_until(last + WAKE_SPACING).await;
                    }
                }
                () = self.stop.notified() => return,
            }
            if let Err(error) = self.pass().await {
                warn!(%error, "an eviction pass failed; the next one tries again");
            }
            last = Some(Instant::now());
        }
    }

    async fn pass(&self) -> Result<Pass> {
        let _one = self.passing.lock().await;
        let now = SystemTime::now();
        let touches = self.memory.take_touches();
        if !touches.is_empty() {
            self.metadata.touch(touches).await?;
        }
        let config = self.config();
        let mut pass = Pass::default();
        for named in &config.policies {
            pass.evicted += self
                .apply(&config, named.reason, &*named.policy, now)
                .await?;
        }
        if self.pins.take_disk_full() {
            pass.evicted += self.emergency(&config, now).await?;
        }
        pass.deleted = self.sweep(now).await?;
        self.gauges(&config).await?;
        Ok(pass)
    }

    /// Runs one policy until it chooses nothing, or nothing it chose could go (all in use): a
    /// size limit's last call sees its usage at the mark and stops draining.
    async fn apply(
        &self,
        config: &Config,
        reason: &'static str,
        policy: &dyn EvictionPolicy,
        now: SystemTime,
    ) -> Result<u64> {
        let view: &dyn EvictionView = &*self.metadata;
        let mut evicted = 0;
        for _ in 0..MAX_ROUNDS {
            let victims = policy.choose(view, now).await?;
            if victims.is_empty() {
                break;
            }
            let dropped = self.evict(config, victims, now, reason).await?;
            evicted += dropped;
            if dropped == 0 {
                break;
            }
        }
        Ok(evicted)
    }

    /// A write found the disk full: free the least recently used blobs, a low-water share of
    /// what entries refer to, at most once an interval, whatever the limits say.
    async fn emergency(&self, config: &Config, now: SystemTime) -> Result<u64> {
        {
            let mut last = self
                .last_emergency
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < self.settings.interval.0) {
                return Ok(0);
            }
            *last = Some(Instant::now());
        }
        let view: &dyn EvictionView = &*self.metadata;
        let used = policy::referenced(view).await?;
        let keep =
            u64::try_from(u128::from(used) * u128::from(self.settings.low_water.min(100)) / 100)
                .unwrap_or(used);
        let mut over = (used - keep).max(u64::from(used > 0));
        warn!(
            bytes = over,
            "a disk is full: evicting the least recently used blobs now"
        );
        let mut evicted = 0;
        for _ in 0..MAX_ROUNDS {
            let (victims, freed) = policy::lru_blobs(view, over).await?;
            if victims.is_empty() {
                break;
            }
            let full = victims.len() >= Victims::MAX;
            let dropped = self.evict(config, victims, now, "disk-full").await?;
            evicted += dropped;
            over = over.saturating_sub(freed);
            if !full || dropped == 0 || over == 0 {
                break;
            }
        }
        Ok(evicted)
    }

    /// Applies victims, less those in use: one `evict` call, then the hot index, then the
    /// count. Returns how many entries went.
    async fn evict(
        &self,
        config: &Config,
        victims: Victims,
        now: SystemTime,
        reason: &'static str,
    ) -> Result<u64> {
        let (victims, block) = self.pins.block(victims);
        if victims.is_empty() {
            return Ok(0);
        }
        let dropped = self.metadata.evict(victims, now).await?;
        for key in &dropped {
            self.memory.remove(key);
        }
        drop(block);
        self.count(config, &dropped, reason);
        Ok(dropped.len() as u64)
    }

    fn count(&self, config: &Config, dropped: &[EntryKey], reason: &'static str) {
        let mut by_cache: HashMap<&CacheName, u64> = HashMap::new();
        for key in dropped {
            *by_cache.entry(&key.cache).or_insert(0) += 1;
        }
        for (cache, count) in by_cache {
            let ecosystem = config.caches.get(cache).cloned().unwrap_or_default();
            self.metrics.stats.evicted(cache.as_str(), count);
            self.metrics.evictions.add(
                count,
                &[
                    KeyValue::new("cache", cache.as_str().to_owned()),
                    KeyValue::new("ecosystem", ecosystem),
                    KeyValue::new("reason", reason),
                ],
            );
        }
    }

    /// Deletes the blobs orphaned before the grace period that are still unreferenced and not
    /// in use. Returns how many it deleted.
    async fn sweep(&self, now: SystemTime) -> Result<u64> {
        let before = now
            .checked_sub(self.settings.orphan_grace.0)
            .unwrap_or(UNIX_EPOCH);
        let mut deleted = 0;
        for _ in 0..MAX_ROUNDS {
            let mut batch = Vec::new();
            {
                let mut orphans = self.metadata.orphans(before);
                while batch.len() < Victims::MAX {
                    match next(&mut orphans).await {
                        Some(digest) => batch.push(digest?),
                        None => break,
                    }
                }
            }
            let full = batch.len() == Victims::MAX;
            let mut forgotten = 0;
            for digest in batch {
                // In use: a commit or a reader has it, so it waits for a later pass.
                let Some(block) = self.pins.block_digest(digest) else {
                    continue;
                };
                if !self.metadata.forget_orphan(digest).await? {
                    continue;
                }
                forgotten += 1;
                if let Err(error) = self.blob.delete(digest).await {
                    warn!(%digest, %error, "cannot delete an orphaned blob; it is kept as an orphan for the next sweep");
                    self.readopt(digest, now).await;
                } else {
                    deleted += 1;
                }
                drop(block);
            }
            if !full || forgotten == 0 {
                break;
            }
        }
        if deleted > 0 {
            self.metrics.orphans_deleted.add(deleted, &[]);
        }
        Ok(deleted)
    }

    /// Records again a blob whose record was forgotten but whose bytes could not be deleted, so
    /// a later sweep tries again rather than leaving them for the next startup.
    async fn readopt(&self, digest: cachedaddy_api::Digest, now: SystemTime) {
        if let Ok(Some(size)) = self.blob.head(digest).await
            && let Err(error) = self.metadata.adopt_orphans(vec![(digest, size)], now).await
        {
            warn!(%digest, %error, "cannot record an undeleted blob; startup reconciliation will find it");
        }
    }

    async fn gauges(&self, config: &Config) -> Result<()> {
        for (cache, ecosystem) in &config.caches {
            let used = self.metadata.cache_size(cache.clone()).await?;
            self.metrics.storage_used.record(
                used,
                &[
                    KeyValue::new("cache", cache.as_str().to_owned()),
                    KeyValue::new("ecosystem", ecosystem.clone()),
                ],
            );
        }
        self.metrics
            .storage_used
            .record(self.metadata.total_size().await?, &[]);
        self.metrics
            .orphans_pending
            .record(self.metadata.orphaned_size().await?, &[]);
        Ok(())
    }
}
