//! CPU-heavy work on whole documents (design.md, *The fetcher*, *Heavy work*): a rewrite, a
//! minimum release age's filter, a checksum document's scan, a dependency's resolution, the
//! digest of a document made in memory and the codings derived from it.
//!
//! None of it runs on the runtime's workers, which serve every other request: a 40 MB packument
//! hashed or scanned in one poll holds up whatever else waits on that worker for as long. It
//! runs on the blocking pool, once per fetch (never on a hit: hits stream stored bytes). Work on
//! a document of at least [`BIG`] bytes takes one of a few slots first (half the CPUs, at least
//! one), queued in order, so a burst of big documents (a dozen cold packuments of a popular
//! release) cannot take every CPU from the runtime, nor hold a document's memory each at once.
//! Smaller documents take milliseconds and go straight to the pool, never queued behind a big one.

use std::future::Future;
use std::io;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::stream::unfold;
use bytes::{Bytes, BytesMut};
use cachedaddy_api::{ByteStream, Digest, Error, Result};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinError;

use super::Inner;
use super::memory::{Memory, Reservation};
use super::stream::next;

/// The size from which a document's work is queued for a slot. Below it a rewrite or a coding
/// takes a few milliseconds.
pub(super) const BIG: u64 = 1 << 20;

/// The largest chunk a document made in memory is handed to a store in: a store hashes what it
/// writes as it goes, a chunk per poll.
const CHUNK: usize = 256 * 1024;

/// The slots for work on big documents.
#[derive(Debug)]
pub(super) struct Heavy {
    slots: Semaphore,
    /// How many pieces of work have run: a hit must start none.
    #[cfg(test)]
    pub(super) runs: AtomicU64,
    /// The longest a poll of a fetch or a request held its thread, in nanoseconds of CPU time.
    #[cfg(test)]
    pub(super) longest_poll: AtomicU64,
}

impl Heavy {
    pub(super) fn new() -> Self {
        Self {
            slots: Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)),
            ),
            #[cfg(test)]
            runs: AtomicU64::new(0),
            #[cfg(test)]
            longest_poll: AtomicU64::new(0),
        }
    }

    /// A slot for work on a document of `size` bytes, waited for in turn; `None` (no wait) for
    /// a small one.
    pub(super) async fn slot(&self, size: u64) -> Option<SemaphorePermit<'_>> {
        #[cfg(test)]
        self.runs.fetch_add(1, Ordering::Relaxed);
        if size < BIG {
            return None;
        }
        // Never closed.
        self.slots.acquire().await.ok()
    }

    /// Runs `work` on a document of `size` bytes on the blocking pool, in a slot if it is big.
    pub(super) async fn run<T: Send + 'static>(
        &self,
        size: u64,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> std::result::Result<T, JoinError> {
        let _slot = self.slot(size).await;
        tokio::task::spawn_blocking(work).await
    }

    /// The SHA-256 digest of `bytes`, a document made in memory.
    pub(super) async fn digest(&self, bytes: &Bytes) -> std::result::Result<Digest, JoinError> {
        let bytes = bytes.clone();
        self.run(bytes.len() as u64, move || {
            Digest::from_bytes(Sha256::digest(&bytes).into())
        })
        .await
    }
}

/// `bytes` as a body, in chunks of at most [`CHUNK`] (slices of the one buffer, no copy), each
/// after the first a poll of its own: a store's file write can be done by the time it is polled
/// again, so a consumer that hashes as it writes would otherwise hash on (up to the runtime's
/// budget of 128 ready operations, 32 MiB) in one poll.
pub(super) fn chunked(bytes: Bytes) -> ByteStream {
    unfold(
        (bytes, true),
        |(mut rest, first): (Bytes, bool)| async move {
            if rest.is_empty() {
                return None;
            }
            if !first {
                tokio::task::yield_now().await;
            }
            let chunk = rest.split_to(rest.len().min(CHUNK));
            Some((Ok(chunk), (rest, false)))
        },
    )
}

/// Frees `bytes` on the blocking pool if it is a big document's last reference: freeing tens of
/// megabytes hands their pages back to the kernel, milliseconds of a runtime worker's time.
pub(super) fn discard(bytes: Bytes) {
    if bytes.len() as u64 >= BIG && tokio::runtime::Handle::try_current().is_ok() {
        drop(tokio::task::spawn_blocking(move || drop(bytes)));
    }
}

/// Why [`read_whole`] stopped.
#[derive(Debug)]
pub(super) enum Unread {
    /// The body failed as it was read (or decoded).
    Body(io::Error),
    /// The document cannot fit in the memory cap at `factor` times its size.
    TooLarge(u64),
}

/// Reads `body` whole, holding `factor` times its length from the memory cap as it grows (the
/// room the work on it needs). What does not fit at once is waited for, all of it, with nothing
/// held meanwhile, so two readers each holding part of the cap never wait on each other.
pub(super) async fn read_whole(
    memory: &Arc<Memory>,
    mut body: ByteStream,
    expected: u64,
    factor: u64,
) -> std::result::Result<(Bytes, Vec<Reservation>), Unread> {
    let mut held = Vec::new();
    let mut reserved = 0u64;
    let mut whole = BytesMut::with_capacity(usize::try_from(expected).unwrap_or(0));
    while let Some(chunk) = next(&mut body).await {
        let chunk = chunk.map_err(Unread::Body)?;
        let needed = ((whole.len() + chunk.len()) as u64).saturating_mul(factor);
        if needed > reserved {
            let more = (needed - reserved).max(expected.saturating_mul(factor));
            if let Some(reservation) = memory.try_reserve(more) {
                held.push(reservation);
                reserved += more;
            } else {
                let total = reserved + more;
                held.clear();
                let Some(reservation) = memory.reserve(total).await else {
                    return Err(Unread::TooLarge(whole.len() as u64));
                };
                held.push(reservation);
                reserved = total;
            }
        }
        whole.extend_from_slice(&chunk);
    }
    Ok((whole.freeze(), held))
}

/// `future` as it is; in tests, with its longest poll recorded in `inner`'s [`Heavy`].
#[cfg(not(test))]
pub(super) fn timed<F: Future>(_inner: &Arc<Inner>, future: F) -> F {
    future
}

/// `future` as it is; in tests, with its longest poll recorded in `inner`'s [`Heavy`].
#[cfg(test)]
pub(super) fn timed<F: Future>(inner: &Arc<Inner>, future: F) -> Timed<F> {
    Timed {
        future: Box::pin(future),
        inner: Arc::clone(inner),
    }
}

/// A future whose polls are timed in the CPU time of their thread.
#[cfg(test)]
pub(super) struct Timed<F> {
    future: std::pin::Pin<Box<F>>,
    inner: Arc<Inner>,
}

#[cfg(test)]
impl<F: Future> Future for Timed<F> {
    type Output = F::Output;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<F::Output> {
        use rustix::time::{ClockId, clock_gettime};
        let cpu = || {
            let at = clock_gettime(ClockId::ThreadCPUTime);
            u64::try_from(at.tv_sec).unwrap_or(0) * 1_000_000_000
                + u64::try_from(at.tv_nsec).unwrap_or(0)
        };
        let start = cpu();
        let polled = self.future.as_mut().poll(cx);
        let spent = cpu().saturating_sub(start);
        self.inner
            .heavy
            .longest_poll
            .fetch_max(spent, Ordering::Relaxed);
        polled
    }
}

impl Inner {
    /// [`Heavy::digest`], its failure an error.
    pub(super) async fn document_digest(&self, bytes: &Bytes) -> Result<Digest> {
        self.heavy
            .digest(bytes)
            .await
            .map_err(|error| Error::Other(format!("hashing a document failed: {error}").into()))
    }
}

#[cfg(test)]
#[path = "tests/heavy.rs"]
mod tests;
