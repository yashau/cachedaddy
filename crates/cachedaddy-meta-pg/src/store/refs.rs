//! A blob's reference count, one entry's reference at a time: taken when an entry is recorded,
//! given up when one is replaced, orphaning the blob at zero. The caches' and groups' counts of
//! the blob follow.

use sqlx::PgConnection;

use super::counters::Deltas;
use super::{Fail, corrupt};

/// One more reference to a blob, from an entry of `cache` in `group`: its record made if absent
/// (with the entry's size), its orphaned mark cleared, its last use raised; the cache's and the
/// group's counts follow.
pub(super) async fn add_ref(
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
pub(super) async fn remove_refs(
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
