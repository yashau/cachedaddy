//! The evictor, in process. First the policies alone and combined, the sweep and
//! reconciliation, over a real redb store and filesystem blobs; then, through the fetcher's
//! harness, that what is in use is kept, the orphan race, a full disk and the hot index.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    BlobStore, BlobSummary, BoxFuture, BoxStream, ByteRange, ByteSize, ByteStream, CacheKey,
    CacheName, Digest, Entry, EntryKey, EntrySummary, Error, EvictionView, Headers, MetadataStore,
    Orphan, Result, Stream, Touch, Validators, Victims,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_conformance::support::{body_of, data, sha256};
use cachedaddy_meta_redb::RedbMetadataStore;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::TokioIo;
use tokio::sync::{Notify, Semaphore};

use super::{CacheLimits, Evictor, Limits, Pass, Reconciled, built_in, next};
use crate::fetch::tests::{Harness, Reply, Setup, read_some};
use crate::fetch::{Fetcher, Options};
use crate::{InProcessCoordinator, Metrics, settings};

mod replicas;
mod room;

// ---------------------------------------------------------------------------------------------
// Helpers.

fn name(cache: &str) -> CacheName {
    CacheName::new(cache).unwrap()
}

fn key(cache: &str, k: &str) -> EntryKey {
    EntryKey {
        cache: name(cache),
        key: CacheKey::new(k),
    }
}

fn limits(caches: Vec<CacheLimits>, max_size: Option<u64>, low_water: u8) -> Limits {
    Limits {
        caches,
        max_size,
        low_water,
    }
}

fn cache(cache: &str, max_size: Option<u64>, max_idle: Option<Duration>) -> CacheLimits {
    CacheLimits {
        name: name(cache),
        ecosystem: "proto".to_owned(),
        max_size,
        max_idle,
        max_size_per_repository: None,
        outside_budget: false,
        uploads: false,
    }
}

fn mins(n: u64) -> Duration {
    Duration::from_secs(60 * n)
}

/// An evictor over `fetcher` for `limits`, with `grace` as the orphan grace and no early sweep
/// for want of room (whatever room the machine running the tests has).
async fn evictor(
    fetcher: &Fetcher,
    metrics: &Metrics,
    limits: &Limits,
    grace: Duration,
) -> Evictor {
    let settings = settings::Eviction {
        low_water: limits.low_water,
        orphan_grace: cachedaddy_api::HumanDuration(grace),
        free_space_low: settings::SpaceMark::Percent(0),
        ..settings::Eviction::default()
    };
    evictor_with(fetcher, metrics, limits, settings).await
}

/// An evictor over `fetcher` for `limits`, with `settings`.
async fn evictor_with(
    fetcher: &Fetcher,
    metrics: &Metrics,
    limits: &Limits,
    settings: settings::Eviction,
) -> Evictor {
    let caches = limits
        .caches
        .iter()
        .map(|c| (c.name.clone(), c.ecosystem.clone()))
        .collect();
    Evictor::new(
        fetcher,
        metrics,
        settings,
        built_in(limits).await.unwrap(),
        caches,
    )
}

/// The sum of a metric's series whose labels include every one of `labels`.
fn metric(metrics: &Metrics, name: &str, labels: &[(&str, &str)]) -> u64 {
    metrics
        .render()
        .unwrap()
        .lines()
        .filter(|line| line.starts_with(name) && !line.starts_with('#'))
        .filter(|line| {
            labels
                .iter()
                .all(|(label, value)| line.contains(&format!("{label}=\"{value}\"")))
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// Waits up to five seconds for `done`.
async fn eventually(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within five seconds");
}

// ---------------------------------------------------------------------------------------------
// The store fixture: redb and filesystem blobs, and a fetcher for the pins and the hot index.

struct Store {
    _dir: tempfile::TempDir,
    blob: Arc<dyn BlobStore>,
    metadata: Arc<dyn MetadataStore>,
    fetcher: Fetcher,
    metrics: Arc<Metrics>,
}

impl Store {
    async fn new() -> Self {
        Self::with(|blob| blob).await
    }

    /// A store whose filesystem blob store is wrapped by `wrap`.
    async fn with(wrap: impl FnOnce(Arc<dyn BlobStore>) -> Arc<dyn BlobStore>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let blob: Arc<dyn BlobStore> = wrap(Arc::new(
            FsBlobStore::open(dir.path().join("blobs")).await.unwrap(),
        ));
        let metadata: Arc<dyn MetadataStore> = Arc::new(
            RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(1 << 20))
                .await
                .unwrap(),
        );
        let metrics = Arc::new(Metrics::new().unwrap());
        let fetcher = Fetcher::new(
            Arc::clone(&blob),
            Arc::clone(&metadata),
            Arc::new(InProcessCoordinator::new()),
            &metrics,
            Options {
                spool: dir.path().join("spool"),
                memory: 64 << 20,
                set_aside: 0,
                touch_interval: Duration::from_hours(1),
                upstream_roots: None,
            },
        )
        .unwrap();
        Self {
            _dir: dir,
            blob,
            metadata,
            fetcher,
            metrics,
        }
    }

    /// Stores `size` bytes made from `seed`, and an entry for them last used `idle` ago.
    async fn put(&self, cache: &str, k: &str, seed: u64, size: u64, idle: Duration) -> Digest {
        let bytes = data(usize::try_from(size).unwrap(), seed);
        let digest = sha256(&bytes);
        self.blob
            .put(digest, size, body_of(&bytes, 64 << 10))
            .await
            .unwrap();
        self.entry(cache, k, digest, size, idle).await;
        digest
    }

    /// An entry for `digest`, last used `idle` ago; its bytes are not stored.
    async fn entry(&self, cache: &str, k: &str, digest: Digest, size: u64, idle: Duration) {
        let at = SystemTime::now() - idle;
        let entry = Entry {
            digest,
            size,
            headers: Headers::new(),
            validators: Validators::default(),
            fetched_at: at,
            last_used: at,
            group: None,
        };
        self.metadata.put_entry(key(cache, k), entry).await.unwrap();
    }

    async fn keys(&self, cache: &str) -> Vec<String> {
        let mut keys = Vec::new();
        let mut entries = self.metadata.entries_by_last_used(name(cache));
        while let Some(entry) = next(&mut entries).await {
            keys.push(entry.unwrap().key.key.as_str().to_owned());
        }
        keys
    }

    async fn size(&self, cache: &str) -> u64 {
        self.metadata.cache_size(name(cache)).await.unwrap()
    }

    async fn evictor(&self, limits: &Limits, grace: Duration) -> Evictor {
        evictor(&self.fetcher, &self.metrics, limits, grace).await
    }

    fn evictions(&self, cache: &str, reason: &str) -> u64 {
        metric(
            &self.metrics,
            "cachedaddy_evictions_total",
            &[("cache", cache), ("reason", reason)],
        )
    }
}

// ---------------------------------------------------------------------------------------------
// The policies.

#[tokio::test]
async fn idle_age_drops_only_entries_unused_for_longer() {
    let s = Store::new().await;
    s.put("a", "old", 1, 100, mins(120)).await;
    s.put("a", "new", 2, 100, mins(1)).await;
    s.put("b", "old", 3, 100, mins(120)).await;
    let evictor = s
        .evictor(
            &limits(vec![cache("a", None, Some(mins(60)))], None, 95),
            mins(10),
        )
        .await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    assert_eq!(s.keys("a").await, ["new"]);
    assert_eq!(
        s.keys("b").await,
        ["old"],
        "another cache's limits are its own"
    );
    assert_eq!(s.evictions("a", "idle-age"), 1);
    assert_eq!(
        s.metrics.stats.totals("a").evictions,
        1,
        "the stats history counts what the instrument does"
    );
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "nothing more is idle"
    );
}

#[tokio::test]
async fn max_size_drops_the_least_recently_used_down_to_the_low_water_mark() {
    let s = Store::new().await;
    for i in 0..11 {
        s.put("a", &format!("k{i:02}"), i, 100, mins(20 - i)).await;
    }
    s.put("b", "big", 99, 5000, mins(60)).await;
    assert_eq!(s.size("a").await, 1100);
    // Past 1000: down to 95% of it, 950, so two entries go.
    let evictor = s
        .evictor(
            &limits(vec![cache("a", Some(1000), None)], None, 95),
            mins(10),
        )
        .await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 2);
    assert_eq!(s.size("a").await, 900);
    let rest: Vec<String> = (2..11).map(|i| format!("k{i:02}")).collect();
    assert_eq!(s.keys("a").await, rest, "the least recently used went");
    assert_eq!(s.keys("b").await, ["big"]);
    assert_eq!(s.evictions("a", "max-size"), 2);
}

/// A writing cache's limits: per repository, and outside the global budget or not.
fn writing(cache_name: &str, per_repository: Option<u64>, outside_budget: bool) -> CacheLimits {
    CacheLimits {
        max_size_per_repository: per_repository,
        outside_budget,
        uploads: true,
        ..cache(cache_name, None, None)
    }
}

#[tokio::test]
async fn a_repository_past_its_size_loses_its_least_recently_used_and_no_other_does() {
    let s = Store::new().await;
    // Repository 1: six entries of 100 bytes, committed and upload parts alike (the part counts
    // too), oldest first; repository 2: two older ones, under the limit.
    for i in 0..5 {
        s.put(
            "actions",
            &format!("e/1/v/refs%2Fheads%2Fmain/k{i}"),
            i,
            100,
            mins(30 - i),
        )
        .await;
    }
    s.put("actions", "p/1/upload/whole", 5, 100, mins(10)).await;
    s.put("actions", "e/2/v/refs%2Fheads%2Fmain/old", 6, 100, mins(60))
        .await;
    s.put(
        "actions",
        "e/2/v/refs%2Fheads%2Fmain/older",
        7,
        100,
        mins(90),
    )
    .await;
    // Repository 1 holds 600, past its 500: down to 95% of it, 475, so two go.
    let evictor = s
        .evictor(
            &limits(vec![writing("actions", Some(500), true)], None, 95),
            mins(10),
        )
        .await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 2);
    let mut left = s.keys("actions").await;
    left.sort();
    assert_eq!(
        left,
        [
            "e/1/v/refs%2Fheads%2Fmain/k2",
            "e/1/v/refs%2Fheads%2Fmain/k3",
            "e/1/v/refs%2Fheads%2Fmain/k4",
            "e/2/v/refs%2Fheads%2Fmain/old",
            "e/2/v/refs%2Fheads%2Fmain/older",
            "p/1/upload/whole",
        ],
        "repository 1's least recently used went; repository 2's older entries stayed"
    );
    assert_eq!(s.evictions("actions", "repository-size"), 2);
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
}

#[tokio::test]
async fn a_size_limit_never_takes_an_upload_in_progress_and_takes_an_expired_one() {
    // The cache's own size, and the global budget for a cache inside it: each meets its limit
    // from the other entries. The upload in progress: its reservation, used 50 minutes ago, and
    // its blocks, one older than its time to live (an hour) but held with the newest. Another
    // upload, unused for two hours, has expired.
    let budget = limits(vec![writing("actions", None, false)], Some(500), 95);
    let own = limits(
        vec![CacheLimits {
            max_size: Some(500),
            ..writing("actions", None, true)
        }],
        None,
        95,
    );
    for (limits, reason) in [(own, "max-size"), (budget, "budget")] {
        let s = Store::new().await;
        s.put("actions", "p/1/old/whole", 1, 100, mins(120)).await;
        s.put("actions", "p/1/up/block/a", 2, 100, mins(90)).await;
        s.put("actions", "r/1/v/refs%2Fheads%2Fmain/k", 3, 0, mins(50))
            .await;
        for i in 0..4 {
            s.put(
                "actions",
                &format!("e/1/v/refs%2Fheads%2Fmain/e{i}"),
                10 + i,
                100,
                mins(40 - 10 * i),
            )
            .await;
        }
        s.put("actions", "p/1/up/block/b", 4, 100, mins(1)).await;
        // 700 bytes, past 500: down to 475, so 225 go: the expired upload and the two least
        // recently used entries; the upload in progress, older than both, stays.
        let evictor = s.evictor(&limits, mins(10)).await;
        assert_eq!(evictor.pass().await.unwrap().evicted, 3, "{reason}");
        let mut left = s.keys("actions").await;
        left.sort();
        assert_eq!(
            left,
            [
                "e/1/v/refs%2Fheads%2Fmain/e2",
                "e/1/v/refs%2Fheads%2Fmain/e3",
                "p/1/up/block/a",
                "p/1/up/block/b",
                "r/1/v/refs%2Fheads%2Fmain/k",
            ],
            "{reason}"
        );
    }
}

#[tokio::test]
async fn an_actions_caches_own_max_size_caps_all_its_repositories_outside_the_budget() {
    let s = Store::new().await;
    // Three repositories, each under its 500 a repository, 1100 together: entries of 100, each
    // repository's older than the next one's, so the least recently used are spread over them.
    let mut n = 0;
    for (repository, entries) in [(1, 4), (2, 4), (3, 3)] {
        for i in 0..entries {
            n += 1;
            let age = 120 - 10 * i - repository;
            s.put(
                "actions",
                &format!("e/{repository}/v/refs%2Fheads%2Fmain/k{i}"),
                n,
                100,
                mins(age),
            )
            .await;
        }
    }
    // The cache's own max_size, 800, is its budget: the global one (100) does not reach it.
    let mut actions = writing("actions", Some(500), true);
    actions.max_size = Some(800);
    let evictor = s
        .evictor(&limits(vec![actions], Some(100), 95), mins(10))
        .await;
    // Down to 95% of 800, 760: four go, the least recently used of all three repositories.
    assert_eq!(evictor.pass().await.unwrap().evicted, 4);
    assert_eq!(s.size("actions").await, 700);
    let mut left = s.keys("actions").await;
    left.sort();
    assert_eq!(
        left,
        [
            "e/1/v/refs%2Fheads%2Fmain/k2",
            "e/1/v/refs%2Fheads%2Fmain/k3",
            "e/2/v/refs%2Fheads%2Fmain/k1",
            "e/2/v/refs%2Fheads%2Fmain/k2",
            "e/2/v/refs%2Fheads%2Fmain/k3",
            "e/3/v/refs%2Fheads%2Fmain/k1",
            "e/3/v/refs%2Fheads%2Fmain/k2",
        ],
        "the least recently used of the whole cache went, whichever repository"
    );
    assert_eq!(s.evictions("actions", "max-size"), 4);
    assert_eq!(s.evictions("actions", "repository-size"), 0);
    assert_eq!(s.evictions("actions", "budget"), 0);
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
}

#[tokio::test]
async fn the_global_budget_leaves_a_cache_kept_outside_it_alone() {
    let s = Store::new().await;
    // The Actions cache's blobs are the least recently used of all, and alone exceed the budget.
    s.put("actions", "e/1/v/s/a", 1, 600, mins(90)).await;
    s.put("actions", "e/1/v/s/b", 2, 600, mins(80)).await;
    let shared = s.put("npm", "shared", 3, 100, mins(70)).await;
    s.entry("actions", "e/1/v/s/shared", shared, 100, mins(70))
        .await;
    s.put("npm", "x", 4, 300, mins(60)).await;
    s.put("npm", "y", 5, 300, mins(50)).await;
    // Budget 1000 over 1900 referenced, but the 1300 the Actions cache refers to do not count:
    // 600 counted, within it.
    let outside = limits(
        vec![writing("actions", None, true), cache("npm", None, None)],
        Some(1000),
        90,
    );
    let evictor = s.evictor(&outside, mins(10)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
    s.put("npm", "z", 6, 500, mins(40)).await;
    // Now 1100 counted, past 1000, down to 900: npm's x goes, the shared blob is skipped.
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    assert_eq!(
        s.keys("actions").await.len(),
        3,
        "nothing of the Actions cache went"
    );
    let mut npm = s.keys("npm").await;
    npm.sort();
    assert_eq!(npm, ["shared", "y", "z"]);

    // Inside the budget (configured so), the Actions cache's old blobs go first.
    let inside = limits(
        vec![writing("actions", None, false), cache("npm", None, None)],
        Some(1000),
        90,
    );
    let evictor = s.evictor(&inside, mins(10)).await;
    assert!(evictor.pass().await.unwrap().evicted >= 2);
    assert!(!s.keys("actions").await.contains(&"e/1/v/s/a".to_owned()));
}

#[tokio::test]
async fn size_limits_drain_to_the_low_water_mark_not_just_under_the_limit() {
    let s = Store::new().await;
    let pins = s.fetcher.eviction_parts().pins;
    for i in 0..10 {
        s.put("a", &format!("k{i:02}"), i, 100, mins(60 - i)).await;
    }
    // Limit 1000, low water 80%: 800.
    let evictor = s
        .evictor(
            &limits(vec![cache("a", Some(1000), None)], None, 80),
            mins(10),
        )
        .await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "at the limit is within it"
    );

    s.put("a", "k10", 10, 100, mins(50)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 3, "1100 down to 800");
    assert_eq!(s.size("a").await, 800);

    // Back near the limit but not past it: no eviction on every commit.
    s.put("a", "k11", 11, 100, mins(49)).await;
    s.put("a", "k12", 12, 100, mins(48)).await;
    assert_eq!(s.size("a").await, 1000);
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);

    // Past it again, with the least recently used entry in use: the pass gets to 900, under the
    // limit but above the mark, and the next pass keeps draining to the mark.
    s.put("a", "k13", 13, 100, mins(47)).await;
    let (held, _) = pins.pin(Some(&key("a", "k03")), None).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 2);
    assert_eq!(s.size("a").await, 900);
    assert!(
        s.keys("a").await.contains(&"k03".to_owned()),
        "in use, kept"
    );
    drop(held);
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    assert_eq!(s.size("a").await, 800);
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
}

#[tokio::test]
async fn a_shared_blob_counts_in_full_toward_each_cache() {
    let s = Store::new().await;
    let shared = s.put("a", "shared", 1, 600, mins(30)).await;
    s.entry("b", "shared", shared, 600, mins(30)).await;
    s.put("a", "own", 2, 100, mins(1)).await;
    assert_eq!(s.size("a").await, 700);
    assert_eq!(s.size("b").await, 600);
    assert_eq!(s.metadata.total_size().await.unwrap(), 700, "stored once");

    // a's limit sees the shared blob in full and drops a's entry; b keeps it, so the blob stays.
    let evictor = s
        .evictor(
            &limits(vec![cache("a", Some(500), None)], None, 95),
            Duration::ZERO,
        )
        .await;
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 1,
            deleted: 0
        }
    );
    assert_eq!(s.keys("a").await, ["own"]);
    assert_eq!(s.size("a").await, 100);
    assert_eq!(s.keys("b").await, ["shared"]);
    assert_eq!(s.size("b").await, 600);
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 0);
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert_eq!(s.blob.head(shared).await.unwrap(), Some(600));
}

#[tokio::test]
async fn the_budget_drops_the_least_recently_used_blobs_with_every_entry() {
    let s = Store::new().await;
    let x = s.put("a", "x", 1, 300, mins(180)).await;
    s.entry("b", "x", x, 300, mins(200)).await;
    s.put("a", "y", 2, 300, mins(120)).await;
    s.put("b", "z", 3, 300, mins(60)).await;
    let caches = vec![cache("a", None, None), cache("b", None, None)];
    let evictor = s.evictor(&limits(caches, Some(800), 100), mins(60)).await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        2,
        "x, from both caches"
    );
    assert_eq!(s.keys("a").await, ["y"]);
    assert_eq!(s.keys("b").await, ["z"]);
    assert_eq!(
        (s.evictions("a", "budget"), s.evictions("b", "budget")),
        (1, 1)
    );
    // x waits out its grace, still on disk and in the total, but it is not counted against
    // the budget: nothing more goes.
    assert_eq!(s.metadata.total_size().await.unwrap(), 900);
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
    assert_eq!(s.blob.head(x).await.unwrap(), Some(300));
}

#[tokio::test]
async fn policies_combine_each_seeing_what_the_one_before_freed() {
    let s = Store::new().await;
    s.put("a", "old1", 1, 200, mins(180)).await;
    s.put("a", "old2", 2, 200, mins(120)).await;
    for i in 0..3 {
        s.put("a", &format!("n{i}"), 10 + i, 100, mins(5 - i)).await;
    }
    s.put("b", "b1", 20, 300, mins(10)).await;
    let caches = vec![
        cache("a", Some(500), Some(mins(60))),
        cache("b", None, None),
    ];
    let evictor = s.evictor(&limits(caches, Some(700), 95), mins(60)).await;
    // Idle age frees a's two old entries; then a is within its 500 and the 600 referred to is
    // within the budget, so neither of the others evicts.
    assert_eq!(evictor.pass().await.unwrap().evicted, 2);
    assert_eq!(s.keys("a").await, ["n0", "n1", "n2"]);
    assert_eq!(s.evictions("a", "idle-age"), 2);
    assert_eq!(s.evictions("a", "max-size"), 0);

    // 400 more in b: 1000 referred to, past 700, down to 665: b1 and then n0, the least
    // recently used blobs.
    s.put("b", "b2", 21, 400, mins(0)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 2);
    assert_eq!(s.keys("a").await, ["n1", "n2"]);
    assert_eq!(s.keys("b").await, ["b2"]);
    assert_eq!(
        (s.evictions("a", "budget"), s.evictions("b", "budget")),
        (1, 1)
    );
}

// ---------------------------------------------------------------------------------------------
// The sweep and reconciliation.

#[tokio::test]
async fn orphans_are_deleted_after_the_grace_only_while_unreferenced() {
    let s = Store::new().await;
    let old = s.put("a", "old", 1, 100, mins(1)).await;
    let recent = s.put("a", "recent", 2, 100, mins(1)).await;
    let back = s.put("a", "back", 3, 100, mins(1)).await;
    let now = SystemTime::now();
    let evict = |k: &str, at: SystemTime| {
        s.metadata.evict(
            Victims {
                entries: vec![key("a", k)],
                blobs: Vec::new(),
            },
            at,
        )
    };
    evict("old", now - mins(120)).await.unwrap();
    evict("recent", now - mins(10)).await.unwrap();
    evict("back", now - mins(120)).await.unwrap();
    s.entry("b", "back", back, 100, mins(0)).await;

    let evictor = s.evictor(&limits(Vec::new(), None, 95), mins(60)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(s.blob.head(old).await.unwrap(), None, "past the grace");
    assert_eq!(s.metadata.known_blobs(vec![old]).await.unwrap(), [false]);
    assert_eq!(s.blob.head(recent).await.unwrap(), Some(100), "within it");
    assert_eq!(
        s.blob.head(back).await.unwrap(),
        Some(100),
        "referred to again"
    );
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 100);
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_deleted_total", &[]),
        1
    );
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_pending_bytes", &[]),
        100
    );
}

#[tokio::test]
async fn reconciliation_adopts_stray_blobs_and_drops_entries_whose_blob_is_gone() {
    let s = Store::new().await;
    let kept = s.put("a", "kept", 1, 100, mins(1)).await;
    // A crash between put and put_entry left this object with no record.
    let bytes = data(300, 2);
    let stray = sha256(&bytes);
    s.blob.put(stray, 300, body_of(&bytes, 1024)).await.unwrap();
    // And this entry's object is gone.
    let missing = sha256(b"gone");
    s.entry("a", "lost", missing, 4, mins(1)).await;
    s.entry("b", "lost", missing, 4, mins(1)).await;

    let evictor = s
        .evictor(&limits(Vec::new(), None, 95), Duration::ZERO)
        .await;
    assert_eq!(
        evictor.reconcile().await.unwrap(),
        Reconciled {
            strays: 1,
            missing: 1
        }
    );
    assert_eq!(s.keys("a").await, ["kept"]);
    assert_eq!(s.keys("b").await, Vec::<String>::new());
    assert_eq!(
        s.metadata.known_blobs(vec![stray, kept]).await.unwrap(),
        [true, true]
    );
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 300 + 4);
    assert_eq!(
        s.evictions("a", "missing-blob") + s.evictions("b", "missing-blob"),
        2
    );
    for result in ["stray-blob", "missing-blob"] {
        assert_eq!(
            metric(
                &s.metrics,
                "cachedaddy_reconciled_total",
                &[("result", result)]
            ),
            1,
            "{result}"
        );
    }
    assert_eq!(
        evictor.reconcile().await.unwrap(),
        Reconciled::default(),
        "nothing more to find"
    );

    // The stray is an orphan now: the sweep deletes it once its grace is over.
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 2);
    assert_eq!(s.blob.head(stray).await.unwrap(), None);
    assert_eq!(s.blob.head(kept).await.unwrap(), Some(100));
}

// ---------------------------------------------------------------------------------------------
// Through the fetcher.

/// An evictor for the harness's cache `test`.
async fn harness_evictor(h: &Harness, limits: &Limits, grace: Duration) -> Evictor {
    evictor(&h.fetcher, &h.metrics, limits, grace).await
}

fn test_cache(max_size: Option<u64>, max_idle: Option<Duration>) -> Vec<CacheLimits> {
    vec![cache("test", max_size, max_idle)]
}

#[tokio::test]
async fn an_evicted_entry_leaves_the_hot_index() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let k = Harness::key("/i/hello");
    assert!(h.fetcher.indexed(&k));
    let evictor =
        harness_evictor(&h, &limits(test_cache(None, None), Some(1), 100), mins(10)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    assert!(
        !h.fetcher.indexed(&k),
        "no index entry outlives its eviction"
    );
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "fetched again");
    h.stop().await;
}

#[tokio::test]
async fn an_entry_whose_fetch_is_in_flight_is_kept() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/m/gated/{len}/inflight");
    h.upstream.gate.add_permits(1);
    assert_eq!(h.get(&path).await.body.unwrap(), data_of(len));
    // Stale at once (a TTL of zero): this request revalidates, and its fetch waits upstream.
    let revalidating = h.send("GET", &path, &[]).await;
    let mut body = revalidating.into_body();
    read_some(&mut body, 1).await;

    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    let evictor = harness_evictor(&h, &idle, Duration::ZERO).await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "its fetch is in flight"
    );
    let k = Harness::key(&path);
    assert!(h.metadata.get_entry(k.clone()).await.unwrap().is_some());

    h.upstream.gate.add_permits(1);
    while let Some(frame) = body.frame().await {
        frame.unwrap();
    }
    h.fetcher.idle().await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1, "then it goes");
    assert!(h.metadata.get_entry(k).await.unwrap().is_none());
    h.stop().await;
}

/// Whether a GET of `path` is answered 200 and its body then fails: the head always arrives.
async fn aborted(h: &Harness, path: &str) -> bool {
    let stream = tokio::net::TcpStream::connect(h.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.expect("a response head");
    response.status() == 200 && response.into_body().collect().await.is_err()
}

/// `/data/<len>`'s body.
fn data_of(len: u64) -> Vec<u8> {
    crate::fetch::tests::data(len)
}

#[tokio::test]
async fn a_client_streaming_an_entry_keeps_it_and_its_blob() {
    let h = Harness::new().await;
    let len: u64 = 16 << 20;
    let path = format!("/i/data/{len}");
    assert_eq!(h.get(&path).await.body.unwrap().len() as u64, len);
    let digest = crate::fetch::tests::data_digest(len);

    // A client with a small receive buffer, so most of the body is still to send while it
    // waits.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 << 10).unwrap();
    let stream = socket.connect(h.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(&path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut received = read_some(&mut body, 1).await;

    let budget = limits(test_cache(None, None), Some(1), 100);
    let evictor = harness_evictor(&h, &budget, Duration::ZERO).await;
    assert_eq!(evictor.pass().await.unwrap(), Pass::default(), "in use");
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(len));

    while let Some(frame) = body.frame().await {
        received += frame.unwrap().into_data().map_or(0, |d| d.len());
    }
    assert_eq!(received as u64, len, "the whole body");
    eventually(async || evictor.pass().await.unwrap().evicted == 1).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(h.blob.head(digest).await.unwrap(), None);
    h.stop().await;
}

// ---------------------------------------------------------------------------------------------
// Purges.

/// Allows the token `ops-token`, as the principal `ops`.
#[derive(Debug)]
struct Ops;

impl cachedaddy_api::AuthScheme for Ops {
    fn authenticate<'a>(
        &'a self,
        credential: &'a cachedaddy_api::Credential,
    ) -> BoxFuture<'a, cachedaddy_api::AuthDecision> {
        let allowed =
            matches!(credential, cachedaddy_api::Credential::Token(token) if token == "ops-token");
        Box::pin(async move {
            if allowed {
                cachedaddy_api::AuthDecision::Allow(cachedaddy_api::Principal::configured("ops"))
            } else {
                cachedaddy_api::AuthDecision::Deny
            }
        })
    }
}

/// A harness whose admin listener takes `ops-token`, and an evictor whose purger it has.
async fn purging() -> (Harness, Evictor) {
    let h = Harness::with(Setup {
        admin_auth: vec![Arc::new(Ops)],
        ..Setup::default()
    })
    .await;
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 95), mins(10)).await;
    h.server().set_purger(evictor.purger());
    (h, evictor)
}

/// The admin listener's status and JSON body for `POST <path>` with `ops-token`.
async fn post_admin(h: &Harness, path: &str) -> (u16, serde_json::Value) {
    let stream = tokio::net::TcpStream::connect(h.server().admin_address())
        .await
        .unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::post(path)
        .header("host", "localhost")
        .header("authorization", "Bearer ops-token")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    // Every answer is what the admin API's document says it is.
    let route = path.split('?').next().unwrap_or(path);
    if let Err(mismatch) = crate::docs::schema::check_answer(route, status, &body) {
        panic!("{route} answered {status} off its schema: {mismatch}\n{body:#}");
    }
    (status, body)
}

#[tokio::test]
async fn a_purge_drops_a_prefix_its_variants_and_remembered_404s_and_nothing_else() {
    let (h, _evictor) = purging().await;
    for path in ["/i/hello", "/i/echo", "/h/changing"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.upstream.count("/missing"), 1, "remembered");
    assert!(h.fetcher.indexed(&Harness::key("/i/hello")));

    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"cache": "test", "prefix": "i/", "purged": 2, "in_use": 0})
    );
    for path in ["/i/hello", "/i/echo"] {
        let k = Harness::key(path);
        assert!(
            h.metadata.get_entry(k.clone()).await.unwrap().is_none(),
            "{path}"
        );
        assert!(!h.fetcher.indexed(&k), "{path} left the hot index");
    }
    assert!(
        h.metadata
            .get_entry(Harness::key("/h/changing"))
            .await
            .unwrap()
            .is_some(),
        "another prefix is kept"
    );
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "purge")]
        ),
        2
    );
    // The next requests go upstream again: the objects, and the 404.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.upstream.count("/missing"), 2);
    assert_eq!(
        h.get("/h/changing").await.text(),
        "version 1",
        "still cached"
    );

    // An empty prefix is the whole cache; an unknown cache is 404.
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=").await;
    assert_eq!(
        (status, &body["purged"]),
        (200, &serde_json::json!(2)),
        "{body}"
    );
    let (status, body) = post_admin(&h, "/purge?cache=nope&prefix=").await;
    assert_eq!(status, 404, "{body}");
    h.stop().await;
}

#[tokio::test]
async fn a_purge_waits_for_an_entry_a_client_is_streaming() {
    let (h, evictor) = purging().await;
    let len: u64 = 16 << 20;
    let path = format!("/i/data/{len}");
    assert_eq!(h.get(&path).await.body.unwrap().len() as u64, len);
    // A slow reader: most of the body is still to send while the purge waits.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 << 10).unwrap();
    let stream = socket.connect(h.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(&path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let mut body = sender.send_request(request).await.unwrap().into_body();
    let mut received = read_some(&mut body, 1).await;

    let purge = tokio::spawn({
        let purger = evictor.purger();
        async move { purger.purge(&name("test"), "i/data/").await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!purge.is_finished(), "it waits while the entry streams");
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_some(),
        "kept while in use"
    );
    while let Some(frame) = body.frame().await {
        received += frame.unwrap().into_data().map_or(0, |d| d.len());
    }
    assert_eq!(received as u64, len, "the whole body");
    let done = purge.await.unwrap();
    assert_eq!((done.purged, done.in_use), (1, 0));
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_none()
    );
    h.stop().await;
}

// ---------------------------------------------------------------------------------------------
// The orphan race.

/// Where the gated store stops, once each when armed.
#[derive(Debug)]
pub(crate) struct Gate {
    /// `orphans` collects its listing, then stops before handing it over.
    at_listing: AtomicBool,
    /// `forget_orphan` forgets, then stops before answering `true`.
    at_forget: AtomicBool,
    /// `get_entry` reads, then stops before answering.
    pub(crate) at_get: AtomicBool,
    /// `get_entry` of this key reads, then stops before answering.
    pub(crate) at_get_of: std::sync::Mutex<Option<EntryKey>>,
    /// Every listing and eviction fails as unavailable, as a store handed over to another
    /// process does; `listings_left` listings still succeed first.
    handed_over: AtomicBool,
    listings_left: AtomicUsize,
    pub(crate) arrived: Notify,
    pub(crate) release: Semaphore,
    put_entries: AtomicUsize,
}

impl Gate {
    pub(crate) fn new() -> Self {
        Self {
            at_listing: AtomicBool::new(false),
            at_forget: AtomicBool::new(false),
            at_get: AtomicBool::new(false),
            at_get_of: std::sync::Mutex::new(None),
            handed_over: AtomicBool::new(false),
            listings_left: AtomicUsize::new(0),
            arrived: Notify::new(),
            release: Semaphore::new(0),
            put_entries: AtomicUsize::new(0),
        }
    }

    async fn stop(&self) {
        self.arrived.notify_one();
        self.release.acquire().await.unwrap().forget();
    }
}

/// What a store handed over to another process answers.
fn handed_over() -> Error {
    Error::Unavailable("the metadata store is handed over".to_owned())
}

/// A stream of one item.
fn futures_once<T: Send + Unpin + 'static>(item: T) -> impl Stream<Item = T> + Send {
    struct Once<T>(Option<T>);
    impl<T: Unpin> Stream for Once<T> {
        type Item = T;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<T>> {
            Poll::Ready(self.0.take())
        }
    }
    Once(Some(item))
}

/// The redb store with a gate in the orphan sweep's two steps.
#[derive(Debug)]
pub(crate) struct Gated {
    pub(crate) inner: Arc<dyn MetadataStore>,
    pub(crate) gate: Arc<Gate>,
}

/// A listing handed over only after a future resolves.
struct Later<'a> {
    pending: Option<BoxFuture<'a, Result<Vec<Orphan>>>>,
    items: VecDeque<Orphan>,
}

impl Stream for Later<'_> {
    type Item = Result<Orphan>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(pending) = self.pending.as_mut() {
            let listed = std::task::ready!(pending.as_mut().poll(cx));
            self.pending = None;
            match listed {
                Ok(items) => self.items = items.into(),
                Err(error) => return Poll::Ready(Some(Err(error))),
            }
        }
        Poll::Ready(self.items.pop_front().map(Ok))
    }
}

impl EvictionView for Gated {
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        self.inner.cache_size(cache)
    }
    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        self.inner.total_size()
    }
    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        self.inner.orphaned_size()
    }
    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        self.inner.entries_by_last_used(cache)
    }
    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        self.inner.blobs_by_last_used()
    }
    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        self.inner.blob_caches(blob)
    }
}

impl MetadataStore for Gated {
    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        self.inner.cache_objects(cache)
    }
    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: cachedaddy_api::UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>> {
        self.inner.top_groups(cache, order, limit)
    }
    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>> {
        self.inner.group_usage(groups)
    }
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        Box::pin(async move {
            let entry = self.inner.get_entry(key.clone()).await;
            let of = {
                let mut at = self.gate.at_get_of.lock().unwrap();
                if at.as_ref() == Some(&key) {
                    at.take()
                } else {
                    None
                }
            };
            if of.is_some() || self.gate.at_get.swap(false, Ordering::SeqCst) {
                self.gate.stop().await;
            }
            entry
        })
    }
    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let result = self.inner.put_entry(key, entry).await;
            self.gate.put_entries.fetch_add(1, Ordering::SeqCst);
            result
        })
    }
    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        self.inner.insert_entry(key, entry)
    }
    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<cachedaddy_api::Bytes>>> {
        self.inner.state(key)
    }
    fn put_state(&self, key: String, value: cachedaddy_api::Bytes) -> BoxFuture<'_, Result<()>> {
        self.inner.put_state(key, value)
    }
    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        let left = self.gate.listings_left.load(Ordering::SeqCst);
        if self.gate.handed_over.load(Ordering::SeqCst) {
            if left == 0 {
                return Box::pin(futures_once(Err(handed_over())));
            }
            self.gate.listings_left.store(left - 1, Ordering::SeqCst);
        }
        self.inner.entries_with_prefix(cache, prefix)
    }
    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        self.inner.touch(touches)
    }
    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        if self.gate.handed_over.load(Ordering::SeqCst)
            && self.gate.listings_left.load(Ordering::SeqCst) == 0
        {
            return Box::pin(async { Err(handed_over()) });
        }
        self.inner.evict(victims, now)
    }
    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        if !self.gate.at_listing.swap(false, Ordering::SeqCst) {
            return self.inner.orphans(before);
        }
        Box::pin(Later {
            pending: Some(Box::pin(async move {
                let mut listed = Vec::new();
                let mut orphans = self.inner.orphans(before);
                while let Some(digest) = next(&mut orphans).await {
                    listed.push(digest?);
                }
                self.gate.stop().await;
                Ok(listed)
            })),
            items: VecDeque::new(),
        })
    }
    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            let forgot = self.inner.forget_orphan(digest).await?;
            if forgot && self.gate.at_forget.swap(false, Ordering::SeqCst) {
                self.gate.stop().await;
            }
            Ok(forgot)
        })
    }
    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        self.inner.known_blobs(digests)
    }
    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        self.inner.adopt_orphans(blobs, now)
    }
    fn add_stats(&self, flush: cachedaddy_api::StatsFlush) -> BoxFuture<'_, Result<()>> {
        self.inner.add_stats(flush)
    }
    fn stats(
        &self,
        query: cachedaddy_api::StatsQuery,
    ) -> BoxFuture<'_, Result<Vec<cachedaddy_api::StatsRow>>> {
        self.inner.stats(query)
    }
    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        self.inner.prune_stats(hours_before, days_before)
    }
}

#[tokio::test]
async fn an_entry_read_just_before_its_eviction_stays_out_of_the_hot_index() {
    let (h, gate) = gated().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let k = Harness::key("/i/hello");
    // Out of the index (squeezed out by the memory cap, say), so the next request reads the
    // store; it stops there with the entry read.
    h.fetcher.eviction_parts().memory.remove(&k);
    gate.at_get.store(true, Ordering::SeqCst);
    let reading = {
        let h_address = h.address;
        tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(h_address).await.unwrap();
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .unwrap();
            tokio::spawn(connection);
            let request = http::Request::get("/i/hello")
                .header("host", "cache.test")
                .body(Empty::<Bytes>::new())
                .unwrap();
            Reply::read(sender.send_request(request).await.unwrap()).await
        })
    };
    gate.arrived.notified().await;
    // Evicted meanwhile; then the lookup answers.
    let budget = limits(test_cache(None, None), Some(1), 100);
    let evictor = harness_evictor(&h, &budget, mins(10)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    gate.release.add_permits(1);
    let reply = reading.await.unwrap();
    assert_eq!(reply.status, 200, "served from the bytes the grace keeps");
    assert!(
        !h.fetcher.indexed(&k),
        "an evicted entry is not put back in the index"
    );
    assert!(h.metadata.get_entry(k).await.unwrap().is_none());
    h.stop().await;
}

/// A harness whose metadata store is gated.
async fn gated() -> (Harness, Arc<Gate>) {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    };
    (Harness::with(setup).await, gate)
}

/// A gated harness with `/i/hello` committed and then evicted, so its blob is an orphan; and an
/// evictor that deletes orphans at once.
async fn orphaned_hello() -> (Harness, Arc<Gate>, Arc<Evictor>, Digest) {
    let (h, gate) = gated().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let digest = sha256(b"hello world");
    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    let evictor = Arc::new(harness_evictor(&h, &idle, Duration::ZERO).await);
    // Evicted, and orphaned at this pass's time, so this pass's sweep does not list it yet.
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 1,
            deleted: 0
        }
    );
    tokio::time::sleep(Duration::from_millis(2)).await;
    (h, gate, evictor, digest)
}

#[tokio::test]
async fn a_commit_between_the_listing_and_forget_keeps_the_blob() {
    let (h, gate, evictor, digest) = orphaned_hello().await;
    gate.at_listing.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    gate.arrived.notified().await;
    // Listed as an orphan; now fetched again and committed in full before forget_orphan.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(gate.put_entries.load(Ordering::SeqCst), 2);
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 0);
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(11));
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit, from the bytes kept");
    h.stop().await;
}

#[tokio::test]
async fn a_commit_during_the_delete_writes_the_bytes_again() {
    let (h, gate, evictor, digest) = orphaned_hello().await;
    let pins = h.fetcher.eviction_parts().pins;
    gate.at_forget.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    // The sweep has forgotten the blob and is about to delete it; the same bytes are fetched
    // again, and the commit comes to the blob store now.
    gate.arrived.notified().await;
    // Not `get`, which waits for the commit: the commit waits for the delete.
    let reply = Reply::read(h.send("GET", "/i/hello", &[]).await).await;
    assert_eq!(reply.text(), "hello world");
    eventually(async || pins.waiting() > 0 || gate.put_entries.load(Ordering::SeqCst) == 2).await;
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 1);
    h.fetcher.idle().await;
    let entry = h
        .metadata
        .get_entry(Harness::key("/i/hello"))
        .await
        .unwrap();
    assert_eq!(entry.map(|e| e.digest), Some(digest));
    assert_eq!(
        h.blob.head(digest).await.unwrap(),
        Some(11),
        "the entry's bytes are there"
    );
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit");
    h.stop().await;
}

// ---------------------------------------------------------------------------------------------
// A full disk, and a commit past a limit.

/// The filesystem store, with every put failing as a full disk does while `full` is set.
#[derive(Debug)]
struct FullDisk {
    inner: Arc<dyn BlobStore>,
    full: Arc<AtomicBool>,
}

impl BlobStore for FullDisk {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        if self.full.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(Error::Io(std::io::Error::from(
                    std::io::ErrorKind::StorageFull,
                )))
            });
        }
        self.inner.put(digest, size, body)
    }
    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
}

#[tokio::test]
async fn a_full_disk_fails_the_fetch_runs_eviction_and_stops_nothing() {
    let full = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&full);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(FullDisk {
                inner: blob,
                full: flag,
            });
            (blob, metadata)
        })),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    for n in 1..=3 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
    }
    // No limits at all: only the full disk evicts.
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 50), mins(10)).await;
    evictor.spawn();

    full.store(true, Ordering::SeqCst);
    let reply = h.get("/i/hello").await;
    assert_eq!(
        reply.text(),
        "hello world",
        "the client had its verified bytes"
    );
    let hello = Harness::key("/i/hello");
    assert!(
        h.metadata.get_entry(hello.clone()).await.unwrap().is_none(),
        "not stored"
    );
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_disk_full_total",
            &[("stage", "blob")]
        ),
        1
    );
    // The evictor ran at once: half of what entries refer to, least recently used first.
    eventually(async || {
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "disk-full")],
        ) == 2
    })
    .await;
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/1"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/3"))
            .await
            .unwrap()
            .is_some()
    );

    full.store(false, Ordering::SeqCst);
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert!(
        h.metadata.get_entry(hello).await.unwrap().is_some(),
        "stored now"
    );

    // A full spool aborts the body for every waiter, and the server goes on.
    h.fetcher
        .fail_spool_writes(Some(std::io::ErrorKind::StorageFull));
    assert!(aborted(&h, "/i/data/100000").await, "aborted, not complete");
    h.fetcher.idle().await;
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_disk_full_total",
            &[("stage", "spool")]
        ),
        1
    );
    h.fetcher.fail_spool_writes(None);
    assert_eq!(h.get("/i/n/3").await.text(), "3");
    assert_eq!(
        Reply::read(h.send("GET", "/i/data/100000", &[]).await)
            .await
            .body
            .unwrap(),
        data_of(100_000)
    );
    evictor.shutdown().await;
    h.stop().await;
}

#[tokio::test]
async fn a_commit_past_a_limit_wakes_the_evictor() {
    let h = Harness::new().await;
    let budget = limits(test_cache(None, None), Some(15), 100);
    let evictor = harness_evictor(&h, &budget, mins(10)).await;
    evictor.spawn();
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.get("/i/n/12345").await.text(), "12345");
    // 16 bytes past 15: the least recently used goes without waiting for the interval.
    let hello = Harness::key("/i/hello");
    eventually(async || h.metadata.get_entry(hello.clone()).await.unwrap().is_none()).await;
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/12345"))
            .await
            .unwrap()
            .is_some()
    );
    eventually(async || {
        metric(
            &h.metrics,
            "cachedaddy_storage_used_bytes",
            &[("cache", "test")],
        ) == 5
    })
    .await;
    evictor.shutdown().await;
    h.stop().await;
}

#[tokio::test]
async fn a_purge_whose_store_is_handed_over_fails_cleanly_and_purging_again_finishes() {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let h = Harness::with(Setup {
        admin_auth: vec![Arc::new(Ops)],
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    })
    .await;
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 95), mins(10)).await;
    h.server().set_purger(evictor.purger());
    for path in ["/i/hello", "/i/echo"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    // Handed over before the purge lists anything: 503, nothing dropped.
    gate.handed_over.store(true, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["purged"], 0, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("purge again"),
        "{body}"
    );
    // Handed over between listing and dropping: 503 again, and still nothing dropped, since a
    // batch is one transaction.
    gate.listings_left.store(1, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(
        (status, &body["purged"]),
        (503, &serde_json::json!(0)),
        "{body}"
    );
    assert!(
        h.fetcher.indexed(&Harness::key("/i/hello")),
        "the hot index keeps them too"
    );
    for path in ["/i/hello", "/i/echo"] {
        let k = Harness::key(path);
        assert!(
            h.metadata.get_entry(k).await.unwrap().is_some(),
            "{path} kept"
        );
    }
    // The store back (as the process taking over would have it): purging again finishes.
    gate.handed_over.store(false, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(
        (status, &body["purged"]),
        (200, &serde_json::json!(2)),
        "{body}"
    );
    h.stop().await;
}
