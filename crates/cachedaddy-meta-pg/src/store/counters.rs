//! The counters in shards (the parent module says why and in which order they are locked): the
//! shard a blob counts in, the deltas a transaction moves the counters by, applied at its end in
//! the lock order, and the check that recomputes every count from the rows.

use std::collections::BTreeMap;

use cachedaddy_api::Result;
use sqlx::{PgConnection, PgPool};

use super::{Fail, corrupt};
use crate::db;

/// The counter shard a blob counts in.
fn shard(digest: &[u8]) -> i16 {
    i16::from(digest[0] % 16)
}

/// The counter changes a transaction makes, applied at its end in the lock order.
#[derive(Debug, Default)]
pub(super) struct Deltas {
    /// (cache, group, shard) to (bytes, objects).
    groups: BTreeMap<(String, String, i16), (i64, i64)>,
    /// (cache, shard) to (bytes, objects).
    caches: BTreeMap<(String, i16), (i64, i64)>,
    /// Shard to (total, orphaned) bytes.
    sizes: BTreeMap<i16, (i64, i64)>,
}

impl Deltas {
    /// Moves a cache's bytes and objects, in the shard of `digest`.
    pub(super) fn cache(&mut self, cache: &str, digest: &[u8], bytes: i64, objects: i64) {
        let slot = self
            .caches
            .entry((cache.to_owned(), shard(digest)))
            .or_default();
        slot.0 += bytes;
        slot.1 += objects;
    }

    /// Moves a group's bytes and objects, in the shard of `digest`.
    pub(super) fn group(
        &mut self,
        cache: &str,
        group: &str,
        digest: &[u8],
        bytes: i64,
        objects: i64,
    ) {
        let slot = self
            .groups
            .entry((cache.to_owned(), group.to_owned(), shard(digest)))
            .or_default();
        slot.0 += bytes;
        slot.1 += objects;
    }

    pub(super) fn total(&mut self, digest: &[u8], bytes: i64) {
        self.sizes.entry(shard(digest)).or_default().0 += bytes;
    }

    pub(super) fn orphaned(&mut self, digest: &[u8], bytes: i64) {
        self.sizes.entry(shard(digest)).or_default().1 += bytes;
    }

    pub(super) async fn apply(self, conn: &mut PgConnection) -> Result<(), Fail> {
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
