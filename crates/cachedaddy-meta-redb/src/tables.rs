//! The redb tables, and the reference-changing operations every write transaction is made of.
//!
//! | Table | Key | Value |
//! |---|---|---|
//! | `meta` | name | `schema`, `format` (the redb major that wrote the file), `total_size`, `orphaned_size` |
//! | `entries` | (cache, key) | digest, size, fetched-at, last-used, `ETag`, `Last-Modified`, headers, stats group |
//! | `entries_by_last_used` | (cache, last-used, key) | none: the per-cache LRU index |
//! | `blobs` | digest | size, reference count, last-used, orphaned-at |
//! | `blobs_by_last_used` | (last-used, digest) | none: the LRU index of referenced blobs |
//! | `blob_entries` | (digest, cache, key) | none: who refers to a blob, to evict it whole |
//! | `cache_blobs` | (cache, digest) | how many of the cache's entries refer to the blob |
//! | `cache_sizes` | cache | bytes of the distinct blobs the cache refers to |
//! | `cache_objects` | cache | how many entries the cache has |
//! | `group_blobs` | (cache, group, digest) | how many of the group's entries refer to the blob |
//! | `group_sizes` | (cache, group) | bytes of the distinct blobs the group refers to, its entries |
//! | `orphans` | (orphaned-at, digest) | none: unreferenced blobs, oldest first |
//! | `stats_hourly`, `stats_daily` | (bucket start in seconds, cache, kind, name) | the counts (`StatsCounts::counts`), the storage level |
//! | `state` | key | a state document (ACME accounts and certificates) |
//!
//! `state` joined after schema version 2 without raising it (a read finds a store without it
//! empty); the stats tables raised it to 3, the entries' stats group and the group and object
//! counts to 4, the upstream request, not-found and save counts to 5, so every store of this
//! build has all of them.
//!
//! Times are nanoseconds since the Unix epoch. Every index is maintained in the same
//! transaction as the rows it indexes, so none can drift from them.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{Error, Result, StatsCounts};
use redb::{ReadableTable, Table, TableDefinition, WriteTransaction};

/// This build's table layout. Raised with every change to a table or its encoding; a store with
/// another version is refused at open, and moved across by export and import.
pub(crate) const SCHEMA_VERSION: u64 = 5;

/// The redb major version, which is its file format: redb promises no compatibility across
/// majors. Kept equal to the major of the `redb` dependency.
pub(crate) const FORMAT_VERSION: u64 = 5;

/// The stored form of an entry: digest, size, fetched-at, last-used, `ETag`, `Last-Modified`, the
/// header fields in order and the stats group.
pub(crate) type EntryRow = (
    [u8; 32],
    u64,
    u64,
    u64,
    Option<&'static str>,
    Option<&'static str>,
    Vec<(&'static str, &'static str)>,
    Option<&'static str>,
);

/// The stored form of a blob: size, reference count, last-used, orphaned-at.
pub(crate) type BlobRow = (u64, u64, u64, Option<u64>);

pub(crate) const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
pub(crate) const ENTRIES: TableDefinition<(&str, &str), EntryRow> = TableDefinition::new("entries");
pub(crate) const ENTRIES_BY_LAST_USED: TableDefinition<(&str, u64, &str), ()> =
    TableDefinition::new("entries_by_last_used");
pub(crate) const BLOBS: TableDefinition<[u8; 32], BlobRow> = TableDefinition::new("blobs");
pub(crate) const BLOBS_BY_LAST_USED: TableDefinition<(u64, [u8; 32]), ()> =
    TableDefinition::new("blobs_by_last_used");
pub(crate) const BLOB_ENTRIES: TableDefinition<([u8; 32], &str, &str), ()> =
    TableDefinition::new("blob_entries");
pub(crate) const CACHE_BLOBS: TableDefinition<(&str, [u8; 32]), u64> =
    TableDefinition::new("cache_blobs");
pub(crate) const CACHE_SIZES: TableDefinition<&str, u64> = TableDefinition::new("cache_sizes");
pub(crate) const CACHE_OBJECTS: TableDefinition<&str, u64> = TableDefinition::new("cache_objects");
pub(crate) const GROUP_BLOBS: TableDefinition<(&str, &str, [u8; 32]), u64> =
    TableDefinition::new("group_blobs");
/// A group's bytes (each blob once) and entries.
pub(crate) const GROUP_SIZES: TableDefinition<(&str, &str), (u64, u64)> =
    TableDefinition::new("group_sizes");
pub(crate) const ORPHANS: TableDefinition<(u64, [u8; 32]), ()> = TableDefinition::new("orphans");
pub(crate) const STATS_HOURLY: TableDefinition<StatsKey, StatsValue> =
    TableDefinition::new("stats_hourly");
pub(crate) const STATS_DAILY: TableDefinition<StatsKey, StatsValue> =
    TableDefinition::new("stats_daily");

/// A stats row's key: its bucket's start in seconds since the Unix epoch, the cache, the kind
/// (`cache`, `group`, `client`, `type`) and the group's, client's or type's name (empty for the
/// cache).
pub(crate) type StatsKey = (u64, &'static str, &'static str, &'static str);

/// A stats row: the counts in `StatsCounts::counts` order, and the storage level.
pub(crate) type StatsValue = ([u64; StatsCounts::LEN], Option<u64>);
pub(crate) const STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("state");

pub(crate) const SCHEMA_KEY: &str = "schema";
pub(crate) const FORMAT_KEY: &str = "format";
pub(crate) const TOTAL_SIZE_KEY: &str = "total_size";
pub(crate) const ORPHANED_SIZE_KEY: &str = "orphaned_size";

/// Any redb error, as the plugin error.
pub(crate) fn backend(error: impl Into<redb::Error>) -> Error {
    Error::Other(Box::new(error.into()))
}

/// A broken invariant of the tables: a bug or a damaged file, never a caller's mistake.
pub(crate) fn corrupt(what: &str) -> Error {
    Error::Other(format!("the metadata store is inconsistent: {what}").into())
}

/// A time as stored: nanoseconds since the Unix epoch.
pub(crate) fn nanos(time: SystemTime) -> Result<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_nanos()).ok())
        .ok_or_else(|| Error::Invalid(format!("{time:?} is outside the years 1970 to 2554")))
}

/// A stored time.
pub(crate) fn time(nanos: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(nanos)
}

/// An entry as stored, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredEntry {
    pub digest: [u8; 32],
    pub size: u64,
    pub fetched_at: u64,
    pub last_used: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub headers: Vec<(String, String)>,
    pub group: Option<String>,
}

impl StoredEntry {
    pub(crate) fn from_row(row: <EntryRow as redb::Value>::SelfType<'_>) -> Self {
        let (digest, size, fetched_at, last_used, etag, last_modified, headers, group) = row;
        Self {
            digest,
            size,
            fetched_at,
            last_used,
            etag: etag.map(str::to_owned),
            last_modified: last_modified.map(str::to_owned),
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            group: group.map(str::to_owned),
        }
    }

    #[expect(
        clippy::type_complexity,
        reason = "the row type, borrowed from this entry"
    )]
    fn row(
        &self,
    ) -> (
        [u8; 32],
        u64,
        u64,
        u64,
        Option<&str>,
        Option<&str>,
        Vec<(&str, &str)>,
        Option<&str>,
    ) {
        (
            self.digest,
            self.size,
            self.fetched_at,
            self.last_used,
            self.etag.as_deref(),
            self.last_modified.as_deref(),
            self.headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect(),
            self.group.as_deref(),
        )
    }
}

/// A blob as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoredBlob {
    pub size: u64,
    pub refs: u64,
    pub last_used: u64,
    pub orphaned_at: Option<u64>,
}

impl StoredBlob {
    pub(crate) fn from_row((size, refs, last_used, orphaned_at): BlobRow) -> Self {
        Self {
            size,
            refs,
            last_used,
            orphaned_at,
        }
    }

    fn row(self) -> BlobRow {
        (self.size, self.refs, self.last_used, self.orphaned_at)
    }
}

/// Every table, open in one write transaction.
pub(crate) struct Tables<'t> {
    meta: Table<'t, &'static str, u64>,
    entries: Table<'t, (&'static str, &'static str), EntryRow>,
    entries_by_last_used: Table<'t, (&'static str, u64, &'static str), ()>,
    blobs: Table<'t, [u8; 32], BlobRow>,
    blobs_by_last_used: Table<'t, (u64, [u8; 32]), ()>,
    blob_entries: Table<'t, ([u8; 32], &'static str, &'static str), ()>,
    cache_blobs: Table<'t, (&'static str, [u8; 32]), u64>,
    cache_sizes: Table<'t, &'static str, u64>,
    cache_objects: Table<'t, &'static str, u64>,
    group_blobs: Table<'t, (&'static str, &'static str, [u8; 32]), u64>,
    group_sizes: Table<'t, (&'static str, &'static str), (u64, u64)>,
    orphans: Table<'t, (u64, [u8; 32]), ()>,
    stats_hourly: Table<'t, StatsKey, StatsValue>,
    stats_daily: Table<'t, StatsKey, StatsValue>,
    state: Table<'t, &'static str, &'static [u8]>,
}

impl<'t> Tables<'t> {
    /// Opens every table, creating those that do not exist yet.
    pub(crate) fn open(txn: &'t WriteTransaction) -> Result<Self> {
        Ok(Self {
            meta: txn.open_table(META).map_err(backend)?,
            entries: txn.open_table(ENTRIES).map_err(backend)?,
            entries_by_last_used: txn.open_table(ENTRIES_BY_LAST_USED).map_err(backend)?,
            blobs: txn.open_table(BLOBS).map_err(backend)?,
            blobs_by_last_used: txn.open_table(BLOBS_BY_LAST_USED).map_err(backend)?,
            blob_entries: txn.open_table(BLOB_ENTRIES).map_err(backend)?,
            cache_blobs: txn.open_table(CACHE_BLOBS).map_err(backend)?,
            cache_sizes: txn.open_table(CACHE_SIZES).map_err(backend)?,
            cache_objects: txn.open_table(CACHE_OBJECTS).map_err(backend)?,
            group_blobs: txn.open_table(GROUP_BLOBS).map_err(backend)?,
            group_sizes: txn.open_table(GROUP_SIZES).map_err(backend)?,
            orphans: txn.open_table(ORPHANS).map_err(backend)?,
            state: txn.open_table(STATE).map_err(backend)?,
            stats_hourly: txn.open_table(STATS_HOURLY).map_err(backend)?,
            stats_daily: txn.open_table(STATS_DAILY).map_err(backend)?,
        })
    }

    /// Adds `counts` to a stats row (created at zero if absent); `storage`, if given, replaces
    /// its storage level.
    pub(crate) fn add_stats(
        &mut self,
        daily: bool,
        key: (u64, &str, &str, &str),
        counts: [u64; StatsCounts::LEN],
        storage: Option<u64>,
    ) -> Result<()> {
        let table = if daily {
            &mut self.stats_daily
        } else {
            &mut self.stats_hourly
        };
        let (mut sum, mut level) = table
            .get(key)
            .map_err(backend)?
            .map_or(([0; StatsCounts::LEN], None), |row| row.value());
        for (total, count) in sum.iter_mut().zip(counts) {
            *total = total.saturating_add(count);
        }
        if storage.is_some() {
            level = storage;
        }
        table.insert(key, (sum, level)).map_err(backend)?;
        Ok(())
    }

    /// Deletes the stats rows of one period whose bucket starts before `before` (seconds), and
    /// says how many.
    pub(crate) fn prune_stats(&mut self, daily: bool, before: u64) -> Result<u64> {
        let table = if daily {
            &mut self.stats_daily
        } else {
            &mut self.stats_hourly
        };
        let mut pruned = 0;
        // Keys start with the bucket's start, so the old rows are the table's first.
        table
            .retain_in(..(before, "", "", ""), |_, _| {
                pruned += 1;
                false
            })
            .map_err(backend)?;
        Ok(pruned)
    }

    /// Stores a state document, replacing any under `key`.
    pub(crate) fn put_state(&mut self, key: &str, value: &[u8]) -> Result<()> {
        self.state.insert(key, value).map_err(backend)?;
        Ok(())
    }

    /// Stores a state document an import read; refused if one is under `key` already.
    pub(crate) fn insert_state(&mut self, key: &str, value: &[u8]) -> Result<()> {
        if self.state.insert(key, value).map_err(backend)?.is_some() {
            return Err(Error::Invalid(format!(
                "the state document {key:?} appears twice"
            )));
        }
        Ok(())
    }

    /// Stores a stats row an import read; refused if the row is there already.
    pub(crate) fn insert_stats(
        &mut self,
        daily: bool,
        key: (u64, &str, &str, &str),
        value: StatsValue,
    ) -> Result<()> {
        let table = if daily {
            &mut self.stats_daily
        } else {
            &mut self.stats_hourly
        };
        if table.insert(key, value).map_err(backend)?.is_some() {
            let (start, cache, kind, name) = key;
            return Err(Error::Invalid(format!(
                "the stats row ({}, {start}, {cache}, {kind}, {name:?}) appears twice",
                if daily { "day" } else { "hour" }
            )));
        }
        Ok(())
    }

    pub(crate) fn meta(&self, name: &str) -> Result<Option<u64>> {
        Ok(self.meta.get(name).map_err(backend)?.map(|v| v.value()))
    }

    pub(crate) fn set_meta(&mut self, name: &str, value: u64) -> Result<()> {
        self.meta.insert(name, value).map_err(backend)?;
        Ok(())
    }

    pub(crate) fn entry(&self, cache: &str, key: &str) -> Result<Option<StoredEntry>> {
        Ok(self
            .entries
            .get((cache, key))
            .map_err(backend)?
            .map(|row| StoredEntry::from_row(row.value())))
    }

    fn blob(&self, digest: [u8; 32]) -> Result<Option<StoredBlob>> {
        Ok(self
            .blobs
            .get(digest)
            .map_err(backend)?
            .map(|row| StoredBlob::from_row(row.value())))
    }

    fn set_blob(&mut self, digest: [u8; 32], blob: StoredBlob) -> Result<()> {
        self.blobs.insert(digest, blob.row()).map_err(backend)?;
        Ok(())
    }

    fn add_total(&mut self, delta: u64, add: bool) -> Result<()> {
        self.add_counter(TOTAL_SIZE_KEY, delta, add)
    }

    /// Moves the bytes of orphaned blobs not yet forgotten by `delta`.
    fn add_orphaned(&mut self, delta: u64, add: bool) -> Result<()> {
        self.add_counter(ORPHANED_SIZE_KEY, delta, add)
    }

    fn add_counter(&mut self, name: &'static str, delta: u64, add: bool) -> Result<()> {
        let value = self.meta(name)?.unwrap_or(0);
        let value = if add {
            value.checked_add(delta)
        } else {
            value.checked_sub(delta)
        }
        .ok_or_else(|| corrupt(name))?;
        self.set_meta(name, value)
    }

    /// Records `entry` under (`cache`, `key`), replacing any entry there, with every count and
    /// index: what `put_entry` does. A replaced blob that reaches zero is orphaned at the new
    /// entry's fetched-at.
    pub(crate) fn put_entry(&mut self, cache: &str, key: &str, entry: &StoredEntry) -> Result<()> {
        let old = self.entry(cache, key)?;
        if let Some(old) = &old {
            self.entries_by_last_used
                .remove((cache, old.last_used, key))
                .map_err(backend)?;
        }
        match old {
            // A renewal: the same blob and group, so the counts stay; its last use may only rise.
            Some(old) if old.digest == entry.digest && old.group == entry.group => {
                self.raise_blob(entry.digest, entry.last_used)?;
            }
            old => {
                self.add_ref(
                    entry.digest,
                    entry.size,
                    entry.last_used,
                    (cache, key, entry.group.as_deref()),
                )?;
                if let Some(old) = old {
                    self.remove_ref(
                        old.digest,
                        (cache, key, old.group.as_deref()),
                        entry.fetched_at,
                    )?;
                }
            }
        }
        self.entries
            .insert((cache, key), entry.row())
            .map_err(backend)?;
        self.entries_by_last_used
            .insert((cache, entry.last_used, key), ())
            .map_err(backend)?;
        Ok(())
    }

    /// Raises an entry's last use to `at`, and its blob's; skipped if the entry is gone.
    pub(crate) fn touch(&mut self, cache: &str, key: &str, at: u64) -> Result<()> {
        let Some(mut entry) = self.entry(cache, key)? else {
            return Ok(());
        };
        if at > entry.last_used {
            self.entries_by_last_used
                .remove((cache, entry.last_used, key))
                .map_err(backend)?;
            entry.last_used = at;
            self.entries
                .insert((cache, key), entry.row())
                .map_err(backend)?;
            self.entries_by_last_used
                .insert((cache, at, key), ())
                .map_err(backend)?;
        }
        self.raise_blob(entry.digest, at)
    }

    /// Drops the entry, if any, orphaning its blob at `now` if that was its last reference;
    /// says whether there was one.
    pub(crate) fn remove_entry(&mut self, cache: &str, key: &str, now: u64) -> Result<bool> {
        let Some(entry) = self.entry(cache, key)? else {
            return Ok(false);
        };
        self.entries.remove((cache, key)).map_err(backend)?;
        self.entries_by_last_used
            .remove((cache, entry.last_used, key))
            .map_err(backend)?;
        self.remove_ref(entry.digest, (cache, key, entry.group.as_deref()), now)?;
        Ok(true)
    }

    /// Drops every entry referring to the blob, and returns them as (cache, key).
    pub(crate) fn remove_blob_entries(
        &mut self,
        digest: [u8; 32],
        now: u64,
    ) -> Result<Vec<(String, String)>> {
        let mut referring = Vec::new();
        for row in self
            .blob_entries
            .range((digest, "", "")..)
            .map_err(backend)?
        {
            let (row, _) = row.map_err(backend)?;
            let (row_digest, cache, key) = row.value();
            if row_digest != digest {
                break;
            }
            referring.push((cache.to_owned(), key.to_owned()));
        }
        for (cache, key) in &referring {
            self.remove_entry(cache, key, now)?;
        }
        Ok(referring)
    }

    /// Drops the record of an unreferenced blob; says whether it did.
    pub(crate) fn forget_orphan(&mut self, digest: [u8; 32]) -> Result<bool> {
        let Some(blob) = self.blob(digest)? else {
            return Ok(false);
        };
        if blob.refs > 0 {
            return Ok(false);
        }
        if let Some(orphaned_at) = blob.orphaned_at {
            self.orphans
                .remove((orphaned_at, digest))
                .map_err(backend)?;
            self.add_orphaned(blob.size, false)?;
        }
        self.blobs.remove(digest).map_err(backend)?;
        self.add_total(blob.size, false)?;
        Ok(true)
    }

    /// Records a blob that has no record as an orphan of `size` bytes at `now`; says whether it
    /// did.
    pub(crate) fn adopt_orphan(&mut self, digest: [u8; 32], size: u64, now: u64) -> Result<bool> {
        if self.blob(digest)?.is_some() {
            return Ok(false);
        }
        self.set_blob(
            digest,
            StoredBlob {
                size,
                refs: 0,
                last_used: now,
                orphaned_at: Some(now),
            },
        )?;
        self.orphans.insert((now, digest), ()).map_err(backend)?;
        self.add_total(size, true)?;
        self.add_orphaned(size, true)?;
        Ok(true)
    }

    /// Creates a blob record with no references, as an import does before its entries.
    pub(crate) fn insert_blob(&mut self, digest: [u8; 32], blob: StoredBlob) -> Result<()> {
        if self.blob(digest)?.is_some() {
            return Err(Error::Invalid(format!(
                "the blob {} appears twice",
                cachedaddy_api::Digest::from_bytes(digest)
            )));
        }
        let blob = StoredBlob { refs: 0, ..blob };
        self.set_blob(digest, blob)?;
        if let Some(orphaned_at) = blob.orphaned_at {
            self.orphans
                .insert((orphaned_at, digest), ())
                .map_err(backend)?;
            self.add_orphaned(blob.size, true)?;
        }
        self.add_total(blob.size, true)
    }

    /// Orphans at `now` every blob with no references and no orphaned mark: after an import
    /// whose dump listed a blob as referenced that no entry referred to.
    pub(crate) fn orphan_unreferenced(&mut self, now: u64) -> Result<u64> {
        let mut unmarked = Vec::new();
        for row in self.blobs.range(..).map_err(backend)? {
            let (digest, blob) = row.map_err(backend)?;
            let blob = StoredBlob::from_row(blob.value());
            if blob.refs == 0 && blob.orphaned_at.is_none() {
                unmarked.push((digest.value(), blob));
            }
        }
        for (digest, blob) in &unmarked {
            self.set_blob(
                *digest,
                StoredBlob {
                    orphaned_at: Some(now),
                    ..*blob
                },
            )?;
            self.orphans.insert((now, *digest), ()).map_err(backend)?;
            self.add_orphaned(blob.size, true)?;
        }
        Ok(u64::try_from(unmarked.len()).expect("a count fits in u64"))
    }

    /// Raises a blob's last use to `at`, moving it in the LRU index if it is referenced.
    fn raise_blob(&mut self, digest: [u8; 32], at: u64) -> Result<()> {
        let mut blob = self
            .blob(digest)?
            .ok_or_else(|| corrupt("an entry refers to a blob with no record"))?;
        if at <= blob.last_used {
            return Ok(());
        }
        if blob.refs > 0 {
            self.blobs_by_last_used
                .remove((blob.last_used, digest))
                .map_err(backend)?;
            self.blobs_by_last_used
                .insert((at, digest), ())
                .map_err(backend)?;
        }
        blob.last_used = at;
        self.set_blob(digest, blob)
    }

    /// One more reference to the blob, from the entry (`cache`, `key`) of `group`: its record is
    /// created if absent and its orphaned mark cleared; the cache's and the group's counts follow.
    fn add_ref(
        &mut self,
        digest: [u8; 32],
        size: u64,
        last_used: u64,
        (cache, key, group): (&str, &str, Option<&str>),
    ) -> Result<()> {
        let mut blob = if let Some(blob) = self.blob(digest)? {
            blob
        } else {
            self.add_total(size, true)?;
            StoredBlob {
                size,
                refs: 0,
                last_used,
                orphaned_at: None,
            }
        };
        if let Some(orphaned_at) = blob.orphaned_at.take() {
            self.orphans
                .remove((orphaned_at, digest))
                .map_err(backend)?;
            self.add_orphaned(blob.size, false)?;
        }
        if blob.refs > 0 {
            self.blobs_by_last_used
                .remove((blob.last_used, digest))
                .map_err(backend)?;
        }
        blob.refs += 1;
        blob.last_used = blob.last_used.max(last_used);
        self.blobs_by_last_used
            .insert((blob.last_used, digest), ())
            .map_err(backend)?;
        self.set_blob(digest, blob)?;
        self.blob_entries
            .insert((digest, cache, key), ())
            .map_err(backend)?;

        let count = self.cache_count(cache, digest)?;
        self.cache_blobs
            .insert((cache, digest), count + 1)
            .map_err(backend)?;
        if count == 0 {
            let size = self.cache_size(cache)?;
            self.cache_sizes
                .insert(cache, size + blob.size)
                .map_err(backend)?;
        }
        let objects = self.cache_objects(cache)?;
        self.cache_objects
            .insert(cache, objects + 1)
            .map_err(backend)?;
        if let Some(group) = group {
            let count = self.group_count(cache, group, digest)?;
            self.group_blobs
                .insert((cache, group, digest), count + 1)
                .map_err(backend)?;
            let (bytes, objects) = self.group_size(cache, group)?;
            let bytes = if count == 0 { bytes + blob.size } else { bytes };
            self.group_sizes
                .insert((cache, group), (bytes, objects + 1))
                .map_err(backend)?;
        }
        Ok(())
    }

    /// One reference fewer, from the entry (`cache`, `key`) of `group`; at zero the blob is
    /// orphaned at `now`. The cache's and the group's counts follow.
    fn remove_ref(
        &mut self,
        digest: [u8; 32],
        (cache, key, group): (&str, &str, Option<&str>),
        now: u64,
    ) -> Result<()> {
        let mut blob = self
            .blob(digest)?
            .ok_or_else(|| corrupt("an entry refers to a blob with no record"))?;
        if blob.refs == 0 {
            return Err(corrupt("a referenced blob has a count of zero"));
        }
        self.blobs_by_last_used
            .remove((blob.last_used, digest))
            .map_err(backend)?;
        blob.refs -= 1;
        if blob.refs == 0 {
            blob.orphaned_at = Some(now);
            self.orphans.insert((now, digest), ()).map_err(backend)?;
            self.add_orphaned(blob.size, true)?;
        } else {
            self.blobs_by_last_used
                .insert((blob.last_used, digest), ())
                .map_err(backend)?;
        }
        self.set_blob(digest, blob)?;
        self.blob_entries
            .remove((digest, cache, key))
            .map_err(backend)?;

        let count = self.cache_count(cache, digest)?;
        match count {
            0 => return Err(corrupt("a cache's count of a blob it refers to is zero")),
            1 => {
                self.cache_blobs.remove((cache, digest)).map_err(backend)?;
                let size = self
                    .cache_size(cache)?
                    .checked_sub(blob.size)
                    .ok_or_else(|| corrupt("a cache's size"))?;
                if size == 0 {
                    self.cache_sizes.remove(cache).map_err(backend)?;
                } else {
                    self.cache_sizes.insert(cache, size).map_err(backend)?;
                }
            }
            _ => {
                self.cache_blobs
                    .insert((cache, digest), count - 1)
                    .map_err(backend)?;
            }
        }
        match self.cache_objects(cache)? {
            0 => return Err(corrupt("a cache's count of entries")),
            1 => {
                self.cache_objects.remove(cache).map_err(backend)?;
            }
            objects => {
                self.cache_objects
                    .insert(cache, objects - 1)
                    .map_err(backend)?;
            }
        }
        if let Some(group) = group {
            self.remove_group_ref(digest, blob.size, cache, group)?;
        }
        Ok(())
    }

    /// One entry of `group` fewer, referring to the blob of `blob_size` bytes.
    fn remove_group_ref(
        &mut self,
        digest: [u8; 32],
        blob_size: u64,
        cache: &str,
        group: &str,
    ) -> Result<()> {
        let count = self.group_count(cache, group, digest)?;
        let (bytes, objects) = self.group_size(cache, group)?;
        let bytes = match count {
            0 => return Err(corrupt("a group's count of a blob it refers to is zero")),
            1 => {
                self.group_blobs
                    .remove((cache, group, digest))
                    .map_err(backend)?;
                bytes
                    .checked_sub(blob_size)
                    .ok_or_else(|| corrupt("a group's size"))?
            }
            _ => {
                self.group_blobs
                    .insert((cache, group, digest), count - 1)
                    .map_err(backend)?;
                bytes
            }
        };
        let objects = objects
            .checked_sub(1)
            .ok_or_else(|| corrupt("a group's count of entries"))?;
        if objects == 0 {
            if bytes != 0 {
                return Err(corrupt("a group with no entries has bytes"));
            }
            self.group_sizes.remove((cache, group)).map_err(backend)?;
        } else {
            self.group_sizes
                .insert((cache, group), (bytes, objects))
                .map_err(backend)?;
        }
        Ok(())
    }

    fn cache_objects(&self, cache: &str) -> Result<u64> {
        Ok(self
            .cache_objects
            .get(cache)
            .map_err(backend)?
            .map_or(0, |count| count.value()))
    }

    fn group_count(&self, cache: &str, group: &str, digest: [u8; 32]) -> Result<u64> {
        Ok(self
            .group_blobs
            .get((cache, group, digest))
            .map_err(backend)?
            .map_or(0, |count| count.value()))
    }

    fn group_size(&self, cache: &str, group: &str) -> Result<(u64, u64)> {
        Ok(self
            .group_sizes
            .get((cache, group))
            .map_err(backend)?
            .map_or((0, 0), |size| size.value()))
    }

    fn cache_count(&self, cache: &str, digest: [u8; 32]) -> Result<u64> {
        Ok(self
            .cache_blobs
            .get((cache, digest))
            .map_err(backend)?
            .map_or(0, |count| count.value()))
    }

    fn cache_size(&self, cache: &str) -> Result<u64> {
        Ok(self
            .cache_sizes
            .get(cache)
            .map_err(backend)?
            .map_or(0, |size| size.value()))
    }
}
