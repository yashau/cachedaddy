//! The spool: a local file a fetched body is written to as it arrives, which every waiting
//! client reads from as bytes land (R24, R25), and which the blob store is filled from once the
//! body is verified.
//!
//! The file is unlinked as soon as it is created (`tempfile::tempfile_in`), so it lives exactly
//! as long as someone holds it: the fetch and each reader share one open file and read it by
//! offset (`pread`), so no reader disturbs another, and a crash leaves nothing behind.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use bytes::{Bytes, BytesMut};

use crate::reserve::Reservation;

/// The size of each read from a spool.
pub(crate) const CHUNK: u64 = 64 * 1024;

/// One spool file, and the room reserved for it on the disk, if any, which its writes take off.
#[derive(Debug, Clone)]
pub(crate) struct Spool {
    file: Arc<File>,
    room: Arc<OnceLock<Reservation>>,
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
        })
    }

    /// Keeps `room`, reserved for this spool's body, until the last holder of the spool drops
    /// it; each write takes its bytes off.
    pub(crate) fn hold(&self, room: Reservation) {
        let _ = self.room.set(room);
    }

    /// Writes `chunk` at `offset`, on the blocking pool.
    pub(crate) async fn write_at(&self, offset: u64, chunk: Bytes) -> io::Result<()> {
        let file = Arc::clone(&self.file);
        let len = chunk.len() as u64;
        blocking(move || file.write_all_at(&chunk, offset)).await?;
        if let Some(room) = self.room.get() {
            room.wrote(len);
        }
        Ok(())
    }

    /// Reads up to [`CHUNK`] bytes at `offset`, at most `limit` of them, on the blocking pool.
    pub(crate) async fn read_at(&self, offset: u64, limit: u64) -> io::Result<Bytes> {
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
    /// piece to `f` with `acc`: a body's hashes, over bytes written out of order.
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
