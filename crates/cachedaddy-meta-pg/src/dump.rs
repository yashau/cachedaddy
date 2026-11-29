//! The portable dump (`cachedaddy_api::dump`) for PostgreSQL: the same JSON Lines every backend
//! writes, so a dump moves between redb and PostgreSQL both ways.
//!
//! **Export** reads one snapshot (a `repeatable read`, read-only transaction), so it is
//! consistent even while servers use the store; blobs in digest order, then entries in (cache,
//! key) order, both by bytes, as redb lists them: the same store exports to the same dump from
//! either backend.
//!
//! **Import** makes a new store: the schema is created or migrated, then everything happens in
//! one transaction that first locks the tables against writers and refuses a store that holds
//! anything. The counts and indexes are derived from the entries at the end, as redb's import
//! derives them; a failed import leaves the store as empty as it found it.

use std::collections::HashSet;
use std::io::{BufRead, BufWriter, Write};
use std::pin::Pin;
use std::time::SystemTime;

use cachedaddy_api::dump::{Counts, DumpBlob, DumpEntry, DumpReader, DumpWriter, Record};
use cachedaddy_api::{CacheKey, Error, Result, Stream};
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
        );
        let mut entries = sqlx::query_as::<_, Columns>(
            "select cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
             header_names, header_values from entries order by cache, key",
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
            })?;
        }
    }
    tx.commit().await.map_err(db)?;
    dump.finish()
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
    sqlx::query("lock table entries, blobs, cache_blobs, cache_sizes, sizes in exclusive mode")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let holds: bool =
        sqlx::query_scalar("select exists (select 1 from blobs) or exists (select 1 from entries)")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if holds {
        return Err(Error::Invalid(format!(
            "the metadata store in schema {schema} exists and holds blobs or entries: an import \
             makes a new store, so import into an empty schema"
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
    Ok(())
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
        Ok(())
    }

    /// Inserts the batch; an entry already there (twice in the dump) is refused by its line.
    async fn insert(self, conn: &mut PgConnection) -> Result<()> {
        let inserted: Vec<(String, String)> = sqlx::query_as(
            "insert into entries (cache, key, digest, size, fetched_at, last_used, etag, \
             last_modified, header_names, header_values) \
             select cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
               array(select h->>0 from jsonb_array_elements(headers::jsonb) with ordinality as x(h, i) \
                     order by i), \
               array(select h->>1 from jsonb_array_elements(headers::jsonb) with ordinality as x(h, i) \
                     order by i) \
             from unnest($1::text[], $2::text[], $3::bytea[], $4::int8[], $5::int8[], \
                         $6::int8[], $7::text[], $8::text[], $9::text[]) \
               with ordinality \
               as t(cache, key, digest, size, fetched_at, last_used, etag, last_modified, \
                    headers, n) \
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
/// orphan mark, and the latest use of its entries if later; then the caches' counts and sizes and
/// the totals.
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
