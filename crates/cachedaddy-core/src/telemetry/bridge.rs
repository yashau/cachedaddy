//! Metrics for the exporters: an OpenTelemetry periodic reader per exporter that takes them, whose
//! "exporter" turns each collection into the API's [`Metric`]s and queues it.
//!
//! The reader runs on its own thread and only queues, so a slow endpoint never holds it up.
//! Collections are cumulative: one dropped on a full queue loses nothing the next does not carry.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{Attributes, HistogramPoint, Metric, MetricData, Number, NumberPoint, Value};
use opentelemetry::KeyValue;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::{self, AggregatedMetrics, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;

use super::Sink;

/// Queues every collection for one exporter.
#[derive(Debug)]
pub(crate) struct Bridge(pub(crate) Arc<Sink>);

impl PushMetricExporter for Bridge {
    fn export(
        &self,
        metrics: &ResourceMetrics,
    ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
        self.0.metrics(convert(metrics));
        std::future::ready(Ok(()))
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

fn attributes<'a>(kvs: impl Iterator<Item = &'a KeyValue>) -> Attributes {
    kvs.map(|kv| (kv.key.as_str().to_owned(), value(&kv.value)))
        .collect()
}

pub(crate) fn value(value: &opentelemetry::Value) -> Value {
    match value {
        opentelemetry::Value::Bool(value) => Value::Bool(*value),
        opentelemetry::Value::I64(value) => Value::I64(*value),
        opentelemetry::Value::F64(value) => Value::F64(*value),
        opentelemetry::Value::String(value) => Value::Str(value.as_str().to_owned()),
        other => Value::Str(other.to_string()),
    }
}

/// A number the API carries: integers as `I64` (a `u64` past its range saturates).
trait Num: Copy {
    fn number(self) -> Number;
    fn float(self) -> f64;
}

impl Num for u64 {
    fn number(self) -> Number {
        Number::I64(i64::try_from(self).unwrap_or(i64::MAX))
    }
    #[expect(clippy::cast_precision_loss, reason = "a histogram sum is a float")]
    fn float(self) -> f64 {
        self as f64
    }
}

impl Num for i64 {
    fn number(self) -> Number {
        Number::I64(self)
    }
    #[expect(clippy::cast_precision_loss, reason = "a histogram sum is a float")]
    fn float(self) -> f64 {
        self as f64
    }
}

impl Num for f64 {
    fn number(self) -> Number {
        Number::F64(self)
    }
    fn float(self) -> f64 {
        self
    }
}

fn data<T: Num>(data: &data::MetricData<T>) -> Option<MetricData> {
    Some(match data {
        data::MetricData::Sum(sum) => MetricData::Sum {
            monotonic: sum.is_monotonic(),
            points: sum
                .data_points()
                .map(|point| NumberPoint {
                    attributes: attributes(point.attributes()),
                    start: Some(sum.start_time()),
                    time: sum.time(),
                    value: point.value().number(),
                })
                .collect(),
        },
        data::MetricData::Gauge(gauge) => MetricData::Gauge(
            gauge
                .data_points()
                .map(|point| NumberPoint {
                    attributes: attributes(point.attributes()),
                    start: gauge.start_time(),
                    time: gauge.time(),
                    value: point.value().number(),
                })
                .collect(),
        ),
        data::MetricData::Histogram(histogram) => MetricData::Histogram(
            histogram
                .data_points()
                .map(|point| HistogramPoint {
                    attributes: attributes(point.attributes()),
                    start: histogram.start_time(),
                    time: histogram.time(),
                    count: point.count(),
                    sum: point.sum().float(),
                    min: point.min().map(Num::float),
                    max: point.max().map(Num::float),
                    bounds: point.bounds().collect(),
                    counts: point.bucket_counts().collect(),
                })
                .collect(),
        ),
        // No instrument of the core uses exponential histograms.
        data::MetricData::ExponentialHistogram(_) => return None,
    })
}

/// One collection as the API's metrics, instruments without points left out.
pub(crate) fn convert(metrics: &ResourceMetrics) -> Vec<Metric> {
    metrics
        .scope_metrics()
        .flat_map(data::ScopeMetrics::metrics)
        .filter_map(|metric| {
            let data = match metric.data() {
                AggregatedMetrics::F64(d) => data(d),
                AggregatedMetrics::U64(d) => data(d),
                AggregatedMetrics::I64(d) => data(d),
            }?;
            let empty = match &data {
                MetricData::Sum { points, .. } | MetricData::Gauge(points) => points.is_empty(),
                MetricData::Histogram(points) => points.is_empty(),
            };
            (!empty).then(|| Metric {
                name: metric.name().to_owned(),
                description: metric.description().to_owned(),
                unit: metric.unit().to_owned(),
                data,
            })
        })
        .collect()
}
