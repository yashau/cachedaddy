//! The eviction policy trait.

use std::fmt::Debug;
use std::time::SystemTime;

use crate::{BoxFuture, Digest, EntryKey, EvictionView, Result};

/// One rule for what to drop: the global LRU budget, a cache's maximum size, a cache's maximum
/// idle age (built in), or another policy.
///
/// **The core guarantees:** it runs every configured policy every few minutes and when a budget is
/// crossed, combines their choices into one [`crate::MetadataStore::evict`] call, applies the
/// reference counts, and deletes a blob only after the orphan grace period (default 10 min) if no
/// entry has referred to it again.
///
/// **A plugin must:** choose from the [`EvictionView`] only, reading no further than it needs;
/// delete nothing itself.
pub trait EvictionPolicy: Send + Sync + Debug {
    /// What to drop now. Empty when the policy's limit is met.
    ///
    /// # Errors
    ///
    /// The view's error.
    fn choose<'a>(
        &'a self,
        view: &'a dyn EvictionView,
        now: SystemTime,
    ) -> BoxFuture<'a, Result<Victims>>;
}

/// What a policy chose to drop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Victims {
    /// Entries to drop; their blobs lose one reference each.
    pub entries: Vec<EntryKey>,
    /// Blobs to drop, with every entry referring to them (the global budget).
    pub blobs: Vec<Digest>,
}
