//! What is in use, so eviction leaves it alone: the meeting point of the fetcher and the evictor.
//!
//! The fetcher *pins* what it is using: an entry's key and its blob's digest while a fetch for
//! the key is in flight (with the stale entry's digest it may renew) or a client streams the
//! entry from the blob store; a digest from just before a commit's `BlobStore::put` until its
//! entry is recorded and in the hot index. The evictor *blocks* what it is about to drop:
//! entries and blobs while their eviction is written and the hot index cleaned, a digest while
//! the orphan sweep forgets and deletes it.
//!
//! The two exclude each other under one lock: the evictor leaves out every pinned victim, and a
//! pin of something blocked waits until the block is lifted (one metadata write). So nothing in
//! use is evicted, no blob is deleted while it is read or committed, and a commit that refers to
//! a blob again either keeps the sweep away from it or waits for the delete and then writes the
//! bytes anew. The docs' *Eviction* has the argument.
//!
//! The state is striped by thread ([`crate::stripes`]), so pins on different threads, every hit
//! taking one, never share a lock: a pin counts in its thread's stripe alone, under that
//! stripe's lock. Every stripe holds every block, and a block or its lifting takes all the
//! stripes' locks, so "one lock" above is each pin's stripe, which the evictor holds too.

use std::borrow::Borrow;
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use cachedaddy_api::{ByDigest, Digest, DigestSet, Victims};
use tokio::sync::Notify;

use crate::hashing::{HashedKey, PassThrough, PrehashedSet};
use crate::stripes::{STRIPES, stripe};

/// One stripe: the pins taken on its threads, and every block.
#[derive(Debug, Default)]
struct State {
    /// Grown by clients' keys: hashed once per key ([`HashedKey`]).
    keys: Counts<Arc<HashedKey>, PassThrough<Arc<HashedKey>>>,
    /// Digests: 8 of their bytes.
    digests: Counts<Digest, ByDigest>,
    /// Grown by clients' keys: hashed once per key ([`HashedKey`]).
    blocked_keys: PrehashedSet<HashedKey>,
    /// Digests: 8 of their bytes.
    blocked_digests: DigestSet,
}

/// A stripe's lock, on cache lines of its own.
#[repr(align(128))]
#[derive(Debug, Default)]
struct Stripe(Mutex<State>);

/// The pins and blocks of one process.
#[derive(Debug, Default)]
pub(crate) struct Pins {
    stripes: [Stripe; STRIPES],
    /// Raised by every block, with every stripe locked, so a lookup can tell whether an
    /// eviction ran while it read.
    epoch: AtomicU64,
    /// Woken when a block is lifted.
    unblocked: Notify,
    /// Wakes the evictor: a commit may have pushed a budget over, or a disk is full.
    pub(crate) wake: Notify,
    disk_full: AtomicBool,
    /// The shortest orphan grace the evictor sweeps with, in milliseconds, which the fetcher's
    /// cross-replica bounds derive from (0 until an evictor sets it: the default's).
    orphan_grace_ms: AtomicU64,
    /// The room writes have taken ahead on each local disk, which the sweep frees room for.
    pub(crate) reserved: Arc<crate::reserve::Reservations>,
    /// Pins waiting for a block to be lifted now, for tests to know a waiter has arrived.
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

/// Something pinned, unpinned when dropped.
#[derive(Debug)]
pub(crate) struct Pin {
    pins: Arc<Pins>,
    /// The stripe it counts in.
    stripe: usize,
    key: Option<Arc<HashedKey>>,
    digest: Option<Digest>,
}

/// Victims blocked, unblocked when dropped.
#[derive(Debug)]
pub(crate) struct Block {
    pins: Arc<Pins>,
    keys: Vec<HashedKey>,
    digests: Vec<Digest>,
}

/// The most items [`Counts`] keeps at no pin beyond twice those pinned.
const UNPINNED: usize = 256;

/// How many pins hold each item. An item stays at a count of zero when its last pin goes, so
/// pinning it again (a hot entry, on every hit) looks it up once and neither copies it nor
/// allocates; items at zero are swept once they pass [`UNPINNED`] and twice those pinned.
#[derive(Debug)]
struct Counts<T, S> {
    // A `Cell`, so the count changes beside the key that a lookup returns.
    counts: HashMap<T, Cell<usize>, S>,
    /// Items with a count above zero.
    pinned: usize,
}

impl<T, S: Default> Default for Counts<T, S> {
    fn default() -> Self {
        Self {
            counts: HashMap::default(),
            pinned: 0,
        }
    }
}

impl<T: Hash + Eq + Clone, S: BuildHasher> Counts<T, S> {
    /// Counts a pin of `item`, made by `owned` if it is new; returns the copy the pin holds.
    fn add<Q: Hash + Eq + ?Sized>(&mut self, item: &Q, owned: impl FnOnce() -> T) -> T
    where
        T: Borrow<Q>,
    {
        if let Some((held, count)) = self.counts.get_key_value(item) {
            if count.get() == 0 {
                self.pinned += 1;
            }
            count.set(count.get() + 1);
            return held.clone();
        }
        let held = owned();
        self.counts.insert(held.clone(), Cell::new(1));
        self.pinned += 1;
        held
    }

    /// Counts a pin of `item` gone.
    fn remove(&mut self, item: &T) {
        let Some(count) = self.counts.get(item) else {
            return;
        };
        count.set(count.get() - 1);
        if count.get() > 0 {
            return;
        }
        self.pinned -= 1;
        if self.counts.len() > UNPINNED + 2 * self.pinned {
            self.counts.retain(|_, count| count.get() > 0);
        }
    }

    /// Whether `item` is pinned.
    fn holds<Q: Hash + Eq + ?Sized>(&self, item: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.counts.get(item).is_some_and(|count| count.get() > 0)
    }
}

impl Pins {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self, stripe: usize) -> MutexGuard<'_, State> {
        self.stripes[stripe]
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every stripe, locked in order.
    fn lock_all(&self) -> Vec<MutexGuard<'_, State>> {
        (0..STRIPES).map(|stripe| self.lock(stripe)).collect()
    }

    /// Pins `key` and `digest` (either may be absent), first waiting while either is blocked.
    /// Says whether it waited: then an eviction of them has just finished, and what the caller
    /// looked up before may be gone.
    pub(crate) async fn pin(
        self: &Arc<Self>,
        key: Option<&HashedKey>,
        digest: Option<Digest>,
    ) -> (Pin, bool) {
        let mut waited = false;
        let stripe = stripe();
        loop {
            let mut unblocked = pin!(self.unblocked.notified());
            {
                let mut state = self.lock(stripe);
                let blocked = key.is_some_and(|key| state.blocked_keys.contains(key))
                    || digest.is_some_and(|digest| state.blocked_digests.contains(&digest));
                if !blocked {
                    let key = key.map(|key| state.keys.add(key, || Arc::new(key.clone())));
                    if let Some(digest) = &digest {
                        state.digests.add(digest, || *digest);
                    }
                    let pin = Pin {
                        pins: Arc::clone(self),
                        stripe,
                        key,
                        digest,
                    };
                    return (pin, waited);
                }
                // Registered while the state is locked, so a block lifted once it is unlocked
                // wakes it; only a blocked pin pays for the registration.
                unblocked.as_mut().enable();
            }
            waited = true;
            #[cfg(test)]
            self.waiting.fetch_add(1, Ordering::SeqCst);
            unblocked.await;
            #[cfg(test)]
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// How many pins are waiting for a block to be lifted.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// The current epoch: compare it with [`Pins::unchanged`] after a read.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Runs `then` if no block was taken since `epoch`, under a stripe's lock (which every block
    /// takes), so no eviction can start in between; says whether it ran. A lookup fills the hot
    /// index this way, so an entry read just before its eviction never lands in the index after
    /// the eviction cleaned it.
    pub(crate) fn unchanged(&self, epoch: u64, then: impl FnOnce()) -> bool {
        let state = self.lock(stripe());
        if self.epoch.load(Ordering::SeqCst) == epoch {
            then();
            drop(state);
            true
        } else {
            false
        }
    }

    /// Leaves out of `victims` every pinned entry and blob, and blocks the rest until the
    /// returned [`Block`] is dropped.
    pub(crate) fn block(self: &Arc<Self>, victims: Victims) -> (Victims, Block) {
        let mut stripes = self.lock_all();
        let entries: Vec<HashedKey> = victims
            .entries
            .into_iter()
            .map(HashedKey::new)
            .filter(|key| {
                !stripes[0].blocked_keys.contains(key)
                    && !stripes.iter().any(|state| state.keys.holds(key))
            })
            .collect();
        let blobs: Vec<Digest> = victims
            .blobs
            .into_iter()
            .filter(|digest| {
                !stripes[0].blocked_digests.contains(digest)
                    && !stripes.iter().any(|state| state.digests.holds(digest))
            })
            .collect();
        for state in &mut stripes {
            state.blocked_keys.extend(entries.iter().cloned());
            state.blocked_digests.extend(blobs.iter().copied());
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        drop(stripes);
        let block = Block {
            pins: Arc::clone(self),
            keys: entries.clone(),
            digests: blobs.clone(),
        };
        let entries = entries.into_iter().map(HashedKey::into_key).collect();
        (Victims { entries, blobs }, block)
    }

    /// Blocks one digest for the orphan sweep; `None` if it is pinned or blocked already. The
    /// epoch stays: an orphan has no entry, so no lookup can be reading one of its entries.
    pub(crate) fn block_digest(self: &Arc<Self>, digest: Digest) -> Option<Block> {
        let mut stripes = self.lock_all();
        if stripes[0].blocked_digests.contains(&digest)
            || stripes.iter().any(|state| state.digests.holds(&digest))
        {
            return None;
        }
        for state in &mut stripes {
            state.blocked_digests.insert(digest);
        }
        drop(stripes);
        Some(Block {
            pins: Arc::clone(self),
            keys: Vec::new(),
            digests: vec![digest],
        })
    }

    /// Sets the shortest orphan grace the evictor sweeps with (`Eviction::grace_floor`).
    pub(crate) fn set_orphan_grace(&self, grace: Duration) {
        let ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX).max(1);
        self.orphan_grace_ms.store(ms, Ordering::Relaxed);
    }

    /// The shortest orphan grace the evictor sweeps with, short of room or not: an orphaned
    /// blob's bytes stay at least this long, on every replica's sweep.
    pub(crate) fn orphan_grace(&self) -> Duration {
        match self.orphan_grace_ms.load(Ordering::Relaxed) {
            0 => crate::settings::Eviction::default().grace_floor(),
            ms => Duration::from_millis(ms),
        }
    }

    /// A commit landed: wake the evictor, in case a budget is now over.
    pub(crate) fn committed(&self) {
        self.wake.notify_one();
    }

    /// A write hit a full disk: wake the evictor for an emergency pass.
    pub(crate) fn disk_full(&self) {
        self.disk_full.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// Whether a disk filled up since the last call.
    pub(crate) fn take_disk_full(&self) -> bool {
        self.disk_full.swap(false, Ordering::Relaxed)
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut state = self.pins.lock(self.stripe);
        if let Some(key) = &self.key {
            state.keys.remove(key);
        }
        if let Some(digest) = &self.digest {
            state.digests.remove(digest);
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut stripes = self.pins.lock_all();
        for state in &mut stripes {
            for key in &self.keys {
                state.blocked_keys.remove(key);
            }
            for digest in &self.digests {
                state.blocked_digests.remove(digest);
            }
        }
        drop(stripes);
        self.pins.unblocked.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::{CacheKey, CacheName, Digest, EntryKey, Victims};

    use super::Pins;
    use crate::hashing::HashedKey;

    fn key(name: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("c").unwrap(),
            key: CacheKey::new(name),
        }
    }

    fn hashed(name: &str) -> HashedKey {
        HashedKey::new(key(name))
    }

    fn digest(n: u8) -> Digest {
        Digest::from_bytes([n; 32])
    }

    #[tokio::test]
    async fn pinned_victims_are_left_out_and_blocked_ones_wait() {
        let pins = Pins::new();
        let (held, waited) = pins.pin(Some(&hashed("a")), Some(digest(1))).await;
        assert!(!waited);
        let (kept, block) = pins.block(Victims {
            entries: vec![key("a"), key("b")],
            blobs: vec![digest(1), digest(2)],
        });
        assert_eq!(kept.entries, [key("b")], "a pinned entry is left out");
        assert_eq!(kept.blobs, [digest(2)], "a pinned blob is left out");
        assert!(pins.block_digest(digest(1)).is_none(), "pinned");
        assert!(pins.block_digest(digest(2)).is_none(), "blocked already");

        let waiting = {
            let pins = std::sync::Arc::clone(&pins);
            tokio::spawn(async move { pins.pin(None, Some(digest(2))).await.1 })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "a blocked digest waits");
        let epoch = pins.epoch();
        drop(block);
        assert!(waiting.await.unwrap(), "and says it waited");
        assert!(pins.unchanged(epoch, || ()));
        drop(held);
        let block = pins.block_digest(digest(1)).unwrap();
        assert!(
            pins.unchanged(epoch, || ()),
            "the sweep's block leaves the epoch"
        );
        drop(block);
        let (_, block) = pins.block(Victims::default());
        assert!(
            !pins.unchanged(epoch, || ()),
            "an eviction's block raises it"
        );
        drop(block);
    }

    #[test]
    fn a_pin_on_another_thread_s_stripe_is_left_out_too() {
        let pins = Pins::new();
        // A thread of another stripe than this one's (they are given out in turn).
        let here = crate::stripes::stripe();
        let held = loop {
            let pins = std::sync::Arc::clone(&pins);
            let (stripe, held) = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let held = runtime
                    .block_on(pins.pin(Some(&hashed("a")), Some(digest(1))))
                    .0;
                (crate::stripes::stripe(), held)
            })
            .join()
            .unwrap();
            if stripe != here {
                break held;
            }
        };
        let (kept, block) = pins.block(Victims {
            entries: vec![key("a")],
            blobs: vec![digest(1)],
        });
        assert!(kept.entries.is_empty(), "{kept:?}");
        assert!(kept.blobs.is_empty(), "{kept:?}");
        assert!(pins.block_digest(digest(1)).is_none());
        drop((block, held));
        assert!(pins.block_digest(digest(1)).is_some());
    }

    #[tokio::test]
    async fn an_entry_pinned_before_but_not_now_can_be_evicted() {
        let pins = Pins::new();
        drop(pins.pin(Some(&hashed("a")), Some(digest(1))).await.0);
        let (kept, _block) = pins.block(Victims {
            entries: vec![key("a")],
            blobs: vec![digest(1)],
        });
        assert_eq!(kept.entries, [key("a")]);
        assert_eq!(kept.blobs, [digest(1)]);
    }

    #[tokio::test]
    async fn items_no_longer_pinned_are_swept() {
        let pins = Pins::new();
        let (_held, _) = pins.pin(Some(&hashed("held")), Some(digest(0))).await;
        for n in 0..1000_u16 {
            let name = n.to_string();
            drop(pins.pin(Some(&hashed(&name)), None).await.0);
        }
        for n in 1..=255 {
            drop(pins.pin(None, Some(digest(n))).await.0);
        }
        let state = pins.lock(crate::stripes::stripe());
        assert!(
            state.keys.counts.len() <= super::UNPINNED + 3,
            "{}",
            state.keys.counts.len()
        );
        assert!(state.keys.holds(&hashed("held")), "a pinned key stays");
        assert_eq!(
            state.digests.counts.len(),
            256,
            "below the bound, none is swept"
        );
        assert_eq!(state.digests.pinned, 1);
    }
}
