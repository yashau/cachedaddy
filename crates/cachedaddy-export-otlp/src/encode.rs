//! The API's signals as OTLP protobuf messages.

use std::time::{SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    Attributes, Level, LogRecord, Metric, MetricData, Number, SpanKind, SpanRecord, SpanStatus,
    Value,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1 as logs;
use opentelemetry_proto::tonic::metrics::v1 as metrics;
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1 as trace;
use prost::Message as _;

/// The instrumentation scope of spans and metrics.
fn scope(name: &str) -> InstrumentationScope {
    InstrumentationScope {
        name: name.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        ..Default::default()
    }
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
    })
}

fn any(value: &Value) -> AnyValue {
    AnyValue {
        value: Some(match value {
            Value::Str(text) => any_value::Value::StringValue(text.clone()),
            Value::Bool(value) => any_value::Value::BoolValue(*value),
            Value::I64(value) => any_value::Value::IntValue(*value),
            Value::F64(value) => any_value::Value::DoubleValue(*value),
        }),
    }
}

fn key_values(attributes: &Attributes) -> Vec<KeyValue> {
    attributes
        .iter()
        .map(|(key, value)| KeyValue {
            key: key.clone(),
            value: Some(any(value)),
            ..Default::default()
        })
        .collect()
}

/// The resource every message names.
pub(crate) fn resource(attributes: &[(String, String)]) -> Resource {
    Resource {
        attributes: attributes
            .iter()
            .map(|(key, value)| KeyValue {
                key: key.clone(),
                value: Some(any(&Value::Str(value.clone()))),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

pub(crate) fn spans(resource: Resource, spans: &[SpanRecord]) -> Vec<u8> {
    let spans = spans
        .iter()
        .map(|span| trace::Span {
            trace_id: span.trace_id.0.to_vec(),
            span_id: span.span_id.0.to_vec(),
            parent_span_id: span.parent_id.map_or_default(|id| id.0.to_vec()),
            name: span.name.clone(),
            kind: match span.kind {
                SpanKind::Internal => trace::span::SpanKind::Internal,
                SpanKind::Server => trace::span::SpanKind::Server,
                SpanKind::Client => trace::span::SpanKind::Client,
            } as i32,
            start_time_unix_nano: nanos(span.start),
            end_time_unix_nano: nanos(span.end),
            attributes: key_values(&span.attributes),
            status: match &span.status {
                SpanStatus::Unset => None,
                SpanStatus::Error(message) => Some(trace::Status {
                    message: message.clone(),
                    code: trace::status::StatusCode::Error as i32,
                }),
            },
            ..Default::default()
        })
        .collect();
    ExportTraceServiceRequest {
        resource_spans: vec![trace::ResourceSpans {
            resource: Some(resource),
            scope_spans: vec![trace::ScopeSpans {
                scope: Some(scope("cachedaddy")),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

fn severity(level: Level) -> logs::SeverityNumber {
    match level {
        Level::Error => logs::SeverityNumber::Error,
        Level::Warn => logs::SeverityNumber::Warn,
        Level::Info => logs::SeverityNumber::Info,
        Level::Debug => logs::SeverityNumber::Debug,
        Level::Trace => logs::SeverityNumber::Trace,
    }
}

/// Logs grouped by target, each target an instrumentation scope, as OpenTelemetry's `tracing`
/// bridge does.
pub(crate) fn logs(resource: Resource, records: &[LogRecord]) -> Vec<u8> {
    let mut scopes: Vec<logs::ScopeLogs> = Vec::new();
    for record in records {
        let log = logs::LogRecord {
            time_unix_nano: nanos(record.time),
            observed_time_unix_nano: nanos(record.time),
            severity_number: severity(record.level) as i32,
            severity_text: record.level.as_str().to_uppercase(),
            body: Some(any(&Value::Str(record.message.clone()))),
            attributes: key_values(&record.fields),
            trace_id: record.trace_id.map_or_default(|id| id.0.to_vec()),
            span_id: record.span_id.map_or_default(|id| id.0.to_vec()),
            ..Default::default()
        };
        match scopes
            .iter_mut()
            .find(|s| s.scope.as_ref().is_some_and(|s| s.name == record.target))
        {
            Some(scope_logs) => scope_logs.log_records.push(log),
            None => scopes.push(logs::ScopeLogs {
                scope: Some(scope(&record.target)),
                log_records: vec![log],
                ..Default::default()
            }),
        }
    }
    ExportLogsServiceRequest {
        resource_logs: vec![logs::ResourceLogs {
            resource: Some(resource),
            scope_logs: scopes,
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

fn number(value: Number) -> metrics::number_data_point::Value {
    match value {
        Number::I64(value) => metrics::number_data_point::Value::AsInt(value),
        Number::F64(value) => metrics::number_data_point::Value::AsDouble(value),
    }
}

fn number_points(points: &[cachedaddy_api::NumberPoint]) -> Vec<metrics::NumberDataPoint> {
    points
        .iter()
        .map(|point| metrics::NumberDataPoint {
            attributes: key_values(&point.attributes),
            start_time_unix_nano: point.start.map_or(0, nanos),
            time_unix_nano: nanos(point.time),
            value: Some(number(point.value)),
            ..Default::default()
        })
        .collect()
}

pub(crate) fn metrics(resource: Resource, collection: &[Metric]) -> Vec<u8> {
    let cumulative = metrics::AggregationTemporality::Cumulative as i32;
    let metrics = collection
        .iter()
        .map(|metric| metrics::Metric {
            name: metric.name.clone(),
            description: metric.description.clone(),
            unit: metric.unit.clone(),
            data: Some(match &metric.data {
                MetricData::Sum { monotonic, points } => metrics::metric::Data::Sum(metrics::Sum {
                    data_points: number_points(points),
                    aggregation_temporality: cumulative,
                    is_monotonic: *monotonic,
                }),
                MetricData::Gauge(points) => metrics::metric::Data::Gauge(metrics::Gauge {
                    data_points: number_points(points),
                }),
                MetricData::Histogram(points) => {
                    metrics::metric::Data::Histogram(metrics::Histogram {
                        data_points: points
                            .iter()
                            .map(|point| metrics::HistogramDataPoint {
                                attributes: key_values(&point.attributes),
                                start_time_unix_nano: nanos(point.start),
                                time_unix_nano: nanos(point.time),
                                count: point.count,
                                sum: Some(point.sum),
                                bucket_counts: point.counts.clone(),
                                explicit_bounds: point.bounds.clone(),
                                min: point.min,
                                max: point.max,
                                ..Default::default()
                            })
                            .collect(),
                        aggregation_temporality: cumulative,
                    })
                }
            }),
            ..Default::default()
        })
        .collect();
    ExportMetricsServiceRequest {
        resource_metrics: vec![metrics::ResourceMetrics {
            resource: Some(resource),
            scope_metrics: vec![metrics::ScopeMetrics {
                scope: Some(scope("cachedaddy")),
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}
