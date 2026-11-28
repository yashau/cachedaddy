//! The coordination trait: one upstream fetch per key across replicas.

use std::fmt::Debug;
use std::time::SystemTime;

use crate::{BoxFuture, EntryKey, Result};

/// Leases that make concurrent misses on several replicas one upstream fetch (R26). The
/// in-process coordinator (one replica) grants every lease; the PostgreSQL one keeps a lease table.
///
/// **The core guarantees:** it coalesces within the process first, so it asks for a lease once
/// per in-flight fetch; it asks before fetching upstream, renews well before
/// [`Lease::expires_at`] while fetching, and releases when the object is committed or the fetch
/// failed.
///
/// **A plugin must:** grant at most one live lease per key; let a lease whose owner stopped
/// renewing expire and be taken over; report the owner's internal address to other replicas.
pub trait Coordinator: Send + Sync + Debug {
    /// Takes the lease for `key`, or says who holds it.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>>;

    /// Extends a held lease. `None` if it was lost (expired and taken over): the fetch carries
    /// on, but its waiters on other replicas may have moved to the new owner.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>>;

    /// Gives up a held lease. Success if it was already lost.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn release(&self, lease: Lease) -> BoxFuture<'_, Result<()>>;
}

/// What a lease covers: one entry, or one part of a huge object fetched in parts (R20).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseKey {
    /// The entry being fetched.
    pub entry: EntryKey,
    /// The part's index, counting from zero, when fetched in parts.
    pub part: Option<u64>,
}

/// A held lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// What it covers.
    pub key: LeaseKey,
    /// When it lapses unless renewed.
    pub expires_at: SystemTime,
}

/// The answer to [`Coordinator::acquire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    /// This replica holds the lease and fetches.
    Granted(Lease),
    /// Another replica holds it; stream from its internal endpoint at `owner` (`host:port`)
    /// while in flight, or from the blob store once committed.
    Held {
        /// The owner's internal address.
        owner: String,
    },
}
