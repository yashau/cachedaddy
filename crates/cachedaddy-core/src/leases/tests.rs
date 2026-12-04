//! Read marks: which reads take a lease, and when.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cachedaddy_api::{Coordinator, Digest};

use super::ReadMarks;
use crate::coordinator::InProcessCoordinator;

fn digest(n: u8) -> Digest {
    Digest::from_bytes([n; 32])
}

fn marks() -> (ReadMarks, Arc<dyn Coordinator>) {
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new());
    (ReadMarks::new(Arc::clone(&coordinator)), coordinator)
}

async fn reading(coordinator: &Arc<dyn Coordinator>, digest: Digest) -> bool {
    coordinator.reading(digest).await.unwrap()
}

/// Whether `digest` is marked within `within`.
async fn marked_within(
    coordinator: &Arc<dyn Coordinator>,
    digest: Digest,
    within: Duration,
) -> bool {
    let until = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < until {
        if reading(coordinator, digest).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

#[tokio::test]
async fn a_short_read_takes_no_lease() {
    let (marks, coordinator) = marks();
    let mark = marks.start(digest(1), Duration::from_millis(100));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(mark);
    assert!(!marked_within(&coordinator, digest(1), Duration::from_millis(300)).await);
}

#[tokio::test]
async fn a_long_read_is_marked_until_it_ends() {
    let (marks, coordinator) = marks();
    let mark = marks.start(digest(2), Duration::from_millis(50));
    assert!(!reading(&coordinator, digest(2)).await, "not yet");
    assert!(marked_within(&coordinator, digest(2), Duration::from_secs(5)).await);
    drop(mark);
    // The lease is released from a task of its own.
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while reading(&coordinator, digest(2)).await {
        assert!(tokio::time::Instant::now() < until, "still marked");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_read_due_sooner_than_the_watcher_wakes_is_marked_on_time() {
    let (marks, coordinator) = marks();
    // The watcher now sleeps until this one is due, a minute away.
    let _slow = marks.start(digest(3), Duration::from_mins(1));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _fast = marks.start(digest(4), Duration::from_millis(50));
    assert!(marked_within(&coordinator, digest(4), Duration::from_secs(5)).await);
    assert!(!reading(&coordinator, digest(3)).await);
}

#[tokio::test]
async fn ended_reads_leave_their_slots_to_the_next() {
    let (marks, _) = marks();
    for _ in 0..3 {
        let reads: Vec<_> = (0..4)
            .map(|n| marks.start(digest(n), Duration::from_mins(1)))
            .collect();
        drop(reads);
    }
    let reads = marks.shared.lock();
    assert_eq!(reads.slots.len(), 4);
    assert!(reads.slots.iter().all(|slot| slot.read.is_none()));
}

#[tokio::test]
async fn short_reads_one_after_another_keep_one_watcher() {
    let (marks, _) = marks();
    for n in 0..3 {
        drop(marks.start(digest(n), Duration::from_mins(1)));
        // The watcher runs between them, and finds no read.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(marks.shared.watchers.load(Ordering::SeqCst), 1);
    assert!(marks.shared.lock().watching);
}

#[tokio::test(start_paused = true)]
async fn an_idle_watcher_ends_after_a_reads_delay() {
    let (marks, _) = marks();
    drop(marks.start(digest(1), Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(marks.shared.lock().watching, "lingers");
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(!marks.shared.lock().watching, "then ends");
    drop(marks.start(digest(2), Duration::from_secs(10)));
    assert_eq!(
        marks.shared.watchers.load(Ordering::SeqCst),
        2,
        "and starts again"
    );
}
