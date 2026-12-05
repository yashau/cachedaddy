//! A spool's tail in memory (the docs, *Never full*). When the blob store's disk falls below
//! its free-space floor while a body is being spooled, the spool stops growing on the disk: the
//! rest of the body is passed on through memory instead, so no client of the fetch is cut off,
//! and the fetch is not stored.
//!
//! A tail that is *relayed* (a body streamed to waiting clients) holds at most [`RELAY`] bytes:
//! what every reader has passed is dropped once more than that is held, and the fetch waits for
//! its slowest reader beyond it, as a proxy that stores nothing would. A reader that has read
//! nothing for [`STALL`] while the fetch waits on it is cut off, so one stalled client cannot
//! hold up the others for ever. A reader that joins once bytes have been dropped cannot be
//! served from the spool ([`Tail::join`]): it is served uncached instead.
//!
//! A tail that is *kept* (a document read whole once it has arrived, to be rewritten) drops
//! nothing; its bytes are held from the memory cap as they arrive.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;
use tracing::warn;

use super::memory::{Memory, Reservation};

/// The most a relayed tail holds.
pub(crate) const RELAY: u64 = 4 << 20;

/// How long a relayed tail waits on a reader that reads nothing before it cuts it off.
const STALL: Duration = Duration::from_secs(30);

/// The bytes of a spool past what its disk holds, and where each of its readers is.
#[derive(Debug, Default)]
pub(crate) struct Tail {
    state: Mutex<State>,
    /// A reader moved on or left, or bytes arrived.
    moved: Notify,
}

#[derive(Debug, Default)]
struct State {
    /// Where the bytes on the disk end and the tail begins; `None` while the spool is on disk.
    from: Option<u64>,
    /// The memory cap, for a kept tail's bytes; `None` for a relayed one.
    memory: Option<Arc<Memory>>,
    /// The offset of the first byte held.
    start: u64,
    chunks: VecDeque<Bytes>,
    /// Bytes in `chunks`.
    held: u64,
    /// Each reader's offset; `None` once it was cut off.
    readers: HashMap<u64, Option<u64>>,
    next_reader: u64,
    /// The memory a kept tail holds, and a relayed one's [`RELAY`].
    reserved: Vec<Reservation>,
}

impl State {
    /// The offset past the last byte held.
    fn end(&self) -> u64 {
        self.start + self.held
    }

    /// The offset of the slowest reader still reading.
    fn slowest(&self) -> u64 {
        self.readers
            .values()
            .filter_map(|offset| *offset)
            .min()
            .unwrap_or(u64::MAX)
    }

    /// Drops what every reader has passed while more than [`RELAY`] is held.
    fn trim(&mut self) {
        if self.memory.is_some() {
            return;
        }
        let slowest = self.slowest();
        while self.held > RELAY {
            let Some(front) = self.chunks.front() else {
                break;
            };
            let len = front.len() as u64;
            if self.start + len > slowest {
                break;
            }
            self.chunks.pop_front();
            self.start += len;
            self.held -= len;
        }
    }
}

impl Tail {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where the tail begins, once the spool has one.
    pub(crate) fn from(&self) -> Option<u64> {
        self.lock().from
    }

    /// Begins the tail at `at`, the bytes on the disk: relayed with `reserved` ([`RELAY`] of
    /// the memory cap), or kept, each byte held from `memory` as it arrives. Once only.
    pub(crate) fn begin(&self, at: u64, kept: Option<Arc<Memory>>, reserved: Option<Reservation>) {
        let mut state = self.lock();
        if state.from.is_some() {
            return;
        }
        state.from = Some(at);
        state.start = at;
        state.memory = kept;
        state.reserved.extend(reserved);
    }

    /// A new reader, from byte 0; `None` once bytes it would need were dropped.
    pub(crate) fn join(&self) -> Option<u64> {
        let mut state = self.lock();
        if state.from.is_some_and(|from| state.start > from) {
            return None;
        }
        let id = state.next_reader;
        state.next_reader += 1;
        state.readers.insert(id, Some(0));
        Some(id)
    }

    /// Reader `id` has read up to `offset`; an error if it was cut off.
    pub(crate) fn at(&self, id: u64, offset: u64) -> io::Result<()> {
        let mut state = self.lock();
        let relaying = state.from.is_some();
        match state.readers.get_mut(&id) {
            Some(Some(at)) => {
                *at = offset;
                drop(state);
                if relaying {
                    self.moved.notify_waiters();
                }
                Ok(())
            }
            _ => Err(cut_off()),
        }
    }

    /// Reader `id` is gone.
    pub(crate) fn leave(&self, id: u64) {
        self.lock().readers.remove(&id);
        self.moved.notify_waiters();
    }

    /// Adds `chunk`, the bytes at `offset`: what the tail holds already is skipped (a body
    /// fetched again from its start), and a gap is an error. A relayed tail then waits while
    /// it holds more than [`RELAY`] that its slowest reader still needs.
    pub(crate) async fn push(&self, offset: u64, chunk: Bytes) -> io::Result<()> {
        let memory = {
            let state = self.lock();
            let end = state.end();
            if offset > end {
                return Err(io::Error::other(
                    "a spool's tail cannot take bytes past a gap",
                ));
            }
            if offset + chunk.len() as u64 <= end {
                return Ok(());
            }
            state.memory.clone()
        };
        let mut reservation = None;
        if let Some(memory) = memory {
            reservation =
                Some(memory.reserve(chunk.len() as u64).await.ok_or_else(|| {
                    io::Error::other("the memory cap has no room for this document")
                })?);
        }
        {
            let mut state = self.lock();
            let end = state.end();
            let skip = usize::try_from(end.saturating_sub(offset)).unwrap_or(usize::MAX);
            if skip < chunk.len() {
                let chunk = chunk.slice(skip..);
                state.held += chunk.len() as u64;
                state.chunks.push_back(chunk);
                state.reserved.extend(reservation);
            }
        }
        self.moved.notify_waiters();
        loop {
            let moved = self.moved.notified();
            {
                let mut state = self.lock();
                state.trim();
                if state.memory.is_some() || state.held <= RELAY {
                    return Ok(());
                }
            }
            if tokio::time::timeout(STALL, moved).await.is_err() {
                self.cut_off_slowest();
            }
        }
    }

    /// Cuts off the readers at the slowest offset: they read nothing for [`STALL`].
    fn cut_off_slowest(&self) {
        let mut state = self.lock();
        let slowest = state.slowest();
        let mut cut = 0;
        for offset in state.readers.values_mut() {
            if *offset == Some(slowest) {
                *offset = None;
                cut += 1;
            }
        }
        drop(state);
        warn!(
            readers = cut,
            "a client read nothing of an uncached body for {STALL:?}; it is cut off"
        );
    }

    /// Up to `limit` bytes at `offset`, at most one chunk's worth; an error if they were
    /// dropped or have not arrived.
    pub(crate) fn read(&self, offset: u64, limit: u64) -> io::Result<Bytes> {
        let state = self.lock();
        if offset < state.start {
            return Err(cut_off());
        }
        let mut at = state.start;
        for chunk in &state.chunks {
            let len = chunk.len() as u64;
            if offset < at + len {
                let from = usize::try_from(offset - at).unwrap_or(0);
                let to = usize::try_from((offset - at).saturating_add(limit).min(len))
                    .unwrap_or(chunk.len());
                return Ok(chunk.slice(from..to));
            }
            at += len;
        }
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the spool is shorter than written",
        ))
    }
}

fn cut_off() -> io::Error {
    io::Error::other("this client fell too far behind an uncached body and was cut off")
}

#[cfg(test)]
#[path = "tests/tail.rs"]
mod tests;
