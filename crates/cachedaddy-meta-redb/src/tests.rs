//! The store after its disk refused a write: out of service while the disk is full, back without
//! a restart once it has room, and nothing of the refused writes in it.

use std::fs::OpenOptions;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cachedaddy_api::{
    ByteSize, CacheKey, CacheName, Digest, Entry, EntryKey, Error, EvictionView as _, Headers,
    MetadataStore as _, Validators,
};
use redb::backends::FileBackend;
use redb::{BackendError, Database, StorageBackend};

use crate::{RedbMetadataStore, open_error, prepare};

/// A file on a disk that can fill: while `full`, every write, resize and sync fails with no
/// space left, as a full filesystem's do.
#[derive(Debug)]
struct Disk {
    file: FileBackend,
    full: Arc<AtomicBool>,
}

impl Disk {
    fn room(&self) -> Result<(), BackendError> {
        if self.full.load(Ordering::SeqCst) {
            return Err(BackendError::Io(io::Error::from(
                io::ErrorKind::StorageFull,
            )));
        }
        Ok(())
    }
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.room()?;
        self.file.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.room()?;
        self.file.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.room()?;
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

/// Opens (creating if absent, repairing if a write failed) the store at `path` on a disk that is
/// full while `full` is set.
fn open_on(path: &Path, full: &Arc<AtomicBool>) -> cachedaddy_api::Result<Database> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let disk = Disk {
        file: FileBackend::new(file),
        full: Arc::clone(full),
    };
    let db = Database::builder()
        .set_cache_size(1 << 20)
        .create_with_backend(disk)
        .map_err(|error| open_error(path, error))?;
    prepare(&db, path)?;
    Ok(db)
}

fn store(path: PathBuf, full: &Arc<AtomicBool>) -> RedbMetadataStore {
    let db = open_on(&path, full).unwrap();
    let (again, full) = (path.clone(), Arc::clone(full));
    RedbMetadataStore::with(db, path, 1 << 20, Box::new(move || open_on(&again, &full))).unwrap()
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

/// A full disk fails a commit, and redb then refuses every later transaction ("Previous I/O
/// error occurred") until it is opened again. The store answers unavailable while the disk is
/// full, opens the file again by itself once it has room, and holds what was committed before
/// and after, and nothing of the writes the disk refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_whose_disk_filled_is_back_once_there_is_room_with_nothing_half_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let full = Arc::new(AtomicBool::new(false));
    let store = store(path.clone(), &full);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();

    full.store(true, Ordering::SeqCst);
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

    full.store(false, Ordering::SeqCst);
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
    let full = Arc::new(AtomicBool::new(false));
    let store = store(path, &full);
    store.put_entry(key("a"), entry(1, 10)).await.unwrap();
    full.store(true, Ordering::SeqCst);
    assert!(store.put_entry(key("b"), entry(2, 20)).await.is_err());
    full.store(false, Ordering::SeqCst);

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
