//! The Loki exporter: log lines pushed to Grafana Loki's `/loki/api/v1/push`, as JSON.
//!
//! It only encodes; the core queues, batches and sends (see [`cachedaddy_api::Exporter`]).
//!
//! **Labels stay few.** Every label set is a Loki stream, so a label with many values (a path,
//! a client address, a trace id) multiplies streams and slows Loki down. A stream here is
//! `service_name`, `level` and the static `labels` of the configuration, nothing per request.
//! What varies per line goes in the line or in structured metadata: the line is a JSON object
//! (`message`, `target` and the fields, so `LogQL`'s `| json` reads it), and each line's
//! `trace_id` and `span_id` are structured metadata (Loki 3), which Grafana links to the trace.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use cachedaddy_api::{
    Batch, BoxFuture, Exporter, Headers, Level, LogRecord, Push, Result, Secret, Takes, Value,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, json};

/// The exporter's factory, as `type = "loki"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn Exporter;
    type Config = Config;
    const TYPE: &'static str = "loki";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Exporter>>> {
        Box::pin(async move { Ok(Arc::new(Loki::new(config)) as Arc<dyn Exporter>) })
    }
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

/// Loki's base URL: `http` or `https`, a host, optionally a port and a path prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaseUrl(pub String);

impl<'de> Deserialize<'de> for BaseUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let rest = text
            .strip_prefix("http://")
            .or_else(|| text.strip_prefix("https://"))
            .ok_or_else(|| {
                serde::de::Error::custom(format!("{text:?} is not an http or https URL"))
            })?;
        if rest.is_empty() || rest.starts_with('/') || text.contains(['?', '#', ' ']) {
            return Err(serde::de::Error::custom(format!(
                "{text:?} is not a base URL (a scheme, a host and optionally a port and a path)"
            )));
        }
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }
}

/// Static stream labels, checked against Loki's label name rules.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Labels(pub BTreeMap<String, String>);

impl<'de> Deserialize<'de> for Labels {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let labels = BTreeMap::<String, String>::deserialize(deserializer)?;
        for name in labels.keys() {
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(serde::de::Error::custom(format!(
                    "{name:?} is not a label name: letters, digits and `_`, not starting with a digit"
                )));
            }
            if name == "level" || name.starts_with("__") {
                return Err(serde::de::Error::custom(format!(
                    "{name:?} is reserved: the exporter sets `level`, and Loki keeps `__` names"
                )));
            }
        }
        Ok(Self(labels))
    }
}

/// `[[exporter]] type = "loki"`: the plugin's keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Loki's base URL, such as `http://loki:3100`; `/loki/api/v1/push` is appended.
    pub url: BaseUrl,
    /// The tenant, sent as `X-Scope-OrgID`, for a multi-tenant Loki.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    /// Header fields sent with every push, such as `authorization` (Grafana Cloud's basic
    /// auth): secrets, each also readable from a file (`<name>_file`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, Secret>,
    /// Stream labels besides `service_name` (`cachedaddy` unless given here) and `level`: a few
    /// values that never change per line, such as `env` or `instance`.
    #[serde(default, skip_serializing_if = "is_empty")]
    pub labels: Labels,
    /// Lines at this level or more severe (default `info`); `[log] level` filters first, and the
    /// exporter's `access` (a key the core reads) chooses which access lines go.
    #[serde(default = "info")]
    pub level: LevelName,
    /// `none` (default) or `gzip`.
    #[serde(default)]
    pub compression: Compression,
}

fn is_empty(labels: &Labels) -> bool {
    labels.0.is_empty()
}

const fn info() -> LevelName {
    LevelName::Info
}

/// The Loki exporter.
#[derive(Debug)]
pub struct Loki {
    url: String,
    headers: Vec<(String, String)>,
    secrets: Vec<(String, Secret)>,
    labels: BTreeMap<String, String>,
    level: Level,
    gzip: bool,
}

impl Loki {
    /// The exporter for `config`.
    #[must_use]
    pub fn new(config: Config) -> Self {
        let mut labels = BTreeMap::from([("service_name".to_owned(), "cachedaddy".to_owned())]);
        labels.extend(config.labels.0);
        let mut headers = Vec::new();
        if let Some(tenant) = config.tenant {
            headers.push(("x-scope-orgid".to_owned(), tenant));
        }
        Self {
            url: format!("{}/loki/api/v1/push", config.url.0),
            headers,
            secrets: config
                .headers
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect(),
            labels,
            level: config.level.into(),
            gzip: config.compression == Compression::Gzip,
        }
    }

    /// One line: the message, the target and the fields as a JSON object.
    fn line(record: &LogRecord) -> String {
        let mut object = Map::new();
        object.insert("message".to_owned(), json!(record.message));
        object.insert("target".to_owned(), json!(record.target));
        for (key, value) in &record.fields {
            let value = match value {
                Value::Str(text) => json!(text),
                Value::Bool(value) => json!(value),
                Value::I64(value) => json!(value),
                Value::F64(value) => json!(value),
            };
            // A field never hides the message or the target.
            object.entry(key.clone()).or_insert(value);
        }
        serde_json::Value::Object(object).to_string()
    }

    fn body(&self, records: &[LogRecord]) -> serde_json::Value {
        let mut streams: Vec<(Level, Vec<serde_json::Value>)> = Vec::new();
        for record in records {
            let nanos = record
                .time
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos());
            let mut metadata = Map::new();
            if let Some(trace) = record.trace_id {
                metadata.insert("trace_id".to_owned(), json!(trace.to_string()));
            }
            if let Some(span) = record.span_id {
                metadata.insert("span_id".to_owned(), json!(span.to_string()));
            }
            let value = if metadata.is_empty() {
                json!([nanos.to_string(), Self::line(record)])
            } else {
                json!([nanos.to_string(), Self::line(record), metadata])
            };
            match streams.iter_mut().find(|(level, _)| *level == record.level) {
                Some((_, values)) => values.push(value),
                None => streams.push((record.level, vec![value])),
            }
        }
        let streams: Vec<_> = streams
            .into_iter()
            .map(|(level, values)| {
                let mut labels = Map::new();
                for (name, value) in &self.labels {
                    labels.insert(name.clone(), json!(value));
                }
                labels.insert("level".to_owned(), json!(level.as_str()));
                json!({ "stream": labels, "values": values })
            })
            .collect();
        json!({ "streams": streams })
    }
}

impl Exporter for Loki {
    fn takes(&self) -> Takes {
        Takes {
            logs: Some(self.level),
            spans: None,
            metrics: None,
        }
    }

    fn encode(&self, batch: &Batch) -> Result<Vec<Push>> {
        let Batch::Logs(records) = batch else {
            return Ok(Vec::new());
        };
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let json = serde_json::to_vec(&self.body(records))
            .map_err(|error| cachedaddy_api::Error::Other(Box::new(error)))?;
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        let body = if self.gzip {
            headers.append("content-encoding", "gzip");
            let mut coder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            coder.write_all(&json)?;
            coder.finish()?
        } else {
            json
        };
        for (name, value) in &self.headers {
            headers.append(name, value.as_str());
        }
        for (name, value) in &self.secrets {
            headers.append(name, value.expose());
        }
        Ok(vec![Push {
            url: self.url.clone(),
            headers,
            body: Bytes::from(body),
            http2: false,
        }])
    }
}

#[cfg(test)]
mod tests;
