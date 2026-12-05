//! The counts beside the requests' results: upstream requests and their not-found answers,
//! committed saves, the types a protocol names, and where the history begins.

use std::time::Duration;

use cachedaddy_api::{Dimension, Period};

use super::super::{MAX_TYPES, OTHER_GROUP};
use super::harness::{apps, client, get, group, harness, harness_add, kind, params, schema, t};
use crate::settings;

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn upstream_requests_and_saves_count_in_the_group_they_are_for() {
    let h = harness(apps(), t(10, 0, 5)).await;
    h.request("npm", Some("lodash"), "10.0.0.1", "miss", 10);
    let stats = &h.metrics.stats;
    // A miss's fetch and a revalidation (a 304), a 5xx, a 404, and one for no group (a token).
    stats.upstream_call("npm", Some("lodash"), false, false);
    stats.upstream_call("npm", Some("lodash"), false, false);
    stats.upstream_call("npm", Some("lodash"), true, false);
    stats.upstream_call("npm", Some("lodash"), false, true);
    stats.upstream_call("npm", None, false, false);
    stats.saved("npm", Some("1234"), 100);
    stats.saved("npm", Some("1234"), 50);
    stats.saved("pypi", Some("99"), 1);
    h.at_flush(t(10, 1, 0)).await;

    let hour = t(10, 0, 0);
    let npm = h.row(Period::Hour, hour, "npm", &Dimension::Cache).await;
    assert_eq!(
        (
            npm.upstream_requests,
            npm.upstream_errors,
            npm.upstream_not_found,
            npm.misses
        ),
        (5, 1, 1, 1),
        "every upstream request, apart from the one miss"
    );
    assert_eq!((npm.saves, npm.saved_bytes), (2, 150));
    let lodash = h.row(Period::Hour, hour, "npm", &group("lodash")).await;
    assert_eq!(
        (
            lodash.upstream_requests,
            lodash.upstream_errors,
            lodash.upstream_not_found
        ),
        (4, 1, 1)
    );
    let repository = h.row(Period::Hour, hour, "npm", &group("1234")).await;
    assert_eq!((repository.saves, repository.saved_bytes), (2, 150));
    assert_eq!(repository.requests, 0, "the save's request counts apart");
    let apps = h.row(Period::Hour, hour, "npm", &client("apps")).await;
    assert_eq!((apps.requests, apps.upstream_requests), (1, 0));
    let day = h
        .row(Period::Day, t(0, 0, 0), "npm", &Dimension::Cache)
        .await;
    assert_eq!((day.upstream_requests, day.saved_bytes), (5, 150));

    let top = h
        .stats
        .top(&params("sort=upstream_not_found&cache=npm"))
        .await
        .unwrap();
    schema(&top, "Top");
    assert_eq!(get(&top, "items.0.name"), "lodash");
    let top = h.stats.top(&params("sort=saved_bytes")).await.unwrap();
    schema(&top, "Top");
    assert_eq!(get(&top, "items.0.name"), "1234");
    assert_eq!(get(&top, "items.0.saves"), 2);
    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(get(&summary, "total.24h.upstream_requests"), 5);
    assert_eq!(get(&summary, "total.30d.saves"), 3);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn types_count_beside_groups() {
    let h = harness(settings::Stats::default(), t(10, 0, 0)).await;
    // Syncs: a tag unchanged upstream (revalidated), one changed (a miss replacing the stale
    // copy), and one gone upstream (a miss, but nothing replaced).
    h.request_typed(
        "npm",
        Some("a"),
        "manifest",
        ("revalidated", true, None),
        10,
    );
    h.request_typed("npm", Some("a"), "manifest", ("miss", true, None), 10);
    h.request_typed("npm", Some("a"), "manifest", ("miss", true, Some(404)), 0);
    h.request_typed("npm", Some("a"), "manifest", ("hit", false, None), 10);
    h.request_typed("npm", Some("b"), "blob", ("miss", false, None), 100);
    h.request("npm", Some("b"), "192.0.2.1", "hit", 1);
    h.at_flush(t(10, 1, 0)).await;

    let hour = t(10, 0, 0);
    let manifests = h.row(Period::Hour, hour, "npm", &kind("manifest")).await;
    assert_eq!(
        (
            manifests.requests,
            manifests.revalidated,
            manifests.refetched,
            manifests.misses,
            manifests.hits
        ),
        (4, 1, 1, 2, 1)
    );
    let blobs = h.row(Period::Hour, hour, "npm", &kind("blob")).await;
    assert_eq!(
        (
            blobs.requests,
            blobs.misses,
            blobs.refetched,
            blobs.bytes_served
        ),
        (1, 1, 0, 100)
    );
    let b = h.row(Period::Hour, hour, "npm", &group("b")).await;
    assert_eq!(
        b.requests, 2,
        "a type is counted beside the group, not in place of it"
    );
    let npm = h.row(Period::Hour, hour, "npm", &Dimension::Cache).await;
    assert_eq!((npm.requests, npm.refetched), (6, 1));

    // Live: the current bucket has what is not flushed yet.
    h.request_typed("npm", Some("a"), "manifest", ("miss", false, None), 1);
    let series = h
        .stats
        .series(&params(
            "period=hour&cache=npm&type=manifest&from=2026-11-29T09:00:00Z",
        ))
        .await
        .unwrap();
    schema(&series, "Series");
    assert_eq!(get(&series, "type"), "manifest");
    assert_eq!(get(&series, "group"), &serde_json::Value::Null);
    assert_eq!(get(&series, "points.0.requests"), 0);
    assert_eq!(get(&series, "points.1.requests"), 5);
    assert_eq!(get(&series, "points.1.revalidated"), 1);
    assert_eq!(get(&series, "points.1.refetched"), 1);
    let top = h.stats.top(&params("by=type")).await.unwrap();
    schema(&top, "Top");
    assert_eq!(get(&top, "by"), "type");
    let names: Vec<(&str, u64)> = top["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["name"].as_str().unwrap(), i["requests"].as_u64().unwrap()))
        .collect();
    assert_eq!(names, [("manifest", 5), ("blob", 1)]);
    assert!(
        h.stats.top(&params("by=type&sort=objects")).await.is_err(),
        "what types hold is not kept"
    );

    // Past the bound, a type counts as the other one.
    let names: Vec<String> = (0..=MAX_TYPES).map(|i| format!("t{i:02}")).collect();
    for name in &names {
        h.request_typed("pypi", None, name, ("hit", false, None), 1);
    }
    h.at_flush(t(10, 2, 0)).await;
    let rows = h.rows(Period::Hour).await;
    let pypi_types: Vec<&str> = rows
        .iter()
        .filter(|row| row.cache.as_str() == "pypi" && matches!(row.dimension, Dimension::Type(_)))
        .map(|row| row.dimension.name())
        .collect();
    assert_eq!(pypi_types.len(), MAX_TYPES + 1);
    assert!(pypi_types.contains(&OTHER_GROUP), "{pypi_types:?}");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a redb store in a scratch directory")]
async fn the_answers_say_where_the_history_begins() {
    let h = harness(settings::Stats::default(), t(10, 20, 0)).await;
    // Nothing stored yet: the current buckets, whose counts are live.
    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(
        get(&summary, "total.history_start.hour"),
        "2026-11-29T10:00:00Z"
    );
    assert_eq!(
        get(&summary, "total.history_start.day"),
        "2026-11-29T00:00:00Z"
    );
    assert_eq!(
        get(&summary, "caches.0.history_start.hour"),
        "2026-11-29T10:00:00Z"
    );

    // Every flush writes each configured cache's row, traffic or not.
    h.at_flush(t(10, 21, 0)).await;
    h.at_flush(t(12, 30, 0)).await;
    h.request("npm", None, "192.0.2.1", "hit", 1);
    let summary = h.stats.summary().await.unwrap();
    schema(&summary, "Summary");
    assert_eq!(
        get(&summary, "total.history_start.hour"),
        "2026-11-29T10:00:00Z"
    );
    assert_eq!(get(&summary, "caches.1.cache"), "pypi");
    assert_eq!(
        get(&summary, "caches.1.history_start.hour"),
        "2026-11-29T10:00:00Z"
    );

    // An older day of one cache: its history, and every cache's together, begin there.
    h.clock.set(t(10, 0, 0) - Duration::from_hours(24 * 10));
    harness_add(&h, "pypi").await;
    h.clock.set(t(12, 30, 0));
    let summary = h.stats.summary().await.unwrap();
    assert_eq!(
        get(&summary, "total.history_start.day"),
        "2026-11-19T10:00:00Z"
    );
    assert_eq!(
        get(&summary, "caches.1.history_start.day"),
        "2026-11-19T10:00:00Z"
    );
    assert_eq!(
        get(&summary, "caches.0.history_start.day"),
        "2026-11-29T00:00:00Z"
    );
    let series = h
        .stats
        .series(&params("period=day&cache=npm"))
        .await
        .unwrap();
    schema(&series, "Series");
    assert_eq!(get(&series, "history_start"), "2026-11-29T00:00:00Z");
    let series = h.stats.series(&params("period=hour")).await.unwrap();
    schema(&series, "Series");
    assert_eq!(get(&series, "history_start"), "2026-11-19T10:00:00Z");
    let series = h
        .stats
        .series(&params("period=hour&cache=npm&group=x"))
        .await
        .unwrap();
    assert_eq!(
        get(&series, "history_start"),
        "2026-11-29T10:00:00Z",
        "a group's series begins where its cache's history does"
    );
}
