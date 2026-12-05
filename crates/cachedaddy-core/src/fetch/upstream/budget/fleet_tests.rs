//! Budgets counted by two replicas together, through a shared store in memory that counts as
//! the PostgreSQL store's `budget_take` does.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cachedaddy_api::{BoxFuture, Budget, BudgetGrant, BudgetTake, Error, Result};
use tokio::time::Instant;

use super::shared::{BACKOFF, Ledger, MAX_BATCH, TIMEOUT};
use super::{Budgets, Figures, Window};

/// The `rate_limit_hold` the budgets are taken with: no fields are heard here, so it is unused.
const PROBE: Duration = Duration::from_mins(1);

/// A store the replicas share: each budget a [`Window`] by the store's one clock.
struct Store {
    start: Instant,
    windows: Mutex<HashMap<String, Window>>,
    calls: AtomicU32,
    /// Answers with an error.
    failing: AtomicBool,
    /// Never answers.
    hanging: AtomicBool,
    /// Says it does not share budgets, as a single node's store.
    unshared: bool,
}

impl Store {
    fn new(unshared: bool) -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            windows: Mutex::new(HashMap::new()),
            calls: AtomicU32::new(0),
            failing: AtomicBool::new(false),
            hanging: AtomicBool::new(false),
            unshared,
        })
    }

    fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Ledger for Arc<Store> {
    fn take(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.hanging.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.failing.load(Ordering::SeqCst) {
                return Err(Error::Unavailable("the store is down".to_owned()));
            }
            if self.unshared {
                return Ok(None);
            }
            let at = Instant::now() - self.start;
            let mut windows = self.windows.lock().unwrap();
            let window = windows
                .entry(take.key)
                .or_insert_with(|| Window::new(take.limit, take.window));
            let mut granted = 0;
            while granted < take.want && window.spend(at) {
                granted += 1;
            }
            let slot = (take.window.as_nanos() / 32).max(1);
            let into = at.as_nanos() % slot;
            Ok(Some(BudgetGrant {
                granted,
                left: window.left(),
                slot_left: Duration::from_nanos(u64::try_from(slot - into).unwrap()),
                retry: if granted == 0 {
                    window.wait(at)
                } else {
                    Duration::ZERO
                },
            }))
        })
    }
}

fn per(limit: u32, window: Duration) -> Budget {
    Budget {
        scope: Cow::Borrowed("test"),
        requests: Some((limit, window)),
        concurrent: None,
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "tokio's timer")]
async fn two_replicas_share_one_budget() {
    let store = Store::new(false);
    let replicas = [
        Budgets::shared(Arc::clone(&store)),
        Budgets::shared(Arc::clone(&store)),
    ];
    let hourly = per(1280, Duration::from_hours(1));
    let mut sent = [0_u32; 2];
    for i in 0..3000 {
        if replicas[i % 2]
            .take(&hourly, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .is_ok()
        {
            sent[i % 2] += 1;
        }
    }
    // Each would send its 1280 alone; together they send 1280, about half each.
    assert_eq!(sent[0] + sent[1], 1280, "{sent:?}");
    assert!(sent[0] > 500 && sent[1] > 500, "{sent:?}");
    // In leases of up to 16, not one store call per request.
    assert_eq!(MAX_BATCH, 16);
    assert!(store.calls() < 1280 / 4, "{} calls", store.calls());
    // Spent for the fleet: room again in about an hour, which is not waited for.
    let until = replicas[1]
        .take(&hourly, Figures::BuiltIn, Duration::from_secs(2), PROBE)
        .await
        .unwrap_err();
    assert!(until > Duration::from_mins(59), "{until:?}");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "tokio's timer")]
async fn a_spent_shared_budget_waits_briefly_for_room() {
    let store = Store::new(false);
    let (a, b) = (
        Budgets::shared(Arc::clone(&store)),
        Budgets::shared(Arc::clone(&store)),
    );
    let two = per(2, Duration::from_secs(2));
    let taken = a
        .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
        .await
        .unwrap();
    assert_eq!(taken.left, Some(1));
    assert_eq!(
        b.take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .unwrap()
            .left,
        Some(0)
    );
    // The third, on either replica, waits until the first two leave the window.
    let started = Instant::now();
    a.take(&two, Figures::BuiltIn, Duration::from_secs(3), PROBE)
        .await
        .unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_millis(2200),
        "{waited:?}"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "tokio's timer")]
async fn a_lease_grows_with_use_and_ends_with_its_slot() {
    let store = Store::new(false);
    let budgets = Budgets::shared(Arc::clone(&store));
    // 1024 per 32 s: slots of 1 s, leases of up to 16.
    let busy = per(1024, Duration::from_secs(32));
    let wait = Duration::ZERO;
    let mut calls = Vec::new();
    for _ in 0..8 {
        budgets
            .take(&busy, Figures::BuiltIn, wait, PROBE)
            .await
            .unwrap();
        calls.push(store.calls());
    }
    // Leases of 1, 2 and 4, each asked for once the last ran out.
    assert_eq!(calls, [1, 2, 2, 3, 3, 3, 3, 4]);
    // What is left of a lease is not sent once its slot has ended.
    tokio::time::advance(Duration::from_secs(1)).await;
    budgets
        .take(&busy, Figures::BuiltIn, wait, PROBE)
        .await
        .unwrap();
    assert_eq!(store.calls(), 5);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "tokio's timer")]
async fn a_store_that_fails_is_counted_around_and_left_alone() {
    let store = Store::new(false);
    let budgets = Budgets::shared(Arc::clone(&store));
    let two = per(2, Duration::from_hours(1));
    store.failing.store(true, Ordering::SeqCst);
    // Counted in this replica alone: two, then spent.
    assert_eq!(
        budgets
            .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .unwrap()
            .left,
        Some(1)
    );
    budgets
        .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
        .await
        .unwrap();
    assert!(
        budgets
            .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .is_err()
    );
    // The store is not asked again until the back-off has passed.
    assert_eq!(store.calls(), 1);
    tokio::time::advance(BACKOFF).await;
    store.failing.store(false, Ordering::SeqCst);
    // It grants again, and the replica's own count still holds.
    assert!(
        budgets
            .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .is_err()
    );
    assert_eq!(store.calls(), 2);

    // A store that does not answer in time fails the same way.
    store.hanging.store(true, Ordering::SeqCst);
    let other = per(5, Duration::from_hours(1));
    let started = Instant::now();
    tokio::time::advance(BACKOFF).await;
    budgets
        .take(&other, Figures::BuiltIn, Duration::ZERO, PROBE)
        .await
        .unwrap();
    assert_eq!(started.elapsed(), BACKOFF + TIMEOUT);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "tokio's timer")]
async fn a_store_that_does_not_share_is_asked_once() {
    let store = Store::new(true);
    let budgets = Budgets::shared(Arc::clone(&store));
    let two = per(2, Duration::from_hours(1));
    budgets
        .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
        .await
        .unwrap();
    budgets
        .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
        .await
        .unwrap();
    assert!(
        budgets
            .take(&two, Figures::BuiltIn, Duration::ZERO, PROBE)
            .await
            .is_err()
    );
    assert_eq!(store.calls(), 1);
}
