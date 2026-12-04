//! Eviction: the transactions that drop entries (giving up their references in bulk) and forget
//! or adopt orphaned blobs, and the [`EvictionView`] the evictor reads.

use std::collections::{BTreeMap, HashMap};

use cachedaddy_api::{
    BlobSummary, BoxFuture, BoxStream, CacheKey, CacheName, Digest, EntryKey, EntrySummary,
    EvictionView, Result,
};
use sqlx::PgConnection;

use super::counters::Deltas;
use super::{Fail, PgMetadataStore, cache_name, corrupt, digest, size, time};
use crate::db;
use crate::paged::{PAGE, PAGE_LIMIT};

/// Drops entries, and every entry referring to the blobs: `evict` in one transaction. Returns the
/// entries dropped.
pub(super) async fn evict(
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

pub(super) async fn forget_orphan(conn: &mut PgConnection, blob: &[u8; 32]) -> Result<bool, Fail> {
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

pub(super) async fn adopt_orphans(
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
