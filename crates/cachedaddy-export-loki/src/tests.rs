use std::io::Read as _;
use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{Batch, Exporter as _, Level, LogRecord, SpanId, TraceId, Value};
use serde_json::json;

use super::{Config, Loki};

fn loki(text: &str) -> Loki {
    Loki::new(toml::from_str::<Config>(text).unwrap())
}

fn record(level: Level, message: &str, trace: bool) -> LogRecord {
    LogRecord {
        time: UNIX_EPOCH + Duration::from_millis(1_500),
        level,
        target: "cachedaddy::access".to_owned(),
        message: message.to_owned(),
        fields: vec![
            ("path".to_owned(), Value::Str("/lodash".to_owned())),
            ("status".to_owned(), Value::I64(200)),
            ("complete".to_owned(), Value::Bool(true)),
            ("message".to_owned(), Value::Str("never shadows".to_owned())),
        ],
        trace_id: trace.then_some(TraceId([0xab; 16])),
        span_id: trace.then_some(SpanId([0xcd; 8])),
    }
}

#[test]
fn lines_go_to_one_stream_per_level_with_few_labels() {
    let exporter = loki(
        r#"
        url = "https://logs.example.org/loki-gw/"
        tenant = "team-a"
        headers = { Authorization = "Basic czNjcmV0" }
        labels = { env = "prod", service_name = "edge-cache" }
        "#,
    );
    let pushes = exporter
        .encode(&Batch::Logs(vec![
            record(Level::Info, "request", true),
            record(Level::Error, "upstream failed", false),
            record(Level::Info, "request", false),
        ]))
        .unwrap();
    assert_eq!(pushes.len(), 1);
    let push = &pushes[0];
    assert_eq!(
        push.url,
        "https://logs.example.org/loki-gw/loki/api/v1/push"
    );
    assert_eq!(push.headers.get("content-type"), Some("application/json"));
    assert_eq!(push.headers.get("x-scope-orgid"), Some("team-a"));
    assert_eq!(push.headers.get("authorization"), Some("Basic czNjcmV0"));
    let body: serde_json::Value = serde_json::from_slice(&push.body).unwrap();
    let streams = body["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(
        streams[0]["stream"],
        json!({ "env": "prod", "level": "info", "service_name": "edge-cache" })
    );
    assert_eq!(streams[1]["stream"]["level"], "error");
    let values = streams[0]["values"].as_array().unwrap();
    assert_eq!(values.len(), 2);
    assert_eq!(values[0][0], "1500000000");
    let line: serde_json::Value = serde_json::from_str(values[0][1].as_str().unwrap()).unwrap();
    assert_eq!(
        line,
        json!({
            "message": "request",
            "target": "cachedaddy::access",
            "path": "/lodash",
            "status": 200,
            "complete": true,
        })
    );
    // The trace is structured metadata, never a label.
    assert_eq!(
        values[0][2],
        json!({ "trace_id": "ab".repeat(16), "span_id": "cd".repeat(8) })
    );
    assert_eq!(values[1].as_array().unwrap().len(), 2);
}

#[test]
fn the_default_stream_is_service_name_and_level() {
    let exporter = loki("url = \"http://loki:3100\"\ncompression = \"gzip\"");
    let push = exporter
        .encode(&Batch::Logs(vec![record(Level::Warn, "odd", false)]))
        .unwrap()
        .remove(0);
    assert_eq!(push.url, "http://loki:3100/loki/api/v1/push");
    assert_eq!(push.headers.get("content-encoding"), Some("gzip"));
    assert_eq!(push.headers.get("x-scope-orgid"), None);
    let mut text = String::new();
    flate2::read::GzDecoder::new(push.body.as_ref())
        .read_to_string(&mut text)
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        body["streams"][0]["stream"],
        json!({ "level": "warn", "service_name": "cachedaddy" })
    );
}

#[test]
fn it_takes_logs_at_its_level_and_nothing_else() {
    let takes = loki("url = \"http://loki:3100\"\nlevel = \"warn\"").takes();
    assert_eq!(takes.logs, Some(Level::Warn));
    assert!(takes.spans.is_none() && takes.metrics.is_none());
    let exporter = loki("url = \"http://loki:3100\"");
    assert_eq!(exporter.takes().logs, Some(Level::Info));
    assert_eq!(
        exporter.encode(&Batch::Spans(Vec::new())).unwrap(),
        Vec::new()
    );
}

#[test]
fn invalid_settings_are_refused_at_load() {
    for (text, wanted) in [
        ("", "missing field `url`"),
        ("url = \"loki:3100\"", "not an http or https URL"),
        ("url = \"http://loki:3100/?x\"", "not a base URL"),
        ("url = \"http://l\"\nlabels = { level = \"x\" }", "reserved"),
        (
            "url = \"http://l\"\nlabels = { \"pod-name\" = \"x\" }",
            "not a label name",
        ),
        ("url = \"http://l\"\nlevel = \"loud\"", "unknown variant"),
        ("url = \"http://l\"\nlables = {}", "unknown field"),
    ] {
        let error = toml::from_str::<Config>(text).unwrap_err().to_string();
        assert!(error.contains(wanted), "{text}: {error}");
    }
}
