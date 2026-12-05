//! The open database, and opening it again after a write failed.
//!
//! redb latches an I/O error: once a write to the file fails (a full disk, say), every later
//! transaction on that `Database` fails with "Previous I/O error occurred" until it is closed and
//! opened again. The file itself is sound: a commit is atomic, so the one that failed either
//! reached the file whole or not at all, and opening the file again repairs it to the last
//! commit that did. So the writer thread, which sees the failure first, takes the database out
//! of service and opens the file again ([`Recovery`]); until that works (the disk has room for
//! the repair) every call is answered [`Error::Unavailable`], and a read (or a readiness probe)
//! that finds the store out of service wakes the writer to try again.
//!
//! A full disk mostly never gets that far: the room kept for commits (`src/reserve.rs`) lets the
//! writer refuse a write cleanly first. Both are counted here, for `/metrics`, and logged at
//! ERROR once per episode (at most once a minute).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use cachedaddy_api::{Error, MetadataCondition, Result};
use redb::{Database, StorageError, TransactionError};
use tracing::{debug, error, info, warn};

use crate::reserve::Reserve;

/// A database just opened, with the room kept on its disk.
pub(crate) struct Opened {
    pub(crate) db: Database,
    pub(crate) reserve: Arc<Reserve>,
}

/// Opens the store's file again, repairing it to its last commit.
pub(crate) type Opener = Box<dyn Fn() -> Result<Opened> + Send + Sync>;

/// The database in service and its reserve. The reserve holds a handle on the file too, so
/// nothing keeps one past the database's own (the file's lock goes with the last).
#[derive(Clone)]
pub(crate) struct Live {
    pub(crate) db: Arc<Database>,
    pub(crate) reserve: Arc<Reserve>,
}

/// The shortest time between two attempts to open the file again.
pub(crate) const RETRY: Duration = Duration::from_secs(1);

/// How long the writer waits for reads begun on a failed database to end before closing it.
const READS_END: Duration = Duration::from_secs(1);

/// How often a store that stays out of service warns that it still cannot open its file.
const WARN_EVERY: Duration = Duration::from_mins(1);

/// The database in service, if any, and how to open it again.
pub(crate) struct Handle {
    current: RwLock<Option<Live>>,
    open: Opener,
    path: PathBuf,
    /// Wakes the writer, which opens the file again; set once by the writer.
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Writes refused for want of room, and the times the store went out of service.
    refused: AtomicU64,
    outages: AtomicU64,
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handle")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Handle {
    pub(crate) fn new(opened: Opened, path: PathBuf, open: Opener) -> Self {
        Self {
            current: RwLock::new(Some(Live {
                db: Arc::new(opened.db),
                reserve: opened.reserve,
            })),
            open,
            path,
            wake: OnceLock::new(),
            refused: AtomicU64::new(0),
            outages: AtomicU64::new(0),
        }
    }

    /// The database in service, or [`Error::Unavailable`] while it is being opened again (and
    /// the writer is woken to try).
    pub(crate) fn get(&self) -> Result<Arc<Database>> {
        if let Some(live) = self.current() {
            return Ok(live.db);
        }
        self.wake();
        Err(self.unavailable())
    }

    /// Whether the store is in service, and what it refused; out of service, wakes the writer to
    /// try opening the file again, so a readiness probe alone brings it back.
    pub(crate) fn condition(&self) -> MetadataCondition {
        let in_service = self.current().is_some();
        if !in_service {
            self.wake();
        }
        MetadataCondition {
            in_service,
            writes_refused: self.refused.load(Ordering::Relaxed),
            outages: self.outages.load(Ordering::Relaxed),
        }
    }

    /// What a write refused for want of room answers: the disk is full, nothing changed.
    pub(crate) fn no_space(&self) -> Error {
        self.refused.fetch_add(1, Ordering::Relaxed);
        Error::Io(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "the disk of the metadata store {} is full: this write is refused and changed \
                 nothing (lookups, touches and eviction go on)",
                self.path.display()
            ),
        ))
    }

    /// Passes a read's result through, waking the writer if the read found the database failed
    /// (a read can be the first to meet a failed file).
    pub(crate) fn checked<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && previous_io(error)
        {
            self.wake();
        }
        result
    }

    pub(crate) fn set_wake(&self, wake: Box<dyn Fn() + Send + Sync>) {
        // Set once, by the one writer.
        let _ = self.wake.set(wake);
    }

    fn wake(&self) {
        if let Some(wake) = self.wake.get() {
            wake();
        }
    }

    fn current(&self) -> Option<Live> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, live: Option<Live>) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = live;
    }

    fn unavailable(&self) -> Error {
        Error::Unavailable(format!(
            "the metadata store {} is out of service: a write to it failed, and it is opened \
             again once it can be (once the disk has room)",
            self.path.display()
        ))
    }
}

/// Whether `error` is redb's "Previous I/O error occurred": the database it came from is failed.
fn previous_io(error: &Error) -> bool {
    matches!(error, Error::Other(source)
        if matches!(source.downcast_ref::<redb::Error>(), Some(redb::Error::PreviousIo)))
}

/// Whether `db` refuses every write from now on: an I/O error latched it.
pub(crate) fn failed(db: &Database) -> bool {
    matches!(
        db.begin_write(),
        Err(TransactionError::Storage(
            StorageError::PreviousIo | StorageError::DatabaseClosed | StorageError::Io(_)
        ))
    )
}

/// The writer thread's side: takes a failed database out of service and opens the file again.
#[derive(Default)]
pub(crate) struct Recovery {
    /// The failed database, until every read begun on it has ended and it is closed.
    closing: Option<Arc<Database>>,
    /// No attempt to open the file again before this.
    retry_at: Option<Instant>,
    /// When it last warned that it still cannot open the file.
    warned_at: Option<Instant>,
    /// When it last logged a write failing, and the failures since (a disk that stays full can
    /// fail the first commit after every reopen: logged at most once a minute).
    failed_logged_at: Option<Instant>,
    failures: u64,
    /// When it last logged the store back in service, and when it last opened it again.
    back_logged_at: Option<Instant>,
    reopened_at: Option<Instant>,
    /// Since when writes are refused for want of room (`None`: they are not), when that was
    /// last logged, and the refusals since.
    refusing: Option<Instant>,
    refused_logged_at: Option<Instant>,
    refused: u64,
}

impl Recovery {
    /// The database in service; out of service, opens the file again first, at most once every
    /// [`RETRY`].
    pub(crate) fn database(&mut self, handle: &Handle) -> Result<Live> {
        if let Some(live) = handle.current() {
            return Ok(live);
        }
        let now = Instant::now();
        if self.retry_at.is_some_and(|at| now < at) {
            return Err(handle.unavailable());
        }
        self.retry_at = Some(now + RETRY);
        if let Some(failed) = self.closing.take() {
            // The file's lock is held until the last handle on it is dropped: a second open
            // before that would be refused.
            let deadline = now + READS_END;
            let mut failed = failed;
            loop {
                match Arc::try_unwrap(failed) {
                    Ok(db) => {
                        // It is failed already: closing it can only report that.
                        let _ = db.close();
                        break;
                    }
                    Err(held) if Instant::now() < deadline => {
                        failed = held;
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(held) => {
                        self.closing = Some(held);
                        return Err(handle.unavailable());
                    }
                }
            }
        }
        match (handle.open)() {
            Ok(opened) => {
                let live = Live {
                    db: Arc::new(opened.db),
                    reserve: opened.reserve,
                };
                handle.set(Some(live.clone()));
                self.retry_at = None;
                self.warned_at = None;
                self.reopened_at = Some(Instant::now());
                if self
                    .back_logged_at
                    .is_none_or(|at| at.elapsed() >= WARN_EVERY)
                {
                    self.back_logged_at = Some(Instant::now());
                    info!(path = %handle.path.display(), "the metadata store is open again and back in service");
                }
                Ok(live)
            }
            Err(error) => {
                if self.warned_at.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    self.warned_at = Some(Instant::now());
                    warn!(path = %handle.path.display(), %error, "the metadata store cannot be opened again yet; it stays out of service and is tried again every second");
                }
                Err(handle.unavailable())
            }
        }
    }

    /// `db` failed a write and refuses every later one: takes it out of service.
    pub(crate) fn failed(&mut self, handle: &Handle, db: Arc<Database>, error: &Error) {
        let now = Instant::now();
        self.failures += 1;
        handle.outages.fetch_add(1, Ordering::Relaxed);
        if self
            .failed_logged_at
            .is_none_or(|at| at.elapsed() >= WARN_EVERY)
        {
            error!(path = %handle.path.display(), %error, failures = self.failures, "a write to the metadata store failed and redb refuses every later one: it is out of service until it is opened again");
            self.failed_logged_at = Some(now);
            self.failures = 0;
        } else {
            debug!(path = %handle.path.display(), %error, "a write to the metadata store failed again");
        }
        handle.set(None);
        self.closing = Some(db);
        // At once the first time; failing again soon after it was opened again (the disk is
        // still full), not before the next retry.
        self.retry_at = self
            .reopened_at
            .filter(|at| at.elapsed() < RETRY * 2)
            .map(|_| now + RETRY);
        self.warned_at = Some(now);
    }

    /// `n` writes were refused for want of room: logged at ERROR when it starts, and at most
    /// once a minute while it lasts.
    pub(crate) fn refused(&mut self, handle: &Handle, n: u64) {
        self.refused += n;
        let now = Instant::now();
        self.refusing.get_or_insert(now);
        if self
            .refused_logged_at
            .is_none_or(|at| at.elapsed() >= WARN_EVERY)
        {
            error!(path = %handle.path.display(), refused = self.refused, "the disk of the metadata store is full: writes that record new entries are refused (fetches are served, not stored) until it has room; lookups, touches and eviction go on, and the store stays in service");
            self.refused_logged_at = Some(now);
            self.refused = 0;
        }
    }

    /// A write that records something new may run again: logged at INFO if they were refused.
    pub(crate) fn room_again(&mut self, handle: &Handle) {
        if let Some(since) = self.refusing.take() {
            info!(path = %handle.path.display(), refused = self.refused, after = ?since.elapsed(), "the disk of the metadata store has room again: writes are accepted");
            self.refused = 0;
            self.refused_logged_at = None;
        }
    }
}
