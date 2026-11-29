//! When to renew, when to look again, and how long to wait after a failure. Pure, so every rule
//! is tested without a clock or a CA.

use std::hash::{BuildHasher as _, Hasher as _};
use std::time::{Duration, SystemTime};

/// Certificates shorter-lived than this renew halfway through, longer ones two-thirds through
/// (Let's Encrypt's integration guide).
const SHORT_LIVED: Duration = Duration::from_hours(10 * 24);

/// The longest a manager sleeps between looks at its certificate: the ARI window can move (a CA
/// revoking early asks for renewal now), and Let's Encrypt asks clients to check at least twice
/// a day.
pub const MAX_CHECK: Duration = Duration::from_hours(12);

/// The shortest wait the CA's `Retry-After` on renewal information is followed with.
pub const MIN_CHECK: Duration = Duration::from_mins(1);

/// When to renew without renewal information: when a third of the lifetime is left, or half of
/// it for a certificate living under ten days.
#[must_use]
pub fn fallback(not_before: SystemTime, not_after: SystemTime) -> SystemTime {
    let lifetime = not_after.duration_since(not_before).unwrap_or_default();
    let elapsed = if lifetime < SHORT_LIVED {
        lifetime / 2
    } else {
        lifetime / 3 * 2
    };
    not_before + elapsed
}

/// The latest a renewal starts, whatever the CA's window says: with a sixth of the lifetime left
/// (15 days of 90, a day of 6), so failed orders are retried before it expires. A window that
/// ends at the expiry would otherwise leave no time at all.
#[must_use]
pub fn latest(not_before: SystemTime, not_after: SystemTime) -> SystemTime {
    let lifetime = not_after.duration_since(not_before).unwrap_or_default();
    not_after.checked_sub(lifetime / 6).unwrap_or(not_before)
}

/// When to renew in the CA's suggested window (RFC 9773 section 4.2): a time chosen uniformly in
/// `[start, end)` by `random`, so replicas and restarts spread out. The time may already be past,
/// which means now; a window that has ended means now; an empty window means its start.
#[must_use]
pub fn in_window(start: SystemTime, end: SystemTime, now: SystemTime, random: u64) -> SystemTime {
    if end <= now {
        return now;
    }
    let width = end.duration_since(start).unwrap_or_default();
    let width_ms = u64::try_from(width.as_millis()).unwrap_or(u64::MAX);
    if width_ms == 0 {
        return start;
    }
    start + Duration::from_millis(random % width_ms)
}

/// How long to wait before trying again after `failures` failures in a row (at least one): 1
/// minute, 10, 100, then 6 hours. Close to Let's Encrypt's advice (exponential, to a ceiling),
/// and well inside its five failed authorisations per name per hour.
#[must_use]
pub fn backoff(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::from_mins(1),
        2 => Duration::from_mins(10),
        3 => Duration::from_mins(100),
        _ => Duration::from_hours(6),
    }
}

/// How long to sleep until `at`: zero once it has passed, and never longer than [`MAX_CHECK`].
#[must_use]
pub fn until(at: SystemTime, now: SystemTime) -> Duration {
    at.duration_since(now).unwrap_or_default().min(MAX_CHECK)
}

/// A random number, for choosing in a window. Not for secrets.
#[must_use]
pub fn random() -> u64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::{MAX_CHECK, backoff, fallback, in_window, until};

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
    }

    const DAY: u64 = 86_400;

    #[test]
    fn a_ninety_day_certificate_renews_with_thirty_days_left() {
        assert_eq!(fallback(at(0), at(90 * DAY)), at(60 * DAY));
    }

    #[test]
    fn a_short_lived_certificate_renews_halfway() {
        // Let's Encrypt's six-day certificates (160 hours).
        assert_eq!(fallback(at(0), at(160 * 3600)), at(80 * 3600));
        assert_eq!(fallback(at(0), at(10 * DAY)), at(10 * DAY / 3 * 2));
        assert_eq!(fallback(at(0), at(120)), at(60));
    }

    #[test]
    fn a_time_in_the_window_is_chosen_by_the_random_number() {
        let (start, end) = (at(DAY), at(2 * DAY));
        assert_eq!(in_window(start, end, at(0), 0), start);
        assert_eq!(
            in_window(start, end, at(0), 3_600_000),
            at(DAY + 3600),
            "an hour in"
        );
        for random in [1, 7, u64::MAX, 86_399_999] {
            let chosen = in_window(start, end, at(0), random);
            assert!(chosen >= start && chosen < end, "{random}");
        }
        // A window that has begun still chooses within it: some of it may be past, which is now.
        assert!(in_window(start, end, at(DAY + 10), 5) <= at(DAY + 10));
        // A window that has ended means now.
        assert_eq!(in_window(start, end, at(3 * DAY), 5), at(3 * DAY));
    }

    #[test]
    fn failures_back_off_to_six_hours() {
        let waits: Vec<_> = (1..=6).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(waits, [60, 600, 6000, 21_600, 21_600, 21_600]);
    }

    #[test]
    fn sleeps_never_pass_the_longest_check() {
        assert_eq!(until(at(0), at(10)), Duration::ZERO);
        assert_eq!(until(at(100), at(10)), Duration::from_secs(90));
        assert_eq!(until(at(30 * DAY), at(0)), MAX_CHECK);
    }
}
