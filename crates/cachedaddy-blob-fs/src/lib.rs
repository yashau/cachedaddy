//! The content-addressed filesystem blob store: `type = "fs"`.
//!
//! Under its `path`:
//!
//! - `sha256/<2 hex>/<2 hex>/<64 hex>`: one file per object, named by its digest
//!   ([`Digest::object_key`]).
//! - `tmp/`: puts in progress. Each open store has its own directory there, `tmp/<id>/`, held
//!   by an exclusive lock on `tmp/<id>.lock` for as long as the store is open.
//! - `readers/<kernel>.<id>`: each open store's sign that it may be reading, naming the kernel it
//!   runs on, so a sweep can tell whether a delete could cut a read in any process sharing the
//!   directory ([`readers`]).
//!
//! A put streams its body into a new file in the store's own temporary directory; checks its
//! size (not its digest, which the core verified before the put: hashing it again would cost
//! every cold fill a second pass); fsyncs the file; renames it into place, atomic because both
//! are on one filesystem; and fsyncs the directory, so the object is durable once `put` returns.
//! A failed, short or long body, or a cancelled put, removes its temporary file, and a reader
//! never sees a partial object, since objects appear only by rename.
//!
//! Reads by the core go through [`BlobStore::open_local`], which keeps the most recently opened
//! objects open (up to [`OPEN_FILES`], each for at most [`OPEN_FOR`]): a hit on a hot object then
//! costs no `open` or `fstat`, which on a busy server serving small files was a trip to the
//! blocking pool and a sixth of its time. The open files are kept in [`STRIPES`] maps by digest,
//! each behind a lock of its own, so hits on different objects from different threads seldom
//! wait for one another, and their ages are read from the coarse clock. An object is immutable under its digest, so an open
//! file is always its bytes; [`BlobStore::delete`] forgets it at once, so its space is freed as
//! soon as the readers that have it are done, and the age limit bounds how long a file another
//! process removed (a replica sharing the directory) keeps its space.
//!
//! Opening a store removes what crashed processes left in `tmp/`: every directory whose lock no
//! process holds. A directory whose lock is held belongs to a running process (the old process
//! during a binary upgrade's handover, say) and is left alone.

use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::clock::Coarse;
use cachedaddy_api::{
    self as api, BlobStore, BoxFuture, BoxStream, ByteRange, ByteStream, Digest, DigestMap, Error,
    LocalBlob, Result, Space, Stream,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;

mod readers;

use self::readers::Shown;

/// The chunk size of a read through [`BlobStore::get`] (the core serves hits from
/// [`BlobStore::open_local`] instead).
const READ_CHUNK: usize = 64 * 1024;

/// How many objects [`BlobStore::open_local`] keeps open.
const OPEN_FILES: usize = 1024;

/// How long [`BlobStore::open_local`] keeps an object open after opening it.
const OPEN_FOR: Duration = Duration::from_secs(30);

/// How many maps the open objects are spread over, each with its own lock; each keeps up to
/// `OPEN_FILES / STRIPES`.
const STRIPES: usize = 16;

/// The configuration of `[blob] type = "fs"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The directory holding the store; created if absent.
    pub path: PathBuf,
}

/// The factory of `type = "fs"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn BlobStore;
    type Config = Config;
    const TYPE: &'static str = "fs";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn BlobStore>>> {
        Box::pin(async move { Ok(Arc::new(FsBlobStore::open(config.path).await?) as Arc<_>) })
    }
}

/// A blob store in a directory of the local filesystem.
pub struct FsBlobStore {
    /// `<path>/sha256`.
    objects: PathBuf,
    /// This store's own temporary directory, `<path>/tmp/<id>`.
    tmp: PathBuf,
    /// The lock on `<path>/tmp/<id>.lock`, held while the store is open.
    lock: (PathBuf, File),
    /// Numbers this store's temporary files.
    next_temp: AtomicU64,
    /// Objects kept open for [`BlobStore::open_local`], in [`STRIPES`] maps by the digest's
    /// first byte. Digests: 8 of their bytes.
    open: [Mutex<DigestMap<Opened>>; STRIPES],
    /// This store's file in `readers/`.
    shown: Arc<Shown>,
}

/// An object kept open.
#[derive(Clone)]
struct Opened {
    file: Arc<File>,
    size: u64,
    at: Coarse,
}

impl fmt::Debug for FsBlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FsBlobStore")
            .field("objects", &self.objects)
            .field("tmp", &self.tmp)
            .finish_non_exhaustive()
    }
}

impl FsBlobStore {
    /// Opens the store at `root`, creating its directories, and removes temporary files that
    /// crashed processes left behind.
    ///
    /// # Errors
    ///
    /// If the directories cannot be created or read.
    pub async fn open(root: PathBuf) -> Result<Self> {
        blocking(move || {
            let objects = root.join("sha256");
            let tmp_root = root.join("tmp");
            fs::create_dir_all(&objects).map_err(at("create", &objects))?;
            fs::create_dir_all(&tmp_root).map_err(at("create", &tmp_root))?;
            sweep(&tmp_root)?;
            let (tmp, lock) = claim_tmp(&tmp_root)?;
            let id = tmp
                .file_name()
                .map_or_default(|id| id.to_string_lossy().into_owned());
            let shown = Shown::show(&root, &id)?;
            Ok((objects, tmp, lock, shown))
        })
        .await
        .map(|(objects, tmp, lock, mut shown)| {
            shown.beat();
            Self {
                objects,
                tmp,
                lock,
                next_temp: AtomicU64::new(0),
                open: std::array::from_fn(|_| Mutex::new(DigestMap::default())),
                shown: Arc::new(shown),
            }
        })
    }

    fn path_of(&self, digest: Digest) -> PathBuf {
        let hex = digest.to_string();
        self.objects.join(&hex[..2]).join(&hex[2..4]).join(hex)
    }

    async fn put_inner(&self, digest: Digest, size: u64, mut body: ByteStream) -> Result<()> {
        let path = self.path_of(digest);
        if let Some(existing) = size_of(&path).await? {
            return if existing == size {
                Ok(())
            } else {
                Err(Error::Invalid(format!(
                    "{digest:?} is stored with {existing} bytes, not {size}"
                )))
            };
        }

        let temp = TempFile(Some(self.tmp.join(format!(
            "{digest}.{}",
            self.next_temp.fetch_add(1, Ordering::Relaxed)
        ))));
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp.path())
            .await
            .map_err(at("create", temp.path()))?;
        let mut received = 0u64;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk?;
            received += u64::try_from(chunk.len()).expect("a chunk's length fits in u64");
            if received > size {
                return Err(Error::Invalid(format!(
                    "the body of {digest:?} is longer than its size, {size} bytes"
                )));
            }
            file.write_all(&chunk).await?;
        }
        if received < size {
            return Err(Error::Invalid(format!(
                "the body of {digest:?} ended after {received} of {size} bytes"
            )));
        }
        file.flush().await.map_err(at("write", temp.path()))?;
        file.sync_all().await.map_err(at("sync", temp.path()))?;
        drop(file);

        let from = temp.path().to_owned();
        let objects = self.objects.clone();
        blocking(move || commit(&from, &path, &objects)).await?;
        temp.keep();
        Ok(())
    }

    async fn get_inner(&self, digest: Digest, range: ByteRange) -> Result<ByteStream> {
        let path = self.path_of(digest);
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Error::NotFound),
            Err(error) => return Err(at("open", &path)(error).into()),
        };
        let size = file.metadata().await.map_err(at("stat", &path))?.len();
        let end = range.end.map_or(size, |end| end.min(size));
        if range.start > size || range.end.is_some_and(|end| end < range.start) {
            return Err(Error::Invalid(format!(
                "range {range:?} of {digest:?}, which has {size} bytes"
            )));
        }
        let length = end.saturating_sub(range.start);
        if range.start > 0 {
            file.seek(SeekFrom::Start(range.start))
                .await
                .map_err(at("read", &path))?;
        }
        Ok(ByteStream::new(ReaderStream::with_capacity(
            file.take(length),
            READ_CHUNK,
        )))
    }
}

impl FsBlobStore {
    /// The map `digest`'s file is kept in, locked.
    fn open_files(&self, digest: Digest) -> std::sync::MutexGuard<'_, DigestMap<Opened>> {
        self.open[usize::from(digest.as_bytes()[0]) % STRIPES]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The object's file if it is kept open and young enough.
    fn kept(&self, digest: Digest) -> Option<Opened> {
        let mut open = self.open_files(digest);
        match open.get(&digest) {
            Some(opened) if opened.at.elapsed() < OPEN_FOR => Some(opened.clone()),
            Some(_) => {
                open.remove(&digest);
                None
            }
            None => None,
        }
    }

    /// Keeps `file` open, first dropping the files of its map past their age and, if still
    /// full, the oldest half.
    fn keep(&self, digest: Digest, file: Arc<File>, size: u64) {
        let mut open = self.open_files(digest);
        if open.len() >= OPEN_FILES / STRIPES {
            open.retain(|_, opened| opened.at.elapsed() < OPEN_FOR);
        }
        if open.len() >= OPEN_FILES / STRIPES {
            let mut ages: Vec<Coarse> = open.values().map(|opened| opened.at).collect();
            ages.sort_unstable();
            let cut = ages[ages.len() / 2];
            open.retain(|_, opened| opened.at > cut);
        }
        open.insert(
            digest,
            Opened {
                file,
                size,
                at: Coarse::now(),
            },
        );
    }

    /// Stops keeping the object's file open.
    fn forget(&self, digest: Digest) {
        self.open_files(digest).remove(&digest);
    }
}

impl Drop for FsBlobStore {
    fn drop(&mut self) {
        // Every put has finished (each borrows the store), so the directory is empty. Best
        // effort: whatever is left is swept by the next open.
        let _ = fs::remove_dir(&self.tmp);
        let _ = fs::remove_file(&self.lock.0);
    }
}

impl BlobStore for FsBlobStore {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.put_inner(digest, size, body))
    }

    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        Box::pin(self.get_inner(digest, range))
    }

    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        Box::pin(async move { size_of(&self.path_of(digest)).await })
    }

    /// The object's file: one kept open, or opened and measured in one step on the blocking
    /// pool and kept.
    fn open_local(&self, digest: Digest) -> BoxFuture<'_, Result<Option<LocalBlob>>> {
        Box::pin(async move {
            if let Some(opened) = self.kept(digest) {
                return Ok(Some(LocalBlob {
                    file: opened.file,
                    size: opened.size,
                }));
            }
            let path = self.path_of(digest);
            let (path, opened) = tokio::task::spawn_blocking(move || {
                let opened = File::open(&path).and_then(|file| {
                    let size = file.metadata()?.len();
                    Ok((file, size))
                });
                (path, opened)
            })
            .await
            .map_err(io::Error::other)?;
            match opened {
                Ok((file, size)) => {
                    let file = Arc::new(file);
                    self.keep(digest, Arc::clone(&file), size);
                    Ok(Some(LocalBlob { file, size }))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::NotFound),
                Err(error) => Err(at("open", &path)(error).into()),
            }
        })
    }

    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.forget(digest);
            let path = self.path_of(digest);
            match tokio::fs::remove_file(&path).await {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    Err(at("remove", &path)(error).into())
                }
                _ => Ok(()),
            }
        })
    }

    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>> {
        let (sender, receiver) = mpsc::channel(256);
        let objects = self.objects.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = walk(&objects, &prefix, &sender) {
                // The receiver may be gone; then nobody is listening.
                let _ = sender.blocking_send(Err(error));
            }
        });
        Box::pin(Listing(receiver))
    }

    /// The objects directory is there and is a directory.
    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if tokio::fs::metadata(&self.objects)
                .await
                .map_err(at("stat", &self.objects))?
                .is_dir()
            {
                Ok(())
            } else {
                Err(Error::Invalid(format!(
                    "{} is not a directory",
                    self.objects.display()
                )))
            }
        })
    }

    /// The filesystem holding the objects (`statvfs`): its size, and what an unprivileged
    /// process can still write to it. Other files on it (the spool, the metadata store) count, as
    /// they fill the same disk.
    fn space(&self) -> BoxFuture<'_, Result<Option<Space>>> {
        let objects = self.objects.clone();
        Box::pin(blocking(move || {
            let stat_error = |error: rustix::io::Errno| at("stat", &objects)(error.into());
            let stat = rustix::fs::statvfs(&objects).map_err(stat_error)?;
            Ok(Some(Space {
                total: stat.f_blocks.saturating_mul(stat.f_frsize),
                available: stat.f_bavail.saturating_mul(stat.f_frsize),
                device: Some(rustix::fs::stat(&objects).map_err(stat_error)?.st_dev),
            }))
        }))
    }

    /// A read holds the object's file open, and an open file keeps its bytes after the unlink.
    fn open_reads_outlive_delete(&self) -> bool {
        true
    }

    /// Yes when every process that showed itself in `readers/` within `silent` (and three
    /// heartbeats) runs on this kernel, and the directory is on a local filesystem ([`readers`]).
    fn every_read_outlives_delete(&self, silent: Duration) -> BoxFuture<'_, Result<bool>> {
        let shown = Arc::clone(&self.shown);
        Box::pin(blocking(move || shown.one_kernel(silent)))
    }
}

/// The size of the object file at `path`, or `None` if there is none.
async fn size_of(path: &Path) -> Result<Option<u64>> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => Err(Error::Invalid(format!("{} is not a file", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(at("stat", path)(error).into()),
    }
}

/// Moves the complete, synced temporary file `from` to the object path `to`, creating its
/// directories, and syncs every directory whose entries changed so the object survives a crash.
fn commit(from: &Path, to: &Path, objects: &Path) -> io::Result<()> {
    let parent = to.parent().expect("an object path has a parent");
    let grandparent = parent.parent().expect("an object path has two parents");
    let created = !parent.exists();
    if created {
        fs::create_dir_all(parent).map_err(at("create", parent))?;
    }
    fs::rename(from, to).map_err(at("move a file into", parent))?;
    sync_dir(parent)?;
    if created {
        sync_dir(grandparent)?;
        sync_dir(objects)?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(at("sync", dir))
}

/// A temporary file removed when dropped, unless kept: a failed or cancelled put leaves nothing.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("a temporary file is kept only once")
    }

    /// It has been renamed into place: nothing to remove.
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            // Best effort; a file left here is swept when the store next opens.
            let _ = fs::remove_file(path);
        }
    }
}

/// Removes every temporary directory under `tmp_root` that no open store holds: those whose
/// `<id>.lock` can be locked, and those with no lock file at all (a sweep that crashed half way).
fn sweep(tmp_root: &Path) -> io::Result<()> {
    for dir_entry in fs::read_dir(tmp_root).map_err(at("read", tmp_root))? {
        let dir_entry = dir_entry.map_err(at("read", tmp_root))?;
        let path = dir_entry.path();
        if path.extension().is_some_and(|ext| ext == "lock") {
            let lock = match File::options().write(true).open(&path) {
                Ok(lock) => lock,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(at("open", &path)(error)),
            };
            match lock.try_lock() {
                Ok(()) => {
                    remove_dir_files(&path.with_extension(""))?;
                    fs::remove_file(&path).map_err(at("remove", &path))?;
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(at("lock", &path)(error)),
            }
        } else if dir_entry.file_type().map_err(at("stat", &path))?.is_dir()
            && !path.with_extension("lock").exists()
        {
            remove_dir_files(&path)?;
        }
    }
    Ok(())
}

/// Removes a temporary directory: its files, then the directory. Absent is fine.
fn remove_dir_files(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(at("read", dir)(error)),
    };
    for entry in entries {
        let path = entry.map_err(at("read", dir))?.path();
        fs::remove_file(&path).map_err(at("remove", &path))?;
    }
    fs::remove_dir(dir).map_err(at("remove", dir))
}

/// Creates this store's temporary directory under `tmp_root`, locked against sweeps.
///
/// The lock file comes first and the directory only once it is locked, so a concurrent sweep
/// either finds the lock held or removes the lock file before the directory exists; in that case
/// the lock just taken is on a removed file, and a new id is tried.
fn claim_tmp(tmp_root: &Path) -> io::Result<(PathBuf, (PathBuf, File))> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    loop {
        let id = format!(
            "{}-{started}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let lock_path = tmp_root.join(format!("{id}.lock"));
        let lock = match File::options()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(at("create", &lock_path)(error)),
        };
        match lock.try_lock() {
            Ok(()) if lock_path.exists() => {
                let dir = tmp_root.join(&id);
                fs::create_dir(&dir).map_err(at("create", &dir))?;
                return Ok((dir, (lock_path, lock)));
            }
            Ok(()) | Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(at("lock", &lock_path)(error)),
        }
    }
}

/// Sends every object digest under `objects` whose hex starts with `prefix`, fanning out only
/// into the directories the prefix allows. Files that are not named by a digest in the right
/// directory are not objects, and are skipped.
fn walk(objects: &Path, prefix: &str, sender: &mpsc::Sender<Result<Digest>>) -> Result<()> {
    if prefix.len() > 64
        || !prefix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::Invalid(format!(
            "a listing prefix is up to 64 lowercase hex digits, not {prefix:?}"
        )));
    }
    let allows = |name: &str, from: usize| {
        let part = prefix.get(from..prefix.len().min(from + 2)).unwrap_or("");
        name.len() == 2 && name.starts_with(part)
    };
    for first in sorted_names(objects)? {
        if !allows(&first, 0) {
            continue;
        }
        for second in sorted_names(&objects.join(&first))? {
            if !allows(&second, 2) {
                continue;
            }
            for name in sorted_names(&objects.join(&first).join(&second))? {
                let Ok(digest) = name.parse::<Digest>() else {
                    continue;
                };
                let hex = digest.to_string();
                if hex != name || hex[..2] != first || hex[2..4] != second {
                    continue;
                }
                if hex.starts_with(prefix) && sender.blocking_send(Ok(digest)).is_err() {
                    // The listing was dropped.
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// The UTF-8 names in a directory; none if it has gone (a concurrent delete).
fn sorted_names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(at("read", dir)(error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Ok(name) = entry.map_err(at("read", dir))?.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

struct Listing(mpsc::Receiver<Result<Digest>>);

impl Stream for Listing {
    type Item = Result<Digest>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

async fn next(body: &mut ByteStream) -> Option<io::Result<api::Bytes>> {
    std::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)).await
}

/// An I/O error with the operation that failed and its path, as the store's errors say them
/// (`blob store: cannot create /srv/blobs/tmp: Permission denied (os error 13)`). It keeps its
/// cause's kind, and the cause is its source, so a full disk is still told apart.
#[derive(Debug)]
struct At {
    op: &'static str,
    path: PathBuf,
    cause: io::Error,
}

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "blob store: cannot {} {}: {}",
            self.op,
            self.path.display(),
            self.cause
        )
    }
}

impl std::error::Error for At {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Turns an error of `op` (a verb: `create`, `read`) on `path` into one that says both ([`At`]).
pub(crate) fn at(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |cause| {
        io::Error::new(
            cause.kind(),
            At {
                op,
                path: path.to_owned(),
                cause,
            },
        )
    }
}

/// Runs blocking filesystem work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Other(Box::new(error)))?
        .map_err(Error::from)
}
