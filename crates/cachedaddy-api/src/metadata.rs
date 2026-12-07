//! The metadata store trait: entries, blob reference counts and the queries over them.

use std::fmt::Debug;
use std::time::{Duration, SystemTime};

use crate::{
    BoxFuture, BoxStream, Bytes, CacheKey, CacheName, Digest, Headers, Result, StatsFlush,
    StatsQuery, StatsRow, Victims,
};

/// What is cached: entries (a cache's key to a blob), blobs with their reference counts, and the
/// queries eviction needs. redb on a single node, PostgreSQL for replicas.
///
/// **The core guarantees:** every write that changes references is one call
/// ([`MetadataStore::put_entry`], [`MetadataStore::insert_entry`], [`MetadataStore::evict`]);
/// last-used times arrive in batches ([`MetadataStore::touch`], about once a minute), not per
/// request; a blob is committed to the blob store before the entry that refers to it.
///
/// **A plugin must:** run each call as one atomic transaction, so a reference count never drifts;
/// be safe for concurrent callers, including other replicas on a shared backend; record its schema
/// and format version and check it when opened (R49); answer the [`EvictionView`] queries.
pub trait MetadataStore: EvictionView {
    /// The entry for `key`, if any.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>>;

    /// Records `entry` under `key`, replacing any entry there, in one transaction: the new blob's
    /// count goes up (its record is created with the entry's size if absent, and its orphaned
    /// mark cleared), the replaced entry's blob's count goes down and is marked orphaned at
    /// `entry.fetched_at` if it reaches zero. Renewing an entry after a 304 is a put with the same
    /// blob.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>>;

    /// Records `entry` under `key` only if no entry is there, in one transaction, and says
    /// whether it did. When it does, the blob's count goes up as [`Self::put_entry`]'s does;
    /// when an entry is already there, nothing changes. Two concurrent inserts of one key, from
    /// any replica, insert once. For writes that must not replace (the Actions cache's
    /// reservations and committed entries, which are immutable).
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>>;

    /// The entries of `cache` whose keys start with `prefix` (compared byte by byte), in key
    /// order (bytes), with their keys. For lookups by key prefix (the Actions cache's restore
    /// keys); read as far as needed.
    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>>;

    /// Raises the last-used times of entries, and of their blobs, to the times given (never
    /// lowers them). Keys with no entry are skipped.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>>;

    /// Drops the chosen entries, and every entry referring to the chosen blobs, in one
    /// transaction; each blob whose count reaches zero is marked orphaned at `now`. Entries and
    /// blobs already gone are skipped. Returns every entry it dropped, once each, so the core
    /// can drop them from its hot index and count them by cache.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>>;

    /// Blobs with no references, marked orphaned strictly before `before` (now minus the grace
    /// period), oldest first (by orphaned time, then digest): the sweep, short of space, deletes
    /// the oldest first and stops once it has freed enough.
    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>>;

    /// Deletes the record of an orphaned blob if it still has no references, and says whether it
    /// did; only then does the core delete the bytes.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>>;

    /// For each digest, in order, whether the store has a record of that blob (referenced or
    /// orphaned). For startup reconciliation: a stored object no record names was left by a
    /// crash between `BlobStore::put` and `put_entry`.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>>;

    /// Records each `(digest, size)` that has no record as a blob with no references, orphaned
    /// at `now`, in one transaction, and says how many it recorded; a digest that has a record
    /// is left alone, so a commit racing with this keeps its reference. The orphan two-step then
    /// deletes the bytes after the grace period, exactly as it does an evicted blob's.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>>;

    /// The state document stored under `key`, if any. State is a few small documents the core
    /// keeps beside the cache, apart from entries and blobs: so far the ACME accounts and
    /// certificates (keys `acme/...`) and the holds on upstream origins that asked the cache to
    /// slow down (keys `hold/<origin>`), shared by every replica on a shared backend.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<Bytes>>>;

    /// Stores `value` under the state key `key`, replacing what was there, in one transaction.
    /// Readers see the old document or the new one, never part of either.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn put_state(&self, key: String, value: Bytes) -> BoxFuture<'_, Result<()>>;

    /// Adds a flush of stats (R38) to its hourly and daily buckets, in one transaction: each
    /// row's counts are added to the row of the same bucket, cache and dimension (created at zero
    /// if absent), and its storage level, if it has one, replaces the stored one. Replicas
    /// sharing the store each add their own flushes, from any number at once, and the rows hold
    /// the sum.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn add_stats(&self, flush: StatsFlush) -> BoxFuture<'_, Result<()>>;

    /// The stats rows `query` names, ordered by bucket start, then cache, then dimension (kind,
    /// then name, by bytes).
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn stats(&self, query: StatsQuery) -> BoxFuture<'_, Result<Vec<StatsRow>>>;

    /// Deletes the hourly rows whose bucket starts before `hours_before` and the daily rows
    /// whose bucket starts before `days_before` (retention), and says how many it deleted.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing changed.
    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>>;

    /// The start of the earliest bucket of `period` that has a whole-cache row (of `cache`, if
    /// given): where the kept history begins. Every flush writes each configured cache's row,
    /// traffic or not, so this is the bucket the history started in, or the oldest retention
    /// kept. `None` if there is none.
    ///
    /// The default reads every such row; a backend answers it from the start of its index.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn stats_start(
        &self,
        period: crate::Period,
        cache: Option<CacheName>,
    ) -> BoxFuture<'_, Result<Option<SystemTime>>> {
        Box::pin(async move {
            let rows = self
                .stats(StatsQuery {
                    period,
                    from: SystemTime::UNIX_EPOCH,
                    to: SystemTime::UNIX_EPOCH + Duration::from_secs(u64::from(u32::MAX) * 4),
                    cache,
                    kind: Some(crate::DimensionKind::Cache),
                    name: None,
                })
                .await?;
            Ok(rows.iter().map(|row| row.start).min())
        })
    }

    /// How many entries `cache` has.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>>;

    /// The stats groups (R38) with the most bytes or entries, most first, ties by cache then
    /// group (by bytes); of one cache, or of every cache. A group's bytes count each blob its
    /// entries refer to once, as [`EvictionView::cache_size`] does for a cache; its objects are
    /// its entries. Entries without a group are in no group. Kept by the store in the same
    /// transactions as the entries, so they are always the entries' sums.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>>;

    /// The usage of each of these groups that has entries, in the order given.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>>;

    /// Takes up to [`BudgetTake::want`] requests from a request budget the replicas sharing the
    /// store count together (the docs, *Request budgets*): at most [`BudgetTake::limit`] in any
    /// span of [`BudgetTake::window`], counted as the core counts its own (the window in
    /// [`BUDGET_SLOTS`] slots plus the current one, a slot leaving the count once it is wholly
    /// older than the window), by the store's one clock. What is granted is counted in the
    /// current slot, so the caller sends it before [`BudgetGrant::slot_left`] has passed.
    ///
    /// `None` says the store is not shared: the core counts its budgets in its own process, as
    /// it does on a single node. That is the default.
    ///
    /// # Errors
    ///
    /// The backend's error; then nothing was taken, and the core counts in its own process until
    /// the store answers again.
    fn take_budget(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>> {
        let _ = take;
        Box::pin(async { Ok(None) })
    }

    /// The memory the store keeps for itself (a page cache), in bytes, which the core counts
    /// against the memory cap (R28). The default is none.
    fn memory(&self) -> u64 {
        0
    }

    /// Whether one process at a time may hold the store (a file it locks, as redb's), so a
    /// process taking over from another needs it closed first (see the handover in
    /// the docs). The default is no: a server any number of processes share.
    fn exclusive(&self) -> bool {
        false
    }

    /// Whether the store answers, for `/readyz`: a cheap request that needs its server reachable
    /// and changes nothing. The core bounds it with a timeout and reads
    /// [`MetadataStore::condition`] after it, so a store that tracks its condition from its
    /// calls updates it here too. The default answers at once (a local file answers while it is
    /// open; its condition says when it is not).
    ///
    /// # Errors
    ///
    /// Why the store cannot serve now.
    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// How the store is doing, for `/readyz` and `/metrics`: whether it answers calls, and the
    /// writes its disk refused. Cheap (no I/O): it is read on every probe and scrape. The
    /// default is a store always in service that never refuses a write.
    fn condition(&self) -> MetadataCondition {
        MetadataCondition::default()
    }
}

/// How a metadata store is doing ([`MetadataStore::condition`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataCondition {
    /// Whether it answers calls. `false` while it is out of service: a write failed in a way
    /// that stops every later one (a local file on a full disk) and it is being opened again,
    /// or its server cannot be reached (until a call or a probe reaches it again).
    pub in_service: bool,
    /// Writes refused, since the start, for want of room on the store's disk, each failing
    /// alone and changing nothing while the store stayed in service.
    pub writes_refused: u64,
    /// The times, since the start, the store went out of service.
    pub outages: u64,
}

impl Default for MetadataCondition {
    fn default() -> Self {
        Self {
            in_service: true,
            writes_refused: 0,
            outages: 0,
        }
    }
}

/// The read-only queries eviction policies choose from. A [`MetadataStore`] provides them; a
/// policy sees only this view, so it cannot delete.
pub trait EvictionView: Send + Sync + Debug {
    /// The bytes `cache` refers to: each blob once, however many of its entries refer to it, and
    /// in full even when other caches share it (R31).
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>>;

    /// The bytes of every blob with a record, orphans included until they are forgotten.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn total_size(&self) -> BoxFuture<'_, Result<u64>>;

    /// The bytes of the orphaned blobs not yet forgotten: the part of [`Self::total_size`] no
    /// entry refers to, which the orphan sweep deletes once its grace period is over.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>>;

    /// The entries of `cache`, least recently used first. A policy reads only as far as it
    /// needs.
    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>>;

    /// Every referenced blob, least recently used first.
    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>>;

    /// The caches whose entries refer to `blob`, each once, in name order; empty for a blob no
    /// entry refers to. For the global budget, which leaves alone what a cache kept outside it
    /// refers to (the Actions cache, whose data cannot be refetched).
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>>;
}

/// Names one entry: a key within a cache.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryKey {
    /// The cache.
    pub cache: CacheName,
    /// The protocol's key within it.
    pub key: CacheKey,
}

/// What one stats group (R38) holds now: [`MetadataStore::top_groups`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupUsage {
    /// The cache.
    pub cache: CacheName,
    /// The group, as the protocol names it ([`crate::Plan::group`]).
    pub group: String,
    /// The bytes of the distinct blobs its entries refer to.
    pub bytes: u64,
    /// Its entries.
    pub objects: u64,
}

/// Ranks groups as [`MetadataStore::top_groups`] answers: most bytes or entries first, ties by
/// cache then group (by bytes), at most `limit`. For backends that rank in memory.
#[must_use]
pub fn rank_groups(
    mut groups: Vec<GroupUsage>,
    order: UsageOrder,
    limit: usize,
) -> Vec<GroupUsage> {
    let key = |usage: &GroupUsage| match order {
        UsageOrder::Bytes => usage.bytes,
        UsageOrder::Objects => usage.objects,
    };
    groups.sort_by(|a, b| {
        key(b)
            .cmp(&key(a))
            .then_with(|| a.cache.as_str().cmp(b.cache.as_str()))
            .then_with(|| a.group.cmp(&b.group))
    });
    groups.truncate(limit);
    groups
}

/// What [`MetadataStore::top_groups`] ranks by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageOrder {
    /// [`GroupUsage::bytes`].
    Bytes,
    /// [`GroupUsage::objects`].
    Objects,
}

/// One cached object of one cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The blob holding its bytes.
    pub digest: Digest,
    /// The blob's size in bytes.
    pub size: u64,
    /// Upstream header fields replayed to clients (such as `Content-Type`).
    pub headers: Headers,
    /// What revalidation sends upstream.
    pub validators: Validators,
    /// When it was fetched or last revalidated; freshness counts from here.
    pub fetched_at: SystemTime,
    /// When a client last used it, as of the last flush of touches.
    pub last_used: SystemTime,
    /// The stats group it counts in ([`crate::Plan::group`] of the request that stored it), if
    /// any: what [`MetadataStore::top_groups`] adds up.
    pub group: Option<String>,
}

/// The upstream validators of an entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    /// The `ETag`, sent back as `If-None-Match`.
    pub etag: Option<String>,
    /// The `Last-Modified`, sent back as `If-Modified-Since`.
    pub last_modified: Option<String>,
}

/// One last-used time to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    /// The entry used.
    pub key: EntryKey,
    /// When it was last used.
    pub at: SystemTime,
}

/// An entry as eviction sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrySummary {
    /// The entry.
    pub key: EntryKey,
    /// Its blob.
    pub digest: Digest,
    /// Its blob's size.
    pub size: u64,
    /// When it was last used.
    pub last_used: SystemTime,
}

/// A blob no entry refers to, as the orphan sweep sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Orphan {
    /// The blob.
    pub digest: Digest,
    /// Its size.
    pub size: u64,
    /// When its last reference went (or when it was adopted).
    pub orphaned_at: SystemTime,
}

/// A blob as eviction sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobSummary {
    /// The blob.
    pub digest: Digest,
    /// Its size.
    pub size: u64,
    /// The latest last-used time of any entry referring to it.
    pub last_used: SystemTime,
}

/// How many slots a shared request budget's window is counted in ([`MetadataStore::take_budget`]).
pub const BUDGET_SLOTS: u64 = 32;

/// Requests asked of a request budget the replicas share ([`MetadataStore::take_budget`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetTake {
    /// The budget: its scope and figures. Budgets of different keys are counted apart.
    pub key: String,
    /// At most this many requests (at least 1) in any span of `window`.
    pub limit: u32,
    /// The window (at least 1 ms); a slot is a [`BUDGET_SLOTS`]th of it.
    pub window: Duration,
    /// How many requests to take at once (at least 1).
    pub want: u32,
}

/// What a request budget the replicas share granted ([`MetadataStore::take_budget`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetGrant {
    /// The requests granted, from 0 to [`BudgetTake::want`]; counted in the current slot.
    pub granted: u32,
    /// The requests left in the window once these are counted.
    pub left: u32,
    /// How long the current slot lasts from when the store counted them: what is granted is sent
    /// within it.
    pub slot_left: Duration,
    /// When nothing is granted, how long until the budget has room again; zero otherwise.
    pub retry: Duration,
}
