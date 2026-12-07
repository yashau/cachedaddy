//! Who reads the store, in `readers/`: each open store shows itself there, so the sweep in any
//! process sharing the directory can tell whether a delete could cut a read anywhere
//! ([`BlobStore::every_read_outlives_delete`](cachedaddy_api::BlobStore::every_read_outlives_delete)).
//!
//! An open store creates `readers/<kernel>.<id>`, an empty file: `<kernel>` is the running
//! kernel's boot id (`/proc/sys/kernel/random/boot_id`, which containers share with their host;
//! `unknown` where there is none) and `<id>` the store's temporary directory's. It touches the
//! file every [`HEARTBEAT`], with the filesystem's own clock (`UTIME_NOW`, so no clock of another
//! machine is compared and a full disk does not stop it), and removes it when the store is
//! dropped.
//!
//! Every process on one kernel shares its open files' fate: an open file outlives its unlink,
//! whichever process unlinks it. So when the directory is on a local filesystem (one machine's
//! disk, whose listing every process on that kernel sees at once: [`LOCAL`]) and no file touched
//! lately names another kernel, a delete cannot cut a read anywhere. A read already open keeps
//! its bytes, and one not yet open finds the object gone, and the core fetches it again. A file of
//! another kernel (a replica on another machine reaching the directory over a network filesystem,
//! a sandbox with a kernel of its own) means a read there may lose its bytes: the answer is no. A
//! crashed process's file stops being touched; it counts while younger than the silence the sweep
//! allows plus three heartbeats, and is removed once a day old.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::task::JoinHandle;

use crate::at;

/// How often an open store touches its file in `readers/`.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(10);

/// How old a file in `readers/` is removed: no process has touched it for a day.
const FORGOTTEN: Duration = Duration::from_hours(24);

/// The local filesystems (`statfs`'s `f_type`, from Linux's `magic.h`): ext2/3/4, XFS, Btrfs,
/// tmpfs, ZFS, F2FS, bcachefs and overlayfs. A network or cluster filesystem, FUSE or any other
/// is not counted as local, and its store keeps the grace floor.
#[cfg(target_os = "linux")]
const LOCAL: [i128; 8] = [
    0xEF53,
    0x5846_5342,
    0x9123_683E,
    0x0102_1994,
    0x2FC1_2FC1,
    0xF2F5_2010,
    0xCA45_1A4E,
    0x794C_7630,
];

/// The name of the kernel this process runs on, for a file in `readers/`.
fn kernel() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty() && !id.contains(['.', '/']))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Whether `dir` is on a local filesystem ([`LOCAL`]).
#[cfg(target_os = "linux")]
fn local(dir: &Path) -> io::Result<bool> {
    let stat = rustix::fs::statfs(dir)?;
    Ok(LOCAL.contains(&i128::from(stat.f_type)))
}

#[cfg(not(target_os = "linux"))]
fn local(_dir: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Sets `path`'s modification time to now by the filesystem's clock.
fn touch(path: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_NOW, UTIME_OMIT};
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        last_modification: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_NOW,
        },
    };
    rustix::fs::utimensat(CWD, path, &times, AtFlags::empty())?;
    Ok(())
}

/// This store's file in `readers/`, touched while it is open and removed when it is dropped.
#[derive(Debug)]
pub(crate) struct Shown {
    /// `<path>/readers`.
    dir: PathBuf,
    /// The file.
    file: PathBuf,
    /// This kernel's name.
    kernel: String,
    /// Whether `readers/` is on a local filesystem.
    local: bool,
    /// The task touching the file; set once the store is open.
    beating: Option<JoinHandle<()>>,
}

impl Shown {
    /// Creates this store's file in `<root>/readers`, for the store whose temporary directory is
    /// `id`. Blocking.
    pub(crate) fn show(root: &Path, id: &str) -> io::Result<Self> {
        let dir = root.join("readers");
        fs::create_dir_all(&dir).map_err(at("create", &dir))?;
        let kernel = kernel();
        let file = dir.join(format!("{kernel}.{id}"));
        File::create(&file).map_err(at("create", &file))?;
        let local = local(&dir).map_err(at("stat", &dir))?;
        Ok(Self {
            dir,
            file,
            kernel,
            local,
            beating: None,
        })
    }

    /// Starts touching the file every [`HEARTBEAT`], creating it again if it was removed.
    pub(crate) fn beat(&mut self) {
        let file = self.file.clone();
        self.beating = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let file = file.clone();
                let _ = tokio::task::spawn_blocking(move || match touch(&file) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        File::create(&file).map(drop)
                    }
                    touched => touched,
                })
                .await;
            }
        }));
    }

    /// Whether no process on another kernel has shown itself within `silent` and three
    /// heartbeats, and the directory is on a local filesystem. Removes files a day old. Blocking.
    pub(crate) fn one_kernel(&self, silent: Duration) -> io::Result<bool> {
        if !self.local {
            return Ok(false);
        }
        let counted = silent.saturating_add(HEARTBEAT * 3);
        let now = SystemTime::now();
        let mut one = true;
        for entry in fs::read_dir(&self.dir).map_err(at("read", &self.dir))? {
            let entry = entry.map_err(at("read", &self.dir))?;
            let name = entry.file_name();
            let Some((kernel, _)) = name.to_str().and_then(|name| name.split_once('.')) else {
                continue;
            };
            let modified = match entry.metadata() {
                Ok(metadata) => metadata.modified().map_err(at("stat", &entry.path()))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(at("stat", &entry.path())(error)),
            };
            // A time ahead of this clock counts as now.
            let age = now.duration_since(modified).unwrap_or_default();
            if age > FORGOTTEN {
                let _ = fs::remove_file(entry.path());
            } else if kernel != self.kernel && age <= counted {
                one = false;
            }
        }
        Ok(one)
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        if let Some(beating) = self.beating.take() {
            beating.abort();
        }
        let _ = fs::remove_file(&self.file);
    }
}
