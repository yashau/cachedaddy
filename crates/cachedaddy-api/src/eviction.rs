//! The eviction policy trait.

use std::fmt::Debug;
use std::time::SystemTime;

use crate::{BoxFuture, Digest, EntryKey, EvictionView, Result};

/// One rule for what to drop: the global LRU budget, a cache's maximum size, a cache's maximum
/// idle age (built in), or another policy.
///
/// **The core guarantees:** it runs every configured policy every few minutes and when a commit
/// pushes a budget over, in order, applying each one's choice with one
/// [`crate::MetadataStore::evict`] call before the next policy reads the view (so a later policy
/// sees what an earlier one freed); it leaves out any victim a fetch or a client is using at the
/// time; it calls a policy again at once until it chooses nothing, or nothing it chose could go
/// (so a policy learns its limit is met, and one with more than [`Victims::MAX`] to drop gets
/// to drop it); and it deletes a blob only after the orphan grace period (default 10 min) if no
/// entry has referred to it again.
///
/// **A plugin must:** choose from the [`EvictionView`] only, reading no further than it needs,
/// and at most [`Victims::MAX`] victims per call; delete nothing itself. It may keep state
/// between calls (a size limit's hysteresis).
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

impl Victims {
    /// The most victims one call chooses, so one eviction is one bounded transaction. A policy
    /// with more to drop returns this many and is called again.
    pub const MAX: usize = 4096;

    /// Whether nothing was chosen.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.blobs.is_empty()
    }

    /// How many victims were chosen.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len() + self.blobs.len()
    }
}
