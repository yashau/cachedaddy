//! Entries: a put read back exactly and replaced, renewal, batched touches, inserts that never
//! replace (also under concurrency), and listings by key prefix.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{BlobSummary, Touch};

use super::{
    MetadataHarness, at, blob, blob_digests, blobs, cache, cache_size, entry, entry_keys, evict,
    get, key, later, open, orphans, put,
};
use crate::support::collect;

/// `get_entry` of a missing key is `None`; a put entry comes back exactly (headers in order,
/// repeated names, validators, times to the nanosecond); a replacing put returns the new entry,
/// and the replaced blob is orphaned at the new entry's `fetched_at`.
pub async fn entries_put_get_replace<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let k = key("npm", "/left-pad/-/left-pad-1.3.0.tgz");
    assert_eq!(get(&*store, &k).await, None);

    let mut first = entry(blob(1), 100, 1);
    first.fetched_at += Duration::from_nanos(123_456_789);
    first.last_used += Duration::from_nanos(987_654_321);
    first.validators.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned());
    put(&*store, &k, first.clone()).await;
    assert_eq!(get(&*store, &k).await, Some(first));
    assert_eq!(get(&*store, &key("pypi", k.key.as_str())).await, None);

    let second = entry(blob(2), 200, 5);
    put(&*store, &k, second.clone()).await;
    assert_eq!(get(&*store, &k).await, Some(second));
    assert_eq!(blob_digests(&*store).await, [blob(2)]);
    assert_eq!(
        orphans(&*store, at(5)).await,
        BTreeSet::new(),
        "orphans lists only blobs orphaned strictly before its time"
    );
    assert_eq!(
        orphans(&*store, at(5) + Duration::from_nanos(1)).await,
        BTreeSet::from([blob(1)])
    );
    assert_eq!(cache_size(&*store, "npm").await, 200);
    assert_eq!(
        store.total_size().await.unwrap(),
        300,
        "an orphan's bytes count until forgotten"
    );
}

/// Renewing an entry (a put with the same blob, as after a 304) replaces its fields but keeps
/// one reference: evicting it once orphans the blob.
pub async fn renewal_keeps_one_reference<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let k = key("npm", "/left-pad");
    put(&*store, &k, entry(blob(1), 100, 1)).await;
    let mut renewed = entry(blob(1), 100, 9);
    renewed.validators.etag = Some("\"v2\"".to_owned());
    put(&*store, &k, renewed.clone()).await;
    assert_eq!(get(&*store, &k).await, Some(renewed));
    assert_eq!(orphans(&*store, later()).await, BTreeSet::new());
    assert_eq!(blob_digests(&*store).await, [blob(1)]);
    assert_eq!(cache_size(&*store, "npm").await, 100);

    evict(&*store, std::slice::from_ref(&k), &[], 10).await;
    assert_eq!(get(&*store, &k).await, None);
    assert_eq!(orphans(&*store, later()).await, BTreeSet::from([blob(1)]));
}

/// One `touch` call takes a whole batch: each entry's last-used time becomes the latest in the
/// batch, whatever the order, and never goes down; touches of missing keys are skipped; a blob's
/// last-used time is the latest of its entries'.
pub async fn touches_arrive_in_batches<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let k1 = key("npm", "one");
    let k2 = key("npm", "two");
    let k3 = key("pypi", "one");
    put(&*store, &k1, entry(blob(1), 10, 1)).await;
    put(&*store, &k2, entry(blob(2), 20, 1)).await;
    put(&*store, &k3, entry(blob(1), 10, 1)).await;

    // 1000 touches of k1 out of order, latest 500; and one each of k2, k3 and a missing key.
    let mut batch: Vec<Touch> = (0..1000u64)
        .map(|i| Touch {
            key: k1.clone(),
            at: at((i * 7919) % 499 + 2),
        })
        .collect();
    batch.insert(
        500,
        Touch {
            key: k1.clone(),
            at: at(500),
        },
    );
    batch.push(Touch {
        key: k2.clone(),
        at: at(300),
    });
    batch.push(Touch {
        key: k3.clone(),
        at: at(400),
    });
    batch.push(Touch {
        key: key("npm", "missing"),
        at: at(900),
    });
    store.touch(batch).await.unwrap();
    assert_eq!(get(&*store, &k1).await.unwrap().last_used, at(500));
    assert_eq!(get(&*store, &k2).await.unwrap().last_used, at(300));
    assert_eq!(get(&*store, &k3).await.unwrap().last_used, at(400));
    assert_eq!(get(&*store, &key("npm", "missing")).await, None);

    store
        .touch(vec![Touch {
            key: k1.clone(),
            at: at(3),
        }])
        .await
        .unwrap();
    assert_eq!(
        get(&*store, &k1).await.unwrap().last_used,
        at(500),
        "a touch never lowers a last-used time"
    );
    assert_eq!(entry_keys(&*store, "npm").await, ["two", "one"]);
    let summaries = blobs(&*store).await;
    assert_eq!(
        summaries,
        [
            BlobSummary {
                digest: blob(2),
                size: 20,
                last_used: at(300)
            },
            BlobSummary {
                digest: blob(1),
                size: 10,
                last_used: at(500)
            },
        ]
    );
    store.touch(Vec::new()).await.expect("an empty batch");
}

/// `insert_entry` records an entry only where there is none: the first insert counts its blob
/// as `put_entry` does; a second one, with another blob, changes nothing and records no blob.
pub async fn insert_never_replaces<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let k = key("actions", "e/1/v/refs/heads/main/npm-linux");
    let first = entry(blob(1), 100, 1);
    assert!(store.insert_entry(k.clone(), first.clone()).await.unwrap());
    assert_eq!(get(&*store, &k).await, Some(first.clone()));
    assert_eq!(cache_size(&*store, "actions").await, 100);

    assert!(
        !store
            .insert_entry(k.clone(), entry(blob(2), 200, 2))
            .await
            .unwrap(),
        "a second insert of the same key is refused"
    );
    assert_eq!(get(&*store, &k).await, Some(first));
    assert_eq!(blob_digests(&*store).await, [blob(1)]);
    assert_eq!(cache_size(&*store, "actions").await, 100);
    assert_eq!(store.total_size().await.unwrap(), 100);
    assert_eq!(orphans(&*store, later()).await, BTreeSet::new());

    assert_eq!(
        evict(&*store, std::slice::from_ref(&k), &[], 3).await,
        std::slice::from_ref(&k)
    );
    assert_eq!(orphans(&*store, later()).await, BTreeSet::from([blob(1)]));
    assert!(
        store
            .insert_entry(k.clone(), entry(blob(3), 300, 4))
            .await
            .unwrap(),
        "a key whose entry was evicted takes an insert again"
    );
    assert_eq!(blob_digests(&*store).await, [blob(3)]);
}

/// Of many concurrent inserts of one key, each with its own blob, exactly one inserts, and only
/// its blob is counted.
pub async fn concurrent_inserts_insert_once<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let k = key("actions", "r/1/refs/heads/main/v/key");
    let tasks: Vec<_> = (0..32_u32)
        .map(|i| {
            let (store, k) = (Arc::clone(&store), k.clone());
            tokio::spawn(async move {
                let inserted = store
                    .insert_entry(k, entry(blob(i), 100 + u64::from(i), 1))
                    .await?;
                Ok::<_, cachedaddy_api::Error>(inserted.then_some(i))
            })
        })
        .collect();
    let mut winners = Vec::new();
    for task in tasks {
        winners.extend(task.await.unwrap().unwrap());
    }
    let [winner] = winners[..] else {
        panic!("{} inserts succeeded, not one: {winners:?}", winners.len());
    };
    assert_eq!(get(&*store, &k).await.unwrap().digest, blob(winner));
    assert_eq!(blob_digests(&*store).await, [blob(winner)]);
    assert_eq!(
        store.total_size().await.unwrap(),
        100 + u64::from(winner),
        "losing inserts record no blob"
    );
}

/// `entries_with_prefix` lists exactly the cache's entries whose keys start with the prefix, in
/// byte order of their keys, with their entries, across pages, and nothing of other caches.
pub async fn entries_listed_by_prefix<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let keys = [
        "a",
        "ab",
        "ab\u{e9}",
        "abc",
        "abd",
        "abz",
        "ab/",
        "ac",
        "b",
        "\u{e9}t\u{e9}",
    ];
    for (i, k) in keys.iter().enumerate() {
        let n = u32::try_from(i).unwrap();
        put(
            &*store,
            &key("actions", k),
            entry(blob(n), 10, u64::from(n)),
        )
        .await;
    }
    put(&*store, &key("other", "abc"), entry(blob(99), 10, 1)).await;
    let listed = |prefix: &str| {
        let store = Arc::clone(&store);
        let prefix = prefix.to_owned();
        async move {
            collect(store.entries_with_prefix(cache("actions"), prefix))
                .await
                .unwrap()
        }
    };

    let found = listed("ab").await;
    let names: Vec<&str> = found.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        ["ab", "ab/", "abc", "abd", "abz", "ab\u{e9}"],
        "keys with the prefix, in byte order"
    );
    assert_eq!(
        found[2].1,
        entry(blob(3), 10, 3),
        "each key comes with its entry"
    );
    assert_eq!(
        listed("").await.len(),
        keys.len(),
        "the empty prefix lists the cache"
    );
    assert_eq!(listed("abca").await, []);
    assert_eq!(listed("zz").await, []);
    assert_eq!(
        listed("\u{e9}").await.len(),
        1,
        "a prefix past every ASCII key"
    );

    // More than a page (256 rows in both backends) of matches, followed by a key that sorts
    // right after them without the prefix.
    for i in 0..600_u32 {
        put(
            &*store,
            &key("actions", &format!("p/{i:04}")),
            entry(blob(1000 + i), 1, 1),
        )
        .await;
    }
    put(&*store, &key("actions", "p0"), entry(blob(5000), 1, 1)).await;
    let long = listed("p/").await;
    assert_eq!(long.len(), 600);
    assert!(
        long.windows(2)
            .all(|pair| pair[0].0.as_str() < pair[1].0.as_str()),
        "pages continue in order"
    );
    assert_eq!(long[599].0.as_str(), "p/0599");
}
