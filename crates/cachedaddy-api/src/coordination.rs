//! The coordination trait: one upstream fetch per key across replicas, and blobs kept from a
//! sweep while another replica commits or reads them.

use std::fmt::Debug;
use std::time::Instant;

use crate::{BoxFuture, Digest, EntryKey, Result};

/// Leases that make concurrent misses on several replicas one upstream fetch (R26), and that
/// keep one replica's orphan sweep from deleting a blob another replica is committing or reading
/// (the docs, *Eviction*, *Across replicas*). The in-process coordinator (one replica) keeps
/// them in memory; the PostgreSQL one keeps a lease table.
///
/// **The core guarantees:** it coalesces within the process first, so it asks for a fetch's lease
/// once per in-flight fetch; it asks before fetching upstream, renews well before
/// [`Lease::expires_at`] while fetching, and releases when the object is committed or the fetch
/// failed. It holds a blob's lease ([`LeaseKey::Blob`]) from before a commit's put until its
/// entry is recorded, and from before the sweep forgets a blob until its bytes are deleted.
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

    /// Whether some replica holds a live [`LeaseKey::Read`] lease of `digest`: a long read of the
    /// blob is in progress there.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn reading(&self, digest: Digest) -> BoxFuture<'_, Result<bool>>;
}

/// What a lease covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LeaseKey {
    /// A fetch of one entry, or of one part of a huge object fetched in parts (R20).
    Fetch {
        /// The entry being fetched.
        entry: EntryKey,
        /// The part's index, counting from zero, when fetched in parts.
        part: Option<u64>,
    },
    /// A blob, exclusively: held by a commit from before its put (which may find the bytes
    /// already stored) until its entry refers to them, and by the orphan sweep from before it
    /// forgets the blob until its bytes are deleted. So a commit never refers to bytes a sweep on
    /// another replica is deleting.
    Blob(Digest),
    /// One long read of a blob, beside any others: each reader names itself with a `reader`
    /// number of its own (random, below 2^63). The sweep leaves a blob alone while any is live
    /// ([`Coordinator::reading`]).
    Read {
        /// The blob being read.
        digest: Digest,
        /// This read's own number.
        reader: u64,
    },
    /// The orphan sweep and the blob store's cleanup, which one replica runs at a time.
    Sweep,
}

impl LeaseKey {
    /// The lease of a whole entry's fetch.
    #[must_use]
    pub const fn fetch(entry: EntryKey) -> Self {
        Self::Fetch { entry, part: None }
    }
}

/// A held lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// What it covers.
    pub key: LeaseKey,
    /// The fencing token: larger for every grant of the key than for any grant before it, and the
    /// same across renewals. Renewing and releasing name the lease by it.
    pub token: u64,
    /// When it lapses unless renewed, on this process's monotonic clock: the time the coordinator
    /// said was left, from when its answer arrived. The holder's estimate for when to renew and
    /// for how long it surely still holds the lease; whether it has lapsed is decided by the
    /// coordinator's own clock. Never the wall clock, which can be stepped back (a time
    /// correction, a resumed virtual machine) and would have a holder renew too late, or believe
    /// it holds a lease that has lapsed. Coordinators take the time with
    /// `tokio::time::Instant::now()`, which tests may pause and advance.
    pub expires_at: Instant,
}

/// The answer to [`Coordinator::acquire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    /// This replica holds the lease and fetches.
    Granted(Lease),
    /// Another replica holds it; stream from its internal endpoint at `owner` while in flight,
    /// or from the blob store once committed.
    Held {
        /// The owner's internal endpoint (`http://host:port`, or `https://`) when it runs one
        /// (`[internal]`); otherwise a name for the logs.
        owner: String,
    },
}
