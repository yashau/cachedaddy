//! What a listener still has running, its accept loop and each connection, so that a stop can
//! wait until none is left.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

/// Counts what is still running on a listener: its accept loop and each connection.
#[derive(Debug, Default)]
pub(super) struct Tracker {
    pub(super) active: AtomicUsize,
    idle: Notify,
}

pub(super) struct Guard(Arc<Tracker>);

impl Tracker {
    pub(super) fn enter(self: &Arc<Self>) -> Guard {
        self.active.fetch_add(1, Ordering::AcqRel);
        Guard(Arc::clone(self))
    }

    pub(super) async fn wait_idle(&self) {
        loop {
            let mut notified = pin!(self.idle.notified());
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}
