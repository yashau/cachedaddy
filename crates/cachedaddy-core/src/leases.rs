//! Leases the fetcher and the evictor hold on the coordinator besides a fetch's own: a blob's,
//! the sweep's, and a long read's (design.md, *Eviction*, *Across replicas*). Each is renewed
//! from a task of its own while held and released when dropped.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{Acquired, Coordinator, Digest, Lease, LeaseKey, Result};
use tokio::task::JoinHandle;
use tokio::time::Instant;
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

/// Long reads of blobs, marked where every replica's sweep sees them: once a read has lasted
/// `after`, a [`LeaseKey::Read`] lease of its blob is taken and renewed until its [`ReadMark`] is
/// dropped (the read ended, or its client left), then released. One watcher task takes the
/// leases as reads come due; a read costs two short critical sections of a mutex and nothing more
/// unless it lasts. (A task and a timer per read were a twentieth of a small hit's CPU.) The
/// watcher runs while reads come: it ends only after a whole read's delay with none registered
/// and none started, so short reads one after another (hits) do not start it again each time.
/// The reads are striped by thread ([`crate::stripes`]), each stripe with its own lock and
/// watcher, so hits on different threads never share a lock.
#[derive(Debug)]
pub(crate) struct ReadMarks {
    stripes: Box<[Arc<Marks>]>,
}

#[derive(Debug)]
struct Marks {
    coordinator: Arc<dyn Coordinator>,
    reads: Mutex<Reads>,
    /// A read comes due sooner than the watcher wakes.
    sooner: tokio::sync::Notify,
    /// Watchers started, for tests.
    #[cfg(test)]
    watchers: AtomicU64,
}

/// The registered reads, in slots reused as reads end.
#[derive(Debug, Default)]
struct Reads {
    slots: Vec<Slot>,
    free: Vec<usize>,
    /// The watcher is running.
    watching: bool,
    /// When the watcher wakes next, if a read is still to come due or it is idle.
    wakes: Option<Instant>,
    /// A read was registered since the watcher last looked.
    started: bool,
    /// The latest read's delay: how long an idle watcher waits before it ends.
    linger: Duration,
}

#[derive(Debug, Default)]
struct Slot {
    /// Counts the reads the slot has held, so a late lease finds whether its read is still there.
    generation: u64,
    read: Option<Read>,
}

#[derive(Debug)]
struct Read {
    digest: Digest,
    due: Instant,
    /// Its lease is being taken, or held.
    marking: bool,
    held: Option<Holding>,
}

impl ReadMarks {
    pub(crate) fn new(coordinator: &Arc<dyn Coordinator>) -> Self {
        Self {
            stripes: (0..crate::stripes::STRIPES)
                .map(|_| {
                    Arc::new(Marks {
                        coordinator: Arc::clone(coordinator),
                        reads: Mutex::default(),
                        sooner: tokio::sync::Notify::new(),
                        #[cfg(test)]
                        watchers: AtomicU64::new(0),
                    })
                })
                .collect(),
        }
    }

    /// The calling thread's stripe.
    fn shared(&self) -> &Arc<Marks> {
        &self.stripes[crate::stripes::stripe()]
    }

    /// Registers a read of `digest`, to be marked once it has lasted `after`.
    pub(crate) fn start(&self, digest: Digest, after: Duration) -> ReadMark {
        let due = Instant::now() + after;
        let shared = self.shared();
        let mut reads = shared.lock();
        let slot = if let Some(slot) = reads.free.pop() {
            slot
        } else {
            reads.slots.push(Slot::default());
            reads.slots.len() - 1
        };
        reads.slots[slot].read = Some(Read {
            digest,
            due,
            marking: false,
            held: None,
        });
        let generation = reads.slots[slot].generation;
        reads.started = true;
        reads.linger = after;
        let start = !std::mem::replace(&mut reads.watching, true);
        let sooner = !start && reads.wakes.is_none_or(|wakes| due < wakes);
        if sooner {
            reads.wakes = Some(due);
        }
        drop(reads);
        if start {
            #[cfg(test)]
            shared.watchers.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(Arc::clone(shared).watch());
        } else if sooner {
            shared.sooner.notify_one();
        }
        ReadMark {
            shared: Arc::clone(shared),
            slot,
            generation,
        }
    }
}

impl Marks {
    fn lock(&self) -> MutexGuard<'_, Reads> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The watcher: marks each read as it comes due, until a read's delay passes with none
    /// registered and none started.
    async fn watch(self: Arc<Self>) {
        loop {
            let now = Instant::now();
            let mut due = Vec::new();
            let mut wakes: Option<Instant> = None;
            {
                let mut reads = self.lock();
                let started = std::mem::take(&mut reads.started);
                if reads.free.len() == reads.slots.len() {
                    // Idle: a new read's due time is past this wake, so it does not wake the
                    // watcher early.
                    if !started && reads.wakes.is_some_and(|wakes| wakes <= now) {
                        reads.watching = false;
                        reads.wakes = None;
                        return;
                    }
                    wakes = Some(now + reads.linger);
                }
                for (slot, entry) in reads.slots.iter_mut().enumerate() {
                    let Some(read) = entry.read.as_mut().filter(|read| !read.marking) else {
                        continue;
                    };
                    if read.due <= now {
                        read.marking = true;
                        due.push((slot, entry.generation, read.digest));
                    } else {
                        wakes = Some(wakes.map_or(read.due, |wakes| wakes.min(read.due)));
                    }
                }
                reads.wakes = wakes;
            }
            for (slot, generation, digest) in due {
                tokio::spawn(Arc::clone(&self).mark(slot, generation, digest));
            }
            if let Some(wakes) = wakes {
                tokio::select! {
                    () = tokio::time::sleep_until(wakes) => {}
                    () = self.sooner.notified() => {}
                }
            } else {
                self.sooner.notified().await;
            }
        }
    }

    /// Takes the lease of a read that came due, kept if the read is still going.
    async fn mark(self: Arc<Self>, slot: usize, generation: u64, digest: Digest) {
        let key = LeaseKey::Read {
            digest,
            reader: reader(),
        };
        let holding = match Holding::try_acquire(&self.coordinator, key).await {
            Ok(holding) => holding,
            Err(error) => {
                warn!(%digest, %error, "cannot mark a long read; another replica's sweep may delete its blob");
                return;
            }
        };
        let mut reads = self.lock();
        let entry = &mut reads.slots[slot];
        if entry.generation == generation
            && let Some(read) = entry.read.as_mut()
        {
            // `None`: another read with the same number holds it, kept all the same.
            read.held = holding;
            return;
        }
        // The read ended meanwhile: dropping the holding releases it.
        drop(reads);
        drop(holding);
    }
}

/// A read registered with [`ReadMarks`]; dropping it ends the read, releasing its lease if it has
/// one.
#[derive(Debug)]
pub(crate) struct ReadMark {
    shared: Arc<Marks>,
    slot: usize,
    generation: u64,
}

impl Drop for ReadMark {
    fn drop(&mut self) {
        let mut reads = self.shared.lock();
        let entry = &mut reads.slots[self.slot];
        if entry.generation != self.generation {
            return;
        }
        entry.generation += 1;
        let read = entry.read.take();
        reads.free.push(self.slot);
        drop(reads);
        // Dropping the holding releases it.
        drop(read);
    }
}

#[cfg(test)]
mod tests;
