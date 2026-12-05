//! The memory cap (R28) and what lives under it: the hot index, remembered upstream 404s and
//! 410s, pending touches, and reservations for buffers (spools, rewrites).
//!
//! One budget, `[limits] memory`. A fixed part is set aside when the fetcher starts: the metadata
//! store's own cache and the connection buffers every listener may hold at its connection cap.
//! Buffers reserve what they hold while they hold it. The hot index gets the rest: whenever a
//! reservation or an insert would pass the cap, the least recently used index entries go first.
//! A buffer that still does not fit is refused, never allocated, so the cap is never passed.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{EntryKey, Touch};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::hashing::{HashedKey, PrehashedMap};

/// Bookkeeping per index entry and per pending touch, besides its key and fields: the maps'
/// own slots and the ordering index.
const ENTRY_OVERHEAD: u64 = 192;
const TOUCH_OVERHEAD: u64 = 96;

/// What the hot index holds for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cached {
    /// A stored entry, as the metadata store has it; shared, so a hit takes it without copying
    /// its fields.
    Entry(Arc<super::hot::Hot>),
    /// Upstream answered this status (404 or 410, or a final 401 or 403 its protocol answers
    /// with a 4xx); remembered until `until`.
    Negative {
        /// The status the client is answered.
        status: u16,
        /// The message it is answered with, if not the core's own.
        message: Option<Arc<str>>,
        /// Upstream's own answer, served as it came, if it was small enough to keep.
        answer: Option<Arc<Missing>>,
        /// When it is forgotten.
        until: Instant,
    },
}

/// Upstream's own body for an object it does not have (a 404 or 410), its content type and
/// the protocol's stored fields it carried: proxy.golang.org's `not found: ... unknown revision
/// v9.9.9`, npm's `{"error":"Not found"}`, the Hugging Face Hub's `X-Error-Code: EntryNotFound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Missing {
    pub(crate) content_type: Option<http::HeaderValue>,
    pub(crate) body: bytes::Bytes,
    /// The protocol's [`cachedaddy_api::Protocol::stored_fields`] the answer had, in order.
    pub(crate) fields: Vec<(http::HeaderName, http::HeaderValue)>,
}

struct Slot {
    cached: Cached,
    tick: u64,
    bytes: u64,
    /// When it was read from the metadata store, or written to it.
    checked: Instant,
}

#[derive(Default)]
struct Inner {
    reserved: u64,
    /// Grown by clients' keys: hashed once per key ([`HashedKey`]).
    index: PrehashedMap<HashedKey, Slot>,
    order: BTreeMap<u64, HashedKey>,
    tick: u64,
    index_bytes: u64,
    /// Grown by clients' keys: hashed once per key ([`HashedKey`]).
    touches: PrehashedMap<HashedKey, SystemTime>,
    touch_bytes: u64,
    evicted: u64,
}

/// The budget and the hot index.
#[derive(Debug)]
pub(crate) struct Memory {
    limit: u64,
    fixed: u64,
    inner: Mutex<Inner>,
    /// Woken when a reservation is released.
    released: Notify,
    /// Woken when pending touches pass their share and should be flushed early.
    pub(crate) flush_soon: Notify,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("reserved", &self.reserved)
            .field("index", &self.index.len())
            .field("index_bytes", &self.index_bytes)
            .field("touches", &self.touches.len())
            .finish_non_exhaustive()
    }
}

/// Memory held for a buffer, given back when dropped.
#[derive(Debug)]
pub(crate) struct Reservation {
    memory: Arc<Memory>,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.memory.lock().reserved -= self.bytes;
        self.memory.released.notify_waiters();
    }
}

fn entry_bytes(key: &EntryKey, cached: &Cached) -> u64 {
    let fields = match cached {
        Cached::Entry(entry) => {
            // Twice: the head its hits share holds them again (see `hot`).
            2 * entry
                .headers
                .iter()
                .map(|(name, value)| name.len() + value.len() + 16)
                .sum::<usize>()
                + entry.validators.etag.as_ref().map_or(0, String::len)
                + entry
                    .validators
                    .last_modified
                    .as_ref()
                    .map_or(0, String::len)
                + entry.group.as_ref().map_or(0, String::len)
        }
        Cached::Negative {
            message, answer, ..
        } => {
            message.as_deref().map_or(0, str::len)
                + answer.as_deref().map_or(0, |answer| {
                    answer.body.len()
                        + answer
                            .content_type
                            .as_ref()
                            .map_or(0, http::HeaderValue::len)
                        + answer
                            .fields
                            .iter()
                            .map(|(name, value)| name.as_str().len() + value.len() + 16)
                            .sum::<usize>()
                })
        }
    };
    ENTRY_OVERHEAD + (key.cache.as_str().len() + key.key.as_str().len() + fields) as u64
}

impl Memory {
    /// A budget of `limit` bytes, `fixed` of them set aside.
    ///
    /// # Errors
    ///
    /// If `fixed` is not below `limit`: nothing would be left for the index and buffers.
    pub(crate) fn new(limit: u64, fixed: u64) -> Result<Arc<Self>, String> {
        if fixed >= limit {
            return Err(format!(
                "the memory cap of {limit} bytes is not above the {fixed} bytes set aside for the stores' own memory (the metadata store's cache, the blob store's upload buffers) and the listeners' connection buffers"
            ));
        }
        Ok(Arc::new(Self {
            limit,
            fixed,
            inner: Mutex::new(Inner::default()),
            released: Notify::new(),
            flush_soon: Notify::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is left for the index once fixed, reserved and touch bytes are counted.
    fn room(&self, inner: &Inner) -> u64 {
        self.limit
            .saturating_sub(self.fixed + inner.reserved + inner.touch_bytes)
    }

    /// Evicts least recently used index entries until it holds at most `room` bytes.
    fn shrink(inner: &mut Inner, room: u64) {
        while inner.index_bytes > room {
            let Some((_, key)) = inner.order.pop_first() else {
                break;
            };
            if let Some(slot) = inner.index.remove(&key) {
                inner.index_bytes -= slot.bytes;
                inner.evicted += 1;
            }
        }
    }

    /// The index's value for `key`, now the most recently used. A remembered status past its
    /// time is forgotten.
    #[cfg(test)]
    pub(crate) fn get(&self, key: &HashedKey) -> Option<Cached> {
        self.get_within(key, Duration::MAX)
    }

    /// [`Memory::get`], but `None` for an entry last checked against the metadata store more
    /// than `max_age` ago, so the caller reads the store again: another replica may have evicted
    /// or replaced it since.
    pub(crate) fn get_within(&self, key: &HashedKey, max_age: Duration) -> Option<Cached> {
        let mut inner = self.lock();
        let inner = &mut *inner;
        let quarter = inner.index.len() as u64 / 4;
        let slot = inner.index.get_mut(key)?;
        if matches!(slot.cached, Cached::Entry(_)) && slot.checked.elapsed() > max_age {
            return None;
        }
        if let Cached::Negative { until, .. } = slot.cached
            && until <= Instant::now()
        {
            let slot = inner.index.remove(key)?;
            inner.order.remove(&slot.tick);
            inner.index_bytes -= slot.bytes;
            return None;
        }
        // Approximately least recently used: a slot among the newest quarter of the order stays
        // where it is, so a hot entry costs no reordering (and no key copy) on each use. It can
        // then go before at most that quarter of the index, never before the older rest. The
        // newest stays in an index of any size, a small one's too.
        let since = inner.tick - slot.tick;
        if since >= quarter.max(1) {
            inner.tick += 1;
            inner.order.remove(&slot.tick);
            slot.tick = inner.tick;
            inner.order.insert(slot.tick, key.clone());
        }
        Some(slot.cached.clone())
    }

    /// Puts `cached` in the index under `key`, evicting the least recently used entries to make
    /// room. One that cannot fit even alone is not kept.
    pub(crate) fn insert(&self, key: HashedKey, cached: Cached) {
        let bytes = entry_bytes(&key, &cached);
        let mut inner = self.lock();
        let inner = &mut *inner;
        if let Some(old) = inner.index.remove(&key) {
            inner.order.remove(&old.tick);
            inner.index_bytes -= old.bytes;
        }
        let room = self.room(inner);
        if bytes > room {
            return;
        }
        Self::shrink(inner, room - bytes);
        inner.tick += 1;
        inner.order.insert(inner.tick, key.clone());
        inner.index_bytes += bytes;
        inner.index.insert(
            key,
            Slot {
                cached,
                tick: inner.tick,
                bytes,
                checked: Instant::now(),
            },
        );
    }

    /// Drops `key` from the index.
    /// Forgets every index slot of `cache` whose key starts with `prefix`: entries and
    /// remembered 404s alike. A scan of the whole index, for an operator's purge.
    pub(crate) fn remove_prefix(&self, cache: &cachedaddy_api::CacheName, prefix: &str) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        let gone: Vec<HashedKey> = inner
            .index
            .keys()
            .filter(|key| key.cache == *cache && key.key.as_str().starts_with(prefix))
            .cloned()
            .collect();
        for key in gone {
            if let Some(slot) = inner.index.remove(&key) {
                inner.order.remove(&slot.tick);
                inner.index_bytes -= slot.bytes;
            }
        }
    }

    pub(crate) fn remove(&self, key: &HashedKey) {
        let mut inner = self.lock();
        if let Some(slot) = inner.index.remove(key) {
            inner.order.remove(&slot.tick);
            inner.index_bytes -= slot.bytes;
        }
    }

    /// Reserves `bytes` for a buffer, evicting index entries to make room; `None` if they do
    /// not fit even with the index empty.
    pub(crate) fn try_reserve(self: &Arc<Self>, bytes: u64) -> Option<Reservation> {
        let mut inner = self.lock();
        if self.fixed + inner.reserved + inner.touch_bytes + bytes > self.limit {
            return None;
        }
        inner.reserved += bytes;
        let room = self.room(&inner);
        Self::shrink(&mut inner, room);
        Some(Reservation {
            memory: Arc::clone(self),
            bytes,
        })
    }

    /// Reserves `bytes`, waiting for other reservations to be released while they do not fit.
    /// `None` if `bytes` cannot fit at all.
    pub(crate) async fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Reservation> {
        if self.fixed + bytes > self.limit {
            return None;
        }
        loop {
            let released = self.released.notified();
            if let Some(reservation) = self.try_reserve(bytes) {
                return Some(reservation);
            }
            released.await;
        }
    }

    /// Records that `key` was used at `at`, for the next flush.
    pub(crate) fn touch(&self, key: &HashedKey, at: SystemTime) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        if let Some(last) = inner.touches.get_mut(key) {
            *last = (*last).max(at);
            return;
        }
        let bytes = TOUCH_OVERHEAD + (key.cache.as_str().len() + key.key.as_str().len()) as u64;
        inner.touches.insert(key.clone(), at);
        inner.touch_bytes += bytes;
        let room = self.room(inner);
        Self::shrink(inner, room);
        // Touches past an eighth of the budget are flushed early, so they never crowd out the
        // index for long.
        if inner.touch_bytes > (self.limit - self.fixed) / 8 {
            self.flush_soon.notify_one();
        }
    }

    /// Puts back touches taken that the store did not record (it failed), each keeping the later
    /// of its time and one recorded since, for the next flush. Unlike [`Self::touch`] this does
    /// not ask for an early flush: one that fails again would only spin.
    pub(crate) fn put_back_touches(&self, touches: Vec<Touch>) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        for Touch { key, at } in touches {
            let key = HashedKey::new(key);
            if let Some(last) = inner.touches.get_mut(&key) {
                *last = (*last).max(at);
                continue;
            }
            inner.touch_bytes +=
                TOUCH_OVERHEAD + (key.cache.as_str().len() + key.key.as_str().len()) as u64;
            inner.touches.insert(key, at);
        }
        let room = self.room(inner);
        Self::shrink(inner, room);
    }

    /// Every pending touch, taken.
    pub(crate) fn take_touches(&self) -> Vec<Touch> {
        let mut inner = self.lock();
        inner.touch_bytes = 0;
        std::mem::take(&mut inner.touches)
            .into_iter()
            .map(|(key, at)| Touch {
                key: key.into_key(),
                at,
            })
            .collect()
    }

    /// The index's size: entries, bytes, and entries evicted so far.
    #[cfg(test)]
    pub(crate) fn index_stats(&self) -> (usize, u64, u64) {
        let inner = self.lock();
        (inner.index.len(), inner.index_bytes, inner.evicted)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{CacheKey, CacheName, Digest, Entry, EntryKey, Headers, Validators};
    use tokio::time::Instant;

    use super::super::hot::Hot;
    use super::{Cached, ENTRY_OVERHEAD, Memory, entry_bytes};
    use crate::hashing::HashedKey;

    fn key(n: usize) -> HashedKey {
        HashedKey::new(EntryKey {
            cache: CacheName::new("c").unwrap(),
            key: CacheKey::new(format!("{n:07}")),
        })
    }

    fn entry() -> Cached {
        Cached::Entry(Hot::new(Entry {
            digest: Digest::from_bytes([0; 32]),
            size: 1,
            headers: Headers::new(),
            validators: Validators::default(),
            fetched_at: SystemTime::UNIX_EPOCH,
            last_used: SystemTime::UNIX_EPOCH,
            group: None,
        }))
    }

    /// Bytes one test entry takes.
    const ONE: u64 = ENTRY_OVERHEAD + 8;

    #[test]
    fn an_entry_s_fields_count_twice_for_the_head_its_hits_share() {
        let Cached::Entry(bare) = entry() else {
            unreachable!()
        };
        let mut fielded = Hot::into_entry(bare);
        fielded.headers.append("content-type", "text/plain");
        let fields = entry_bytes(&key(0), &Cached::Entry(Hot::new(fielded)));
        assert_eq!(fields - entry_bytes(&key(0), &entry()), 2 * (12 + 10 + 16));
    }

    #[test]
    fn a_hit_among_the_newest_quarter_keeps_its_place() {
        let memory = Memory::new(1000 + 8 * ONE, 1000).unwrap();
        for n in 0..8 {
            memory.insert(key(n), entry());
        }
        let tick = |n| memory.lock().index[&key(n)].tick;
        let (six, seven) = (tick(6), tick(7));
        assert!(memory.get(&key(6)).is_some());
        assert!(memory.get(&key(7)).is_some());
        assert_eq!((tick(6), tick(7)), (six, seven), "the newest quarter stays");
        assert!(memory.get(&key(5)).is_some());
        assert!(tick(5) > seven, "an older one moves to the newest");
        assert_eq!(memory.lock().order.len(), 8);
    }

    #[test]
    fn the_newest_entry_keeps_its_place_in_a_small_index() {
        let memory = Memory::new(1000 + 8 * ONE, 1000).unwrap();
        memory.insert(key(0), entry());
        let tick = memory.lock().tick;
        assert!(memory.get(&key(0)).is_some());
        assert_eq!(memory.lock().tick, tick, "the only entry stays");
        memory.insert(key(1), entry());
        assert!(memory.get(&key(0)).is_some());
        assert!(memory.get(&key(0)).is_some());
        assert_eq!(memory.lock().tick, tick + 2, "an older one moves, once");
    }

    #[test]
    fn the_index_evicts_least_recently_used_first() {
        let memory = Memory::new(1000 + 3 * ONE, 1000).unwrap();
        for n in 0..3 {
            memory.insert(key(n), entry());
        }
        assert!(memory.get(&key(0)).is_some());
        memory.insert(key(3), entry());
        assert!(
            memory.get(&key(1)).is_none(),
            "the least recently used goes"
        );
        for n in [0, 2, 3] {
            assert!(memory.get(&key(n)).is_some(), "{n} stays");
        }
        assert_eq!(memory.index_stats(), (3, 3 * ONE, 1));
    }

    #[test]
    fn reservations_evict_the_index_and_never_pass_the_cap() {
        let memory = Memory::new(1000 + 4 * ONE, 1000).unwrap();
        for n in 0..4 {
            memory.insert(key(n), entry());
        }
        let held = memory.try_reserve(2 * ONE).unwrap();
        assert_eq!(memory.index_stats().0, 2);
        assert!(memory.try_reserve(3 * ONE).is_none(), "past the cap");
        drop(held);
        assert!(memory.try_reserve(4 * ONE).is_some());
        assert_eq!(memory.index_stats().0, 0);
    }

    #[tokio::test]
    async fn a_waiting_reservation_gets_released_memory() {
        let memory = Memory::new(2000, 1000).unwrap();
        let held = memory.try_reserve(800).unwrap();
        let waiting = {
            let memory = std::sync::Arc::clone(&memory);
            tokio::spawn(async move { memory.reserve(500).await.is_some() })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(held);
        assert!(waiting.await.unwrap());
        assert!(memory.reserve(1001).await.is_none(), "never fits");
    }

    #[test]
    fn remembered_statuses_expire() {
        let memory = Memory::new(1 << 20, 0).unwrap();
        let until = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        memory.insert(
            key(0),
            Cached::Negative {
                status: 404,
                message: None,
                answer: None,
                until,
            },
        );
        assert!(memory.get(&key(0)).is_none());
        assert_eq!(memory.index_stats().0, 0);
    }

    #[test]
    fn touches_keep_the_latest_and_are_taken_once() {
        let memory = Memory::new(1 << 20, 0).unwrap();
        let early = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let late = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        memory.touch(&key(0), late);
        memory.touch(&key(0), early);
        let touches = memory.take_touches();
        assert_eq!(touches.len(), 1);
        assert_eq!(touches[0].at, late);
        assert_eq!(memory.take_touches(), Vec::new());
    }

    /// Touches put back after a failed flush are taken by the next, each at the later of its
    /// time and one recorded meanwhile.
    #[test]
    fn touches_put_back_are_flushed_next_with_the_latest_time() {
        let memory = Memory::new(1 << 20, 0).unwrap();
        let early = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let late = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        memory.touch(&key(0), early);
        memory.touch(&key(1), late);
        let failed = memory.take_touches();
        memory.touch(&key(0), late);
        memory.put_back_touches(failed);
        let mut touches = memory.take_touches();
        touches.sort_by(|a, b| a.key.key.as_str().cmp(b.key.key.as_str()));
        let times: Vec<_> = touches.iter().map(|t| t.at).collect();
        assert_eq!(times, [late, late]);
        assert_eq!(touches.len(), 2);
    }
}
