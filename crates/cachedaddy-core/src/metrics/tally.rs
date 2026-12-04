//! A cache's request counts, kept per thread and read by observable counters.
//!
//! A synchronous OpenTelemetry counter hashes its attributes, takes a shared read lock and adds
//! to a value every core writes to, on each request. Here a request adds one relaxed atomic to
//! its thread's own stripe of its route's counts, found once per route; the counters' callbacks
//! sum the stripes when the metrics are collected. What is exported is what the synchronous
//! counters exported: the same names, units, descriptions and attributes (`cache` and
//! `ecosystem`), a series appearing once something was added to it.

use std::cell::Cell;
use std::fmt;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;

use crate::route::Route;

/// What a request is counted as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Count {
    /// `cachedaddy.hits`.
    Hit,
    /// `cachedaddy.misses`.
    Miss,
    /// `cachedaddy.revalidations`.
    Revalidation,
    /// `cachedaddy.not_modified`.
    NotModified,
    /// `cachedaddy.stale`.
    Stale,
    /// `cachedaddy.revalidate_timeouts`.
    RevalidateTimeout,
    /// `cachedaddy.coalesced`.
    Coalesced,
    /// `cachedaddy.negative_hits`.
    Negative,
    /// `cachedaddy.bytes_served`, in bytes.
    BytesServed,
}

const COUNTS: usize = 9;

impl Count {
    const ALL: [Self; COUNTS] = [
        Self::Hit,
        Self::Miss,
        Self::Revalidation,
        Self::NotModified,
        Self::Stale,
        Self::RevalidateTimeout,
        Self::Coalesced,
        Self::Negative,
        Self::BytesServed,
    ];

    /// The instrument's name, unit and description.
    pub(super) fn instrument(self) -> (&'static str, Option<&'static str>, &'static str) {
        match self {
            Self::Hit => (
                "cachedaddy.hits",
                None,
                "Requests served from storage while fresh.",
            ),
            Self::Miss => (
                "cachedaddy.misses",
                None,
                "Requests fetched upstream with nothing usable stored.",
            ),
            Self::Revalidation => (
                "cachedaddy.revalidations",
                None,
                "Stale entries revalidated upstream.",
            ),
            Self::NotModified => (
                "cachedaddy.not_modified",
                None,
                "Revalidations answered 304 Not Modified.",
            ),
            Self::Stale => (
                "cachedaddy.stale",
                None,
                "Stale copies served because upstream failed.",
            ),
            Self::RevalidateTimeout => (
                "cachedaddy.revalidate_timeouts",
                None,
                "Stale copies served because a revalidation took longer than revalidate_timeout.",
            ),
            Self::Coalesced => (
                "cachedaddy.coalesced",
                None,
                "Requests that joined another request's fetch.",
            ),
            Self::Negative => (
                "cachedaddy.negative_hits",
                None,
                "Requests answered from a remembered upstream 404 or 410.",
            ),
            Self::BytesServed => (
                "cachedaddy.bytes_served",
                Some("By"),
                "Response body bytes sent to clients.",
            ),
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// Stripes per series: threads beyond share one, which is still correct, only less private.
const STRIPES: usize = 16;

/// One thread's counts of one series, on cache lines of its own.
#[repr(align(128))]
#[derive(Default)]
struct Stripe([AtomicU64; COUNTS]);

/// The counts of one `cache` and `ecosystem`.
pub(crate) struct Series {
    labels: [KeyValue; 2],
    /// A bit per [`Count`] added to at least once: only those are exported.
    touched: AtomicU16,
    stripes: [Stripe; STRIPES],
}

impl fmt::Debug for Series {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Series")
            .field("labels", &self.labels)
            .finish_non_exhaustive()
    }
}

/// The calling thread's stripe, given out in turn as threads first count.
fn stripe() -> usize {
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

impl Series {
    fn new(labels: [KeyValue; 2]) -> Self {
        Self {
            labels,
            touched: AtomicU16::new(0),
            stripes: Default::default(),
        }
    }

    /// Adds `n` to `count`.
    pub(crate) fn add(&self, count: Count, n: u64) {
        self.stripes[stripe()].0[count as usize].fetch_add(n, Ordering::Relaxed);
        // After the add, so a collection that sees the bit sees the count.
        if self.touched.load(Ordering::Relaxed) & count.bit() == 0 {
            self.touched.fetch_or(count.bit(), Ordering::Release);
        }
    }

    /// The total of `count`; `None` if nothing was ever added to it.
    fn total(&self, count: Count) -> Option<u64> {
        if self.touched.load(Ordering::Acquire) & count.bit() == 0 {
            return None;
        }
        Some(
            self.stripes
                .iter()
                .map(|stripe| stripe.0[count as usize].load(Ordering::Relaxed))
                .fold(0, u64::wrapping_add),
        )
    }
}

/// Where a route keeps its series once found: which [`Tallies`] it belongs to, and the series.
#[derive(Debug, Default)]
pub struct TallySlot(OnceLock<(usize, Arc<Series>)>);

/// Every series, for the process: they outlive the routes, so a reload keeps counting on.
#[derive(Debug)]
pub(crate) struct Tallies {
    /// Tells these apart from another instance's (tests make many), for [`TallySlot`].
    id: usize,
    series: Mutex<Vec<Arc<Series>>>,
}

impl Tallies {
    /// The tallies, with an observable counter for each [`Count`] made on `meter`.
    pub(crate) fn new(meter: &Meter) -> Arc<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let tallies = Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            series: Mutex::new(Vec::new()),
        });
        for count in Count::ALL {
            let (name, unit, description) = count.instrument();
            let read = Arc::clone(&tallies);
            let builder = meter
                .u64_observable_counter(name)
                .with_description(description);
            let builder = match unit {
                Some(unit) => builder.with_unit(unit),
                None => builder,
            };
            builder
                .with_callback(move |observer| {
                    for series in read.all().iter() {
                        if let Some(total) = series.total(count) {
                            observer.observe(total, &series.labels);
                        }
                    }
                })
                .build();
        }
        tallies
    }

    fn all(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Series>>> {
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The series of `labels`, made if it is new.
    pub(crate) fn series(&self, labels: &[KeyValue; 2]) -> Arc<Series> {
        let mut all = self.all();
        if let Some(series) = all.iter().find(|series| series.labels == *labels) {
            return Arc::clone(series);
        }
        let series = Arc::new(Series::new(labels.clone()));
        all.push(Arc::clone(&series));
        series
    }

    /// Adds `n` to `route`'s `count`.
    pub(crate) fn add(&self, route: &Route, count: Count, n: u64) {
        let slot = &route.tally_slot().0;
        if let Some((id, series)) = slot.get()
            && *id == self.id
        {
            series.add(count, n);
            return;
        }
        let series = self.series(route.labels());
        series.add(count, n);
        let _ = slot.set((self.id, series));
    }
}
