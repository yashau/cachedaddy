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
/// renewing expire and be taken over; give every grant of a key a fencing token larger than any
/// earlier grant's, kept by renewals, and renew or release only the lease whose token it is
/// handed, so a lease that was lost and taken over can neither be renewed nor released by its old
/// holder; decide expiry by one clock for every replica (a shared backend's, not each replica's);
/// report the owner's internal address to other replicas.
pub trait Coordinator: Send + Sync + Debug {
    /// Takes the lease for `key`, or says who holds it.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>>;

    /// Extends a held lease: the answer has the same key and token and a later
    /// [`Lease::expires_at`]. `None` if it was lost (expired and taken over, so the key's lease has
    /// another token): the fetch carries on, but its waiters on other replicas may have moved to
    /// the new owner.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>>;

    /// Gives up a held lease, the one with this key and token: a lease taken over since (another
    /// token) is left alone. Success if it was already lost or released.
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
    /// The fencing token: larger for every grant of the key than for any grant before it, and the
    /// same across renewals. Renewing and releasing name the lease by it.
    pub token: u64,
    /// When it lapses unless renewed, on this replica's clock: the holder's estimate for when to
    /// renew. Whether it has lapsed is decided by the coordinator's own clock.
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
