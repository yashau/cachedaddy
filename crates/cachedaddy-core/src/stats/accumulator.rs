//! The counts since the last flush, in memory: what a request, an upstream body and the evictor
//! add to on their paths (atomics only), with the bound on the groups and clients it keeps per
//! cache and the memory that takes.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock, Weak};

use cachedaddy_api::{Dimension, StatsCounts};

use super::Stats;
use crate::hashing::ConfigMap;
use crate::net::AddrPrefix;
use crate::settings;

/// The group the groups past `[stats] max_groups` count under, in a bucket, and those whose names
/// are longer than [`MAX_GROUP_NAME`].
pub const OTHER_GROUP: &str = "~other";

/// The longest group name counted under its own name, in bytes: longer than any package, image,
/// module or crate name the protocols make (npm's 214, an OCI repository's 255 with its
/// registry), so only made-up names count as [`OTHER_GROUP`]. With `max_groups` it bounds the
/// accumulator's memory ([`memory_bound`]).
pub const MAX_GROUP_NAME: usize = 512;

/// What one row of the accumulator can take, at most, in bytes: its name (at most
/// [`MAX_GROUP_NAME`]), the map's slot (a `String` and twelve `AtomicU64`s, 120 bytes, at the
/// hash map's 7/8 load and its control byte), the allocator's rounding of the name, and the copy
/// a flush takes (cache and row names, a [`Dimension`], the counts) and the API's live peek holds.
const ROW_BOUND: u64 = 2048;

/// The most memory the stats accumulator holds (R28), counted against the memory cap: per cache,
/// its totals, at most `max_groups` groups and one row per named client, each at most
/// [`ROW_BOUND`] bytes. With the defaults (1000 groups) that is about 2 MiB a cache; a reload
/// that adds caches is not counted again until a restart.
#[must_use]
pub fn memory_bound(settings: &settings::Stats, caches: usize) -> u64 {
    let rows = 1 + settings.max_groups as u64 + settings.clients.len() as u64;
    caches as u64 * rows * ROW_BOUND
}

/// The index of each count in [`StatsCounts::counts`].
mod slot {
    pub(super) const REQUESTS: usize = 0;
    pub(super) const HITS: usize = 1;
    pub(super) const MISSES: usize = 2;
    pub(super) const REVALIDATED: usize = 3;
    pub(super) const STALE: usize = 4;
    pub(super) const COALESCED: usize = 5;
    pub(super) const NEGATIVE: usize = 6;
    pub(super) const ERRORS: usize = 7;
    pub(super) const BYTES_SERVED: usize = 8;
    pub(super) const UPSTREAM_BYTES: usize = 9;
    pub(super) const UPSTREAM_ERRORS: usize = 10;
    pub(super) const EVICTIONS: usize = 11;
}

/// One row's counts in memory.
#[derive(Debug, Default)]
struct Counters([AtomicU64; 12]);

impl Counters {
    fn add(&self, slot: usize, n: u64) {
        if n > 0 {
            self.0[slot].fetch_add(n, Ordering::Relaxed);
        }
    }

    /// The counts, reset to zero.
    fn take(&self) -> StatsCounts {
        StatsCounts::from_counts(
            std::array::from_fn(|i| self.0[i].swap(0, Ordering::Relaxed)),
            None,
        )
    }

    /// The counts, left as they are.
    fn peek(&self) -> StatsCounts {
        StatsCounts::from_counts(
            std::array::from_fn(|i| self.0[i].load(Ordering::Relaxed)),
            None,
        )
    }

    fn put_back(&self, counts: &StatsCounts) {
        for (slot, n) in counts.counts().into_iter().enumerate() {
            self.add(slot, n);
        }
    }
}

/// One cache's counters: its totals, its groups and its named clients seen this bucket.
#[derive(Debug, Default)]
struct CacheCounters {
    total: Counters,
    /// Grown by clients (a protocol's group names, up to `max_groups`): the standard library's
    /// flooding-resistant hashing.
    groups: HashMap<String, Counters>,
    /// Fixed by the configuration (`[stats] clients`' names): foldhash.
    clients: ConfigMap<String, Counters>,
}

impl CacheCounters {
    /// A group's counters, made if absent: past `max_groups` this bucket, or for a name longer
    /// than [`MAX_GROUP_NAME`], those of [`OTHER_GROUP`].
    fn group(&mut self, group: &str, max_groups: usize) -> &Counters {
        let name = if self.groups.contains_key(group)
            || (self.groups.len() < max_groups && group.len() <= MAX_GROUP_NAME)
        {
            group
        } else {
            OTHER_GROUP
        };
        self.groups.entry(name.to_owned()).or_default()
    }
}

/// What the accumulator needs of the configuration.
#[derive(Debug)]
pub(super) struct Shape {
    /// Named prefixes, longest first, so the first that contains a client is its name.
    clients: Vec<(String, AddrPrefix)>,
    max_groups: usize,
}

impl Shape {
    pub(super) fn of(settings: &settings::Stats) -> Self {
        let mut clients: Vec<(String, AddrPrefix)> = settings
            .clients
            .iter()
            .flat_map(|(name, prefixes)| prefixes.iter().map(|p| (name.clone(), *p)))
            .collect();
        clients.sort_by_key(|(_, prefix)| std::cmp::Reverse(prefix.len));
        Self {
            clients,
            max_groups: settings.max_groups,
        }
    }

    fn client(&self, address: IpAddr) -> Option<&str> {
        self.clients
            .iter()
            .find(|(_, prefix)| prefix.contains(address))
            .map(|(name, _)| name.as_str())
    }
}

/// The counts since the last flush, in memory: what the request path adds to.
#[derive(Debug, Default)]
pub(crate) struct Accumulator {
    /// Fixed by the configuration (cache names): foldhash.
    caches: RwLock<ConfigMap<String, CacheCounters>>,
    pub(super) shape: OnceLock<Shape>,
    /// The history flushing these counts, for the admin listener (weak: the history holds the
    /// accumulator).
    pub(super) stats: OnceLock<Weak<Stats>>,
}

/// One finished request, as the router saw it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Finished<'a> {
    pub(crate) cache: &'a str,
    pub(crate) group: Option<&'a str>,
    pub(crate) client: IpAddr,
    /// The access line's `result`.
    pub(crate) result: &'a str,
    pub(crate) status: Option<u16>,
    pub(crate) bytes: u64,
}

impl Accumulator {
    /// The history flushing these counts, if one was started and is still running.
    pub(crate) fn history(&self) -> Option<Arc<Stats>> {
        self.stats.get().and_then(Weak::upgrade)
    }

    /// Adds a finished request to its cache, its group and its named client.
    pub(crate) fn request(&self, request: &Finished<'_>) {
        let outcome = match request.result {
            "hit" => Some(slot::HITS),
            "miss" => Some(slot::MISSES),
            "revalidated" => Some(slot::REVALIDATED),
            "stale" => Some(slot::STALE),
            "coalesced" => Some(slot::COALESCED),
            "negative" => Some(slot::NEGATIVE),
            _ => None,
        };
        let error = request.status.is_some_and(|status| status >= 500);
        let add = |counters: &Counters| {
            counters.add(slot::REQUESTS, 1);
            if let Some(outcome) = outcome {
                counters.add(outcome, 1);
            }
            counters.add(slot::ERRORS, u64::from(error));
            counters.add(slot::BYTES_SERVED, request.bytes);
        };
        let shape = self.shape.get();
        let client = shape.and_then(|shape| shape.client(request.client));
        let max_groups = self.max_groups();
        {
            let caches = self.read();
            if let Some(cache) = caches.get(request.cache) {
                let group = request.group.map(|g| cache.groups.get(g));
                let named = client.map(|c| cache.clients.get(c));
                // Every row this request adds to exists: the common case, under the read lock.
                if !matches!(group, Some(None)) && !matches!(named, Some(None)) {
                    add(&cache.total);
                    if let Some(Some(group)) = group {
                        add(group);
                    }
                    if let Some(Some(named)) = named {
                        add(named);
                    }
                    return;
                }
            }
        }
        let mut caches = self.write();
        let cache = caches.entry(request.cache.to_owned()).or_default();
        add(&cache.total);
        if let Some(group) = request.group {
            add(cache.group(group, max_groups));
        }
        if let Some(client) = client {
            add(cache.clients.entry(client.to_owned()).or_default());
        }
    }

    /// Adds an upstream body's bytes, and whether its call failed, to a cache and to the group
    /// of the request whose fetch it is (a coalesced fetch's: the first request's, whose key the
    /// others share, and so its group).
    pub(crate) fn upstream(&self, cache: &str, group: Option<&str>, bytes: u64, failed: bool) {
        let add = |counters: &Counters| {
            counters.add(slot::UPSTREAM_BYTES, bytes);
            counters.add(slot::UPSTREAM_ERRORS, u64::from(failed));
        };
        let Some(group) = group else {
            self.total(cache, add);
            return;
        };
        {
            let caches = self.read();
            if let Some(counters) = caches.get(cache)
                && let Some(grouped) = counters.groups.get(group)
            {
                add(&counters.total);
                add(grouped);
                return;
            }
        }
        let max_groups = self.max_groups();
        let mut caches = self.write();
        let counters = caches.entry(cache.to_owned()).or_default();
        add(&counters.total);
        add(counters.group(group, max_groups));
    }

    /// `[stats] max_groups`, or its default before a history is started.
    fn max_groups(&self) -> usize {
        self.shape
            .get()
            .map_or(settings::Stats::default().max_groups, |s| s.max_groups)
    }

    /// Adds evicted entries to a cache.
    pub(crate) fn evicted(&self, cache: &str, entries: u64) {
        self.total(cache, |counters| counters.add(slot::EVICTIONS, entries));
    }

    fn total(&self, cache: &str, add: impl Fn(&Counters)) {
        if let Some(counters) = self.read().get(cache) {
            add(&counters.total);
            return;
        }
        add(&self.write().entry(cache.to_owned()).or_default().total);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, ConfigMap<String, CacheCounters>> {
        self.caches.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, ConfigMap<String, CacheCounters>> {
        self.caches.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every non-zero row, reset to zero. With `new_bucket`, the groups and clients seen are
    /// forgotten too, so each bucket has its own `max_groups`.
    pub(super) fn take(&self, new_bucket: bool) -> Vec<(String, Dimension, StatsCounts)> {
        let mut caches = self.write();
        let rows = rows(&caches, Counters::take);
        if new_bucket {
            for cache in caches.values_mut() {
                cache.groups.clear();
                cache.clients.clear();
            }
        }
        rows
    }

    /// A cache's totals so far, for tests.
    #[cfg(test)]
    pub(crate) fn totals(&self, cache: &str) -> StatsCounts {
        self.read()
            .get(cache)
            .map_or_else(StatsCounts::default, |c| c.total.peek())
    }

    /// Every non-zero row, left as it is.
    pub(super) fn peek(&self) -> Vec<(String, Dimension, StatsCounts)> {
        rows(&self.read(), Counters::peek)
    }

    /// Adds rows a failed flush took back in.
    pub(super) fn put_back(&self, rows: &[(String, Dimension, StatsCounts)]) {
        let mut caches = self.write();
        for (cache, dimension, counts) in rows {
            let cache = caches.entry(cache.clone()).or_default();
            let counters = match dimension {
                Dimension::Cache => &cache.total,
                Dimension::Group(name) => cache.group(name, usize::MAX),
                Dimension::Client(name) => cache.clients.entry(name.clone()).or_default(),
            };
            counters.put_back(counts);
        }
    }
}

fn rows(
    caches: &ConfigMap<String, CacheCounters>,
    read: impl Fn(&Counters) -> StatsCounts,
) -> Vec<(String, Dimension, StatsCounts)> {
    let mut rows = Vec::new();
    for (name, cache) in caches {
        let mut push = |dimension: Dimension, counters: &Counters| {
            let counts = read(counters);
            if !counts.is_empty() {
                rows.push((name.clone(), dimension, counts));
            }
        };
        push(Dimension::Cache, &cache.total);
        for (group, counters) in &cache.groups {
            push(Dimension::Group(group.clone()), counters);
        }
        for (client, counters) in &cache.clients {
            push(Dimension::Client(client.clone()), counters);
        }
    }
    rows
}
