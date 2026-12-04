//! Request budgets the replicas count together, through the metadata store they share
//! ([`MetadataStore::take_budget`]; design.md, *Request budgets*).
//!
//! A replica does not ask the store once per request: it takes a **lease** of up to
//! [`MAX_BATCH`] requests at once, which the store counts in its current slot (a 32nd of the
//! window), and sends them before that slot ends, so a lease never stretches the window. The
//! batch follows what the replica sent of its last lease (twice that once it was used up, one
//! to start), up to a 64th of the limit, so a replica that sends little takes little. Each
//! budget's lease is asked for by one request at a time; the others wait for it.
//!
//! Requests a replica leased and did not send before the slot ended were counted and not sent:
//! the fleet sends less than the limit, never more. The store counts by its one clock, so the
//! replicas' clocks need not agree.
//!
//! A store that does not share budgets (redb, a single node) answers `None`, and the budgets are
//! counted in this process alone, as they always are besides. A store that fails, or answers no
//! sooner than [`TIMEOUT`], is not asked again for [`BACKOFF`]: meanwhile each replica counts in
//! its own process (fail open), each sending up to the whole budget, and the upstream's own
//! rate-limit fields and 429s, which hold the origin, keep it from more than that.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cachedaddy_api::{BoxFuture, BudgetGrant, BudgetTake, MetadataStore, Result};
use tokio::time::Instant;
use tracing::{debug, warn};

/// The most requests a lease takes at once.
pub(crate) const MAX_BATCH: u32 = 16;

/// How long the store has to answer before it is counted as failed.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(1);

/// How long a store that failed is left alone: budgets are counted in this process meanwhile.
pub(crate) const BACKOFF: Duration = Duration::from_secs(5);

/// How often a store that keeps failing is warned of, at most.
const WARN_EVERY: Duration = Duration::from_mins(1);

/// Where budgets are counted together with other replicas.
pub(crate) trait Ledger: Send + Sync {
    /// See [`MetadataStore::take_budget`].
    fn take(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>>;
}

impl Ledger for Arc<dyn MetadataStore> {
    fn take(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>> {
        self.take_budget(take)
    }
}

/// The largest lease of a budget of `limit` requests per window.
pub(crate) fn batch(limit: u32) -> u32 {
    (limit / 64).clamp(1, MAX_BATCH)
}

/// A budget's lease, in this replica.
#[derive(Debug, Default)]
pub(super) struct Lease {
    /// Requests leased and not yet sent.
    left: u32,
    /// When they may no longer be sent: the end of the slot they were counted in.
    until: Option<Instant>,
    /// Requests sent of the lease.
    used: u32,
    /// What the fleet had left once the lease was counted.
    fleet_left: u32,
    /// The store has no room before then.
    refused_until: Option<Instant>,
}

/// What the shared count said of one request.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Shared {
    /// It may be sent; the fleet has this many left.
    Granted(u32),
    /// The budget is spent for longer than the request may wait: room again after this.
    Spent(Duration),
    /// Count it in this process alone.
    Local,
}

/// A store that failed.
#[derive(Debug, Default)]
struct Down {
    until: Option<Instant>,
    warned: Option<Instant>,
}

/// The shared side of the budgets: the store, and whether it shares and answers.
pub(super) struct Fleet {
    ledger: Box<dyn Ledger>,
    /// The store said it does not share budgets.
    unshared: AtomicBool,
    down: Mutex<Down>,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet")
            .field("unshared", &self.unshared)
            .finish_non_exhaustive()
    }
}

impl Fleet {
    pub(super) fn new(ledger: Box<dyn Ledger>) -> Self {
        Self {
            ledger,
            unshared: AtomicBool::new(false),
            down: Mutex::new(Down::default()),
        }
    }

    fn down(&self) -> std::sync::MutexGuard<'_, Down> {
        self.down.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the store is left alone now, after a failure.
    fn resting(&self, now: Instant) -> bool {
        self.down().until.is_some_and(|until| now < until)
    }

    fn failed(&self, key: &str, error: &dyn std::fmt::Display) {
        let now = Instant::now();
        let mut down = self.down();
        down.until = Some(now + BACKOFF);
        if down
            .warned
            .is_none_or(|warned| now.duration_since(warned) >= WARN_EVERY)
        {
            down.warned = Some(now);
            warn!(budget = %key, %error, "cannot count the upstream request budgets with the other replicas; each replica counts them alone until the metadata store answers, so the replicas together may send more than a budget");
        } else {
            debug!(budget = %key, %error, "the metadata store still does not answer for the request budgets");
        }
    }

    /// Takes one request of the budget `key` (`limit` in any span of `window`) from the lease,
    /// or a new lease from the store, waiting for room until `deadline` at most.
    pub(super) async fn take(
        &self,
        key: &str,
        (limit, window): (u32, Duration),
        lease: &tokio::sync::Mutex<Lease>,
        deadline: Instant,
    ) -> Shared {
        loop {
            if self.unshared.load(Ordering::Relaxed) {
                return Shared::Local;
            }
            let mut lease = lease.lock().await;
            let now = Instant::now();
            if lease.left > 0 && lease.until.is_some_and(|until| now < until) {
                lease.left -= 1;
                lease.used += 1;
                return Shared::Granted(lease.fleet_left + lease.left);
            }
            if let Some(until) = lease.refused_until.filter(|until| now < *until) {
                drop(lease);
                if until > deadline {
                    return Shared::Spent(until - now);
                }
                tokio::time::sleep_until(until).await;
                continue;
            }
            if self.resting(now) {
                return Shared::Local;
            }
            // Twice what the last lease sent once it ran out; as much as it sent if not.
            let sent = if lease.left == 0 {
                lease.used.saturating_mul(2)
            } else {
                lease.used
            };
            let want = sent.clamp(1, batch(limit));
            *lease = Lease::default();
            let take = BudgetTake {
                key: key.to_owned(),
                limit,
                window,
                want,
            };
            match tokio::time::timeout(TIMEOUT, self.ledger.take(take)).await {
                Ok(Ok(None)) => {
                    self.unshared.store(true, Ordering::Relaxed);
                    return Shared::Local;
                }
                Ok(Ok(Some(grant))) if grant.granted > 0 => {
                    lease.left = grant.granted.min(want) - 1;
                    lease.used = 1;
                    lease.until = Some(now + grant.slot_left);
                    lease.fleet_left = grant.left;
                    return Shared::Granted(grant.left + lease.left);
                }
                Ok(Ok(Some(grant))) => {
                    lease.refused_until = Some(now + grant.retry.max(Duration::from_millis(1)));
                }
                Ok(Err(error)) => {
                    self.failed(key, &error);
                    return Shared::Local;
                }
                Err(_) => {
                    self.failed(key, &format_args!("no answer within {TIMEOUT:?}"));
                    return Shared::Local;
                }
            }
        }
    }
}
