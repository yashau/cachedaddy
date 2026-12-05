//! The stats history: flushes adding up per bucket, queries filtered and ordered, pruning by
//! period, and concurrent flushes summing.

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use cachedaddy_api::{
    Dimension, DimensionKind, MetadataStore, Period, StatsCounts, StatsFlush, StatsQuery, StatsRow,
};

use super::{MetadataHarness, cache, later, open};

/// An hour's start, `n` hours after a midnight (UTC) of the cases' origin.
fn hour(n: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 / 86_400 * 86_400 + n * 3600)
}

/// The start of the day hour `n` lies in.
fn day_of(n: u64) -> SystemTime {
    hour(n / 24 * 24)
}

fn stats_row(cache_name: &str, dimension: Dimension, counts: StatsCounts) -> StatsRow {
    StatsRow {
        start: UNIX_EPOCH,
        cache: cache(cache_name),
        dimension,
        counts,
    }
}

fn counts(requests: u64, bytes_served: u64, storage_bytes: Option<u64>) -> StatsCounts {
    StatsCounts {
        requests,
        hits: requests / 2,
        misses: requests - requests / 2,
        bytes_served,
        upstream_bytes: bytes_served / 4,
        upstream_errors: 1,
        evictions: 2,
        upstream_requests: requests + 3,
        upstream_not_found: 1,
        saves: requests / 3,
        saved_bytes: bytes_served * 2,
        refetched: requests / 4,
        storage_bytes,
        ..StatsCounts::default()
    }
}

async fn add_stats(store: &dyn MetadataStore, n: u64, rows: Vec<StatsRow>) {
    store
        .add_stats(StatsFlush {
            hour: hour(n),
            day: day_of(n),
            rows,
        })
        .await
        .unwrap_or_else(|error| panic!("add_stats at hour {n}: {error}"));
}

/// Every row of one period, in the store's order.
async fn all_stats(store: &dyn MetadataStore, period: Period) -> Vec<StatsRow> {
    store
        .stats(StatsQuery {
            period,
            from: UNIX_EPOCH,
            to: later() + Duration::from_hours(24 * 365),
            cache: None,
            kind: None,
            name: None,
        })
        .await
        .unwrap()
}

/// Flushes to one bucket add up, row by row; each flush lands in its hour and in that hour's
/// day; the storage level is the latest one given, and a flush without one keeps it; an empty
/// flush changes nothing. The rows survive closing and opening the store.
pub async fn stats_flushes_add_up<H: MetadataHarness>() {
    let h = H::new().await;
    let store = open(&h).await;
    let group = || Dimension::Group("lodash".to_owned());
    add_stats(
        &*store,
        1,
        vec![
            stats_row("npm", Dimension::Cache, counts(10, 1000, Some(5000))),
            stats_row("npm", group(), counts(4, 400, None)),
        ],
    )
    .await;
    add_stats(
        &*store,
        1,
        vec![
            stats_row("npm", Dimension::Cache, counts(6, 600, None)),
            stats_row("npm", group(), counts(2, 200, None)),
        ],
    )
    .await;
    add_stats(
        &*store,
        2,
        vec![stats_row(
            "npm",
            Dimension::Cache,
            counts(1, 10, Some(7000)),
        )],
    )
    .await;
    add_stats(&*store, 2, Vec::new()).await;
    drop(store);
    let store = open(&h).await;

    let mut both = counts(10, 1000, Some(5000));
    both.add(&counts(6, 600, None));
    let mut group_sum = counts(4, 400, None);
    group_sum.add(&counts(2, 200, None));
    assert_eq!(both.requests, 16, "the sum of the two flushes");
    assert_eq!(
        both.storage_bytes,
        Some(5000),
        "kept by a flush without one"
    );
    let hourly = all_stats(&*store, Period::Hour).await;
    let expected = vec![
        StatsRow {
            start: hour(1),
            ..stats_row("npm", Dimension::Cache, both)
        },
        StatsRow {
            start: hour(1),
            ..stats_row("npm", group(), group_sum)
        },
        StatsRow {
            start: hour(2),
            ..stats_row("npm", Dimension::Cache, counts(1, 10, Some(7000)))
        },
    ];
    assert_eq!(hourly, expected, "the hourly rows");

    let mut day = both;
    day.add(&counts(1, 10, Some(7000)));
    let daily = all_stats(&*store, Period::Day).await;
    assert_eq!(
        daily,
        vec![
            StatsRow {
                start: day_of(1),
                ..stats_row("npm", Dimension::Cache, day)
            },
            StatsRow {
                start: day_of(1),
                ..stats_row("npm", group(), group_sum)
            },
        ],
        "the daily rows: both hours in one day, the latest storage level"
    );
}

/// A query reads the bucket starts in `[from, to)` of its period, only the cache, kind and name
/// it names, ordered by start, cache, kind (`cache`, `client`, `group`, `type`, by bytes) and
/// name.
#[expect(
    clippy::too_many_lines,
    reason = "one case: its rows, then each query in turn"
)]
pub async fn stats_queries_filter_and_order<H: MetadataHarness>() {
    let h = H::new().await;
    let store = open(&h).await;
    for n in [3, 1, 2] {
        add_stats(
            &*store,
            n,
            vec![
                stats_row(
                    "pypi",
                    Dimension::Group("numpy".to_owned()),
                    counts(n, n, None),
                ),
                stats_row(
                    "npm",
                    Dimension::Group("react".to_owned()),
                    counts(n, n, None),
                ),
                stats_row(
                    "npm",
                    Dimension::Group("lodash".to_owned()),
                    counts(n, n, None),
                ),
                stats_row(
                    "npm",
                    Dimension::Client("apps".to_owned()),
                    counts(n, n, None),
                ),
                stats_row(
                    "npm",
                    Dimension::Type("tarball".to_owned()),
                    counts(n, n, None),
                ),
                stats_row("npm", Dimension::Cache, counts(n, n, Some(n))),
            ],
        )
        .await;
    }
    let read = |query: StatsQuery| {
        let store = Arc::clone(&store);
        async move {
            store
                .stats(query)
                .await
                .unwrap()
                .into_iter()
                .map(|row| {
                    let start = row.start.duration_since(hour(0)).unwrap().as_secs() / 3600;
                    (
                        start,
                        row.cache.as_str().to_owned(),
                        row.dimension.kind().as_str(),
                        row.dimension.name().to_owned(),
                        row.counts.requests,
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    let query = |from: u64, to: u64| StatsQuery {
        period: Period::Hour,
        from: hour(from),
        to: hour(to),
        cache: None,
        kind: None,
        name: None,
    };
    let s = |v: &str| v.to_owned();
    assert_eq!(
        read(query(2, 3)).await,
        vec![
            (2, s("npm"), "cache", s(""), 2),
            (2, s("npm"), "client", s("apps"), 2),
            (2, s("npm"), "group", s("lodash"), 2),
            (2, s("npm"), "group", s("react"), 2),
            (2, s("npm"), "type", s("tarball"), 2),
            (2, s("pypi"), "group", s("numpy"), 2),
        ],
        "one hour, every row, in order"
    );
    assert_eq!(
        read(StatsQuery {
            kind: Some(DimensionKind::Type),
            ..query(0, 10)
        })
        .await,
        vec![
            (1, s("npm"), "type", s("tarball"), 1),
            (2, s("npm"), "type", s("tarball"), 2),
            (3, s("npm"), "type", s("tarball"), 3),
        ],
        "the types' rows"
    );
    assert_eq!(
        read(StatsQuery {
            cache: Some(cache("npm")),
            kind: Some(DimensionKind::Group),
            ..query(0, 10)
        })
        .await,
        vec![
            (1, s("npm"), "group", s("lodash"), 1),
            (1, s("npm"), "group", s("react"), 1),
            (2, s("npm"), "group", s("lodash"), 2),
            (2, s("npm"), "group", s("react"), 2),
            (3, s("npm"), "group", s("lodash"), 3),
            (3, s("npm"), "group", s("react"), 3),
        ],
        "one cache's groups, by start then name"
    );
    assert_eq!(
        read(StatsQuery {
            kind: Some(DimensionKind::Group),
            name: Some(s("numpy")),
            ..query(2, 4)
        })
        .await,
        vec![
            (2, s("pypi"), "group", s("numpy"), 2),
            (3, s("pypi"), "group", s("numpy"), 3)
        ],
        "one group by name, from inclusive, to exclusive"
    );
    // A bound inside an hour: the bucket counts by its start.
    let inside = StatsQuery {
        from: hour(1) + Duration::from_secs(1),
        to: hour(3) + Duration::from_millis(1),
        kind: Some(DimensionKind::Cache),
        ..query(0, 0)
    };
    assert_eq!(
        read(inside).await,
        vec![
            (2, s("npm"), "cache", s(""), 2),
            (3, s("npm"), "cache", s(""), 3)
        ],
    );
    assert!(read(query(5, 4)).await.is_empty(), "an empty range");
    let daily = store
        .stats(StatsQuery {
            period: Period::Day,
            kind: Some(DimensionKind::Cache),
            ..query(0, 24)
        })
        .await
        .unwrap();
    assert_eq!(daily.len(), 1, "one day: {daily:?}");
    assert_eq!(daily[0].counts.requests, 6, "1 + 2 + 3");
    assert_eq!(
        daily[0].counts.storage_bytes,
        Some(2),
        "the last flush's level (hours flushed 3, 1, 2)"
    );
}

/// Where the history begins: the earliest bucket of a period with a whole-cache row, of any
/// cache or of one; not a group's, client's or type's row; none in an empty store; later once
/// pruning took the earlier ones.
pub async fn stats_start_is_the_first_cache_row<H: MetadataHarness>() {
    let h = H::new().await;
    let store = open(&h).await;
    for period in [Period::Hour, Period::Day] {
        assert_eq!(store.stats_start(period, None).await.unwrap(), None);
    }
    // Hour 1: only a group's and a type's rows; hour 2: pypi's cache row; hour 30: npm's too.
    add_stats(
        &*store,
        1,
        vec![
            stats_row("npm", Dimension::Group("x".to_owned()), counts(1, 1, None)),
            stats_row("npm", Dimension::Type("y".to_owned()), counts(1, 1, None)),
        ],
    )
    .await;
    add_stats(
        &*store,
        2,
        vec![stats_row("pypi", Dimension::Cache, counts(1, 1, None))],
    )
    .await;
    add_stats(
        &*store,
        30,
        vec![
            stats_row("npm", Dimension::Cache, counts(1, 1, None)),
            stats_row("pypi", Dimension::Cache, counts(1, 1, None)),
        ],
    )
    .await;
    let start = |period, name: Option<&str>| {
        let store = Arc::clone(&store);
        let name = name.map(cache);
        async move { store.stats_start(period, name).await.unwrap() }
    };
    assert_eq!(start(Period::Hour, None).await, Some(hour(2)));
    assert_eq!(start(Period::Hour, Some("pypi")).await, Some(hour(2)));
    assert_eq!(start(Period::Hour, Some("npm")).await, Some(hour(30)));
    assert_eq!(start(Period::Hour, Some("maven")).await, None);
    assert_eq!(start(Period::Day, None).await, Some(day_of(2)));
    assert_eq!(start(Period::Day, Some("npm")).await, Some(day_of(30)));
    store.prune_stats(hour(3), day_of(0)).await.unwrap();
    assert_eq!(start(Period::Hour, None).await, Some(hour(30)));
    assert_eq!(start(Period::Day, None).await, Some(day_of(2)));
}

/// Pruning deletes the hourly rows before one bound and the daily rows before another, says
/// how many, and leaves the rest.
pub async fn stats_pruned_by_period<H: MetadataHarness>() {
    let h = H::new().await;
    let store = open(&h).await;
    for n in [1, 2, 25, 26, 49] {
        add_stats(
            &*store,
            n,
            vec![
                stats_row("npm", Dimension::Cache, counts(1, 1, None)),
                stats_row("npm", Dimension::Group("x".to_owned()), counts(1, 1, None)),
            ],
        )
        .await;
    }
    // Hourly rows before hour 26 (1, 2, 25: six rows), daily rows before day 1 (one day: two
    // rows).
    let pruned = store.prune_stats(hour(26), day_of(25)).await.unwrap();
    assert_eq!(pruned, 8);
    let hours: Vec<SystemTime> = all_stats(&*store, Period::Hour)
        .await
        .into_iter()
        .map(|row| row.start)
        .collect();
    assert_eq!(hours, [hour(26), hour(26), hour(49), hour(49)]);
    let days: Vec<SystemTime> = all_stats(&*store, Period::Day)
        .await
        .into_iter()
        .map(|row| row.start)
        .collect();
    assert_eq!(days, [day_of(25), day_of(25), day_of(49), day_of(49)]);
    assert_eq!(
        store.prune_stats(hour(26), day_of(25)).await.unwrap(),
        0,
        "nothing more"
    );
}

/// Flushes from many writers at once (replicas sharing a store), each with its own rows in its
/// own order over the same keys, add up exactly.
pub async fn concurrent_stats_flushes_sum<H: MetadataHarness>() {
    const WRITERS: u64 = 8;
    const FLUSHES: u64 = 10;
    let h = H::new().await;
    let store = open(&h).await;
    let mut tasks = Vec::new();
    for writer in 0..WRITERS {
        let store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            for flush in 0..FLUSHES {
                let mut rows: Vec<StatsRow> = ["a", "b", "c", "d"]
                    .iter()
                    .flat_map(|g| {
                        [
                            stats_row("npm", Dimension::Group((*g).to_owned()), counts(1, 3, None)),
                            stats_row(
                                "pypi",
                                Dimension::Group((*g).to_owned()),
                                counts(1, 3, None),
                            ),
                        ]
                    })
                    .chain([stats_row(
                        "npm",
                        Dimension::Cache,
                        counts(2, 6, Some(writer)),
                    )])
                    .collect();
                if (writer + flush) % 2 == 1 {
                    rows.reverse();
                }
                add_stats(&*store, flush % 2, rows).await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let rows = all_stats(&*store, Period::Day).await;
    assert_eq!(rows.len(), 9, "{rows:?}");
    for row in &rows {
        let per_flush = if row.dimension == Dimension::Cache {
            2
        } else {
            1
        };
        assert_eq!(
            row.counts.requests,
            per_flush * WRITERS * FLUSHES,
            "{:?} {:?}",
            row.cache,
            row.dimension
        );
        assert_eq!(row.counts.bytes_served, 3 * row.counts.requests);
        assert_eq!(row.counts.evictions, 2 * WRITERS * FLUSHES);
    }
    let hourly = all_stats(&*store, Period::Hour).await;
    assert_eq!(hourly.len(), 18, "two hours of nine rows");
    let requests: u64 = hourly.iter().map(|row| row.counts.requests).sum();
    assert_eq!(requests, (8 + 2) * WRITERS * FLUSHES);
}
