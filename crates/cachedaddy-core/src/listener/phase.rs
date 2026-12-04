//! A listener's [`Phase`], as its accept loop and connections watch it.
//!
//! A connection polls its wait for a drain or a cut every time it wakes, so that poll is what
//! this is built for: an atomic load and, when the task's waker is the one already kept, nothing
//! else (an uncontended lock of the connection's own waker). Each watcher registers with the
//! listener once, when it is made; a change of phase wakes every registered watcher. A
//! `tokio::sync::watch` wait, by contrast, takes the channel's lock on every poll.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};

use super::Phase;

/// Sets the phase; [`Phases::watch`] makes its watchers.
#[derive(Debug)]
pub(crate) struct Phases {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    phase: AtomicU8,
    watchers: Mutex<Watchers>,
}

/// The registered watchers, by slot; a free slot holds an empty `Weak`.
#[derive(Debug, Default)]
struct Watchers {
    slots: Vec<Weak<Entry>>,
    free: Vec<usize>,
}

#[derive(Debug)]
struct Entry {
    shared: Arc<Shared>,
    slot: usize,
    /// The task to wake when the phase changes.
    waker: Mutex<Option<Waker>>,
}

/// One task's view of the phase. Its clones share its registration, and so its waker: a clone
/// is for the same task (or only reads [`Watch::now`]); another task takes
/// [`Watch::subscribe`].
#[derive(Debug, Clone)]
pub(crate) struct Watch(Arc<Entry>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const fn encode(phase: Phase) -> u8 {
    match phase {
        Phase::Running => 0,
        Phase::Draining => 1,
        Phase::Abort => 2,
    }
}

const fn decode(phase: u8) -> Phase {
    match phase {
        0 => Phase::Running,
        1 => Phase::Draining,
        _ => Phase::Abort,
    }
}

impl Phases {
    /// [`Phase::Running`], with no watchers yet.
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                phase: AtomicU8::new(encode(Phase::Running)),
                watchers: Mutex::default(),
            }),
        }
    }

    /// A new watcher.
    pub(crate) fn watch(&self) -> Watch {
        Watch::register(&self.shared)
    }

    /// Moves on to `phase` and wakes every watcher. A phase only moves forward: an earlier one
    /// than the current is ignored.
    pub(crate) fn set(&self, phase: Phase) {
        let shared = &self.shared;
        let before = shared.phase.fetch_max(encode(phase), Ordering::SeqCst);
        if before >= encode(phase) {
            return;
        }
        // Woken outside the lock: dropping the last reference to an entry takes it.
        let entries: Vec<Arc<Entry>> = lock(&shared.watchers)
            .slots
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for entry in entries {
            let waker = lock(&entry.waker).take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl Shared {
    fn now(&self) -> Phase {
        decode(self.phase.load(Ordering::SeqCst))
    }
}

impl Watch {
    fn register(shared: &Arc<Shared>) -> Self {
        let mut watchers = lock(&shared.watchers);
        let slot = watchers.free.pop().unwrap_or(watchers.slots.len());
        let entry = Arc::new(Entry {
            shared: Arc::clone(shared),
            slot,
            waker: Mutex::new(None),
        });
        let weak = Arc::downgrade(&entry);
        match watchers.slots.get_mut(slot) {
            Some(free) => *free = weak,
            None => watchers.slots.push(weak),
        }
        Self(entry)
    }

    /// A watcher of its own, for another task.
    pub(crate) fn subscribe(&self) -> Self {
        Self::register(&self.0.shared)
    }

    /// The phase now.
    pub(crate) fn now(&self) -> Phase {
        self.0.shared.now()
    }

    /// Ready once the phase is `phase` or later.
    pub(crate) fn reached(&self, phase: Phase) -> Reached<'_> {
        Reached { watch: self, phase }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut watchers = lock(&self.shared.watchers);
        if let Some(slot) = watchers.slots.get_mut(self.slot) {
            *slot = Weak::new();
            watchers.free.push(self.slot);
        }
    }
}

/// See [`Watch::reached`].
#[derive(Debug)]
#[must_use = "futures do nothing unless polled"]
pub(crate) struct Reached<'a> {
    watch: &'a Watch,
    phase: Phase,
}

impl Future for Reached<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let entry = &*self.watch.0;
        if entry.shared.now() >= self.phase {
            return Poll::Ready(());
        }
        {
            let mut waker = lock(&entry.waker);
            match &mut *waker {
                Some(kept) if kept.will_wake(cx.waker()) => {}
                waker => *waker = Some(cx.waker().clone()),
            }
        }
        // A change made before the waker was kept woke nobody: look again.
        if entry.shared.now() >= self.phase {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests;
