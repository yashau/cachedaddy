use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{
    Answer, Batch, Exporter as _, Headers, HistogramPoint, Level, LogRecord, Metric, MetricData,
    Number, NumberPoint, SpanId, SpanKind, SpanRecord, SpanStatus, TraceId, Value,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use prost::Message as _;

use super::{Config, Otlp, Protocol};

fn config(text: &str) -> Config {
    toml::from_str(text).unwrap()
}

fn otlp(text: &str) -> Otlp {
    Otlp::new(config(text), |_| None).unwrap()
}

fn span() -> SpanRecord {
    SpanRecord {
        trace_id: TraceId([7; 16]),
        span_id: SpanId([1; 8]),
        parent_id: Some(SpanId([2; 8])),
        name: "GET npm".to_owned(),
        kind: SpanKind::Server,
        start: UNIX_EPOCH + Duration::from_secs(10),
        end: UNIX_EPOCH + Duration::from_secs(11),
        attributes: vec![
            ("cachedaddy.result".to_owned(), Value::Str("hit".to_owned())),
            ("http.response.status_code".to_owned(), Value::I64(200)),
        ],
        status: SpanStatus::Error("answered 502".to_owned()),
    }
}

fn text(value: Option<&opentelemetry_proto::tonic::common::v1::AnyValue>) -> String {
    match value.and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(text)) => text.clone(),
        other => format!("{other:?}"),
    }
}

#[test]
fn spans_go_to_v1_traces_as_protobuf_with_the_resource() {
    let exporter = otlp(
        r#"
        endpoint = "https://collector.example.org:4318/otlp/"
        headers = { Authorization = "Bearer t0ken" }
        resource = { "service.instance.id" = "cache-1" }
        "#,
    );
    let pushes = exporter.encode(&Batch::Spans(vec![span()])).unwrap();
    assert_eq!(pushes.len(), 1);
    let push = &pushes[0];
    assert_eq!(
        push.url,
        "https://collector.example.org:4318/otlp/v1/traces"
    );
    assert!(!push.http2);
    assert_eq!(
        push.headers.get("content-type"),
        Some("application/x-protobuf")
    );
    assert_eq!(push.headers.get("authorization"), Some("Bearer t0ken"));
    let request = ExportTraceServiceRequest::decode(push.body.clone()).unwrap();
    let resource = request.resource_spans[0].resource.as_ref().unwrap();
    let attribute = |key: &str| {
        resource
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .map(|kv| text(kv.value.as_ref()))
    };
    assert_eq!(attribute("service.name").as_deref(), Some("cachedaddy"));
    assert_eq!(attribute("service.instance.id").as_deref(), Some("cache-1"));
    let scope_spans = &request.resource_spans[0].scope_spans[0];
    assert_eq!(scope_spans.scope.as_ref().unwrap().name, "cachedaddy");
    let span = &scope_spans.spans[0];
    assert_eq!(span.trace_id, vec![7; 16]);
    assert_eq!(span.span_id, vec![1; 8]);
    assert_eq!(span.parent_span_id, vec![2; 8]);
    assert_eq!(span.name, "GET npm");
    assert_eq!(span.kind, 2, "server");
    assert_eq!(span.start_time_unix_nano, 10_000_000_000);
    assert_eq!(span.end_time_unix_nano, 11_000_000_000);
    assert_eq!(span.attributes[0].key, "cachedaddy.result");
    assert_eq!(text(span.attributes[0].value.as_ref()), "hit");
    let status = span.status.as_ref().unwrap();
    assert_eq!((status.code, status.message.as_str()), (2, "answered 502"));
}

#[test]
fn logs_are_grouped_by_target_with_severity_and_trace() {
    let exporter = otlp("");
    let record = |target: &str, level, message: &str| LogRecord {
        time: UNIX_EPOCH + Duration::from_secs(5),
        level,
        target: target.to_owned(),
        message: message.to_owned(),
        fields: vec![("cache".to_owned(), Value::Str("npm".to_owned()))],
        trace_id: Some(TraceId([3; 16])),
        span_id: Some(SpanId([4; 8])),
    };
    let pushes = exporter
        .encode(&Batch::Logs(vec![
            record("cachedaddy::access", Level::Info, "request"),
            record("cachedaddy_core::fetch", Level::Error, "upstream failed"),
            record("cachedaddy::access", Level::Info, "request"),
        ]))
        .unwrap();
    assert_eq!(pushes[0].url, "http://localhost:4318/v1/logs");
    let request = ExportLogsServiceRequest::decode(pushes[0].body.clone()).unwrap();
    let scopes = &request.resource_logs[0].scope_logs;
    assert_eq!(scopes.len(), 2);
    assert_eq!(scopes[0].scope.as_ref().unwrap().name, "cachedaddy::access");
    assert_eq!(scopes[0].log_records.len(), 2);
    let error = &scopes[1].log_records[0];
    assert_eq!(
        (error.severity_number, error.severity_text.as_str()),
        (17, "ERROR")
    );
    assert_eq!(text(error.body.as_ref()), "upstream failed");
    assert_eq!(error.trace_id, vec![3; 16]);
    assert_eq!(error.span_id, vec![4; 8]);
    assert_eq!(error.attributes[0].key, "cache");
}

#[test]
fn metrics_are_cumulative_sums_gauges_and_histograms() {
    let exporter = otlp("compression = \"gzip\"");
    let at = UNIX_EPOCH + Duration::from_secs(100);
    let attributes = vec![("cache".to_owned(), Value::Str("npm".to_owned()))];
    let collection = vec![
        Metric {
            name: "cachedaddy.hits".to_owned(),
            description: "Hits.".to_owned(),
            unit: String::new(),
            data: MetricData::Sum {
                monotonic: true,
                points: vec![NumberPoint {
                    attributes: attributes.clone(),
                    start: Some(UNIX_EPOCH),
                    time: at,
                    value: Number::I64(42),
                }],
            },
        },
        Metric {
            name: "cachedaddy.storage.used".to_owned(),
            description: String::new(),
            unit: "By".to_owned(),
            data: MetricData::Gauge(vec![NumberPoint {
                attributes: Vec::new(),
                start: None,
                time: at,
                value: Number::I64(1024),
            }]),
        },
        Metric {
            name: "http.server.request.duration".to_owned(),
            description: String::new(),
            unit: "s".to_owned(),
            data: MetricData::Histogram(vec![HistogramPoint {
                attributes,
                start: UNIX_EPOCH,
                time: at,
                count: 3,
                sum: 0.5,
                min: Some(0.1),
                max: Some(0.3),
                bounds: vec![0.25],
                counts: vec![2, 1],
            }]),
        },
    ];
    let pushes = exporter.encode(&Batch::Metrics(collection)).unwrap();
    let push = &pushes[0];
    assert_eq!(push.url, "http://localhost:4318/v1/metrics");
    assert_eq!(push.headers.get("content-encoding"), Some("gzip"));
    let mut body = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(push.body.as_ref()),
        &mut body,
    )
    .unwrap();
    let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
    let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
    let Some(Data::Sum(sum)) = &metrics[0].data else {
        panic!("not a sum: {:?}", metrics[0].data)
    };
    assert!(sum.is_monotonic);
    assert_eq!(sum.aggregation_temporality, 2, "cumulative");
    assert_eq!(sum.data_points[0].time_unix_nano, 100_000_000_000);
    let Some(Data::Gauge(gauge)) = &metrics[1].data else {
        panic!("not a gauge")
    };
    assert_eq!(gauge.data_points.len(), 1);
    assert_eq!(metrics[1].unit, "By");
    let Some(Data::Histogram(histogram)) = &metrics[2].data else {
        panic!("not a histogram")
    };
    let point = &histogram.data_points[0];
    assert_eq!(
        (point.count, point.sum, point.min, point.max),
        (3, Some(0.5), Some(0.1), Some(0.3))
    );
    assert_eq!(point.explicit_bounds, vec![0.25]);
    assert_eq!(point.bucket_counts, vec![2, 1]);
}

#[test]
fn grpc_frames_the_message_and_reads_the_status_from_trailers() {
    let exporter = otlp("protocol = \"grpc\"\nendpoint = \"http://collector:4317\"");
    let push = exporter
        .encode(&Batch::Spans(vec![span()]))
        .unwrap()
        .remove(0);
    assert_eq!(
        push.url,
        "http://collector:4317/opentelemetry.proto.collector.trace.v1.TraceService/Export"
    );
    assert!(push.http2);
    assert_eq!(push.headers.get("content-type"), Some("application/grpc"));
    assert_eq!(push.headers.get("te"), Some("trailers"));
    assert_eq!(push.body[0], 0, "not compressed");
    let length = u32::from_be_bytes(push.body[1..5].try_into().unwrap()) as usize;
    assert_eq!(length, push.body.len() - 5);
    ExportTraceServiceRequest::decode(&push.body[5..]).unwrap();

    let answer = |status: u16, trailers: &[(&str, &str)], head: &[(&str, &str)]| {
        let fill = |fields: &[(&str, &str)]| {
            let mut headers = Headers::new();
            for (name, value) in fields {
                headers.append(name, *value);
            }
            headers
        };
        Answer {
            status,
            headers: fill(head),
            trailers: fill(trailers),
            body: bytes::Bytes::new(),
        }
    };
    assert_eq!(
        exporter.accepted(&answer(200, &[("grpc-status", "0")], &[])),
        Ok(())
    );
    assert_eq!(
        exporter.accepted(&answer(
            200,
            &[],
            &[("grpc-status", "14"), ("grpc-message", "collector%20down")]
        )),
        Err("gRPC status 14: collector down".to_owned())
    );
    assert!(exporter.accepted(&answer(200, &[], &[])).is_err());
    assert!(exporter.accepted(&answer(503, &[], &[])).is_err());

    // Sent again: what may succeed later.
    for code in ["1", "4", "10", "11", "14", "15"] {
        assert!(
            exporter.retryable(&answer(200, &[("grpc-status", code)], &[])),
            "{code}"
        );
    }
    assert!(exporter.retryable(&answer(200, &[], &[("grpc-status", "14")])));
    for status in [429, 502, 503, 504] {
        assert!(exporter.retryable(&answer(status, &[], &[])), "{status}");
    }
    // Not: what will fail the same way again.
    for code in ["3", "7", "8", "12", "16"] {
        assert!(
            !exporter.retryable(&answer(200, &[("grpc-status", code)], &[])),
            "{code}"
        );
    }
    assert!(!exporter.retryable(&answer(200, &[], &[])));
    assert!(!exporter.retryable(&answer(400, &[], &[])));
    assert!(!exporter.retryable(&answer(500, &[], &[])));
}

#[test]
fn http_answers_other_than_2xx_are_refusals() {
    let exporter = otlp("");
    let answer = |status| Answer {
        status,
        headers: Headers::new(),
        trailers: Headers::new(),
        body: bytes::Bytes::from_static(b"bad request\n"),
    };
    assert_eq!(exporter.accepted(&answer(200)), Ok(()));
    assert_eq!(
        exporter.accepted(&answer(400)),
        Err("answered 400: bad request".to_owned())
    );
    // Sent again: a rate limit or a server error; never another refusal.
    for status in [429, 500, 502, 503, 504] {
        assert!(exporter.retryable(&answer(status)), "{status}");
    }
    for status in [400, 401, 403, 404, 413] {
        assert!(!exporter.retryable(&answer(status)), "{status}");
    }
}

#[test]
fn signals_level_and_sampling_follow_the_configuration() {
    let all = otlp("").takes();
    assert_eq!(all.logs, Some(Level::Info));
    assert_eq!(all.spans.unwrap().ratio, 1.0);
    assert!(all.spans.unwrap().parent_based);
    assert_eq!(all.metrics, Some(Duration::from_secs(60)));
    let some = otlp(
        r#"
        signals = ["traces"]
        sample_ratio = 0.25
        parent_based = false
        "#,
    )
    .takes();
    assert_eq!((some.logs, some.metrics), (None, None));
    let sampler = some.spans.unwrap();
    assert_eq!((sampler.ratio, sampler.parent_based), (0.25, false));
    let errors = otlp("signals = [\"logs\"]\nlog_level = \"warn\"").takes();
    assert_eq!(errors.logs, Some(Level::Warn));
}

#[test]
fn invalid_settings_are_refused_at_load() {
    for (text, wanted) in [
        ("sample_ratio = 1.5", "must be from 0.0 to 1.0"),
        ("endpoint = \"collector:4318\"", "not an http or https URL"),
        ("endpoint = \"http://c/?x=1\"", "not a base URL"),
        ("protocol = \"http/json\"", "unknown variant"),
        ("signals = [\"profiles\"]", "unknown variant"),
        ("endpont = \"http://c\"", "unknown field"),
    ] {
        let error = toml::from_str::<Config>(text).unwrap_err().to_string();
        assert!(error.contains(wanted), "{text}: {error}");
    }
}

#[test]
fn otel_variables_fill_what_the_configuration_leaves_out() {
    let env = |name: &str| {
        Some(
            match name {
                "OTEL_EXPORTER_OTLP_ENDPOINT" => "http://otel.internal:4317",
                "OTEL_EXPORTER_OTLP_PROTOCOL" => "grpc",
                "OTEL_EXPORTER_OTLP_HEADERS" => "api-key=s%3Dcret,x-team=cache",
                "OTEL_RESOURCE_ATTRIBUTES" => {
                    "service.name=ignored,deployment.environment.name=prod"
                }
                "OTEL_SERVICE_NAME" => "edge-cache",
                _ => return None,
            }
            .to_owned(),
        )
    };
    let exporter = Otlp::new(config(""), env).unwrap();
    assert_eq!(exporter.protocol, Protocol::Grpc);
    assert_eq!(exporter.endpoint, "http://otel.internal:4317");
    let headers: Vec<_> = exporter
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.expose()))
        .collect();
    assert_eq!(headers, [("api-key", "s=cret"), ("x-team", "cache")]);
    let resource = |key: &str| {
        exporter
            .resource
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(resource("service.name"), Some("edge-cache"));
    assert_eq!(resource("deployment.environment.name"), Some("prod"));

    // The configuration wins over every variable.
    let exporter = Otlp::new(
        config(
            r#"
            endpoint = "https://collector:4318"
            protocol = "http/protobuf"
            headers = { authorization = "Basic x" }
            resource = { "service.name" = "configured" }
            "#,
        ),
        env,
    )
    .unwrap();
    assert_eq!(exporter.protocol, Protocol::HttpProtobuf);
    assert_eq!(exporter.endpoint, "https://collector:4318");
    assert_eq!(exporter.headers.len(), 1);
    assert_eq!(
        exporter
            .resource
            .iter()
            .find(|(k, _)| k == "service.name")
            .map(|(_, v)| v.as_str()),
        Some("configured")
    );

    let bad = |name: &str| (name == "OTEL_EXPORTER_OTLP_PROTOCOL").then(|| "http/json".to_owned());
    let error = Otlp::new(config(""), bad).unwrap_err().to_string();
    assert!(error.contains("OTEL_EXPORTER_OTLP_PROTOCOL"), "{error}");
}
