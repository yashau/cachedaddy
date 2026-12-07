//! A request's [`Record`] as its response body ends: the access line and the metric point it
//! writes, on the body's end (its [`Tap`]) or on drop, when the client left first.

use tracing::info;

use super::{Record, addr, method_attribute, version_name};
use crate::body::Tap;
use crate::handler::Outcome;
use crate::metrics::{Count, Point};
use crate::stats::Finished;
use crate::telemetry;

/// Milliseconds since the Unix epoch, for an access line.
fn unix_ms(at: std::time::SystemTime) -> Option<u64> {
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// The result of a request whose client left before the response head.
const CLIENT_GONE: &str = "client_gone";

impl Drop for Record {
    fn drop(&mut self) {
        if !self.written {
            self.note.outcome = Some(Outcome {
                result: CLIENT_GONE,
                upstream: None,
            });
            self.finished(false);
        }
    }
}

impl Record {
    /// Why the cache answered a 5xx, for the access line's `error`: what the response noted, or
    /// for upstream's own 5xx passed on, that upstream answered it.
    fn cause(&self, upstream_status: Option<u16>) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(error) = self.note.error.as_deref() {
            return Some(std::borrow::Cow::Borrowed(error));
        }
        let status = self.status.filter(|status| *status >= 500)?;
        let upstream = upstream_status.filter(|upstream| *upstream == status)?;
        let upstream = http::StatusCode::from_u16(upstream).ok()?;
        Some(format!("upstream answered {upstream}").into())
    }

    /// Records the request's outcome on its span, when an exporter takes spans.
    fn trace(
        &self,
        cache: Option<&str>,
        result: &str,
        complete: bool,
        upstream_status: Option<u16>,
        error: Option<&str>,
    ) {
        let span = &self.span;
        if span.is_disabled() {
            return;
        }
        let method = method_attribute(self.method.as_str());
        match cache {
            Some(cache) => span.record("otel.name", format!("{method} {cache}")),
            None => span.record("otel.name", method),
        };
        span.record("http.response.status_code", self.status);
        span.record("http.response.body.size", self.bytes);
        span.record("cachedaddy.result", result);
        span.record("cachedaddy.complete", complete);
        span.record(
            "cachedaddy.ttfb_ms",
            self.ttfb.map(|ttfb| ttfb.as_secs_f64() * 1000.0),
        );
        if let Some(upstream) = upstream_status {
            span.record("cachedaddy.upstream_status", upstream);
        }
        match self.status {
            Some(status) if status >= 500 => {
                span.record("error.type", status.to_string());
                match error {
                    Some(error) => span.record("otel.status_message", error),
                    None => span.record("otel.status_message", format!("answered {status}")),
                };
            }
            Some(_) => {}
            None => {
                span.record("error.type", CLIENT_GONE);
                span.record("otel.status_message", "the client left before the response");
            }
        }
    }
}

impl Tap for Record {
    fn sent(&mut self, len: usize) {
        self.bytes += len as u64;
    }

    fn finished(&mut self, complete: bool) {
        if std::mem::replace(&mut self.written, true) {
            return;
        }
        // HTTP/1 stops polling a body once its `Content-Length` is sent, so it never sees the
        // end: a body that sent that many bytes went out whole.
        let complete = complete || self.length.is_some_and(|length| self.bytes == length);
        let elapsed = self.started.elapsed();
        let cache = self.cache.as_ref().map(|route| route.name.as_str());
        // A handler that does not say what it did.
        let result = self
            .note
            .outcome
            .map_or("unknown", |outcome| outcome.result);
        let upstream_ms = self
            .note
            .outcome
            .and_then(|outcome| outcome.upstream)
            .map(|upstream| upstream.as_secs_f64() * 1000.0);
        let ttfb_ms = self.ttfb.map(|ttfb| ttfb.as_secs_f64() * 1000.0);
        // What upstream (or the replica fetching for it) answered, when it was asked.
        let upstream_status = self
            .note
            .forward
            .and_then(|forward| forward.status)
            .map(|status| status.as_u16());
        let error = self.cause(upstream_status);
        let error = error.as_deref();
        let served = self.note.served.as_ref();
        let key = served.map(|served| served.key.as_str());
        let fetched_at_ms = served.and_then(|served| unix_ms(served.fetched_at?));
        let stale_fetched_at_ms = served.and_then(|served| unix_ms(served.stale_fetched_at?));
        self.trace(cache, result, complete, upstream_status, error);
        let span = &self.span;
        let entered = span.enter();
        info!(
            target: "cachedaddy::access",
            // The message `"request"` after the fields would give, first as it would be, as a
            // plain string: not formatted through `format_args!` on every line.
            message = "request",
            method = self.method.as_str(),
            host = self.host.as_deref().unwrap_or(""),
            path = self.path.as_str(),
            status = self.status,
            bytes = self.bytes,
            complete,
            duration_ms = elapsed.as_secs_f64() * 1000.0,
            ttfb_ms,
            cache = cache.unwrap_or(""),
            result,
            upstream_ms,
            upstream_status,
            error,
            key,
            fetched_at_ms,
            stale_fetched_at_ms,
            min_age = self.note.min_age.map(|note| note.decision),
            min_age_held = self.note.min_age.map(|note| note.held),
            principal = self.principal.as_deref(),
            client = addr::AddrText::new(self.client).as_str(),
            trace_id = self.trace_id.as_str()
        );
        drop(entered);
        telemetry::end(span);
        // Only routed requests name their host and cache: an unknown Host must not mint series.
        if let Some(route) = &self.cache {
            let tallies = &self.metrics.cache.requests.tallies;
            tallies.add(route, Count::BytesServed, self.bytes);
            // A write names its group once its token or signed URL is verified (the Actions
            // cache's repository), in the note; any other request when it is classified.
            let group = self.group.get().or(self.note.group.as_ref());
            self.metrics.stats.request(&Finished {
                cache: route.name.as_str(),
                group: group.map(String::as_str),
                kind: self.stats_type.get().copied(),
                client: self.client,
                result,
                stale: stale_fetched_at_ms.is_some(),
                status: self.status,
                bytes: self.bytes,
            });
        }
        let point = Point {
            method: method_attribute(self.method.as_str()),
            scheme: self.scheme,
            version: version_name(self.version),
            status: self.status,
            routed: self
                .cache
                .as_deref()
                .and_then(|route| Some((route, self.host.as_deref()?))),
        };
        self.metrics.request(elapsed.as_secs_f64(), &point);
    }
}
