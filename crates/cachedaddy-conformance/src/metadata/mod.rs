//! The suite for any [`MetadataStore`], and the [`EvictionView`] it provides.
//!
//! Reference counts are not part of the trait, so the cases read them through what they decide:
//! a blob is in [`EvictionView::blobs_by_last_used`] while referenced, in
//! [`MetadataStore::orphans`] once at zero, and [`MetadataStore::forget_orphan`] drops it only
//! then.

#![allow(
    clippy::missing_panics_doc,
    reason = "every case is a test: it panics, naming what failed, when the store breaks the contract"
)]

mod budgets;
mod entries;
mod eviction;
mod groups;
mod state;
mod stats;

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BlobSummary, CacheKey, CacheName, Digest, Entry, EntryKey, EntrySummary, Headers,
    MetadataStore, Result, Validators, Victims,
};

use crate::support::{collect, sha256};

pub use budgets::shared_budgets_keep_their_limit;
pub use entries::{
    concurrent_inserts_insert_once, entries_listed_by_prefix, entries_put_get_replace,
    insert_never_replaces, renewal_keeps_one_reference, touches_arrive_in_batches,
};
pub use eviction::{
    blob_caches_name_who_refers, concurrent_writers_keep_counts, evict_entries_and_blobs,
    eviction_views, long_listings_stay_in_order, orphaned_size_follows_the_orphans,
    orphans_are_forgotten_in_two_steps, orphans_are_listed_oldest_first,
    shared_blob_kept_while_referenced, strays_are_adopted_as_orphans,
};
pub use groups::{concurrent_group_writers_keep_counts, group_usage_follows_the_entries};
pub use state::{schema_version_checked_on_open, state_documents};
pub use stats::{
    concurrent_stats_flushes_sum, stats_flushes_add_up, stats_pruned_by_period,
    stats_queries_filter_and_order, stats_start_is_the_first_cache_row,
};

/// A fresh, empty metadata store for one case, which a case can close and open again.
pub trait MetadataHarness: Send + Sync + Sized + 'static {
    /// Why the suite cannot run here (no database server to run it against), if it cannot; each
    /// case then passes after printing the reason.
    #[must_use]
    fn skip() -> Option<String> {
        None
    }

    /// Makes the place the store lives (a file, a database schema), empty. Dropping the harness
    /// may remove it.
    fn new() -> impl Future<Output = Self> + Send;

    /// Opens the store, creating it the first time. A case calls it again only after dropping
    /// every handle the previous call returned.
    fn open(&self) -> impl Future<Output = Result<Arc<dyn MetadataStore>>> + Send;

    /// With the store closed, records in it a schema version newer than this build's, as a later
    /// release would have written.
    fn record_newer_version(&self) -> impl Future<Output = ()> + Send;
}

async fn open<H: MetadataHarness>(harness: &H) -> Arc<dyn MetadataStore> {
    harness
        .open()
        .await
        .unwrap_or_else(|error| panic!("opening the store: {error}"))
}

/// A fixed point in time, `secs` seconds after an arbitrary origin.
fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
}

/// Long after every time a case uses.
fn later() -> SystemTime {
    at(1_000_000)
}

fn cache(name: &str) -> CacheName {
    CacheName::new(name).unwrap()
}

fn key(cache_name: &str, key: &str) -> EntryKey {
    EntryKey {
        cache: cache(cache_name),
        key: CacheKey::new(key),
    }
}

/// The blob named `n` (its digest only: metadata never sees bytes).
fn blob(n: u32) -> Digest {
    sha256(&n.to_be_bytes())
}

/// An entry for `digest`, fetched and last used at `secs`.
fn entry(digest: Digest, size: u64, secs: u64) -> Entry {
    let mut headers = Headers::new();
    headers.append("Content-Type", "application/octet-stream");
    headers.append("x-repeated", "one");
    headers.append("x-repeated", "two");
    Entry {
        digest,
        size,
        headers,
        validators: Validators {
            etag: Some(format!("\"{secs}\"")),
            last_modified: None,
        },
        fetched_at: at(secs),
        last_used: at(secs),
        group: None,
    }
}

fn used(mut entry: Entry, secs: u64) -> Entry {
    entry.last_used = at(secs);
    entry
}

async fn put(store: &dyn MetadataStore, key: &EntryKey, entry: Entry) {
    store
        .put_entry(key.clone(), entry)
        .await
        .unwrap_or_else(|error| panic!("put_entry {key:?}: {error}"));
}

async fn get(store: &dyn MetadataStore, key: &EntryKey) -> Option<Entry> {
    store.get_entry(key.clone()).await.unwrap()
}

async fn orphans(store: &dyn MetadataStore, before: SystemTime) -> BTreeSet<Digest> {
    collect(store.orphans(before))
        .await
        .unwrap()
        .into_iter()
        .map(|orphan| orphan.digest)
        .collect()
}

async fn blobs(store: &dyn MetadataStore) -> Vec<BlobSummary> {
    collect(store.blobs_by_last_used()).await.unwrap()
}

async fn blob_digests(store: &dyn MetadataStore) -> Vec<Digest> {
    blobs(store).await.into_iter().map(|b| b.digest).collect()
}

async fn entries(store: &dyn MetadataStore, cache_name: &str) -> Vec<EntrySummary> {
    collect(store.entries_by_last_used(cache(cache_name)))
        .await
        .unwrap()
}

async fn entry_keys(store: &dyn MetadataStore, cache_name: &str) -> Vec<String> {
    entries(store, cache_name)
        .await
        .into_iter()
        .map(|e| e.key.key.as_str().to_owned())
        .collect()
}

async fn cache_size(store: &dyn MetadataStore, cache_name: &str) -> u64 {
    store.cache_size(cache(cache_name)).await.unwrap()
}

/// Evicts, and returns the entries dropped, sorted.
async fn evict(
    store: &dyn MetadataStore,
    entries: &[EntryKey],
    blobs: &[Digest],
    secs: u64,
) -> Vec<EntryKey> {
    let mut dropped = store
        .evict(
            Victims {
                entries: entries.to_vec(),
                blobs: blobs.to_vec(),
            },
            at(secs),
        )
        .await
        .unwrap();
    dropped.sort();
    dropped
}

async fn orphaned_size(store: &dyn MetadataStore) -> u64 {
    store.orphaned_size().await.unwrap()
}
