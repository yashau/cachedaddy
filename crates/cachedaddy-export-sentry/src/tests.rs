use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{
    Answer, Batch, Exporter as _, Headers, Level, LogRecord, SpanId, TraceId, Value,
};

use super::{Config, Dsn, PANIC, Sentry};

fn sentry(text: &str) -> Sentry {
    Sentry::new(toml::from_str::<Config>(text).unwrap()).unwrap()
}

fn record(level: Level, target: &str, message: &str, fields: Vec<(&str, Value)>) -> LogRecord {
    LogRecord {
        time: UNIX_EPOCH + Duration::from_millis(2_500),
        level,
        target: target.to_owned(),
        message: message.to_owned(),
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        trace_id: Some(TraceId([0x11; 16])),
        span_id: Some(SpanId([0x22; 8])),
    }
}

/// The envelope's three lines: its header, the item's header, the event.
fn lines(body: &[u8]) -> Vec<serde_json::Value> {
    let text = std::str::from_utf8(body).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn dsns_parse_into_the_envelope_endpoint() {
    let dsn = Dsn::parse("https://abc123@o9.ingest.sentry.io/4507").unwrap();
    assert_eq!(
        dsn.envelope,
        "https://o9.ingest.sentry.io/api/4507/envelope/"
    );
    assert_eq!((dsn.public_key.as_str(), dsn.secret_key), ("abc123", None));
    let dsn = Dsn::parse("http://pub:sec@sentry.internal:9000/prefix/7/").unwrap();
    assert_eq!(
        dsn.envelope,
        "http://sentry.internal:9000/prefix/api/7/envelope/"
    );
    assert_eq!(dsn.secret_key.as_deref(), Some("sec"));
    for bad in [
        "sentry.io/1",
        "https://sentry.io/1",
        "https://@sentry.io/1",
        "https://k@sentry.io",
        "https://k@sentry.io/project",
        "ftp://k@sentry.io/1",
    ] {
        assert!(Dsn::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn an_error_line_is_one_event_with_its_trace_and_tags() {
    let exporter = sentry(
        r#"
        dsn = "https://abc123@sentry.example.org/42"
        environment = "production"
        server_name = "cache-1"
        "#,
    );
    let pushes = exporter
        .encode(&Batch::Logs(vec![
            record(
                Level::Error,
                "cachedaddy_core::router",
                "request failed",
                vec![
                    ("cache", Value::Str("npm".to_owned())),
                    ("error", Value::Str("disk gone".to_owned())),
                ],
            ),
            record(Level::Info, "cachedaddy::access", "request", vec![]),
            record(Level::Error, "cachedaddy_core::fetch", "second", vec![]),
        ]))
        .unwrap();
    // One envelope per event; the info line is not one.
    assert_eq!(pushes.len(), 2);
    let push = &pushes[0];
    assert_eq!(push.url, "https://sentry.example.org/api/42/envelope/");
    assert_eq!(
        push.headers.get("content-type"),
        Some("application/x-sentry-envelope")
    );
    assert_eq!(
        push.headers.get("x-sentry-auth"),
        Some(concat!(
            "Sentry sentry_version=7, sentry_client=cachedaddy/",
            env!("CARGO_PKG_VERSION"),
            ", sentry_key=abc123"
        ))
    );
    let lines = lines(&push.body);
    assert_eq!(lines.len(), 3);
    let event = &lines[2];
    assert_eq!(lines[0]["event_id"], event["event_id"]);
    assert_eq!(event["event_id"].as_str().unwrap().len(), 32);
    assert_eq!(lines[1]["type"], "event");
    let raw = std::str::from_utf8(&push.body)
        .unwrap()
        .lines()
        .nth(2)
        .unwrap();
    assert_eq!(lines[1]["length"], raw.len());
    assert_eq!(event["level"], "error");
    assert_eq!(event["logger"], "cachedaddy_core::router");
    assert_eq!(event["logentry"]["formatted"], "request failed");
    assert_eq!(event["environment"], "production");
    assert_eq!(event["server_name"], "cache-1");
    assert_eq!(
        event["release"],
        concat!("cachedaddy@", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(event["timestamp"], 2.5);
    assert_eq!(event["tags"]["cache"], "npm");
    assert_eq!(event["extra"]["error"], "disk gone");
    assert_eq!(event["contexts"]["trace"]["trace_id"], "11".repeat(16));
    assert_eq!(event["contexts"]["trace"]["span_id"], "22".repeat(8));
    assert!(event.get("exception").is_none());
}

#[test]
fn a_panic_is_an_unhandled_exception_with_its_stack() {
    let exporter = sentry("dsn = \"https://k@sentry.example.org/1\"\nsample_rate = 0.0");
    let backtrace = "   0: std::backtrace::Backtrace::force_capture\n             at /rustc/abc/library/std/src/backtrace.rs:312:13\n   1: cachedaddy_core::telemetry::panic_hook\n             at ./crates/cachedaddy-core/src/telemetry/mod.rs:40:20\n   2: core::ops::function::Fn::call\n";
    let pushes = exporter
        .encode(&Batch::Logs(vec![record(
            Level::Error,
            PANIC,
            "index out of bounds",
            vec![
                ("location", Value::Str("src/fetch.rs:10:5".to_owned())),
                ("thread", Value::Str("tokio-runtime-worker".to_owned())),
                ("backtrace", Value::Str(backtrace.to_owned())),
            ],
        )]))
        .unwrap();
    // A sample rate of nothing still sends panics.
    assert_eq!(pushes.len(), 1);
    let event = lines(&pushes[0].body).remove(2);
    let exception = &event["exception"]["values"][0];
    assert_eq!(exception["type"], "panic");
    assert_eq!(exception["value"], "index out of bounds");
    assert_eq!(exception["mechanism"]["handled"], false);
    let frames = exception["stacktrace"]["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 3);
    // Oldest first, as Sentry wants them.
    assert_eq!(frames[0]["function"], "core::ops::function::Fn::call");
    assert_eq!(
        frames[1]["function"],
        "cachedaddy_core::telemetry::panic_hook"
    );
    assert_eq!(
        frames[1]["filename"],
        "./crates/cachedaddy-core/src/telemetry/mod.rs"
    );
    assert_eq!(frames[1]["lineno"], 40);
    assert_eq!(frames[1]["colno"], 20);
    assert_eq!(frames[1]["in_app"], true);
    assert_eq!(frames[2]["in_app"], false);
    assert_eq!(event["culprit"], "src/fetch.rs:10:5");
    assert_eq!(event["extra"]["thread"], "tokio-runtime-worker");
    assert!(event["extra"].get("backtrace").is_none());
    // Sampled out: ordinary errors are not sent.
    let none = exporter
        .encode(&Batch::Logs(vec![record(Level::Error, "x", "y", vec![])]))
        .unwrap();
    assert_eq!(none, Vec::new());
}

#[test]
fn warnings_are_taken_only_when_configured() {
    let errors = sentry("dsn = \"https://k@s.example.org/1\"");
    assert_eq!(errors.takes().logs, Some(Level::Error));
    assert!(errors.takes().spans.is_none() && errors.takes().metrics.is_none());
    let warn = record(Level::Warn, "x", "odd", vec![]);
    assert_eq!(
        errors.encode(&Batch::Logs(vec![warn.clone()])).unwrap(),
        Vec::new()
    );
    let warnings = sentry("dsn = \"https://k@s.example.org/1\"\nlevel = \"warn\"");
    let pushes = warnings.encode(&Batch::Logs(vec![warn])).unwrap();
    assert_eq!(lines(&pushes[0].body)[2]["level"], "warning");
}

#[test]
fn rate_limits_and_refusals_are_failures() {
    let exporter = sentry("dsn = \"https://k@s.example.org/1\"");
    let answer = |status: u16| {
        let mut headers = Headers::new();
        headers.append("retry-after", "60");
        Answer {
            status,
            headers,
            trailers: Headers::new(),
            body: bytes::Bytes::from_static(b"{\"detail\":\"bad\"}"),
        }
    };
    assert_eq!(exporter.accepted(&answer(200)), Ok(()));
    assert_eq!(
        exporter.accepted(&answer(429)),
        Err("rate limited (retry after 60s)".to_owned())
    );
    assert!(exporter.accepted(&answer(403)).unwrap_err().contains("403"));
}

#[test]
fn a_bad_dsn_is_refused_without_echoing_it() {
    let config: Config = toml::from_str("dsn = \"https://s3cret-key@sentry.example.org\"").unwrap();
    let error = Sentry::new(config).unwrap_err().to_string();
    assert!(error.contains("not a Sentry DSN"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
    let error = toml::from_str::<Config>("dsn = \"https://k@s/1\"\nsample_rate = 2.0")
        .unwrap_err()
        .to_string();
    assert!(error.contains("must be from 0.0 to 1.0"), "{error}");
}
