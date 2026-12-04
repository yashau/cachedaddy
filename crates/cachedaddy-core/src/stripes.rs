//! Per-thread stripes of shared state: each thread is given one of [`STRIPES`] in turn as it
//! first asks, so what threads change on every request (counters, pins, read marks) sits on
//! cache lines and behind locks of their own rather than bouncing between cores. Threads beyond
//! [`STRIPES`] share one, which is still correct, only less private.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Stripes per striped structure.
pub(crate) const STRIPES: usize = 16;

/// The calling thread's stripe.
pub(crate) fn stripe() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static STRIPE: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    STRIPE.with(|stripe| {
        let mut at = stripe.get();
        if at == usize::MAX {
            at = NEXT.fetch_add(1, Ordering::Relaxed) % STRIPES;
            stripe.set(at);
        }
        at
    })
}
