//! How many fetches are in flight, and which have left since a request looked.
//!
//! A cold request notes whether its key's fetch is in flight, looks the key up, then joins that
//! fetch or leads one. A fetch that was in flight and left during the lookup committed (or
//! failed) meanwhile, so the request looks again rather than fetch the key a second time. A fetch
//! that both started and left during the lookup is caught here: each fetch is numbered when it
//! starts, and each key's stripe keeps the highest number of the fetches of its keys that have
//! left. A request that finds nothing in flight looks again when a fetch numbered after its
//! own look has left its key's stripe.
//!
//! The count and the latest number share one atomic, so a request that finds nothing in flight
//! (a hit, mostly) loads one value as it always did, and only a miss reads a stripe.

use std::hash::BuildHasher as _;
use std::sync::atomic::{AtomicU64, Ordering};

use cachedaddy_api::EntryKey;

/// Bits of [`Flying::now`] that count the fetches in flight; the rest number the latest fetch.
const COUNT_BITS: u32 = 24;
const COUNT: u64 = (1 << COUNT_BITS) - 1;
/// Stripes of keys: a fixed number, whatever the CPUs, so a request looks again for another
/// key's fetch only when the two share one of these.
const STRIPES: usize = 256;

/// The fetches in flight as a request saw them before its lookup.
#[derive(Debug, Clone, Copy)]
pub(super) struct Seen(u64);

impl Seen {
    /// Whether any fetch was in flight.
    pub(super) fn any(self) -> bool {
        self.0 & COUNT != 0
    }

    /// The number of the latest fetch started by then.
    fn latest(self) -> u64 {
        self.0 >> COUNT_BITS
    }
}

#[derive(Debug)]
pub(super) struct Flying {
    /// The latest fetch's number, then how many are in flight. Written under the lock of the
    /// map of fetches in flight, so it changes with it.
    now: AtomicU64,
    /// Per stripe of keys, the highest number of a fetch of one of them that has left.
    left: [AtomicU64; STRIPES],
}

impl Default for Flying {
    fn default() -> Self {
        Self {
            now: AtomicU64::new(0),
            left: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

impl Flying {
    /// The fetches in flight now.
    pub(super) fn now(&self) -> Seen {
        Seen(self.now.load(Ordering::Acquire))
    }

    /// A fetch starts, `in_flight` with it: its number. Under the map's lock.
    pub(super) fn start(&self, in_flight: usize) -> u64 {
        let number = Seen(self.now.load(Ordering::Relaxed)).latest() + 1;
        self.set(number, in_flight);
        number
    }

    /// The fetch numbered `number`, of `key`, has left, `in_flight` still. Under the map's lock.
    pub(super) fn leave(&self, key: &EntryKey, number: u64, in_flight: usize) {
        self.left[stripe(key)].fetch_max(number, Ordering::Release);
        self.set(Seen(self.now.load(Ordering::Relaxed)).latest(), in_flight);
    }

    /// Whether a fetch of `key`'s stripe started after `seen` and has left: it may have
    /// committed `key` while the request looked. Under the map's lock.
    pub(super) fn left_since(&self, key: &EntryKey, seen: Seen) -> bool {
        self.left[stripe(key)].load(Ordering::Acquire) > seen.latest()
    }

    fn set(&self, number: u64, in_flight: usize) {
        let in_flight = (in_flight as u64).min(COUNT);
        self.now
            .store((number << COUNT_BITS) | in_flight, Ordering::Release);
    }
}

fn stripe(key: &EntryKey) -> usize {
    // A fixed hasher: the stripe only spreads keys, it guards nothing.
    let hash = foldhash::fast::FixedState::default().hash_one(key);
    usize::try_from(hash % STRIPES as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{CacheKey, CacheName};

    use super::*;

    fn key(path: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("test").unwrap(),
            key: CacheKey::new(path),
        }
    }

    #[test]
    fn a_fetch_that_started_and_left_after_a_look_is_seen() {
        let flying = Flying::default();
        let seen = flying.now();
        assert!(!seen.any());
        let number = flying.start(1);
        assert!(flying.now().any());
        assert!(!flying.left_since(&key("a"), seen));
        flying.leave(&key("a"), number, 0);
        assert!(!flying.now().any());
        assert!(flying.left_since(&key("a"), seen));
        // A look after it left sees nothing new.
        assert!(!flying.left_since(&key("a"), flying.now()));
    }

    #[test]
    fn a_fetch_that_started_before_a_look_is_not_counted_as_after_it() {
        let flying = Flying::default();
        let number = flying.start(1);
        let seen = flying.now();
        assert!(seen.any());
        flying.leave(&key("a"), number, 0);
        assert!(!flying.left_since(&key("a"), seen));
    }
}
