//! The handover (Linux): a new process takes over from the one serving without refusing a
//! connection, for an upgrade without systemd.
//!
//! Both bind their listeners with `SO_REUSEPORT` (`[handover]` turns it on), so the new process
//! listens on the same addresses while the old one still serves. They talk over the control
//! socket, `[handover] socket`, which the serving process listens on; one line each way per step:
//!
//! 1. The new process (`serve --handover`) connects and says `release`. If the old one holds a
//!    store one process at a time may hold (redb), it closes it at once (see [`Releasable`]) and
//!    serves on without it; with PostgreSQL it does nothing. It answers `released`.
//! 2. The new process opens its stores (retrying while the old one's last calls finish), binds,
//!    and is ready, then says `drain`. The old one answers `draining`, then stops accepting,
//!    closes its listeners (with `net.ipv4.tcp_migrate_req = 1`, connections queued on them move
//!    to the new process's), drains as on SIGTERM, and exits.
//! 3. The new process renames its own control socket, bound beside the path, over it: the path
//!    names the serving process at every instant, and the old process leaves it alone at exit.
//!
//! **If the new process fails** (it exits, or its startup fails) before step 2, its end of the
//! connection closes; the old process opens its store again and serves on, as before. **Timeouts:**
//! each step waits at most `[handover] timeout`. Past it, the old process says `abort`, closes the
//! connection and opens its store again (retrying until the new process, told to stop, has let it
//! go); a new process told `abort`, or kept waiting past its own timeout, stops.

mod store;
#[cfg(all(test, feature = "meta-redb"))]
mod tests;

use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{Error, MetadataStore};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tracing::{info, warn};

pub use store::{Opener, Releasable};

use crate::config::MetadataSection;
use crate::registry::Registry;

/// The new process asks the old one to let its store go.
const RELEASE: &str = "release";
/// The old one has (or had nothing to let go).
const RELEASED: &str = "released";
/// The new process is ready: the old one should stop.
const DRAIN: &str = "drain";
/// The old one stops accepting and drains.
const DRAINING: &str = "draining";
/// The old one gave up waiting: the new process should stop.
const ABORT: &str = "abort";

/// The longest line either side sends.
const MAX_LINE: usize = 64;

/// How often a store held by another process is tried again.
const RETRY: Duration = Duration::from_millis(100);

/// Why a handover could not start or finish.
#[derive(Debug, thiserror::Error)]
pub enum HandoverError {
    /// No process listens on the control socket.
    #[error("no cachedaddy process answers on {path}: {source}; start without --handover")]
    NoProcess {
        /// The control socket.
        path: PathBuf,
        /// Why connecting failed.
        source: io::Error,
    },
    /// A process listens on the control socket, and this one was not asked to take over.
    #[error(
        "a cachedaddy process already serves with the control socket {0}; to replace it, start with --handover"
    )]
    Busy(PathBuf),
    /// Something other than a socket is at the control socket's path.
    #[error("{0} is not a socket; remove it or name another [handover] socket")]
    NotASocket(PathBuf),
    /// A step took longer than `[handover] timeout`.
    #[error("the handover timed out {0}")]
    Timeout(&'static str),
    /// The old process gave up waiting for this one.
    #[error("the serving process gave up waiting for this one and serves on")]
    Aborted,
    /// The other side closed the connection or said something unexpected.
    #[error("the other process {0}")]
    Protocol(String),
    /// The control socket failed.
    #[error("the control socket: {0}")]
    Io(#[from] io::Error),
}

/// One side of a control connection: lines of text, read so that a read cut short (a `select!`)
/// loses nothing.
#[derive(Debug)]
struct Lines {
    stream: UnixStream,
    pending: Vec<u8>,
}

impl Lines {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
        }
    }

    /// The next line, without its newline; `None` once the other side has closed.
    async fn line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).take(end).collect();
                return String::from_utf8(line)
                    .map(Some)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"));
            }
            if self.pending.len() > MAX_LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a line too long",
                ));
            }
            let mut buffer = [0; MAX_LINE];
            let read = self.stream.read(&mut buffer).await?;
            if read == 0 {
                return Ok(None);
            }
            self.pending.extend_from_slice(&buffer[..read]);
        }
    }

    async fn send(&mut self, line: &str) -> io::Result<()> {
        self.stream.write_all(format!("{line}\n").as_bytes()).await
    }
}

/// What opens `[metadata]` again, from this build's plugins.
#[must_use]
pub fn opener(section: MetadataSection) -> Opener {
    Arc::new(move || match section.builder(&Registry::compiled_in()) {
        Ok(builder) => Box::pin(builder.build()),
        Err(problem) => Box::pin(std::future::ready(Err(Error::Invalid(problem)))),
    })
}

/// Opens the store, trying again while another process still holds it (the old one's last
/// calls), for up to `timeout`.
///
/// # Errors
///
/// The store's error: at once if it is not that another process holds it, else once `timeout`
/// has passed.
pub async fn open(
    opener: &Opener,
    timeout: Duration,
) -> cachedaddy_api::Result<Arc<dyn MetadataStore>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match opener().await {
            Err(Error::Unavailable(_)) if tokio::time::Instant::now() + RETRY < deadline => {
                tokio::time::sleep(RETRY).await;
            }
            result => return result,
        }
    }
}

/// The warning to log if connections queued on the old process's listeners would be reset
/// when it closes them: `net.ipv4.tcp_migrate_req` (`read`, the file's contents) is not 1.
#[must_use]
pub fn migration_warning(read: &io::Result<String>) -> Option<String> {
    match read {
        Ok(value) if value.trim() == "1" => None,
        Ok(value) => Some(format!(
            "net.ipv4.tcp_migrate_req is {}: connections queued on the old process's listeners \
             are reset when a handover closes them; set it to 1 for none",
            value.trim()
        )),
        Err(error) => Some(format!(
            "cannot read net.ipv4.tcp_migrate_req ({error}; it needs Linux 5.14): connections \
             queued on the old process's listeners may be reset when a handover closes them"
        )),
    }
}

/// [`migration_warning`] for this host.
#[must_use]
pub fn check_migration() -> Option<String> {
    migration_warning(&std::fs::read_to_string(
        "/proc/sys/net/ipv4/tcp_migrate_req",
    ))
}

/// The store a handover releases, and what opens it again.
#[derive(Clone)]
pub struct Store {
    /// The store every part of this process uses.
    pub releasable: Arc<Releasable>,
    /// Opens it again after a failed handover.
    pub opener: Opener,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("releasable", &self.releasable)
            .finish_non_exhaustive()
    }
}

/// The serving process's control socket.
#[derive(Debug)]
pub struct Control {
    listener: UnixListener,
    /// `[handover] socket`.
    path: PathBuf,
    /// Where it is bound: `path`, or beside it until [`Control::install`].
    bound: PathBuf,
    /// The socket file's device and inode, to tell it from a later process's.
    id: (u64, u64),
}

impl Control {
    /// Binds `path` for a process that is not taking over: refused if a process answers there; a
    /// socket left by one that has gone is replaced.
    ///
    /// # Errors
    ///
    /// [`HandoverError::Busy`] if a process answers; [`HandoverError::NotASocket`] if something
    /// else is there; the socket's error.
    pub async fn bind(path: &Path) -> Result<Self, HandoverError> {
        match tokio::fs::symlink_metadata(path).await {
            Ok(found) if !found.file_type().is_socket() => {
                return Err(HandoverError::NotASocket(path.to_owned()));
            }
            Ok(_) => match UnixStream::connect(path).await {
                Ok(_) => return Err(HandoverError::Busy(path.to_owned())),
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    info!(path = %path.display(), "removing the control socket of a process that has gone");
                    tokio::fs::remove_file(path).await?;
                }
                Err(error) => return Err(error.into()),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self::bind_at(path, path.to_owned())?)
    }

    /// Binds beside `path` (`<path>.<pid>`), for a process taking over; [`Control::install`]
    /// moves it to `path` once the old process is draining.
    ///
    /// # Errors
    ///
    /// The socket's error.
    pub fn bind_beside(path: &Path) -> io::Result<Self> {
        let mut beside = path.as_os_str().to_owned();
        beside.push(format!(".{}", std::process::id()));
        let beside = PathBuf::from(beside);
        // One left by a process of this id that has gone.
        match std::fs::remove_file(&beside) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        Self::bind_at(path, beside)
    }

    fn bind_at(path: &Path, bound: PathBuf) -> io::Result<Self> {
        let listener = UnixListener::bind(&bound)?;
        // Only this user (and root) may connect: a connection can take the store away.
        std::fs::set_permissions(&bound, std::fs::Permissions::from_mode(0o600))?;
        let file = std::fs::symlink_metadata(&bound)?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            bound,
            id: (file.dev(), file.ino()),
        })
    }

    /// Moves the socket bound beside the path over it, in one step (a rename): from then on the
    /// path names this process.
    ///
    /// # Errors
    ///
    /// The rename's error.
    pub fn install(&mut self) -> io::Result<()> {
        if self.bound != self.path {
            std::fs::rename(&self.bound, &self.path)?;
            self.bound.clone_from(&self.path);
        }
        Ok(())
    }

    /// Removes the socket at exit, if the path still names this process's (not a process that
    /// took over).
    pub fn remove(&self) {
        let ours = std::fs::symlink_metadata(&self.bound)
            .is_ok_and(|file| (file.dev(), file.ino()) == self.id);
        if ours && let Err(error) = std::fs::remove_file(&self.bound) {
            warn!(path = %self.bound.display(), %error, "cannot remove the control socket");
        }
    }

    /// Serves handovers, one at a time, until one asks this process to drain: returns then.
    /// `store` is released at a handover's start and opened again if it fails.
    pub async fn serve(&self, store: &Store, timeout: Duration) {
        loop {
            let stream = match self.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    warn!(%error, "cannot accept on the control socket");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            if handle(Lines::new(stream), store, timeout).await {
                return;
            }
        }
    }
}

/// One handover, from the serving side; true if this process should now drain.
async fn handle(mut lines: Lines, store: &Store, timeout: Duration) -> bool {
    match tokio::time::timeout(timeout, lines.line()).await {
        Ok(Ok(Some(line))) if line == RELEASE => {}
        other => {
            warn!(said = ?other, "the control socket: a connection that did not ask for a handover; closed");
            return false;
        }
    }
    let released = store.releasable.exclusive();
    if released {
        info!("handover: a new process is taking over; closing the metadata store for it");
        if !store.releasable.release(timeout).await {
            warn!(
                "handover: calls to the metadata store still running after the timeout; it closes when they end"
            );
        }
        info!(
            "handover: the metadata store is closed; serving without it until the new process is ready"
        );
    } else {
        info!(
            "handover: a new process is taking over; the metadata store is shared, so it stays open"
        );
    }
    let ready = match lines.send(RELEASED).await {
        Ok(()) => tokio::time::timeout(timeout, lines.line()).await,
        Err(error) => Ok(Err(error)),
    };
    match ready {
        Ok(Ok(Some(line))) if line == DRAIN => {
            if let Err(error) = lines.send(DRAINING).await {
                warn!(%error, "handover: the new process left before hearing this one drain");
            }
            info!("handover: the new process is ready; draining");
            return true;
        }
        Ok(Ok(None) | Err(_)) => {
            warn!(
                "handover: the new process ended the handover before it was ready (it failed to start or was stopped); serving on"
            );
        }
        Ok(Ok(Some(line))) => {
            warn!(
                said = line,
                "handover: the new process said something unexpected; serving on"
            );
        }
        Err(_) => {
            warn!(timeout = ?timeout, "handover: the new process was not ready in time; telling it to stop, serving on");
            let _ = lines.send(ABORT).await;
        }
    }
    drop(lines);
    if released {
        reopen(store).await;
    }
    false
}

/// Opens the store again after a failed handover, trying until the new process has let it go.
async fn reopen(store: &Store) {
    let mut tries: u32 = 0;
    loop {
        match (store.opener)().await {
            Ok(opened) => {
                store.releasable.restore(opened);
                info!("handover: the metadata store is open again");
                return;
            }
            Err(error) => {
                // Every 10 s at most: the new process may take a while to stop.
                if tries.is_multiple_of(100) {
                    warn!(%error, "handover: cannot open the metadata store again yet; trying again");
                }
                tries = tries.wrapping_add(1);
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// How the old process answered `drain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drained {
    /// It is draining.
    Draining,
    /// It had gone (exited) before it answered: nothing serves but this process.
    Gone,
}

/// The process taking over's side of a handover, between `released` and `drain`.
#[derive(Debug)]
pub struct Takeover {
    lines: Lines,
    /// What the old process has said since `released`.
    heard: Heard,
}

/// What a process taking over has heard from the old one since `released`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    Nothing,
    /// It gave up waiting.
    Abort,
    /// It closed the connection without a word: it has gone.
    Gone,
}

/// Starts taking over from the process serving at `path`: connects, asks it to release its
/// store, and returns once it has.
///
/// # Errors
///
/// No process answers, it does not release within `timeout`, or it closes the connection.
pub async fn take_over(path: &Path, timeout: Duration) -> Result<Takeover, HandoverError> {
    let stream = match tokio::time::timeout(timeout, UnixStream::connect(path)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(source)) => {
            return Err(HandoverError::NoProcess {
                path: path.to_owned(),
                source,
            });
        }
        Err(_) => return Err(HandoverError::Timeout("connecting to the serving process")),
    };
    let mut lines = Lines::new(stream);
    lines.send(RELEASE).await?;
    match tokio::time::timeout(timeout, lines.line()).await {
        Ok(Ok(Some(line))) if line == RELEASED => Ok(Takeover {
            lines,
            heard: Heard::Nothing,
        }),
        Ok(Ok(Some(line))) => Err(HandoverError::Protocol(format!("said {line:?}"))),
        Ok(Ok(None)) => Err(HandoverError::Protocol(
            "closed the connection before releasing its store".to_owned(),
        )),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(HandoverError::Timeout(
            "waiting for the serving process to release its store",
        )),
    }
}

impl Takeover {
    /// Resolves if the old process gives up waiting (`abort`); never if it has gone, as nothing
    /// is then in this process's way.
    pub async fn aborted(&mut self) {
        while self.heard == Heard::Nothing {
            match self.lines.line().await {
                Ok(Some(line)) if line == ABORT => self.heard = Heard::Abort,
                Ok(Some(line)) => warn!(
                    said = line,
                    "handover: the serving process said something unexpected"
                ),
                Ok(None) | Err(_) => {
                    warn!("handover: the serving process has gone");
                    self.heard = Heard::Gone;
                }
            }
        }
        if self.heard == Heard::Gone {
            std::future::pending::<()>().await;
        }
    }

    /// Tells the old process this one is ready, and returns once it drains (or has gone).
    ///
    /// # Errors
    ///
    /// [`HandoverError::Aborted`] if it gave up waiting: it serves on, and this process should
    /// stop; [`HandoverError::Timeout`] if it does not answer within `timeout`.
    pub async fn drain(mut self, timeout: Duration) -> Result<Drained, HandoverError> {
        match self.heard {
            Heard::Nothing => {}
            Heard::Abort => return Err(HandoverError::Aborted),
            Heard::Gone => return Ok(Drained::Gone),
        }
        // A failed write means it has closed; whatever it said before is still read.
        let _ = self.lines.send(DRAIN).await;
        match tokio::time::timeout(timeout, self.lines.line()).await {
            Ok(Ok(Some(line))) if line == DRAINING => Ok(Drained::Draining),
            Ok(Ok(Some(line))) if line == ABORT => Err(HandoverError::Aborted),
            Ok(Ok(Some(line))) => Err(HandoverError::Protocol(format!("said {line:?}"))),
            Ok(Ok(None) | Err(_)) => Ok(Drained::Gone),
            Err(_) => Err(HandoverError::Timeout(
                "waiting for the serving process to drain",
            )),
        }
    }
}
