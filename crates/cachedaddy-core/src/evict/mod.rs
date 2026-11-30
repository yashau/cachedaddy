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
//! **The orphan sweep**, on one replica at a time (the coordinator's [`LeaseKey::Sweep`]), lists
//! `orphans(now - grace)` and for each blob not in use blocks it, takes the blob's lease on the
//! coordinator (skipping it if a commit anywhere holds it), skips it if a long read anywhere has
//! marked it, asks `forget_orphan`, and only on `true` deletes the bytes, then lifts the block
//! and releases the lease. A commit that refers to the blob again, on any replica, either holds
//! the lease first, so the sweep skips it, or waits for the lease and then puts the bytes again;
//! either way no entry refers to bytes that are gone. The same pass, at most hourly, has the
//! blob store clean what crashed puts left (`BlobStore::clean`).

mod policy;
mod reconcile;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobStore, CacheName, Coordinator, EntryKey, EvictionPolicy, EvictionView, LeaseKey,
    MetadataStore, Result, Stream, Victims,
};
use opentelemetry::KeyValue;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

pub use self::policy::{
    Budget, BudgetConfig, BudgetFactory, CacheLimits, IdleAge, IdleAgeConfig, IdleAgeFactory,
    Limits, MaxSize, MaxSizeConfig, MaxSizeFactory, NamedPolicy, built_in,
};
pub use self::reconcile::Reconciled;
use crate::fetch::memory::Memory;
use crate::fetch::{EvictionParts, Fetcher};
use crate::leases::Holding;
use crate::metrics::{EvictionMetrics, Metrics};
use crate::pins::Pins;
use crate::settings;

/// The most rounds a policy, the emergency or the sweep runs in one pass; each round is at most
/// [`Victims::MAX`] victims.
const MAX_ROUNDS: usize = 64;

/// The least time between two passes a commit or a full disk asks for.
const WAKE_SPACING: Duration = Duration::from_secs(1);

/// How often a replica has the blob store clean what crashed puts left (`BlobStore::clean`),
/// starting with its first sweep.
const CLEAN_EVERY: Duration = Duration::from_hours(1);

/// What must be left of a blob's lease for the sweep to forget and delete the blob under it: far
/// more than the two calls take, so the lease cannot lapse (and a commit elsewhere take it and
/// find the bytes) between them.
const LEASE_MARGIN: Duration = Duration::from_secs(5);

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
    coordinator: Arc<dyn Coordinator>,
    pins: Arc<Pins>,
    memory: Arc<Memory>,
    metrics: EvictionMetrics,
    settings: settings::Eviction,
    config: Mutex<Arc<Config>>,
    /// One pass at a time.
    passing: tokio::sync::Mutex<()>,
    last_emergency: Mutex<Option<Instant>>,
    /// When this replica last had the blob store cleaned.
    last_clean: Mutex<Option<Instant>>,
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
            coordinator,
            pins,
            memory,
        } = fetcher.eviction_parts();
        // The fetcher's bounds for reads other replicas' sweeps must not cut derive from it.
        pins.set_orphan_grace(settings.orphan_grace.0);
        Self {
            inner: Arc::new(Inner {
                blob,
                metadata,
                coordinator,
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
                last_clean: Mutex::new(None),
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

    /// What drops a cache's entries on an operator's request ([`Purger::purge`]), for the admin
    /// listener.
    #[must_use]
    pub fn purger(&self) -> Purger {
        Purger {
            inner: Arc::clone(&self.inner),
        }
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

/// How long a purge waits for entries in use (streamed to a client, or being fetched) to be
/// released before it answers with those left.
const PURGE_WAIT: Duration = Duration::from_secs(10);

/// How often a purge looks again at entries that were in use.
const PURGE_POLL: Duration = Duration::from_millis(100);

/// What a purge did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Purged {
    /// Entries dropped.
    pub purged: u64,
    /// Entries left because they stayed in use for the whole wait; purging again drops them
    /// once they are released.
    pub in_use: u64,
}

/// Drops entries by cache and key prefix, as an eviction does (reason `purge`), for the admin
/// listener's `/purge`. Cheap to clone; it shares the evictor's stores, pins and hot index.
#[derive(Clone)]
pub struct Purger {
    inner: Arc<Inner>,
}

impl fmt::Debug for Purger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Purger").finish_non_exhaustive()
    }
}

impl Purger {
    /// Drops every entry of `cache` whose key starts with `prefix` (every entry for an empty
    /// one): its coded variants and rewritten copies too, since their keys extend it, and the
    /// 404s this replica remembers under it. Entries in use are waited for, up to
    /// [`PURGE_WAIT`]. Their blobs become orphans, deleted by the sweep after the orphan grace
    /// unless another entry refers to them, so a read in progress on any replica finishes.
    ///
    /// # Errors
    ///
    /// [`cachedaddy_api::Error::NotFound`] for a cache that is not configured; the metadata
    /// store's error (unavailable, for one handed over to another process), with how many
    /// entries were dropped before it. Each batch is dropped in one transaction, so none is
    /// applied in part; what was dropped stays dropped, and purging again finishes the job.
    pub async fn purge(
        &self,
        cache: &CacheName,
        prefix: &str,
    ) -> std::result::Result<Purged, PurgeFailed> {
        let mut done = Purged::default();
        match self.inner.purge(cache, prefix, &mut done).await {
            Ok(()) => Ok(done),
            Err(error) => Err(PurgeFailed {
                purged: done.purged,
                error,
            }),
        }
    }
}

/// A purge the metadata store failed partway.
#[derive(Debug)]
pub struct PurgeFailed {
    /// Entries dropped before the failure; they stay dropped.
    pub purged: u64,
    /// The store's error.
    pub error: cachedaddy_api::Error,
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

    /// [`Purger::purge`]: lists a page of the cache's entries under the prefix, evicts them,
    /// and again until none is left, or until those left have been in use for [`PURGE_WAIT`].
    async fn purge(&self, cache: &CacheName, prefix: &str, done: &mut Purged) -> Result<()> {
        let config = self.config();
        if !config.caches.contains_key(cache) {
            return Err(cachedaddy_api::Error::NotFound);
        }
        let deadline = Instant::now() + PURGE_WAIT;
        loop {
            let mut entries = Vec::new();
            {
                let mut listed = self
                    .metadata
                    .entries_with_prefix(cache.clone(), prefix.to_owned());
                while entries.len() < Victims::MAX {
                    match next(&mut listed).await {
                        Some(found) => entries.push(EntryKey {
                            cache: cache.clone(),
                            key: found?.0,
                        }),
                        None => break,
                    }
                }
            }
            if entries.is_empty() {
                break;
            }
            let listed = entries.len() as u64;
            let victims = Victims {
                entries,
                blobs: Vec::new(),
            };
            let dropped = self
                .evict(&config, victims, SystemTime::now(), "purge")
                .await?;
            done.purged += dropped;
            if dropped < listed {
                if Instant::now() >= deadline {
                    done.in_use = listed - dropped;
                    break;
                }
                tokio::time::sleep(PURGE_POLL).await;
            }
        }
        // What only this replica's memory holds under the prefix: remembered 404s.
        self.memory.remove_prefix(cache, prefix);
        Ok(())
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
    /// in use, here or on another replica; then, at most hourly, has the blob store clean what
    /// crashed puts left. Only while this replica holds the sweep's lease: another replica
    /// sweeping now skips it. Returns how many blobs it deleted.
    async fn sweep(&self, now: SystemTime) -> Result<u64> {
        let Some(sweeping) = Holding::try_acquire(&self.coordinator, LeaseKey::Sweep).await? else {
            debug!("another replica is sweeping orphans; this pass leaves them to it");
            return Ok(0);
        };
        let deleted = self.sweep_orphans(now, &sweeping).await;
        if deleted.is_ok() && sweeping.holds_for(LEASE_MARGIN) {
            self.clean().await;
        }
        sweeping.release().await;
        deleted
    }

    async fn sweep_orphans(&self, now: SystemTime, sweeping: &Holding) -> Result<u64> {
        let before = now
            .checked_sub(self.settings.orphan_grace.0)
            .unwrap_or(UNIX_EPOCH);
        let mut deleted = 0;
        'rounds: for _ in 0..MAX_ROUNDS {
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
                if !sweeping.holds_for(LEASE_MARGIN) {
                    warn!("the sweep's lease is running out; the rest waits for a later pass");
                    break 'rounds;
                }
                // In use: a commit or a reader has it, so it waits for a later pass.
                let Some(block) = self.pins.block_digest(digest) else {
                    continue;
                };
                // A commit on some replica holds it, and may have found the bytes stored.
                let Some(lease) =
                    Holding::try_acquire(&self.coordinator, LeaseKey::Blob(digest)).await?
                else {
                    continue;
                };
                // A long read on some replica.
                if self.coordinator.reading(digest).await? || !lease.holds_for(LEASE_MARGIN) {
                    continue;
                }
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
                lease.release().await;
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

    /// Has the blob store clean what crashed puts left, if this replica has not for an hour.
    async fn clean(&self) {
        {
            let mut last = self
                .last_clean
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < CLEAN_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        match self.blob.clean().await {
            Ok(0) => {}
            Ok(removed) => info!(removed, "removed what interrupted blob uploads left behind"),
            Err(error) => {
                warn!(%error, "cannot clean up after interrupted blob uploads; the next hour tries again");
            }
        }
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
