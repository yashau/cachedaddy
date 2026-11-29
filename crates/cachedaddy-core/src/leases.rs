//! Leases the fetcher and the evictor hold on the coordinator besides a fetch's own: a blob's,
//! the sweep's, and a long read's (design.md, *Eviction*, *Across replicas*). Each is renewed
//! from a task of its own while held and released when dropped.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{Acquired, Coordinator, Digest, Lease, LeaseKey, Result};
use tokio::task::JoinHandle;
use tracing::warn;

/// How soon a lease another holder has is asked for again, at first; the wait doubles up to
/// [`WAIT_MAX`].
const WAIT_FIRST: Duration = Duration::from_millis(20);

/// The longest wait between two asks for a lease held elsewhere.
const WAIT_MAX: Duration = Duration::from_millis(500);

/// The shortest wait between two renewals, so a coordinator that keeps failing is not asked in a
/// tight loop once the lease's expiry has passed.
const RENEW_FLOOR: Duration = Duration::from_millis(250);

/// A lease held, renewed every third of what is left until it is dropped or lost; dropping it
/// releases it from a task of its own.
#[derive(Debug)]
pub(crate) struct Holding {
    coordinator: Arc<dyn Coordinator>,
    latest: Arc<Mutex<Lease>>,
    lost: Arc<AtomicBool>,
    renewing: JoinHandle<()>,
    released: bool,
}

impl Holding {
    /// Takes the lease of `key` if nobody holds it; `None` if someone does.
    pub(crate) async fn try_acquire(
        coordinator: &Arc<dyn Coordinator>,
        key: LeaseKey,
    ) -> Result<Option<Self>> {
        Ok(match coordinator.acquire(key).await? {
            Acquired::Granted(lease) => Some(Self::start(Arc::clone(coordinator), lease)),
            Acquired::Held { .. } => None,
        })
    }

    /// Takes the lease of `key`, waiting while someone else holds it: until they release it, or
    /// it lapses.
    pub(crate) async fn acquire(coordinator: &Arc<dyn Coordinator>, key: LeaseKey) -> Result<Self> {
        let mut pause = WAIT_FIRST;
        loop {
            if let Some(held) = Self::try_acquire(coordinator, key.clone()).await? {
                return Ok(held);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(WAIT_MAX);
        }
    }

    fn start(coordinator: Arc<dyn Coordinator>, lease: Lease) -> Self {
        let latest = Arc::new(Mutex::new(lease));
        let lost = Arc::new(AtomicBool::new(false));
        let renewing = tokio::spawn(renew(
            Arc::clone(&coordinator),
            Arc::clone(&latest),
            Arc::clone(&lost),
        ));
        Self {
            coordinator,
            latest,
            lost,
            renewing,
            released: false,
        }
    }

    fn latest(&self) -> Lease {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the lease is surely still held for at least `margin`: not lost, and with more than
    /// that left of it by this replica's estimate.
    pub(crate) fn holds_for(&self, margin: Duration) -> bool {
        !self.lost.load(Ordering::SeqCst)
            && self
                .latest()
                .expires_at
                .duration_since(SystemTime::now())
                .is_ok_and(|left| left > margin)
    }

    /// Releases it now and waits for the answer.
    pub(crate) async fn release(mut self) {
        self.renewing.abort();
        self.released = true;
        if let Err(error) = self.coordinator.release(self.latest()).await {
            warn!(%error, "cannot release a lease; it lapses instead");
        }
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        self.renewing.abort();
        if self.released {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lease = self.latest();
        let coordinator = Arc::clone(&self.coordinator);
        runtime.spawn(async move {
            if let Err(error) = coordinator.release(lease).await {
                warn!(%error, "cannot release a lease; it lapses instead");
            }
        });
    }
}

async fn renew(
    coordinator: Arc<dyn Coordinator>,
    latest: Arc<Mutex<Lease>>,
    lost: Arc<AtomicBool>,
) {
    loop {
        let lease = latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let left = lease
            .expires_at
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        tokio::time::sleep((left / 3).max(RENEW_FLOOR)).await;
        match coordinator.renew(lease).await {
            Ok(Some(renewed)) => *latest.lock().unwrap_or_else(PoisonError::into_inner) = renewed,
            Ok(None) => {
                lost.store(true, Ordering::SeqCst);
                warn!("a lease was lost: it lapsed and was taken over");
                return;
            }
            Err(error) => warn!(%error, "cannot renew a lease"),
        }
    }
}

/// A read's own number for its [`LeaseKey::Read`]: random, below 2^63, as the PostgreSQL
/// coordinator stores it.
fn reader() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    RandomState::new().hash_one(COUNT.fetch_add(1, Ordering::Relaxed)) >> 1
}

/// Marks a long read of a blob where every replica's sweep sees it: once the read has lasted
/// `after`, a [`LeaseKey::Read`] lease of the blob is taken and renewed until the mark is
/// dropped (the read ended, or its client left), then released. A short read costs nothing.
#[derive(Debug)]
pub(crate) struct ReadMark {
    task: JoinHandle<()>,
    held: Arc<Mutex<Option<Holding>>>,
}

impl ReadMark {
    pub(crate) fn start(
        coordinator: Arc<dyn Coordinator>,
        digest: Digest,
        after: Duration,
    ) -> Self {
        let held = Arc::new(Mutex::new(None));
        let task = tokio::spawn({
            let held = Arc::clone(&held);
            async move {
                tokio::time::sleep(after).await;
                let key = LeaseKey::Read {
                    digest,
                    reader: reader(),
                };
                match Holding::try_acquire(&coordinator, key).await {
                    Ok(Some(holding)) => {
                        *held.lock().unwrap_or_else(PoisonError::into_inner) = Some(holding);
                    }
                    // Another read with the same number holds it: kept all the same.
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%digest, %error, "cannot mark a long read; another replica's sweep may delete its blob");
                    }
                }
            }
        });
        Self { task, held }
    }
}

impl Drop for ReadMark {
    fn drop(&mut self) {
        self.task.abort();
        // Dropping the holding releases it.
        drop(
            self.held
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}
