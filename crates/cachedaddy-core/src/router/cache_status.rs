//! The `Cache-Status` field (RFC 9211) on a cache's answers: what the cache did with the request,
//! read from the note its handler left (the docs, *Response headers*).
//!
//! One member, this cache's, identified as `cachedaddy`. A hit's value is a static string, so
//! setting it copies a pointer: no allocation, no shared reference count. Only an answer that
//! went upstream formats one, beside the round trip it already made.

use std::fmt::Write as _;

use http::{HeaderName, HeaderValue};

use crate::handler::Note;

/// The field's name.
static NAME: HeaderName = HeaderName::from_static("cache-status");

/// Served from storage without asking upstream: a fresh entry, or a remembered 404 or 410.
static HIT: HeaderValue = HeaderValue::from_static("cachedaddy; hit");

/// Served from storage past its freshness, because upstream failed or a revalidation was slow:
/// the `Warning` field says which.
static STALE: HeaderValue = HeaderValue::from_static("cachedaddy; hit; detail=stale");

/// The value for an answer with `note`; `None` for one the cache made
/// itself without a lookup or upstream's answer (a refusal, an error, a synthesised document),
/// which RFC 9211 leaves without one.
pub(super) fn value(note: &Note) -> Option<HeaderValue> {
    match note.outcome?.result {
        "hit" | "negative" => return Some(HIT.clone()),
        "stale" => return Some(STALE.clone()),
        _ => {}
    }
    let forward = note.forward?;
    let mut text = String::with_capacity(64);
    text.push_str("cachedaddy; fwd=");
    text.push_str(forward.reason.token());
    if let Some(answered) = forward.status {
        let _ = write!(text, "; fwd-status={}", answered.as_u16());
    }
    if forward.stored {
        text.push_str("; stored");
    }
    if forward.collapsed {
        text.push_str("; collapsed");
    }
    HeaderValue::try_from(text).ok()
}

/// Sets the field on `response` from its note.
pub(super) fn mark(response: &mut crate::handler::Response) {
    if let Some(value) = value(response.body().note()) {
        response.headers_mut().insert(NAME.clone(), value);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http::StatusCode;

    use super::*;
    use crate::handler::{Forward, Fwd, Outcome};

    fn note(result: &'static str, forward: Option<Forward>) -> Note {
        Note {
            outcome: Some(Outcome {
                result,
                upstream: forward.map(|_| Duration::from_millis(1)),
            }),
            forward,
            ..Note::default()
        }
    }

    fn text(note: &Note) -> Option<String> {
        value(note).map(|v| v.to_str().unwrap().to_owned())
    }

    #[test]
    fn answers_from_storage_are_hits() {
        for result in ["hit", "negative"] {
            assert_eq!(
                text(&note(result, None)).as_deref(),
                Some("cachedaddy; hit")
            );
        }
        assert_eq!(
            text(&note("stale", None)).as_deref(),
            Some("cachedaddy; hit; detail=stale")
        );
    }

    #[test]
    fn forwarded_answers_say_why_and_what_upstream_said() {
        let forward = |reason, status, stored, collapsed| Forward {
            reason,
            status,
            stored,
            collapsed,
        };
        let ok = Some(StatusCode::OK);
        let cases = [
            (
                note("miss", Some(forward(Fwd::UriMiss, ok, true, false))),
                "cachedaddy; fwd=uri-miss; fwd-status=200; stored",
            ),
            (
                note(
                    "revalidated",
                    Some(forward(
                        Fwd::Stale,
                        Some(StatusCode::NOT_MODIFIED),
                        true,
                        false,
                    )),
                ),
                "cachedaddy; fwd=stale; fwd-status=304; stored",
            ),
            (
                note("coalesced", Some(forward(Fwd::UriMiss, None, true, true))),
                "cachedaddy; fwd=uri-miss; stored; collapsed",
            ),
            (
                note("pass", Some(forward(Fwd::Bypass, ok, false, false))),
                "cachedaddy; fwd=bypass; fwd-status=200",
            ),
        ];
        for (note, expected) in cases {
            assert_eq!(text(&note).as_deref(), Some(expected));
        }
    }

    #[test]
    fn answers_the_cache_made_itself_have_none() {
        for result in ["miss", "pass", "synthesised", "denied", "withheld", "error"] {
            assert_eq!(text(&note(result, None)), None, "{result}");
        }
        assert_eq!(text(&Note::default()), None);
    }
}
