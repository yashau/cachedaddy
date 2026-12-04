//! The policies, alone and combined: idle age, size limits down to the low-water mark, each
//! cache's own budget and the global one, shared blobs, and uploads in progress.

use std::time::Duration;

use super::{Store, cache, key, limits, mins};
use crate::evict::{CacheLimits, Pass};
use crate::hashing::HashedKey;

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
    let (held, _) = pins
        .pin(Some(&HashedKey::new(key("a", "k03").clone())), None)
        .await;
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
