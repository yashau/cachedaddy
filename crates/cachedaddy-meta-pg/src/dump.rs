//! The portable dump (`cachedaddy_api::dump`) for PostgreSQL: the same JSON Lines every backend
//! writes, so a dump moves between redb and PostgreSQL both ways.
//!
//! **Export** reads one snapshot (a `repeatable read`, read-only transaction), so it is
//! consistent even while servers use the store; blobs in digest order, entries in (cache, key)
//! order, state documents by key, then hourly and daily stats rows by (start, cache, kind,
//! name), all by bytes, as redb lists them: the same store exports to the same dump from either
//! backend.
//!
//! **Import** makes a new store: the schema is created or migrated, then everything happens in
//! one transaction that first locks the tables against writers and refuses a store that holds
//! anything. The counts and indexes are derived from the entries at the end, as redb's import
//! derives them; a failed import leaves the store as empty as it found it.

use std::collections::HashSet;
use std::io::{BufRead, BufWriter, Write};
use std::pin::Pin;
use std::time::SystemTime;

use cachedaddy_api::dump::{
    Counts, DumpBlob, DumpEntry, DumpReader, DumpState, DumpStats, DumpWriter, Record,
};
use cachedaddy_api::{CacheKey, Dimension, Error, Period, Result, StatsCounts, Stream};
use sqlx::{PgConnection, PgPool};

use crate::store::{cache_name, digest, nanos, size, stored_size};
use crate::{Connection, connect, db};

/// Records sent to the server at a time during an import.
const IMPORT_BATCH: usize = 4096;

/// Writes the store `connection` names as a dump to `out` (blocking writes, so call it where
/// that is fine: the command line). The store is opened (and migrated) like a server's.
///
/// # Errors
///
/// If the store cannot be opened, or reading or writing fails.
pub async fn export(connection: &Connection, out: impl Write) -> Result<Counts> {
    let pool = connect(connection).await?;
    export_from(&pool, out).await
}

/// Writes the store on `pool` as a dump.
///
/// # Errors
///
/// If reading or writing fails.
pub async fn export_from(pool: &PgPool, out: impl Write) -> Result<Counts> {
    let mut dump = DumpWriter::new(BufWriter::new(out))?;
    let mut tx = pool.begin().await.map_err(db)?;
    sqlx::query("set transaction isolation level repeatable read, read only")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    {
        let mut blobs = sqlx::query_as::<_, (Vec<u8>, i64, i64, Option<i64>)>(
            "select digest, size, last_used, orphaned_at from blobs order by digest",
        )
        .fetch(&mut *tx);
        while let Some(row) = next(&mut blobs).await {
            let (blob, stored, last_used, orphaned_at) = row.map_err(db)?;
            dump.blob(&DumpBlob {
                digest: digest(&blob)?,
                size: size(stored)?,
                last_used_ns: ns(last_used)?,
                orphaned_at_ns: orphaned_at.map(ns).transpose()?,
            })?;
        }
    }
    {
        type Columns = (
            String,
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
        let mut entries = sqlx::query_as::<_, Columns>(
            "select cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
             header_names, header_values, grp from entries order by cache, key",
        )
        .fetch(&mut *tx);
        while let Some(row) = next(&mut entries).await {
            let (
                cache,
                key,
                blob,
                stored,
                fetched_at,
                last_used,
                etag,
                last_modified,
                names,
                values,
                group,
            ) = row.map_err(db)?;
            dump.entry(DumpEntry {
                cache: cache_name(&cache)?,
                key: CacheKey::new(key),
                digest: digest(&blob)?,
                size: size(stored)?,
                headers: names.into_iter().zip(values).collect(),
                etag,
                last_modified,
                fetched_at_ns: ns(fetched_at)?,
                last_used_ns: ns(last_used)?,
                group,
            })?;
        }
    }
    {
        let mut state =
            sqlx::query_as::<_, (String, Vec<u8>)>("select key, value from state order by key")
                .fetch(&mut *tx);
        while let Some(row) = next(&mut state).await {
            let (key, value) = row.map_err(db)?;
            dump.state(&DumpState { key, value })?;
        }
    }
    for (period, table) in [(Period::Hour, "stats_hourly"), (Period::Day, "stats_daily")] {
        let query = format!(
            "select start, cache, kind, name, requests, hits, misses, revalidated, stale, \
             coalesced, negative, errors, bytes_served, upstream_bytes, upstream_errors, \
             evictions, storage_bytes from {table} order by start, cache, kind, name"
        );
        let mut rows =
            sqlx::query_as::<_, StatsColumns>(sqlx::AssertSqlSafe(query)).fetch(&mut *tx);
        while let Some(row) = next(&mut rows).await {
            dump.stats(&stats_of(period, &row.map_err(db)?)?)?;
        }
    }
    tx.commit().await.map_err(db)?;
    dump.finish()
}

/// A stats row's columns, in the order the export selects them.
#[derive(sqlx::FromRow)]
struct StatsColumns {
    start: i64,
    cache: String,
    kind: String,
    name: String,
    requests: i64,
    hits: i64,
    misses: i64,
    revalidated: i64,
    stale: i64,
    coalesced: i64,
    negative: i64,
    errors: i64,
    bytes_served: i64,
    upstream_bytes: i64,
    upstream_errors: i64,
    evictions: i64,
    storage_bytes: Option<i64>,
}

fn stats_of(period: Period, row: &StatsColumns) -> Result<DumpStats> {
    let count = |stored: i64| {
        u64::try_from(stored).map_err(|_| crate::store::corrupt("a negative stats count"))
    };
    Ok(DumpStats {
        period,
        start_s: u64::try_from(row.start)
            .map_err(|_| crate::store::corrupt("a stats bucket before 1970"))?,
        cache: cache_name(&row.cache)?,
        dimension: Dimension::from_stored(&row.kind, &row.name)
            .ok_or_else(|| crate::store::corrupt("a stats row of an unknown kind"))?,
        counts: StatsCounts::from_counts(
            [
                count(row.requests)?,
                count(row.hits)?,
                count(row.misses)?,
                count(row.revalidated)?,
                count(row.stale)?,
                count(row.coalesced)?,
                count(row.negative)?,
                count(row.errors)?,
                count(row.bytes_served)?,
                count(row.upstream_bytes)?,
                count(row.upstream_errors)?,
                count(row.evictions)?,
            ],
            row.storage_bytes.map(count).transpose()?,
        ),
    })
}

/// The next item of a stream.
async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

fn ns(stored: i64) -> Result<u64> {
    u64::try_from(stored).map_err(|_| crate::store::corrupt("a time before 1970"))
}

/// A dump time as stored.
fn stored_ns(dumped: u64, number: usize) -> Result<i64> {
    i64::try_from(dumped).map_err(|_| {
        Error::Invalid(format!(
            "dump line {number}: a time after 2262, which PostgreSQL stores cannot hold"
        ))
    })
}

/// Reads the dump `input` into the store `connection` names, which must hold nothing (blocking
/// reads, so call it where that is fine: the command line).
///
/// # Errors
///
/// [`Error::Invalid`] if the store holds anything, or the dump is malformed, of another version,
/// out of order or truncated (naming the line); otherwise the server's error. Then the store is
/// as it was.
pub async fn import(input: impl BufRead, connection: &Connection) -> Result<Counts> {
    let pool = connect(connection).await?;
    import_into(&pool, input, &connection.schema).await
}

/// Reads a dump into the store on `pool`.
///
/// # Errors
///
/// As [`import`].
pub async fn import_into(pool: &PgPool, input: impl BufRead, schema: &str) -> Result<Counts> {
    let mut tx = pool.begin().await.map_err(db)?;
    // Writers wait until the import is done; readers see the empty store meanwhile.
    sqlx::query(
        "lock table entries, blobs, cache_blobs, cache_sizes, group_blobs, group_sizes, sizes, \
         state, stats_hourly, stats_daily in exclusive mode",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let holds: bool = sqlx::query_scalar(
        "select exists (select 1 from blobs) or exists (select 1 from entries) \
         or exists (select 1 from state) or exists (select 1 from stats_hourly) \
         or exists (select 1 from stats_daily)",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if holds {
        return Err(Error::Invalid(format!(
            "the metadata store in schema {schema} exists and holds blobs, entries, state or \
             stats: an import makes a new store, so import into an empty schema"
        )));
    }
    let now = nanos(SystemTime::now())?;
    let mut reader = DumpReader::new(input);
    let mut batch = Vec::with_capacity(IMPORT_BATCH);
    let mut blobs_seen: HashSet<[u8; 32]> = HashSet::new();
    for record in reader.by_ref() {
        let (number, record) = record?;
        if let Record::Blob(blob) = &record
            && !blobs_seen.insert(*blob.digest.as_bytes())
        {
            return Err(Error::Invalid(format!(
                "dump line {number}: the blob {} appears twice",
                blob.digest
            )));
        }
        batch.push((number, record));
        if batch.len() == IMPORT_BATCH {
            apply(&mut tx, &mut batch, now).await?;
        }
    }
    apply(&mut tx, &mut batch, now).await?;
    derive(&mut tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(reader.counts())
}

/// Inserts a batch of records. A blob is inserted as orphaned (at its dump mark, or `now` if the
/// dump called it referenced) until [`derive`] counts its entries.
async fn apply(conn: &mut PgConnection, batch: &mut Vec<(usize, Record)>, now: i64) -> Result<()> {
    let mut blobs = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut entries = Entries::default();
    let mut rest = Vec::new();
    for (number, record) in batch.drain(..) {
        match record {
            Record::Blob(blob) => {
                blobs.0.push(blob.digest.as_bytes().to_vec());
                blobs.1.push(stored_size(blob.size)?);
                blobs.2.push(stored_ns(blob.last_used_ns, number)?);
                blobs.3.push(
                    blob.orphaned_at_ns
                        .map(|at| stored_ns(at, number))
                        .transpose()?
                        .unwrap_or(now),
                );
            }
            Record::Entry(entry) => entries.push(number, entry)?,
            record @ (Record::State(_) | Record::Stats(_)) => rest.push((number, record)),
        }
    }
    if !blobs.0.is_empty() {
        sqlx::query(
            "insert into blobs (digest, size, refs, last_used, orphaned_at) \
             select digest, size, 0, last_used, orphaned_at \
             from unnest($1::bytea[], $2::int8[], $3::int8[], $4::int8[]) \
             as t(digest, size, last_used, orphaned_at)",
        )
        .bind(&blobs.0)
        .bind(&blobs.1)
        .bind(&blobs.2)
        .bind(&blobs.3)
        .execute(&mut *conn)
        .await
        .map_err(db)?;
    }
    if !entries.numbers.is_empty() {
        entries.insert(conn).await?;
    }
    // State documents and stats rows are few next to entries: one statement each.
    for (number, record) in rest {
        let inserted = match record {
            Record::State(state) => sqlx::query(
                "insert into state (key, value) values ($1, $2) on conflict (key) do nothing",
            )
            .bind(&state.key)
            .bind(&state.value)
            .execute(&mut *conn)
            .await
            .map_err(db)?
            .rows_affected(),
            Record::Stats(row) => insert_stats(conn, number, &row).await?,
            Record::Blob(_) | Record::Entry(_) => 1,
        };
        if inserted == 0 {
            return Err(Error::Invalid(format!(
                "dump line {number}: the record appears twice"
            )));
        }
    }
    Ok(())
}

/// Inserts one stats row; says how many rows it inserted (none if the row is there already).
async fn insert_stats(conn: &mut PgConnection, number: usize, row: &DumpStats) -> Result<u64> {
    let table = match row.period {
        Period::Hour => "stats_hourly",
        Period::Day => "stats_daily",
    };
    let big = |value: u64| {
        i64::try_from(value).map_err(|_| {
            Error::Invalid(format!(
                "dump line {number}: a count past 2^63, which PostgreSQL stores cannot hold"
            ))
        })
    };
    let query = format!(
        "insert into {table} (start, cache, kind, name, requests, hits, misses, revalidated, \
         stale, coalesced, negative, errors, bytes_served, upstream_bytes, upstream_errors, \
         evictions, storage_bytes) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) \
         on conflict (start, cache, kind, name) do nothing"
    );
    // The table is one of two names, never input.
    let mut insert = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(big(row.start_s)?)
        .bind(row.cache.as_str())
        .bind(row.dimension.kind().as_str())
        .bind(row.dimension.name());
    for count in row.counts.counts() {
        insert = insert.bind(big(count)?);
    }
    Ok(insert
        .bind(row.counts.storage_bytes.map(big).transpose()?)
        .execute(&mut *conn)
        .await
        .map_err(db)?
        .rows_affected())
}

/// A batch of entries as columns.
#[derive(Default)]
struct Entries {
    numbers: Vec<usize>,
    caches: Vec<String>,
    keys: Vec<String>,
    digests: Vec<Vec<u8>>,
    sizes: Vec<i64>,
    fetched: Vec<i64>,
    used: Vec<i64>,
    etags: Vec<Option<String>>,
    modified: Vec<Option<String>>,
    // Header pairs as one JSON array each: PostgreSQL has no array of arrays of varying length.
    headers: Vec<String>,
    groups: Vec<Option<String>>,
}

impl Entries {
    fn push(&mut self, number: usize, entry: DumpEntry) -> Result<()> {
        self.numbers.push(number);
        self.caches.push(entry.cache.as_str().to_owned());
        self.keys.push(entry.key.as_str().to_owned());
        self.digests.push(entry.digest.as_bytes().to_vec());
        self.sizes.push(stored_size(entry.size)?);
        self.fetched.push(stored_ns(entry.fetched_at_ns, number)?);
        self.used.push(stored_ns(entry.last_used_ns, number)?);
        self.etags.push(entry.etag);
        self.modified.push(entry.last_modified);
        let pairs: Vec<[&str; 2]> = entry
            .headers
            .iter()
            .map(|(name, value)| [name.as_str(), value.as_str()])
            .collect();
        self.headers
            .push(serde_json::to_string(&pairs).map_err(|error| Error::Other(Box::new(error)))?);
        self.groups.push(entry.group);
        Ok(())
    }

    /// Inserts the batch; an entry already there (twice in the dump) is refused by its line.
    async fn insert(self, conn: &mut PgConnection) -> Result<()> {
        let inserted: Vec<(String, String)> = sqlx::query_as(
            "insert into entries (cache, key, digest, size, fetched_at, last_used, etag, \
             last_modified, header_names, header_values, grp) \
             select cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
               array(select h->>0 from jsonb_array_elements(headers::jsonb) with ordinality as x(h, i) \
                     order by i), \
               array(select h->>1 from jsonb_array_elements(headers::jsonb) with ordinality as x(h, i) \
                     order by i), \
               grp \
             from unnest($1::text[], $2::text[], $3::bytea[], $4::int8[], $5::int8[], \
                         $6::int8[], $7::text[], $8::text[], $9::text[], $10::text[]) \
               with ordinality \
               as t(cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
                    headers, grp, n) \
             order by n \
             on conflict (cache, key) do nothing returning cache, key",
        )
        .bind(&self.caches)
        .bind(&self.keys)
        .bind(&self.digests)
        .bind(&self.sizes)
        .bind(&self.fetched)
        .bind(&self.used)
        .bind(&self.etags)
        .bind(&self.modified)
        .bind(&self.headers)
        .bind(&self.groups)
        .fetch_all(&mut *conn)
        .await
        .map_err(db)?;
        if inserted.len() == self.numbers.len() {
            return Ok(());
        }
        // The first line whose entry was not inserted: the second time it appears.
        let mut left: HashSet<(String, String)> = inserted.into_iter().collect();
        for (i, number) in self.numbers.iter().enumerate() {
            let key = (self.caches[i].clone(), self.keys[i].clone());
            if !left.remove(&key) {
                return Err(Error::Invalid(format!(
                    "dump line {number}: the entry {}/{} appears twice",
                    key.0, key.1
                )));
            }
        }
        Err(crate::store::corrupt(
            "an import inserted fewer entries than it read",
        ))
    }
}

/// Derives every count from the entries, as `put_entry` would have kept them: a blob no record
/// named gets one (the size and latest use of its entries); a referenced blob its count, no
/// orphan mark, and the latest use of its entries if later; then the caches' and groups' counts,
/// sizes and objects, and the totals.
async fn derive(conn: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
    for statement in [
        "insert into blobs (digest, size, refs, last_used, orphaned_at) \
         select digest, max(size), 0, max(last_used), 0 from entries e \
         where not exists (select 1 from blobs b where b.digest = e.digest) group by digest",
        "update blobs b set refs = e.n, orphaned_at = null, \
           last_used = greatest(b.last_used, e.last_used) \
         from (select digest, count(*) n, max(last_used) last_used from entries group by digest) e \
         where b.digest = e.digest",
        "insert into cache_blobs (cache, digest, count) \
         select cache, digest, count(*) from entries group by cache, digest",
        "insert into cache_sizes (cache, shard, size) \
         select c.cache, get_byte(c.digest, 0) % 16, sum(b.size) \
         from cache_blobs c join blobs b using (digest) group by 1, 2",
        // Every entry's blob is in its cache's (and group's) blobs, so each shard an entry counts
        // in already has a row.
        "update cache_sizes s set objects = t.n \
         from (select cache, get_byte(digest, 0) % 16 shard, count(*) n from entries \
               group by 1, 2) t \
         where s.cache = t.cache and s.shard = t.shard",
        "insert into group_blobs (cache, grp, digest, count) \
         select cache, grp, digest, count(*) from entries where grp is not null \
         group by cache, grp, digest",
        "insert into group_sizes (cache, grp, shard, size, objects) \
         select g.cache, g.grp, get_byte(g.digest, 0) % 16, sum(b.size), sum(g.count) \
         from group_blobs g join blobs b using (digest) group by 1, 2, 3",
        "update sizes s set total = t.total, orphaned = t.orphaned \
         from (select get_byte(digest, 0) % 16 shard, sum(size) total, \
                      coalesce(sum(size) filter (where refs = 0), 0) orphaned \
               from blobs group by 1) t \
         where s.shard = t.shard",
    ] {
        sqlx::query(statement).execute(&mut *conn).await?;
    }
    Ok(())
}
