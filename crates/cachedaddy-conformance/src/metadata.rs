//! The suite for any [`MetadataStore`], and the [`EvictionView`] it provides.
//!
//! Reference counts are not part of the trait, so the cases read them through what they decide:
//! a blob is in [`EvictionView::blobs_by_last_used`] while referenced, in
//! [`MetadataStore::orphans`] once at zero, and [`MetadataStore::forget_orphan`] drops it only
//! then.

#![allow(
    clippy::missing_panics_doc,
    reason = "every case is a test: it panics, naming what failed, when the store breaks the contract"
)]

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use std::collections::BTreeMap;

use cachedaddy_api::{
    BlobSummary, CacheKey, CacheName, Digest, Dimension, DimensionKind, Entry, EntryKey,
    EntrySummary, GroupUsage, Headers, MetadataStore, Orphan, Period, Result, StatsCounts,
    StatsFlush, StatsQuery, StatsRow, Touch, UsageOrder, Validators, Victims,
};

use crate::support::{collect, next, sha256};

/// A fresh, empty metadata store for one case, which a case can close and open again.
pub trait MetadataHarness: Send + Sync + Sized + 'static {
    /// Why the suite cannot run here (no database server to run it against), if it cannot; each
    /// case then passes after printing the reason.
    #[must_use]
    fn skip() -> Option<String> {
        None
    }

    /// Makes the place the store lives (a file, a database schema), empty. Dropping the harness
    /// may remove it.
    fn new() -> impl Future<Output = Self> + Send;

    /// Opens the store, creating it the first time. A case calls it again only after dropping
    /// every handle the previous call returned.
    fn open(&self) -> impl Future<Output = Result<Arc<dyn MetadataStore>>> + Send;

    /// With the store closed, records in it a schema version newer than this build's, as a later
    /// release would have written.
    fn record_newer_version(&self) -> impl Future<Output = ()> + Send;
}

async fn open<H: MetadataHarness>(harness: &H) -> Arc<dyn MetadataStore> {
    harness
        .open()
        .await
        .unwrap_or_else(|error| panic!("opening the store: {error}"))
}

/// A fixed point in time, `secs` seconds after an arbitrary origin.
fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
}

/// Long after every time a case uses.
fn later() -> SystemTime {
    at(1_000_000)
}

fn cache(name: &str) -> CacheName {
    CacheName::new(name).unwrap()
}

fn key(cache_name: &str, key: &str) -> EntryKey {
    EntryKey {
        cache: cache(cache_name),
        key: CacheKey::new(key),
    }
}

/// The blob named `n` (its digest only: metadata never sees bytes).
fn blob(n: u32) -> Digest {
    sha256(&n.to_be_bytes())
}

/// An entry for `digest`, fetched and last used at `secs`.
fn entry(digest: Digest, size: u64, secs: u64) -> Entry {
    let mut headers = Headers::new();
    headers.append("Content-Type", "application/octet-stream");
    headers.append("x-repeated", "one");
    headers.append("x-repeated", "two");
    Entry {
        digest,
        size,
        headers,
        validators: Validators {
            etag: Some(format!("\"{secs}\"")),
            last_modified: None,
        },
        fetched_at: at(secs),
        last_used: at(secs),
        group: None,
    }
}

fn used(mut entry: Entry, secs: u64) -> Entry {
    entry.last_used = at(secs);
    entry
}

async fn put(store: &dyn MetadataStore, key: &EntryKey, entry: Entry) {
    store
        .put_entry(key.clone(), entry)
        .await
        .unwrap_or_else(|error| panic!("put_entry {key:?}: {error}"));
}

async fn get(store: &dyn MetadataStore, key: &EntryKey) -> Option<Entry> {
    store.get_entry(key.clone()).await.unwrap()
}

async fn orphans(store: &dyn MetadataStore, before: SystemTime) -> BTreeSet<Digest> {
    collect(store.orphans(before))
        .await
        .unwrap()
        .into_iter()
        .map(|orphan| orphan.digest)
        .collect()
}

async fn blobs(store: &dyn MetadataStore) -> Vec<BlobSummary> {
    collect(store.blobs_by_last_used()).await.unwrap()
}

async fn blob_digests(store: &dyn MetadataStore) -> Vec<Digest> {
    blobs(store).await.into_iter().map(|b| b.digest).collect()
}

async fn entries(store: &dyn MetadataStore, cache_name: &str) -> Vec<EntrySummary> {
    collect(store.entries_by_last_used(cache(cache_name)))
        .await
        .unwrap()
}

async fn entry_keys(store: &dyn MetadataStore, cache_name: &str) -> Vec<String> {
    entries(store, cache_name)
        .await
        .into_iter()
        .map(|e| e.key.key.as_str().to_owned())
        .collect()
}

async fn cache_size(store: &dyn MetadataStore, cache_name: &str) -> u64 {
    store.cache_size(cache(cache_name)).await.unwrap()
}

/// Evicts, and returns the entries dropped, sorted.
async fn evict(
    store: &dyn MetadataStore,
    entries: &[EntryKey],
    blobs: &[Digest],
    secs: u64,
) -> Vec<EntryKey> {
    let mut dropped = store
        .evict(
            Victims {
                entries: entries.to_vec(),
                blobs: blobs.to_vec(),
            },
            at(secs),
        )
        .await
        .unwrap();
    dropped.sort();
    dropped
}

async fn orphaned_size(store: &dyn MetadataStore) -> u64 {
    store.orphaned_size().await.unwrap()
}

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

/// State documents: absent until put, read back byte for byte (empty and binary values too),
/// replaced whole, independent of each other and of entries, kept across a close and an open,
/// and concurrent puts of one key leave one of the values whole.
pub async fn state_documents<H: MetadataHarness>() {
    use cachedaddy_api::Bytes;

    let harness = H::new().await;
    let store = open(&harness).await;
    let read = |store: Arc<dyn MetadataStore>, key: &str| {
        let key = key.to_owned();
        async move { store.state(key).await.unwrap() }
    };
    assert_eq!(read(Arc::clone(&store), "acme/account").await, None);
    let binary = Bytes::from((0..=255_u8).collect::<Vec<_>>());
    store
        .put_state("acme/account".to_owned(), binary.clone())
        .await
        .unwrap();
    store
        .put_state("acme/empty".to_owned(), Bytes::new())
        .await
        .unwrap();
    assert_eq!(read(Arc::clone(&store), "acme/account").await, Some(binary));
    assert_eq!(
        read(Arc::clone(&store), "acme/empty").await,
        Some(Bytes::new())
    );
    assert_eq!(read(Arc::clone(&store), "acme/accoun").await, None);
    store
        .put_state("acme/account".to_owned(), Bytes::from_static(b"second"))
        .await
        .unwrap();
    assert_eq!(
        read(Arc::clone(&store), "acme/account").await,
        Some(Bytes::from_static(b"second"))
    );
    // State is not an entry: no cache sees it, and it costs no storage.
    assert_eq!(store.total_size().await.unwrap(), 0);
    assert_eq!(blobs(&*store).await, []);

    let values: Vec<Bytes> = (0..16_u8).map(|i| Bytes::from(vec![i; 4096])).collect();
    let mut puts = Vec::new();
    for value in &values {
        let (store, value) = (Arc::clone(&store), value.clone());
        puts.push(tokio::spawn(async move {
            store.put_state("acme/raced".to_owned(), value).await
        }));
    }
    for put in puts {
        put.await.unwrap().unwrap();
    }
    let raced = read(Arc::clone(&store), "acme/raced").await.unwrap();
    assert!(values.contains(&raced), "a raced value came back mixed");
    drop(store);

    let store = open(&harness).await;
    assert_eq!(
        read(Arc::clone(&store), "acme/account").await,
        Some(Bytes::from_static(b"second"))
    );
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

/// The store keeps its data across a close and an open, records its schema version, and refuses
/// to open a store whose recorded version is newer than this build's, saying so (R49).
pub async fn schema_version_checked_on_open<H: MetadataHarness>() {
    let harness = H::new().await;
    let k = key("npm", "k");
    let kept = entry(blob(1), 100, 1);
    let store = open(&harness).await;
    put(&*store, &k, kept.clone()).await;
    drop(store);

    let store = open(&harness).await;
    assert_eq!(get(&*store, &k).await, Some(kept));
    assert_eq!(cache_size(&*store, "npm").await, 100);
    drop(store);

    harness.record_newer_version().await;
    match harness.open().await {
        Ok(store) => panic!("a store of a newer schema version opened: {store:?}"),
        Err(error) => assert!(
            error.to_string().contains("version"),
            "the refusal does not name the version: {error}"
        ),
    }
}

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
/// it names, ordered by start, cache, kind (`cache`, `client`, `group`, by bytes) and name.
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
                    Dimension::Client("office".to_owned()),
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
            (2, s("npm"), "client", s("office"), 2),
            (2, s("npm"), "group", s("lodash"), 2),
            (2, s("npm"), "group", s("react"), 2),
            (2, s("pypi"), "group", s("numpy"), 2),
        ],
        "one hour, every row, in order"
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
