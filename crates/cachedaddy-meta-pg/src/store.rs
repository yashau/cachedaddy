//! The [`MetadataStore`] on PostgreSQL.
//!
//! **Isolation and locking.** Every call is one transaction at READ COMMITTED (set for every
//! session, whatever the server's default). Under it each statement reads the latest committed
//! rows, and a row a statement locks (`for update`, `update`, `delete`) is re-read once the lock is
//! granted, so:
//!
//! - every read that a write depends on is made under a row lock the transaction holds to its
//!   end: an entry's row before it is replaced or dropped, a blob's row before its count, orphan
//!   mark or last use change; and a cache's count of a blob only while its blob's row is locked;
//! - the counters (`group_sizes`, `cache_sizes`, `sizes`) are only ever moved by a delta
//!   (`size = size + $1`), never read and written back, so concurrent commits add up whatever
//!   their order.
//!
//! Two transactions touching the same rows therefore run as if one after the other, and a
//! reference count, a cache's size or a total cannot drift, from any number of replicas. What
//! READ COMMITTED does not give, a snapshot across statements, no call needs: an eviction that
//! misses an entry committed after it listed a blob's referrers is the same as that entry being
//! committed after the eviction.
//!
//! **No deadlocks**, by one lock order every transaction follows: entry rows (by cache and key),
//! then blob rows (by digest), then `cache_blobs` and `group_blobs` rows (taken only while their
//! blob's row is held, so nobody ever waits for one), then `group_sizes` rows (by cache, group,
//! shard), then `cache_sizes` rows (by cache, then shard), then `sizes` rows (by shard). Several rows of one table are locked by one statement with `order by` first.
//! A deadlock (40P01) or a serialization failure (40001), which this order should make
//! impossible, is still retried, up to five times.
//!
//! **Counters in shards.** A blob's bytes count in shard `digest[0] % 16` of `sizes` and of its
//! caches' `cache_sizes` and groups' `group_sizes`, and an entry counts as an object in the shard
//! of its blob, so commits of different blobs rarely wait on one counter row (the layers of one
//! image, the files of one package, committed at once); a reader sums the shards.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobSummary, BoxFuture, BoxStream, CacheKey, CacheName, Digest, Dimension, Entry, EntryKey,
    EntrySummary, Error, EvictionView, GroupUsage, Headers, MetadataStore, Orphan, Period, Result,
    StatsCounts, StatsFlush, StatsQuery, StatsRow, Touch, UsageOrder, Validators, Victims,
};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use crate::paged::{PAGE, PAGE_LIMIT, Page, Paged};
use crate::{Connection, connect, db};

/// How many times a transaction is tried when PostgreSQL aborts it for a deadlock or a
/// serialization failure.
const ATTEMPTS: u32 = 5;

/// How many transactions PostgreSQL aborted for a deadlock or a serialization failure, in this
/// process.
static RETRIED: AtomicU64 = AtomicU64::new(0);

/// How many metadata transactions this process had to try again because PostgreSQL aborted them
/// for a deadlock or a serialization failure. The lock order makes both impossible, so anything
/// but zero is a bug; the tests check it.
#[must_use]
pub fn retried() -> u64 {
    RETRIED.load(Ordering::Relaxed)
}

/// The memory the store counts per pooled connection: its buffers and statement cache. An
/// allowance, not a measurement; the server's memory is the server's.
const PER_CONNECTION: u64 = 1 << 20;

/// The metadata store in a PostgreSQL schema.
pub struct PgMetadataStore {
    pool: PgPool,
    schema: String,
    memory: u64,
}

impl fmt::Debug for PgMetadataStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgMetadataStore")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl PgMetadataStore {
    /// Connects, creates or migrates the schema, and checks its version.
    ///
    /// # Errors
    ///
    /// See [`connect`].
    pub async fn open(connection: &Connection) -> Result<Self> {
        Ok(Self {
            pool: connect(connection).await?,
            schema: connection.schema.clone(),
            memory: u64::from(connection.pool.max_connections) * PER_CONNECTION,
        })
    }

    /// The pool, for the dump and for tests.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Runs `op` in a transaction and commits it, trying again from the start (`op` is called
    /// afresh) when PostgreSQL aborts it for a deadlock or a serialization failure.
    async fn write<T, F>(&self, mut op: F) -> Result<T>
    where
        F: for<'c> FnMut(&'c mut PgConnection) -> BoxFuture<'c, Result<T, Fail>>,
    {
        let mut attempt = 1;
        loop {
            let mut tx = self.pool.begin().await.map_err(db)?;
            let failed = match op(&mut tx).await {
                Ok(value) => match tx.commit().await {
                    Ok(()) => return Ok(value),
                    Err(error) => Fail::Db(error),
                },
                Err(fail) => {
                    // Dropping the transaction rolls it back.
                    drop(tx);
                    fail
                }
            };
            match failed {
                Fail::Db(error) if retryable(&error) && attempt < ATTEMPTS => {
                    // The lock order should make this impossible: it is a bug to chase.
                    RETRIED.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(%error, attempt, "metadata transaction aborted by PostgreSQL; trying again");
                    tokio::time::sleep(Duration::from_millis(10 << attempt)).await;
                    attempt += 1;
                }
                Fail::Db(error) => return Err(db(error)),
                Fail::Api(error) => return Err(error),
            }
        }
    }

    fn paged<T, C>(
        &self,
        read: impl Fn(PgPool, Option<C>) -> BoxFuture<'static, Result<Page<T, C>>>
        + Send
        + Sync
        + 'static,
    ) -> BoxStream<'_, Result<T>>
    where
        T: Send + Unpin + 'static,
        C: Send + Unpin + 'static,
    {
        let pool = self.pool.clone();
        Box::pin(Paged::new(Arc::new(move |cursor| {
            read(pool.clone(), cursor)
        })))
    }
}

/// Why a transaction's work failed: PostgreSQL's error (maybe worth another try), or the store's.
pub(crate) enum Fail {
    Db(sqlx::Error),
    Api(Error),
}

impl From<sqlx::Error> for Fail {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl From<Error> for Fail {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

/// A deadlock or a serialization failure: the transaction did nothing and may succeed again.
fn retryable(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "40001" || code == "40P01")
}

/// A broken invariant of the tables: a bug or damage, never a caller's mistake.
pub(crate) fn corrupt(what: &str) -> Error {
    Error::Other(format!("the metadata store is inconsistent: {what}").into())
}

/// A time as stored: nanoseconds since the Unix epoch.
pub(crate) fn nanos(time: SystemTime) -> Result<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .ok_or_else(|| Error::Invalid(format!("{time:?} is outside the years 1970 to 2262")))
}

/// A stored time.
pub(crate) fn time(nanos: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap_or(0))
}

/// A size as stored.
pub(crate) fn stored_size(size: u64) -> Result<i64> {
    i64::try_from(size).map_err(|_| Error::Invalid(format!("a size of {size} bytes is too large")))
}

/// A stored size.
pub(crate) fn size(stored: i64) -> Result<u64> {
    u64::try_from(stored).map_err(|_| corrupt("a negative size"))
}

/// A stored digest.
pub(crate) fn digest(bytes: &[u8]) -> Result<Digest> {
    <[u8; 32]>::try_from(bytes)
        .map(Digest::from_bytes)
        .map_err(|_| corrupt("a digest is not 32 bytes"))
}

/// A stored cache name.
pub(crate) fn cache_name(name: &str) -> Result<CacheName> {
    CacheName::new(name).map_err(|_| corrupt("a stored cache name is invalid"))
}

/// The counter shard a blob counts in.
fn shard(digest: &[u8]) -> i16 {
    i16::from(digest[0] % 16)
}

/// The counter changes a transaction makes, applied at its end in the lock order.
#[derive(Debug, Default)]
struct Deltas {
    /// (cache, group, shard) to (bytes, objects).
    groups: BTreeMap<(String, String, i16), (i64, i64)>,
    /// (cache, shard) to (bytes, objects).
    caches: BTreeMap<(String, i16), (i64, i64)>,
    /// Shard to (total, orphaned) bytes.
    sizes: BTreeMap<i16, (i64, i64)>,
}

impl Deltas {
    /// Moves a cache's bytes and objects, in the shard of `digest`.
    fn cache(&mut self, cache: &str, digest: &[u8], bytes: i64, objects: i64) {
        let slot = self
            .caches
            .entry((cache.to_owned(), shard(digest)))
            .or_default();
        slot.0 += bytes;
        slot.1 += objects;
    }

    /// Moves a group's bytes and objects, in the shard of `digest`.
    fn group(&mut self, cache: &str, group: &str, digest: &[u8], bytes: i64, objects: i64) {
        let slot = self
            .groups
            .entry((cache.to_owned(), group.to_owned(), shard(digest)))
            .or_default();
        slot.0 += bytes;
        slot.1 += objects;
    }

    fn total(&mut self, digest: &[u8], bytes: i64) {
        self.sizes.entry(shard(digest)).or_default().0 += bytes;
    }

    fn orphaned(&mut self, digest: &[u8], bytes: i64) {
        self.sizes.entry(shard(digest)).or_default().1 += bytes;
    }

    async fn apply(self, conn: &mut PgConnection) -> Result<(), Fail> {
        // Neither negative: an upsert. Either negative: an update, not an upsert, since
        // PostgreSQL checks the row an insert proposes (a negative count) before it finds the
        // conflict; the row exists, since what is being taken away was added to it.
        for ((cache, group, shard), (bytes, objects)) in self.groups {
            if bytes >= 0 && objects >= 0 {
                if bytes == 0 && objects == 0 {
                    continue;
                }
                sqlx::query(
                    "insert into group_sizes (cache, grp, shard, size, objects) \
                     values ($1, $2, $3, $4, $5) on conflict (cache, grp, shard) do update \
                     set size = group_sizes.size + excluded.size, \
                         objects = group_sizes.objects + excluded.objects",
                )
                .bind(&cache)
                .bind(&group)
                .bind(shard)
                .bind(bytes)
                .bind(objects)
                .execute(&mut *conn)
                .await?;
            } else {
                let changed = sqlx::query(
                    "update group_sizes set size = size + $4, objects = objects + $5 \
                     where cache = $1 and grp = $2 and shard = $3",
                )
                .bind(&cache)
                .bind(&group)
                .bind(shard)
                .bind(bytes)
                .bind(objects)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if changed != 1 {
                    return Err(corrupt("a group loses what it was never counted").into());
                }
            }
        }
        for ((cache, shard), (bytes, objects)) in self.caches {
            if bytes >= 0 && objects >= 0 {
                if bytes == 0 && objects == 0 {
                    continue;
                }
                sqlx::query(
                    "insert into cache_sizes (cache, shard, size, objects) values ($1, $2, $3, $4) \
                     on conflict (cache, shard) do update \
                     set size = cache_sizes.size + excluded.size, \
                         objects = cache_sizes.objects + excluded.objects",
                )
                .bind(&cache)
                .bind(shard)
                .bind(bytes)
                .bind(objects)
                .execute(&mut *conn)
                .await?;
            } else {
                let changed = sqlx::query(
                    "update cache_sizes set size = size + $3, objects = objects + $4 \
                     where cache = $1 and shard = $2",
                )
                .bind(&cache)
                .bind(shard)
                .bind(bytes)
                .bind(objects)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if changed != 1 {
                    return Err(corrupt("a cache loses what it was never counted").into());
                }
            }
        }
        for (shard, (total, orphaned)) in self.sizes {
            if total == 0 && orphaned == 0 {
                continue;
            }
            sqlx::query(
                "update sizes set total = total + $2, orphaned = orphaned + $3 where shard = $1",
            )
            .bind(shard)
            .bind(total)
            .bind(orphaned)
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }
}

/// An entry as stored.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) digest: [u8; 32],
    pub(crate) size: i64,
    pub(crate) fetched_at: i64,
    pub(crate) last_used: i64,
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) names: Vec<String>,
    pub(crate) values: Vec<String>,
    pub(crate) group: Option<String>,
}

impl Row {
    fn of(entry: &Entry) -> Result<Self> {
        let (names, values) = entry
            .headers
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .unzip();
        Ok(Self {
            digest: *entry.digest.as_bytes(),
            size: stored_size(entry.size)?,
            fetched_at: nanos(entry.fetched_at)?,
            last_used: nanos(entry.last_used)?,
            etag: entry.validators.etag.clone(),
            last_modified: entry.validators.last_modified.clone(),
            names,
            values,
            group: entry.group.clone(),
        })
    }
}

/// The columns of an entry, in `Row`'s order.
type EntryColumns = (
    Vec<u8>,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    Vec<String>,
    Vec<String>,
    Option<String>,
);

/// An entry's key, then its columns in `Row`'s order.
type KeyedEntryColumns = (
    String,
    Vec<u8>,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    Vec<String>,
    Vec<String>,
    Option<String>,
);

fn entry_of(columns: EntryColumns) -> Result<Entry> {
    let (digest_bytes, stored, fetched_at, last_used, etag, last_modified, names, values, group) =
        columns;
    if names.len() != values.len() {
        return Err(corrupt(
            "an entry's header names and values differ in number",
        ));
    }
    let mut headers = Headers::new();
    for (name, value) in names.iter().zip(values) {
        headers.append(name, value);
    }
    Ok(Entry {
        digest: digest(&digest_bytes)?,
        size: size(stored)?,
        headers,
        validators: Validators {
            etag,
            last_modified,
        },
        fetched_at: time(fetched_at),
        last_used: time(last_used),
        group,
    })
}

/// Records an entry: `put_entry` in one transaction.
#[expect(
    clippy::too_many_lines,
    reason = "the entry's row locked or made, then its references moved in the lock order"
)]
async fn put_entry(conn: &mut PgConnection, key: &EntryKey, row: &Row) -> Result<(), Fail> {
    let (cache, k) = (key.cache.as_str(), key.key.as_str());
    // Lock the entry's row, or make it; a concurrent insert of the same key wins the race once,
    // and then its row is locked like any other.
    let old: Option<(Vec<u8>, Option<String>)> = loop {
        let existing: Option<(Vec<u8>, Option<String>)> = sqlx::query_as(
            "select digest, grp from entries where cache = $1 and key = $2 for update",
        )
        .bind(cache)
        .bind(k)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(old) = existing {
            sqlx::query(
                "update entries set digest = $3, size = $4, fetched_at = $5, last_used = $6, \
                 etag = $7, last_modified = $8, header_names = $9, header_values = $10, \
                 grp = $11 where cache = $1 and key = $2",
            )
            .bind(cache)
            .bind(k)
            .bind(row.digest.as_slice())
            .bind(row.size)
            .bind(row.fetched_at)
            .bind(row.last_used)
            .bind(row.etag.as_deref())
            .bind(row.last_modified.as_deref())
            .bind(&row.names)
            .bind(&row.values)
            .bind(row.group.as_deref())
            .execute(&mut *conn)
            .await?;
            break Some(old);
        }
        let inserted = sqlx::query(
            "insert into entries (cache, key, digest, size, fetched_at, last_used, etag, \
             last_modified, header_names, header_values, grp) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
             on conflict (cache, key) do nothing",
        )
        .bind(cache)
        .bind(k)
        .bind(row.digest.as_slice())
        .bind(row.size)
        .bind(row.fetched_at)
        .bind(row.last_used)
        .bind(row.etag.as_deref())
        .bind(row.last_modified.as_deref())
        .bind(&row.names)
        .bind(&row.values)
        .bind(row.group.as_deref())
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if inserted == 1 {
            break None;
        }
    };
    let new = row.digest;
    let group = row.group.as_deref();
    match old {
        // A renewal: the same blob and group, so the counts stay; its last use may only rise.
        Some((old, old_group))
            if old.as_slice() == new.as_slice() && old_group.as_deref() == group =>
        {
            sqlx::query("update blobs set last_used = greatest(last_used, $2) where digest = $1")
                .bind(new.as_slice())
                .bind(row.last_used)
                .execute(&mut *conn)
                .await?;
            Ok(())
        }
        old => {
            let mut deltas = Deltas::default();
            let old = old
                .map(|(old, old_group)| Ok::<_, Error>((*digest(&old)?.as_bytes(), old_group)))
                .transpose()?;
            // Blob rows in digest order; the same blob in another group is added first, then
            // given up, so its row is locked once and its count never touches zero.
            let mut steps = vec![(new, true, row.group.clone())];
            if let Some((old, old_group)) = old {
                steps.push((old, false, old_group));
            }
            steps.sort_by_key(|(blob, add, _)| (*blob, !*add));
            for (blob, add, step_group) in steps {
                let step_group = step_group.as_deref();
                if add {
                    add_ref(
                        conn,
                        &blob,
                        row.size,
                        row.last_used,
                        (cache, step_group),
                        &mut deltas,
                    )
                    .await?;
                } else {
                    remove_refs(
                        conn,
                        &blob,
                        1,
                        (cache, step_group),
                        row.fetched_at,
                        &mut deltas,
                    )
                    .await?;
                }
            }
            deltas.apply(conn).await
        }
    }
}

/// Records an entry only if its key has none: `insert_entry` in one transaction. Whether it did.
async fn insert_entry(conn: &mut PgConnection, key: &EntryKey, row: &Row) -> Result<bool, Fail> {
    let cache = key.cache.as_str();
    let inserted = sqlx::query(
        "insert into entries (cache, key, digest, size, fetched_at, last_used, etag, \
         last_modified, header_names, header_values, grp) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         on conflict (cache, key) do nothing",
    )
    .bind(cache)
    .bind(key.key.as_str())
    .bind(row.digest.as_slice())
    .bind(row.size)
    .bind(row.fetched_at)
    .bind(row.last_used)
    .bind(row.etag.as_deref())
    .bind(row.last_modified.as_deref())
    .bind(&row.names)
    .bind(&row.values)
    .bind(row.group.as_deref())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(false);
    }
    let mut deltas = Deltas::default();
    add_ref(
        conn,
        &row.digest,
        row.size,
        row.last_used,
        (cache, row.group.as_deref()),
        &mut deltas,
    )
    .await?;
    deltas.apply(conn).await?;
    Ok(true)
}

/// One more reference to a blob, from an entry of `cache` in `group`: its record made if absent
/// (with the entry's size), its orphaned mark cleared, its last use raised; the cache's and the
/// group's counts follow.
async fn add_ref(
    conn: &mut PgConnection,
    blob: &[u8; 32],
    entry_size: i64,
    last_used: i64,
    (cache, group): (&str, Option<&str>),
    deltas: &mut Deltas,
) -> Result<(), Fail> {
    let blob_size = loop {
        let inserted: Option<i64> = sqlx::query_scalar(
            "insert into blobs (digest, size, refs, last_used, orphaned_at) \
             values ($1, $2, 1, $3, null) on conflict (digest) do nothing returning size",
        )
        .bind(blob.as_slice())
        .bind(entry_size)
        .bind(last_used)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(size) = inserted {
            deltas.total(blob, size);
            break size;
        }
        let existing: Option<(i64, Option<i64>)> =
            sqlx::query_as("select size, orphaned_at from blobs where digest = $1 for update")
                .bind(blob.as_slice())
                .fetch_optional(&mut *conn)
                .await?;
        // Forgotten between the two statements: insert it again.
        let Some((size, orphaned_at)) = existing else {
            continue;
        };
        if orphaned_at.is_some() {
            deltas.orphaned(blob, -size);
        }
        sqlx::query(
            "update blobs set refs = refs + 1, orphaned_at = null, \
             last_used = greatest(last_used, $2) where digest = $1",
        )
        .bind(blob.as_slice())
        .bind(last_used)
        .execute(&mut *conn)
        .await?;
        break size;
    };
    let count: i64 = sqlx::query_scalar(
        "insert into cache_blobs (cache, digest, count) values ($1, $2, 1) \
         on conflict (cache, digest) do update set count = cache_blobs.count + 1 returning count",
    )
    .bind(cache)
    .bind(blob.as_slice())
    .fetch_one(&mut *conn)
    .await?;
    deltas.cache(cache, blob, if count == 1 { blob_size } else { 0 }, 1);
    if let Some(group) = group {
        let count: i64 = sqlx::query_scalar(
            "insert into group_blobs (cache, grp, digest, count) values ($1, $2, $3, 1) \
             on conflict (cache, grp, digest) do update set count = group_blobs.count + 1 \
             returning count",
        )
        .bind(cache)
        .bind(group)
        .bind(blob.as_slice())
        .fetch_one(&mut *conn)
        .await?;
        deltas.group(
            cache,
            group,
            blob,
            if count == 1 { blob_size } else { 0 },
            1,
        );
    }
    Ok(())
}

/// `n` references fewer to a blob, from entries of `cache` in `group`; at zero it is orphaned at
/// `now`. The cache's and the group's counts follow.
async fn remove_refs(
    conn: &mut PgConnection,
    blob: &[u8; 32],
    n: i64,
    (cache, group): (&str, Option<&str>),
    now: i64,
    deltas: &mut Deltas,
) -> Result<(), Fail> {
    let changed: Option<(i64, i64)> = sqlx::query_as(
        "update blobs set refs = refs - $2, \
         orphaned_at = case when refs = $2 then $3 else orphaned_at end \
         where digest = $1 returning refs, size",
    )
    .bind(blob.as_slice())
    .bind(n)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((refs, blob_size)) = changed else {
        return Err(corrupt("an entry refers to a blob with no record").into());
    };
    if refs == 0 {
        deltas.orphaned(blob, blob_size);
    }
    let left: Option<i64> = sqlx::query_scalar(
        "with gone as (delete from cache_blobs where cache = $1 and digest = $2 and count = $3 \
                       returning 0::bigint as count), \
              kept as (update cache_blobs set count = count - $3 \
                       where cache = $1 and digest = $2 and count > $3 returning count) \
         select count from gone union all select count from kept",
    )
    .bind(cache)
    .bind(blob.as_slice())
    .bind(n)
    .fetch_optional(&mut *conn)
    .await?;
    match left {
        None => return Err(corrupt("a cache's count of a blob it refers to is too small").into()),
        Some(0) => deltas.cache(cache, blob, -blob_size, -n),
        Some(_) => deltas.cache(cache, blob, 0, -n),
    }
    let Some(group) = group else {
        return Ok(());
    };
    let left: Option<i64> = sqlx::query_scalar(
        "with gone as (delete from group_blobs \
                       where cache = $1 and grp = $2 and digest = $3 and count = $4 \
                       returning 0::bigint as count), \
              kept as (update group_blobs set count = count - $4 \
                       where cache = $1 and grp = $2 and digest = $3 and count > $4 \
                       returning count) \
         select count from gone union all select count from kept",
    )
    .bind(cache)
    .bind(group)
    .bind(blob.as_slice())
    .bind(n)
    .fetch_optional(&mut *conn)
    .await?;
    match left {
        None => Err(corrupt("a group's count of a blob it refers to is too small").into()),
        Some(0) => {
            deltas.group(cache, group, blob, -blob_size, -n);
            Ok(())
        }
        Some(_) => {
            deltas.group(cache, group, blob, 0, -n);
            Ok(())
        }
    }
}

/// Raises last-used times: `touch` in one transaction, given the latest time per entry.
async fn touch(conn: &mut PgConnection, latest: &[(String, String, i64)]) -> Result<(), Fail> {
    let caches: Vec<&str> = latest.iter().map(|(c, _, _)| c.as_str()).collect();
    let keys: Vec<&str> = latest.iter().map(|(_, k, _)| k.as_str()).collect();

    // The entries, locked in order; a key with no entry is skipped.
    let found: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "select e.cache, e.key, e.digest from entries e \
         join unnest($1::text[], $2::text[]) as t(cache, key) \
           on e.cache = t.cache and e.key = t.key \
         order by e.cache, e.key for update of e",
    )
    .bind(&caches)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?;
    if found.is_empty() {
        return Ok(());
    }
    let at: HashMap<(&str, &str), i64> = latest
        .iter()
        .map(|(c, k, at)| ((c.as_str(), k.as_str()), *at))
        .collect();
    // Only the rows just locked: the update reads a later snapshot, in which an entry committed
    // since would match too, and be locked out of order (seen as deadlocks with evictions).
    let (locked_caches, locked_keys): (Vec<&str>, Vec<&str>) = found
        .iter()
        .map(|(c, k, _)| (c.as_str(), k.as_str()))
        .unzip();
    let locked_ats: Vec<i64> = found
        .iter()
        .map(|(c, k, _)| at[&(c.as_str(), k.as_str())])
        .collect();
    sqlx::query(
        "update entries e set last_used = t.at \
         from unnest($1::text[], $2::text[], $3::int8[]) as t(cache, key, at) \
         where e.cache = t.cache and e.key = t.key and t.at > e.last_used",
    )
    .bind(&locked_caches)
    .bind(&locked_keys)
    .bind(&locked_ats)
    .execute(&mut *conn)
    .await?;
    // Each blob to the latest touch of any of its entries.
    let mut blobs: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
    for ((_, _, digest), time) in found.iter().zip(&locked_ats) {
        let slot = blobs.entry(digest.clone()).or_insert(*time);
        *slot = (*slot).max(*time);
    }
    let (digests, times): (Vec<Vec<u8>>, Vec<i64>) = blobs.into_iter().unzip();
    sqlx::query("select 1 from blobs where digest = any($1) order by digest for update")
        .bind(&digests)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "update blobs b set last_used = t.at \
         from unnest($1::bytea[], $2::int8[]) as t(digest, at) \
         where b.digest = t.digest and t.at > b.last_used",
    )
    .bind(&digests)
    .bind(&times)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Drops entries, and every entry referring to the blobs: `evict` in one transaction. Returns the
/// entries dropped.
async fn evict(
    conn: &mut PgConnection,
    caches: &[String],
    keys: &[String],
    blobs: &[Vec<u8>],
    now: i64,
) -> Result<Vec<EntryKey>, Fail> {
    // Every entry to drop, locked in order: the victims, and whoever refers to a victim blob.
    let dropped: Vec<Dropped> = sqlx::query_as(
        "select e.cache, e.key, e.digest, e.grp from entries e \
         where (e.cache, e.key) in (select * from unnest($1::text[], $2::text[])) \
            or e.digest = any($3) \
         order by e.cache, e.key for update of e",
    )
    .bind(caches)
    .bind(keys)
    .bind(blobs)
    .fetch_all(&mut *conn)
    .await?;
    if dropped.is_empty() {
        return Ok(Vec::new());
    }
    let (gone_caches, gone_keys): (Vec<&str>, Vec<&str>) = dropped
        .iter()
        .map(|(c, k, _, _)| (c.as_str(), k.as_str()))
        .unzip();
    sqlx::query(
        "delete from entries e using unnest($1::text[], $2::text[]) as t(cache, key) \
         where e.cache = t.cache and e.key = t.key",
    )
    .bind(&gone_caches)
    .bind(&gone_keys)
    .execute(&mut *conn)
    .await?;
    lose_refs(conn, &dropped, now).await?;
    dropped
        .into_iter()
        .map(|(cache, key, _, _)| {
            Ok(EntryKey {
                cache: cache_name(&cache)?,
                key: CacheKey::new(key),
            })
        })
        .collect::<Result<_>>()
        .map_err(Fail::Api)
}

/// An entry an eviction drops: cache, key, digest, group.
type Dropped = (String, String, Vec<u8>, Option<String>);

/// The references the dropped entries held, given up: each blob's count and each cache's and
/// group's count of it, orphaning blobs at `now` and moving the sizes and objects.
#[expect(
    clippy::too_many_lines,
    reason = "three counts given up in bulk, each checked, in the lock order"
)]
async fn lose_refs(conn: &mut PgConnection, dropped: &[Dropped], now: i64) -> Result<(), Fail> {
    // References lost per blob, per cache and blob, and per group and blob.
    let mut per_blob: BTreeMap<[u8; 32], i64> = BTreeMap::new();
    let mut per_cache: BTreeMap<([u8; 32], String), i64> = BTreeMap::new();
    let mut per_group: BTreeMap<([u8; 32], String, String), i64> = BTreeMap::new();
    let mut deltas = Deltas::default();
    for (cache, _, blob, group) in dropped {
        let blob = *digest(blob)?.as_bytes();
        *per_blob.entry(blob).or_default() += 1;
        *per_cache.entry((blob, cache.clone())).or_default() += 1;
        deltas.cache(cache, &blob, 0, -1);
        if let Some(group) = group {
            *per_group
                .entry((blob, cache.clone(), group.clone()))
                .or_default() += 1;
            deltas.group(cache, group, &blob, 0, -1);
        }
    }
    let digests: Vec<&[u8]> = per_blob.keys().map(<[u8; 32]>::as_slice).collect();
    let counts: Vec<i64> = per_blob.values().copied().collect();
    sqlx::query("select 1 from blobs where digest = any($1) order by digest for update")
        .bind(&digests)
        .execute(&mut *conn)
        .await?;
    let changed: Vec<(Vec<u8>, i64, i64)> = sqlx::query_as(
        "update blobs b set refs = b.refs - t.n, \
         orphaned_at = case when b.refs = t.n then $3 else b.orphaned_at end \
         from unnest($1::bytea[], $2::int8[]) as t(digest, n) \
         where b.digest = t.digest returning b.digest, b.refs, b.size",
    )
    .bind(&digests)
    .bind(&counts)
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    if changed.len() != per_blob.len() {
        return Err(corrupt("an entry refers to a blob with no record").into());
    }
    let mut sizes = HashMap::new();
    for (blob, refs, blob_size) in &changed {
        if *refs == 0 {
            deltas.orphaned(blob, *blob_size);
        }
        sizes.insert(blob.clone(), *blob_size);
    }
    let cb_caches: Vec<&str> = per_cache.keys().map(|(_, c)| c.as_str()).collect();
    let cb_digests: Vec<&[u8]> = per_cache.keys().map(|(d, _)| d.as_slice()).collect();
    let cb_counts: Vec<i64> = per_cache.values().copied().collect();
    let cb: Vec<(bool, String, Vec<u8>)> = sqlx::query_as(
        "with t as (select * from unnest($1::text[], $2::bytea[], $3::int8[]) \
                    as t(cache, digest, n)), \
              gone as (delete from cache_blobs c using t \
                       where c.cache = t.cache and c.digest = t.digest and c.count = t.n \
                       returning c.cache, c.digest), \
              kept as (update cache_blobs c set count = c.count - t.n from t \
                       where c.cache = t.cache and c.digest = t.digest and c.count > t.n \
                       returning c.cache, c.digest) \
         select true, cache, digest from gone union all select false, cache, digest from kept",
    )
    .bind(&cb_caches)
    .bind(&cb_digests)
    .bind(&cb_counts)
    .fetch_all(&mut *conn)
    .await?;
    if cb.len() != per_cache.len() {
        return Err(corrupt("a cache's count of a blob it refers to is too small").into());
    }
    for (gone, cache, blob) in &cb {
        if *gone {
            let blob_size = sizes
                .get(blob)
                .copied()
                .ok_or_else(|| corrupt("a cache refers to a blob it has no count for"))?;
            deltas.cache(cache, blob, -blob_size, 0);
        }
    }
    if !per_group.is_empty() {
        let g_caches: Vec<&str> = per_group.keys().map(|(_, c, _)| c.as_str()).collect();
        let g_groups: Vec<&str> = per_group.keys().map(|(_, _, g)| g.as_str()).collect();
        let g_digests: Vec<&[u8]> = per_group.keys().map(|(d, _, _)| d.as_slice()).collect();
        let g_counts: Vec<i64> = per_group.values().copied().collect();
        let gb: Vec<(bool, String, String, Vec<u8>)> = sqlx::query_as(
            "with t as (select * from unnest($1::text[], $2::text[], $3::bytea[], $4::int8[]) \
                        as t(cache, grp, digest, n)), \
                  gone as (delete from group_blobs g using t \
                           where g.cache = t.cache and g.grp = t.grp and g.digest = t.digest \
                             and g.count = t.n \
                           returning g.cache, g.grp, g.digest), \
                  kept as (update group_blobs g set count = g.count - t.n from t \
                           where g.cache = t.cache and g.grp = t.grp and g.digest = t.digest \
                             and g.count > t.n \
                           returning g.cache, g.grp, g.digest) \
             select true, cache, grp, digest from gone \
             union all select false, cache, grp, digest from kept",
        )
        .bind(&g_caches)
        .bind(&g_groups)
        .bind(&g_digests)
        .bind(&g_counts)
        .fetch_all(&mut *conn)
        .await?;
        if gb.len() != per_group.len() {
            return Err(corrupt("a group's count of a blob it refers to is too small").into());
        }
        for (gone, cache, group, blob) in &gb {
            if *gone {
                let blob_size = sizes
                    .get(blob)
                    .copied()
                    .ok_or_else(|| corrupt("a group refers to a blob it has no count for"))?;
                deltas.group(cache, group, blob, -blob_size, 0);
            }
        }
    }
    deltas.apply(conn).await
}

async fn forget_orphan(conn: &mut PgConnection, blob: &[u8; 32]) -> Result<bool, Fail> {
    let forgotten: Option<i64> =
        sqlx::query_scalar("delete from blobs where digest = $1 and refs = 0 returning size")
            .bind(blob.as_slice())
            .fetch_optional(&mut *conn)
            .await?;
    let Some(blob_size) = forgotten else {
        return Ok(false);
    };
    let mut deltas = Deltas::default();
    deltas.total(blob, -blob_size);
    deltas.orphaned(blob, -blob_size);
    deltas.apply(conn).await?;
    Ok(true)
}

async fn adopt_orphans(
    conn: &mut PgConnection,
    digests: &[Vec<u8>],
    sizes: &[i64],
    now: i64,
) -> Result<u64, Fail> {
    let adopted: Vec<(Vec<u8>, i64)> = sqlx::query_as(
        "insert into blobs (digest, size, refs, last_used, orphaned_at) \
         select digest, size, 0, $3, $3 from unnest($1::bytea[], $2::int8[]) as t(digest, size) \
         order by digest on conflict (digest) do nothing returning digest, size",
    )
    .bind(digests)
    .bind(sizes)
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    let mut deltas = Deltas::default();
    for (blob, blob_size) in &adopted {
        deltas.total(blob, *blob_size);
        deltas.orphaned(blob, *blob_size);
    }
    deltas.apply(conn).await?;
    Ok(u64::try_from(adopted.len()).expect("a count fits in u64"))
}

impl MetadataStore for PgMetadataStore {
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        Box::pin(async move {
            let columns: Option<EntryColumns> = sqlx::query_as(
                "select digest, size, fetched_at, last_used, etag, last_modified, header_names, \
                 header_values, grp from entries where cache = $1 and key = $2",
            )
            .bind(key.cache.as_str())
            .bind(key.key.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
            columns.map(entry_of).transpose()
        })
    }

    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let row = Row::of(&entry)?;
            self.write(move |conn| {
                let (key, row) = (key.clone(), row.clone());
                Box::pin(async move { put_entry(conn, &key, &row).await })
            })
            .await
        })
    }

    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            let row = Row::of(&entry)?;
            self.write(move |conn| {
                let (key, row) = (key.clone(), row.clone());
                Box::pin(async move { insert_entry(conn, &key, &row).await })
            })
            .await
        })
    }

    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        self.paged(move |pool, cursor: Option<String>| {
            let (cache, prefix) = (cache.clone(), prefix.clone());
            Box::pin(async move {
                // Keys collate by bytes ("C"), so the ones with the prefix are together, from it
                // on: an index range, read until a key without it.
                let rows: Vec<KeyedEntryColumns> = sqlx::query_as(
                    "select key, digest, size, fetched_at, last_used, etag, last_modified, \
                         header_names, header_values, grp from entries \
                         where cache = $1 and key >= $2 and ($3::text is null or key > $3) \
                         order by key limit $4",
                )
                .bind(cache.as_str())
                .bind(prefix.as_str())
                .bind(cursor.as_deref())
                .bind(PAGE_LIMIT)
                .fetch_all(&pool)
                .await
                .map_err(db)?;
                let full = rows.len() == PAGE;
                let mut items = Vec::with_capacity(rows.len());
                for (
                    key,
                    digest_bytes,
                    stored,
                    fetched_at,
                    last_used,
                    etag,
                    last_modified,
                    names,
                    values,
                    group,
                ) in rows
                {
                    if !key.starts_with(prefix.as_str()) {
                        return Ok((items, None));
                    }
                    let entry = entry_of((
                        digest_bytes,
                        stored,
                        fetched_at,
                        last_used,
                        etag,
                        last_modified,
                        names,
                        values,
                        group,
                    ))?;
                    items.push((CacheKey::new(key), entry));
                }
                let next = full
                    .then(|| {
                        items
                            .last()
                            .map(|(key, _): &(CacheKey, Entry)| key.as_str().to_owned())
                    })
                    .flatten();
                Ok((items, next))
            })
        })
    }

    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            // The latest time per entry: one update each, however many times it was touched.
            let mut latest: BTreeMap<(String, String), i64> = BTreeMap::new();
            for touch in touches {
                let at = nanos(touch.at)?;
                let slot = latest
                    .entry((
                        touch.key.cache.as_str().to_owned(),
                        touch.key.key.as_str().to_owned(),
                    ))
                    .or_insert(at);
                *slot = (*slot).max(at);
            }
            if latest.is_empty() {
                return Ok(());
            }
            let latest: Arc<Vec<(String, String, i64)>> = Arc::new(
                latest
                    .into_iter()
                    .map(|((cache, key), at)| (cache, key, at))
                    .collect(),
            );
            self.write(move |conn| {
                let latest = Arc::clone(&latest);
                Box::pin(async move { touch(conn, &latest).await })
            })
            .await
        })
    }

    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        Box::pin(async move {
            let now = nanos(now)?;
            let (caches, keys): (Vec<String>, Vec<String>) = victims
                .entries
                .into_iter()
                .map(|key| (key.cache.as_str().to_owned(), key.key.as_str().to_owned()))
                .unzip();
            let blobs: Vec<Vec<u8>> = victims
                .blobs
                .iter()
                .map(|digest| digest.as_bytes().to_vec())
                .collect();
            if caches.is_empty() && blobs.is_empty() {
                return Ok(Vec::new());
            }
            let victims = Arc::new((caches, keys, blobs));
            self.write(move |conn| {
                let victims = Arc::clone(&victims);
                Box::pin(async move {
                    let (caches, keys, blobs) = &*victims;
                    evict(conn, caches, keys, blobs, now).await
                })
            })
            .await
        })
    }

    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        let before = match nanos(before) {
            Ok(before) => before,
            // Before the epoch nothing was orphaned; past 2262 everything was.
            Err(_) if before < UNIX_EPOCH => 0,
            Err(_) => i64::MAX,
        };
        self.paged(move |pool, cursor: Option<(i64, Vec<u8>)>| {
            Box::pin(async move {
                let (at, after) = cursor.unwrap_or((i64::MIN, Vec::new()));
                let rows: Vec<(i64, Vec<u8>, i64)> = sqlx::query_as(
                    "select orphaned_at, digest, size from blobs \
                     where orphaned_at is not null and orphaned_at < $1 \
                       and (orphaned_at, digest) > ($2, $3) \
                     order by orphaned_at, digest limit $4",
                )
                .bind(before)
                .bind(at)
                .bind(after)
                .bind(PAGE_LIMIT)
                .fetch_all(&pool)
                .await
                .map_err(db)?;
                let next = (rows.len() == PAGE)
                    .then(|| rows.last().map(|(at, blob, _)| (*at, blob.clone())))
                    .flatten();
                let items = rows
                    .into_iter()
                    .map(|(at, blob, stored)| {
                        Ok(Orphan {
                            digest: digest(&blob)?,
                            size: size(stored)?,
                            orphaned_at: time(at),
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok((items, next))
            })
        })
    }

    fn forget_orphan(&self, blob: Digest) -> BoxFuture<'_, Result<bool>> {
        Box::pin(
            self.write(move |conn| {
                Box::pin(async move { forget_orphan(conn, blob.as_bytes()).await })
            }),
        )
    }

    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        Box::pin(async move {
            if digests.is_empty() {
                return Ok(Vec::new());
            }
            let asked: Vec<&[u8]> = digests.iter().map(|d| d.as_bytes().as_slice()).collect();
            let known: Vec<Vec<u8>> =
                sqlx::query_scalar("select digest from blobs where digest = any($1)")
                    .bind(&asked)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db)?;
            let known: HashSet<Vec<u8>> = known.into_iter().collect();
            Ok(asked.iter().map(|d| known.contains(*d)).collect())
        })
    }

    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let now = nanos(now)?;
            // In digest order, once each.
            let blobs: BTreeMap<[u8; 32], u64> =
                blobs.into_iter().map(|(d, s)| (*d.as_bytes(), s)).collect();
            if blobs.is_empty() {
                return Ok(0);
            }
            let digests: Vec<Vec<u8>> = blobs.keys().map(|d| d.to_vec()).collect();
            let sizes: Vec<i64> = blobs
                .values()
                .map(|s| stored_size(*s))
                .collect::<Result<_>>()?;
            let adopted = Arc::new((digests, sizes));
            self.write(move |conn| {
                let adopted = Arc::clone(&adopted);
                Box::pin(async move { adopt_orphans(conn, &adopted.0, &adopted.1, now).await })
            })
            .await
        })
    }

    fn add_stats(&self, flush: StatsFlush) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (hour, day) = (secs(flush.hour)?, secs(flush.day)?);
            let mut rows = flush.rows;
            if rows.is_empty() {
                return Ok(());
            }
            // One lock order for every replica's flushes: the statement inserts the rows by key
            // (`order by`); sorted here too so the arrays bind the same way each time.
            rows.sort_by(|a, b| (&a.cache, &a.dimension).cmp(&(&b.cache, &b.dimension)));
            let columns = Arc::new(StatsColumns::of(&rows));
            self.write(move |conn| {
                let columns = Arc::clone(&columns);
                Box::pin(async move {
                    for (table, start) in [("stats_hourly", hour), ("stats_daily", day)] {
                        add_stats(conn, table, start, &columns).await?;
                    }
                    Ok(())
                })
            })
            .await
        })
    }

    fn stats(&self, query: StatsQuery) -> BoxFuture<'_, Result<Vec<StatsRow>>> {
        Box::pin(async move {
            let table = match query.period {
                Period::Hour => "stats_hourly",
                Period::Day => "stats_daily",
            };
            let (from, to) = (secs_or_bound(query.from), secs_or_bound(query.to) + 1);
            // Safe: the table and the columns are this file's constants; the values are bound.
            let rows: Vec<StatsColumnsRow> = sqlx::query_as(AssertSqlSafe(format!(
                "select start, cache, kind, name, array[{counts}], storage_bytes from {table} \
                 where start >= $1 and start < $2 and ($3::text is null or cache = $3) \
                 and ($4::text is null or kind = $4) and ($5::text is null or name = $5) \
                 order by start, cache, kind, name",
                counts = STATS_COUNTS.join(", ")
            )))
            .bind(from)
            .bind(to)
            .bind(query.cache.as_ref().map(CacheName::as_str))
            .bind(query.kind.map(cachedaddy_api::DimensionKind::as_str))
            .bind(query.name.as_deref())
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let row = stats_row(row)?;
                if query.matches(&row) {
                    out.push(row);
                }
            }
            Ok(out)
        })
    }

    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let (hours, days) = (secs_or_bound(hours_before), secs_or_bound(days_before));
            self.write(move |conn| {
                Box::pin(async move {
                    let mut pruned = 0;
                    for (table, before) in [("stats_hourly", hours), ("stats_daily", days)] {
                        // Safe: the table is one of two constants.
                        let delete = format!("delete from {table} where start < $1");
                        pruned += sqlx::query(AssertSqlSafe(delete))
                            .bind(before)
                            .execute(&mut *conn)
                            .await?
                            .rows_affected();
                    }
                    Ok(pruned)
                })
            })
            .await
        })
    }

    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<cachedaddy_api::Bytes>>> {
        Box::pin(async move {
            let value: Option<(Vec<u8>,)> =
                sqlx::query_as("select value from state where key = $1")
                    .bind(key.as_str())
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(db)?;
            Ok(value.map(|(value,)| cachedaddy_api::Bytes::from(value)))
        })
    }

    fn put_state(&self, key: String, value: cachedaddy_api::Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            sqlx::query(
                "insert into state (key, value) values ($1, $2) \
                 on conflict (key) do update set value = excluded.value",
            )
            .bind(key.as_str())
            .bind(value.as_ref())
            .execute(&self.pool)
            .await
            .map_err(db)?;
            Ok(())
        })
    }

    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let objects: i64 = sqlx::query_scalar(
                "select coalesce(sum(objects), 0)::bigint from cache_sizes where cache = $1",
            )
            .bind(cache.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            size(objects)
        })
    }

    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        Box::pin(async move {
            // The shards summed per group, every group of the cache (or of all) ranked: an
            // admin call, never on a request's path.
            let column = match order {
                UsageOrder::Bytes => "bytes",
                UsageOrder::Objects => "objects",
            };
            let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(AssertSqlSafe(format!(
                "select cache, grp, sum(size)::bigint bytes, sum(objects)::bigint objects \
                 from group_sizes where $1::text is null or cache = $1 \
                 group by cache, grp having sum(objects) > 0 \
                 order by {column} desc, cache, grp limit $2"
            )))
            .bind(cache.as_ref().map(CacheName::as_str))
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            rows.into_iter().map(group_usage_of).collect()
        })
    }

    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        Box::pin(async move {
            let caches: Vec<&str> = groups.iter().map(|(c, _)| c.as_str()).collect();
            let names: Vec<&str> = groups.iter().map(|(_, g)| g.as_str()).collect();
            let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
                "select g.cache, g.grp, sum(g.size)::bigint, sum(g.objects)::bigint \
                 from group_sizes g join unnest($1::text[], $2::text[]) with ordinality \
                   as t(cache, grp, n) on g.cache = t.cache and g.grp = t.grp \
                 group by g.cache, g.grp, t.n having sum(g.objects) > 0 order by t.n",
            )
            .bind(&caches)
            .bind(&names)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            rows.into_iter().map(group_usage_of).collect()
        })
    }

    fn memory(&self) -> u64 {
        self.memory
    }
}

fn group_usage_of(
    (cache, group, bytes, objects): (String, String, i64, i64),
) -> Result<GroupUsage> {
    Ok(GroupUsage {
        cache: cache_name(&cache)?,
        group,
        bytes: size(bytes)?,
        objects: size(objects)?,
    })
}

/// A bucket's start as stored: whole seconds since the Unix epoch.
fn secs(time: SystemTime) -> Result<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .ok_or_else(|| Error::Invalid(format!("{time:?} is outside the stored range")))
}

/// A query's bound in seconds, clamped to the stored range.
fn secs_or_bound(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX - 1)
    })
}

/// A count as stored (`bigint`): one past its range saturates.
fn stored_count(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// A flush's rows as one array per column, for one `unnest`.
struct StatsColumns {
    caches: Vec<String>,
    kinds: Vec<&'static str>,
    names: Vec<String>,
    counts: [Vec<i64>; 12],
    storage: Vec<Option<i64>>,
}

impl StatsColumns {
    fn of(rows: &[StatsRow]) -> Self {
        let mut counts: [Vec<i64>; 12] = std::array::from_fn(|_| Vec::with_capacity(rows.len()));
        for row in rows {
            for (column, count) in counts.iter_mut().zip(row.counts.counts()) {
                column.push(stored_count(count));
            }
        }
        Self {
            caches: rows.iter().map(|r| r.cache.as_str().to_owned()).collect(),
            kinds: rows.iter().map(|r| r.dimension.kind().as_str()).collect(),
            names: rows.iter().map(|r| r.dimension.name().to_owned()).collect(),
            counts,
            storage: rows
                .iter()
                .map(|r| r.counts.storage_bytes.map(stored_count))
                .collect(),
        }
    }
}

/// The stats columns, as the `add_stats` statement names them, in `StatsCounts::counts` order.
const STATS_COUNTS: [&str; 12] = [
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

/// Adds a flush's rows to one table's bucket at `start`: one statement, rows in key order.
async fn add_stats(
    conn: &mut PgConnection,
    table: &str,
    start: i64,
    columns: &StatsColumns,
) -> Result<(), Fail> {
    let counts = STATS_COUNTS.join(", ");
    let arrays = (0..STATS_COUNTS.len())
        .map(|i| format!("${}::int8[]", i + 5))
        .collect::<Vec<_>>()
        .join(", ");
    let sums = STATS_COUNTS
        .iter()
        .map(|c| format!("{c} = s.{c} + excluded.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let statement = format!(
        "insert into {table} as s (start, cache, kind, name, {counts}, storage_bytes) \
         select $1, t.* from unnest($2::text[], $3::text[], $4::text[], {arrays}, $17::int8[]) \
         as t order by 2, 3, 4 \
         on conflict (start, cache, kind, name) do update set {sums}, \
         storage_bytes = coalesce(excluded.storage_bytes, s.storage_bytes)"
    );
    // Safe: the table and the columns are this file's constants; the values are bound.
    let mut query = sqlx::query(AssertSqlSafe(statement))
        .bind(start)
        .bind(&columns.caches)
        .bind(&columns.kinds)
        .bind(&columns.names);
    for column in &columns.counts {
        query = query.bind(column);
    }
    query.bind(&columns.storage).execute(&mut *conn).await?;
    Ok(())
}

/// A stats row as selected: the key, the counts in `STATS_COUNTS` order, the storage level.
type StatsColumnsRow = (i64, String, String, String, Vec<i64>, Option<i64>);

fn stats_row(row: StatsColumnsRow) -> Result<StatsRow> {
    let count = |n: i64| u64::try_from(n).map_err(|_| corrupt("a stats count is negative"));
    let (start, cache, kind, name, stored, storage) = row;
    let mut counts = [0; 12];
    if stored.len() != counts.len() {
        return Err(corrupt("a stats row has the wrong number of counts"));
    }
    for (count_slot, n) in counts.iter_mut().zip(stored) {
        *count_slot = count(n)?;
    }
    Ok(StatsRow {
        start: UNIX_EPOCH + Duration::from_secs(count(start)?),
        cache: CacheName::new(&cache).map_err(|_| corrupt("a stored cache name is invalid"))?,
        dimension: Dimension::from_stored(&kind, &name)
            .ok_or_else(|| corrupt("a stats row has an unknown kind"))?,
        counts: StatsCounts::from_counts(counts, storage.map(count).transpose()?),
    })
}

impl EvictionView for PgMetadataStore {
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let total: i64 = sqlx::query_scalar(
                "select coalesce(sum(size), 0)::bigint from cache_sizes where cache = $1",
            )
            .bind(cache.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            size(total)
        })
    }

    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let total: i64 =
                sqlx::query_scalar("select coalesce(sum(total), 0)::bigint from sizes")
                    .fetch_one(&self.pool)
                    .await
                    .map_err(db)?;
            size(total)
        })
    }

    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let orphaned: i64 =
                sqlx::query_scalar("select coalesce(sum(orphaned), 0)::bigint from sizes")
                    .fetch_one(&self.pool)
                    .await
                    .map_err(db)?;
            size(orphaned)
        })
    }

    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        self.paged(move |pool, cursor: Option<(i64, String)>| {
            let cache = cache.clone();
            Box::pin(async move {
                let (at, after) = cursor.unwrap_or((i64::MIN, String::new()));
                let rows: Vec<(String, Vec<u8>, i64, i64)> = sqlx::query_as(
                    "select key, digest, size, last_used from entries \
                     where cache = $1 and (cache, last_used, key) > ($1, $2, $3) \
                     order by cache, last_used, key limit $4",
                )
                .bind(cache.as_str())
                .bind(at)
                .bind(after)
                .bind(PAGE_LIMIT)
                .fetch_all(&pool)
                .await
                .map_err(db)?;
                let next = (rows.len() == PAGE)
                    .then(|| rows.last().map(|(key, _, _, at)| (*at, key.clone())))
                    .flatten();
                let items = rows
                    .into_iter()
                    .map(|(key, blob, stored, last_used)| {
                        Ok(EntrySummary {
                            key: EntryKey {
                                cache: cache.clone(),
                                key: CacheKey::new(key),
                            },
                            digest: digest(&blob)?,
                            size: size(stored)?,
                            last_used: time(last_used),
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok((items, next))
            })
        })
    }

    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        Box::pin(async move {
            let names: Vec<String> = sqlx::query_scalar(
                "select distinct cache from entries where digest = $1 order by cache",
            )
            .bind(blob.as_bytes().as_slice())
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            names.iter().map(|name| cache_name(name)).collect()
        })
    }

    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        self.paged(|pool, cursor: Option<(i64, Vec<u8>)>| {
            Box::pin(async move {
                let (at, after) = cursor.unwrap_or((i64::MIN, Vec::new()));
                let rows: Vec<(Vec<u8>, i64, i64)> = sqlx::query_as(
                    "select digest, size, last_used from blobs \
                     where refs > 0 and (last_used, digest) > ($1, $2) \
                     order by last_used, digest limit $3",
                )
                .bind(at)
                .bind(after)
                .bind(PAGE_LIMIT)
                .fetch_all(&pool)
                .await
                .map_err(db)?;
                let next = (rows.len() == PAGE)
                    .then(|| rows.last().map(|(blob, _, at)| (*at, blob.clone())))
                    .flatten();
                let items = rows
                    .into_iter()
                    .map(|(blob, stored, last_used)| {
                        Ok(BlobSummary {
                            digest: digest(&blob)?,
                            size: size(stored)?,
                            last_used: time(last_used),
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok((items, next))
            })
        })
    }
}

/// Every count the store keeps, recomputed from the entries and blob records, against what it
/// keeps: empty when they agree. For tests of concurrency, and a check an operator can run.
///
/// # Errors
///
/// The server's error.
pub async fn check_counts(pool: &PgPool) -> Result<Vec<String>> {
    let checks = [
        (
            "blobs whose reference count is not their number of entries",
            "select count(*) from blobs b \
             left join (select digest, count(*) n from entries group by digest) e using (digest) \
             where b.refs <> coalesce(e.n, 0)",
        ),
        (
            "entries whose blob has no record",
            "select count(*) from entries e where not exists \
             (select 1 from blobs b where b.digest = e.digest)",
        ),
        (
            "cache_blobs rows that are not each cache's count of each blob",
            "select count(*) from (select cache, digest, count(*) n from entries \
             group by cache, digest) e full join cache_blobs c using (cache, digest) \
             where e.n is distinct from c.count",
        ),
        (
            "caches whose size is not the sum of their distinct blobs",
            "select count(*) from (select c.cache, sum(b.size) s from cache_blobs c \
             join blobs b using (digest) group by c.cache) w full join \
             (select cache, sum(size) s from cache_sizes group by cache having sum(size) <> 0) k \
             using (cache) where w.s is distinct from k.s",
        ),
        (
            "group_blobs rows that are not each group's count of each blob",
            "select count(*) from (select cache, grp, digest, count(*) n from entries \
             where grp is not null group by cache, grp, digest) e \
             full join group_blobs g using (cache, grp, digest) where e.n is distinct from g.count",
        ),
        (
            "groups whose size or objects are not the sums of their distinct blobs and entries",
            "select count(*) from (select g.cache, g.grp, sum(b.size) s from group_blobs g \
             join blobs b using (digest) group by g.cache, g.grp) w \
             full join (select cache, grp, count(*) n from entries where grp is not null \
                        group by cache, grp) e using (cache, grp) \
             full join (select cache, grp, sum(size) s, sum(objects) n from group_sizes \
                        group by cache, grp having sum(objects) <> 0 or sum(size) <> 0) k \
             using (cache, grp) where w.s is distinct from k.s or e.n is distinct from k.n",
        ),
        (
            "caches whose objects are not their number of entries",
            "select count(*) from (select cache, count(*) n from entries group by cache) e \
             full join (select cache, sum(objects) n from cache_sizes group by cache \
                        having sum(objects) <> 0) k using (cache) where e.n is distinct from k.n",
        ),
        (
            "a total that is not the sum of every blob",
            "select count(*) from (select coalesce(sum(total), 0) t, coalesce(sum(orphaned), 0) o \
             from sizes) k, (select coalesce(sum(size), 0) t, \
             coalesce(sum(size) filter (where refs = 0), 0) o from blobs) w \
             where k.t <> w.t or k.o <> w.o",
        ),
    ];
    let mut wrong = Vec::new();
    for (what, query) in checks {
        let count: i64 = sqlx::query_scalar(query)
            .fetch_one(pool)
            .await
            .map_err(db)?;
        if count != 0 {
            wrong.push(format!("{count} {what}"));
        }
    }
    Ok(wrong)
}
