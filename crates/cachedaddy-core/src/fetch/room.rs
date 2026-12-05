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
//!
//! Refused for want of room, a fill's body is not lost to its clients: they fetch it uncached
//! ([`Settled::PassThrough`]), or, for a document the cache rewrites, the fetch keeps it in
//! memory and serves the rewritten document from there. A refusal also closes admission (the
//! evictor's watch reopens it once there is room), and while it is closed a write does not wait
//! for the evictor: the sweep is known not to keep up. Below the free-space floor a write under
//! way stops at its next chunk ([`crate::reserve::BelowFloor`]) and is [`Inner::abandoned`]; a
//! fill's clients get the rest of its body through memory ([`super::tail`]). While admission is
//! closed for `[eviction] capacity`, no blob is stored at all, on any store: the disk's room says
//! nothing of it.

use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{Error, Space};
use opentelemetry::KeyValue;
use tracing::{debug, error, warn};

use super::flight::{Flight, Settled};
use super::spool::Spool;
use super::uncached::passable;
use super::{Inner, Job, attributes};
use crate::reserve::{BelowFloor, Disk, Reservation};
use crate::route::Route;

/// The longest a write waits for the evictor's pass to make room for it.
const ROOM_WAIT: Duration = Duration::from_secs(30);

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
    /// Past `[eviction] capacity` with admission closed (the sweep cannot bring the store back
    /// under it), it is refused whatever room the disk has, measured or not.
    pub(super) async fn room_for_blob(&self, route: &Route, size: u64) -> Option<Reservation> {
        let reserved = &self.pins.reserved;
        if reserved.closed() && reserved.capacity_short() {
            warn!(
                cache = %route.name,
                size,
                "the blob store is at its capacity and the sweep cannot free enough; this write is not stored"
            );
            self.count_refused(route, "blob");
            // As a write refused room on a disk would: the next pass runs the full-disk round.
            self.pins.disk_full();
            return None;
        }
        let Ok(Some(_)) = self.blob.space().await else {
            return Some(Reservation::none());
        };
        self.room_on_blob_disk(route, "blob", size).await
    }

    /// Takes room for a fetch's body of `declared` bytes in `spool`, if it declared its length.
    /// Refused, a document the fetch rewrites is kept in memory instead (its spool's tail, from
    /// byte 0), and `true`; any other body is not spooled at all: `false`, the fetch settled for
    /// its clients to fetch it uncached.
    pub(super) async fn spool_room(
        &self,
        flight: &Flight,
        job: &Job,
        spool: &Spool,
        declared: Option<u64>,
    ) -> bool {
        let Some(size) = declared else {
            return true;
        };
        let Some(room) = self.room_for_spool(&job.route, size).await else {
            if passable(&job.plan) {
                flight.settle(Settled::PassThrough);
                return false;
            }
            spool.keep(0, std::sync::Arc::clone(&self.memory));
            return true;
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
        // Below the floor nothing new is written, whatever the room it measures now.
        let room = || async {
            let space = self.blob.space().await.ok().flatten();
            !reserved.breached()
                && space.is_none_or(|space| fits(space, reserved.blob(), reserved.mark()))
        };
        // While admission is closed, or below the floor, the sweep is known not to keep up: no
        // waiting for it.
        let fits = if reserved.closed() || reserved.breached() {
            room().await
        } else {
            reserved.room(&self.pins.wake, ROOM_WAIT, room).await
        };
        if fits {
            return Some(held);
        }
        drop(held);
        reserved.close();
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
        self.count_refused(route, stage);
    }

    /// Counts a write refused for want of room (`cachedaddy.writes_refused`).
    fn count_refused(&self, route: &Route, stage: &'static str) {
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .writes_refused
            .add(1, &[cache, ecosystem, KeyValue::new("stage", stage)]);
    }

    /// A write under way stopped because the disk fell below its free-space floor: logged and
    /// counted. What it wrote is gone (the blob store removes a put's partial file; a spool,
    /// unlinked, is freed once its last reader is done with it); the fetch is not stored, and
    /// its clients get the rest of the body through memory ([`super::tail`]).
    pub(super) fn abandoned(&self, route: &Route, stage: &'static str) {
        let reserved = &self.pins.reserved;
        warn!(
            cache = %route.name,
            stage,
            floor = reserved.floor(),
            "the disk fell below its free-space floor; this write is abandoned and not stored, its clients served from memory"
        );
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .storage
            .writes_abandoned
            .add(1, &[cache, ecosystem, KeyValue::new("stage", stage)]);
    }

    /// Logs a spool error, or handles it as a full disk.
    pub(super) fn spool_failed(
        &self,
        route: &Route,
        error: &std::io::Error,
        message: &'static str,
    ) {
        if BelowFloor::caused(error) {
            self.abandoned(route, "spool");
        } else if io_full(error) {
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

/// Whether an error is, or was caused by, a write abandoned at the free-space floor.
pub(super) fn below_floor(error: &Error) -> bool {
    match error {
        Error::Io(error) => BelowFloor::caused(error),
        Error::Other(error) => BelowFloor::caused(&**error),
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
