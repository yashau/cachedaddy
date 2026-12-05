//! Clocks for bookkeeping that needs milliseconds, not nanoseconds: when a connection's bytes
//! last moved, when a kept file was opened, the second a response's `date` names.
//!
//! A hit read the precise clocks about ten times, and in a virtual machine each read is the
//! hypervisor's clock page and a time-stamp counter read (`kvm-clock`), about a tenth of a
//! microsecond: 3% of a small hit's CPU on the test VMs. The coarse clocks (Linux's
//! `CLOCK_MONOTONIC_COARSE` and `CLOCK_REALTIME_COARSE`) are the time of the last timer tick,
//! read from the vDSO without touching the counter; they lag the precise ones by at most a tick
//! (1 to 10 ms). Elsewhere, and under Miri, they are the precise clocks.

use std::ops::Add;
use std::time::{Duration, SystemTime};

/// A point of the coarse monotonic clock; comparable only with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Coarse(Duration);

impl Coarse {
    /// Now, to within a timer tick.
    #[must_use]
    pub fn now() -> Self {
        Self(monotonic())
    }

    /// How long ago `self` was, to within a timer tick; zero for a point not yet reached.
    #[must_use]
    pub fn elapsed(self) -> Duration {
        monotonic().saturating_sub(self.0)
    }
}

impl Add<Duration> for Coarse {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }
}

/// The wall clock's time, to within a timer tick.
#[must_use]
pub fn wall() -> SystemTime {
    wall_clock()
}

#[cfg(all(target_os = "linux", not(miri)))]
fn read(clock: rustix::time::ClockId) -> Duration {
    let now = rustix::time::clock_gettime(clock);
    Duration::new(
        u64::try_from(now.tv_sec).unwrap_or(0),
        u32::try_from(now.tv_nsec).unwrap_or(0),
    )
}

#[cfg(all(target_os = "linux", not(miri)))]
fn monotonic() -> Duration {
    read(rustix::time::ClockId::MonotonicCoarse)
}

#[cfg(all(target_os = "linux", not(miri)))]
fn wall_clock() -> SystemTime {
    SystemTime::UNIX_EPOCH + read(rustix::time::ClockId::RealtimeCoarse)
}

#[cfg(not(all(target_os = "linux", not(miri))))]
fn monotonic() -> Duration {
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed()
}

#[cfg(not(all(target_os = "linux", not(miri))))]
fn wall_clock() -> SystemTime {
    SystemTime::now()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use super::{Coarse, wall};

    /// The longest a tick may be (`HZ` 100), and so how far the coarse clocks may lag.
    const TICK: Duration = Duration::from_millis(10);

    #[test]
    fn the_coarse_clock_moves_forward_with_the_precise_one() {
        let start = Coarse::now();
        let precise = Instant::now();
        while precise.elapsed() < 3 * TICK {
            std::hint::spin_loop();
        }
        let later = Coarse::now();
        assert!(later > start, "{later:?} is not after {start:?}");
        let moved = start.elapsed();
        assert!(
            moved >= TICK && moved <= precise.elapsed() + TICK,
            "the coarse clock moved {moved:?} in {:?}",
            precise.elapsed()
        );
        assert_eq!(
            start + Duration::from_secs(1),
            Coarse(start.0 + Duration::from_secs(1))
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads the wall clock, which Miri's isolation refuses")]
    fn the_coarse_wall_clock_is_the_wall_clock_within_a_tick() {
        let before = SystemTime::now();
        let coarse = wall();
        let after = SystemTime::now();
        assert!(coarse <= after, "{coarse:?} is after {after:?}");
        assert!(
            coarse + TICK >= before,
            "{coarse:?} lags {before:?} by more than a tick"
        );
    }
}
