//! The exporter trait: telemetry sent off the machine (OTLP, Loki, Sentry), and the owned shapes
//! of the logs, spans and metrics it is given.

use std::fmt::{self, Debug};
use std::time::SystemTime;

use bytes::Bytes;

use crate::{Headers, Result};

/// Turns telemetry into the HTTP requests that ship it to one destination. Nothing leaves the
/// machine unless an exporter is configured (R37).
///
/// An exporter never touches the network: it encodes, and the core sends. That keeps every
/// exporter on one path the core bounds.
///
/// **The core guarantees:** it collects the signals [`Exporter::takes`] names into a bounded
/// queue per exporter and signal, never on a request's path; when a queue is full it drops the
/// new signal and counts it (`cachedaddy.exporter.dropped`); a background task hands the queue to
/// [`Exporter::encode`] in batches (by size or by time, whichever comes first), sends each
/// [`Push`] with the exporter's timeout and TLS settings, and asks [`Exporter::accepted`] about
/// the answer; a push that could not be sent (no connection, no answer in time) or that
/// [`Exporter::retryable`] says may succeed later is sent again a few times with backoff, within
/// a bound per batch, while new signals keep queueing; a batch that fails to encode, or is still
/// not sent or not accepted, is dropped and counted, so a slow or dead endpoint costs a queue's
/// worth of memory at most. At shutdown it collects the metrics once more and sends what is
/// queued, within the grace period.
/// Its own logs about exporting are never exported, so a failing exporter cannot feed itself.
///
/// **A plugin must:** encode without I/O or blocking; take the signals it ships and ignore the
/// rest; never put a secret in an error message.
pub trait Exporter: Send + Sync + Debug {
    /// The signals it ships. Asked once, when the exporter starts.
    fn takes(&self) -> Takes;

    /// The requests that ship one batch, in order: usually one; an endpoint that takes one item
    /// per request (a Sentry event) gets one per item.
    ///
    /// # Errors
    ///
    /// If the batch cannot be encoded; it is dropped and counted.
    fn encode(&self, batch: &Batch) -> Result<Vec<Push>>;

    /// Whether the endpoint took a push, from its answer. By default any 2xx status.
    ///
    /// # Errors
    ///
    /// Why it did not, for the log line; the push is sent again if [`Exporter::retryable`] says
    /// so, else its batch is dropped and counted.
    fn accepted(&self, answer: &Answer) -> std::result::Result<(), String> {
        if (200..300).contains(&answer.status) {
            Ok(())
        } else {
            Err(format!("answered {}", answer.status))
        }
    }

    /// Whether a push [`Exporter::accepted`] refused may succeed if sent again: by default a 429
    /// or a 5xx status. Never a refusal that will be the same next time (400, 401, 403, 413).
    /// The core honours the answer's `Retry-After` within its bound.
    fn retryable(&self, answer: &Answer) -> bool {
        answer.status == 429 || (500..600).contains(&answer.status)
    }
}

/// What an exporter ships.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Takes {
    /// Log lines at this level or more severe, if any; the core's `[log] level` filters first.
    pub logs: Option<Level>,
    /// Spans, if any, sampled so.
    pub spans: Option<Sampler>,
    /// Metrics, if any: every instrument, collected at this interval.
    pub metrics: Option<std::time::Duration>,
}

/// Which traces an exporter ships. Decided once per trace, from its trace id, so every exporter
/// with the same settings keeps the same traces, whole.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sampler {
    /// The share of traces kept, from 0.0 (none) to 1.0 (all).
    pub ratio: f64,
    /// Whether a trace the client started follows the client's choice (its `traceparent`'s
    /// sampled flag) instead of `ratio`.
    pub parent_based: bool,
}

impl Sampler {
    /// Every trace.
    pub const ALWAYS: Self = Self {
        ratio: 1.0,
        parent_based: true,
    };

    /// Whether a trace is kept: by the client's flag if it gave one and this follows it, else
    /// by comparing the trace id's last eight bytes with `ratio`, as OpenTelemetry's
    /// `TraceIdRatioBased` does.
    #[must_use]
    pub fn keeps(&self, trace: TraceId, parent_sampled: Option<bool>) -> bool {
        if self.parent_based
            && let Some(sampled) = parent_sampled
        {
            return sampled;
        }
        if self.ratio >= 1.0 {
            return true;
        }
        if self.ratio <= 0.0 || self.ratio.is_nan() {
            return false;
        }
        let mut low = [0; 8];
        low.copy_from_slice(&trace.0[8..]);
        let value = u64::from_be_bytes(low) >> 1;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a ratio in (0, 1) scaled to 63 bits fits"
        )]
        let bound = (self.ratio * (1u64 << 63) as f64) as u64;
        value < bound
    }
}

/// One batch of one signal, in the order the signals happened.
#[derive(Debug, Clone, PartialEq)]
pub enum Batch {
    /// Log lines.
    Logs(Vec<LogRecord>),
    /// Finished spans.
    Spans(Vec<SpanRecord>),
    /// One collection of every instrument (cumulative since the process started).
    Metrics(Vec<Metric>),
}

impl Batch {
    /// How many signals it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Logs(logs) => logs.len(),
            Self::Spans(spans) => spans.len(),
            Self::Metrics(metrics) => metrics.len(),
        }
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One HTTP request an exporter wants sent: always a POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    /// The absolute `http` or `https` URL.
    pub url: String,
    /// Its header fields, `content-type` among them. The core adds `user-agent` and
    /// `content-length`.
    pub headers: Headers,
    /// The body, already coded as the headers say.
    pub body: Bytes,
    /// Sent over HTTP/2 only: by prior knowledge to an `http` URL, by ALPN to an `https` one
    /// (gRPC). Otherwise HTTP/1.1, or HTTP/2 when TLS's ALPN picks it.
    pub http2: bool,
}

/// What the endpoint answered to a [`Push`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The status code.
    pub status: u16,
    /// The header fields.
    pub headers: Headers,
    /// The trailer fields (gRPC's status is in them).
    pub trailers: Headers,
    /// The start of the body (at most 4 KiB), for error messages.
    pub body: Bytes,
}

/// A W3C trace id: 16 bytes, never all zero.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraceId(pub [u8; 16]);

/// A W3C span id: 8 bytes, never all zero.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpanId(pub [u8; 8]);

fn hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

impl fmt::Display for TraceId {
    /// 32 lowercase hex digits, as in `traceparent`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, &self.0)
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, &self.0)
    }
}

impl fmt::Display for SpanId {
    /// 16 lowercase hex digits, as in `traceparent`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, &self.0)
    }
}

impl fmt::Debug for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, &self.0)
    }
}

/// An attribute or field value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Text.
    Str(String),
    /// A boolean.
    Bool(bool),
    /// A signed integer (an unsigned one past `i64::MAX` is kept as text).
    I64(i64),
    /// A floating-point number.
    F64(f64),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(text) => f.write_str(text),
            Self::Bool(value) => write!(f, "{value}"),
            Self::I64(value) => write!(f, "{value}"),
            Self::F64(value) => write!(f, "{value}"),
        }
    }
}

/// Named values, in order.
pub type Attributes = Vec<(String, Value)>;

/// One log line.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRecord {
    /// When it happened.
    pub time: SystemTime,
    /// Its severity.
    pub level: Level,
    /// Where it came from (the module path, or `cachedaddy::access` for access lines).
    pub target: String,
    /// The message.
    pub message: String,
    /// Structured fields, in order.
    pub fields: Attributes,
    /// The trace of the request it belongs to, if any.
    pub trace_id: Option<TraceId>,
    /// The span it was logged in, if any.
    pub span_id: Option<SpanId>,
}

/// A log severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Something failed.
    Error,
    /// Something is wrong but was handled.
    Warn,
    /// Normal operation.
    Info,
    /// Detail for diagnosis.
    Debug,
    /// Finest detail.
    Trace,
}

impl Level {
    /// Its name in lowercase: `error`, `warn`, `info`, `debug`, `trace`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// One finished span.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanRecord {
    /// Its trace.
    pub trace_id: TraceId,
    /// Its own id.
    pub span_id: SpanId,
    /// Its parent, in this process or (for a request's span) the client's.
    pub parent_id: Option<SpanId>,
    /// Its name, such as `GET npm` or `lookup`.
    pub name: String,
    /// What it is.
    pub kind: SpanKind,
    /// When it started.
    pub start: SystemTime,
    /// When it ended.
    pub end: SystemTime,
    /// Its attributes, in order.
    pub attributes: Attributes,
    /// Whether it failed.
    pub status: SpanStatus,
}

/// What a span is, as OpenTelemetry names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    /// Work inside the process.
    Internal,
    /// Serving a client's request.
    Server,
    /// A request to an upstream.
    Client,
}

/// Whether a span failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpanStatus {
    /// Not said.
    Unset,
    /// It failed, for this reason.
    Error(String),
}

/// One instrument's collected value.
#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    /// Its name, such as `http.server.request.duration`.
    pub name: String,
    /// What it measures.
    pub description: String,
    /// Its unit, such as `s` or `By`; empty if none.
    pub unit: String,
    /// Its points.
    pub data: MetricData,
}

/// An instrument's points, all cumulative since `start`.
#[derive(Debug, Clone, PartialEq)]
pub enum MetricData {
    /// A sum: a counter when `monotonic`, else an up-down counter.
    Sum {
        /// Whether it only grows.
        monotonic: bool,
        /// One point per set of attributes.
        points: Vec<NumberPoint>,
    },
    /// The last value recorded.
    Gauge(Vec<NumberPoint>),
    /// A histogram with explicit bucket bounds.
    Histogram(Vec<HistogramPoint>),
}

/// A number, as the instrument records it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    /// An integer.
    I64(i64),
    /// A floating-point number.
    F64(f64),
}

/// One sum's or gauge's value for one set of attributes.
#[derive(Debug, Clone, PartialEq)]
pub struct NumberPoint {
    /// Its attributes.
    pub attributes: Attributes,
    /// Since when it counts (for a gauge, when it was first recorded, if known).
    pub start: Option<SystemTime>,
    /// When it was collected.
    pub time: SystemTime,
    /// The value.
    pub value: Number,
}

/// One histogram's buckets for one set of attributes.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramPoint {
    /// Its attributes.
    pub attributes: Attributes,
    /// Since when it counts.
    pub start: SystemTime,
    /// When it was collected.
    pub time: SystemTime,
    /// How many values were recorded.
    pub count: u64,
    /// Their sum.
    pub sum: f64,
    /// The smallest, if known.
    pub min: Option<f64>,
    /// The largest, if known.
    pub max: Option<f64>,
    /// The upper bounds of the buckets but the last, ascending.
    pub bounds: Vec<f64>,
    /// How many values fell in each bucket: one more than `bounds`.
    pub counts: Vec<u64>,
}

#[cfg(test)]
mod tests {
    use super::{Sampler, SpanId, TraceId};

    #[test]
    fn ids_print_as_traceparent_hex() {
        let mut trace = [0; 16];
        trace[0] = 0x4b;
        trace[15] = 0x36;
        assert_eq!(
            TraceId(trace).to_string(),
            "4b000000000000000000000000000036"
        );
        assert_eq!(
            SpanId([0, 0xf0, 0, 0, 0, 0, 0, 7]).to_string(),
            "00f0000000000007"
        );
    }

    #[test]
    fn the_sampler_keeps_by_ratio_or_by_the_clients_choice() {
        let low = TraceId([0xff; 16]);
        let mut small = [0xff; 16];
        small[8..].copy_from_slice(&[0; 8]);
        let small = TraceId(small);
        let half = Sampler {
            ratio: 0.5,
            parent_based: true,
        };
        assert!(half.keeps(small, None));
        assert!(!half.keeps(low, None));
        // The client's flag wins when the sampler follows it, and only then.
        assert!(half.keeps(low, Some(true)));
        assert!(!half.keeps(small, Some(false)));
        let own = Sampler {
            parent_based: false,
            ..half
        };
        assert!(!own.keeps(low, Some(true)));
        assert!(Sampler::ALWAYS.keeps(low, None));
        let never = Sampler {
            ratio: 0.0,
            parent_based: false,
        };
        assert!(!never.keeps(small, None));
    }
}
