//! Request statistics as stored: bucket starts and query bounds in seconds, a flush's rows as
//! one array per column, the statement that adds them to a bucket, and a row as selected.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{CacheName, Dimension, Error, Result, StatsCounts, StatsRow};
use sqlx::{AssertSqlSafe, PgConnection};

use super::{Fail, corrupt};

/// A bucket's start as stored: whole seconds since the Unix epoch.
pub(super) fn secs(time: SystemTime) -> Result<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .ok_or_else(|| Error::Invalid(format!("{time:?} is outside the stored range")))
}

/// A query's bound in seconds, clamped to the stored range.
pub(super) fn secs_or_bound(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX - 1)
    })
}

/// A count as stored (`bigint`): one past its range saturates.
fn stored_count(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// A flush's rows as one array per column, for one `unnest`.
pub(super) struct StatsColumns {
    caches: Vec<String>,
    kinds: Vec<&'static str>,
    names: Vec<String>,
    counts: [Vec<i64>; 12],
    storage: Vec<Option<i64>>,
}

impl StatsColumns {
    pub(super) fn of(rows: &[StatsRow]) -> Self {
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
pub(super) const STATS_COUNTS: [&str; 12] = [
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
pub(super) async fn add_stats(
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
pub(super) type StatsColumnsRow = (i64, String, String, String, Vec<i64>, Option<i64>);

pub(super) fn stats_row(row: StatsColumnsRow) -> Result<StatsRow> {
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
