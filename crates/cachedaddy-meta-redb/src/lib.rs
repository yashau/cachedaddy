//! The redb metadata store, for a single node: `type = "redb"`.
//!
//! One redb file holds the tables (laid out in `src/tables.rs` and the docs): entries,
//! blob records with their reference counts, the last-used indexes the eviction views read, the
//! per-cache counts behind `cache_size`, and orphans by the time they were orphaned. Each
//! [`MetadataStore`] call is one redb transaction, so every count and index changes with the rows
//! it describes or not at all.
//!
//! **Versions (R49).** The `meta` table records the schema version (this crate's table layout)
//! and the format version (the redb major that wrote the file); opening a store of any other
//! version is refused with what to do: [`export`] it with the build that wrote it and [`import`]
//! the dump with this one.
//!
//! **One writer.** redb runs one write transaction at a time; readers run beside it on their own
//! snapshots, on the blocking pool. Every write goes to one writer thread, which commits the
//! calls queued behind a commit together, in one transaction and one fsync, while each call
//! keeps its own result (see `src/writer.rs`).
//!
//! **After a failed write.** A write the file refuses (a full disk) fails redb for good; the
//! writer takes the database out of service, answers every call [`Error::Unavailable`] meanwhile,
//! and opens the file again (which repairs it to its last commit) once it can, without a restart
//! (see `src/handle.rs`). Before that, room is kept on the disk for commits, so a full disk
//! mostly refuses a write cleanly instead, the store staying in service (see `src/reserve.rs`).

mod dump;
mod handle;
mod paged;
mod reserve;
mod tables;
#[cfg(test)]
mod tests;
mod writer;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use cachedaddy_api::{
    self as api, BlobSummary, BoxFuture, BoxStream, ByteSize, CacheKey, CacheName, Digest,
    Dimension, Entry, EntryKey, EntrySummary, Error, EvictionView, GroupUsage, Headers,
    MetadataCondition, MetadataStore, Orphan, Period, Result, StatsCounts, StatsFlush, StatsQuery,
    StatsRow, Touch, UsageOrder, Validators, Victims,
};
use redb::backends::FileBackend;
use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable};
use serde::{Deserialize, Serialize};

pub use cachedaddy_api::dump::{Counts, DUMP_VERSION};
pub use dump::{export, import};

use handle::{Handle, Opened, Opener};
use paged::{PAGE, Paged, ReadPage};
use reserve::{Class, MIN_SLACK, Reserve, Reserved};
use tables::{
    BLOB_ENTRIES, BLOBS, BLOBS_BY_LAST_USED, CACHE_OBJECTS, CACHE_SIZES, ENTRIES,
    ENTRIES_BY_LAST_USED, FORMAT_KEY, FORMAT_VERSION, GROUP_SIZES, META, ORPHANED_SIZE_KEY,
    ORPHANS, SCHEMA_KEY, SCHEMA_VERSION, STATE, STATS_DAILY, STATS_HOURLY, StoredEntry,
    TOTAL_SIZE_KEY, Tables, backend, corrupt, nanos, time,
};
use writer::{Op, Writer};

/// The configuration of `[metadata] type = "redb"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The database file; it and its directory are created if absent.
    pub path: PathBuf,
    /// redb's page cache. redb's own default is 1 GiB, the whole default memory cap (R28), so
    /// it is set here.
    #[serde(default = "Config::default_cache_size")]
    pub cache_size: ByteSize,
}

impl Config {
    /// 64 MiB.
    #[must_use]
    pub const fn default_cache_size() -> ByteSize {
        ByteSize(64 << 20)
    }
}

/// The factory of `type = "redb"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn MetadataStore;
    type Config = Config;
    const TYPE: &'static str = "redb";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn MetadataStore>>> {
        Box::pin(async move {
            Ok(Arc::new(RedbMetadataStore::open(config.path, config.cache_size).await?) as Arc<_>)
        })
    }
}

/// The metadata store in one redb file.
pub struct RedbMetadataStore {
    handle: Arc<Handle>,
    writer: Writer,
    path: PathBuf,
    /// redb's page cache, in bytes: the memory the store keeps.
    cache_size: u64,
}

impl fmt::Debug for RedbMetadataStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedbMetadataStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl RedbMetadataStore {
    /// Opens the store at `path`, creating it if absent, and checks its versions.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the file has another schema or format version, saying how to move
    /// it across; [`Error::Unavailable`] if another process has it open; otherwise the file's
    /// error.
    pub async fn open(path: PathBuf, cache_size: ByteSize) -> Result<Self> {
        let memory = cache_size.0;
        let cache_size = usize::try_from(cache_size.0)
            .map_err(|_| Error::Invalid(format!("a cache size of {cache_size} is too large")))?;
        let opened = path.clone();
        let db = tokio::task::spawn_blocking(move || open_database(&opened, cache_size, true))
            .await
            .map_err(|error| Error::Other(Box::new(error)))??;
        let again = path.clone();
        let open: Opener = Box::new(move || open_database(&again, cache_size, false));
        Self::with(db, path, memory, open)
    }

    /// The store on `db`, opened at `path`, that `open` opens again after a failed write.
    fn with(db: Opened, path: PathBuf, cache_size: u64, open: Opener) -> Result<Self> {
        let handle = Arc::new(Handle::new(db, path.clone(), open));
        Ok(Self {
            writer: Writer::start(Arc::clone(&handle))?,
            handle,
            path,
            cache_size,
        })
    }

    /// Runs `op`, a commit of `class`, in a write transaction, committed by the time this
    /// returns.
    async fn write(
        &self,
        class: Class,
        op: impl Fn(&mut Tables<'_>) -> Result<bool> + Send + 'static,
    ) -> Result<bool> {
        self.writer.write(class, Box::new(op) as Op).await
    }

    /// Runs `work` on a read snapshot on the blocking pool.
    async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&redb::ReadTransaction) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.handle.get()?;
        let read = tokio::task::spawn_blocking(move || work(&db.begin_read().map_err(backend)?))
            .await
            .map_err(|error| Error::Other(Box::new(error)))?;
        self.handle.checked(read)
    }

    fn paged<T, C>(&self, read: Arc<ReadPage<T, C>>) -> BoxStream<'_, Result<T>>
    where
        T: Send + Unpin + 'static,
        C: Clone + Send + Unpin + 'static,
    {
        Box::pin(Paged::new(Arc::clone(&self.handle), read))
    }
}

/// Opens (or, when `create`, creates) the database and checks the versions it records; a new
/// store gets this build's versions and every table.
fn open_database(path: &Path, cache_size: usize, create: bool) -> Result<Opened> {
    let mut builder = Database::builder();
    builder.set_cache_size(cache_size);
    if create {
        remove_partial_stores(path)?;
        // `None`: another process created it first, so that one is opened.
        if !exists(path)?
            && let Some(db) = create_database(&builder, path)?
        {
            return Ok(db);
        }
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| open_error(path, error.into()))?;
    // redb's own open refuses an empty file rather than make a store in it; so does this one.
    if file.metadata()?.len() == 0 {
        return Err(open_error(
            path,
            DatabaseError::Storage(redb::StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Database file is empty and creating a new database was not requested",
            ))),
        ));
    }
    let opened = on_file(&builder, file).map_err(|error| open_error(path, error))?;
    prepare(&opened.db, path)?;
    Ok(opened)
}

/// The database in `file` (made there if the file is empty), with room kept on its disk for
/// commits (`src/reserve.rs`).
fn on_file(builder: &redb::Builder, file: fs::File) -> Result<Opened, DatabaseError> {
    let reserve = Arc::new(Reserve::new(Box::new(file.try_clone()?), MIN_SLACK));
    let db =
        builder.create_with_backend(Reserved::new(FileBackend::new(file), Arc::clone(&reserve)))?;
    Ok(Opened { db, reserve })
}

/// Creates a new store at `path`, so that an interruption at any point (a kill, a crash, a power
/// cut) leaves at `path` either nothing or the whole new store. redb's own create sizes the file
/// before it writes the header, so a create cut short there leaves a file every later open
/// refuses. Here the store is made beside `path`, under a name of this process's own
/// ([`partial_store`]), committed (fsynced), and only then linked into place, which fails rather
/// than replace a store another process put there first: `None` then.
fn create_database(builder: &redb::Builder, path: &Path) -> Result<Option<Opened>> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let partial = partial_store(path, std::process::id());
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&partial)
        .map_err(|error| open_error(&partial, error.into()))?;
    let opened = on_file(builder, file).map_err(|error| open_error(&partial, error))?;
    let linked = prepare(&opened.db, &partial).and_then(|()| Ok(fs::hard_link(&partial, path)?));
    remove_if_present(&partial)?;
    match linked {
        Ok(()) => {}
        // Already there, or the partial store removed by another process that created it.
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    fs::File::open(directory)?.sync_all()?;
    Ok(Some(opened))
}

/// Where this process builds a new store for `path`: `<path>.creating.<pid>`.
fn partial_store(path: &Path, pid: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!("{PARTIAL}{pid}"));
    PathBuf::from(name)
}

/// What [`partial_store`] adds to the store's file name, before the process id.
const PARTIAL: &str = ".creating.";

/// Removes the partial stores beside `path` that a create cut short left behind. One never holds
/// data: it is never written to once linked into place, and a store linked into place keeps its
/// data under `path`. One a create running in another process right now is building goes too,
/// and that create then opens the store at `path` instead.
fn remove_partial_stores(path: &Path) -> Result<()> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let mut prefix = name.to_owned();
    prefix.push(PARTIAL);
    let prefix = prefix.as_encoded_bytes();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let rest = name.as_encoded_bytes().strip_prefix(prefix);
        if rest.is_some_and(|pid| !pid.is_empty() && pid.iter().all(u8::is_ascii_digit)) {
            remove_if_present(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Whether anything is at `path` (a dangling link counts).
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// redb's error opening `path`, as the plugin error.
fn open_error(path: &Path, error: DatabaseError) -> Error {
    match error {
        DatabaseError::UpgradeRequired(format) => {
            version_error(path, None, Some(u64::from(format)))
        }
        DatabaseError::DatabaseAlreadyOpen => {
            Error::Unavailable(format!("{} is open in another process", path.display()))
        }
        // redb's "not a redb database": the file is empty, or its header has no redb magic
        // number.
        DatabaseError::Storage(redb::StorageError::Io(error))
            if error.kind() == std::io::ErrorKind::InvalidData =>
        {
            Error::Invalid(format!(
                "{} is not a redb database ({error}), so it is left as it is. This build \
                 creates its stores whole, so the file was written by something else or \
                 damaged since. If it holds metadata you need, restore it from a backup or a \
                 dump (`cachedaddy meta import`); otherwise move it aside or delete it and \
                 start again, and a new, empty store is created (the blobs already stored are \
                 adopted as orphans and swept)",
                path.display()
            ))
        }
        error => backend(error),
    }
}

/// Checks the versions `db` records, or, for a new store, records this build's and creates
/// every table.
fn prepare(db: &Database, path: &Path) -> Result<()> {
    let txn = db.begin_write().map_err(backend)?;
    let new = {
        // Only `meta`, whose layout never changes, is opened before the versions are known: a
        // table of another schema could fail to open with a less helpful error.
        let mut meta = txn.open_table(META).map_err(backend)?;
        let get = |name| -> Result<Option<u64>> {
            Ok(meta.get(name).map_err(backend)?.map(|v| v.value()))
        };
        let (schema, format) = (get(SCHEMA_KEY)?, get(FORMAT_KEY)?);
        match (schema, format) {
            (None, None) => {
                meta.insert(SCHEMA_KEY, SCHEMA_VERSION).map_err(backend)?;
                meta.insert(FORMAT_KEY, FORMAT_VERSION).map_err(backend)?;
                meta.insert(TOTAL_SIZE_KEY, 0).map_err(backend)?;
                meta.insert(ORPHANED_SIZE_KEY, 0).map_err(backend)?;
                true
            }
            (Some(SCHEMA_VERSION), Some(FORMAT_VERSION)) => false,
            (schema, format) => return Err(version_error(path, schema, format)),
        }
    };
    if new {
        Tables::open(&txn)?;
        txn.commit().map_err(backend)?;
    } else {
        txn.abort().map_err(backend)?;
    }
    Ok(())
}

fn version_error(path: &Path, schema: Option<u64>, format: Option<u64>) -> Error {
    let found =
        |version: Option<u64>| version.map_or_else(|| "unknown".to_owned(), |v| v.to_string());
    Error::Invalid(format!(
        "{} has metadata schema version {} and redb format version {}, and this build reads \
         schema version {SCHEMA_VERSION} and format version {FORMAT_VERSION}: export it with \
         the build that wrote it (`cachedaddy meta export`), then import the dump with this \
         one (`cachedaddy meta import`)",
        path.display(),
        found(schema),
        found(format),
    ))
}

fn stored(entry: &Entry) -> Result<StoredEntry> {
    Ok(StoredEntry {
        digest: *entry.digest.as_bytes(),
        size: entry.size,
        fetched_at: nanos(entry.fetched_at)?,
        last_used: nanos(entry.last_used)?,
        etag: entry.validators.etag.clone(),
        last_modified: entry.validators.last_modified.clone(),
        headers: entry
            .headers
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        group: entry.group.clone(),
    })
}

fn entry_of(stored: StoredEntry) -> Entry {
    let mut headers = Headers::new();
    for (name, value) in &stored.headers {
        headers.append(name, value.as_str());
    }
    Entry {
        digest: Digest::from_bytes(stored.digest),
        size: stored.size,
        headers,
        validators: Validators {
            etag: stored.etag,
            last_modified: stored.last_modified,
        },
        fetched_at: time(stored.fetched_at),
        last_used: time(stored.last_used),
        group: stored.group,
    }
}

/// A cache name read back from the store.
fn cache_name(name: &str) -> Result<CacheName> {
    CacheName::new(name).map_err(|_| corrupt("a stored cache name is invalid"))
}

impl MetadataStore for RedbMetadataStore {
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        Box::pin(self.read(move |txn| {
            let entries = txn.open_table(ENTRIES).map_err(backend)?;
            let row = entries
                .get((key.cache.as_str(), key.key.as_str()))
                .map_err(backend)?;
            Ok(row.map(|row| entry_of(StoredEntry::from_row(row.value()))))
        }))
    }

    fn condition(&self) -> MetadataCondition {
        self.handle.condition()
    }

    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let entry = stored(&entry)?;
            self.write(Class::Adds, move |tables| {
                tables.put_entry(key.cache.as_str(), key.key.as_str(), &entry)?;
                Ok(false)
            })
            .await?;
            Ok(())
        })
    }

    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            let entry = stored(&entry)?;
            self.write(Class::Adds, move |tables| {
                if tables
                    .entry(key.cache.as_str(), key.key.as_str())?
                    .is_some()
                {
                    return Ok(false);
                }
                tables.put_entry(key.cache.as_str(), key.key.as_str(), &entry)?;
                Ok(true)
            })
            .await
        })
    }

    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        self.paged(Arc::new(move |db: &Database, cursor: Option<String>| {
            let txn = db.begin_read().map_err(backend)?;
            let entries = txn.open_table(ENTRIES).map_err(backend)?;
            let name = cache.as_str();
            let start = match &cursor {
                None => Bound::Included((name, prefix.as_str())),
                Some(key) => Bound::Excluded((name, key.as_str())),
            };
            let mut items = Vec::new();
            for row in entries.range((start, Bound::Unbounded)).map_err(backend)? {
                let (row, value) = row.map_err(backend)?;
                let (row_cache, key) = row.value();
                // Keys order by bytes, so the ones with the prefix are together, from it on.
                if row_cache != name || !key.starts_with(prefix.as_str()) {
                    break;
                }
                items.push((
                    CacheKey::new(key),
                    entry_of(StoredEntry::from_row(value.value())),
                ));
                if items.len() == PAGE {
                    return Ok((items, Some(key.to_owned())));
                }
            }
            Ok((items, None))
        }))
    }

    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            // The latest time per entry: one update each, however many times it was touched.
            let mut latest: BTreeMap<EntryKey, u64> = BTreeMap::new();
            for touch in touches {
                let at = nanos(touch.at)?;
                let slot = latest.entry(touch.key).or_insert(at);
                *slot = (*slot).max(at);
            }
            if latest.is_empty() {
                return Ok(());
            }
            self.write(Class::Upkeep, move |tables| {
                for (key, at) in &latest {
                    tables.touch(key.cache.as_str(), key.key.as_str(), *at)?;
                }
                Ok(false)
            })
            .await?;
            Ok(())
        })
    }

    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        Box::pin(async move {
            let now = nanos(now)?;
            // The op may run twice (alone again after its group failed), so it starts afresh.
            let dropped = Arc::new(Mutex::new(Vec::new()));
            let into = Arc::clone(&dropped);
            self.write(Class::Upkeep, move |tables| {
                let mut removed = Vec::new();
                for key in &victims.entries {
                    if tables.remove_entry(key.cache.as_str(), key.key.as_str(), now)? {
                        removed.push(key.clone());
                    }
                }
                for digest in &victims.blobs {
                    for (cache, key) in tables.remove_blob_entries(*digest.as_bytes(), now)? {
                        removed.push(EntryKey {
                            cache: cache_name(&cache)?,
                            key: CacheKey::new(key),
                        });
                    }
                }
                *into.lock().unwrap_or_else(PoisonError::into_inner) = removed;
                Ok(false)
            })
            .await?;
            let mut dropped =
                std::mem::take(&mut *dropped.lock().unwrap_or_else(PoisonError::into_inner));
            // An entry named as a victim and also referring to a victim blob is dropped once.
            dropped.sort();
            dropped.dedup();
            Ok(dropped)
        })
    }

    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        let before = match nanos(before) {
            Ok(before) => before,
            // Before the epoch nothing was orphaned; past 2554 everything was.
            Err(_) if before < SystemTime::UNIX_EPOCH => 0,
            Err(_) => u64::MAX,
        };
        self.paged(Arc::new(
            move |db: &Database, cursor: Option<(u64, [u8; 32])>| {
                let txn = db.begin_read().map_err(backend)?;
                let orphans = txn.open_table(ORPHANS).map_err(backend)?;
                let blobs = txn.open_table(BLOBS).map_err(backend)?;
                let start = cursor.map_or(Bound::Unbounded, Bound::Excluded);
                let mut items = Vec::new();
                let range = orphans
                    .range((start, Bound::Excluded((before, [0; 32]))))
                    .map_err(backend)?;
                for row in range {
                    let (orphan, _) = row.map_err(backend)?;
                    let (at, digest) = orphan.value();
                    let blob = blobs
                        .get(digest)
                        .map_err(backend)?
                        .ok_or_else(|| corrupt("the orphan index names a missing blob"))?;
                    let (size, ..) = blob.value();
                    items.push(Orphan {
                        digest: Digest::from_bytes(digest),
                        size,
                        orphaned_at: time(at),
                    });
                    if items.len() == PAGE {
                        return Ok((items, Some((at, digest))));
                    }
                }
                Ok((items, None))
            },
        ))
    }

    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        Box::pin(self.write(Class::Upkeep, move |tables| {
            tables.forget_orphan(*digest.as_bytes())
        }))
    }

    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        Box::pin(self.read(move |txn| {
            let blobs = txn.open_table(BLOBS).map_err(backend)?;
            digests
                .iter()
                .map(|digest| Ok(blobs.get(*digest.as_bytes()).map_err(backend)?.is_some()))
                .collect()
        }))
    }

    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let now = nanos(now)?;
            let adopted = Arc::new(AtomicU64::new(0));
            let count = Arc::clone(&adopted);
            self.write(Class::Adds, move |tables| {
                let mut recorded = 0;
                for (digest, size) in &blobs {
                    if tables.adopt_orphan(*digest.as_bytes(), *size, now)? {
                        recorded += 1;
                    }
                }
                count.store(recorded, Ordering::Relaxed);
                Ok(false)
            })
            .await?;
            Ok(adopted.load(Ordering::Relaxed))
        })
    }

    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<api::Bytes>>> {
        Box::pin(self.read(move |txn| {
            // A store no write has opened the table in yet has none: it holds no state.
            let table = match txn.open_table(STATE) {
                Ok(table) => table,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
                Err(error) => return Err(backend(error)),
            };
            Ok(table
                .get(key.as_str())
                .map_err(backend)?
                .map(|value| api::Bytes::copy_from_slice(value.value())))
        }))
    }

    fn put_state(&self, key: String, value: api::Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.write(Class::Adds, move |tables| {
                tables.put_state(&key, &value)?;
                Ok(false)
            })
            .await?;
            Ok(())
        })
    }

    fn add_stats(&self, flush: StatsFlush) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (hour, day) = (secs(flush.hour)?, secs(flush.day)?);
            if flush.rows.is_empty() {
                return Ok(());
            }
            self.write(Class::Adds, move |tables| {
                for row in &flush.rows {
                    let kind = row.dimension.kind().as_str();
                    let (cache, name) = (row.cache.as_str(), row.dimension.name());
                    let (counts, storage) = (row.counts.counts(), row.counts.storage_bytes);
                    tables.add_stats(false, (hour, cache, kind, name), counts, storage)?;
                    tables.add_stats(true, (day, cache, kind, name), counts, storage)?;
                }
                Ok(false)
            })
            .await?;
            Ok(())
        })
    }

    fn stats(&self, query: StatsQuery) -> BoxFuture<'_, Result<Vec<StatsRow>>> {
        Box::pin(async move {
            // Whole seconds that cover the range; `matches` keeps exactly the rows in it.
            let (from, to) = (secs_or_bound(query.from), secs_or_bound(query.to) + 1);
            self.read(move |txn| {
                let table = txn
                    .open_table(match query.period {
                        Period::Hour => STATS_HOURLY,
                        Period::Day => STATS_DAILY,
                    })
                    .map_err(backend)?;
                let mut rows = Vec::new();
                if from >= to {
                    return Ok(rows);
                }
                for row in table
                    .range((from, "", "", "")..(to, "", "", ""))
                    .map_err(backend)?
                {
                    let (key, value) = row.map_err(backend)?;
                    let (start, cache, kind, name) = key.value();
                    let (counts, storage) = value.value();
                    let row = StatsRow {
                        start: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(start),
                        cache: cache_name(cache)?,
                        dimension: Dimension::from_stored(kind, name)
                            .ok_or_else(|| corrupt("a stats row has an unknown kind"))?,
                        counts: StatsCounts::from_counts(counts, storage),
                    };
                    if query.matches(&row) {
                        rows.push(row);
                    }
                }
                Ok(rows)
            })
            .await
        })
    }

    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let (hours, days) = (secs_or_bound(hours_before), secs_or_bound(days_before));
            let pruned = Arc::new(AtomicU64::new(0));
            let count = Arc::clone(&pruned);
            self.write(Class::Upkeep, move |tables| {
                let n = tables.prune_stats(false, hours)? + tables.prune_stats(true, days)?;
                count.store(n, Ordering::Relaxed);
                Ok(false)
            })
            .await?;
            Ok(pruned.load(Ordering::Relaxed))
        })
    }

    fn stats_start(
        &self,
        period: Period,
        cache: Option<CacheName>,
    ) -> BoxFuture<'_, Result<Option<SystemTime>>> {
        Box::pin(self.read(move |txn| {
            let table = txn
                .open_table(match period {
                    Period::Hour => STATS_HOURLY,
                    Period::Day => STATS_DAILY,
                })
                .map_err(backend)?;
            // Keys start with the bucket's start, and every flush writes each cache's row: the
            // first whole-cache row of the cache is near the table's start.
            for row in table.iter().map_err(backend)? {
                let (key, _) = row.map_err(backend)?;
                let (start, named, kind, _) = key.value();
                if kind == "cache" && cache.as_ref().is_none_or(|c| c.as_str() == named) {
                    let since = std::time::Duration::from_secs(start);
                    return Ok(Some(SystemTime::UNIX_EPOCH + since));
                }
            }
            Ok(None)
        }))
    }

    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        Box::pin(self.read(move |txn| {
            let objects = txn.open_table(CACHE_OBJECTS).map_err(backend)?;
            let count = objects.get(cache.as_str()).map_err(backend)?;
            Ok(count.map_or(0, |count| count.value()))
        }))
    }

    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        Box::pin(self.read(move |txn| {
            // Every group of the cache (or of all), ranked here: an admin call, never on a
            // request's path. The rows are as many as the groups that have entries.
            let sizes = txn.open_table(GROUP_SIZES).map_err(backend)?;
            let rows = match &cache {
                Some(cache) => sizes.range((cache.as_str(), "")..).map_err(backend)?,
                None => sizes.range(..).map_err(backend)?,
            };
            let mut groups = Vec::new();
            for row in rows {
                let (key, value) = row.map_err(backend)?;
                let (row_cache, group) = key.value();
                if cache
                    .as_ref()
                    .is_some_and(|cache| cache.as_str() != row_cache)
                {
                    break;
                }
                let (bytes, objects) = value.value();
                groups.push(GroupUsage {
                    cache: cache_name(row_cache)?,
                    group: group.to_owned(),
                    bytes,
                    objects,
                });
            }
            Ok(api::rank_groups(groups, order, limit))
        }))
    }

    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        Box::pin(self.read(move |txn| {
            let sizes = txn.open_table(GROUP_SIZES).map_err(backend)?;
            let mut found = Vec::new();
            for (cache, group) in groups {
                if let Some(value) = sizes
                    .get((cache.as_str(), group.as_str()))
                    .map_err(backend)?
                {
                    let (bytes, objects) = value.value();
                    found.push(GroupUsage {
                        cache,
                        group,
                        bytes,
                        objects,
                    });
                }
            }
            Ok(found)
        }))
    }

    fn memory(&self) -> u64 {
        self.cache_size
    }

    fn exclusive(&self) -> bool {
        true
    }
}

/// A bucket's start as stored: whole seconds since the Unix epoch.
fn secs(time: SystemTime) -> Result<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .map_err(|_| Error::Invalid(format!("{time:?} is before 1970")))
}

/// A query's bound in seconds: before 1970 is 0.
fn secs_or_bound(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl EvictionView for RedbMetadataStore {
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        Box::pin(self.read(move |txn| {
            let sizes = txn.open_table(CACHE_SIZES).map_err(backend)?;
            let size = sizes.get(cache.as_str()).map_err(backend)?;
            Ok(size.map_or(0, |size| size.value()))
        }))
    }

    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(self.read(|txn| {
            let meta = txn.open_table(META).map_err(backend)?;
            let total = meta.get(TOTAL_SIZE_KEY).map_err(backend)?;
            Ok(total.map_or(0, |total| total.value()))
        }))
    }

    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(self.read(|txn| {
            let meta = txn.open_table(META).map_err(backend)?;
            let orphaned = meta.get(ORPHANED_SIZE_KEY).map_err(backend)?;
            Ok(orphaned.map_or(0, |orphaned| orphaned.value()))
        }))
    }

    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        self.paged(Arc::new(
            move |db: &Database, cursor: Option<(u64, String)>| {
                let txn = db.begin_read().map_err(backend)?;
                let index = txn.open_table(ENTRIES_BY_LAST_USED).map_err(backend)?;
                let entries = txn.open_table(ENTRIES).map_err(backend)?;
                let name = cache.as_str();
                let start = match &cursor {
                    None => Bound::Included((name, 0, "")),
                    Some((last_used, key)) => Bound::Excluded((name, *last_used, key.as_str())),
                };
                let mut items = Vec::new();
                for row in index.range((start, Bound::Unbounded)).map_err(backend)? {
                    let (row, _) = row.map_err(backend)?;
                    let (row_cache, last_used, key) = row.value();
                    if row_cache != name {
                        break;
                    }
                    let entry = entries
                        .get((name, key))
                        .map_err(backend)?
                        .ok_or_else(|| corrupt("the last-used index names a missing entry"))?;
                    let (digest, size, ..) = entry.value();
                    items.push(EntrySummary {
                        key: EntryKey {
                            cache: cache.clone(),
                            key: CacheKey::new(key),
                        },
                        digest: Digest::from_bytes(digest),
                        size,
                        last_used: time(last_used),
                    });
                    if items.len() == PAGE {
                        return Ok((items, Some((last_used, key.to_owned()))));
                    }
                }
                Ok((items, None))
            },
        ))
    }

    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        Box::pin(self.read(move |txn| {
            let index = txn.open_table(BLOB_ENTRIES).map_err(backend)?;
            let digest = *blob.as_bytes();
            let mut caches: Vec<CacheName> = Vec::new();
            let start = (digest, "", "");
            for row in index.range(start..).map_err(backend)? {
                let (row, _) = row.map_err(backend)?;
                let (row_digest, cache, _) = row.value();
                if row_digest != digest {
                    break;
                }
                if caches.last().is_none_or(|last| last.as_str() != cache) {
                    caches.push(cache_name(cache)?);
                }
            }
            Ok(caches)
        }))
    }

    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        self.paged(Arc::new(
            |db: &Database, cursor: Option<(u64, [u8; 32])>| {
                let txn = db.begin_read().map_err(backend)?;
                let index = txn.open_table(BLOBS_BY_LAST_USED).map_err(backend)?;
                let blobs = txn.open_table(BLOBS).map_err(backend)?;
                let start = cursor.map_or(Bound::Unbounded, Bound::Excluded);
                let mut items = Vec::new();
                for row in index.range((start, Bound::Unbounded)).map_err(backend)? {
                    let (row, _) = row.map_err(backend)?;
                    let (last_used, digest) = row.value();
                    let blob = blobs
                        .get(digest)
                        .map_err(backend)?
                        .ok_or_else(|| corrupt("the last-used index names a missing blob"))?;
                    let (size, ..) = blob.value();
                    items.push(BlobSummary {
                        digest: Digest::from_bytes(digest),
                        size,
                        last_used: time(last_used),
                    });
                    if items.len() == PAGE {
                        return Ok((items, Some((last_used, digest))));
                    }
                }
                Ok((items, None))
            },
        ))
    }
}
