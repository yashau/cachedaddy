//! The blob store trait: content-addressed object storage.

use std::fmt::Debug;
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use crate::{BoxFuture, BoxStream, ByteStream, Digest, Result};

/// Where object bytes live (a filesystem, an S3-compatible bucket), each stored once under its
/// SHA-256 at [`Digest::object_key`] (R30).
///
/// **The core guarantees:** it calls [`BlobStore::put`] only after hashing the bytes, with the
/// verified digest and the exact size and bytes; it never reads an object it has not committed;
/// it calls [`BlobStore::list`] only for startup reconciliation.
///
/// **A plugin must:** make `put` idempotent (same digest, same bytes, so concurrent puts are safe
/// without conditional writes); check the body against its size; never make a partial object
/// visible, during a put or after one fails or is cancelled; serve byte ranges; be durable once
/// `put` returns; be safe for concurrent callers. `cachedaddy-conformance` checks each. It need
/// not hash the body, and should not: the digest is verified once, by the core, as the bytes
/// arrive (a backend that checks it for free, as S3 does a payload hash it is signed with, may
/// refuse a mismatch with [`crate::Error::Invalid`]).
pub trait BlobStore: Send + Sync + Debug {
    /// Stores `size` bytes from `body` under `digest`. A no-op success if the object already
    /// exists. The object appears whole, once its bytes are verified, or not at all.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Invalid`] if the body is not `size` bytes (or, where the backend checks
    /// it, does not hash to `digest`); the body's error if it fails; otherwise the backend's error. After an error, or if the
    /// future is dropped before it completes, nothing is stored under `digest`.
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>>;

    /// Streams the object, or the part of it in `range`. A range starting at the object's end is
    /// empty.
    ///
    /// # Errors
    ///
    /// [`crate::Error::NotFound`] if it does not exist; [`crate::Error::Invalid`] if the range
    /// starts past its end or ends before it starts.
    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>>;

    /// The object as a local file, opened for reading, if the store keeps objects as files on
    /// this machine; `None` (the default) if it does not, and the core reads with
    /// [`BlobStore::get`] instead. The core serves a file without copying it through memory
    /// where it can (`sendfile`), and reads it in large steps otherwise. The file must be the
    /// whole object and must never change while open (a store replaces an object only by
    /// rename and removes it only by unlinking, so an open file stays whole).
    ///
    /// # Errors
    ///
    /// [`crate::Error::NotFound`] if the object does not exist; otherwise the backend's error.
    fn open_local(&self, digest: Digest) -> BoxFuture<'_, Result<Option<LocalBlob>>> {
        let _ = digest;
        Box::pin(std::future::ready(Ok(None)))
    }

    /// The object's size, or `None` if it does not exist.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>>;

    /// Removes the object. Success if it does not exist.
    ///
    /// # Errors
    ///
    /// The backend's error.
    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>>;

    /// Every stored digest whose lowercase hex starts with `prefix` (empty for all), in any
    /// order. For startup reconciliation only; a backend error ends the stream with an error
    /// item, as does a prefix that is not up to 64 lowercase hex digits
    /// ([`crate::Error::Invalid`]).
    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>>;

    /// Whether the store answers, for `/readyz`: a cheap request that needs the store reachable
    /// and the credentials accepted, and changes nothing. The core bounds it with a timeout.
    /// The default answers at once.
    ///
    /// # Errors
    ///
    /// Why the store cannot serve now.
    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// The memory the store keeps for itself (upload buffers), in bytes, which the core counts
    /// against the memory cap (R28). The default is none.
    fn memory(&self) -> u64 {
        0
    }

    /// Removes what puts interrupted by a crash left behind and that no running put can still
    /// be using, by the store's own rule (S3: incomplete multipart uploads older than
    /// `abort_uploads_after`), and says how many it removed. The core calls it now and then,
    /// from one replica at a time. The default removes nothing (the filesystem store cleans its
    /// temporary files when it opens).
    ///
    /// # Errors
    ///
    /// The backend's error; what was removed before it stays removed.
    fn clean(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(std::future::ready(Ok(0)))
    }

    /// How much room the store has, for the evictor: below `[eviction] free_space_low` it
    /// deletes orphaned blobs before their grace is out. `None` for a store that cannot tell (an
    /// S3 bucket, the default); `[eviction] capacity` stands in for it there.
    ///
    /// # Errors
    ///
    /// The backend's error; the evictor then sweeps as if there were room.
    fn space(&self) -> BoxFuture<'_, Result<Option<Space>>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    /// Whether a read already open keeps its bytes when the object is deleted under it, as an
    /// open file outlives its unlink. With a metadata store one process holds at a time
    /// ([`crate::MetadataStore::exclusive`]), nothing outside the process can then be reading
    /// an orphan, so the evictor, short of room, deletes orphans of any age that nothing in the
    /// process uses, instead of keeping those younger than `[eviction] orphan_grace_min`. The
    /// default is no.
    fn open_reads_outlive_delete(&self) -> bool {
        false
    }

    /// Whether a delete now could not cut a read in any process: this one, or another sharing
    /// the store (a replica, or the old process of a handover), whatever the metadata store.
    /// Yes means every process reading it keeps the bytes of a read already open when any of
    /// them deletes the object, and a read not yet open finds the object gone (the core then
    /// fetches it again). The evictor, short of room, then deletes orphans of any age that
    /// nothing in this process uses, instead of keeping those younger than
    /// `[eviction] orphan_grace_min`. A process sharing the store that has given no sign of
    /// itself for `silent` is taken to be gone. The sweep asks after it lists the orphans it
    /// would delete early, so a process that started reading before the listing counts. The
    /// default is no.
    ///
    /// # Errors
    ///
    /// The backend's error; the sweep then keeps the orphans younger than the floor.
    fn every_read_outlives_delete(&self, silent: Duration) -> BoxFuture<'_, Result<bool>> {
        let _ = silent;
        Box::pin(std::future::ready(Ok(false)))
    }
}

/// A blob store's room ([`BlobStore::space`]): for a filesystem, the filesystem holding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Its whole size, in bytes.
    pub total: u64,
    /// What the store can still write, in bytes.
    pub available: u64,
    /// The filesystem's device id (`st_dev`), so the core can tell whether its spool is on the
    /// same disk; `None` if it has none.
    pub device: Option<u64>,
}

/// An object as an open local file ([`BlobStore::open_local`]).
#[derive(Debug)]
pub struct LocalBlob {
    /// The file, open for reading. Shared: a store may keep it open for the next reader.
    pub file: Arc<File>,
    /// Its size in bytes, which is the object's.
    pub size: u64,
}

/// A byte range of an object: from `start` to `end` (exclusive), or to the object's end.
///
/// The core turns a client's `Range` header (including suffix ranges) into this form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// The first byte's offset.
    pub start: u64,
    /// One past the last byte, or `None` for the rest of the object. Clamped to the object's
    /// size.
    pub end: Option<u64>,
}

impl ByteRange {
    /// The whole object.
    pub const FULL: Self = Self {
        start: 0,
        end: None,
    };
}
