//! The spool: a local file a fetched body is written to as it arrives, which every waiting
//! client reads from as bytes land (R24, R25), and which the blob store is filled from once the
//! body is verified.
//!
//! The file is unlinked as soon as it is created (`tempfile::tempfile_in`), so it lives exactly
//! as long as someone holds it: the fetch and each reader share one open file and read it by
//! offset (`pread`), so no reader disturbs another, and a crash leaves nothing behind.
//!
//! Below the blob store's free-space floor a spool stops growing on the disk: what is still to
//! come goes through its [`Tail`] in memory.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use bytes::{Bytes, BytesMut};

use super::memory::{Memory, Reservation as Held};
use super::tail::Tail;
use crate::reserve::Reservation;

/// The size of each read from a spool.
pub(crate) const CHUNK: u64 = 64 * 1024;

/// One spool file, and the room reserved for it on the disk, if any, which its writes take off.
#[derive(Debug, Clone)]
pub(crate) struct Spool {
    file: Arc<File>,
    room: Arc<OnceLock<Reservation>>,
    tail: Arc<Tail>,
}

/// One reader's place in a spool, so a tail in memory keeps what it has still to read; it
/// leaves when dropped.
#[derive(Debug)]
pub(crate) struct Slot {
    spool: Spool,
    id: u64,
}

impl Slot {
    /// Reads as [`Spool::read_at`] does, recording that this reader has got to `offset`.
    pub(crate) async fn read_at(&self, offset: u64, limit: u64) -> io::Result<Bytes> {
        self.spool.tail.at(self.id, offset)?;
        self.spool.read_at(offset, limit).await
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.spool.tail.leave(self.id);
    }
}

impl Spool {
    /// A new, empty spool file in `dir`.
    ///
    /// # Errors
    ///
    /// If the file cannot be created.
    pub(crate) fn create(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(tempfile::tempfile_in(dir)?),
            room: Arc::default(),
            tail: Arc::default(),
        })
    }

    /// A new reader's place, from byte 0; `None` once bytes it would need are gone from a
    /// relayed tail, and it must be served otherwise.
    pub(crate) fn join(&self) -> Option<Slot> {
        Some(Slot {
            id: self.tail.join()?,
            spool: self.clone(),
        })
    }

    /// Stops growing the spool on the disk at `at` bytes: what follows is relayed to its
    /// readers through memory, `reserved` (the tail's room in the memory cap), and its room on
    /// the disk is given back.
    pub(crate) fn relay(&self, at: u64, reserved: Held) {
        self.tail.begin(at, None, Some(reserved));
        self.give_back_room();
    }

    /// Stops growing the spool on the disk at `at` bytes: what follows is kept whole in memory,
    /// each chunk held from `memory`, and its room on the disk is given back.
    pub(crate) fn keep(&self, at: u64, memory: Arc<Memory>) {
        self.tail.begin(at, Some(memory), None);
        self.give_back_room();
    }

    /// Whether the spool stopped growing on the disk: its body is not stored.
    pub(crate) fn in_memory(&self) -> bool {
        self.tail.from().is_some()
    }

    fn give_back_room(&self) {
        if let Some(room) = self.room.get() {
            room.wrote(u64::MAX);
        }
    }

    /// Keeps `room`, reserved for this spool's body, until the last holder of the spool drops
    /// it; each write takes its bytes off.
    pub(crate) fn hold(&self, room: Reservation) {
        let _ = self.room.set(room);
    }

    /// Whether the blob store's free-space floor applies to this spool: unless its room was
    /// reserved on a disk of its own (a body of unknown length reserves none, and is taken to
    /// share the blob store's disk, as it does unless the spool has a disk of its own, where the
    /// blob store, an object store, reports no room and so no floor).
    pub(crate) fn on_blob_disk(&self) -> bool {
        self.room.get().is_none_or(|room| !room.on_spool_disk())
    }

    /// Writes `chunk` at `offset`, on the blocking pool; to the tail in memory once the spool
    /// has one.
    pub(crate) async fn write_at(&self, offset: u64, chunk: Bytes) -> io::Result<()> {
        if self.in_memory() {
            return self.tail.push(offset, chunk).await;
        }
        let file = Arc::clone(&self.file);
        let len = chunk.len() as u64;
        blocking(move || file.write_all_at(&chunk, offset)).await?;
        if let Some(room) = self.room.get() {
            room.wrote(len);
        }
        Ok(())
    }

    /// Reads up to [`CHUNK`] bytes at `offset`, at most `limit` of them, on the blocking pool,
    /// or from the tail in memory past the bytes on the disk.
    pub(crate) async fn read_at(&self, offset: u64, limit: u64) -> io::Result<Bytes> {
        let limit = match self.tail.from() {
            Some(from) if offset >= from => return self.tail.read(offset, limit.min(CHUNK)),
            Some(from) => limit.min(from - offset),
            None => limit,
        };
        let file = Arc::clone(&self.file);
        let len = usize::try_from(limit.min(CHUNK)).unwrap_or(0);
        blocking(move || {
            let mut buffer = BytesMut::zeroed(len);
            let mut filled = 0;
            while filled < len {
                let read = file.read_at(&mut buffer[filled..], offset + filled as u64)?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the spool is shorter than written",
                    ));
                }
                filled += read;
            }
            Ok(buffer.freeze())
        })
        .await
    }

    /// Reads `from..to` in order on the blocking pool, a few chunks at a time, handing each
    /// piece to `f` with `acc`: a body's hashes, over bytes written out of order. Only bytes on
    /// the disk.
    pub(crate) async fn fold<T: Send + 'static>(
        &self,
        from: u64,
        to: u64,
        mut acc: T,
        mut f: impl FnMut(&mut T, &[u8]) + Send + 'static,
    ) -> io::Result<T> {
        let file = Arc::clone(&self.file);
        blocking(move || {
            let mut buffer = vec![0; usize::try_from(FOLD).unwrap_or(1 << 16)];
            let mut at = from;
            while at < to {
                let len = usize::try_from((to - at).min(FOLD)).unwrap_or(0);
                file.read_exact_at(&mut buffer[..len], at)?;
                f(&mut acc, &buffer[..len]);
                at += len as u64;
            }
            Ok(acc)
        })
        .await
    }
}

/// The size of each read of [`Spool::fold`].
const FOLD: u64 = 4 * CHUNK;

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::Spool;

    #[tokio::test]
    async fn readers_read_by_offset_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::create(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "unlinked at once"
        );
        spool
            .write_at(0, Bytes::from_static(b"hello "))
            .await
            .unwrap();
        spool
            .write_at(6, Bytes::from_static(b"world"))
            .await
            .unwrap();
        let other = spool.clone();
        assert_eq!(&other.read_at(6, 5).await.unwrap()[..], b"world");
        assert_eq!(&spool.read_at(0, 5).await.unwrap()[..], b"hello");
        assert!(spool.read_at(8, 10).await.is_err(), "past what was written");
    }

    #[tokio::test]
    async fn a_fold_reads_a_span_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::create(dir.path()).unwrap();
        let body: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        // Written back to front, as parts may land.
        spool
            .write_at(300_000, Bytes::copy_from_slice(&body[300_000..]))
            .await
            .unwrap();
        spool
            .write_at(0, Bytes::copy_from_slice(&body[..300_000]))
            .await
            .unwrap();
        let read = spool
            .fold(1, 599_999, Vec::new(), |all, piece| {
                all.extend_from_slice(piece);
            })
            .await
            .unwrap();
        assert_eq!(read, body[1..599_999]);
        assert!(
            spool.fold(0, 600_001, (), |(), _| {}).await.is_err(),
            "past what was written"
        );
    }
}
