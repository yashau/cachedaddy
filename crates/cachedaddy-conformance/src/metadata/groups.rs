//! Per-group usage: the bytes and objects of each group of a cache, recomputed from the entries
//! and compared, also under concurrent writers.

use std::collections::BTreeMap;
use std::sync::Arc;

use cachedaddy_api::{Digest, Entry, GroupUsage, MetadataStore, UsageOrder, Victims};

use super::{
    MetadataHarness, at, blob, cache, entries, entry, evict, get, key, later, open, orphans, put,
};

fn grouped(digest: Digest, size: u64, secs: u64, group: &str) -> Entry {
    Entry {
        group: Some(group.to_owned()),
        ..entry(digest, size, secs)
    }
}

/// Every group's and cache's usage, worked out from the entries themselves (each group's
/// distinct blobs, its entries; each cache's entries), against what the store keeps.
async fn usage_matches_the_entries(store: &dyn MetadataStore, caches: &[&str], when: &str) {
    let mut expected: BTreeMap<(String, String), (BTreeMap<Digest, u64>, u64)> = BTreeMap::new();
    for cache_name in caches {
        let listed = entries(store, cache_name).await;
        assert_eq!(
            store.cache_objects(cache(cache_name)).await.unwrap(),
            u64::try_from(listed.len()).unwrap(),
            "{when}: the objects of {cache_name}"
        );
        for summary in listed {
            let Some(group) = get(store, &summary.key).await.and_then(|e| e.group) else {
                continue;
            };
            let slot = expected
                .entry(((*cache_name).to_owned(), group))
                .or_default();
            slot.0.insert(summary.digest, summary.size);
            slot.1 += 1;
        }
    }
    let expected: Vec<GroupUsage> = expected
        .into_iter()
        .map(|((cache_name, group), (blobs, objects))| GroupUsage {
            cache: cache(&cache_name),
            group,
            bytes: blobs.values().sum(),
            objects,
        })
        .collect();
    let ranked = cachedaddy_api::rank_groups(expected.clone(), UsageOrder::Bytes, usize::MAX);
    assert_eq!(
        store
            .top_groups(None, UsageOrder::Bytes, 1000)
            .await
            .unwrap(),
        ranked,
        "{when}: every group by bytes"
    );
    let ranked = cachedaddy_api::rank_groups(expected.clone(), UsageOrder::Objects, usize::MAX);
    assert_eq!(
        store
            .top_groups(None, UsageOrder::Objects, 1000)
            .await
            .unwrap(),
        ranked,
        "{when}: every group by objects"
    );
    let keys = expected
        .iter()
        .map(|u| (u.cache.clone(), u.group.clone()))
        .collect();
    assert_eq!(
        store.group_usage(keys).await.unwrap(),
        expected,
        "{when}: each group looked up"
    );
}

/// R38: each group's bytes (each blob once) and entries, and each cache's entries, stay the sums
/// of the entries through every reference-changing call: puts sharing blobs within and across
/// groups and caches, a replacement with another blob, an entry moving to another group, a
/// renewal, inserts, evictions of entries and of blobs (which drop every entry referring to
/// them), orphans forgotten and strays adopted (which no group counts). A group with no entries
/// left is gone; one cache's groups and a limit are ranked as asked.
#[expect(
    clippy::too_many_lines,
    reason = "one store's history of calls, checked after each step"
)]
pub async fn group_usage_follows_the_entries<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let store = &*store;
    let (a, b, c, d) = (blob(1), blob(2), blob(3), blob(4));
    let caches = ["npm", "pypi"];
    usage_matches_the_entries(store, &caches, "empty").await;
    assert_eq!(
        store.top_groups(None, UsageOrder::Bytes, 10).await.unwrap(),
        []
    );

    // lodash: two keys on one blob and one on another; express shares a with lodash; pypi's
    // requests shares a across caches; one entry with no group.
    put(
        store,
        &key("npm", "/lodash/a"),
        grouped(a, 100, 1, "lodash"),
    )
    .await;
    put(
        store,
        &key("npm", "/lodash/a2"),
        grouped(a, 100, 2, "lodash"),
    )
    .await;
    put(store, &key("npm", "/lodash/b"), grouped(b, 20, 3, "lodash")).await;
    put(
        store,
        &key("npm", "/express"),
        grouped(a, 100, 4, "express"),
    )
    .await;
    put(store, &key("npm", "/none"), entry(c, 7, 5)).await;
    put(
        store,
        &key("pypi", "/requests"),
        grouped(a, 100, 6, "requests"),
    )
    .await;
    usage_matches_the_entries(store, &caches, "after the puts").await;
    assert_eq!(
        store
            .top_groups(Some(cache("npm")), UsageOrder::Objects, 1)
            .await
            .unwrap(),
        [GroupUsage {
            cache: cache("npm"),
            group: "lodash".to_owned(),
            bytes: 120,
            objects: 3,
        }],
        "lodash holds a once and b"
    );
    assert_eq!(store.cache_objects(cache("npm")).await.unwrap(), 5);

    // A renewal changes nothing; a replacement moves to the new blob; a move to another group
    // on the same blob takes it from one group to the other.
    put(store, &key("npm", "/lodash/b"), grouped(b, 20, 7, "lodash")).await;
    put(
        store,
        &key("npm", "/lodash/a2"),
        grouped(d, 40, 8, "lodash"),
    )
    .await;
    usage_matches_the_entries(store, &caches, "after a replacement").await;
    put(store, &key("npm", "/express"), grouped(a, 100, 9, "lodash")).await;
    usage_matches_the_entries(store, &caches, "after a move between groups").await;
    assert!(
        store
            .group_usage(vec![(cache("npm"), "express".to_owned())])
            .await
            .unwrap()
            .is_empty(),
        "a group with no entries left is gone"
    );
    // Back, and a group named in the entry only (none before) and to none.
    put(
        store,
        &key("npm", "/express"),
        grouped(a, 100, 10, "express"),
    )
    .await;
    put(store, &key("npm", "/none"), grouped(c, 7, 11, "misc")).await;
    put(store, &key("npm", "/none"), entry(c, 7, 12)).await;
    assert!(
        store
            .insert_entry(key("npm", "/ins"), grouped(b, 20, 13, "express"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .insert_entry(key("npm", "/ins"), grouped(c, 7, 14, "lodash"))
            .await
            .unwrap()
    );
    usage_matches_the_entries(store, &caches, "after the inserts").await;

    // Evicting an entry, then a blob (every entry referring to it, in both caches and groups).
    evict(store, &[key("npm", "/lodash/b")], &[], 20).await;
    usage_matches_the_entries(store, &caches, "after evicting an entry").await;
    evict(store, &[], &[a], 21).await;
    usage_matches_the_entries(store, &caches, "after evicting a blob").await;

    // The orphan sweep and reconciliation touch no group.
    let before = store.top_groups(None, UsageOrder::Bytes, 10).await.unwrap();
    for digest in orphans(store, later()).await {
        assert!(store.forget_orphan(digest).await.unwrap());
    }
    store
        .adopt_orphans(vec![(blob(9), 9), (b, 20)], at(30))
        .await
        .unwrap();
    assert_eq!(
        store.top_groups(None, UsageOrder::Bytes, 10).await.unwrap(),
        before
    );
    usage_matches_the_entries(store, &caches, "after the sweep").await;

    // Everything gone: no groups, no objects.
    let mut keys = Vec::new();
    for name in caches {
        keys.extend(entries(store, name).await.into_iter().map(|e| e.key));
    }
    evict(store, &keys, &[], 40).await;
    usage_matches_the_entries(store, &caches, "with nothing left").await;
    assert_eq!(
        store.top_groups(None, UsageOrder::Bytes, 10).await.unwrap(),
        []
    );
    assert_eq!(store.cache_objects(cache("npm")).await.unwrap(), 0);
}

/// Concurrent puts and evictions in one group, from any number of callers (the layers of one
/// image arriving at once, on several replicas), keep its counts exact.
pub async fn concurrent_group_writers_keep_counts<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let tasks: Vec<_> = (0..48u32)
        .map(|i| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                // Sixteen blobs, three entries each, all in one group.
                let k = key("oci", &format!("/layer/{i}"));
                store
                    .put_entry(
                        k,
                        grouped(blob(i % 16), 1000 + u64::from(i % 16), 1, "image"),
                    )
                    .await
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    usage_matches_the_entries(&*store, &["oci"], "after the puts").await;
    let tasks: Vec<_> = (0..48u32)
        .filter(|i| i % 3 != 0)
        .map(|i| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                store
                    .evict(
                        Victims {
                            entries: vec![key("oci", &format!("/layer/{i}"))],
                            blobs: Vec::new(),
                        },
                        at(50),
                    )
                    .await
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    usage_matches_the_entries(&*store, &["oci"], "after the evictions").await;
    assert_eq!(
        store
            .top_groups(None, UsageOrder::Objects, 5)
            .await
            .unwrap(),
        [GroupUsage {
            cache: cache("oci"),
            group: "image".to_owned(),
            bytes: (0..16).map(|i| 1000 + i).sum(),
            objects: 16,
        }]
    );
}
