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
//! bytes anew. design.md, *Eviction*, has the argument.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use cachedaddy_api::{Digest, EntryKey, Victims};
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct State {
    keys: HashMap<EntryKey, usize>,
    digests: HashMap<Digest, usize>,
    blocked_keys: HashSet<EntryKey>,
    blocked_digests: HashSet<Digest>,
    /// Raised by every block, so a lookup can tell whether an eviction ran while it read.
    epoch: u64,
}

/// The pins and blocks of one process.
#[derive(Debug, Default)]
pub(crate) struct Pins {
    state: Mutex<State>,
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
    key: Option<EntryKey>,
    digest: Option<Digest>,
}

/// Victims blocked, unblocked when dropped.
#[derive(Debug)]
pub(crate) struct Block {
    pins: Arc<Pins>,
    keys: Vec<EntryKey>,
    digests: Vec<Digest>,
}

fn add<T: Hash + Eq + Clone>(counts: &mut HashMap<T, usize>, item: &T) {
    // Cloned only when it is new: an entry would clone it every time.
    if let Some(count) = counts.get_mut(item) {
        *count += 1;
    } else {
        counts.insert(item.clone(), 1);
    }
}

fn remove<T: Hash + Eq>(counts: &mut HashMap<T, usize>, item: &T) {
    if let Some(count) = counts.get_mut(item) {
        *count -= 1;
        if *count == 0 {
            counts.remove(item);
        }
    }
}

impl Pins {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Pins `key` and `digest` (either may be absent), first waiting while either is blocked.
    /// Says whether it waited: then an eviction of them has just finished, and what the caller
    /// looked up before may be gone.
    pub(crate) async fn pin(
        self: &Arc<Self>,
        key: Option<&EntryKey>,
        digest: Option<Digest>,
    ) -> (Pin, bool) {
        let mut waited = false;
        loop {
            let mut unblocked = pin!(self.unblocked.notified());
            {
                let mut state = self.lock();
                let blocked = key.is_some_and(|key| state.blocked_keys.contains(key))
                    || digest.is_some_and(|digest| state.blocked_digests.contains(&digest));
                if !blocked {
                    if let Some(key) = key {
                        add(&mut state.keys, key);
                    }
                    if let Some(digest) = &digest {
                        add(&mut state.digests, digest);
                    }
                    let pin = Pin {
                        pins: Arc::clone(self),
                        key: key.cloned(),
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
        self.lock().epoch
    }

    /// Runs `then` if no block was taken since `epoch`, under the lock, so no eviction can start
    /// in between; says whether it ran. A lookup fills the hot index this way, so an entry read
    /// just before its eviction never lands in the index after the eviction cleaned it.
    pub(crate) fn unchanged(&self, epoch: u64, then: impl FnOnce()) -> bool {
        let state = self.lock();
        if state.epoch == epoch {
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
        let mut state = self.lock();
        let entries: Vec<EntryKey> = victims
            .entries
            .into_iter()
            .filter(|key| !state.keys.contains_key(key) && !state.blocked_keys.contains(key))
            .collect();
        let blobs: Vec<Digest> = victims
            .blobs
            .into_iter()
            .filter(|digest| {
                !state.digests.contains_key(digest) && !state.blocked_digests.contains(digest)
            })
            .collect();
        state.blocked_keys.extend(entries.iter().cloned());
        state.blocked_digests.extend(blobs.iter().copied());
        state.epoch += 1;
        drop(state);
        let block = Block {
            pins: Arc::clone(self),
            keys: entries.clone(),
            digests: blobs.clone(),
        };
        (Victims { entries, blobs }, block)
    }

    /// Blocks one digest for the orphan sweep; `None` if it is pinned or blocked already. The
    /// epoch stays: an orphan has no entry, so no lookup can be reading one of its entries.
    pub(crate) fn block_digest(self: &Arc<Self>, digest: Digest) -> Option<Block> {
        let mut state = self.lock();
        if state.digests.contains_key(&digest) || !state.blocked_digests.insert(digest) {
            return None;
        }
        drop(state);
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
        let mut state = self.pins.lock();
        if let Some(key) = &self.key {
            remove(&mut state.keys, key);
        }
        if let Some(digest) = &self.digest {
            remove(&mut state.digests, digest);
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut state = self.pins.lock();
        for key in &self.keys {
            state.blocked_keys.remove(key);
        }
        for digest in &self.digests {
            state.blocked_digests.remove(digest);
        }
        drop(state);
        self.pins.unblocked.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::{CacheKey, CacheName, Digest, EntryKey, Victims};

    use super::Pins;

    fn key(name: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("c").unwrap(),
            key: CacheKey::new(name),
        }
    }

    fn digest(n: u8) -> Digest {
        Digest::from_bytes([n; 32])
    }

    #[tokio::test]
    async fn pinned_victims_are_left_out_and_blocked_ones_wait() {
        let pins = Pins::new();
        let (held, waited) = pins.pin(Some(&key("a")), Some(digest(1))).await;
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
}
