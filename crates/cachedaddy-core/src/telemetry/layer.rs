//! The `tracing` layer that turns events into [`LogRecord`]s and the core's spans into
//! [`SpanRecord`]s for the exporters, with W3C trace context.
//!
//! Spans for export are the core's own, at target [`SPANS`]; nothing else's spans are kept. A span
//! takes its trace from its parent span, or for a root (a request) from the fields the router
//! gives it: `trace.id`, and `trace.parent` and `trace.sampled` when the client sent a valid
//! `traceparent`. A span's other fields are its attributes, except `otel.name` (its name, instead
//! of the static one), `otel.kind` (`server`, `client`, else internal) and `otel.status_message`
//! (set when it failed).

use std::fmt::{self, Write as _};
use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::time::SystemTime;

use cachedaddy_api::{
    Attributes, Level, LogRecord, SpanId, SpanKind, SpanRecord, SpanStatus, TraceId, Value,
};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes as SpanAttributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter, Layer};
use tracing_subscriber::registry::LookupSpan;

use super::Hub;

/// The target of the core's spans, the only spans exported.
pub const SPANS: &str = "cachedaddy::span";

/// The target of the exporters' own logs, which are never exported: a failing exporter would
/// otherwise feed itself.
pub(crate) const OWN: &str = "cachedaddy::export";

/// A span's place in its trace.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    pub(crate) trace: TraceId,
    pub(crate) span: SpanId,
    /// The client's sampled flag for the trace, if it started it.
    pub(crate) parent_sampled: Option<bool>,
    /// Whether any exporter keeps the trace.
    pub(crate) sampled: bool,
}

/// What the layer keeps of an open span, in its extensions.
struct State {
    context: Place,
    parent: Option<SpanId>,
    name: String,
    kind: SpanKind,
    start: SystemTime,
    /// When it ended, if the code said so before it closed (see [`super::end`]).
    end: Option<SystemTime>,
    attributes: Attributes,
    error: Option<String>,
}

impl State {
    fn set(&mut self, key: &str, value: Value) {
        match key {
            "otel.name" => self.name = value.to_string(),
            "otel.kind" => {
                self.kind = match value.to_string().as_str() {
                    "server" => SpanKind::Server,
                    "client" => SpanKind::Client,
                    _ => SpanKind::Internal,
                };
            }
            "otel.status_message" => self.error = Some(value.to_string()),
            "trace.id" | "trace.parent" | "trace.sampled" => {}
            _ => {
                if let Some(slot) = self.attributes.iter_mut().find(|(k, _)| k == key) {
                    slot.1 = value;
                } else {
                    self.attributes.push((key.to_owned(), value));
                }
            }
        }
    }
}

/// A fresh random 64-bit number, never zero: a count hashed with `SipHash` under a random key, both
/// the thread's own, so these are unpredictable (ids need no more) and cost no shared counter.
pub(crate) fn random() -> u64 {
    use std::cell::Cell;
    thread_local! {
        static KEY: RandomState = RandomState::new();
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }
    loop {
        let count = COUNT.with(|count| {
            let next = count.get().wrapping_add(1);
            count.set(next);
            next
        });
        let value = KEY.with(|key| key.hash_one(count));
        if value != 0 {
            return value;
        }
    }
}

/// Parses 2n lowercase hex digits into n bytes.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        let pair = text.get(2 * i..2 * i + 2)?;
        if !pair.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    bytes.iter().any(|b| *b != 0).then_some(bytes)
}

/// A field visitor collecting typed values, and the message apart.
#[derive(Default)]
struct Fields {
    message: Option<String>,
    values: Attributes,
}

impl Fields {
    fn push(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.values.push((field.name().to_owned(), value));
        }
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.values.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

impl Visit for Fields {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(field, Value::F64(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field, Value::I64(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        let value = i64::try_from(value).map_or_else(|_| Value::Str(value.to_string()), Value::I64);
        self.push(field, value);
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field, Value::Bool(value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, Value::Str(value.to_owned()));
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.push(field, Value::Str(value.to_string()));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push(field, Value::Str(format!("{value:?}")));
    }
}

/// The target of the access lines, one per request (see the router).
pub const ACCESS: &str = "cachedaddy::access";

/// What decides whether an access line ships, read from its fields without formatting any but
/// the trace id, and that only when an exporter samples by it and no span gave it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Access {
    /// The response's status; none when the client left before the response head.
    pub(crate) status: Option<u64>,
    /// Whether the body went out whole.
    pub(crate) complete: bool,
    /// How long the request took.
    pub(crate) duration_ms: f64,
    /// The router or handler said `error`.
    pub(crate) error_result: bool,
    /// The request's trace.
    pub(crate) trace: Option<TraceId>,
    /// Whether to read the trace from the `trace_id` field.
    pub(crate) want_trace: bool,
}

impl Default for Access {
    fn default() -> Self {
        Self {
            status: None,
            complete: true,
            duration_ms: 0.0,
            error_result: false,
            trace: None,
            want_trace: false,
        }
    }
}

impl Access {
    /// Whether the request failed: a 5xx, no response, a body cut short, or an `error`. A 4xx
    /// did not: a cache answers 404 to probes all day. The one definition, for the exporters'
    /// `access = "errors"` and for the line's [`level`](Self::level).
    pub(crate) fn failed(&self) -> bool {
        self.status.is_none_or(|status| status >= 500) || !self.complete || self.error_result
    }

    /// The level the line counts at against a level below `info`, whether stdout's (the
    /// process's) or an exporter's: `error` if the request [failed](Self::failed), `warn` for
    /// another 4xx, else `info`. The line itself stays `info`.
    pub(crate) fn level(&self) -> Level {
        if self.failed() {
            Level::Error
        } else if self.status.is_some_and(|status| status >= 400) {
            Level::Warn
        } else {
            Level::Info
        }
    }

    fn trace_from(&mut self, text: &str) {
        self.trace = unhex::<16>(text).map(TraceId);
    }
}

impl Visit for Access {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "status" => self.status = Some(value),
            "duration_ms" => {
                self.duration_ms = f64::from(u32::try_from(value).unwrap_or(u32::MAX));
            }
            _ => {}
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            self.record_u64(field, value);
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "duration_ms" {
            self.duration_ms = value;
        }
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "complete" {
            self.complete = value;
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "result" => self.error_result = value == "error",
            "trace_id" if self.want_trace => self.trace_from(value),
            _ => {}
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if self.want_trace && field.name() == "trace_id" {
            let mut hex = Hex::default();
            if write!(hex, "{value:?}").is_ok()
                && let Ok(text) = std::str::from_utf8(&hex.bytes[..hex.len])
            {
                self.trace_from(text);
            }
        }
    }
}

/// A trace id's 32 hex digits, written on the stack.
#[derive(Default)]
struct Hex {
    bytes: [u8; 32],
    len: usize,
}

impl fmt::Write for Hex {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        let slot = self.bytes.get_mut(self.len..end).ok_or(fmt::Error)?;
        slot.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// The layer feeding the exporters.
pub(crate) struct Export {
    pub(crate) hub: Arc<Hub>,
}

impl<S> Layer<S> for Export
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &SpanAttributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        let parent = span
            .parent()
            .and_then(|parent| parent.extensions().get::<State>().map(|s| s.context));
        let (trace, parent_id, parent_sampled) = if let Some(parent) = parent {
            (parent.trace, Some(parent.span), parent.parent_sampled)
        } else {
            let text = |key| match fields.get(key) {
                Some(Value::Str(text)) => Some(text.as_str()),
                _ => None,
            };
            let trace = text("trace.id").and_then(unhex::<16>).map(TraceId);
            let remote = text("trace.parent").and_then(unhex::<8>).map(SpanId);
            let sampled = match fields.get("trace.sampled") {
                Some(Value::Bool(sampled)) => Some(*sampled),
                _ => None,
            };
            let trace = trace.unwrap_or_else(|| {
                let mut id = [0; 16];
                id[..8].copy_from_slice(&random().to_be_bytes());
                id[8..].copy_from_slice(&random().to_be_bytes());
                TraceId(id)
            });
            (trace, remote, remote.and(sampled))
        };
        let mut state = State {
            context: Place {
                trace,
                span: SpanId(random().to_be_bytes()),
                parent_sampled,
                sampled: self.hub.keeps(trace, parent_sampled),
            },
            parent: parent_id,
            name: attrs.metadata().name().to_owned(),
            kind: SpanKind::Internal,
            start: SystemTime::now(),
            end: None,
            attributes: Vec::new(),
            error: None,
        };
        for (key, value) in fields.values {
            state.set(&key, value);
        }
        span.extensions_mut().insert(state);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = Fields::default();
        values.record(&mut fields);
        if let Some(state) = span.extensions_mut().get_mut::<State>() {
            for (key, value) in fields.values {
                state.set(&key, value);
            }
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let Some(state) = span.extensions_mut().remove::<State>() else {
            return;
        };
        if !state.context.sampled {
            return;
        }
        let record = SpanRecord {
            trace_id: state.context.trace,
            span_id: state.context.span,
            parent_id: state.parent,
            name: state.name,
            kind: state.kind,
            start: state.start,
            end: state.end.unwrap_or_else(SystemTime::now),
            attributes: state.attributes,
            status: state.error.map_or(SpanStatus::Unset, SpanStatus::Error),
        };
        self.hub.span(&record, state.context.parent_sampled);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let context = ctx
            .event_span(event)
            .and_then(|span| span.extensions().get::<State>().map(|s| s.context));
        let meta = event.metadata();
        // An access line is weighed before anything is formatted or allocated for it.
        let access = (meta.target() == ACCESS).then(|| {
            let mut access = Access {
                trace: context.map(|c| c.trace),
                want_trace: context.is_none() && self.hub.access_trace(),
                ..Access::default()
            };
            event.record(&mut access);
            access
        });
        self.hub.log(level(*meta.level()), access.as_ref(), || {
            let mut fields = Fields::default();
            event.record(&mut fields);
            LogRecord {
                time: SystemTime::now(),
                level: level(*meta.level()),
                target: meta.target().to_owned(),
                message: fields.message.unwrap_or_default(),
                fields: fields.values,
                trace_id: context.map(|c| c.trace),
                span_id: context.map(|c| c.span),
            }
        });
    }
}

fn level(level: tracing::Level) -> Level {
    match level {
        tracing::Level::ERROR => Level::Error,
        tracing::Level::WARN => Level::Warn,
        tracing::Level::INFO => Level::Info,
        tracing::Level::DEBUG => Level::Debug,
        tracing::Level::TRACE => Level::Trace,
    }
}

/// Targets whose events are never exported: the exporters' own, and below `WARN` the HTTP and
/// TLS stacks the exporters use themselves, so exporting at `debug` cannot feed itself.
fn excluded(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    let crate_name = target.split("::").next().unwrap_or(target);
    target.starts_with(OWN)
        || (*meta.level() > tracing::Level::WARN
            && matches!(
                crate_name,
                "hyper" | "hyper_util" | "hyper_rustls" | "h2" | "rustls" | "tokio_rustls"
            ))
}

/// Which events and spans reach the exporters' layer: events the `[log] level` filter passes,
/// at a level some exporter takes; the core's spans while some exporter takes spans. Decided per
/// call, since exporters start after the layer is installed.
pub(crate) struct Gate<F> {
    pub(crate) hub: Arc<Hub>,
    /// The `[log] level` filter (one that can be reloaded, in the binary).
    pub(crate) events: F,
    /// Whether any exporter is configured, so spans may be wanted.
    pub(crate) spans_possible: bool,
}

impl<S, F> Filter<S> for Gate<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    F: Filter<S>,
{
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        if meta.is_span() {
            return meta.target() == SPANS && self.hub.takes_spans();
        }
        // An access line counts at its status's level, known only from its fields.
        let level = if meta.target() == ACCESS {
            Level::Error
        } else {
            level(*meta.level())
        };
        self.hub.takes_logs(level)
            && !excluded(meta)
            && Filter::<S>::enabled(&self.events, meta, cx)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if meta.is_span() {
            return if meta.target() == SPANS && self.spans_possible {
                Interest::sometimes()
            } else {
                Interest::never()
            };
        }
        if excluded(meta) || Filter::<S>::callsite_enabled(&self.events, meta).is_never() {
            Interest::never()
        } else {
            Interest::sometimes()
        }
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        Filter::<S>::event_enabled(&self.events, event, cx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        let events = Filter::<S>::max_level_hint(&self.events);
        if self.spans_possible {
            Some(events.map_or(LevelFilter::INFO, |hint| hint.max(LevelFilter::INFO)))
        } else {
            events
        }
    }

    fn on_new_span(&self, attrs: &SpanAttributes<'_>, id: &Id, ctx: Context<'_, S>) {
        Filter::<S>::on_new_span(&self.events, attrs, id, ctx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        Filter::<S>::on_record(&self.events, id, values, ctx);
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        Filter::<S>::on_enter(&self.events, id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        Filter::<S>::on_exit(&self.events, id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        Filter::<S>::on_close(&self.events, id, ctx);
    }
}

/// Reads or changes the layer's state of `span`, if it has one: through the registry the global
/// subscriber is built on.
fn with_state<T>(span: &tracing::Span, f: impl FnOnce(&mut State) -> T) -> Option<T> {
    span.with_subscriber(|(id, dispatch)| {
        let registry = dispatch.downcast_ref::<tracing_subscriber::Registry>()?;
        let data = registry.span(id)?;
        let mut extensions = data.extensions_mut();
        extensions.get_mut::<State>().map(f)
    })
    .flatten()
}

/// The W3C `traceparent` naming `span`, if it is exported: `00-<trace>-<span>-<flags>`.
pub(crate) fn traceparent(span: &tracing::Span) -> Option<String> {
    with_state(span, |state| {
        let c = state.context;
        format!(
            "00-{}-{}-{}",
            c.trace,
            c.span,
            if c.sampled { "01" } else { "00" }
        )
    })
}

/// Marks `span` ended now, though it closes later (a request's span outlives its response while
/// a fetch it started still runs).
pub(crate) fn end(span: &tracing::Span) {
    with_state(span, |state| state.end = Some(SystemTime::now()));
}
