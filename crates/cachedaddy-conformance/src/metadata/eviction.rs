//! Blob references as eviction sees them: the eviction view and its listings, evicting entries
//! and blobs, orphans (their size, adopting strays, listing oldest first, forgetting in two
//! steps), blobs shared between caches, and counts kept exact under concurrent writers.

use std::collections::BTreeSet;
use std::sync::Arc;

use cachedaddy_api::{BlobSummary, Digest, EntryKey, EntrySummary, Orphan, Touch, Victims};

use super::{
    MetadataHarness, at, blob, blob_digests, blobs, cache, cache_size, entries, entry, entry_keys,
    evict, get, key, later, open, orphaned_size, orphans, put, used,
};
use crate::support::{collect, next};

/// The eviction view: a cache's size counts each blob it refers to once and in full, even when
/// another cache shares it; the total counts each blob once; entries come least recently used
/// first, only the cache's own; blobs least recently used first, by their latest entry.
pub async fn eviction_views<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (a, b, c) = (blob(1), blob(2), blob(3));
    put(&*store, &key("npm", "k1"), used(entry(a, 100, 1), 30)).await;
    put(&*store, &key("npm", "k2"), used(entry(a, 100, 1), 10)).await;
    put(&*store, &key("npm", "k3"), used(entry(b, 200, 1), 20)).await;
    put(&*store, &key("pypi", "k1"), used(entry(a, 100, 1), 50)).await;
    put(&*store, &key("pypi", "k2"), used(entry(c, 400, 1), 40)).await;

    assert_eq!(cache_size(&*store, "npm").await, 300);
    assert_eq!(cache_size(&*store, "pypi").await, 500);
    assert_eq!(cache_size(&*store, "maven").await, 0);
    assert_eq!(store.total_size().await.unwrap(), 700);

    let summary = |cache_name: &str, k: &str, digest, size, secs| EntrySummary {
        key: key(cache_name, k),
        digest,
        size,
        last_used: at(secs),
    };
    assert_eq!(
        entries(&*store, "npm").await,
        [
            summary("npm", "k2", a, 100, 10),
            summary("npm", "k3", b, 200, 20),
            summary("npm", "k1", a, 100, 30),
        ]
    );
    assert_eq!(
        entries(&*store, "pypi").await,
        [
            summary("pypi", "k2", c, 400, 40),
            summary("pypi", "k1", a, 100, 50),
        ]
    );
    assert_eq!(entries(&*store, "maven").await, Vec::<EntrySummary>::new());
    let blob_summary = |digest, size, secs| BlobSummary {
        digest,
        size,
        last_used: at(secs),
    };
    assert_eq!(
        blobs(&*store).await,
        [
            blob_summary(b, 200, 20),
            blob_summary(c, 400, 40),
            blob_summary(a, 100, 50),
        ]
    );
}

/// Listings longer than any page a backend reads at a time stay complete and in order, after a
/// burst of concurrent puts and after one large touch batch reorders them; a listing dropped
/// early is harmless.
pub async fn long_listings_stay_in_order<H: MetadataHarness>() {
    const COUNT: u32 = 700;
    let harness = H::new().await;
    let store = open(&harness).await;
    let name = |i: u32| format!("key-{i:04}");
    // Put concurrently, as a burst of misses does.
    let puts: Vec<_> = (0..COUNT)
        .map(|i| {
            let store = Arc::clone(&store);
            let k = key("bulk", &name(i));
            let e = entry(blob(i), u64::from(i) + 1, u64::from(COUNT - i));
            tokio::spawn(async move { store.put_entry(k, e).await })
        })
        .collect();
    for put in puts {
        put.await.unwrap().unwrap();
    }
    let newest_first: Vec<String> = (0..COUNT).rev().map(name).collect();
    assert_eq!(entry_keys(&*store, "bulk").await, newest_first);
    let digests: Vec<Digest> = (0..COUNT).rev().map(blob).collect();
    assert_eq!(blob_digests(&*store).await, digests);
    let total: u64 = (1..=u64::from(COUNT)).sum();
    assert_eq!(cache_size(&*store, "bulk").await, total);

    let batch = (0..COUNT)
        .map(|i| Touch {
            key: key("bulk", &name(i)),
            at: at(10_000 + u64::from(i)),
        })
        .collect();
    store.touch(batch).await.unwrap();
    let in_order: Vec<String> = (0..COUNT).map(name).collect();
    assert_eq!(entry_keys(&*store, "bulk").await, in_order);
    let digests: Vec<Digest> = (0..COUNT).map(blob).collect();
    assert_eq!(blob_digests(&*store).await, digests);

    // A policy reads only as far as it needs.
    let mut partial = store.entries_by_last_used(cache("bulk"));
    let first = next(&mut partial).await.unwrap().unwrap();
    assert_eq!(first.key, key("bulk", &name(0)));
    drop(partial);
    assert_eq!(cache_size(&*store, "bulk").await, total);
}

/// `evict` drops the chosen entries, and every entry of any cache referring to a chosen blob,
/// and returns each entry it dropped once; blobs at zero are orphaned at its `now`; evicting
/// what is already gone changes nothing and returns nothing.
pub async fn evict_entries_and_blobs<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (a, b, c) = (blob(1), blob(2), blob(3));
    let (npm1, npm2) = (key("npm", "k1"), key("npm", "k2"));
    let (pypi1, pypi2) = (key("pypi", "k1"), key("pypi", "k2"));
    put(&*store, &npm1, entry(a, 100, 1)).await;
    put(&*store, &npm2, entry(b, 200, 1)).await;
    put(&*store, &pypi1, entry(b, 200, 1)).await;
    put(&*store, &pypi2, entry(c, 400, 1)).await;

    let dropped = evict(&*store, std::slice::from_ref(&npm1), &[b], 50).await;
    assert_eq!(dropped, [npm1.clone(), npm2.clone(), pypi1.clone()]);
    for gone in [&npm1, &npm2, &pypi1] {
        assert_eq!(get(&*store, gone).await, None, "{gone:?} was not evicted");
    }
    assert!(get(&*store, &pypi2).await.is_some());
    assert_eq!(orphans(&*store, at(50)).await, BTreeSet::new());
    assert_eq!(orphans(&*store, at(51)).await, BTreeSet::from([a, b]));
    assert_eq!(blob_digests(&*store).await, [c]);
    assert_eq!(cache_size(&*store, "npm").await, 0);
    assert_eq!(cache_size(&*store, "pypi").await, 400);
    assert_eq!(entry_keys(&*store, "npm").await, Vec::<String>::new());
    assert_eq!(entry_keys(&*store, "pypi").await, ["k2"]);
    assert_eq!(store.total_size().await.unwrap(), 700);

    // Again, and with victims that never existed: no error, and nothing moves.
    let dropped = evict(&*store, &[npm1, key("npm", "never")], &[b, blob(9)], 60).await;
    assert_eq!(dropped, Vec::<EntryKey>::new());
    assert_eq!(orphans(&*store, at(51)).await, BTreeSet::from([a, b]));
    assert_eq!(blob_digests(&*store).await, [c]);
    assert_eq!(evict(&*store, &[], &[], 70).await, Vec::<EntryKey>::new());

    // An entry named both itself and through its blob is dropped, and returned, once.
    let dropped = evict(&*store, std::slice::from_ref(&pypi2), &[c], 80).await;
    assert_eq!(dropped, [pypi2]);
}

/// `orphaned_size` is the part of `total_size` no entry refers to: it grows when a blob's last
/// reference goes, shrinks when the blob is referred to again or forgotten, and counts a shared
/// blob only once no cache refers to it.
pub async fn orphaned_size_follows_the_orphans<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (a, b) = (blob(1), blob(2));
    put(&*store, &key("npm", "k1"), entry(a, 100, 1)).await;
    put(&*store, &key("pypi", "k1"), entry(a, 100, 1)).await;
    put(&*store, &key("npm", "k2"), entry(b, 200, 1)).await;
    assert_eq!(orphaned_size(&*store).await, 0);

    evict(&*store, &[key("npm", "k1")], &[], 10).await;
    assert_eq!(orphaned_size(&*store).await, 0, "pypi still refers to it");
    evict(&*store, &[key("pypi", "k1"), key("npm", "k2")], &[], 20).await;
    assert_eq!(orphaned_size(&*store).await, 300);
    assert_eq!(store.total_size().await.unwrap(), 300);

    // Referred to again: no longer orphaned.
    put(&*store, &key("npm", "again"), entry(b, 200, 30)).await;
    assert_eq!(orphaned_size(&*store).await, 100);
    // A replaced entry's blob is orphaned by the put.
    put(&*store, &key("npm", "again"), entry(blob(3), 50, 40)).await;
    assert_eq!(orphaned_size(&*store).await, 300);

    assert!(store.forget_orphan(a).await.unwrap());
    assert_eq!(orphaned_size(&*store).await, 200);
    assert!(store.forget_orphan(b).await.unwrap());
    assert_eq!(orphaned_size(&*store).await, 0);
    assert_eq!(store.total_size().await.unwrap(), 50);
}

/// Startup reconciliation's two calls: `known_blobs` says which digests have a record,
/// referenced or orphaned; `adopt_orphans` records only the unknown ones, as orphans at its
/// `now` counted in both sizes, which the orphan two-step then forgets; a blob referred to
/// before or after its adoption keeps its reference.
pub async fn strays_are_adopted_as_orphans<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (referenced, orphaned, stray, raced) = (blob(1), blob(2), blob(3), blob(4));
    put(&*store, &key("npm", "k1"), entry(referenced, 100, 1)).await;
    put(&*store, &key("npm", "k2"), entry(orphaned, 200, 1)).await;
    evict(&*store, &[key("npm", "k2")], &[], 10).await;

    let known = store
        .known_blobs(vec![stray, referenced, orphaned, raced])
        .await
        .unwrap();
    assert_eq!(known, [false, true, true, false]);
    assert_eq!(
        store.known_blobs(Vec::new()).await.unwrap(),
        Vec::<bool>::new()
    );

    // A commit wins the race for `raced` between the two calls.
    put(&*store, &key("pypi", "k"), entry(raced, 400, 15)).await;
    let adopted = store
        .adopt_orphans(
            vec![
                (stray, 800),
                (referenced, 100),
                (orphaned, 200),
                (raced, 400),
            ],
            at(20),
        )
        .await
        .unwrap();
    assert_eq!(adopted, 1, "only the stray had no record");
    assert_eq!(store.total_size().await.unwrap(), 1500);
    assert_eq!(orphaned_size(&*store).await, 1000);
    assert_eq!(orphans(&*store, at(20)).await, BTreeSet::from([orphaned]));
    assert_eq!(
        orphans(&*store, at(21)).await,
        BTreeSet::from([orphaned, stray])
    );
    assert_eq!(blob_digests(&*store).await, [referenced, raced]);
    assert_eq!(cache_size(&*store, "pypi").await, 400);
    assert_eq!(
        store
            .adopt_orphans(vec![(stray, 800)], at(30))
            .await
            .unwrap(),
        0,
        "adopted once"
    );
    assert_eq!(
        orphans(&*store, at(21)).await,
        BTreeSet::from([orphaned, stray])
    );

    // Referred to after its adoption, the stray is a blob like any other.
    put(&*store, &key("npm", "late"), entry(stray, 800, 40)).await;
    assert!(!store.forget_orphan(stray).await.unwrap());
    assert_eq!(orphaned_size(&*store).await, 200);
    assert_eq!(store.total_size().await.unwrap(), 1500);
    assert!(store.forget_orphan(orphaned).await.unwrap());
    assert_eq!(orphaned_size(&*store).await, 0);
}

/// A blob two caches share stays referenced, and is not forgotten, until neither refers to it.
pub async fn shared_blob_kept_while_referenced<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let shared = blob(1);
    let (npm, pypi) = (key("npm", "k"), key("pypi", "k"));
    put(&*store, &npm, entry(shared, 100, 1)).await;
    put(&*store, &pypi, entry(shared, 100, 1)).await;

    evict(&*store, std::slice::from_ref(&npm), &[], 10).await;
    assert_eq!(orphans(&*store, later()).await, BTreeSet::new());
    assert_eq!(blob_digests(&*store).await, [shared]);
    assert!(get(&*store, &pypi).await.is_some());
    assert_eq!(cache_size(&*store, "npm").await, 0);
    assert_eq!(cache_size(&*store, "pypi").await, 100);
    assert!(!store.forget_orphan(shared).await.unwrap());
    assert_eq!(store.total_size().await.unwrap(), 100);

    evict(&*store, &[pypi], &[], 20).await;
    assert_eq!(orphans(&*store, at(21)).await, BTreeSet::from([shared]));
    assert_eq!(blob_digests(&*store).await, Vec::<Digest>::new());
}

/// `orphans` lists the oldest first (by orphaned time, then digest), each with its size and
/// when it was orphaned: the sweep, short of space, deletes the oldest first and stops once it
/// has freed enough.
pub async fn orphans_are_listed_oldest_first<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (a, b, c, d) = (blob(1), blob(2), blob(3), blob(4));
    put(&*store, &key("npm", "b"), entry(b, 200, 1)).await;
    put(&*store, &key("npm", "a"), entry(a, 100, 1)).await;
    put(&*store, &key("npm", "c"), entry(c, 300, 1)).await;
    put(&*store, &key("npm", "d"), entry(d, 400, 1)).await;
    evict(&*store, &[key("npm", "b")], &[], 30).await;
    evict(&*store, &[key("npm", "a"), key("npm", "d")], &[], 20).await;
    evict(&*store, &[key("npm", "c")], &[], 10).await;
    let stray = blob(5);
    store.adopt_orphans(vec![(stray, 50)], at(5)).await.unwrap();

    let (first, second) = if a < d {
        ((a, 100), (d, 400))
    } else {
        ((d, 400), (a, 100))
    };
    let orphan = |(digest, size): (Digest, u64), secs| Orphan {
        digest,
        size,
        orphaned_at: at(secs),
    };
    assert_eq!(
        collect(store.orphans(later())).await.unwrap(),
        [
            orphan((stray, 50), 5),
            orphan((c, 300), 10),
            orphan(first, 20),
            orphan(second, 20),
            orphan((b, 200), 30),
        ]
    );
    assert_eq!(
        collect(store.orphans(at(20))).await.unwrap(),
        [orphan((stray, 50), 5), orphan((c, 300), 10)],
        "strictly before the time"
    );
}

/// The orphan sweep's two steps: `orphans` lists blobs orphaned before its time; then
/// `forget_orphan` drops each record only if still unreferenced, saying whether it did. A blob
/// referred to again in between is kept; a forgotten blob can come back.
pub async fn orphans_are_forgotten_in_two_steps<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let (a, b) = (blob(1), blob(2));
    put(&*store, &key("npm", "k1"), entry(a, 100, 1)).await;
    put(&*store, &key("npm", "k2"), entry(b, 200, 1)).await;
    evict(&*store, &[key("npm", "k1")], &[], 10).await;
    evict(&*store, &[key("npm", "k2")], &[], 30).await;

    assert_eq!(orphans(&*store, at(20)).await, BTreeSet::from([a]));
    assert_eq!(orphans(&*store, at(31)).await, BTreeSet::from([a, b]));

    assert!(store.forget_orphan(a).await.unwrap());
    assert!(!store.forget_orphan(a).await.unwrap(), "forgotten twice");
    assert_eq!(orphans(&*store, at(31)).await, BTreeSet::from([b]));
    assert_eq!(store.total_size().await.unwrap(), 200);

    // b is listed, then referred to again before the sweep forgets it.
    put(&*store, &key("pypi", "k"), entry(b, 200, 40)).await;
    assert!(!store.forget_orphan(b).await.unwrap());
    assert_eq!(orphans(&*store, later()).await, BTreeSet::new());
    assert_eq!(blob_digests(&*store).await, [b]);
    assert!(
        !store.forget_orphan(blob(9)).await.unwrap(),
        "an unknown blob"
    );

    // A forgotten blob, fetched again, has a record and a reference again.
    put(&*store, &key("npm", "again"), entry(a, 100, 50)).await;
    assert_eq!(store.total_size().await.unwrap(), 300);
    assert_eq!(blob_digests(&*store).await, [b, a]);
}

/// Concurrent callers cannot make a count drift: 64 concurrent puts referring to one blob from
/// two caches, then 64 concurrent evictions, leave it orphaned exactly once.
pub async fn concurrent_writers_keep_counts<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let shared = blob(1);
    let keys: Vec<EntryKey> = (0..64)
        .map(|i| key(if i % 2 == 0 { "npm" } else { "pypi" }, &format!("k{i}")))
        .collect();
    let tasks: Vec<_> = keys
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, k)| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let secs = 1 + u64::try_from(i).unwrap();
                store.put_entry(k.clone(), entry(shared, 100, secs)).await?;
                store
                    .touch(vec![Touch {
                        key: k,
                        at: at(secs + 100),
                    }])
                    .await
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(blob_digests(&*store).await, [shared]);
    assert_eq!(cache_size(&*store, "npm").await, 100);
    assert_eq!(cache_size(&*store, "pypi").await, 100);
    assert_eq!(store.total_size().await.unwrap(), 100);
    assert_eq!(blobs(&*store).await[0].last_used, at(164));

    let tasks: Vec<_> = keys
        .into_iter()
        .map(|k| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                store
                    .evict(
                        Victims {
                            entries: vec![k],
                            blobs: Vec::new(),
                        },
                        at(500),
                    )
                    .await
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(orphans(&*store, later()).await, BTreeSet::from([shared]));
    assert_eq!(cache_size(&*store, "npm").await, 0);
    assert_eq!(cache_size(&*store, "pypi").await, 0);
    assert!(store.forget_orphan(shared).await.unwrap());
    assert_eq!(store.total_size().await.unwrap(), 0);
}

/// `blob_caches` names each cache whose entries refer to a blob, once, in name order, and
/// follows replacements and evictions.
pub async fn blob_caches_name_who_refers<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let caches = |digest: Digest| {
        let store = Arc::clone(&store);
        async move {
            store
                .blob_caches(digest)
                .await
                .unwrap()
                .into_iter()
                .map(|name| name.as_str().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        caches(blob(1)).await,
        Vec::<String>::new(),
        "a blob with no record"
    );
    put(&*store, &key("pypi", "a"), entry(blob(1), 10, 1)).await;
    put(&*store, &key("actions", "x"), entry(blob(1), 10, 1)).await;
    put(&*store, &key("actions", "y"), entry(blob(1), 10, 1)).await;
    put(&*store, &key("npm", "b"), entry(blob(2), 10, 1)).await;
    assert_eq!(caches(blob(1)).await, ["actions", "pypi"]);
    assert_eq!(caches(blob(2)).await, ["npm"]);
    put(&*store, &key("pypi", "a"), entry(blob(2), 10, 2)).await;
    assert_eq!(
        caches(blob(1)).await,
        ["actions"],
        "a replaced entry no longer refers"
    );
    assert_eq!(caches(blob(2)).await, ["npm", "pypi"]);
    evict(&*store, &[key("actions", "x")], &[], 3).await;
    assert_eq!(
        caches(blob(1)).await,
        ["actions"],
        "one entry of the cache still refers"
    );
    evict(&*store, &[key("actions", "y")], &[], 3).await;
    assert_eq!(caches(blob(1)).await, Vec::<String>::new(), "an orphan");
}
