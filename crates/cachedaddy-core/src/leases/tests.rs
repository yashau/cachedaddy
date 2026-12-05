//! Read marks: which reads take a lease, and when.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cachedaddy_api::{Acquired, BoxFuture, Coordinator, Digest, Lease, LeaseKey};

use super::{Holding, ReadMarks};
use crate::coordinator::InProcessCoordinator;

fn digest(n: u8) -> Digest {
    Digest::from_bytes([n; 32])
}

fn marks() -> (ReadMarks, Arc<dyn Coordinator>) {
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new());
    (ReadMarks::new(&coordinator), coordinator)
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
    let reads = marks.shared().lock();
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
    assert_eq!(marks.shared().watchers.load(Ordering::SeqCst), 1);
    assert!(marks.shared().lock().watching);
}

#[tokio::test(start_paused = true)]
async fn an_idle_watcher_ends_after_a_reads_delay() {
    let (marks, _) = marks();
    drop(marks.start(digest(1), Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(marks.shared().lock().watching, "lingers");
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(!marks.shared().lock().watching, "then ends");
    drop(marks.start(digest(2), Duration::from_secs(10)));
    assert_eq!(
        marks.shared().watchers.load(Ordering::SeqCst),
        2,
        "and starts again"
    );
}

/// A coordinator whose own clock (deciding lapse, as a database's does) is tokio's, which these
/// tests pause and advance; its renewals fail (the backend out of reach) the first `failing`
/// times, and a lease renewed after it lapsed is lost, as if another replica had taken it over.
#[derive(Debug)]
struct Flaky {
    lease: Duration,
    failing: Mutex<u32>,
    /// The live lease's expiry on the coordinator's clock.
    expires: Mutex<Option<tokio::time::Instant>>,
    /// When each renewal was asked for.
    asked: Mutex<Vec<tokio::time::Instant>>,
}

impl Flaky {
    fn new(failing: u32) -> Arc<Self> {
        Arc::new(Self {
            lease: Duration::from_secs(30),
            failing: Mutex::new(failing),
            expires: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
        })
    }

    /// A lease as a coordinator answers it: the time left, from when the answer arrives.
    fn answer(&self, key: LeaseKey) -> Lease {
        let expires = tokio::time::Instant::now() + self.lease;
        *self.expires.lock().unwrap() = Some(expires);
        Lease {
            key,
            token: 1,
            expires_at: expires.into_std(),
        }
    }
}

impl Coordinator for Flaky {
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, cachedaddy_api::Result<Acquired>> {
        let lease = self.answer(key);
        Box::pin(async move { Ok(Acquired::Granted(lease)) })
    }

    fn renew(&self, lease: Lease) -> BoxFuture<'_, cachedaddy_api::Result<Option<Lease>>> {
        let now = tokio::time::Instant::now();
        self.asked.lock().unwrap().push(now);
        let failed = {
            let mut failing = self.failing.lock().unwrap();
            let failed = *failing > 0;
            *failing = failing.saturating_sub(1);
            failed
        };
        let answer = if failed {
            Err(cachedaddy_api::Error::Unavailable(
                "out of reach".to_owned(),
            ))
        } else if self.expires.lock().unwrap().is_none_or(|at| at <= now) {
            Ok(None)
        } else {
            Ok(Some(self.answer(lease.key)))
        };
        Box::pin(async move { answer })
    }

    fn release(&self, _: Lease) -> BoxFuture<'_, cachedaddy_api::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn reading(&self, _: Digest) -> BoxFuture<'_, cachedaddy_api::Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

/// A held lease whose renewals fail for a while is still renewed before it lapses, and once it
/// has lapsed on the coordinator's clock its holder no longer counts on it. The tokio clock is
/// paused and advanced here while the wall clock stands still: to a holder that measured its
/// lease on the wall clock, that is the wall clock stepped back by every second advanced, and it
/// would wait out a whole lease between failed renewals (renewing after the lease lapsed and was
/// taken over) and go on believing it holds a lease that has lapsed.
#[tokio::test(start_paused = true)]
async fn a_wall_clock_stepped_back_neither_delays_renewal_nor_extends_a_lease() {
    let flaky = Flaky::new(2);
    let coordinator: Arc<dyn Coordinator> = Arc::clone(&flaky) as _;
    let started = tokio::time::Instant::now();
    let key = LeaseKey::Read {
        digest: digest(1),
        reader: 1,
    };
    let held = Holding::try_acquire(&coordinator, key)
        .await
        .unwrap()
        .expect("granted");
    tokio::time::sleep(Duration::from_secs(40)).await;
    let asked: Vec<Duration> = flaky
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|at| at.duration_since(started))
        .collect();
    assert!(
        asked.len() >= 3 && asked[2] < Duration::from_secs(30),
        "renewed before the lease lapsed, after two failures: asked at {asked:?}"
    );
    assert!(held.holds_for(Duration::from_secs(5)), "still held");

    // Every renewal fails from now on: past the lease, its holder no longer counts on it.
    *flaky.failing.lock().unwrap() = u32::MAX;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(
        !held.holds_for(Duration::ZERO),
        "a lease past its time is not counted on"
    );
    held.release().await;
}
