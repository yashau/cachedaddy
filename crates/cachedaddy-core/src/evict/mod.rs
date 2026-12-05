//! The evictor (R31): the built-in policies and any others, the orphan sweep, startup
//! reconciliation, and what to do when a disk fills up.
//!
//! **A pass**, every `[eviction] interval` and soon after a commit or a full disk (at most once a
//! second): write the pending touches, so the policies see current last-used times; run each
//! policy in order, applying its victims (less anything pinned, see [`crate::pins`]) with one
//! `MetadataStore::evict` call and dropping what it returns from the hot index before the next
//! policy reads the view; then the orphan sweep; after a full disk, one emergency round, less
//! what the sweep freed; then the storage gauges.
//!
//! **The orphan sweep**, on one replica at a time (the coordinator's [`LeaseKey::Sweep`]), lists
//! `orphans(now - grace)` and for each blob not in use blocks it, takes the blob's lease on the
//! coordinator (skipping it if a commit anywhere holds it), skips it if a long read anywhere has
//! marked it, asks `forget_orphan`, and only on `true` deletes the bytes, then lifts the block
//! and releases the lease. A commit that refers to the blob again, on any replica, either holds
//! the lease first, so the sweep skips it, or waits for the lease and then puts the bytes again;
//! either way no entry refers to bytes that are gone. The same pass, at most hourly, has the
//! blob store clean what crashed puts left (`BlobStore::clean`).
//!
//! **Short of room** (the blob store below `free_space_low`, counting the bytes writes under way
//! have reserved ([`crate::reserve`]) as used, or a write found the disk full), the
//! sweep lists `orphans(now - orphan_grace_min)` instead, oldest first, and deletes the oldest
//! until it has freed the shortfall, the same way, blob by blob: what keeps a commit's bytes is
//! the pin, the block, the blob's lease and `forget_orphan`, none of which depends on the grace.
//! What does is a read on another replica, whose bounds derive from the shortest grace a sweep
//! may use ([`settings::Eviction::grace_floor`]). A single process on a filesystem has no such
//! read, so there the oldest orphans go whatever their age (`Inner::floor`); nor do processes
//! sharing a filesystem on one machine, which the blob store tells the sweep each time it would
//! delete one younger than the floor ([`BlobStore::every_read_outlives_delete`]).

mod policy;
mod reconcile;
mod watch;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobStore, ByteSize, CacheName, Coordinator, EntryKey, EvictionPolicy, EvictionView, LeaseKey,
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
use crate::hashing::HashedKey;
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

/// What a sweep did.
#[derive(Debug, Clone, Copy, Default)]
struct Swept {
    /// Orphaned blobs deleted.
    deleted: u64,
    /// Their bytes.
    freed: u64,
    /// The bytes of those deleted before their full grace.
    early: u64,
    /// When the youngest of those was orphaned.
    youngest_early: Option<SystemTime>,
}

/// How much room the blob store lacks, and why (the `trigger` of
/// `cachedaddy.orphans.early_sweeps`).
#[derive(Debug, Clone, Copy)]
struct Short {
    trigger: &'static str,
    /// Bytes to free; `u64::MAX` for a full disk, which frees all it may.
    bytes: u64,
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
    /// The shortest age at which an orphan may go short of room: `orphan_grace_min`, unless
    /// nothing outside this process can be reading one (see [`Inner::floor`]), or the blob store
    /// says, when asked, that a delete cuts no read anywhere.
    floor: Duration,
    config: Mutex<Arc<Config>>,
    /// One pass at a time.
    passing: tokio::sync::Mutex<()>,
    last_emergency: Mutex<Option<Instant>>,
    /// When this replica last warned that the sweep could not free the room it lacks.
    last_short: Mutex<Option<Instant>>,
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
        // The fetcher's bounds for reads other replicas' sweeps must not cut derive from the
        // shortest grace a sweep may use, short of room.
        pins.set_orphan_grace(settings.grace_floor());
        let floor = Inner::floor(&settings, &*metadata, &*blob);
        Self {
            inner: Arc::new(Inner {
                blob,
                metadata,
                coordinator,
                pins,
                memory,
                metrics: metrics.eviction.clone(),
                settings,
                floor,
                config: Mutex::new(Arc::new(Config {
                    policies,
                    caches: caches.into_iter().collect(),
                })),
                passing: tokio::sync::Mutex::new(()),
                last_emergency: Mutex::new(None),
                last_short: Mutex::new(None),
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
    /// a full disk wakes it; and the watch on the blob store's disk, which keeps it from filling
    /// (`evict/watch.rs`).
    pub fn spawn(&self) {
        let task = tokio::spawn(Arc::clone(&self.inner).run());
        let watch = tokio::spawn(Arc::clone(&self.inner).watch());
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend([task, watch]);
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

    /// One pass at a time; writers waiting for room are told when one starts (it counts their
    /// reservations) and when it has finished, whatever came of it.
    async fn pass(&self) -> Result<Pass> {
        let _one = self.passing.lock().await;
        self.pins.reserved.starting();
        let pass = self.pass_once().await;
        self.pins.reserved.passed();
        pass
    }

    async fn pass_once(&self) -> Result<Pass> {
        let now = SystemTime::now();
        // A write that fails (the store out of service) puts its touches back for the next
        // flush or pass, as the fetcher's flush does: eviction chooses by them.
        let touches = self.memory.take_touches();
        if !touches.is_empty()
            && let Err(error) = self.metadata.touch(touches.clone()).await
        {
            self.memory.put_back_touches(touches);
            return Err(error);
        }
        let config = self.config();
        let mut pass = Pass::default();
        for named in &config.policies {
            pass.evicted += self
                .apply(&config, named.reason, &*named.policy, now)
                .await?;
        }
        let disk_full = self.pins.take_disk_full();
        // A sweep that failed frees nothing; a full disk still has its emergency.
        let swept = self.sweep(now, disk_full).await;
        if disk_full {
            let freed = swept.as_ref().map_or(0, |swept| swept.freed);
            pass.evicted += self.emergency(&config, now, freed).await?;
        }
        pass.deleted = swept?.deleted;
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
    /// what entries refer to, at most once an interval, whatever the limits say. What this
    /// pass's sweep `freed` of orphans counts toward it.
    async fn emergency(&self, config: &Config, now: SystemTime, freed: u64) -> Result<u64> {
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
        if freed > 0 && freed >= over {
            warn!(
                freed,
                "a write found a disk full or was refused room: deleting orphaned blobs early freed enough; no entry is evicted"
            );
            return Ok(0);
        }
        over -= freed;
        warn!(
            bytes = over,
            "a write found a disk full or was refused room: evicting the least recently used blobs now"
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
            self.memory.remove(&HashedKey::new(key.clone()));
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

    /// The shortest age at which an orphan may go short of room. The grace keeps an orphan's
    /// bytes for reads this process cannot see: another replica's, or the old process's during
    /// a handover. Within the process pins cover every read. So with a metadata store one
    /// process holds at a time, and a blob store whose open reads keep their bytes after a
    /// delete (a filesystem), there is none to keep them for, and short of room any orphan
    /// nothing here uses may go: what orphans hold on the disk is then bounded by what is
    /// orphaned between two passes, not by `orphan_grace_min` of churn. Otherwise it is
    /// `orphan_grace_min` (the configured grace if shorter), and an orphan younger goes only
    /// when the blob store says, once the sweep has listed it, that a delete cuts no read in
    /// any process ([`Inner::every_read_outlives_delete`]): processes sharing a filesystem on one
    /// machine, with PostgreSQL metadata or during a handover.
    fn floor(
        settings: &settings::Eviction,
        metadata: &dyn MetadataStore,
        blob: &dyn BlobStore,
    ) -> Duration {
        if metadata.exclusive() && blob.open_reads_outlive_delete() {
            Duration::ZERO
        } else {
            settings.grace_floor()
        }
    }

    /// Deletes the blobs orphaned before the grace period that are still unreferenced and not
    /// in use, here or on another replica; short of room, the oldest orphans past
    /// `orphan_grace_min` too (younger ones as [`Inner::floor`] says), until the shortfall is
    /// freed. Then, at most hourly, has the blob store clean what crashed puts left. Only while
    /// this replica holds the sweep's lease: another replica sweeping now skips it.
    async fn sweep(&self, now: SystemTime, disk_full: bool) -> Result<Swept> {
        let Some(sweeping) = Holding::try_acquire(&self.coordinator, LeaseKey::Sweep).await? else {
            debug!("another replica is sweeping orphans; this pass leaves them to it");
            return Ok(Swept::default());
        };
        let short = self.shortfall(disk_full).await;
        let swept = self.sweep_orphans(now, &sweeping, short).await;
        if swept.is_ok() && sweeping.holds_for(LEASE_MARGIN) {
            self.clean().await;
        }
        sweeping.release().await;
        swept
    }

    /// How much room the blob store lacks, and why, if it lacks any and the grace may shorten
    /// (`orphan_grace_min` is shorter than `orphan_grace`). A full disk lacks an unknown amount:
    /// everything past the shortest grace goes.
    async fn shortfall(&self, disk_full: bool) -> Option<Short> {
        if self.settings.grace_floor() >= self.settings.orphan_grace.0 {
            return None;
        }
        if disk_full {
            return Some(Short {
                trigger: "disk-full",
                bytes: u64::MAX,
            });
        }
        let mark = self.settings.free_space_low;
        if mark.is_off() {
            return None;
        }
        let mut short = 0;
        match self.blob.space().await {
            Ok(Some(space)) => {
                let low = mark.of(space.total);
                self.pins.reserved.set_mark(low);
                // Writes under way count as used, so room is freed for them before they land.
                let free = space.available.saturating_sub(self.pins.reserved.blob());
                short = low.saturating_sub(free);
            }
            Ok(None) => {}
            Err(error) => {
                warn!(%error, "cannot read the blob store's free space; sweeping as if it had room");
            }
        }
        if let Some(ByteSize(capacity)) = self.settings.capacity {
            match self.metadata.total_size().await {
                Ok(stored) => {
                    let room = capacity.saturating_sub(stored);
                    short = short.max(mark.of(capacity).saturating_sub(room));
                }
                Err(error) => {
                    warn!(%error, "cannot read what the blob store holds; sweeping as if it had room");
                }
            }
        }
        (short > 0).then_some(Short {
            trigger: "free-space",
            bytes: short,
        })
    }

    async fn sweep_orphans(
        &self,
        now: SystemTime,
        sweeping: &Holding,
        short: Option<Short>,
    ) -> Result<Swept> {
        let grace = self.settings.orphan_grace.0;
        // Orphans before `due` are past their full grace; short of room, those before `floor`
        // may go too, oldest first, until `need` bytes are freed, and younger ones if the blob
        // store says a delete cuts no read anywhere.
        let due = now.checked_sub(grace).unwrap_or(UNIX_EPOCH);
        let floor = now.checked_sub(self.floor).unwrap_or(UNIX_EPOCH);
        let before = match short {
            Some(_) => now,
            None => due,
        };
        let need = short.map_or(0, |short| short.bytes);
        let mut swept = Swept::default();
        'rounds: for _ in 0..MAX_ROUNDS {
            let mut batch = Vec::new();
            {
                let mut orphans = self.metadata.orphans(before);
                while batch.len() < Victims::MAX {
                    match next(&mut orphans).await {
                        Some(orphan) => batch.push(orphan?),
                        None => break,
                    }
                }
            }
            let full = batch.len() == Victims::MAX;
            // Asked after the listing: a process that started reading one of these before it
            // was listed has shown itself by then.
            let young = batch.iter().any(|orphan| orphan.orphaned_at > floor)
                && self.every_read_outlives_delete().await;
            let mut forgotten = 0;
            for orphan in batch {
                let digest = orphan.digest;
                // Oldest first: once this one is within its grace and enough is freed, or younger
                // than the floor while a delete may cut a read elsewhere, so is every one after it.
                let within = orphan.orphaned_at >= due;
                if (within && swept.freed >= need) || (orphan.orphaned_at > floor && !young) {
                    break 'rounds;
                }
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
                    swept.deleted += 1;
                    swept.freed = swept.freed.saturating_add(orphan.size);
                    if within {
                        swept.early += orphan.size;
                        swept.youngest_early = swept.youngest_early.max(Some(orphan.orphaned_at));
                    }
                }
                lease.release().await;
                drop(block);
            }
            if !full || forgotten == 0 {
                break;
            }
        }
        if short.is_some_and(|short| short.trigger == "free-space" && swept.freed < short.bytes) {
            self.pins.reserved.set_stuck();
        }
        self.record_sweep(now, short, &swept);
        Ok(swept)
    }

    /// Whether the blob store says a delete now cuts no read in any process
    /// ([`BlobStore::every_read_outlives_delete`]), a process silent for the floor taken to be
    /// gone. Always yes where the floor is already none.
    async fn every_read_outlives_delete(&self) -> bool {
        if self.floor.is_zero() {
            return true;
        }
        match self.blob.every_read_outlives_delete(self.floor).await {
            Ok(every) => every,
            Err(error) => {
                warn!(%error, "cannot tell whether another process may be reading the blob store; orphans younger than orphan_grace_min stay");
                false
            }
        }
    }

    /// Counts what a sweep deleted, early or not, and records the grace in effect: the
    /// configured one; after an early sweep, the age of the youngest orphan it deleted; short of
    /// room with nothing it could delete early, the shortest. Warns if it is still short.
    fn record_sweep(&self, now: SystemTime, short: Option<Short>, swept: &Swept) {
        let grace = self.settings.orphan_grace.0;
        let floor = self.floor;
        if swept.deleted > 0 {
            self.metrics.orphans_deleted.add(swept.deleted, &[]);
        }
        let in_effect = match (short, swept.youngest_early) {
            (Some(short), Some(youngest)) => {
                let in_effect = now.duration_since(youngest).unwrap_or_default();
                self.metrics
                    .early_sweeps
                    .add(1, &[KeyValue::new("trigger", short.trigger)]);
                self.metrics.deleted_early.add(swept.early, &[]);
                info!(
                    trigger = short.trigger,
                    bytes = swept.early,
                    grace = ?in_effect,
                    "the blob store is short of room: deleted orphaned blobs before their grace was out"
                );
                in_effect
            }
            // Short, and what was past its grace freed enough.
            (Some(short), None) if swept.freed >= short.bytes => grace,
            // Short, and nothing past the shortest grace could go.
            (Some(_), None) => floor,
            (None, _) => grace,
        };
        self.metrics
            .orphan_grace
            .record(in_effect.as_secs_f64(), &[]);
        if let Some(short) = short
            && short.trigger == "free-space"
            && swept.freed < short.bytes
        {
            self.still_short(short.bytes - swept.freed);
        }
    }

    /// Warns, at most once an interval, that the sweep could not free the room the blob store
    /// lacks: what entries refer to (or orphans in use, or younger than `orphan_grace_min`)
    /// fills it.
    fn still_short(&self, bytes: u64) {
        {
            let mut last = self
                .last_short
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < self.settings.interval.0) {
                return;
            }
            *last = Some(Instant::now());
        }
        warn!(
            bytes,
            "the blob store is still short of room after deleting every orphan it could; the size limits leave too little headroom"
        );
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
