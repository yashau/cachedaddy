//! What an upstream's own rate-limit fields last said of a budgeted upstream, and the verdict
//! they give in place of the static budget's (the docs, *Request budgets*).
//!
//! A built-in budget's figures are what an upstream publishes for an anonymous address; the
//! upstream's fields say what it allows this one (an authenticated or allow-listed address, a
//! paid plan), so while a reading is fresh it decides in that budget's place, in both
//! directions: requests go while it says some are left, and none go while it says none are. A
//! configured budget is a ceiling: there a reading only holds, the budget deciding too. A reading is fresh until its reset, or
//! for its window when it names no reset (Docker Hub); one that names neither is not kept.
//! Each request sent counts the reading down, so requests sent before the next answer arrives
//! never exceed what it allowed; each answer replaces it. Once it is spent, one request goes
//! per `rate_limit_hold`, to learn whether room came back (a rolling window names no reset).

use std::time::Duration;

use tokio::time::Instant;

use crate::fetch::upstream::ratelimit::Signal;

/// The last reading of a budgeted upstream's rate-limit fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// The requests left, counted down by each request sent since.
    remaining: u64,
    /// Until when it speaks: its reset, else the end of its window.
    until: Instant,
    /// With nothing left: when the next request may go to ask again.
    next: Instant,
}

/// What a fresh reading says of one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// It may go; the reading is counted down.
    Go,
    /// It may not, for this long.
    Wait(Duration),
    /// No fresh reading: the static budget decides.
    Budget,
}

impl Reading {
    /// The reading `signal` gives at `now`, or `None` if it names no reset and no window (or a
    /// reset already past): nothing then says for how long it holds. With nothing left, the next
    /// request may go at the reset, or after `probe` when there is none.
    pub(crate) fn of(signal: &Signal, now: Instant, probe: Duration) -> Option<Self> {
        let lasts = signal
            .reset
            .filter(|reset| !reset.is_zero())
            .or(signal.window)
            .filter(|lasts| !lasts.is_zero())?;
        let until = now.checked_add(lasts)?;
        let next = match signal.reset {
            Some(reset) if !reset.is_zero() => until,
            _ => now.checked_add(probe).unwrap_or(until),
        };
        Some(Self {
            remaining: signal.remaining,
            until,
            next: if signal.remaining == 0 { next } else { now },
        })
    }

    /// The verdict for a request at `now`, counting it if it may go. Counted down to nothing,
    /// the next request waits `probe` (or the reading's end, if sooner) for an answer to
    /// replace it.
    pub(crate) fn decide(&mut self, now: Instant, probe: Duration) -> Verdict {
        if now >= self.until {
            return Verdict::Budget;
        }
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.next = now.checked_add(probe).unwrap_or(self.until);
            }
            return Verdict::Go;
        }
        if now >= self.next {
            self.next = now.checked_add(probe).unwrap_or(self.until);
            return Verdict::Go;
        }
        Verdict::Wait(self.next.min(self.until) - now)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{Reading, Verdict};
    use crate::fetch::upstream::ratelimit::Signal;

    const PROBE: Duration = Duration::from_mins(1);

    fn docker(remaining: u64) -> Signal {
        Signal {
            remaining,
            limit: Some(100),
            reset: None,
            window: Some(Duration::from_hours(6)),
            field: "ratelimit-remaining",
        }
    }

    #[test]
    fn requests_left_go_past_any_static_figure_and_are_counted_down() {
        let now = Instant::now();
        let mut reading = Reading::of(&docker(3), now, PROBE).unwrap();
        for _ in 0..3 {
            assert_eq!(reading.decide(now, PROBE), Verdict::Go);
        }
        // Counted down to nothing: the next waits for an answer, at most `probe`.
        assert_eq!(reading.decide(now, PROBE), Verdict::Wait(PROBE));
        assert_eq!(reading.decide(now + PROBE, PROBE), Verdict::Go);
        assert_eq!(reading.decide(now + PROBE, PROBE), Verdict::Wait(PROBE));
    }

    #[test]
    fn nothing_left_holds_until_the_reset_or_one_probe_per_rate_limit_hold() {
        let now = Instant::now();
        // Docker Hub: no reset, so one request per `probe` asks again.
        let mut reading = Reading::of(&docker(0), now, PROBE).unwrap();
        assert_eq!(reading.decide(now, PROBE), Verdict::Wait(PROBE));
        assert_eq!(reading.decide(now + PROBE, PROBE), Verdict::Go);
        assert_eq!(
            reading.decide(now + PROBE, PROBE),
            Verdict::Wait(PROBE),
            "one probe at a time"
        );
        // A reset: nothing until it, then the static budget again.
        let github = Signal {
            remaining: 0,
            limit: Some(60),
            reset: Some(Duration::from_mins(20)),
            window: None,
            field: "x-ratelimit-remaining",
        };
        let mut reading = Reading::of(&github, now, PROBE).unwrap();
        assert_eq!(
            reading.decide(now + PROBE, PROBE),
            Verdict::Wait(Duration::from_mins(19))
        );
        assert_eq!(
            reading.decide(now + Duration::from_mins(20), PROBE),
            Verdict::Budget
        );
    }

    #[test]
    fn a_reading_speaks_for_its_window_and_one_without_a_bound_not_at_all() {
        let now = Instant::now();
        let mut reading = Reading::of(&docker(500), now, PROBE).unwrap();
        assert_eq!(
            reading.decide(now + Duration::from_hours(6), PROBE),
            Verdict::Budget
        );
        let unbounded = Signal {
            window: None,
            ..docker(5)
        };
        assert_eq!(Reading::of(&unbounded, now, PROBE), None);
        let past = Signal {
            reset: Some(Duration::ZERO),
            window: None,
            ..docker(0)
        };
        assert_eq!(Reading::of(&past, now, PROBE), None);
    }
}
