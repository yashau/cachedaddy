//! The store on a disk that fills: with room kept for commits it refuses additions cleanly and
//! stays in service; where a write fails all the same, it goes out of service while the disk is
//! full and is back without a restart once it has room. Nothing of a refused write is in it.

use std::fs::OpenOptions;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cachedaddy_api::{
    ByteSize, CacheKey, CacheName, Digest, Entry, EntryKey, Error, EvictionView as _, Headers,
    MetadataStore as _, Touch, Validators, Victims,
};
use redb::backends::FileBackend;
use redb::{BackendError, Database, StorageBackend};

use crate::handle::Opened;
use crate::reserve::{Allocate, Reserve, Reserved};
use crate::{RedbMetadataStore, open_error, prepare};

/// A disk that writes in place (as ext4 and XFS do), so only allocating fails when it is full:
/// the file's blocks are allocated up to `allocated` (what was written or reserved), and while
/// `full` a write past that, or a reservation, fails with no space left. While `broken`, every
/// write, resize and sync fails so (a copy-on-write filesystem that is full, or a failing disk).
#[derive(Debug, Default)]
struct Space {
    full: AtomicBool,
    broken: AtomicBool,
    allocated: AtomicU64,
}

fn no_space() -> io::Error {
    io::Error::from(io::ErrorKind::StorageFull)
}

impl Space {
    fn allocate_to(&self, end: u64) -> io::Result<()> {
        if end > self.allocated.load(Ordering::SeqCst) {
            if self.full.load(Ordering::SeqCst) {
                return Err(no_space());
            }
            self.allocated.fetch_max(end, Ordering::SeqCst);
        }
        Ok(())
    }

    fn working(&self) -> Result<(), BackendError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(BackendError::Io(no_space()));
        }
        Ok(())
    }
}

/// The reserve's side of the disk: `fallocate`.
struct Allocator(Arc<Space>);

impl Allocate for Allocator {
    fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
        self.0.allocate_to(offset + len)
    }
}

/// The file on that disk.
#[derive(Debug)]
struct Disk {
    file: FileBackend,
    space: Arc<Space>,
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.space.working()?;
        // Growing leaves a hole past what is allocated; shrinking frees the blocks past the end.
        if len < self.file.len()? {
            self.space.allocated.fetch_min(len, Ordering::SeqCst);
        }
        self.file.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.space.working()?;
        self.file.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.space.working()?;
        self.space
            .allocate_to(offset + data.len() as u64)
            .map_err(BackendError::Io)?;
        self.file.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.file.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.file.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.file.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.file.query_lock_range(start, end)
    }
}

/// The least slack kept in these tests: small, so a few entries use it up.
const SLACK: u64 = 64 << 10;

/// Opens (creating if absent, repairing if a write failed) the store at `path` on `space`.
fn open_on(path: &Path, space: &Arc<Space>) -> cachedaddy_api::Result<Opened> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let reserve = Arc::new(Reserve::new(Box::new(Allocator(Arc::clone(space))), SLACK));
    let disk = Disk {
        file: FileBackend::new(file),
        space: Arc::clone(space),
    };
    let db = Database::builder()
        .set_cache_size(1 << 20)
        .create_with_backend(Reserved::new(disk, Arc::clone(&reserve)))
        .map_err(|error| open_error(path, error))?;
    prepare(&db, path)?;
    Ok(Opened { db, reserve })
}

fn store(path: PathBuf, space: &Arc<Space>) -> RedbMetadataStore {
    let db = open_on(&path, space).unwrap();
    let (again, space) = (path.clone(), Arc::clone(space));
    RedbMetadataStore::with(db, path, 1 << 20, Box::new(move || open_on(&again, &space))).unwrap()
}

fn cache() -> CacheName {
    CacheName::new("files").unwrap()
}

fn key(name: &str) -> EntryKey {
    EntryKey {
        cache: cache(),
        key: CacheKey::new(name),
    }
}

fn entry(n: u8, size: u64) -> Entry {
    Entry {
        digest: Digest::from_bytes([n; 32]),
        size,
        headers: Headers::new(),
        validators: Validators::default(),
        fetched_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        last_used: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        group: None,
    }
}

/// An entry with 4 KiB of headers, so a few use up the slack.
fn big(n: u32) -> Entry {
    let mut headers = Headers::new();
    headers.append("x-pad", "x".repeat(4096));
    let mut digest = [0; 32];
    digest[..4].copy_from_slice(&n.to_be_bytes());
    Entry {
        digest: Digest::from_bytes(digest),
        size: 1,
        headers,
        ..entry(0, 1)
    }
}

/// What the store holds: which of the keys it has, and its sizes.
async fn holds(store: &RedbMetadataStore) -> (Vec<&'static str>, u64, u64) {
    let mut found = Vec::new();
    for name in ["a", "b", "c", "d"] {
        if store.get_entry(key(name)).await.unwrap().is_some() {
            found.push(name);
        }
    }
    (
        found,
        store.total_size().await.unwrap(),
        store.cache_size(cache()).await.unwrap(),
    )
}

/// Whether `error` is the clean refusal: no space left, as an I/O error the core knows.
fn refused(error: &Error) -> bool {
    matches!(error, Error::Io(io) if io.kind() == io::ErrorKind::StorageFull)
}

/// The disk fills: additions go on into the room kept for commits until half of it is used,
/// then each is refused at once with no space left, changing nothing. The store stays in service
/// throughout, with redb never failed: lookups, touches and evictions go on, and once the disk
/// has room additions run again, with no reopening and nothing of the refused ones in the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_disk_refuses_additions_cleanly_and_the_store_stays_in_service() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let space = Arc::new(Space::default());
    let store = store(path.clone(), &space);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();
    store.put_entry(key("b"), entry(2, 20)).await.unwrap();

    space.full.store(true, Ordering::SeqCst);
    let mut accepted = 0;
    let first = loop {
        match store
            .put_entry(key(&format!("big{accepted}")), big(accepted))
            .await
        {
            Ok(()) => accepted += 1,
            Err(error) => break error,
        }
        assert!(accepted < 10_000, "a full disk never refused a write");
    };
    assert!(refused(&first), "the refusal: {first:?}");
    assert!(accepted > 0, "the room kept took no writes");
    for _ in 0..3 {
        let again = store.put_entry(key("c"), entry(3, 30)).await;
        assert!(
            again.as_ref().is_err_and(refused),
            "a write while the disk is full: {again:?}"
        );
        let read = store.get_entry(key("a")).await;
        assert!(
            matches!(read, Ok(Some(_))),
            "a read while the disk is full: {read:?}"
        );
    }
    store
        .touch(vec![Touch {
            key: key("a"),
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(9),
        }])
        .await
        .unwrap();
    let evicted = store
        .evict(
            Victims {
                entries: vec![key("b")],
                blobs: Vec::new(),
            },
            SystemTime::UNIX_EPOCH + Duration::from_secs(9),
        )
        .await
        .unwrap();
    assert_eq!(evicted, [key("b")]);
    let condition = store.condition();
    assert!(condition.in_service);
    assert_eq!(condition.outages, 0, "redb failed: {condition:?}");
    assert_eq!(condition.writes_refused, 4);

    space.full.store(false, Ordering::SeqCst);
    store.put_entry(key("d"), entry(4, 40)).await.unwrap();
    assert_eq!(store.condition().outages, 0);
    let (found, _, size) = holds(&store).await;
    assert_eq!((found, size), (vec!["a", "d"], 50 + u64::from(accepted)));

    drop(store);
    let again = RedbMetadataStore::open(path, ByteSize(1 << 20))
        .await
        .unwrap();
    let (found, _, size) = holds(&again).await;
    assert_eq!((found, size), (vec!["a", "d"], 50 + u64::from(accepted)));
    let last = again.get_entry(key("a")).await.unwrap().unwrap().last_used;
    assert_eq!(last, SystemTime::UNIX_EPOCH + Duration::from_secs(9));
}

/// A store out of service says so, for `/readyz`, and asking brings it back once the disk has
/// room, with no other call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_condition_shows_an_outage_and_asking_brings_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let space = Arc::new(Space::default());
    let store = store(path, &space);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();
    space.broken.store(true, Ordering::SeqCst);
    assert!(store.put_entry(key("b"), entry(2, 20)).await.is_err());
    let out = store.condition();
    assert_eq!((out.in_service, out.outages), (false, 1), "{out:?}");

    space.broken.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.condition().in_service {
        assert!(Instant::now() < deadline, "the store never came back");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(holds(&store).await, (vec!["a"], 10, 10));
}

/// A disk that fails a commit all the same (copy-on-write and full, or failing): redb then
/// refuses every later transaction ("Previous I/O error occurred") until it is opened again.
/// The store answers unavailable while the disk is full, opens the file again by itself once it
/// has room, and holds what was committed before and after, and nothing of the writes the disk
/// refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_whose_disk_filled_is_back_once_there_is_room_with_nothing_half_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let space = Arc::new(Space::default());
    let store = store(path.clone(), &space);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();

    space.broken.store(true, Ordering::SeqCst);
    assert!(store.put_entry(key("b"), entry(2, 20)).await.is_err());
    for _ in 0..3 {
        let refused = store.put_entry(key("c"), entry(3, 30)).await;
        assert!(
            matches!(refused, Err(Error::Unavailable(_))),
            "a write while the disk is full: {refused:?}"
        );
        let read = store.get_entry(key("a")).await;
        assert!(
            matches!(read, Err(Error::Unavailable(_))),
            "a read while out of service: {read:?}"
        );
    }

    space.broken.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match store.put_entry(key("d"), entry(4, 40)).await {
            Ok(()) => break,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "the disk has room, and writes still fail: {error}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert_eq!(holds(&store).await, (vec!["a", "d"], 50, 50));

    drop(store);
    let again = RedbMetadataStore::open(path, ByteSize(1 << 20))
        .await
        .unwrap();
    assert_eq!(holds(&again).await, (vec!["a", "d"], 50, 50));
}

/// A read that meets the failed database first (no write has come since) wakes the writer, so
/// the store is back once the disk has room even if nothing writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_alone_bring_a_failed_store_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let space = Arc::new(Space::default());
    let store = store(path, &space);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();
    space.broken.store(true, Ordering::SeqCst);
    assert!(store.put_entry(key("b"), entry(2, 20)).await.is_err());
    space.broken.store(false, Ordering::SeqCst);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match store.get_entry(key("a")).await {
            Ok(found) => {
                assert!(found.is_some());
                break;
            }
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "the disk has room, and reads still fail: {error}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert_eq!(holds(&store).await, (vec!["a"], 10, 10));
}
