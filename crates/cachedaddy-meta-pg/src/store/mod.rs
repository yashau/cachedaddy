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
//! A budget's advisory lock (`budgets.rs`) is taken by a transaction that takes no other lock.
//! A deadlock (40P01) or a serialization failure (40001), which this order should make
//! impossible, is still retried, up to five times.
//!
//! **Counters in shards.** A blob's bytes count in shard `digest[0] % 16` of `sizes` and of its
//! caches' `cache_sizes` and groups' `group_sizes`, and an entry counts as an object in the shard
//! of its blob, so commits of different blobs rarely wait on one counter row (the layers of one
//! image, the files of one package, committed at once); a reader sums the shards.

mod availability;
mod budgets;
mod counters;
mod entries;
mod eviction;
mod refs;
mod stats;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BoxFuture, BoxStream, BudgetGrant, BudgetTake, CacheKey, CacheName, Digest, Entry, EntryKey,
    Error, GroupUsage, MetadataStore, Orphan, Period, Result, StatsFlush, StatsQuery, StatsRow,
    Touch, UsageOrder, Victims,
};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use crate::paged::{PAGE, PAGE_LIMIT, Page, Paged};
use crate::{Connection, connect, db};

pub use counters::check_counts;
use entries::{EntryColumns, KeyedEntryColumns, Row, entry_of, insert_entry, put_entry, touch};
use eviction::{adopt_orphans, evict, forget_orphan};
use stats::{
    STATS_COUNTS, StatsColumns, StatsColumnsRow, add_stats, secs, secs_or_bound, stats_row,
};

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
    /// Whether PostgreSQL answers, as the calls find it.
    availability: availability::Availability,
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
            availability: availability::Availability::default(),
        })
    }

    /// The pool, for the dump and for tests.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Runs `op` in a transaction and commits it, trying again from the start (`op` is called
    /// afresh) when PostgreSQL aborts it for a deadlock or a serialization failure. Whether it
    /// reached the server updates the store's condition.
    async fn write<T, F>(&self, op: F) -> Result<T>
    where
        F: for<'c> FnMut(&'c mut PgConnection) -> BoxFuture<'c, Result<T, Fail>>,
    {
        let result = self.attempts(op).await;
        self.availability.saw(result)
    }

    /// [`Self::write`]'s transaction and its tries.
    async fn attempts<T, F>(&self, mut op: F) -> Result<T>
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

impl MetadataStore for PgMetadataStore {
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        Box::pin(async move {
            let columns: Option<EntryColumns> = self.availability.saw(
                sqlx::query_as(
                    "select digest, size, fetched_at, last_used, etag, last_modified, \
                     header_names, header_values, grp from entries where cache = $1 and key = $2",
                )
                .bind(key.cache.as_str())
                .bind(key.key.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db),
            )?;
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

    fn stats_start(
        &self,
        period: Period,
        cache: Option<CacheName>,
    ) -> BoxFuture<'_, Result<Option<SystemTime>>> {
        Box::pin(async move {
            let table = match period {
                Period::Hour => "stats_hourly",
                Period::Day => "stats_daily",
            };
            // The primary key starts with `start`, so the minimum is read off the index's start.
            // Safe: the table is one of two constants; the cache is bound.
            let start: Option<i64> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select min(start) from {table} \
                 where kind = 'cache' and ($1::text is null or cache = $1)"
            )))
            .bind(cache.as_ref().map(CacheName::as_str))
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            start
                .map(|secs| {
                    u64::try_from(secs)
                        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
                        .map_err(|_| corrupt("a stats bucket before 1970"))
                })
                .transpose()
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

    fn take_budget(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>> {
        Box::pin(async move { budgets::take_budget(&self.pool, take).await.map(Some) })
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

    /// `select 1`: the server reachable and the role accepted. It updates the condition, as
    /// every lookup and write does.
    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let reached = sqlx::query("select 1")
                .execute(&self.pool)
                .await
                .map(|_| ())
                .map_err(db);
            self.availability.saw(reached)
        })
    }

    /// In service while PostgreSQL answers ([`availability`]): out from a lookup, a write or a
    /// probe that could not reach it, back from the next that did.
    fn condition(&self) -> cachedaddy_api::MetadataCondition {
        self.availability.condition()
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
