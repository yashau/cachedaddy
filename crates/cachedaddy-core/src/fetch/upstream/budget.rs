//! Request budgets on upstreams (the docs, *Upstreams that ask the cache to slow down*): at
//! most so many requests in any span of a window, or so many at once, so the cache stops short
//! of a limit an upstream publishes instead of learning of it from a 429.
//!
//! A budget is spent only by a request about to go upstream, never by a hit. Each budget is a
//! [`Window`] of [`SLOTS`] counters and a semaphore, behind a lock taken once per upstream
//! request. Once the budget is spent, a request waits for it at most `fetch.budget_wait`; one
//! that would wait longer is told when the budget comes back, and the fetcher answers it as if
//! the upstream were held (a stale copy, or 503 with `Retry-After`). Nothing queues past that.
//!
//! On a store the replicas share, a budget's requests per window are counted by the whole fleet
//! too, in leases taken from the store ([`shared`]); each process counts its own besides, which
//! is all a single node does, and what a replica falls back on while the store does not answer.
//! Concurrent requests are counted in each process alone.
//!
//! While the upstream's own rate-limit fields, read off a recent answer to a request the budget
//! covers, still speak ([`reading`]), they decide in place of a built-in budget's `requests` per
//! window, in both directions; the budget decides when none do. A configured budget is a ceiling
//! the operator chose ([`Figures`]): the fields may only hold it, never lift it.

#[cfg(test)]
mod fleet_tests;
mod reading;
mod shared;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cachedaddy_api::Budget;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use self::reading::{Reading, Verdict};
use self::shared::{Fleet, Lease, Ledger, Shared};
use super::ratelimit::Signal;

/// How many slots a window is counted in. A request leaves the count once its slot is wholly
/// older than the window, so a budget comes back at most a thirty-second of a window late.
pub(crate) const SLOTS: u64 = cachedaddy_api::BUDGET_SLOTS;

/// The counters a window keeps: its slots and the current one.
const CELLS: usize = 33;

/// How long a request refused a concurrent slot is told to wait: the time a typical metadata
/// request takes, after which a slot is likely free.
pub(crate) const CONCURRENT_RETRY: Duration = Duration::from_secs(1);

/// The requests sent in the last window, counted in [`SLOTS`] slots plus the current one, so
/// that no span of the window's length ever holds more than `limit`.
#[derive(Debug, Clone)]
pub(crate) struct Window {
    limit: u32,
    /// One slot's length, in nanoseconds (at least 1).
    slot: u128,
    /// Requests per slot, by slot index modulo `SLOTS + 1`.
    counts: [u32; CELLS],
    /// The index of the newest slot counted.
    newest: u64,
    /// The sum of `counts`.
    total: u32,
}

impl Window {
    /// At most `limit` requests (at least 1) in any span of `window`.
    pub(crate) fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit: limit.max(1),
            slot: (window.as_nanos() / u128::from(SLOTS)).max(1),
            counts: [0; CELLS],
            newest: 0,
            total: 0,
        }
    }

    fn index(&self, at: Duration) -> u64 {
        u64::try_from(at.as_nanos() / self.slot).unwrap_or(u64::MAX)
    }

    fn cell(index: u64) -> usize {
        usize::try_from(index % (SLOTS + 1)).unwrap_or(0)
    }

    /// Forgets the slots that are wholly older than the window at slot `now`.
    fn advance(&mut self, now: u64) {
        if now <= self.newest {
            return;
        }
        if now - self.newest > SLOTS {
            self.counts = [0; CELLS];
            self.total = 0;
        } else {
            for index in self.newest + 1..=now {
                let cell = Self::cell(index);
                self.total -= self.counts[cell];
                self.counts[cell] = 0;
            }
        }
        self.newest = now;
    }

    /// How long from `at` (a time since the budget's start) until a request may be sent: zero if
    /// one may be now.
    pub(crate) fn wait(&mut self, at: Duration) -> Duration {
        let now = self.index(at);
        self.advance(now);
        if self.total < self.limit {
            return Duration::ZERO;
        }
        // The oldest slot that counts: once wholly out of the window, it leaves the count.
        let oldest = (now.saturating_sub(SLOTS)..=now)
            .find(|index| self.counts[Self::cell(*index)] > 0)
            .unwrap_or(now);
        let leaves = (u128::from(oldest) + u128::from(SLOTS) + 1) * self.slot;
        let leaves = Duration::from_nanos(u64::try_from(leaves).unwrap_or(u64::MAX));
        leaves.saturating_sub(at).max(Duration::from_nanos(1))
    }

    /// Counts a request sent at `at`, if one may be: `false` (and nothing counted) if not.
    pub(crate) fn spend(&mut self, at: Duration) -> bool {
        if !self.wait(at).is_zero() {
            return false;
        }
        self.counts[Self::cell(self.newest)] += 1;
        self.total += 1;
        true
    }

    /// The requests left in the window, as of the last call.
    pub(crate) const fn left(&self) -> u32 {
        self.limit.saturating_sub(self.total)
    }
}

/// Whose figures a budget's are, and so what a fresh reading of the upstream's fields may do
/// with them (the docs, *Upstreams that ask the cache to slow down*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Figures {
    /// The protocol's guess at what the upstream allows an anonymous address: a fresh reading
    /// decides in its place, lifting it as well as holding it, and the requests it lets through
    /// do not spend the budget.
    BuiltIn,
    /// The operator's, from `fetch.upstreams`: a ceiling. A request goes only if both the budget
    /// and a fresh reading allow it, and spends the budget either way.
    Configured,
}

/// One budget's state.
#[derive(Debug)]
struct Pace {
    window: Option<Mutex<Window>>,
    concurrent: Option<Arc<Semaphore>>,
    /// The key the fleet counts it under, and this replica's lease of it.
    lease: (String, tokio::sync::Mutex<Lease>),
    /// What the upstream's fields last said, while it may still speak.
    reading: Mutex<Option<Reading>>,
}

/// A budget's share taken for one request: the concurrent slot it holds until dropped (with the
/// answer's body), and the requests left in its window (`None` while the upstream's fields
/// decide in place of a built-in budget, which report their own).
#[derive(Debug, Default)]
pub(crate) struct Taken {
    pub(crate) slot: Option<OwnedSemaphorePermit>,
    pub(crate) left: Option<u32>,
}

/// The budgets of this process, by scope and figures.
#[derive(Debug)]
pub(crate) struct Budgets {
    start: Instant,
    paces: Mutex<HashMap<Budget, Arc<Pace>>>,
    /// Where the replicas count them together, if anywhere.
    fleet: Option<Fleet>,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            paces: Mutex::new(HashMap::new()),
            fleet: None,
        }
    }
}

impl Budgets {
    /// Budgets counted together with the other replicas through `ledger` (the metadata store),
    /// as well as in this process.
    pub(crate) fn shared(ledger: impl Ledger + 'static) -> Self {
        Self {
            fleet: Some(Fleet::new(Box::new(ledger))),
            ..Self::default()
        }
    }

    fn pace(&self, budget: &Budget) -> Arc<Pace> {
        let mut paces = self.paces.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pace) = paces.get(budget) {
            return Arc::clone(pace);
        }
        let pace = Arc::new(Pace {
            window: budget
                .requests
                .map(|(limit, window)| Mutex::new(Window::new(limit, window))),
            concurrent: budget
                .concurrent
                .map(|n| Arc::new(Semaphore::new(usize::try_from(n.max(1)).unwrap_or(1)))),
            lease: (key(budget), tokio::sync::Mutex::default()),
            reading: Mutex::new(None),
        });
        paces.insert(budget.clone(), Arc::clone(&pace));
        pace
    }

    /// Keeps what `signal`, read off an answer to a request `budget` covers, says of the
    /// upstream's limit: while fresh, it decides in place of a built-in budget's window, and may
    /// hold a configured one ([`reading`]).
    /// One that names no reset and no window leaves the last reading as it was.
    pub(crate) fn heard(&self, budget: &Budget, signal: &Signal, probe: Duration) {
        if budget.requests.is_none() {
            return;
        }
        if let Some(reading) = Reading::of(signal, Instant::now(), probe) {
            let pace = self.pace(budget);
            *pace.reading.lock().unwrap_or_else(PoisonError::into_inner) = Some(reading);
        }
    }

    /// Takes a share of `budget` for one request, waiting for it at most `wait`; or, if it
    /// would take longer, how long until the budget may have room again. While the upstream's
    /// fields speak, they hold it once they say none are left, one request per `probe` asking
    /// again; with room left, they decide in place of a [`Figures::BuiltIn`] budget's `requests`
    /// per window, and leave a [`Figures::Configured`] one to decide too.
    pub(crate) async fn take(
        &self,
        budget: &Budget,
        figures: Figures,
        wait: Duration,
        probe: Duration,
    ) -> Result<Taken, Duration> {
        let pace = self.pace(budget);
        let deadline = Instant::now() + wait;
        let mut taken = Taken::default();
        if let Some(semaphore) = &pace.concurrent {
            let permit = match Arc::clone(semaphore).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    match tokio::time::timeout_at(deadline, Arc::clone(semaphore).acquire_owned())
                        .await
                    {
                        Ok(Ok(permit)) => permit,
                        _ => return Err(CONCURRENT_RETRY),
                    }
                }
            };
            taken.slot = Some(permit);
        }
        loop {
            let now = Instant::now();
            let verdict = pace
                .reading
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
                .map_or(Verdict::Budget, |reading| reading.decide(now, probe));
            match verdict {
                Verdict::Go if figures == Figures::BuiltIn => return Ok(taken),
                // For a ceiling the budget decides too, and is spent (a request it then refuses
                // has counted the reading down, which errs on the side of fewer); with no fresh
                // reading, it decides alone.
                Verdict::Go | Verdict::Budget => break,
                Verdict::Wait(delay) if now + delay > deadline => return Err(delay),
                Verdict::Wait(delay) => tokio::time::sleep(delay).await,
            }
        }
        if let (Some(fleet), Some(figures)) = (&self.fleet, budget.requests) {
            match fleet
                .take(&pace.lease.0, figures, &pace.lease.1, deadline)
                .await
            {
                Shared::Granted(left) => taken.left = Some(left),
                Shared::Spent(wait) => return Err(wait),
                Shared::Local => {}
            }
        }
        let fleet_left = taken.left;
        if let Some(window) = &pace.window {
            loop {
                let now = Instant::now();
                let delay = {
                    let mut window = window.lock().unwrap_or_else(PoisonError::into_inner);
                    let at = now - self.start;
                    if window.spend(at) {
                        taken.left = fleet_left.or(Some(window.left()));
                        break;
                    }
                    window.wait(at)
                };
                if now + delay > deadline {
                    return Err(delay);
                }
                tokio::time::sleep(delay).await;
            }
        }
        Ok(taken)
    }
}

/// The key the fleet counts `budget`'s requests per window under: its scope and figures.
fn key(budget: &Budget) -> String {
    let (limit, window) = budget.requests.unwrap_or_default();
    format!("{}/{limit}/{}ms", budget.scope, window.as_millis())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::time::Duration;

    use cachedaddy_api::Budget;

    use super::{Budgets, CONCURRENT_RETRY, Figures, SLOTS, Signal, Window};

    #[test]
    fn a_window_never_holds_more_than_its_limit() {
        let window = Duration::from_secs(64);
        let mut w = Window::new(3, window);
        let at = Duration::from_secs;
        assert!(w.spend(at(0)));
        assert!(w.spend(at(1)));
        assert!(w.spend(at(10)));
        assert_eq!(w.left(), 0);
        assert!(!w.spend(at(11)));
        // The first leaves once its 2 s slot is wholly out of the window: at 66 s.
        assert_eq!(w.wait(at(11)), at(55));
        assert!(!w.spend(at(65)));
        // Both of the first slot leave together; the one at 10 s at 76 s.
        assert!(w.spend(at(66)));
        assert!(w.spend(at(67)));
        assert!(!w.spend(at(68)));
        assert_eq!(w.wait(at(68)), at(8));
        assert!(w.spend(at(76)));
        // Every span of 64 s holds at most 3: a long quiet resets it.
        assert!(w.spend(at(1000)));
        assert_eq!(w.left(), 2);
    }

    #[test]
    fn a_window_refuses_exactly_past_its_limit_at_any_pace() {
        // Requests every 7, 37 or 100 ms against 10 per 1 s, for 5 s: whatever their place in
        // the slots, no 1 s span holds more than 10.
        for step in [7, 37, 100] {
            let mut w = Window::new(10, Duration::from_secs(1));
            let mut sent = Vec::new();
            for i in 0..5000 / step {
                let at = Duration::from_millis(i * step);
                if w.spend(at) {
                    sent.push(at);
                }
            }
            for (i, start) in sent.iter().enumerate() {
                let within = sent[i..]
                    .iter()
                    .take_while(|at| **at < *start + Duration::from_secs(1))
                    .count();
                assert!(
                    within <= 10,
                    "every {step} ms: {within} within 1 s of {start:?}"
                );
            }
            // At most a thirty-second of a window late: nearly the whole budget is used.
            assert!(sent.len() >= 40, "every {step} ms: {}", sent.len());
        }
        assert_eq!(SLOTS, 32);
    }

    fn budget(requests: Option<(u32, Duration)>, concurrent: Option<u32>) -> Budget {
        Budget {
            scope: Cow::Borrowed("test"),
            requests,
            concurrent,
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "tokio's timer")]
    async fn a_spent_budget_waits_briefly_or_says_when() {
        let budgets = Budgets::default();
        let per_second = budget(Some((2, Duration::from_secs(1))), None);
        let wait = Duration::from_secs(2);
        assert_eq!(
            budgets
                .take(&per_second, Figures::BuiltIn, wait, Duration::from_mins(1))
                .await
                .unwrap()
                .left,
            Some(1)
        );
        assert_eq!(
            budgets
                .take(&per_second, Figures::BuiltIn, wait, Duration::from_mins(1))
                .await
                .unwrap()
                .left,
            Some(0)
        );
        // The third waits about a second, within `wait`.
        let started = tokio::time::Instant::now();
        budgets
            .take(&per_second, Figures::BuiltIn, wait, Duration::from_mins(1))
            .await
            .unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(1) && waited < Duration::from_millis(1100),
            "{waited:?}"
        );
        // An hourly budget is not waited for.
        let hourly = budget(Some((1, Duration::from_hours(1))), None);
        budgets
            .take(&hourly, Figures::BuiltIn, wait, Duration::from_mins(1))
            .await
            .unwrap();
        let until = budgets
            .take(&hourly, Figures::BuiltIn, wait, Duration::from_mins(1))
            .await
            .unwrap_err();
        assert!(until > Duration::from_mins(59), "{until:?}");
        // The same scope with other figures is another budget.
        let other = budget(Some((5, Duration::from_hours(1))), None);
        assert!(
            budgets
                .take(&other, Figures::BuiltIn, wait, Duration::from_mins(1))
                .await
                .is_ok()
        );
    }

    fn docker(remaining: u64) -> Signal {
        Signal {
            remaining,
            limit: Some(100),
            reset: None,
            window: Some(Duration::from_hours(6)),
            field: "ratelimit-remaining",
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "tokio's timer")]
    async fn the_upstreams_fields_decide_while_fresh_and_the_budget_after() {
        let budgets = Budgets::default();
        let two = budget(Some((2, Duration::from_hours(6))), None);
        let (wait, probe) = (Duration::ZERO, Duration::from_mins(1));
        // Fields that say more is left than the budget allows: they decide, both spent alike.
        budgets.heard(&two, &docker(500), probe);
        for _ in 0..5 {
            let taken = budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .unwrap();
            assert_eq!(taken.left, None, "the fields report their own");
        }
        // Fields that say none is left hold, though the budget has room.
        budgets.heard(&two, &docker(0), probe);
        assert_eq!(
            budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .unwrap_err(),
            probe
        );
        // Without fields, or once they are stale, the budget decides, unspent by the above.
        tokio::time::advance(Duration::from_hours(6)).await;
        assert_eq!(
            budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .unwrap()
                .left,
            Some(1)
        );
        assert_eq!(
            budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .unwrap()
                .left,
            Some(0)
        );
        assert!(
            budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .is_err()
        );
        // A fresh reading lifts a spent budget.
        budgets.heard(&two, &docker(7), probe);
        assert!(
            budgets
                .take(&two, Figures::BuiltIn, wait, probe)
                .await
                .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "tokio's timer")]
    async fn a_configured_budget_stops_at_its_figures_whatever_the_fields_say() {
        let budgets = Budgets::default();
        let two = budget(Some((2, Duration::from_hours(1))), None);
        let (wait, probe) = (Duration::ZERO, Duration::from_mins(1));
        // Fields that say plenty is left: requests go, and spend the budget as they do.
        budgets.heard(&two, &docker(500), probe);
        let configured = Figures::Configured;
        assert_eq!(
            budgets
                .take(&two, configured, wait, probe)
                .await
                .unwrap()
                .left,
            Some(1)
        );
        assert_eq!(
            budgets
                .take(&two, configured, wait, probe)
                .await
                .unwrap()
                .left,
            Some(0)
        );
        // A ceiling: the fields never lift it.
        let until = budgets
            .take(&two, configured, wait, probe)
            .await
            .unwrap_err();
        assert!(until > Duration::from_mins(59), "{until:?}");
        budgets.heard(&two, &docker(7), probe);
        assert!(budgets.take(&two, configured, wait, probe).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "tokio's timer")]
    async fn a_configured_budget_still_holds_while_the_fields_say_none_is_left() {
        let budgets = Budgets::default();
        let ten = budget(Some((10, Duration::from_hours(1))), None);
        let (wait, probe) = (Duration::ZERO, Duration::from_mins(1));
        budgets.heard(&ten, &docker(0), probe);
        // The budget has room, but the fields hold it: one request per `probe` asks again.
        let configured = Figures::Configured;
        assert_eq!(
            budgets
                .take(&ten, configured, wait, probe)
                .await
                .unwrap_err(),
            probe
        );
        tokio::time::advance(probe).await;
        assert_eq!(
            budgets
                .take(&ten, configured, wait, probe)
                .await
                .unwrap()
                .left,
            Some(9),
            "the probe spends the budget too"
        );
        assert!(budgets.take(&ten, configured, wait, probe).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "tokio's timer")]
    async fn concurrent_slots_are_held_until_dropped() {
        let budgets = Budgets::default();
        let two = budget(None, Some(2));
        let wait = Duration::from_millis(500);
        let first = budgets
            .take(&two, Figures::BuiltIn, wait, Duration::from_mins(1))
            .await
            .unwrap();
        let _second = budgets
            .take(&two, Figures::BuiltIn, wait, Duration::from_mins(1))
            .await
            .unwrap();
        assert!(first.slot.is_some());
        // A third waits `wait`, then is told to come back.
        let started = tokio::time::Instant::now();
        assert_eq!(
            budgets
                .take(&two, Figures::BuiltIn, wait, Duration::from_mins(1))
                .await
                .unwrap_err(),
            CONCURRENT_RETRY
        );
        assert_eq!(started.elapsed(), wait);
        // A slot given back within the wait is taken.
        let later = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(first);
        });
        assert!(
            budgets
                .take(&two, Figures::BuiltIn, wait, Duration::from_mins(1))
                .await
                .is_ok()
        );
        later.await.unwrap();
    }
}
