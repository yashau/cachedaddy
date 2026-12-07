//! The OTLP exporter: traces, metrics and logs to any OpenTelemetry collector, over HTTP with
//! protobuf bodies (`http/protobuf`, the default) or gRPC.
//!
//! It only encodes; the core queues, batches and sends (see [`cachedaddy_api::Exporter`]).
//! Settings left out fall back on the standard `OTEL_*` variables, then on OpenTelemetry's
//! defaults: `endpoint` on `OTEL_EXPORTER_OTLP_ENDPOINT` (else `http://localhost:4318`, or
//! `:4317` for gRPC), `protocol` on `OTEL_EXPORTER_OTLP_PROTOCOL`, `headers` on
//! `OTEL_EXPORTER_OTLP_HEADERS`; the resource takes `OTEL_RESOURCE_ATTRIBUTES` and
//! `OTEL_SERVICE_NAME` under its own `resource` keys.

mod encode;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    Answer, Batch, BoxFuture, Error, Exporter, Headers, HumanDuration, Level, Push, Result,
    Sampler, Secret, Takes,
};
use serde::{Deserialize, Deserializer, Serialize};

/// The exporter's factory, as `type = "otlp"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn Exporter;
    type Config = Config;
    const TYPE: &'static str = "otlp";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Exporter>>> {
        Box::pin(async move {
            let otlp = Otlp::new(config, |name| std::env::var(name).ok())?;
            Ok(Arc::new(otlp) as Arc<dyn Exporter>)
        })
    }
}

/// The transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    /// HTTP POSTs of protobuf to `<endpoint>/v1/traces`, `/v1/metrics` and `/v1/logs`.
    #[serde(rename = "http/protobuf")]
    HttpProtobuf,
    /// gRPC unary calls over HTTP/2 to the collector services.
    #[serde(rename = "grpc")]
    Grpc,
}

/// How bodies are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    /// Not at all.
    #[default]
    None,
    /// gzip.
    Gzip,
}

/// One of the signals it can ship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalName {
    /// Spans.
    Traces,
    /// Every instrument, at `metrics_interval`.
    Metrics,
    /// Log lines.
    Logs,
}

/// A log level, as configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LevelName {
    /// `error`.
    Error,
    /// `warn`.
    Warn,
    /// `info`.
    Info,
    /// `debug`.
    Debug,
    /// `trace`.
    Trace,
}

impl From<LevelName> for Level {
    fn from(level: LevelName) -> Self {
        match level {
            LevelName::Error => Self::Error,
            LevelName::Warn => Self::Warn,
            LevelName::Info => Self::Info,
            LevelName::Debug => Self::Debug,
            LevelName::Trace => Self::Trace,
        }
    }
}

/// A share of traces from 0.0 to 1.0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Ratio(pub f64);

impl<'de> Deserialize<'de> for Ratio {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let ratio = f64::deserialize(deserializer)?;
        if (0.0..=1.0).contains(&ratio) {
            Ok(Self(ratio))
        } else {
            Err(serde::de::Error::custom("must be from 0.0 to 1.0"))
        }
    }
}

/// An `http` or `https` base URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Endpoint(pub String);

impl Endpoint {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        let rest = text
            .strip_prefix("http://")
            .or_else(|| text.strip_prefix("https://"))
            .ok_or_else(|| format!("{text:?} is not an http or https URL"))?;
        if rest.is_empty() || rest.starts_with('/') || text.contains(['?', '#', ' ']) {
            return Err(format!(
                "{text:?} is not a base URL (a scheme, a host and optionally a port and a path)"
            ));
        }
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }
}

impl<'de> Deserialize<'de> for Endpoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// `[[exporter]] type = "otlp"`: the plugin's keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The collector's base URL. HTTP appends `/v1/traces`, `/v1/metrics`, `/v1/logs`; gRPC the
    /// service paths. Default: `OTEL_EXPORTER_OTLP_ENDPOINT`, else `http://localhost:4318`
    /// (`:4317` for gRPC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<Endpoint>,
    /// `http/protobuf` or `grpc`. Default: `OTEL_EXPORTER_OTLP_PROTOCOL`, else `http/protobuf`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    /// Header fields sent with every push, such as `authorization`: secrets, each also readable
    /// from a file (`<name>_file`). Default: `OTEL_EXPORTER_OTLP_HEADERS`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, Secret>,
    /// `none` (default) or `gzip`.
    #[serde(default)]
    pub compression: Compression,
    /// What it ships: any of `traces`, `metrics`, `logs` (default all three).
    #[serde(default = "all_signals")]
    pub signals: Vec<SignalName>,
    /// Log lines at this level or more severe (default `info`); `[log] level` filters first, and
    /// the exporter's `access` (a key the core reads) chooses which access lines go.
    #[serde(default = "info")]
    pub log_level: LevelName,
    /// The share of traces kept, from 0.0 to 1.0 (default 1.0).
    #[serde(default = "one")]
    pub sample_ratio: Ratio,
    /// Whether a trace the client started follows its `traceparent`'s sampled flag instead of
    /// `sample_ratio` (default true).
    #[serde(default = "yes")]
    pub parent_based: bool,
    /// How often the metrics are collected and pushed (default `60s`).
    #[serde(default = "minute")]
    pub metrics_interval: HumanDuration,
    /// Resource attributes, such as `"service.instance.id"` or `"deployment.environment.name"`,
    /// over the defaults (`service.name` `cachedaddy`, `service.version`, `host.name`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resource: BTreeMap<String, String>,
}

fn all_signals() -> Vec<SignalName> {
    vec![SignalName::Traces, SignalName::Metrics, SignalName::Logs]
}
const fn info() -> LevelName {
    LevelName::Info
}
const fn one() -> Ratio {
    Ratio(1.0)
}
const fn yes() -> bool {
    true
}
const fn minute() -> HumanDuration {
    HumanDuration(Duration::from_secs(60))
}

/// The gRPC service paths, by signal.
const GRPC_TRACES: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";
const GRPC_METRICS: &str = "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export";
const GRPC_LOGS: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";

/// The OTLP exporter.
#[derive(Debug)]
pub struct Otlp {
    endpoint: String,
    protocol: Protocol,
    headers: Vec<(String, Secret)>,
    compression: Compression,
    takes: Takes,
    resource: Vec<(String, String)>,
}

/// Splits `k=v,k=v` (the `OTEL_*` list format), percent-decoding each side.
fn pairs(text: &str) -> Vec<(String, String)> {
    text.split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = decode(key.trim());
            (!key.is_empty()).then(|| (key, decode(value.trim())))
        })
        .collect()
}

/// Percent-decodes `text`, leaving a malformed escape as it is.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The host's name, if it can be read.
fn host_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

impl Otlp {
    /// The exporter for `config`, reading the `OTEL_*` variables through `env`.
    ///
    /// # Errors
    ///
    /// If `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_PROTOCOL` is used and invalid.
    pub fn new(config: Config, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let protocol = match config.protocol {
            Some(protocol) => protocol,
            None => match env("OTEL_EXPORTER_OTLP_PROTOCOL").as_deref() {
                None | Some("" | "http/protobuf") => Protocol::HttpProtobuf,
                Some("grpc") => Protocol::Grpc,
                Some(other) => {
                    return Err(Error::Invalid(format!(
                        "OTEL_EXPORTER_OTLP_PROTOCOL={other:?}: this exporter speaks http/protobuf or grpc"
                    )));
                }
            },
        };
        let endpoint = match config.endpoint {
            Some(endpoint) => endpoint.0,
            None => match env("OTEL_EXPORTER_OTLP_ENDPOINT").filter(|v| !v.is_empty()) {
                Some(text) => {
                    Endpoint::parse(&text)
                        .map_err(|message| {
                            Error::Invalid(format!("OTEL_EXPORTER_OTLP_ENDPOINT: {message}"))
                        })?
                        .0
                }
                None => match protocol {
                    Protocol::HttpProtobuf => "http://localhost:4318".to_owned(),
                    Protocol::Grpc => "http://localhost:4317".to_owned(),
                },
            },
        };
        let headers = if config.headers.is_empty() {
            env("OTEL_EXPORTER_OTLP_HEADERS").map_or_default(|text| {
                pairs(&text)
                    .into_iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), Secret::new(v)))
                    .collect()
            })
        } else {
            config
                .headers
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect()
        };
        let mut resource: BTreeMap<String, String> = BTreeMap::new();
        resource.insert("service.name".to_owned(), "cachedaddy".to_owned());
        resource.insert(
            "service.version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        if let Some(host) = host_name() {
            resource.insert("host.name".to_owned(), host);
        }
        if let Some(text) = env("OTEL_RESOURCE_ATTRIBUTES") {
            resource.extend(pairs(&text));
        }
        if let Some(name) = env("OTEL_SERVICE_NAME").filter(|v| !v.is_empty()) {
            resource.insert("service.name".to_owned(), name);
        }
        resource.extend(config.resource);
        let has = |signal| config.signals.contains(&signal);
        let takes = Takes {
            logs: has(SignalName::Logs).then(|| config.log_level.into()),
            spans: has(SignalName::Traces).then_some(Sampler {
                ratio: config.sample_ratio.0,
                parent_based: config.parent_based,
            }),
            metrics: has(SignalName::Metrics).then_some(config.metrics_interval.0),
        };
        Ok(Self {
            endpoint,
            protocol,
            headers,
            compression: config.compression,
            takes,
            resource: resource.into_iter().collect(),
        })
    }

    fn push(&self, path_http: &str, path_grpc: &str, message: &[u8]) -> Result<Push> {
        let gzip = self.compression == Compression::Gzip;
        let payload = if gzip {
            let mut coder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            coder.write_all(message)?;
            coder.finish()?
        } else {
            message.to_vec()
        };
        let mut headers = Headers::new();
        for (name, value) in &self.headers {
            headers.append(name, value.expose());
        }
        let (path, body, http2) = match self.protocol {
            Protocol::HttpProtobuf => {
                headers.append("content-type", "application/x-protobuf");
                if gzip {
                    headers.append("content-encoding", "gzip");
                }
                (path_http, payload, false)
            }
            Protocol::Grpc => {
                headers.append("content-type", "application/grpc");
                headers.append("te", "trailers");
                if gzip {
                    headers.append("grpc-encoding", "gzip");
                }
                // The length-prefixed message: a compressed flag, then four bytes of length.
                let length = u32::try_from(payload.len()).map_err(|_| {
                    Error::Invalid("a batch is larger than gRPC's 4 GiB message limit".to_owned())
                })?;
                let mut framed = Vec::with_capacity(payload.len() + 5);
                framed.push(u8::from(gzip));
                framed.extend_from_slice(&length.to_be_bytes());
                framed.extend_from_slice(&payload);
                (path_grpc, framed, true)
            }
        };
        Ok(Push {
            url: format!("{}{path}", self.endpoint),
            headers,
            body: Bytes::from(body),
            http2,
        })
    }
}

impl Exporter for Otlp {
    fn takes(&self) -> Takes {
        self.takes
    }

    fn encode(&self, batch: &Batch) -> Result<Vec<Push>> {
        let resource = encode::resource(&self.resource);
        let push = match batch {
            Batch::Spans(spans) => {
                self.push("/v1/traces", GRPC_TRACES, &encode::spans(resource, spans))?
            }
            Batch::Logs(logs) => self.push("/v1/logs", GRPC_LOGS, &encode::logs(resource, logs))?,
            Batch::Metrics(metrics) => self.push(
                "/v1/metrics",
                GRPC_METRICS,
                &encode::metrics(resource, metrics),
            )?,
        };
        Ok(vec![push])
    }

    fn accepted(&self, answer: &Answer) -> std::result::Result<(), String> {
        let message = || String::from_utf8_lossy(&answer.body).trim().to_owned();
        match self.protocol {
            Protocol::HttpProtobuf if (200..300).contains(&answer.status) => Ok(()),
            Protocol::HttpProtobuf => Err(format!("answered {}: {}", answer.status, message())),
            Protocol::Grpc => {
                if answer.status != 200 {
                    return Err(format!("answered {}: {}", answer.status, message()));
                }
                // In the trailers, or in the head of a trailers-only answer.
                let field = |name| {
                    answer
                        .trailers
                        .get(name)
                        .or_else(|| answer.headers.get(name))
                };
                match field("grpc-status") {
                    Some("0") => Ok(()),
                    Some(code) => Err(format!(
                        "gRPC status {code}: {}",
                        field("grpc-message").map_or_default(decode)
                    )),
                    None => Err("no gRPC status in the answer".to_owned()),
                }
            }
        }
    }

    /// Over HTTP a 429 or 5xx; over gRPC the codes OTLP lists as retryable (`CANCELLED`,
    /// `DEADLINE_EXCEEDED`, `ABORTED`, `OUT_OF_RANGE`, `UNAVAILABLE`, `DATA_LOSS`), or an HTTP
    /// status gRPC maps to `UNAVAILABLE` (429, 502, 503, 504). `RESOURCE_EXHAUSTED` is retryable
    /// only with retry information, which is not read, so it is not retried.
    fn retryable(&self, answer: &Answer) -> bool {
        match self.protocol {
            Protocol::HttpProtobuf => answer.status == 429 || (500..600).contains(&answer.status),
            Protocol::Grpc if answer.status != 200 => matches!(answer.status, 429 | 502..=504),
            Protocol::Grpc => matches!(
                answer
                    .trailers
                    .get("grpc-status")
                    .or_else(|| answer.headers.get("grpc-status")),
                Some("1" | "4" | "10" | "11" | "14" | "15")
            ),
        }
    }
}

#[cfg(test)]
mod tests;
