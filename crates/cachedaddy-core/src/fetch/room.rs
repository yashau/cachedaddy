//! Room on the disk for what a fetch writes, taken before it writes ([`crate::reserve`]), and
//! what a write that found the disk full does.
//!
//! A blob of known size reserves its size on the blob store's disk before the first byte. When
//! the disk's free space, less every reservation, is at or above the evictor's free-space mark,
//! it goes ahead. Otherwise the evictor is woken, and the write waits for one pass, whose sweep
//! counts the reservations and frees orphans for them. If there is still not room above the
//! mark, the write is refused before it starts: not stored, logged at WARN and counted
//! (`cachedaddy.writes_refused`), and the evictor runs its full-disk round, as a write that found
//! the disk full would have had it do, so the next write has room. Reserved writes never cut
//! into the mark: it is kept for what is not reserved (bodies of unknown length, the metadata
//! store, other files on the disk).
//!
//! A body with a `Content-Length` reserves its length on the spool's disk the same way: when the
//! spool is on the blob store's filesystem, against the same count and mark; on a disk of its own
//! (an object store's node), only against the other spools there, since no sweep frees room on
//! it, and it is refused at once when it cannot fit.

use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{Error, Space};
use opentelemetry::KeyValue;
use tracing::{debug, error, warn};

use super::flight::{Flight, Settled};
use super::spool::Spool;
use super::{Inner, attributes};
use crate::reserve::{Disk, Reservation};
use crate::route::Route;

/// The longest a write waits for the evictor's pass to make room for it.
const ROOM_WAIT: Duration = Duration::from_secs(30);

/// When a client whose body could not be spooled is told to try again (`Retry-After`): after a
/// few of the evictor's passes.
pub(super) const RETRY: Duration = Duration::from_secs(10);

/// What a client whose body could not be spooled is told, with a 503.
const NO_ROOM: &str = "service unavailable: no room on the disk for this body; try again later";
/// Why a client's upload was refused before it was spooled ([`cachedaddy_api::Error::Unavailable`]
/// adds `service unavailable:`).
pub(super) const NO_ROOM_FOR_UPLOAD: &str = "no room on the disk for this body; try again later";

/// Whether `space`, less what is reserved on its disk, keeps `mark` bytes free.
fn fits(space: Space, reserved: u64, mark: u64) -> bool {
    space.available.saturating_sub(reserved) >= mark
}

impl Inner {
    /// Room for a blob of `size` bytes on the blob store's disk, or `None`, refused (logged and
    /// counted, the evictor woken). Nothing to reserve where the store measures no room.
    pub(super) async fn room_for_blob(&self, route: &Route, size: u64) -> Option<Reservation> {
        let Ok(Some(_)) = self.blob.space().await else {
            return Some(Reservation::none());
        };
        self.room_on_blob_disk(route, "blob", size).await
    }

    /// Takes room for a fetch's body of `declared` bytes in `spool`, if it declared its length;
    /// `false` when refused, the fetch settled with a 503 to try again later.
    pub(super) async fn spool_room(
        &self,
        flight: &Flight,
        route: &Route,
        spool: &Spool,
        declared: Option<u64>,
    ) -> bool {
        let Some(size) = declared else {
            return true;
        };
        let Some(room) = self.room_for_spool(route, size).await else {
            flight.settle(Settled::NoRoom(NO_ROOM.into()));
            return false;
        };
        spool.hold(room);
        true
    }

    /// Room for a spooled body of `size` bytes on the spool's disk, or `None`, refused.
    pub(super) async fn room_for_spool(&self, route: &Route, size: u64) -> Option<Reservation> {
        let reserved = &self.pins.reserved;
        let blob = self.blob.space().await.ok().flatten();
        let spool = spool_space(self.spool.clone()).await;
        let disk = match (blob, spool) {
            (Some(blob), Some((_, device))) if blob.device == Some(device) => Disk::Blob,
            (_, Some(_)) => Disk::Spool,
            (_, None) => return Some(Reservation::none()),
        };
        if disk == Disk::Blob {
            return self.room_on_blob_disk(route, "spool", size).await;
        }
        let held = reserved.reserve(Disk::Spool, size);
        if let Some((space, _)) = spool
            && !fits(space, reserved.reserved(Disk::Spool), 0)
        {
            drop(held);
            self.no_room(route, "spool", size, space.available);
            return None;
        }
        Some(held)
    }

    /// Reserves `size` bytes on the blob store's disk, waiting for one pass of the evictor when
    /// that leaves less than its mark free.
    async fn room_on_blob_disk(
        &self,
        route: &Route,
        stage: &'static str,
        size: u64,
    ) -> Option<Reservation> {
        let reserved = &self.pins.reserved;
        let held = reserved.reserve(Disk::Blob, size);
        let room = || async {
            let space = self.blob.space().await.ok().flatten();
            space.is_none_or(|space| fits(space, reserved.blob(), reserved.mark()))
        };
        if reserved.room(&self.pins.wake, ROOM_WAIT, room).await {
            return Some(held);
        }
        drop(held);
        let space = self.blob.space().await.ok().flatten();
        let available = space.map_or(0, |space| space.available);
        self.no_room(route, stage, size, available);
        // As a write that found the disk full would: the next pass runs the full-disk round.
        self.pins.disk_full();
        None
    }

    /// A write refused for want of room before it started: logged and counted.
    fn no_room(&self, route: &Route, stage: &'static str, size: u64, available: u64) {
        let reserved = &self.pins.reserved;
        warn!(
            cache = %route.name,
            stage,
            size,
            available,
            reserved = reserved.reserved(if stage == "blob" { Disk::Blob } else { Disk::Spool }),
            mark = reserved.mark(),
            "no room on the disk for this write; it is not stored"
        );
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .writes_refused
            .add(1, &[cache, ecosystem, KeyValue::new("stage", stage)]);
    }

    /// Logs a spool error, or handles it as a full disk.
    pub(super) fn spool_failed(
        &self,
        route: &Route,
        error: &std::io::Error,
        message: &'static str,
    ) {
        if io_full(error) {
            self.disk_full(route, "spool", error);
        } else {
            error!(cache = %route.name, %error, message);
        }
    }

    /// A write found the disk full: logged, counted, and the evictor woken to make room. The
    /// fetch fails; nothing else does.
    pub(super) fn disk_full(
        &self,
        route: &Route,
        stage: &'static str,
        error: &dyn std::fmt::Display,
    ) {
        error!(cache = %route.name, stage, %error, "the disk is full; this fetch is not stored, and eviction runs now");
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .disk_full
            .add(1, &[cache, ecosystem, KeyValue::new("stage", stage)]);
        self.pins.disk_full();
    }

    /// The metadata store refused to record a fetch for want of room on its disk: counted
    /// (`stage` `metadata`), and logged at DEBUG only, since the store logs the episode itself.
    /// The evictor is not woken: the store may be on a disk of its own, which evicting blobs
    /// would not free; where it shares the blobs' disk, their writes fail and wake it.
    pub(super) fn metadata_full(&self, route: &Route, error: &Error) {
        debug!(cache = %route.name, %error, "the metadata store's disk is full; this fetch is not stored");
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .disk_full
            .add(1, &[cache, ecosystem, KeyValue::new("stage", "metadata")]);
    }
}

/// The spool directory's filesystem: its room and device id, or `None` if it cannot be read.
async fn spool_space(dir: PathBuf) -> Option<(Space, u64)> {
    tokio::task::spawn_blocking(move || {
        let stat = rustix::fs::statvfs(&dir).ok()?;
        let device = rustix::fs::stat(&dir).ok()?.st_dev;
        Some((
            Space {
                total: stat.f_blocks.saturating_mul(stat.f_frsize),
                available: stat.f_bavail.saturating_mul(stat.f_frsize),
                device: Some(device),
            },
            device,
        ))
    })
    .await
    .ok()
    .flatten()
}

/// Whether an error is, or was caused by, a full disk or an exhausted quota (`ENOSPC`,
/// `EDQUOT`).
pub(super) fn disk_full(error: &Error) -> bool {
    match error {
        Error::Io(error) => io_full(error),
        Error::Other(error) => io_full(&**error),
        _ => false,
    }
}

/// [`disk_full`] for any error and its causes.
pub(super) fn io_full(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(io) = error.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        {
            return true;
        }
        cause = error.source();
    }
    false
}
