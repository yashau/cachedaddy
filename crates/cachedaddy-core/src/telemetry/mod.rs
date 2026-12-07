//! Telemetry for the exporters (R36, R37): logs, spans and metrics collected off the request
//! path, queued per exporter and signal, and sent in batches by background tasks.
//!
//! - A `tracing` layer ([`Telemetry::layer`]) turns events into log records and the core's
//!   spans into span records. It only queues: a full queue drops the record and counts it.
//! - A periodic reader per exporter that takes metrics collects every instrument and queues the
//!   collection (see `bridge`).
//! - One task per exporter and signal takes batches from its queue, has the exporter encode them
//!   and sends the pushes ([`send::Sender`]) within the exporter's timeout. A push that may pass
//!   later is sent again a few times, within a bound per batch (see `retry`); one still failing
//!   then drops its batch's share, counted. A retrying task holds only its own queue: the layer
//!   keeps queueing, and the other tasks keep sending.
//! - `cachedaddy.exporter.exported` and `cachedaddy.exporter.dropped` count what went out and
//!   what was dropped, by `exporter`, `signal` and (for drops) `reason`: `queue_full`, `failed`
//!   or `shutdown`; `cachedaddy.exporter.retried` counts the pushes sent again.
//! - At shutdown ([`Telemetry::shutdown`]) the metrics are collected once more and every queue
//!   is sent, until a deadline.

mod bridge;
mod floor;
mod layer;
mod retry;
mod send;

#[cfg(test)]
pub(crate) mod tests;

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cachedaddy_api::{
    Batch, Exporter, Level, LogRecord, Metric, Sampler, SpanRecord, Takes, TraceId,
};
use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;
use opentelemetry_sdk::metrics::PeriodicReader;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};
use tracing_subscriber::Layer as _;

use crate::settings::{AccessLines, Export};

pub use floor::{AccessFloor, Floored};
pub use layer::{ACCESS, SPANS};
pub(crate) use layer::{end, random, traceparent};

use layer::{Access, OWN};
use send::Sender;

/// The target of the error line a panic is logged as.
pub const PANIC: &str = "cachedaddy::panic";

/// Logs every panic as an error line (target [`PANIC`], with `location`, `thread` and
/// `backtrace` fields) before the previous hook runs: stdout gets it as JSON, and every exporter
/// taking errors ships it (Sentry as an unhandled exception). A panic in a request's task does
/// not stop the process, so the line is sent like any other.
pub fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|text| (*text).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".to_owned());
        let location = info.location().map_or_default(ToString::to_string);
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(target: PANIC, location, thread, backtrace = %backtrace, "{message}");
        previous(info);
    }));
}

/// Collections of metrics held per exporter at most: each is cumulative, so a newer one carries
/// everything an older one would.
const METRIC_QUEUE: usize = 2;

/// The signals, as `cachedaddy.exporter.*` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    Logs,
    Spans,
    Metrics,
}

impl Signal {
    const ALL: [Self; 3] = [Self::Logs, Self::Spans, Self::Metrics];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Spans => "spans",
            Self::Metrics => "metrics",
        }
    }
}

/// Why signals were dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// Its queue was full: the endpoint is slower than the signals arrive, or down.
    QueueFull,
    /// Its batch did not encode, or could not be sent or was not accepted by the last attempt.
    Failed,
    /// Still queued, or being sent, when the shutdown's deadline came.
    Shutdown,
}

impl Reason {
    const ALL: [Self; 3] = [Self::QueueFull, Self::Failed, Self::Shutdown];

    const fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::Failed => "failed",
            Self::Shutdown => "shutdown",
        }
    }
}

/// One exporter, configured and built.
#[derive(Debug)]
pub struct ExporterSpec {
    /// Its name, as `cachedaddy.exporter.*` names it.
    pub name: String,
    /// The plugin.
    pub plugin: Arc<dyn Exporter>,
    /// How its signals are queued and sent.
    pub settings: Export,
}

/// Counts by signal and reason.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    exported: [AtomicU64; 3],
    dropped: [[AtomicU64; 3]; 3],
    retried: [AtomicU64; 3],
    /// The signals of the batch being sent: dropped if the shutdown's deadline cuts it off.
    sending: [AtomicU64; 3],
    access_filtered: AtomicU64,
}

impl Counts {
    fn exported(&self, signal: Signal, n: usize) {
        self.exported[signal as usize].fetch_add(n as u64, Ordering::Relaxed);
    }

    fn dropped(&self, signal: Signal, reason: Reason, n: usize) {
        self.dropped[signal as usize][reason as usize].fetch_add(n as u64, Ordering::Relaxed);
    }

    fn retried(&self, signal: Signal) {
        self.retried[signal as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// How many pushes of `signal` were sent again.
    pub(crate) fn retried_of(&self, signal: Signal) -> u64 {
        self.retried[signal as usize].load(Ordering::Relaxed)
    }

    /// How many signals of `signal` went out.
    pub(crate) fn exported_of(&self, signal: Signal) -> u64 {
        self.exported[signal as usize].load(Ordering::Relaxed)
    }

    /// How many signals of `signal` were dropped for `reason`.
    pub(crate) fn dropped_of(&self, signal: Signal, reason: Reason) -> u64 {
        self.dropped[signal as usize][reason as usize].load(Ordering::Relaxed)
    }

    /// How many access lines the exporter's `access` left out.
    pub(crate) fn access_filtered(&self) -> u64 {
        self.access_filtered.load(Ordering::Relaxed)
    }
}

/// Which access lines one exporter ships: its `access`, `access_sample` and `access_slow`.
#[derive(Debug, Clone, Copy)]
struct AccessPolicy {
    lines: AccessLines,
    sample: Sampler,
    slow_ms: Option<f64>,
}

impl AccessPolicy {
    fn new(settings: &Export) -> Self {
        Self {
            lines: settings.access,
            sample: Sampler {
                ratio: settings.access_sample,
                parent_based: false,
            },
            slow_ms: settings
                .access_slow
                .map(|slow| slow.0.as_secs_f64() * 1000.0),
        }
    }

    /// Whether it samples the lines of `all` by trace id.
    fn samples(&self) -> bool {
        self.lines == AccessLines::All && self.sample.ratio < 1.0
    }

    fn ships(&self, line: &Access) -> bool {
        let failed = || line.failed() || self.slow_ms.is_some_and(|slow| line.duration_ms >= slow);
        match self.lines {
            AccessLines::None => false,
            AccessLines::Errors => failed(),
            AccessLines::All => {
                !self.samples()
                    || failed()
                    || line
                        .trace
                        .is_some_and(|trace| self.sample.keeps(trace, None))
            }
        }
    }
}

/// One exporter's queues and counts.
pub(crate) struct Sink {
    name: String,
    takes: Takes,
    access: AccessPolicy,
    logs: Option<mpsc::Sender<LogRecord>>,
    spans: Option<mpsc::Sender<SpanRecord>>,
    metrics: Option<mpsc::Sender<Vec<Metric>>>,
    pub(crate) counts: Counts,
}

impl fmt::Debug for Sink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sink")
            .field("name", &self.name)
            .field("takes", &self.takes)
            .finish_non_exhaustive()
    }
}

impl Sink {
    fn queue<T>(&self, sender: Option<&mpsc::Sender<T>>, signal: Signal, item: T) {
        if let Some(sender) = sender
            && sender.try_send(item).is_err()
        {
            self.counts.dropped(signal, Reason::QueueFull, 1);
        }
    }

    pub(crate) fn metrics(&self, collection: Vec<Metric>) {
        if !collection.is_empty() {
            self.queue(self.metrics.as_ref(), Signal::Metrics, collection);
        }
    }
}

/// What the layer and the readers feed: the exporters' sinks, once they start.
#[derive(Debug, Default)]
pub(crate) struct Hub {
    sinks: OnceLock<Vec<Arc<Sink>>>,
    /// The most verbose log level some exporter takes, as `Level as u8 + 1`; 0 for none.
    logs: AtomicU8,
    /// Whether some exporter takes spans.
    spans: AtomicBool,
    /// Whether some exporter samples access lines by trace id.
    access_trace: AtomicBool,
}

impl Hub {
    fn sinks(&self) -> &[Arc<Sink>] {
        self.sinks.get().map_or(&[], Vec::as_slice)
    }

    pub(crate) fn takes_logs(&self, level: Level) -> bool {
        (level as u8) < self.logs.load(Ordering::Relaxed)
    }

    pub(crate) fn takes_spans(&self) -> bool {
        self.spans.load(Ordering::Relaxed)
    }

    /// Whether any exporter keeps the trace.
    pub(crate) fn keeps(&self, trace: TraceId, parent_sampled: Option<bool>) -> bool {
        self.sinks().iter().any(|sink| {
            sink.takes
                .spans
                .is_some_and(|sampler| sampler.keeps(trace, parent_sampled))
        })
    }

    /// Whether some exporter samples access lines by trace id, so a line's trace is needed.
    pub(crate) fn access_trace(&self) -> bool {
        self.access_trace.load(Ordering::Relaxed)
    }

    /// Queues a log line at `level` for every exporter taking it. `access` is what decides an
    /// access line's fate, `None` for any other line: its level is the one its status gives
    /// ([`Access::level`]). The record is made only if some exporter takes it; an access line an
    /// exporter's `access` leaves out is counted.
    pub(crate) fn log(
        &self,
        level: Level,
        access: Option<&Access>,
        record: impl FnOnce() -> LogRecord,
    ) {
        let mut maker = Some(record);
        let mut line = None;
        let level = access.map_or(level, Access::level);
        for sink in self.sinks() {
            if sink.takes.logs.is_none_or(|taken| level > taken) {
                continue;
            }
            if let Some(access) = access
                && !sink.access.ships(access)
            {
                sink.counts.access_filtered.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if line.is_none() {
                line = maker.take().map(|make| make());
            }
            if let Some(record) = &line {
                sink.queue(sink.logs.as_ref(), Signal::Logs, record.clone());
            }
        }
    }

    pub(crate) fn span(&self, record: &SpanRecord, parent_sampled: Option<bool>) {
        for sink in self.sinks() {
            if sink
                .takes
                .spans
                .is_some_and(|sampler| sampler.keeps(record.trace_id, parent_sampled))
            {
                sink.queue(sink.spans.as_ref(), Signal::Spans, record.clone());
            }
        }
    }
}

/// The exporters' telemetry: the layer to install, the workers, and their counts.
#[derive(Debug, Clone, Default)]
pub struct Telemetry {
    hub: Arc<Hub>,
    workers: Arc<Mutex<Workers>>,
}

#[derive(Debug, Default)]
struct Workers {
    tasks: Vec<(Arc<Sink>, Signal, JoinHandle<()>)>,
    stop: Option<watch::Sender<bool>>,
}

impl Telemetry {
    /// Telemetry with no exporter yet: its layer drops everything until [`Telemetry::start`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The layer feeding the exporters, to install in the process's subscriber beside the
    /// stdout one. `events` is the `[log] level` filter (an `EnvFilter`, or one the binary can
    /// reload); `spans_possible` says whether any exporter is configured, so the core's spans may
    /// be wanted: without it they are never even created.
    pub fn layer<S, F>(&self, events: F, spans_possible: bool) -> impl tracing_subscriber::Layer<S>
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
        F: tracing_subscriber::layer::Filter<S> + Send + Sync + 'static,
    {
        layer::Export {
            hub: Arc::clone(&self.hub),
        }
        .with_filter(layer::Gate {
            hub: Arc::clone(&self.hub),
            events,
            spans_possible,
        })
    }

    /// Starts the exporters: their queues and one task per exporter and signal. Must run in the
    /// runtime, once.
    ///
    /// # Errors
    ///
    /// If an exporter's `ca_file` cannot be read, naming the exporter, or if it was started
    /// already.
    pub fn start(&self, exporters: Vec<ExporterSpec>) -> Result<(), String> {
        let (stop, stopped) = watch::channel(false);
        let mut sinks = Vec::new();
        let mut tasks = Vec::new();
        let mut logs = 0;
        let mut spans = false;
        let mut access_trace = false;
        for exporter in exporters {
            let sender = Sender::new(exporter.settings.ca_file.as_deref())
                .map_err(|error| format!("exporter.{}.ca_file: {error}", exporter.name))?;
            let takes = exporter.plugin.takes();
            let size = exporter.settings.queue_size;
            let (log_tx, log_rx) = takes.logs.map(|_| mpsc::channel(size)).unzip();
            let (span_tx, span_rx) = takes.spans.map(|_| mpsc::channel(size)).unzip();
            let (metric_tx, metric_rx) = takes
                .metrics
                .map(|_| mpsc::channel(METRIC_QUEUE.min(size)))
                .unzip();
            if let Some(level) = takes.logs {
                logs = logs.max(level as u8 + 1);
            }
            spans |= takes.spans.is_some();
            let access = AccessPolicy::new(&exporter.settings);
            access_trace |= takes.logs.is_some() && access.samples();
            let sink = Arc::new(Sink {
                name: exporter.name,
                takes,
                access,
                logs: log_tx,
                spans: span_tx,
                metrics: metric_tx,
                counts: Counts::default(),
            });
            let worker = |signal: Signal, batch_size: usize| Worker {
                sink: Arc::clone(&sink),
                plugin: Arc::clone(&exporter.plugin),
                sender: sender.clone(),
                settings: exporter.settings.clone(),
                signal,
                batch_size,
                stop: stopped.clone(),
                failing: false,
            };
            let batch = exporter.settings.batch_size;
            if let Some(rx) = log_rx {
                let task = tokio::spawn(worker(Signal::Logs, batch).run(rx, Batch::Logs));
                tasks.push((Arc::clone(&sink), Signal::Logs, task));
            }
            if let Some(rx) = span_rx {
                let task = tokio::spawn(worker(Signal::Spans, batch).run(rx, Batch::Spans));
                tasks.push((Arc::clone(&sink), Signal::Spans, task));
            }
            if let Some(rx) = metric_rx {
                // One collection per batch: each is every instrument already.
                let task = tokio::spawn(worker(Signal::Metrics, 1).run(
                    rx,
                    |mut collections: Vec<Vec<Metric>>| {
                        Batch::Metrics(collections.pop().unwrap_or_default())
                    },
                ));
                tasks.push((Arc::clone(&sink), Signal::Metrics, task));
            }
            sinks.push(sink);
        }
        self.hub
            .sinks
            .set(sinks)
            .map_err(|_| "the exporters were started already".to_owned())?;
        self.hub.logs.store(logs, Ordering::Relaxed);
        self.hub.spans.store(spans, Ordering::Relaxed);
        self.hub.access_trace.store(access_trace, Ordering::Relaxed);
        tracing::callsite::rebuild_interest_cache();
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        workers.tasks = tasks;
        workers.stop = Some(stop);
        Ok(())
    }

    /// One periodic reader per exporter that takes metrics, for the meter provider.
    pub(crate) fn readers(&self) -> Vec<PeriodicReader<bridge::Bridge>> {
        self.hub
            .sinks()
            .iter()
            .filter_map(|sink| {
                let interval = sink.takes.metrics?;
                Some(
                    PeriodicReader::builder(bridge::Bridge(Arc::clone(sink)))
                        .with_interval(interval)
                        .build(),
                )
            })
            .collect()
    }

    /// Registers the `cachedaddy.exporter.*` counters on `meter`.
    pub(crate) fn instrument(&self, meter: &Meter) {
        if self.hub.sinks().is_empty() {
            return;
        }
        let hub = Arc::clone(&self.hub);
        meter
            .u64_observable_counter("cachedaddy.exporter.exported")
            .with_description("Signals the exporters sent and their endpoints took.")
            .with_callback(move |observer| {
                for sink in hub.sinks() {
                    for signal in Signal::ALL {
                        if sink.takes_signal(signal) {
                            observer.observe(
                                sink.counts.exported_of(signal),
                                &[
                                    KeyValue::new("exporter", sink.name.clone()),
                                    KeyValue::new("signal", signal.as_str()),
                                ],
                            );
                        }
                    }
                }
            })
            .build();
        let hub = Arc::clone(&self.hub);
        meter
            .u64_observable_counter("cachedaddy.exporter.dropped")
            .with_description("Signals the exporters dropped: queue full, failed, or at shutdown.")
            .with_callback(move |observer| {
                for sink in hub.sinks() {
                    for signal in Signal::ALL {
                        if !sink.takes_signal(signal) {
                            continue;
                        }
                        for reason in Reason::ALL {
                            observer.observe(
                                sink.counts.dropped_of(signal, reason),
                                &[
                                    KeyValue::new("exporter", sink.name.clone()),
                                    KeyValue::new("signal", signal.as_str()),
                                    KeyValue::new("reason", reason.as_str()),
                                ],
                            );
                        }
                    }
                }
            })
            .build();
        let hub = Arc::clone(&self.hub);
        meter
            .u64_observable_counter("cachedaddy.exporter.retried")
            .with_description("Pushes the exporters sent again after a failure that may pass.")
            .with_callback(move |observer| {
                for sink in hub.sinks() {
                    for signal in Signal::ALL {
                        if sink.takes_signal(signal) {
                            observer.observe(
                                sink.counts.retried_of(signal),
                                &[
                                    KeyValue::new("exporter", sink.name.clone()),
                                    KeyValue::new("signal", signal.as_str()),
                                ],
                            );
                        }
                    }
                }
            })
            .build();
        let hub = Arc::clone(&self.hub);
        meter
            .u64_observable_counter("cachedaddy.exporter.access_filtered")
            .with_description("Access lines an exporter's `access` setting left out.")
            .with_callback(move |observer| {
                for sink in hub.sinks() {
                    if sink.takes.logs.is_some() {
                        observer.observe(
                            sink.counts.access_filtered(),
                            &[KeyValue::new("exporter", sink.name.clone())],
                        );
                    }
                }
            })
            .build();
    }

    /// The counts of the exporter named `name`.
    #[cfg(test)]
    pub(crate) fn sink(&self, name: &str) -> Option<Arc<Sink>> {
        self.hub
            .sinks()
            .iter()
            .find(|sink| sink.name == name)
            .cloned()
    }

    /// Sends what is queued and stops the workers, by `deadline`. The caller collects the
    /// metrics once more first ([`crate::Metrics::flush`]). What is still queued at the deadline,
    /// or being sent (a batch waiting to retry among it), is dropped and counted.
    pub async fn shutdown(&self, deadline: Instant) {
        let (tasks, stop) = {
            let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut workers.tasks), workers.stop.take())
        };
        if let Some(stop) = stop {
            let _ = stop.send(true);
        }
        for (sink, signal, mut task) in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                // Counted before the abort drops the queue.
                let queued = match signal {
                    Signal::Logs => waiting(sink.logs.as_ref()),
                    Signal::Spans => waiting(sink.spans.as_ref()),
                    Signal::Metrics => waiting(sink.metrics.as_ref()),
                };
                let sending = sink.counts.sending[signal as usize].load(Ordering::Relaxed);
                let n = queued + usize::try_from(sending).unwrap_or(usize::MAX);
                if n > 0 {
                    sink.counts.dropped(signal, Reason::Shutdown, n);
                }
                task.abort();
                warn!(target: OWN, exporter = %sink.name, signal = signal.as_str(), dropped = n, "the shutdown deadline came before the queue was sent");
            }
        }
    }
}

/// How many signals wait in a queue.
fn waiting<T>(sender: Option<&mpsc::Sender<T>>) -> usize {
    sender.map_or(0, |sender| sender.max_capacity() - sender.capacity())
}

impl Sink {
    fn takes_signal(&self, signal: Signal) -> bool {
        match signal {
            Signal::Logs => self.takes.logs.is_some(),
            Signal::Spans => self.takes.spans.is_some(),
            Signal::Metrics => self.takes.metrics.is_some(),
        }
    }
}

/// Sends one exporter's batches of one signal.
struct Worker {
    sink: Arc<Sink>,
    plugin: Arc<dyn Exporter>,
    sender: Sender,
    settings: Export,
    signal: Signal,
    batch_size: usize,
    stop: watch::Receiver<bool>,
    /// The last batch failed: the next failure is not logged again, a success is.
    failing: bool,
}

impl Worker {
    async fn run<T>(mut self, mut queue: mpsc::Receiver<T>, wrap: impl Fn(Vec<T>) -> Batch) {
        let interval = self.settings.batch_interval.0;
        loop {
            let first = tokio::select! {
                // What has arrived goes before the stop, so a batch is never cut short.
                biased;
                item = queue.recv() => item,
                _ = self.stop.wait_for(|stop| *stop) => None,
            };
            let Some(first) = first else { break };
            let mut items = vec![first];
            let deadline = Instant::now() + interval;
            while items.len() < self.batch_size {
                tokio::select! {
                    biased;
                    item = queue.recv() => match item {
                        Some(item) => items.push(item),
                        None => break,
                    },
                    () = tokio::time::sleep_until(deadline) => break,
                    _ = self.stop.wait_for(|stop| *stop) => break,
                }
            }
            self.ship(wrap(items)).await;
            if *self.stop.borrow() {
                break;
            }
        }
        // Stopping: what is queued goes out, in full batches.
        let mut items = Vec::new();
        while let Ok(item) = queue.try_recv() {
            items.push(item);
            if items.len() == self.batch_size {
                self.ship(wrap(std::mem::take(&mut items))).await;
            }
        }
        if !items.is_empty() {
            self.ship(wrap(items)).await;
        }
    }

    /// Encodes and sends one batch, counting it as exported or dropped.
    async fn ship(&mut self, batch: Batch) {
        let n = match &batch {
            // A collection counts as one signal.
            Batch::Metrics(_) => 1,
            other => other.len(),
        };
        let signal = self.signal.as_str();
        let pushes = match self.plugin.encode(&batch) {
            Ok(pushes) => pushes,
            Err(error) => {
                self.sink.counts.dropped(self.signal, Reason::Failed, n);
                warn!(target: OWN, exporter = %self.sink.name, signal, %error, dropped = n, "cannot encode a batch; dropped");
                return;
            }
        };
        drop(batch);
        let sending = &self.sink.counts.sending[self.signal as usize];
        sending.store(n as u64, Ordering::Relaxed);
        let total = pushes.len();
        let mut failed = 0;
        let mut last_error = None;
        let until = Instant::now() + retry::BUDGET;
        for push in pushes {
            let counts = &self.sink.counts;
            let retried = || counts.retried(self.signal);
            let result = retry::deliver(
                &self.sender,
                &*self.plugin,
                push,
                self.settings.timeout.0,
                until,
                retried,
            )
            .await;
            if let Err(error) = result {
                failed += 1;
                last_error = Some(error);
            }
        }
        // Pushes share the batch's signals evenly, a failed push's rounded up.
        let lost = if total == 0 {
            0
        } else {
            (n * failed).div_ceil(total)
        };
        // With no await between them, so a shutdown that cuts the task off counts each signal once.
        self.sink.counts.exported(self.signal, n - lost);
        if lost > 0 {
            self.sink.counts.dropped(self.signal, Reason::Failed, lost);
        }
        sending.store(0, Ordering::Relaxed);
        match last_error {
            Some(error) if !self.failing => {
                self.failing = true;
                warn!(target: OWN, exporter = %self.sink.name, signal, %error, dropped = lost, "export failed; dropping batches until it recovers");
            }
            None if self.failing => {
                self.failing = false;
                info!(target: OWN, exporter = %self.sink.name, signal, "export recovered");
            }
            _ => {}
        }
    }
}
