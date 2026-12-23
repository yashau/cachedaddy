//! The `Cache-Status` field (RFC 9211) on a cache's answers: what the cache did with the request,
//! read from the note its handler left (the docs, *Response headers*).
//!
//! One member, this cache's, identified as `cachedaddy`. A hit costs nothing per request: an
//! entry's shared head (`fetch/hot.rs`) already carries [`HIT`], so its clone brings the field
//! and the router leaves it as it is; inserting a field into a cloned head would grow its table,
//! an allocation per hit. Every other value is set by the router, replacing the head's where
//! there is one; only an answer that went upstream formats its value, beside the round trip it
//! already made.

use std::fmt::Write as _;

use http::{HeaderName, HeaderValue};

use crate::handler::{Note, Response};

/// The field's name.
pub(crate) static NAME: HeaderName = HeaderName::from_static("cache-status");

/// Served from storage without asking upstream: a fresh entry, or a remembered 404 or 410.
pub(crate) static HIT: HeaderValue = HeaderValue::from_static("cachedaddy; hit");

/// Served from storage past its freshness, because upstream failed or a revalidation was slow:
/// the `Warning` field says which.
static STALE: HeaderValue = HeaderValue::from_static("cachedaddy; hit; detail=stale");

/// The field's value for an answer.
#[derive(Debug, PartialEq, Eq)]
enum Value {
    /// [`HIT`].
    Hit,
    /// Any other.
    Other(HeaderValue),
}

/// The value for an answer with `note`; `None` for one the cache made itself without a lookup
/// or upstream's answer (a refusal, an error, a synthesised document), which RFC 9211 leaves
/// without one.
fn value(note: &Note) -> Option<Value> {
    match note.outcome?.result {
        "hit" | "negative" => return Some(Value::Hit),
        "stale" => return Some(Value::Other(STALE.clone())),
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
    HeaderValue::try_from(text).ok().map(Value::Other)
}

/// Sets `response`'s field from its note, or takes it out when `enabled` is false (the
/// top-level `cache_status`). A head that carries [`HIT`] (an entry's, [`Note::hit_field`])
/// keeps it for a hit, has it replaced for any other answer, and loses it when the answer gets
/// none.
pub(crate) fn mark(response: &mut Response, enabled: bool) {
    if !enabled {
        response.headers_mut().remove(&NAME);
        return;
    }
    let note = response.body().note();
    let carried = note.hit_field;
    let value = value(note);
    let headers = response.headers_mut();
    match value {
        Some(Value::Hit) if carried => {}
        Some(Value::Hit) => {
            headers.insert(NAME.clone(), HIT.clone());
        }
        Some(Value::Other(value)) => {
            headers.insert(NAME.clone(), value);
        }
        None if carried => {
            headers.remove(&NAME);
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http::StatusCode;

    use super::*;
    use crate::body::Body;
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
        let mut response = Response::new(Body::empty());
        *response.body_mut().note_mut() = note.clone();
        mark(&mut response, true);
        let value = response.headers().get(&NAME)?;
        Some(value.to_str().unwrap().to_owned())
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
                note("miss", Some(forward(Fwd::UriMiss, ok, false, false))),
                "cachedaddy; fwd=uri-miss; fwd-status=200",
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

    /// An entry's head carries the hit's field: kept for a hit, replaced for anything else,
    /// taken out when the field is off or the answer gets none.
    #[test]
    fn a_head_that_carries_the_hit_is_kept_replaced_or_cleared() {
        let marked = |result, forward, enabled| {
            let mut response = Response::new(Body::empty());
            response.headers_mut().insert(NAME.clone(), HIT.clone());
            let mut note = note(result, forward);
            note.hit_field = true;
            *response.body_mut().note_mut() = note;
            mark(&mut response, enabled);
            response
                .headers()
                .get_all(&NAME)
                .iter()
                .map(|v| v.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(marked("hit", None, true), ["cachedaddy; hit"]);
        assert_eq!(
            marked("stale", None, true),
            ["cachedaddy; hit; detail=stale"]
        );
        let revalidated = Forward {
            reason: Fwd::Stale,
            status: Some(StatusCode::NOT_MODIFIED),
            stored: true,
            collapsed: false,
        };
        assert_eq!(
            marked("revalidated", Some(revalidated), true),
            ["cachedaddy; fwd=stale; fwd-status=304; stored"]
        );
        assert_eq!(marked("hit", None, false), Vec::<String>::new());
        assert_eq!(marked("error", None, true), Vec::<String>::new());
    }
}
