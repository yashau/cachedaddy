//! stdout for the JSON lines, written by a thread of its own: a request's thread copies its line
//! into a shared buffer, and the writer takes what gathered in one `write`. The first line into
//! an empty buffer wakes the writer, which lets more join it for up to [`GATHER`] (or until
//! [`BATCH`] bytes are waiting) before it writes them: busy, a system call carries hundreds of
//! lines instead of one each, and the lines that join cost a request no system call at all. A line
//! reaches stdout at most [`GATHER`] after it is logged. The buffer is bounded: when the reader of
//! stdout falls that far behind, logging waits for it, as writing to stdout directly would.
//! Dropping the [`Flush`] writes what is left and stops the thread; anything logged after that is
//! written directly.

use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing_subscriber::fmt::MakeWriter;

/// How much the buffer holds before logging waits for the writer.
const BUFFER: usize = 1024 * 1024;
/// How much makes the writer write without waiting out [`GATHER`].
const BATCH: usize = 64 * 1024;
/// How long the writer waits for more lines to join the first.
const GATHER: Duration = Duration::from_millis(10);

/// When the writer writes.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The buffer's size: a line waits while it holds this much.
    bound: usize,
    batch: usize,
    gather: Duration,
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
}

impl Out {
    /// stdout, through a thread named `log-writer`.
    pub(crate) fn stdout() -> io::Result<(Self, Flush)> {
        let limits = Limits {
            bound: BUFFER,
            batch: BATCH,
            gather: GATHER,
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
            }),
            ready: Condvar::new(),
            room: Condvar::new(),
            limits,
            direct: Mutex::new(direct),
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
    /// The writer: takes what gathered and writes it, until stopped and empty.
    fn write(&self, sink: &mut dyn Write) {
        let Limits { batch, gather, .. } = self.limits;
        let mut taken = Vec::with_capacity(batch);
        loop {
            let mut state = lock(&self.state);
            while state.lines.is_empty() && !state.stopped {
                state = self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.lines.is_empty() {
                return;
            }
            let (mut state, _) = self
                .ready
                .wait_timeout_while(state, gather, |state| {
                    !state.stopped && state.lines.len() < batch
                })
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::swap(&mut state.lines, &mut taken);
            drop(state);
            self.room.notify_all();
            // A line stdout refused is lost, as it is when written directly; the next ones are
            // still tried.
            let _ = sink.write_all(&taken).and_then(|()| sink.flush());
            taken.clear();
        }
    }

    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.ready.notify_all();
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
}

impl<'a> MakeWriter<'a> for Out {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Line<'a> {
        Line {
            shared: &self.shared,
        }
    }
}

impl Write for Line<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let shared = self.shared;
        let Limits { bound, batch, .. } = shared.limits;
        let mut state = lock(&shared.state);
        while !state.stopped && !state.lines.is_empty() && state.lines.len() >= bound {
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
