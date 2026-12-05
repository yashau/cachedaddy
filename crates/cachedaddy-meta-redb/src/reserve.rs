//! Room kept on the disk for the store's commits, so that a full disk refuses a write cleanly
//! instead of failing redb for good.
//!
//! redb latches any failed write to its file: every later transaction fails until the database
//! is closed and opened again (`src/handle.rs` does that). On a filesystem that writes in place
//! (ext4, XFS), a write fails for space only where the file has no blocks yet. So the file's
//! blocks are allocated (`fallocate`, keeping its length) up to its length plus a slack
//! ([`slack`]): when redb grows the file, and topped up before each commit ([`Reserve::room`]).
//! redb's commits then write into blocks the file already has.
//!
//! When the disk has no room to top the slack up, the store keeps serving: a commit that only
//! frees space or keeps eviction's order ([`Class::Upkeep`]: touches, evictions, forgetting
//! orphans, pruning stats) still runs, into the slack left, so eviction can free the disk; a
//! commit that records something new ([`Class::Adds`]: an entry, stats, state) runs while at least
//! half the slack is left, and is refused after that, at once, with "no space left on device":
//! it changed nothing, and redb is untouched. Reads go on throughout.
//!
//! A filesystem that allocates on every write (copy-on-write: btrfs, ZFS), or that has no
//! `fallocate`, gets no reserve: there a full disk fails redb, and the store is opened again.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use redb::{BackendError, StorageBackend};

/// The least slack: room for a few large commits.
pub(crate) const MIN_SLACK: u64 = 16 << 20;

/// The most slack.
const MAX_SLACK: u64 = 256 << 20;

/// The slack kept past the end of a file of `len` bytes: an eighth of it, between `min` and
/// 256 MiB.
pub(crate) fn slack(len: u64, min: u64) -> u64 {
    (len / 8).clamp(min, MAX_SLACK.max(min))
}

/// What a commit does, which decides whether it may use the last of the slack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Records something new: refused once less than half the slack is left and the disk has no
    /// room for more.
    Adds,
    /// Frees space, or keeps eviction's order: runs into whatever slack is left.
    Upkeep,
}

/// Allocates blocks of the store's file without changing its length.
pub(crate) trait Allocate: Send + Sync {
    /// Allocates `[offset, offset + len)`.
    ///
    /// # Errors
    ///
    /// The filesystem's: no space left, or [`io::ErrorKind::Unsupported`].
    fn allocate(&self, offset: u64, len: u64) -> io::Result<()>;
}

impl Allocate for File {
    #[cfg(target_os = "linux")]
    fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
        rustix::fs::fallocate(self, rustix::fs::FallocateFlags::KEEP_SIZE, offset, len)
            .map_err(io::Error::from)
    }

    #[cfg(not(target_os = "linux"))]
    fn allocate(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The file's length as redb last set it, and how far its blocks are allocated.
pub(crate) struct Reserve {
    file: Box<dyn Allocate>,
    min_slack: u64,
    len: AtomicU64,
    /// `[0, reserved)` is allocated (as far as this process knows: nothing, at first).
    reserved: AtomicU64,
    /// The filesystem cannot allocate ahead: no reserve, every commit runs.
    off: AtomicBool,
}

impl fmt::Debug for Reserve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reserve")
            .field("len", &self.len.load(Ordering::Relaxed))
            .field("reserved", &self.reserved.load(Ordering::Relaxed))
            .field("off", &self.off.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Reserve {
    pub(crate) fn new(file: Box<dyn Allocate>, min_slack: u64) -> Self {
        Self {
            file,
            min_slack,
            len: AtomicU64::new(0),
            reserved: AtomicU64::new(0),
            off: AtomicBool::new(false),
        }
    }

    /// Tops the slack up if it has run down by a quarter, and says whether a commit of `class`
    /// may run. Called by the one writer, before each commit.
    pub(crate) fn room(&self, class: Class) -> bool {
        if self.off.load(Ordering::Relaxed) {
            return true;
        }
        let len = self.len.load(Ordering::Acquire);
        let slack = slack(len, self.min_slack);
        let want = len.saturating_add(slack);
        let mut reserved = self.reserved.load(Ordering::Acquire);
        if reserved.saturating_add(slack / 4) < want {
            match self.file.allocate(reserved, want - reserved) {
                Ok(()) => {
                    self.reserved.store(want, Ordering::Release);
                    reserved = want;
                }
                Err(error) if no_space(&error) => {}
                Err(error) => {
                    // Not a full disk: allocating ahead is not possible here, so redb's own
                    // writes are left to meet whatever comes.
                    tracing::debug!(%error, "the metadata store cannot reserve room on its disk; it runs without");
                    self.off.store(true, Ordering::Relaxed);
                    return true;
                }
            }
        }
        class == Class::Upkeep || reserved.saturating_sub(len) >= slack / 2
    }

    fn resized(&self, len: u64) {
        let was = self.len.swap(len, Ordering::AcqRel);
        if len < was {
            // Shrinking frees the blocks past the new end, the allocated ones too.
            self.reserved.fetch_min(len, Ordering::AcqRel);
            return;
        }
        // Growing keeps them, and leaves a hole past them that redb's next writes would allocate
        // in: it is allocated now, with the slack past the new end, if the disk has room; the
        // hole alone if it has room for that; and if not, the next commit's top-up tries again.
        let reserved = self.reserved.load(Ordering::Acquire);
        if len <= reserved || self.off.load(Ordering::Relaxed) {
            return;
        }
        for end in [len.saturating_add(slack(len, self.min_slack)), len] {
            if self.file.allocate(reserved, end - reserved).is_ok() {
                self.reserved.fetch_max(end, Ordering::AcqRel);
                return;
            }
        }
    }
}

/// Whether `error` says the disk (or the user's quota) is full.
pub(crate) fn no_space(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// A storage backend that tells its [`Reserve`] the file's length as redb sets it.
#[derive(Debug)]
pub(crate) struct Reserved<B> {
    inner: B,
    reserve: Arc<Reserve>,
}

impl<B> Reserved<B> {
    pub(crate) fn new(inner: B, reserve: Arc<Reserve>) -> Self {
        Self { inner, reserve }
    }
}

impl<B: StorageBackend> StorageBackend for Reserved<B> {
    fn len(&self) -> Result<u64, BackendError> {
        let len = self.inner.len()?;
        self.reserve.len.store(len, Ordering::Release);
        Ok(len)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.inner.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.inner.set_len(len)?;
        self.reserve.resized(len);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.inner.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.inner.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.inner.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.inner.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.query_lock_range(start, end)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::{Allocate, Class, Reserve, slack};

    /// A disk with `free` bytes, recording each allocation asked of it.
    struct Disk {
        free: Mutex<u64>,
        asked: Mutex<Vec<(u64, u64)>>,
        unsupported: bool,
    }

    impl Allocate for Disk {
        fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
            self.asked.lock().unwrap().push((offset, len));
            if self.unsupported {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let mut free = self.free.lock().unwrap();
            if len > *free {
                return Err(io::ErrorKind::StorageFull.into());
            }
            *free -= len;
            Ok(())
        }
    }

    impl Allocate for Arc<Disk> {
        fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
            Disk::allocate(self, offset, len)
        }
    }

    fn reserve(free: u64, unsupported: bool) -> (Reserve, Arc<Disk>) {
        let disk = Arc::new(Disk {
            free: Mutex::new(free),
            asked: Mutex::new(Vec::new()),
            unsupported,
        });
        (Reserve::new(Box::new(Arc::clone(&disk)), 1000), disk)
    }

    #[test]
    fn the_slack_is_an_eighth_of_the_file_within_bounds() {
        assert_eq!(slack(0, 1000), 1000);
        assert_eq!(slack(80_000, 1000), 10_000);
        assert_eq!(slack(1 << 40, 1000), 256 << 20);
        assert_eq!(slack(0, 512 << 20), 512 << 20);
    }

    /// What the file grows by and the slack past it, as it grows; the slack, topped up once a
    /// quarter of it is used.
    #[test]
    fn tops_the_slack_up_from_where_it_was_allocated() {
        let (reserve, disk) = reserve(1 << 20, false);
        reserve.resized(4000);
        assert!(reserve.room(Class::Adds));
        reserve.resized(4200);
        assert!(reserve.room(Class::Adds));
        reserve.resized(4300);
        assert!(reserve.room(Class::Adds));
        assert_eq!(*disk.asked.lock().unwrap(), [(0, 5000), (5000, 300)]);
    }

    /// With the disk full, additions run on half the slack and are refused after; upkeep runs
    /// on whatever is left; room again, additions run again.
    #[test]
    fn a_full_disk_refuses_additions_once_half_the_slack_is_gone() {
        let (reserve, disk) = reserve(5000, false);
        reserve.resized(4000);
        assert!(reserve.room(Class::Adds));
        reserve.resized(4400);
        assert!(reserve.room(Class::Adds), "600 of 1000 left");
        reserve.resized(4600);
        assert!(!reserve.room(Class::Adds), "400 of 1000 left");
        assert!(reserve.room(Class::Upkeep));
        *disk.free.lock().unwrap() = 1 << 20;
        assert!(reserve.room(Class::Adds));
        reserve.resized(100);
        assert!(
            reserve.room(Class::Adds),
            "a smaller file is within its slack"
        );
    }

    /// A filesystem that cannot allocate ahead: no reserve, and no more asking.
    #[test]
    fn without_fallocate_every_commit_runs() {
        let (reserve, disk) = reserve(0, true);
        reserve.resized(4000);
        assert!(reserve.room(Class::Adds));
        reserve.resized(8000);
        assert!(reserve.room(Class::Adds));
        assert_eq!(disk.asked.lock().unwrap().len(), 3);
    }
}
