//! The exporter trait: telemetry sent off the machine (OTLP, Loki, Sentry).

use std::fmt::Debug;
use std::time::SystemTime;

use crate::BoxFuture;

/// Ships telemetry to one destination. Nothing leaves the machine unless an exporter is
/// configured (R37).
///
/// **The core guarantees:** it feeds the exporter from a bounded queue on a background task,
/// never on a request's path; when the queue is full it drops and counts; it calls
/// [`Exporter::export`] for one batch at a time.
///
/// **A plugin must:** never block: bound each export by its own timeout; when its endpoint is down
/// or slow, drop the batch and count it in [`Exporter::dropped`]; take the signals it ships and
/// ignore the rest.
pub trait Exporter: Send + Sync + Debug {
    /// Ships one batch, or drops and counts it.
    fn export(&self, batch: Vec<Signal>) -> BoxFuture<'_, ()>;

    /// How many signals it has dropped since it started.
    fn dropped(&self) -> u64;
}

/// One piece of telemetry.
///
/// Only logs so far. Metric points and spans join when the metrics and OTLP exporters are
/// built, in the shape the chosen instrumentation gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// A log line, including access lines and errors (Sentry takes the errors).
    Log(LogRecord),
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// When it happened.
    pub time: SystemTime,
    /// Its severity.
    pub level: Level,
    /// Where it came from (the module path).
    pub target: String,
    /// The message.
    pub message: String,
    /// Structured fields, in order, as text.
    pub fields: Vec<(String, String)>,
    /// The W3C trace id of the request it belongs to, as 32 hex characters.
    pub trace_id: Option<String>,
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
