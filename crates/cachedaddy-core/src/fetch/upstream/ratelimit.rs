//! What an upstream says of its rate limit, read off every answer it gives, and the hold an
//! answer starts.
//!
//! Three families of fields are read, all optional:
//!
//! - `X-RateLimit-Remaining`, `X-RateLimit-Reset` and `X-RateLimit-Limit` (GitHub's REST API,
//!   Hex): the reset a time in seconds since the epoch;
//! - `RateLimit-Remaining`, `RateLimit-Reset` and `RateLimit-Limit` (GitLab, and early drafts of
//!   the IETF's `RateLimit` fields, whose reset is a delay), and Docker Hub's
//!   `RateLimit-Remaining: 20;w=21600`, which names the window and no reset;
//! - the IETF draft's structured `RateLimit` (`"resolvers";r=0;t=120`, as the Hugging Face Hub
//!   sends it: `r` left, `t` seconds to the reset; or the older `remaining=0, reset=120`) and
//!   `RateLimit-Policy` (`q` the quota, `w` the window).
//!
//! A reset of at least [`EPOCH_FLOOR`] seconds is a time since the epoch, a smaller one a delay:
//! no window lasts 31 years, and no time a server sends is before 2001. Where several families
//! (or several limits in one field) are sent, the one with the fewest requests left speaks.
//!
//! Parsing is pure and bounded: values past [`MAX_VALUE`] bytes and members past
//! [`MAX_MEMBERS`] are ignored, numbers too large for a `u64` saturate, and nothing panics on
//! any input (the `ratelimit` fuzz target checks it).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::{HeaderMap, StatusCode};

use crate::fetch::hold;
use crate::settings::Fetch;

/// The longest field value read; a longer one is ignored.
pub(crate) const MAX_VALUE: usize = 1024;

/// The most members of a list field (`RateLimit`, `RateLimit-Policy`) looked at, over all of its
/// lines.
pub(crate) const MAX_MEMBERS: usize = 16;

/// A reset at least this large (2001-09-09) is a time since the epoch; a smaller one a delay.
pub(crate) const EPOCH_FLOOR: u64 = 1_000_000_000;

/// An upstream's account of its rate limit, from one answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Signal {
    /// Requests left before the upstream refuses.
    pub(crate) remaining: u64,
    /// The requests its window allows, if it said.
    pub(crate) limit: Option<u64>,
    /// How long until requests are allowed again, if it said: zero for a reset already past.
    pub(crate) reset: Option<Duration>,
    /// The window's length, if it said.
    pub(crate) window: Option<Duration>,
    /// The field it was read from, lowercase: `x-ratelimit-remaining`, `ratelimit-remaining` or
    /// `ratelimit`.
    pub(crate) field: &'static str,
}

/// Why an answer holds its origin ([`hold`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// Its status refused the request: a 429, a 503 with `Retry-After`, or a 403 that is a rate
    /// limit.
    Status,
    /// It was answered, and said that no request is left until its reset.
    Headers,
}

impl Cause {
    /// As the `cause` attribute of `cachedaddy.upstream.holds` names it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Headers => "headers",
        }
    }
}

/// The first value of `name`, as text of at most [`MAX_VALUE`] bytes, trimmed.
fn first<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers.get(name)?.to_str().ok()?;
    (value.len() <= MAX_VALUE).then(|| value.trim())
}

/// A whole number of ASCII digits; one too large for a `u64` saturates.
fn number(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(text.parse().unwrap_or(u64::MAX))
}

/// A reset as a delay from `now`: seconds since the epoch at or past [`EPOCH_FLOOR`], else
/// delay-seconds. A time already past is zero.
fn reset(text: &str, now: SystemTime) -> Option<Duration> {
    let seconds = number(text)?;
    if seconds < EPOCH_FLOOR {
        return Some(Duration::from_secs(seconds));
    }
    let at = UNIX_EPOCH.checked_add(Duration::from_secs(seconds))?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// `text` split at each `separator` outside a quoted string (whose `\` escapes the next
/// character), at most `limit` pieces; the rest of the text is dropped.
fn split_outside_quotes(text: &str, separator: u8, limit: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (i, byte) in text.bytes().enumerate() {
        if pieces.len() == limit {
            return pieces;
        }
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == separator && !quoted {
            pieces.push(&text[start..i]);
            start = i + 1;
        }
    }
    if pieces.len() < limit {
        pieces.push(&text[start..]);
    }
    pieces
}

/// A name or a quoted string, unquoted (escapes left as sent: names are only compared).
fn unquoted(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
}

/// One member of a structured list: its name and its `key=value` parameters, or (in the older
/// dictionary form) a `key=value` member whose name is empty.
#[derive(Debug, Default)]
struct Member<'a> {
    names: Vec<&'a str>,
    params: Vec<(&'a str, &'a str)>,
}

impl<'a> Member<'a> {
    fn parse(text: &'a str) -> Self {
        let mut member = Self::default();
        for piece in split_outside_quotes(text, b';', MAX_MEMBERS) {
            match piece.split_once('=') {
                Some((key, value)) if !key.trim_start().starts_with('"') => {
                    member.params.push((key.trim(), unquoted(value)));
                }
                _ => member.names.push(unquoted(piece)),
            }
        }
        member
    }

    fn param(&self, key: &str) -> Option<&'a str> {
        self.params
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| *value)
    }
}

/// The members of every line of the list field `name`, at most [`MAX_MEMBERS`] in all.
fn members<'a>(headers: &'a HeaderMap, name: &str) -> Vec<Member<'a>> {
    let mut all = Vec::new();
    for value in headers.get_all(name) {
        let Some(text) = value.to_str().ok().filter(|text| text.len() <= MAX_VALUE) else {
            continue;
        };
        for piece in split_outside_quotes(text, b',', MAX_MEMBERS - all.len()) {
            if !piece.trim().is_empty() {
                all.push(Member::parse(piece));
            }
        }
        if all.len() >= MAX_MEMBERS {
            break;
        }
    }
    all
}

/// `X-RateLimit-*` or `RateLimit-*`: the `prefix` family's three fields. Docker Hub's
/// `RateLimit-Remaining: 20;w=21600` names the window in a parameter.
fn plain(headers: &HeaderMap, prefix: &'static str, now: SystemTime) -> Option<Signal> {
    let (remaining_field, reset_field, limit_field) = match prefix {
        "x-ratelimit" => (
            "x-ratelimit-remaining",
            "x-ratelimit-reset",
            "x-ratelimit-limit",
        ),
        _ => ("ratelimit-remaining", "ratelimit-reset", "ratelimit-limit"),
    };
    let remaining = Member::parse(first(headers, remaining_field)?);
    let limit = first(headers, limit_field).map(Member::parse);
    let window = remaining
        .param("w")
        .or_else(|| limit.as_ref().and_then(|limit| limit.param("w")))
        .and_then(number)
        .map(Duration::from_secs);
    Some(Signal {
        remaining: number(remaining.names.first()?)?,
        limit: limit
            .as_ref()
            .and_then(|limit| limit.names.first())
            .and_then(|text| number(text)),
        reset: first(headers, reset_field).and_then(|text| reset(text, now)),
        window,
        field: remaining_field,
    })
}

/// The IETF draft's structured `RateLimit` (and `RateLimit-Policy` for the quota and window):
/// the member with the fewest requests left.
fn structured(headers: &HeaderMap) -> Option<Signal> {
    let limits = members(headers, "ratelimit");
    let policies = members(headers, "ratelimit-policy");
    // The older dictionary form, `limit=100, remaining=50, reset=5`: one limit in three members.
    let dictionary = |key: &str| {
        limits
            .iter()
            .filter(|member| member.names.is_empty())
            .find_map(|member| member.param(key))
            .and_then(number)
    };
    if let Some(remaining) = dictionary("remaining") {
        return Some(Signal {
            remaining,
            limit: dictionary("limit"),
            reset: dictionary("reset").map(Duration::from_secs),
            window: None,
            field: "ratelimit",
        });
    }
    limits
        .iter()
        .filter(|member| !member.names.is_empty())
        .filter_map(|member| {
            let remaining = number(member.param("r")?)?;
            let reset = member.param("t").and_then(number).map(Duration::from_secs);
            // Its policy: the one naming it, or the only one.
            let name = member.names.first().copied().unwrap_or("");
            let policy = policies
                .iter()
                .find(|policy| policy.names.contains(&name))
                .or(match policies.as_slice() {
                    [only] => Some(only),
                    _ => None,
                });
            Some(Signal {
                remaining,
                limit: policy.and_then(|p| p.param("q")).and_then(number),
                reset,
                window: policy
                    .and_then(|p| p.param("w"))
                    .and_then(number)
                    .map(Duration::from_secs),
                field: "ratelimit",
            })
        })
        .min_by_key(|signal| (signal.remaining, std::cmp::Reverse(signal.reset)))
}

/// What `headers` say of the upstream's rate limit at `now`, if they say anything: of every
/// family sent, the one with the fewest requests left (and of those, the latest reset).
#[must_use]
pub(crate) fn read(headers: &HeaderMap, now: SystemTime) -> Option<Signal> {
    [
        plain(headers, "x-ratelimit", now),
        plain(headers, "ratelimit", now),
        structured(headers),
    ]
    .into_iter()
    .flatten()
    .min_by_key(|signal| (signal.remaining, std::cmp::Reverse(signal.reset)))
}

/// How long an answer of `status`, with `retry_after` (the field's value, if sent) and `signal`
/// (its rate-limit fields), holds its origin under `fetch`, and why; `None` for no hold.
///
/// - 429: for its `Retry-After`, else until the reset its fields name if none is left, else
///   `rate_limit_hold`;
/// - 503: only with a `Retry-After`, for it;
/// - 403 with a `Retry-After`, or with no request left (GitHub answers a spent limit 403 as
///   often as 429): as a 429. Without either it is a refusal, not a rate limit;
/// - any other answer with no request left: until the reset, or without one (Docker Hub's
///   rolling window names none) for `rate_limit_hold`, as the 429 the next request would get.
///   A reset already past holds nothing.
///
/// Each at most `max_hold`, and nothing when that is `0ms`.
#[must_use]
pub(crate) fn hold(
    status: StatusCode,
    retry_after: Option<&str>,
    signal: Option<&Signal>,
    now: SystemTime,
    fetch: &Fetch,
) -> Option<(Duration, Cause)> {
    let max = fetch.max_hold.0;
    if max.is_zero() {
        return None;
    }
    let asked = retry_after.and_then(|value| hold::retry_after(value, now));
    let spent = signal.filter(|signal| signal.remaining == 0);
    let until_reset = spent.map(|signal| signal.reset.unwrap_or(fetch.rate_limit_hold.0));
    let refused = || {
        asked
            .or_else(|| until_reset.filter(|reset| !reset.is_zero()))
            .unwrap_or(fetch.rate_limit_hold.0)
    };
    let (hold, cause) = match status {
        StatusCode::TOO_MANY_REQUESTS => (refused(), Cause::Status),
        StatusCode::SERVICE_UNAVAILABLE => (asked?, Cause::Status),
        StatusCode::FORBIDDEN if asked.is_some() || spent.is_some() => (refused(), Cause::Status),
        _ => (until_reset?, Cause::Headers),
    };
    let hold = hold.min(max);
    (!hold.is_zero()).then_some((hold, cause))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use cachedaddy_api::HumanDuration;
    use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

    use super::{Cause, Signal, hold, read, split_outside_quotes};
    use crate::settings::Fetch;

    const NOW: u64 = 1_764_000_000;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(NOW)
    }

    fn headers(fields: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in fields {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn signal(fields: &[(&str, &str)]) -> Option<Signal> {
        read(&headers(fields), now())
    }

    #[test]
    fn github_fields_reset_at_a_time_since_the_epoch() {
        let reset = (NOW + 1200).to_string();
        let read = signal(&[
            ("x-ratelimit-limit", "60"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-used", "60"),
            ("x-ratelimit-reset", &reset),
            ("x-ratelimit-resource", "core"),
        ])
        .unwrap();
        assert_eq!(
            read,
            Signal {
                remaining: 0,
                limit: Some(60),
                reset: Some(Duration::from_mins(20)),
                window: None,
                field: "x-ratelimit-remaining",
            }
        );
        // A reset already past is no wait.
        let past = (NOW - 5).to_string();
        let read = signal(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &past)]).unwrap();
        assert_eq!(read.reset, Some(Duration::ZERO));
    }

    #[test]
    fn gitlab_and_early_draft_fields_take_a_time_or_a_delay() {
        let at = (NOW + 60).to_string();
        let gitlab = signal(&[
            ("ratelimit-limit", "500"),
            ("ratelimit-remaining", "12"),
            ("ratelimit-reset", &at),
        ])
        .unwrap();
        assert_eq!(gitlab.remaining, 12);
        assert_eq!(gitlab.limit, Some(500));
        assert_eq!(gitlab.reset, Some(Duration::from_mins(1)));
        assert_eq!(gitlab.field, "ratelimit-remaining");
        let draft = signal(&[("ratelimit-remaining", "3"), ("ratelimit-reset", "42")]).unwrap();
        assert_eq!(draft.reset, Some(Duration::from_secs(42)));
    }

    #[test]
    fn docker_hub_names_its_window_and_no_reset() {
        let read = signal(&[
            ("ratelimit-limit", "100;w=21600"),
            ("ratelimit-remaining", "0;w=21600"),
            ("docker-ratelimit-source", "192.0.2.1"),
        ])
        .unwrap();
        assert_eq!(
            read,
            Signal {
                remaining: 0,
                limit: Some(100),
                reset: None,
                window: Some(Duration::from_hours(6)),
                field: "ratelimit-remaining",
            }
        );
    }

    #[test]
    fn docker_hubs_window_is_read_off_the_remaining_field_alone() {
        let read = signal(&[("ratelimit-remaining", "7;w=21600")]).unwrap();
        assert_eq!(read.remaining, 7);
        assert_eq!(read.window, Some(Duration::from_hours(6)));
        assert_eq!(read.limit, None);
    }

    #[test]
    fn structured_fields_give_the_most_spent_limit() {
        // As the Hugging Face Hub sends them.
        let read = signal(&[
            ("ratelimit", "\"resolvers\";r=2999;t=180"),
            (
                "ratelimit-policy",
                "\"fixed window\";\"resolvers\";q=3000;w=300",
            ),
        ])
        .unwrap();
        assert_eq!(
            read,
            Signal {
                remaining: 2999,
                limit: Some(3000),
                reset: Some(Duration::from_mins(3)),
                window: Some(Duration::from_mins(5)),
                field: "ratelimit",
            }
        );
        // Several limits, on one line or two, a comma inside a name: the fewest left speaks,
        // with its own policy.
        let read = signal(&[
            (
                "ratelimit",
                "\"burst, short\";r=40;t=1, \"daily\";r=0;t=3600",
            ),
            ("ratelimit", "\"other\";r=7;t=2"),
            (
                "ratelimit-policy",
                "\"burst, short\";q=100;w=60, \"daily\";q=1000;w=86400",
            ),
        ])
        .unwrap();
        assert_eq!(read.remaining, 0);
        assert_eq!(read.reset, Some(Duration::from_hours(1)));
        assert_eq!(read.limit, Some(1000));
        assert_eq!(read.window, Some(Duration::from_hours(24)));
        // The older dictionary form.
        let read = signal(&[("ratelimit", "limit=100, remaining=0, reset=30")]).unwrap();
        assert_eq!(read.remaining, 0);
        assert_eq!(read.limit, Some(100));
        assert_eq!(read.reset, Some(Duration::from_secs(30)));
    }

    #[test]
    fn of_several_families_the_fewest_left_speaks() {
        let read = signal(&[
            ("x-ratelimit-remaining", "10"),
            ("ratelimit", "\"x\";r=0;t=9"),
        ])
        .unwrap();
        assert_eq!((read.remaining, read.field), (0, "ratelimit"));
    }

    #[test]
    fn junk_says_nothing_and_never_panics() {
        for fields in [
            &[][..],
            &[("x-ratelimit-remaining", "")],
            &[("x-ratelimit-remaining", "-1")],
            &[("x-ratelimit-remaining", "1.5")],
            &[("x-ratelimit-remaining", "lots")],
            &[("ratelimit-remaining", ";w=60")],
            &[("ratelimit", "")],
            &[("ratelimit", "\"unterminated;r=0")],
            &[("ratelimit", ",,,;;;===")],
            &[("ratelimit", "\"a\";t=5")],
            &[("ratelimit", "r=0")],
        ] {
            assert_eq!(signal(fields), None, "{fields:?}");
        }
        // A number past a u64 saturates; a reset past the representable times is ignored.
        let read = signal(&[
            ("x-ratelimit-remaining", "99999999999999999999999"),
            ("x-ratelimit-reset", "99999999999999999999999"),
        ])
        .unwrap();
        assert_eq!(read.remaining, u64::MAX);
        // An overlong value is not read.
        let long = format!("0{}", " ".repeat(super::MAX_VALUE));
        assert_eq!(signal(&[("x-ratelimit-remaining", &long)]), None);
        // Members past the bound are not looked at.
        let many = vec!["\"a\";r=5"; 40].join(",") + ",\"z\";r=0";
        assert_eq!(signal(&[("ratelimit", &many)]).unwrap().remaining, 5);
        assert_eq!(split_outside_quotes("a,b,c", b',', 2), ["a", "b"]);
        assert_eq!(split_outside_quotes("\"a\\\",b\",c", b',', 9).len(), 2);
    }

    fn spent(reset: Option<u64>) -> Signal {
        Signal {
            remaining: 0,
            limit: None,
            reset: reset.map(Duration::from_secs),
            window: None,
            field: "x-ratelimit-remaining",
        }
    }

    #[test]
    fn holds_follow_statuses_and_a_spent_budget() {
        let fetch = Fetch::default();
        let at =
            |status, after, signal: Option<&Signal>| hold(status, after, signal, now(), &fetch);
        let secs = Duration::from_secs;
        // An answer that says nothing is left holds until the reset, and is not a refusal.
        assert_eq!(
            at(StatusCode::OK, None, Some(&spent(Some(90)))),
            Some((secs(90), Cause::Headers))
        );
        assert_eq!(
            at(StatusCode::NOT_FOUND, None, Some(&spent(Some(90)))),
            Some((secs(90), Cause::Headers))
        );
        // Without a reset (Docker Hub), for `rate_limit_hold`; a reset past holds nothing.
        assert_eq!(
            at(StatusCode::OK, None, Some(&spent(None))),
            Some((Duration::from_mins(1), Cause::Headers))
        );
        assert_eq!(at(StatusCode::OK, None, Some(&spent(Some(0)))), None);
        // Requests left: no hold.
        let left = Signal {
            remaining: 1,
            ..spent(Some(90))
        };
        assert_eq!(at(StatusCode::OK, None, Some(&left)), None);
        assert_eq!(at(StatusCode::OK, Some("30"), None), None);
        // A 403 is a rate limit only with a Retry-After or nothing left.
        assert_eq!(at(StatusCode::FORBIDDEN, None, None), None);
        assert_eq!(at(StatusCode::FORBIDDEN, None, Some(&left)), None);
        assert_eq!(
            at(StatusCode::FORBIDDEN, None, Some(&spent(Some(90)))),
            Some((secs(90), Cause::Status))
        );
        assert_eq!(
            at(StatusCode::FORBIDDEN, Some("30"), None),
            Some((secs(30), Cause::Status))
        );
        // A spent 403 whose reset is past still holds, as a 429 without Retry-After.
        assert_eq!(
            at(StatusCode::FORBIDDEN, None, Some(&spent(Some(0)))),
            Some((Duration::from_mins(1), Cause::Status))
        );
        // A 429: Retry-After first, then the reset, then `rate_limit_hold`.
        assert_eq!(
            at(
                StatusCode::TOO_MANY_REQUESTS,
                Some("5"),
                Some(&spent(Some(90)))
            ),
            Some((secs(5), Cause::Status))
        );
        assert_eq!(
            at(StatusCode::TOO_MANY_REQUESTS, None, Some(&spent(Some(90)))),
            Some((secs(90), Cause::Status))
        );
        assert_eq!(
            at(StatusCode::TOO_MANY_REQUESTS, None, Some(&left)),
            Some((Duration::from_mins(1), Cause::Status))
        );
        // A 503 only with Retry-After, as before.
        assert_eq!(
            at(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                Some(&spent(Some(90)))
            ),
            None
        );
        // Capped by `max_hold`; `0ms` turns every hold off.
        assert_eq!(
            at(StatusCode::OK, None, Some(&spent(Some(86_400)))),
            Some((Duration::from_hours(1), Cause::Headers))
        );
        let off = Fetch {
            max_hold: HumanDuration(Duration::ZERO),
            ..Fetch::default()
        };
        assert_eq!(
            hold(StatusCode::OK, None, Some(&spent(Some(90))), now(), &off),
            None
        );
    }
}
