//! The watch on the blob store's disk (the docs, *Sizing the disk*, *Never full*): several times
//! a second it measures the filesystem's room (`BlobStore::space`, `statvfs` on a filesystem),
//! so cachedaddy never fills it, whatever else does.
//!
//! - **Below the mark** (`free_space_low`, counting what writes under way have reserved as used)
//!   it wakes the evictor, so the sweep frees orphans even when no commit comes to wake it.
//! - **Admission closes** when the sweep cannot hold the mark: a pass was short of room and
//!   could not free all it lacked, a write was refused for room, or the disk fell below the
//!   floor. While it is closed no new write starts: misses are passed through to their clients
//!   uncached, a write that needs room is refused at once. It is logged once per episode and
//!   counted (`cachedaddy.admission.closed`).
//! - **The floor** (`free_space_min`, below the mark): under it, writes under way stop at their
//!   next chunk and their partial files go at once ([`crate::reserve::BelowFloor`]).
//! - **Admission reopens** by itself once the room is back at the mark and above the floor, and
//!   has been closed for at least [`EPISODE_MIN`], so it does not flap.
//!
//! **`capacity`** (`[eviction] capacity`) feeds admission the same way. The store's room is then
//! also the capacity less every stored blob's bytes (`MetadataStore::total_size`, orphans
//! included, as the sweep counts it), with its own mark and floor (`free_space_low` and
//! `free_space_min` of the capacity). Below that mark the watch wakes the evictor, whose sweep
//! frees orphans for it; when the sweep cannot hold the mark, or the store is past that floor,
//! admission closes until both are back. Past the capacity a write under way goes on (stopping
//! writes under way is for the disk's own floor), but while admission is closed no new blob is
//! stored ([`crate::reserve::Reservations::capacity_short`]). This is what closes admission for
//! a store that reports no room (S3 with a quota); with neither room nor a capacity there is
//! nothing to watch.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::ByteSize;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::Inner;

/// How often the watch measures the disk's room.
pub(super) const WATCH_EVERY: Duration = Duration::from_millis(250);

/// The least time admission stays closed once it has closed.
const EPISODE_MIN: Duration = Duration::from_secs(2);

impl Inner {
    /// Measures the room every [`WATCH_EVERY`] until the evictor stops.
    pub(super) async fn watch(self: Arc<Self>) {
        let mut closed_at: Option<Instant> = None;
        loop {
            tokio::select! {
                () = tokio::time::sleep(WATCH_EVERY) => {}
                () = self.stop.notified() => return,
            }
            self.watch_once(&mut closed_at).await;
        }
    }

    /// One measurement: the floor and admission as the room now says. `closed_at` is when this
    /// watch saw admission close, if it is closed.
    pub(super) async fn watch_once(&self, closed_at: &mut Option<Instant>) {
        let reserved = &self.pins.reserved;
        let disk = self.disk_room().await;
        let capacity = self.capacity_room().await;
        reserved.set_capacity_short(capacity.is_some_and(|c| c.room < c.mark));
        let rooms: Vec<Measured> = disk.into_iter().chain(capacity).collect();
        if rooms.is_empty() {
            return;
        }
        let short = rooms.iter().find(|r| r.room < r.mark);
        let breached = rooms.iter().any(|r| r.breached);
        if short.is_some() {
            self.pins.wake.notify_one();
            if breached || reserved.stuck() {
                reserved.close();
            }
        }
        match (*closed_at, reserved.closed()) {
            (None, true) => {
                *closed_at = Some(Instant::now());
                self.metrics.admission_closed.add(1, &[]);
                // Closed by a refused write, the room may be at the mark already.
                let Measured {
                    of,
                    room,
                    mark,
                    floor,
                    ..
                } = *short.unwrap_or(&rooms[0]);
                warn!(
                    of,
                    room,
                    reserved = reserved.blob(),
                    mark,
                    floor,
                    "the blob store is short of room and the sweep cannot free enough: no new write starts, and misses are passed through uncached, until there is room again"
                );
            }
            (Some(at), true) if short.is_none() && !breached && at.elapsed() >= EPISODE_MIN => {
                let passed = reserved.open();
                *closed_at = None;
                info!(
                    passed_uncached = passed,
                    closed_for = ?at.elapsed(),
                    "the blob store has room again: writes start again"
                );
            }
            // Opened elsewhere (a test), or still closed.
            (Some(_), false) => *closed_at = None,
            _ => {}
        }
    }

    /// The room on the blob store's disk, if it reports it: its free space less what writes
    /// under way have reserved, against the mark and floor of its size, which this also sets
    /// for writers.
    async fn disk_room(&self) -> Option<Measured> {
        let reserved = &self.pins.reserved;
        let Ok(Some(space)) = self.blob.space().await else {
            return None;
        };
        let (floor, mark) = self.settings.floor_and_mark(space.total);
        let breached = space.available < floor;
        reserved.set_floor(floor, breached);
        reserved.set_mark(mark);
        Some(Measured {
            of: "disk",
            room: space.available.saturating_sub(reserved.blob()),
            mark,
            floor,
            breached,
        })
    }

    /// The room within `capacity`, if it is set: the capacity less every stored blob's bytes,
    /// orphans included, as the sweep counts it, against the mark and floor of the capacity.
    async fn capacity_room(&self) -> Option<Measured> {
        let ByteSize(capacity) = self.settings.capacity?;
        let stored = match self.metadata.total_size().await {
            Ok(stored) => stored,
            Err(error) => {
                debug!(%error, "cannot read what the blob store holds; its capacity is not checked this time");
                return None;
            }
        };
        let (floor, mark) = self.settings.floor_and_mark(capacity);
        let room = capacity.saturating_sub(stored);
        Some(Measured {
            of: "capacity",
            room,
            mark,
            floor,
            breached: room < floor,
        })
    }
}

/// One measure of the blob store's room.
#[derive(Debug, Clone, Copy)]
struct Measured {
    /// What it is measured against: `disk` or `capacity`.
    of: &'static str,
    /// The room left, less what is reserved on a disk.
    room: u64,
    mark: u64,
    floor: u64,
    /// Below the floor.
    breached: bool,
}
