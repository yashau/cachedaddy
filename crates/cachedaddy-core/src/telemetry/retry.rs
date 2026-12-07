//! Retries of a failed push (the docs, *Exporters*): which failures are worth another try, how
//! long to wait before it, and the bounds on both.
//!
//! A push is sent again only when sending it again may work: it got no answer (no connection,
//! one that broke, no answer within the timeout), or an answer the exporter calls retryable
//! ([`Exporter::retryable`]: a 429 or 5xx by default). Each push gets [`ATTEMPTS`] at most; the
//! waits double from [`BACKOFF`], each jittered down to as little as half so exporters that
//! failed together do not come back together, and none is shorter than the answer's
//! `Retry-After`. No retry starts later than [`BUDGET`] after its batch's first push, and a
//! retry's timeout is cut to end by then: a retry that cannot fit gives up instead.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{Answer, Exporter, Push};
use tokio::time::Instant;

use super::send::{Sender, Unsent};

/// Attempts per push at most, the first included.
pub(crate) const ATTEMPTS: u32 = 4;

/// The wait before the first retry, doubled before each next one (before jitter).
pub(crate) const BACKOFF: Duration = Duration::from_secs(1);

/// How long after a batch's first push its retries must have ended.
pub(crate) const BUDGET: Duration = Duration::from_secs(30);

/// Sends `push`, and again after a failure that may pass, within the bounds above and `until`
/// (the end of its batch's budget). `retried` is called before each retry.
///
/// # Errors
///
/// The last attempt's error, once no retry is left or worth making.
pub(crate) async fn deliver(
    sender: &Sender,
    plugin: &dyn Exporter,
    push: Push,
    timeout: Duration,
    until: Instant,
    mut retried: impl FnMut(),
) -> Result<(), String> {
    let mut limit = timeout;
    let mut attempt = 1;
    loop {
        let (error, after) = match sender.post(push.clone(), limit).await {
            Ok(answer) => match plugin.accepted(&answer) {
                Ok(()) => return Ok(()),
                Err(error) if plugin.retryable(&answer) => {
                    (error, retry_after(&answer, SystemTime::now()))
                }
                Err(error) => return Err(error),
            },
            Err(Unsent {
                error,
                transient: true,
            }) => (error, None),
            Err(Unsent { error, .. }) => return Err(error),
        };
        if attempt >= ATTEMPTS {
            return Err(error);
        }
        let start =
            Instant::now() + backoff(attempt, super::random()).max(after.unwrap_or_default());
        if start >= until {
            return Err(error);
        }
        tokio::time::sleep_until(start).await;
        limit = timeout.min(until.saturating_duration_since(Instant::now()));
        if limit.is_zero() {
            return Err(error);
        }
        attempt += 1;
        retried();
    }
}

/// The wait after failed attempt `attempt` (from 1): `BACKOFF` doubled per attempt, then between
/// half of it and all of it, as `random` falls.
pub(crate) fn backoff(attempt: u32, random: u64) -> Duration {
    let full = BACKOFF.saturating_mul(1 << attempt.saturating_sub(1).min(16));
    let half = full / 2;
    let span = u64::try_from(half.as_millis()).unwrap_or(u64::MAX);
    half + Duration::from_millis(random % span.saturating_add(1))
}

/// How long the answer asks to wait: `Retry-After` as seconds or as an HTTP date (from `now`).
pub(crate) fn retry_after(answer: &Answer, now: SystemTime) -> Option<Duration> {
    let value = answer.headers.get("retry-after")?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use bytes::Bytes;
    use cachedaddy_api::{Answer, Headers};

    use super::{BACKOFF, backoff, retry_after};

    #[test]
    fn backoff_doubles_and_jitters_down_to_half() {
        assert_eq!(backoff(1, 0), BACKOFF / 2);
        assert_eq!(backoff(1, 1), BACKOFF / 2 + Duration::from_millis(1));
        assert_eq!(backoff(1, 500), BACKOFF);
        assert_eq!(backoff(2, 0), BACKOFF);
        assert_eq!(backoff(2, 1000), BACKOFF * 2);
        assert_eq!(backoff(3, 0), BACKOFF * 2);
        assert_eq!(backoff(3, 2000), BACKOFF * 4);
        for random in [0, 7, 499, 1234, u64::MAX] {
            let wait = backoff(3, random);
            assert!(wait >= BACKOFF * 2 && wait <= BACKOFF * 4, "{wait:?}");
        }
    }

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        let answer = |value: &str| {
            let mut headers = Headers::new();
            headers.append("retry-after", value);
            Answer {
                status: 429,
                headers,
                trailers: Headers::new(),
                body: Bytes::new(),
            }
        };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_784_000_000);
        assert_eq!(
            retry_after(&answer(" 7 "), now),
            Some(Duration::from_secs(7))
        );
        let later = httpdate::fmt_http_date(now + Duration::from_secs(12));
        assert_eq!(
            retry_after(&answer(&later), now),
            Some(Duration::from_secs(12))
        );
        let past = httpdate::fmt_http_date(now - Duration::from_secs(12));
        assert_eq!(retry_after(&answer(&past), now), Some(Duration::ZERO));
        assert_eq!(retry_after(&answer("soon"), now), None);
        let none = Answer {
            status: 503,
            headers: Headers::new(),
            trailers: Headers::new(),
            body: Bytes::new(),
        };
        assert_eq!(retry_after(&none, now), None);
    }
}
