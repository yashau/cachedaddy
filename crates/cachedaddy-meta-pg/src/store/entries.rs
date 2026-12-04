//! Entries as stored: an entry's row and columns, and the transactions that record an entry
//! (replacing one or only if absent) and raise last-used times.

use std::collections::{BTreeMap, HashMap};

use cachedaddy_api::{Entry, EntryKey, Error, Headers, Result, Validators};
use sqlx::PgConnection;

use super::counters::Deltas;
use super::refs::{add_ref, remove_refs};
use super::{Fail, corrupt, digest, nanos, size, stored_size, time};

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
    pub(super) fn of(entry: &Entry) -> Result<Self> {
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
pub(super) type EntryColumns = (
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
pub(super) type KeyedEntryColumns = (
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

pub(super) fn entry_of(columns: EntryColumns) -> Result<Entry> {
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
pub(super) async fn put_entry(
    conn: &mut PgConnection,
    key: &EntryKey,
    row: &Row,
) -> Result<(), Fail> {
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
pub(super) async fn insert_entry(
    conn: &mut PgConnection,
    key: &EntryKey,
    row: &Row,
) -> Result<bool, Fail> {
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

/// Raises last-used times: `touch` in one transaction, given the latest time per entry.
pub(super) async fn touch(
    conn: &mut PgConnection,
    latest: &[(String, String, i64)],
) -> Result<(), Fail> {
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
