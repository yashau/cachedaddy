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
//! A store that reports no room (S3) has nothing to watch.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tracing::{info, warn};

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
        let Ok(Some(space)) = self.blob.space().await else {
            return;
        };
        let (floor, mark) = self.settings.floor_and_mark(space.total);
        let breached = space.available < floor;
        reserved.set_floor(floor, breached);
        reserved.set_mark(mark);
        let room = space.available.saturating_sub(reserved.blob());
        if room < mark {
            self.pins.wake.notify_one();
            if breached || reserved.stuck() {
                reserved.close();
            }
        }
        match (*closed_at, reserved.closed()) {
            (None, true) => {
                *closed_at = Some(Instant::now());
                self.metrics.admission_closed.add(1, &[]);
                warn!(
                    available = space.available,
                    reserved = reserved.blob(),
                    mark,
                    floor,
                    "the blob store's disk is short of room and the sweep cannot free enough: no new write starts, and misses are passed through uncached, until there is room again"
                );
            }
            (Some(at), true) if room >= mark && !breached && at.elapsed() >= EPISODE_MIN => {
                let passed = reserved.open();
                *closed_at = None;
                info!(
                    available = space.available,
                    passed_uncached = passed,
                    closed_for = ?at.elapsed(),
                    "the blob store's disk has room again: writes start again"
                );
            }
            // Opened elsewhere (a test), or still closed.
            (Some(_), false) => *closed_at = None,
            _ => {}
        }
    }
}
