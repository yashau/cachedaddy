//! stdout for the JSON lines, written by a thread of its own: a request's thread copies its line
//! into a shared buffer, and the writer takes what gathered in one `write`. The first line into
//! an empty buffer wakes the writer, which lets more join it for up to [`GATHER`] (or until
//! [`BATCH`] bytes are waiting) before it writes them: busy, a system call carries hundreds of
//! lines instead of one each, and the lines that join cost a request no system call at all. A line
//! reaches stdout at most [`GATHER`] after it is logged.
//!
//! The buffer is bounded. When the reader of stdout falls that far behind, a line that finds it
//! full is dropped and counted (`[log] overflow = "drop"`, the default), so a request never waits
//! for the reader; a line at `error` waits all the same, as every line does with `"wait"`. Once
//! the writer takes a buffer that did not fill, one line saying how many were dropped since the
//! last such line goes out ahead of it (the docs, *Observability*). Dropping the [`Flush`] writes
//! what is left, reports what is still unreported, and stops the thread; anything logged after
//! that is written directly.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;

use crate::config::LogOverflow;

/// How much the buffer holds before a line is dropped, or waits for the writer.
const BUFFER: usize = 1024 * 1024;
/// How much makes the writer write without waiting out [`GATHER`].
const BATCH: usize = 64 * 1024;
/// How long the writer waits for more lines to join the first.
const GATHER: Duration = Duration::from_millis(10);

/// When the writer writes, and what a line does when the buffer is full.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The buffer's size: a line is dropped, or waits, while it holds this much.
    bound: usize,
    batch: usize,
    gather: Duration,
    overflow: LogOverflow,
}

/// The `MakeWriter` of stdout's JSON layer.
#[derive(Clone, Debug)]
pub(crate) struct Out {
    shared: Arc<Shared>,
}

/// Writes what is still buffered and stops the writer, when dropped.
#[derive(Debug)]
#[must_use = "dropping it stops the writer"]
pub struct Flush {
    shared: Arc<Shared>,
    writer: Option<JoinHandle<()>>,
}

struct Shared {
    state: Mutex<State>,
    /// Lines are waiting, or the writer is to stop.
    ready: Condvar,
    /// The writer took the buffer.
    room: Condvar,
    limits: Limits,
    /// Where lines go once the writer has stopped.
    direct: Mutex<Box<dyn Write + Send>>,
    /// Lines dropped since the start, for `cachedaddy.log.dropped`.
    dropped: AtomicU64,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct State {
    lines: Vec<u8>,
    stopped: bool,
    /// Lines dropped since the last line that reported them.
    unreported: u64,
}

impl Out {
    /// stdout, through a thread named `log-writer`; a line that finds the buffer full does as
    /// `overflow` says.
    pub(crate) fn stdout(overflow: LogOverflow) -> io::Result<(Self, Flush)> {
        let limits = Limits {
            bound: BUFFER,
            batch: BATCH,
            gather: GATHER,
            overflow,
        };
        Self::new(Box::new(io::stdout()), Box::new(io::stdout()), limits)
    }

    /// Lines to `sink` through the writer, to `direct` once it has stopped.
    fn new(
        mut sink: Box<dyn Write + Send>,
        direct: Box<dyn Write + Send>,
        limits: Limits,
    ) -> io::Result<(Self, Flush)> {
        // Both buffers hold a batch from the start, so a line is copied into room that is
        // already there: grown as lines arrive, the buffer was reallocated (and copied) a number
        // of times that depended on how many lines a gather happened to take, which the clock
        // decides.
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                lines: Vec::with_capacity(limits.batch),
                stopped: false,
                unreported: 0,
            }),
            ready: Condvar::new(),
            room: Condvar::new(),
            limits,
            direct: Mutex::new(direct),
            dropped: AtomicU64::new(0),
        });
        let writer = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("log-writer".to_owned())
                .spawn(move || shared.write(&mut *sink))?
        };
        Ok((
            Self {
                shared: Arc::clone(&shared),
            },
            Flush {
                shared,
                writer: Some(writer),
            },
        ))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that panicked while holding it left whole lines behind: nothing half-done.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// The writer: takes what gathered and writes it, until stopped, empty and every dropped
    /// line reported.
    fn write(&self, sink: &mut dyn Write) {
        let Limits {
            bound,
            batch,
            gather,
            ..
        } = self.limits;
        let mut taken = Vec::with_capacity(batch);
        loop {
            let mut state = lock(&self.state);
            while state.lines.is_empty() && !state.stopped {
                state = self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.lines.is_empty() && state.unreported == 0 {
                return;
            }
            let (mut state, _) = self
                .ready
                .wait_timeout_while(state, gather, |state| {
                    !state.stopped && state.lines.len() < batch
                })
                .unwrap_or_else(PoisonError::into_inner);
            // The reader has caught up when the buffer did not fill since it was last taken (a
            // line is dropped only from a full one), or at the end.
            let unreported = if state.stopped || state.lines.len() < bound {
                std::mem::take(&mut state.unreported)
            } else {
                0
            };
            std::mem::swap(&mut state.lines, &mut taken);
            drop(state);
            self.room.notify_all();
            // A line stdout refused is lost, as it is when written directly; the next ones are
            // still tried.
            if unreported > 0 {
                let _ = sink.write_all(&super::json::dropped(unreported));
            }
            let _ = sink.write_all(&taken).and_then(|()| sink.flush());
            taken.clear();
        }
    }

    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.ready.notify_all();
    }
}

impl Flush {
    /// The count of lines dropped, to read while the writer runs.
    #[must_use]
    pub fn dropped(&self) -> Dropped {
        Dropped {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// How many lines stdout's writer dropped since the start (`cachedaddy.log.dropped`).
#[derive(Debug, Clone)]
pub struct Dropped {
    shared: Arc<Shared>,
}

impl Dropped {
    /// The lines dropped so far.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for Flush {
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// stdout as the log layer writes to it: through the writer thread (JSON lines), or directly.
#[derive(Clone, Debug)]
pub(crate) enum Stdout {
    Gathered(Out),
    Direct,
}

/// A line's writer for [`Stdout`].
#[derive(Debug)]
pub(crate) enum StdoutLine<'a> {
    Gathered(Line<'a>),
    Direct(io::Stdout),
}

impl<'a> MakeWriter<'a> for Stdout {
    type Writer = StdoutLine<'a>;

    fn make_writer(&'a self) -> StdoutLine<'a> {
        match self {
            Self::Gathered(out) => StdoutLine::Gathered(out.make_writer()),
            Self::Direct => StdoutLine::Direct(io::stdout()),
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> StdoutLine<'a> {
        match self {
            Self::Gathered(out) => StdoutLine::Gathered(out.make_writer_for(meta)),
            Self::Direct => StdoutLine::Direct(io::stdout()),
        }
    }
}

impl Write for StdoutLine<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Gathered(line) => line.write(bytes),
            Self::Direct(stdout) => stdout.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Gathered(line) => line.flush(),
            Self::Direct(stdout) => stdout.flush(),
        }
    }
}

/// One line's writer.
#[derive(Debug)]
pub(crate) struct Line<'a> {
    shared: &'a Shared,
    /// Whether it waits for room in a full buffer rather than being dropped.
    wait: bool,
}

impl<'a> MakeWriter<'a> for Out {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Line<'a> {
        Line {
            shared: &self.shared,
            wait: self.shared.limits.overflow == LogOverflow::Wait,
        }
    }

    /// A line at `error` waits even with `overflow = "drop"`: errors are few, and the one a
    /// process stops on is the line most worth keeping. The access lines are at `info`.
    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Line<'a> {
        Line {
            shared: &self.shared,
            wait: self.shared.limits.overflow == LogOverflow::Wait || *meta.level() == Level::ERROR,
        }
    }
}

impl Write for Line<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let shared = self.shared;
        let Limits { bound, batch, .. } = shared.limits;
        let mut state = lock(&shared.state);
        while !state.stopped && !state.lines.is_empty() && state.lines.len() >= bound {
            if !self.wait {
                state.unreported += 1;
                drop(state);
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                return Ok(bytes.len());
            }
            state = shared
                .room
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if state.stopped {
            drop(state);
            return lock(&shared.direct).write(bytes);
        }
        // The writer waits for a first line, then for a batch.
        let before = state.lines.len();
        state.lines.extend_from_slice(bytes);
        let wake = before == 0 || (before < batch && state.lines.len() >= batch);
        drop(state);
        if wake {
            shared.ready.notify_one();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
