//! The exporters' pipeline against an in-process receiver: what reaches an exporter, with which
//! trace; drops when a queue is full or a push fails; the flush at shutdown and its deadline.
//!
//! Each test installs its subscriber for its own thread and runs on a current-thread runtime, so
//! the workers' tasks see the same subscriber and no test sees another's events.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    Batch, Exporter, Headers, HumanDuration, Level, LogRecord, MetricData, Number, Push, Result,
    Sampler, SpanKind, SpanRecord, SpanStatus, Takes, Value,
};
use http_body_util::Full;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::time::Instant;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;

use super::{ExporterSpec, Reason, SPANS, Signal, Telemetry};
use crate::Metrics;
use crate::settings::Export;

/// How the receiver answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// 200.
    Take,
    /// This status.
    Refuse(u16),
    /// Never: it reads the request and holds the connection.
    Hang,
}

/// An endpoint counting the pushes it gets.
#[derive(Debug)]
pub(crate) struct Receiver {
    pub(crate) address: SocketAddr,
    pub(crate) pushes: Arc<AtomicUsize>,
}

impl Receiver {
    pub(crate) async fn start(answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let pushes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&pushes);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |_request| {
                        let counted = Arc::clone(&counted);
                        async move {
                            counted.fetch_add(1, Ordering::SeqCst);
                            let status = match answer {
                                Answer::Take => 200,
                                Answer::Refuse(status) => status,
                                Answer::Hang => std::future::pending().await,
                            };
                            let mut response = http::Response::new(Full::new(Bytes::new()));
                            *response.status_mut() = http::StatusCode::from_u16(status).unwrap();
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { address, pushes }
    }

    pub(crate) fn pushes(&self) -> usize {
        self.pushes.load(Ordering::SeqCst)
    }
}

/// An exporter keeping every batch it encodes and pushing an empty body to `url`.
#[derive(Debug)]
pub(crate) struct Recorder {
    url: String,
    takes: Takes,
    batches: Mutex<Vec<Batch>>,
}

impl Recorder {
    pub(crate) fn new(receiver: &Receiver, takes: Takes) -> Arc<Self> {
        Arc::new(Self {
            url: format!("http://{}/push", receiver.address),
            takes,
            batches: Mutex::default(),
        })
    }

    pub(crate) fn logs(&self) -> Vec<LogRecord> {
        let batches = self.batches.lock().unwrap();
        batches
            .iter()
            .filter_map(|b| match b {
                Batch::Logs(logs) => Some(logs.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    pub(crate) fn spans(&self) -> Vec<SpanRecord> {
        let batches = self.batches.lock().unwrap();
        batches
            .iter()
            .filter_map(|b| match b {
                Batch::Spans(spans) => Some(spans.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn metric_batches(&self) -> Vec<Vec<cachedaddy_api::Metric>> {
        let batches = self.batches.lock().unwrap();
        batches
            .iter()
            .filter_map(|b| match b {
                Batch::Metrics(metrics) => Some(metrics.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Exporter for Recorder {
    fn takes(&self) -> Takes {
        self.takes
    }

    fn encode(&self, batch: &Batch) -> Result<Vec<Push>> {
        self.batches.lock().unwrap().push(batch.clone());
        Ok(vec![Push {
            url: self.url.clone(),
            headers: Headers::new(),
            body: Bytes::new(),
            http2: false,
        }])
    }
}

/// Everything: every log level, every trace, metrics hourly (collected only when flushed).
pub(crate) const ALL: Takes = Takes {
    logs: Some(Level::Trace),
    spans: Some(Sampler::ALWAYS),
    metrics: Some(Duration::from_hours(1)),
};

/// Settings that send a batch only when it is full or at shutdown, so a test decides when.
pub(crate) fn held(queue_size: usize) -> Export {
    Export {
        queue_size,
        batch_size: 1000,
        batch_interval: HumanDuration(Duration::from_hours(1)),
        timeout: HumanDuration(Duration::from_hours(1)),
        ca_file: None,
    }
}

/// Telemetry with `exporter` started as `rec`, and its layer installed for this thread.
pub(crate) fn install(exporter: Arc<dyn Exporter>, settings: Export) -> (Telemetry, DefaultGuard) {
    let telemetry = Telemetry::new();
    let subscriber =
        tracing_subscriber::registry().with(telemetry.layer(EnvFilter::new("trace"), true));
    let guard = tracing::subscriber::set_default(subscriber);
    telemetry
        .start(vec![ExporterSpec {
            name: "rec".to_owned(),
            plugin: exporter,
            settings,
        }])
        .unwrap();
    (telemetry, guard)
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn field<'a>(fields: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[tokio::test]
async fn logs_and_spans_reach_the_exporter_with_their_trace() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    {
        let root = tracing::info_span!(
            target: SPANS,
            "request",
            otel.name = "GET npm",
            otel.kind = "server",
            cachedaddy.result = tracing::field::Empty,
        );
        let _root = root.enter();
        let child = tracing::info_span!(target: SPANS, "lookup", otel.status_message = "gone");
        child.in_scope(|| tracing::warn!(cache = "npm", bytes = 7_u64, "in the lookup"));
        drop(child);
        root.record("cachedaddy.result", "hit");
        // Not the core's: not a span the exporters see.
        tracing::info_span!("elsewhere").in_scope(|| {});
    }
    tracing::info!("outside any span");
    telemetry.shutdown(soon()).await;

    let spans = recorder.spans();
    assert_eq!(spans.len(), 2, "{spans:?}");
    let (lookup, request) = (&spans[0], &spans[1]);
    assert_eq!(request.name, "GET npm");
    assert_eq!(request.kind, SpanKind::Server);
    assert_eq!(request.parent_id, None);
    assert_eq!(
        field(&request.attributes, "cachedaddy.result"),
        Some(&Value::Str("hit".to_owned()))
    );
    assert!(field(&request.attributes, "otel.name").is_none());
    assert_eq!(lookup.name, "lookup");
    assert_eq!(lookup.kind, SpanKind::Internal);
    assert_eq!(lookup.trace_id, request.trace_id);
    assert_eq!(lookup.parent_id, Some(request.span_id));
    assert_eq!(lookup.status, SpanStatus::Error("gone".to_owned()));
    assert!(request.start <= lookup.start && lookup.end <= request.end);

    let logs = recorder.logs();
    assert_eq!(logs.len(), 2, "{logs:?}");
    assert_eq!(logs[0].message, "in the lookup");
    assert_eq!(logs[0].level, Level::Warn);
    assert_eq!(logs[0].trace_id, Some(request.trace_id));
    assert_eq!(logs[0].span_id, Some(lookup.span_id));
    assert_eq!(
        logs[0].fields,
        vec![
            ("cache".to_owned(), Value::Str("npm".to_owned())),
            ("bytes".to_owned(), Value::I64(7)),
        ]
    );
    assert_eq!((logs[1].trace_id, logs[1].span_id), (None, None));
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(sink.counts.exported_of(Signal::Spans), 2);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 2);
    assert_eq!(receiver.pushes(), 2);
}

#[tokio::test]
async fn a_client_trace_is_joined_and_its_sampled_flag_followed() {
    let receiver = Receiver::start(Answer::Take).await;
    let never = Takes {
        spans: Some(Sampler {
            ratio: 0.0,
            parent_based: true,
        }),
        ..ALL
    };
    let recorder = Recorder::new(&receiver, never);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    let request = |parent: Option<&str>, sampled: Option<bool>| {
        let span = tracing::info_span!(
            target: SPANS,
            "request",
            trace.id = "4bf92f3577b34da6a3ce929d0e0e4736",
            trace.parent = parent,
            trace.sampled = sampled,
        );
        span.in_scope(|| tracing::info!("served"));
    };
    // The client sampled it: kept, though the ratio keeps nothing.
    request(Some("00f067aa0ba902b7"), Some(true));
    // The client did not: dropped.
    request(Some("00f067aa0ba902b7"), Some(false));
    // No client trace: the ratio decides, and keeps nothing.
    request(None, None);
    telemetry.shutdown(soon()).await;

    let spans = recorder.spans();
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(
        spans[0].trace_id.to_string(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
    assert_eq!(
        spans[0].parent_id.map(|id| id.to_string()).as_deref(),
        Some("00f067aa0ba902b7")
    );
    assert!(field(&spans[0].attributes, "trace.id").is_none());
    // Every log line still names its trace, sampled or not.
    let logs = recorder.logs();
    assert_eq!(logs.len(), 3);
    assert!(logs.iter().all(|log| log.trace_id.is_some()));
}

#[tokio::test]
async fn a_full_queue_drops_and_counts_and_never_waits() {
    // The endpoint never answers, so the first batch holds the worker for good.
    let receiver = Receiver::start(Answer::Hang).await;
    let recorder = Recorder::new(&receiver, ALL);
    let settings = Export {
        batch_size: 1,
        ..held(2)
    };
    let (telemetry, _guard) = install(recorder.clone(), settings);
    tracing::info!("first");
    // Until the worker has taken the first line and is stuck on its push.
    while receiver.pushes() == 0 {
        tokio::task::yield_now().await;
    }
    for i in 0..20 {
        tracing::info!(i, "more");
    }
    let sink = telemetry.sink("rec").unwrap();
    // Two fit in the queue; the rest were dropped at once.
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::QueueFull), 18);
    let metrics = Metrics::with_telemetry(&telemetry).unwrap();
    let text = metrics.render().unwrap();
    assert!(
        text.contains(
            r#"cachedaddy_exporter_dropped_total{exporter="rec",reason="queue_full",signal="logs",otel_scope_name="cachedaddy"} 18"#
        ),
        "{text}"
    );
    telemetry
        .shutdown(Instant::now() + Duration::from_millis(100))
        .await;
    // The two still queued at the deadline count as dropped at shutdown.
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Shutdown), 2);
}

#[tokio::test]
async fn a_refused_push_is_dropped_and_counted() {
    let receiver = Receiver::start(Answer::Refuse(503)).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    for i in 0..3 {
        tracing::error!(i, "failing");
    }
    telemetry.shutdown(soon()).await;
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 3);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 0);
    // The worker's own warning about it is not exported.
    assert_eq!(recorder.logs().len(), 3);
    assert!(recorder.logs().iter().all(|log| log.target != super::OWN));
}

#[tokio::test]
async fn shutdown_sends_what_is_queued() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    for i in 0..5 {
        tracing::info!(i, "queued");
    }
    // The batch is neither full nor due: only the shutdown sends it.
    assert_eq!(receiver.pushes(), 0);
    telemetry.shutdown(soon()).await;
    assert_eq!(receiver.pushes(), 1);
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(sink.counts.exported_of(Signal::Logs), 5);
}

#[tokio::test]
async fn metrics_collections_reach_the_exporter() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    let metrics = Metrics::with_telemetry(&telemetry).unwrap();
    let attributes = [
        opentelemetry::KeyValue::new("cache", "npm"),
        opentelemetry::KeyValue::new("ecosystem", "npm"),
    ];
    metrics.cache.requests.hits.add(3, &attributes);
    metrics.flush().await;
    telemetry.shutdown(soon()).await;
    let collections = recorder.metric_batches();
    assert_eq!(collections.len(), 1);
    let hits = collections[0]
        .iter()
        .find(|m| m.name == "cachedaddy.hits")
        .expect("cachedaddy.hits collected");
    let MetricData::Sum { monotonic, points } = &hits.data else {
        panic!("not a sum: {hits:?}")
    };
    assert!(monotonic);
    assert_eq!(points[0].value, Number::I64(3));
    assert!(
        collections[0]
            .iter()
            .any(|m| m.name == "cachedaddy.exporter.exported")
    );
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(sink.counts.exported_of(Signal::Metrics), 1);
}

#[tokio::test]
async fn a_panic_is_an_error_line_with_its_location_and_backtrace() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    super::log_panics();
    let caught = std::panic::catch_unwind(|| panic!("index {} out of bounds", 7));
    assert!(caught.is_err());
    let _ = std::panic::take_hook();
    telemetry.shutdown(soon()).await;
    let logs = recorder.logs();
    let panic = logs
        .iter()
        .find(|log| log.target == super::PANIC)
        .expect("the panic's line");
    assert_eq!(panic.level, Level::Error);
    assert_eq!(panic.message, "index 7 out of bounds");
    let text = |key| field(&panic.fields, key).map_or_default(ToString::to_string);
    assert!(text("location").contains("telemetry/tests.rs"), "{panic:?}");
    assert_ne!(text("thread"), "");
    assert!(
        text("backtrace").contains("a_panic_is_an_error_line"),
        "{panic:?}"
    );
}

#[tokio::test]
async fn the_level_an_exporter_takes_filters_its_logs() {
    let receiver = Receiver::start(Answer::Take).await;
    let errors = Takes {
        logs: Some(Level::Warn),
        spans: None,
        metrics: None,
    };
    let recorder = Recorder::new(&receiver, errors);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    tracing::info!("routine");
    tracing::warn!("odd");
    tracing::error!("broken");
    // Below WARN, the HTTP stack the exporters use is never exported.
    tracing::debug!(target: "hyper::proto", "parsed");
    tracing::warn!(target: super::OWN, "exporter trouble");
    let span = tracing::info_span!(target: SPANS, "request");
    span.in_scope(|| tracing::error!("in a span nobody takes"));
    telemetry.shutdown(soon()).await;
    let messages: Vec<_> = recorder.logs().into_iter().map(|l| l.message).collect();
    assert_eq!(messages, ["odd", "broken", "in a span nobody takes"]);
    assert_eq!(recorder.spans(), Vec::new());
}
