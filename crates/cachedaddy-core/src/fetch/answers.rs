//! The answers the fetcher writes itself (plain text, a remembered 404 or 410, upstream's own
//! answer for a missing object, a 503 while upstreams are held) and the notes a response
//! carries for its access line.

use std::time::{Duration, SystemTime};

use cachedaddy_api::EntryKey;
use http::{HeaderValue, StatusCode, header};

use super::memory::{Cached, Missing};
use crate::body::Body;
use crate::handler::{Forward, Outcome, Response, Served};

/// A plain-text response; a 5xx's message is its access line's `error` too.
pub(super) fn plain(status: StatusCode, message: &str) -> Response {
    let mut response = Response::new(Body::full(format!("{message}\n")));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if status.is_server_error() {
        response.body_mut().note_mut().error = Some(message.into());
    }
    response
}

/// The answer a remembered 404 or 410 (or refusal) gives: upstream's own if it was kept, else
/// its message.
pub(super) fn remembered(negative: &Cached) -> Response {
    let Cached::Negative {
        status,
        message,
        answer,
        ..
    } = negative
    else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "not a remembered status");
    };
    let status = StatusCode::from_u16(*status).unwrap_or(StatusCode::NOT_FOUND);
    match answer {
        Some(answer) => missing(status, answer),
        None => plain(
            status,
            message
                .as_deref()
                .unwrap_or("not found upstream (remembered)"),
        ),
    }
}

/// Upstream's own answer for a missing object, as it came: noted verbatim ([`crate::handler::Note`]), so the
/// protocol's error wording leaves it alone.
pub(super) fn missing(status: StatusCode, answer: &Missing) -> Response {
    let mut response = Response::new(Body::full(answer.body.clone()));
    *response.status_mut() = status;
    if let Some(content_type) = &answer.content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type.clone());
    }
    for (name, value) in &answer.fields {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response.body_mut().note_mut().verbatim = true;
    response
}

/// Names the entry a cached answer is about, for its access line ([`Served`]).
pub(super) fn with_served(
    mut response: Response,
    key: &EntryKey,
    fetched_at: Option<SystemTime>,
    stale_fetched_at: Option<SystemTime>,
) -> Response {
    response.body_mut().note_mut().served = Some(Served {
        key: key.key.as_str().to_owned(),
        fetched_at,
        stale_fetched_at,
    });
    response
}

/// Says how the request went upstream, for the response's `Cache-Status`.
pub(super) fn with_forward(mut response: Response, forward: Forward) -> Response {
    response.body_mut().note_mut().forward = Some(forward);
    response
}

pub(super) fn with_outcome(
    mut response: Response,
    result: &'static str,
    upstream: Option<Duration>,
) -> Response {
    response.body_mut().note_mut().outcome = Some(Outcome { result, upstream });
    response
}

/// The longest `Retry-After` a client is told while an upstream is held, whatever is left of the
/// hold: clients that honour it (pip sleeps it before each retry) ask again within a minute, and
/// are answered at once while the hold lasts.
const MAX_CLIENT_RETRY_AFTER: u64 = 60;

/// A 503 for a request whose upstreams are held until `until`, with a `Retry-After` of the
/// whole seconds left (at least one), at most [`MAX_CLIENT_RETRY_AFTER`].
pub(super) fn held_response(until: SystemTime, message: &str) -> Response {
    let left = until.duration_since(SystemTime::now()).unwrap_or_default();
    let seconds =
        (left.as_secs() + u64::from(left.subsec_nanos() > 0)).clamp(1, MAX_CLIENT_RETRY_AFTER);
    let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, message);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
}
