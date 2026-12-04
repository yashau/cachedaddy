//! Room taken ahead: the bytes this process is about to write to a local disk, so the evictor
//! frees room for them before they land, and a write that cannot fit is refused before it starts
//! rather than failing part-way at a full disk (and failing every other write with it).
//!
//! Every blob the fetcher stores has its size known before the first byte (`BlobStore::put`
//! takes it), and so does a spooled body with a `Content-Length`. Each such write takes a
//! [`Reservation`] of its size on its disk, which counts what is still to be written: the bytes
//! are taken off as they pass to the store ([`Reservation::meter`], [`Reservation::wrote`]),
//! since from then on the disk's free space shows them, and the rest when the reservation is
//! dropped. The evictor's sweep counts the reserved bytes as used ([`Reservations::blob`]), so
//! short of room it frees orphans for writes still to come, not only for those that landed.
//!
//! Only disks whose free space is measured have reservations: the filesystem blob store's, and
//! the spool's. An object store (S3) reports no room and needs none; the spool then has a disk
//! of its own, with its own count. One process writes each such disk: the filesystem store and
//! redb are single-node, and replicas share only S3, each spooling on its own disk. So the count
//! of one process is the whole count.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use cachedaddy_api::{ByteStream, Stream};
use tokio::sync::Notify;

/// Which disk a reservation is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disk {
    /// The filesystem blob store's (and the spool's, when it is on the same filesystem).
    Blob,
    /// The spool's, when it is another filesystem than the blob store's (or there is none).
    Spool,
}

/// The bytes reserved on each disk, and the evictor's progress, which writers waiting for
/// room watch.
#[derive(Debug, Default)]
pub(crate) struct Reservations {
    blob: AtomicU64,
    spool: AtomicU64,
    /// The evictor's free-space mark on the blob store's disk, in bytes (0 until a pass has
    /// measured it): reserved writes never cut into it.
    mark: AtomicU64,
    /// Evictor passes started (one at a time, each measuring the room after it starts), and
    /// passes finished, with a wake for each.
    started: AtomicU64,
    passes: AtomicU64,
    passed: Notify,
    /// The last pass was short of room and could not free all it lacked: no orphan it may
    /// delete is left, so waiting for another pass would not help.
    stuck: AtomicBool,
}

impl Reservations {
    fn counter(&self, disk: Disk) -> &AtomicU64 {
        match disk {
            Disk::Blob => &self.blob,
            Disk::Spool => &self.spool,
        }
    }

    /// The bytes reserved on `disk` and not yet written.
    pub(crate) fn reserved(&self, disk: Disk) -> u64 {
        self.counter(disk).load(Ordering::Acquire)
    }

    /// The bytes reserved on the blob store's disk and not yet written, which the sweep counts
    /// as used.
    pub(crate) fn blob(&self) -> u64 {
        self.reserved(Disk::Blob)
    }

    /// The evictor's free-space mark on the blob store's disk, in bytes.
    pub(crate) fn mark(&self) -> u64 {
        self.mark.load(Ordering::Relaxed)
    }

    /// The evictor measured its free-space mark on the blob store's disk.
    pub(crate) fn set_mark(&self, bytes: u64) {
        self.mark.store(bytes, Ordering::Relaxed);
    }

    /// The evictor started a pass; it counts every byte reserved before this.
    pub(crate) fn starting(&self) {
        self.stuck.store(false, Ordering::Release);
        self.started.fetch_add(1, Ordering::AcqRel);
    }

    /// The pass's sweep was short of room and freed less than it lacked.
    pub(crate) fn set_stuck(&self) {
        self.stuck.store(true, Ordering::Release);
    }

    /// The evictor finished a pass.
    pub(crate) fn passed(&self) {
        self.passes.fetch_add(1, Ordering::AcqRel);
        self.passed.notify_waiters();
    }

    /// The passes started so far: a writer that has reserved reads it, and waits with
    /// [`Reservations::pass_after`] for the next pass, which counts its bytes. A pass already
    /// running when it reserved may have measured the room without them.
    pub(crate) fn started(&self) -> u64 {
        self.started.load(Ordering::Acquire)
    }

    fn passes(&self) -> u64 {
        self.passes.load(Ordering::Acquire)
    }

    /// Waits until a pass after the `seen`th has finished, or `limit` passes. Passes run one
    /// at a time, so once more than `seen` have finished, the one after the `seen`th has.
    pub(crate) async fn pass_after(&self, seen: u64, limit: Duration) {
        let wait = async {
            loop {
                let passed = self.passed.notified();
                if self.passes() > seen {
                    return;
                }
                passed.await;
            }
        };
        let _ = tokio::time::timeout(limit, wait).await;
    }

    /// Waits for room as `fits` sees it: while it does not fit, wakes the evictor (`wake`) and
    /// waits for a pass that started after the check, which counts what the caller reserved,
    /// then checks again. Other writers reserve while a pass frees room for the ones it counted,
    /// so one pass may not be enough; `false` once `limit` has passed, or once a pass could not
    /// free all it lacked (the next would not either).
    pub(crate) async fn room<F, Fits>(&self, wake: &Notify, limit: Duration, mut fits: F) -> bool
    where
        F: FnMut() -> Fits,
        Fits: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if fits().await {
                return true;
            }
            let seen = self.started();
            wake.notify_one();
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.pass_after(seen, left).await;
            if self.passes() <= seen || self.stuck.load(Ordering::Acquire) {
                return fits().await;
            }
        }
    }

    /// Reserves `bytes` on `disk`.
    pub(crate) fn reserve(self: &Arc<Self>, disk: Disk, bytes: u64) -> Reservation {
        self.counter(disk).fetch_add(bytes, Ordering::AcqRel);
        Reservation {
            held: Some((Arc::clone(self), disk)),
            left: Arc::new(AtomicU64::new(bytes)),
        }
    }
}

/// Bytes reserved on a disk and not yet written, given back as they are written and the rest
/// when dropped. [`Reservation::none`] holds nothing (a disk whose room is not measured).
#[derive(Debug)]
pub(crate) struct Reservation {
    held: Option<(Arc<Reservations>, Disk)>,
    left: Arc<AtomicU64>,
}

impl Reservation {
    /// A reservation of nothing.
    pub(crate) fn none() -> Self {
        Self {
            held: None,
            left: Arc::new(AtomicU64::new(0)),
        }
    }

    /// `bytes` were written: they are on the disk now, so no longer reserved.
    pub(crate) fn wrote(&self, bytes: u64) {
        give_back(self.held.as_ref(), &self.left, bytes);
    }

    /// `body`, giving back each chunk's bytes as the store takes it.
    pub(crate) fn meter(&self, body: ByteStream) -> ByteStream {
        let Some(held) = self.held.clone() else {
            return body;
        };
        ByteStream::new(Metered {
            body,
            held,
            left: Arc::clone(&self.left),
        })
    }
}

/// A body whose chunks are given back off a reservation as they pass.
struct Metered {
    body: ByteStream,
    held: (Arc<Reservations>, Disk),
    left: Arc<AtomicU64>,
}

impl Stream for Metered {
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = Pin::new(&mut self.body).poll_next(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &polled {
            give_back(Some(&self.held), &self.left, chunk.len() as u64);
        }
        polled
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.body.size_hint()
    }
}

/// Takes up to `bytes` off what `left` still reserves, and off its disk's count.
fn give_back(held: Option<&(Arc<Reservations>, Disk)>, left: &AtomicU64, bytes: u64) {
    let Some((reservations, disk)) = held else {
        return;
    };
    let taken = left
        .try_update(Ordering::AcqRel, Ordering::Acquire, |now| {
            Some(now.saturating_sub(bytes))
        })
        .map_or(0, |before| before.min(bytes));
    reservations
        .counter(*disk)
        .fetch_sub(taken, Ordering::AcqRel);
}

impl Drop for Reservation {
    fn drop(&mut self) {
        give_back(self.held.as_ref(), &self.left, u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_counts_what_is_left_to_write_and_nothing_once_dropped() {
        let reservations = Arc::new(Reservations::default());
        let first = reservations.reserve(Disk::Blob, 100);
        let second = reservations.reserve(Disk::Blob, 50);
        let spool = reservations.reserve(Disk::Spool, 7);
        assert_eq!(
            (reservations.blob(), reservations.reserved(Disk::Spool)),
            (150, 7)
        );
        first.wrote(30);
        assert_eq!(reservations.blob(), 120);
        // More written than reserved gives back only what was reserved.
        second.wrote(80);
        assert_eq!(reservations.blob(), 70);
        drop(first);
        drop(second);
        drop(spool);
        assert_eq!(
            (reservations.blob(), reservations.reserved(Disk::Spool)),
            (0, 0)
        );
        let none = Reservation::none();
        none.wrote(5);
        drop(none);
        assert_eq!(reservations.blob(), 0);
    }

    /// A pass already running when a writer reserved may have measured the room without its
    /// bytes, so its end does not answer the writer; the next pass's does.
    #[tokio::test]
    async fn a_writer_waits_for_a_pass_that_started_after_it_reserved() {
        let reservations = Arc::new(Reservations::default());
        reservations.starting();
        let _write = reservations.reserve(Disk::Blob, 100);
        let seen = reservations.started();
        let waiting = Arc::clone(&reservations);
        let wait = tokio::spawn(async move {
            waiting.pass_after(seen, Duration::from_secs(60)).await;
        });
        tokio::task::yield_now().await;
        reservations.passed();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!wait.is_finished(), "the running pass's end answered it");
        reservations.starting();
        reservations.passed();
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("the next pass's end answers it")
            .unwrap();
    }

    /// Writers reserve while a pass frees room for those it counted, so a writer still short
    /// after a pass that freed all it lacked waits for another; once a pass could not, it gives
    /// up at once rather than at its limit.
    #[tokio::test]
    async fn a_writer_waits_for_passes_while_they_free_room_and_not_once_they_cannot() {
        let reservations = Arc::new(Reservations::default());
        let fits = Arc::new(AtomicBool::new(false));
        let writer = |reservations: &Arc<Reservations>, fits: &Arc<AtomicBool>| {
            let (reservations, fits) = (Arc::clone(reservations), Arc::clone(fits));
            tokio::spawn(async move {
                let wake = Notify::new();
                let check = || std::future::ready(fits.load(Ordering::SeqCst));
                reservations
                    .room(&wake, Duration::from_secs(60), check)
                    .await
            })
        };
        let settle = async || {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        };
        let waiting = writer(&reservations, &fits);
        settle().await;
        // A pass that freed what it lacked, and still no room: others reserved meanwhile.
        reservations.starting();
        reservations.passed();
        settle().await;
        assert!(!waiting.is_finished(), "refused after one pass");
        fits.store(true, Ordering::SeqCst);
        reservations.starting();
        reservations.passed();
        assert!(waiting.await.unwrap(), "room after the second pass");

        fits.store(false, Ordering::SeqCst);
        let refused = writer(&reservations, &fits);
        settle().await;
        reservations.starting();
        reservations.set_stuck();
        reservations.passed();
        let answer = tokio::time::timeout(Duration::from_secs(5), refused).await;
        assert!(
            !answer
                .expect("refused once a pass could not free enough")
                .unwrap()
        );
    }
}
