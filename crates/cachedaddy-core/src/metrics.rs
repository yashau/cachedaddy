//! Metrics: OpenTelemetry instruments, read by Prometheus on `/metrics` (R35, R36).
//!
//! Instruments are created through one OpenTelemetry meter, so the OTLP exporter can later read
//! the same instruments. `/metrics` is opentelemetry-prometheus's translation of them, which
//! follows the standard OpenTelemetry-to-Prometheus rules: dots become underscores, the unit is
//! suffixed and counters end in `_total` (`http.server.request.duration` in `s` is
//! `http_server_request_duration_seconds`). Process metrics (`process_*`) come from the
//! Prometheus client's process collector in the same registry.

use std::fmt;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, Meter, MeterProvider as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{Encoder as _, TextEncoder};

/// The bucket boundaries of request durations, in seconds: OpenTelemetry's recommended ones for
/// `http.server.request.duration`, then longer ones for big downloads.
const DURATION_BUCKETS: [f64; 18] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 30.0, 60.0,
    300.0, 1800.0,
];

/// The process's metrics.
pub struct Metrics {
    registry: prometheus::Registry,
    provider: SdkMeterProvider,
    meter: Meter,
    request_duration: Histogram<f64>,
}

impl fmt::Debug for Metrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Metrics {
    /// A fresh set of instruments and its Prometheus registry.
    ///
    /// # Errors
    ///
    /// If the Prometheus exporter or the process collector cannot be registered.
    pub fn new() -> Result<Self, String> {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .build()
            .map_err(|error| format!("cannot start the Prometheus exporter: {error}"))?;
        #[cfg(target_os = "linux")]
        registry
            .register(Box::new(
                prometheus::process_collector::ProcessCollector::for_self(),
            ))
            .map_err(|error| format!("cannot collect process metrics: {error}"))?;
        let provider = SdkMeterProvider::builder()
            .with_resource(
                Resource::builder()
                    .with_service_name("cachedaddy")
                    .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                    .build(),
            )
            .with_reader(exporter)
            .build();
        let meter = provider.meter("cachedaddy");
        let request_duration = meter
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_description("Duration of HTTP server requests.")
            .with_boundaries(DURATION_BUCKETS.to_vec())
            .build();
        Ok(Self {
            registry,
            provider,
            meter,
            request_duration,
        })
    }

    /// The meter every other instrument is created from.
    #[must_use]
    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    /// Records one finished request.
    pub(crate) fn request(&self, seconds: f64, attributes: &[KeyValue]) {
        self.request_duration.record(seconds, attributes);
    }

    /// Everything, in the Prometheus text format.
    ///
    /// # Errors
    ///
    /// If encoding fails, which would be a bug.
    pub fn render(&self) -> Result<String, String> {
        let mut text = Vec::new();
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut text)
            .map_err(|error| error.to_string())?;
        String::from_utf8(text).map_err(|error| error.to_string())
    }
}

impl Drop for Metrics {
    fn drop(&mut self) {
        // Nothing is pushed anywhere; shutting down only releases the reader.
        let _ = self.provider.shutdown();
    }
}
