//! Requests through the real server with an exporter taking spans: one trace per request, with
//! child spans for the lookup, the fetch, each upstream call and the write; `traceparent` to an
//! upstream only when its cache says so; requests that never wait on an exporter; access lines
//! that keep what was done with a request whose error the protocol worded.

use std::time::Duration;

use cachedaddy_api::{SpanKind, SpanRecord, Value};
use tokio::time::Instant;

use super::logging::access_fields;
use super::{Harness, Reply, Setup};
use crate::settings::Fetch;
use crate::telemetry::tests::{ALL, Answer, Receiver, Recorder, held, install};
use crate::telemetry::{Reason, Signal};

const CLIENT_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CLIENT_SPAN: &str = "00f067aa0ba902b7";

fn attribute<'a>(span: &'a SpanRecord, key: &str) -> Option<&'a Value> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn text(span: &SpanRecord, key: &str) -> String {
    attribute(span, key).map_or_default(ToString::to_string)
}

fn named<'a>(spans: &'a [SpanRecord], name: &str) -> Vec<&'a SpanRecord> {
    spans.iter().filter(|s| s.name == name).collect()
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

#[tokio::test]
async fn a_request_is_one_trace_of_request_lookup_fetch_upstream_and_write_spans() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(4096));
    let harness = Harness::with(Setup {
        telemetry: Some(telemetry.clone()),
        ..Setup::default()
    })
    .await;
    let traceparent = format!("00-{CLIENT_TRACE}-{CLIENT_SPAN}-01");
    let miss = harness
        .get_with("/i/hello", &[("traceparent", &traceparent)])
        .await;
    assert_eq!(miss.status, 200);
    let hit = harness.get("/i/hello").await;
    assert_eq!(hit.status, 200);
    harness.stop().await;
    telemetry.shutdown(soon()).await;

    let spans = recorder.spans();
    let requests = named(&spans, "GET test");
    assert_eq!(requests.len(), 2, "{spans:#?}");
    let (first, second) = (requests[0], requests[1]);
    // The miss joins the client's trace, under the client's span.
    assert_eq!(first.trace_id.to_string(), CLIENT_TRACE);
    assert_eq!(
        first.parent_id.map(|id| id.to_string()).as_deref(),
        Some(CLIENT_SPAN)
    );
    assert_eq!(first.kind, SpanKind::Server);
    for (key, wanted) in [
        ("http.request.method", "GET"),
        ("url.path", "/i/hello"),
        ("url.scheme", "http"),
        ("server.address", "cache.test"),
        ("http.response.status_code", "200"),
        ("http.response.body.size", "11"),
        ("cachedaddy.cache", "test"),
        ("cachedaddy.ecosystem", "proto"),
        ("cachedaddy.class", "immutable"),
        ("cachedaddy.result", "miss"),
        ("cachedaddy.complete", "true"),
    ] {
        assert_eq!(text(first, key), wanted, "{key}");
    }
    // The access line's `ttfb_ms`, which the access tests time against the body.
    let ttfb = text(first, "cachedaddy.ttfb_ms");
    assert!(ttfb.parse::<f64>().is_ok_and(|ms| ms > 0.0), "{ttfb:?}");
    assert_eq!(text(second, "cachedaddy.result"), "hit");
    assert_ne!(second.trace_id, first.trace_id);
    assert_eq!(second.parent_id, None);

    let in_trace =
        |trace| -> Vec<&SpanRecord> { spans.iter().filter(|s| s.trace_id == trace).collect() };
    let miss_spans = in_trace(first.trace_id);
    let child = |name: &str| {
        *miss_spans
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no {name} span in {miss_spans:#?}"))
    };
    let (lookup, fetch, upstream, write) = (
        child("lookup"),
        child("fetch"),
        child("GET"),
        child("write"),
    );
    assert_eq!(lookup.parent_id, Some(first.span_id));
    assert_eq!(text(lookup, "cachedaddy.found"), "none");
    assert_eq!(fetch.parent_id, Some(first.span_id));
    assert_eq!(text(fetch, "cachedaddy.key"), "i/hello");
    assert_eq!(upstream.parent_id, Some(fetch.span_id));
    assert_eq!(upstream.kind, SpanKind::Client);
    assert_eq!(text(upstream, "server.address"), "127.0.0.1");
    assert_eq!(text(upstream, "http.response.status_code"), "200");
    assert!(text(upstream, "url.full").ends_with("/hello"));
    assert_eq!(write.parent_id, Some(fetch.span_id));
    assert_eq!(text(write, "cachedaddy.bytes"), "11");
    // The hit looked up and found the entry; nothing else.
    let hit_spans = in_trace(second.trace_id);
    let names: Vec<_> = hit_spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["lookup", "GET test"]);
    assert_eq!(text(hit_spans[0], "cachedaddy.found"), "entry");

    // The access lines carry the request's trace and span.
    let access: Vec<_> = recorder
        .logs()
        .into_iter()
        .filter(|log| log.target == "cachedaddy::access")
        .collect();
    assert_eq!(access.len(), 2);
    assert_eq!(access[0].trace_id, Some(first.trace_id));
    assert_eq!(access[0].span_id, Some(first.span_id));
}

#[tokio::test]
async fn the_upstream_gets_traceparent_only_when_its_cache_says_so() {
    let receiver = Receiver::start(Answer::Take).await;
    let recorder = Recorder::new(&receiver, ALL);
    let (telemetry, _guard) = install(recorder.clone(), held(4096));
    let traceparent = format!("00-{CLIENT_TRACE}-{CLIENT_SPAN}-01");
    for propagate in [false, true] {
        let harness = Harness::with(Setup {
            telemetry: Some(telemetry.clone()),
            fetch: Fetch {
                trace_context: propagate,
                ..Setup::default().fetch
            },
            ..Setup::default()
        })
        .await;
        let reply = harness
            .get_with("/i/hello", &[("traceparent", &traceparent)])
            .await;
        assert_eq!(reply.status, 200);
        let seen = harness.upstream.seen("/hello");
        let sent = seen[0]
            .headers
            .get("traceparent")
            .map(|v| v.to_str().unwrap().to_owned());
        if propagate {
            // The cache's own upstream span, in the client's trace, sampled.
            let sent = sent.expect("traceparent sent");
            let fields: Vec<&str> = sent.split('-').collect();
            assert_eq!(fields[0], "00");
            assert_eq!(fields[1], CLIENT_TRACE);
            assert_ne!(fields[2], CLIENT_SPAN);
            assert_eq!(fields[3], "01");
            harness.stop().await;
            telemetry.shutdown(soon()).await;
            let spans = recorder.spans();
            let upstream = spans
                .iter()
                .find(|s| s.name == "GET" && s.span_id.to_string() == fields[2])
                .expect("the upstream span the header names");
            assert_eq!(upstream.kind, SpanKind::Client);
        } else {
            // Neither the client's header nor the cache's own.
            assert_eq!(sent, None);
            harness.stop().await;
        }
    }
}

#[tokio::test]
async fn by_default_an_exporter_gets_only_the_access_lines_of_failed_requests() {
    let receiver = Receiver::start(Answer::Take).await;
    let logs = cachedaddy_api::Takes {
        logs: Some(cachedaddy_api::Level::Info),
        spans: None,
        metrics: None,
    };
    let recorder = Recorder::new(&receiver, logs);
    let settings = crate::settings::Export {
        access: crate::settings::AccessLines::default(),
        ..held(4096)
    };
    let (telemetry, _guard) = install(recorder.clone(), settings);
    let harness = Harness::with(Setup {
        telemetry: Some(telemetry.clone()),
        ..Setup::default()
    })
    .await;
    assert_eq!(harness.get("/i/hello").await.status, 200);
    assert_eq!(harness.get("/i/missing").await.status, 404);
    assert_eq!(harness.get("/x/z/pointer/i/hello").await.status, 502);
    assert_eq!(
        harness.metric("cachedaddy_exporter_access_filtered_total"),
        2
    );
    harness.stop().await;
    telemetry.shutdown(soon()).await;
    let paths: Vec<_> = recorder
        .logs()
        .into_iter()
        .filter(|log| log.target == crate::telemetry::ACCESS)
        .map(|log| {
            let path = log.fields.iter().find(|(k, _)| k == "path");
            path.map_or_default(|(_, v)| v.to_string())
        })
        .collect();
    assert_eq!(paths, ["/x/z/pointer/i/hello"]);
}

#[tokio::test]
async fn requests_never_wait_on_an_exporter_that_hangs() {
    // The endpoint never answers and the push never times out: an exporter on the request path
    // would hold every request forever.
    let receiver = Receiver::start(Answer::Hang).await;
    let recorder = Recorder::new(&receiver, ALL);
    let settings = crate::settings::Export {
        batch_size: 1,
        ..held(4)
    };
    let (telemetry, _guard) = install(recorder.clone(), settings);
    let harness = Harness::with(Setup {
        telemetry: Some(telemetry.clone()),
        ..Setup::default()
    })
    .await;
    for _ in 0..20 {
        assert_eq!(harness.get("/i/hello").await.status, 200);
    }
    let sink = telemetry.sink("rec").unwrap();
    assert!(sink.counts.dropped_of(Signal::Spans, Reason::QueueFull) > 0);
    assert!(sink.counts.dropped_of(Signal::Logs, Reason::QueueFull) > 0);
    assert!(harness.metric("cachedaddy_exporter_dropped_total") > 0);
    harness.stop().await;
    telemetry
        .shutdown(Instant::now() + Duration::from_millis(100))
        .await;
}

#[tokio::test]
async fn an_error_the_protocol_words_keeps_its_result_and_entry_in_the_access_line() {
    let (captured, _logging) = crate::tests::access::capture();
    let h = Harness::new().await;
    let missing = h.get("/j/unexplained").await;
    assert!(
        missing.text().starts_with("{\"status\":404,"),
        "{missing:?}"
    );
    let refused = Reply::read(h.send("DELETE", "/j/x", &[]).await).await;
    assert!(
        refused.text().starts_with("{\"status\":405,"),
        "{refused:?}"
    );
    let fields = access_fields(&captured, 2).await;
    let results: Vec<&str> = fields
        .iter()
        .map(|f| f["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["miss", "rejected"], "{fields:#?}");
    assert_eq!(fields[0]["key"], "j/unexplained", "{fields:#?}");
    h.stop().await;
}
