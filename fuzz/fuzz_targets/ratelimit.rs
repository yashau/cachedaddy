//! The rate-limit fields the core reads off every upstream answer (`X-RateLimit-*`,
//! `RateLimit-*` with Docker Hub's `;w=` window, the IETF draft's structured `RateLimit` and
//! `RateLimit-Policy`, `Retry-After`), all from an upstream, and the hold an answer starts.
//!
//! Structure-aware: `arbitrary` picks the fields (by name, from the ones read), their values,
//! the status and the time. Invariants:
//! - nothing panics;
//! - the requests left are no more than any plain `*-remaining` number sent (of at most 1 KiB);
//! - a hold lasts at most `max_hold` (1 h by default) and is never zero;
//! - an answer whose fields leave requests is held only for its status (429, 503 with
//!   `Retry-After`, a 403 with `Retry-After`), never for its fields.

#![no_main]

use std::time::{Duration, UNIX_EPOCH};

use arbitrary::Arbitrary;
use cachedaddy_core::fuzzing;

#[derive(Debug, Arbitrary)]
struct Input {
    /// Fields: which of [`NAMES`] (by index) and its value.
    fields: Vec<(u8, String)>,
    status: u16,
    /// Seconds since the epoch.
    now: u32,
}

const NAMES: [&str; 9] = [
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
    "x-ratelimit-limit",
    "ratelimit-remaining",
    "ratelimit-reset",
    "ratelimit-limit",
    "ratelimit",
    "ratelimit-policy",
    "retry-after",
];

libfuzzer_sys::fuzz_target!(|input: Input| {
    let mut headers = http::HeaderMap::new();
    for (which, value) in &input.fields {
        let Ok(value) = http::HeaderValue::from_str(value) else {
            return;
        };
        headers.append(NAMES[usize::from(*which) % NAMES.len()], value);
    }
    let Ok(status) = http::StatusCode::from_u16(input.status) else {
        return;
    };
    let now = UNIX_EPOCH + Duration::from_secs(u64::from(input.now));
    let read = fuzzing::rate_limit(&headers, now);
    for name in ["x-ratelimit-remaining", "ratelimit-remaining"] {
        let plain = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 1024)
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<u64>().ok());
        if let Some(sent) = plain {
            let read = read.unwrap_or_else(|| panic!("{name}: {sent} was not read"));
            assert!(read.remaining <= sent, "{name}: {sent}, read {read:?}");
        }
    }
    let held = fuzzing::rate_hold(status, &headers, now);
    if let Some((hold, refused)) = held {
        assert!(
            !hold.is_zero() && hold <= Duration::from_hours(1),
            "{hold:?}"
        );
        if read.is_some_and(|read| read.remaining > 0) {
            assert!(refused, "held for its fields with requests left: {read:?}");
        }
    }
});
