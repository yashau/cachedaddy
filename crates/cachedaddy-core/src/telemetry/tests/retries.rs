//! Retries of a failed push against the in-process receiver, on paused time: a push that fails
//! for a while is delivered once; a refusal that will not pass is dropped at once; an endpoint
//! that keeps failing is tried a bounded number of times; serving and the other exporters never
//! wait on a retrying one; the shutdown's deadline cuts the retries off.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::time::Instant;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;

use super::super::retry::{ATTEMPTS, BUDGET};
use super::super::{ExporterSpec, Reason, SPANS, Signal, Telemetry};
use super::{ALL, Answer, Receiver, Recorder, held, install};
use crate::Metrics;
use crate::settings::Export;

/// A deadline no test reaches.
fn far() -> Instant {
    Instant::now() + Duration::from_hours(1)
}

fn flaky(status: u16, times: usize, retry_after: Option<u64>) -> Answer {
    Answer::Flaky {
        status,
        times,
        retry_after,
    }
}

#[tokio::test(start_paused = true)]
async fn a_push_failing_for_a_while_is_retried_and_delivered_once() {
    let receiver = Receiver::start(flaky(503, 2, None)).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    for i in 0..3 {
        tracing::info!(i, "queued");
    }
    let started = Instant::now();
    telemetry.shutdown(far()).await;
    let took = started.elapsed();
    let sink = telemetry.sink("rec").unwrap();
    // Two refusals, then the third push went through: encoded once, counted once.
    assert_eq!(receiver.pushes(), 3);
    assert_eq!(recorder.logs().len(), 3);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 3);
    assert_eq!(sink.counts.retried_of(Signal::Logs), 2);
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 0);
    // Waits of 1 s and 2 s, each jittered down to as little as half.
    assert!(
        took >= Duration::from_millis(1500) && took <= Duration::from_secs(3),
        "{took:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn retry_after_is_honoured() {
    let receiver = Receiver::start(flaky(429, 1, Some(7))).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    tracing::info!("rate limited");
    let started = Instant::now();
    telemetry.shutdown(far()).await;
    let took = started.elapsed();
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(receiver.pushes(), 2);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 1);
    assert_eq!(sink.counts.retried_of(Signal::Logs), 1);
    // Not the backoff's second at most: the seven the answer asked for.
    assert!(
        took >= Duration::from_secs(7) && took < Duration::from_secs(8),
        "{took:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_past_the_bound_gives_up_at_once() {
    let receiver = Receiver::start(flaky(503, 1, Some(BUDGET.as_secs() + 1))).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    tracing::info!("unavailable for long");
    let started = Instant::now();
    telemetry.shutdown(far()).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(receiver.pushes(), 1);
    assert_eq!(sink.counts.retried_of(Signal::Logs), 0);
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_that_will_not_pass_is_dropped_at_once() {
    for status in [400, 401, 403, 413] {
        let receiver = Receiver::start(Answer::Refuse(status)).await;
        let recorder = Recorder::new(&receiver, ALL);
        let (telemetry, guard) = install(recorder.clone(), held(64));
        for i in 0..3 {
            tracing::error!(i, "failing");
        }
        let started = Instant::now();
        telemetry.shutdown(far()).await;
        assert!(started.elapsed() < Duration::from_secs(1), "{status}");
        let sink = telemetry.sink("rec").unwrap();
        assert_eq!(receiver.pushes(), 1, "{status}");
        assert_eq!(sink.counts.retried_of(Signal::Logs), 0, "{status}");
        assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 3);
        assert_eq!(sink.counts.exported_of(Signal::Logs), 0);
        // The worker's own warning about it is not exported.
        assert_eq!(recorder.logs().len(), 3);
        assert!(
            recorder
                .logs()
                .iter()
                .all(|log| log.target != super::super::OWN)
        );
        drop(guard);
    }
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_that_keeps_failing_is_tried_a_bounded_number_of_times() {
    let receiver = Receiver::start(Answer::Refuse(503)).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    for i in 0..3 {
        tracing::error!(i, "failing");
    }
    let metrics = Metrics::with_telemetry(&telemetry).unwrap();
    let started = Instant::now();
    telemetry.shutdown(far()).await;
    assert!(started.elapsed() < BUDGET);
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(receiver.pushes(), ATTEMPTS as usize);
    assert_eq!(
        sink.counts.retried_of(Signal::Logs),
        u64::from(ATTEMPTS - 1)
    );
    // Failed once, when the retries were spent.
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 3);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 0);
    let text = metrics.render().unwrap();
    assert!(
        text.contains(&format!(
            r#"cachedaddy_exporter_retried_total{{exporter="rec",signal="logs",otel_scope_name="cachedaddy"}} {}"#,
            ATTEMPTS - 1
        )),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_connection_is_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let nobody = Receiver {
        address,
        pushes: Arc::new(AtomicUsize::new(0)),
    };
    let recorder = Recorder::new(&nobody, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    tracing::info!("nobody listens");
    telemetry.shutdown(far()).await;
    let sink = telemetry.sink("rec").unwrap();
    assert_eq!(
        sink.counts.retried_of(Signal::Logs),
        u64::from(ATTEMPTS - 1)
    );
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 1);
}

#[tokio::test(start_paused = true)]
async fn while_a_batch_is_retried_records_still_queue_and_a_full_queue_drops() {
    let receiver = Receiver::start(Answer::Refuse(503)).await;
    let recorder = Recorder::new(&receiver, ALL);
    let settings = Export {
        batch_size: 1,
        ..held(2)
    };
    let (telemetry, _guard) = install(recorder.clone(), settings);
    tracing::info!("first");
    // Until the worker has taken the first line and is retrying it.
    while receiver.pushes() == 0 {
        tokio::task::yield_now().await;
    }
    let sink = telemetry.sink("rec").unwrap();
    for i in 0..20 {
        tracing::info!(i, "more");
    }
    // Two fit in the queue; the rest were dropped at once, with no time passing.
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::QueueFull), 18);
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 0);
    telemetry.shutdown(far()).await;
    // Each of the three batches had its retries, then failed.
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 3);
    assert_eq!(
        sink.counts.retried_of(Signal::Logs),
        3 * u64::from(ATTEMPTS - 1)
    );
}

#[tokio::test(start_paused = true)]
async fn a_retrying_exporter_holds_up_no_other() {
    let failing = Receiver::start(Answer::Refuse(503)).await;
    let taking = Receiver::start(Answer::Take).await;
    let bad = Recorder::new(&failing, ALL);
    let good = Recorder::new(&taking, ALL);
    let settings = Export {
        batch_interval: cachedaddy_api::HumanDuration(Duration::from_secs(1)),
        ..held(64)
    };
    let telemetry = Telemetry::new();
    let subscriber =
        tracing_subscriber::registry().with(telemetry.layer(EnvFilter::new("trace"), true));
    let _guard = tracing::subscriber::set_default(subscriber);
    telemetry
        .start(vec![
            ExporterSpec {
                name: "bad".to_owned(),
                plugin: bad,
                settings: settings.clone(),
            },
            ExporterSpec {
                name: "good".to_owned(),
                plugin: good.clone(),
                settings,
            },
        ])
        .unwrap();
    tracing::info_span!(target: SPANS, "request").in_scope(|| tracing::info!("served"));
    // Both batches go at 1 s; the bad exporter's first retries come by 2 s.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (bad, good_sink) = (
        telemetry.sink("bad").unwrap(),
        telemetry.sink("good").unwrap(),
    );
    assert_eq!(good_sink.counts.exported_of(Signal::Logs), 1);
    assert_eq!(good_sink.counts.exported_of(Signal::Spans), 1);
    assert_eq!(good.logs().len(), 1);
    // The bad exporter's logs and spans are each being retried, side by side.
    for signal in [Signal::Logs, Signal::Spans] {
        assert!(bad.counts.retried_of(signal) >= 1, "{signal:?}");
        assert_eq!(bad.counts.dropped_of(signal, Reason::Failed), 0);
    }
    telemetry.shutdown(far()).await;
}

#[tokio::test(start_paused = true)]
async fn the_shutdown_deadline_cuts_the_retries_off() {
    let receiver = Receiver::start(Answer::Refuse(503)).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(64));
    for i in 0..3 {
        tracing::error!(i, "failing");
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    telemetry.shutdown(deadline).await;
    assert!(Instant::now() < deadline + Duration::from_millis(100));
    let sink = telemetry.sink("rec").unwrap();
    // Cut off with retries left: dropped at shutdown, not failed.
    assert!(
        receiver.pushes() < ATTEMPTS as usize,
        "{}",
        receiver.pushes()
    );
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Shutdown), 3);
    assert_eq!(sink.counts.dropped_of(Signal::Logs, Reason::Failed), 0);
    assert_eq!(sink.counts.exported_of(Signal::Logs), 0);
}
