//! The Sentry exporter: error log lines and panics as Sentry events, one envelope each, to any
//! Sentry-compatible server (sentry.io, self-hosted Sentry, `GlitchTip`, `Bugsink`).
//!
//! It only encodes; the core queues, batches and sends (see [`cachedaddy_api::Exporter`]). A
//! panic reaches it as the error line the core logs for it (target `cachedaddy::panic`, with
//! `location` and `backtrace` fields), and becomes an unhandled exception with its stack.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use cachedaddy_api::{
    Answer, Batch, BoxFuture, Error, Exporter, Headers, Level, LogRecord, Push, Result, Secret,
    Takes, Value,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, json};

/// The target of the line the core logs for a panic.
pub const PANIC: &str = "cachedaddy::panic";

/// Fields that become tags (indexed, searchable in Sentry) rather than extra data: few values
/// each.
const TAGS: [&str; 3] = ["cache", "ecosystem", "stage"];

/// The exporter's factory, as `type = "sentry"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn Exporter;
    type Config = Config;
    const TYPE: &'static str = "sentry";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Exporter>>> {
        Box::pin(async move { Ok(Arc::new(Sentry::new(config)?) as Arc<dyn Exporter>) })
    }
}

/// The levels it may take: errors alone, or warnings too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LevelName {
    /// `error`.
    Error,
    /// `warn`.
    Warn,
}

/// A share of events from 0.0 to 1.0.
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

/// `[[exporter]] type = "sentry"`: the plugin's keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The project's DSN, `https://<key>@<host>/<project>`: a secret (also `dsn_file`).
    pub dsn: Secret,
    /// The environment events are filed under, such as `production`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The release (default `cachedaddy@<version>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// The server name (default the host's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// `error` (default) or `warn`: the least severe lines sent.
    #[serde(default = "error")]
    pub level: LevelName,
    /// The share of events sent, from 0.0 to 1.0 (default 1.0); panics are always sent.
    #[serde(default = "one")]
    pub sample_rate: Ratio,
}

const fn error() -> LevelName {
    LevelName::Error
}
const fn one() -> Ratio {
    Ratio(1.0)
}

/// A parsed DSN.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dsn {
    /// Where envelopes go: `<scheme>://<host>[:port][/prefix]/api/<project>/envelope/`.
    envelope: String,
    public_key: String,
    secret_key: Option<String>,
}

impl Dsn {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        let invalid = |why: &str| format!("not a Sentry DSN ({why})");
        let (scheme, rest) = text
            .split_once("://")
            .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
            .ok_or_else(|| invalid("expected http:// or https://"))?;
        let (credentials, rest) = rest
            .split_once('@')
            .ok_or_else(|| invalid("no key before @"))?;
        let (public_key, secret_key) = match credentials.split_once(':') {
            Some((public, secret)) => (public, Some(secret.to_owned())),
            None => (credentials, None),
        };
        if public_key.is_empty() {
            return Err(invalid("an empty key"));
        }
        let rest = rest.trim_end_matches('/');
        let (host_and_prefix, project) = rest
            .rsplit_once('/')
            .ok_or_else(|| invalid("no project id after the host"))?;
        if host_and_prefix.is_empty()
            || project.is_empty()
            || !project.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid("the project id must be a number after the host"));
        }
        Ok(Self {
            envelope: format!("{scheme}://{host_and_prefix}/api/{project}/envelope/"),
            public_key: public_key.to_owned(),
            secret_key,
        })
    }
}

/// The Sentry exporter.
#[derive(Debug)]
pub struct Sentry {
    dsn: Dsn,
    level: Level,
    sample_rate: f64,
    environment: Option<String>,
    release: String,
    server_name: Option<String>,
}

/// The host's name, if it can be read.
fn host_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// A fresh random 64-bit number.
fn random() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    RandomState::new().hash_one(SEQUENCE.fetch_add(1, Ordering::Relaxed))
}

fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Str(text) => json!(text),
        Value::Bool(value) => json!(value),
        Value::I64(value) => json!(value),
        Value::F64(value) => json!(value),
    }
}

/// The frames of a `std::backtrace::Backtrace` as printed, oldest first, as Sentry wants them:
/// `  N: function` lines, each optionally followed by `at file:line:column`.
fn frames(backtrace: &str) -> Vec<serde_json::Value> {
    let mut frames: Vec<Map<String, serde_json::Value>> = Vec::new();
    for line in backtrace.lines() {
        let line = line.trim();
        if let Some(location) = line.strip_prefix("at ") {
            if let Some(frame) = frames.last_mut() {
                let mut parts = location.rsplitn(3, ':');
                let (column, number, file) = (parts.next(), parts.next(), parts.next());
                if let (Some(file), Some(number)) =
                    (file, number.and_then(|n| n.parse::<u64>().ok()))
                {
                    frame.insert("filename".to_owned(), json!(file));
                    frame.insert("lineno".to_owned(), json!(number));
                    if let Some(column) = column.and_then(|c| c.parse::<u64>().ok()) {
                        frame.insert("colno".to_owned(), json!(column));
                    }
                } else {
                    frame.insert("filename".to_owned(), json!(location));
                }
            }
        } else if let Some((index, function)) = line.split_once(": ")
            && index.bytes().all(|b| b.is_ascii_digit())
            && !index.is_empty()
        {
            let mut frame = Map::new();
            frame.insert("function".to_owned(), json!(function));
            frame.insert(
                "in_app".to_owned(),
                json!(function.starts_with("cachedaddy")),
            );
            frames.push(frame);
        }
    }
    frames
        .into_iter()
        .rev()
        .map(serde_json::Value::Object)
        .collect()
}

impl Sentry {
    /// The exporter for `config`.
    ///
    /// # Errors
    ///
    /// If the DSN does not parse (without echoing it: it holds the key).
    pub fn new(config: Config) -> Result<Self> {
        let dsn = Dsn::parse(config.dsn.expose())
            .map_err(|message| Error::Invalid(format!("dsn: {message}")))?;
        Ok(Self {
            dsn,
            level: match config.level {
                LevelName::Error => Level::Error,
                LevelName::Warn => Level::Warn,
            },
            sample_rate: config.sample_rate.0,
            environment: config.environment,
            release: config
                .release
                .unwrap_or_else(|| concat!("cachedaddy@", env!("CARGO_PKG_VERSION")).to_owned()),
            server_name: config.server_name.or_else(host_name),
        })
    }

    /// Whether a line is sent: a panic always, any other by `sample_rate`.
    fn sampled(&self, record: &LogRecord) -> bool {
        if record.target == PANIC || self.sample_rate >= 1.0 {
            return true;
        }
        #[expect(clippy::cast_precision_loss, reason = "a ratio needs no more")]
        let draw = (random() >> 11) as f64 / (1u64 << 53) as f64;
        draw < self.sample_rate
    }

    /// The event for one line.
    fn event(&self, record: &LogRecord, event_id: &str) -> serde_json::Value {
        let timestamp = record
            .time
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64());
        let mut tags = Map::new();
        let mut extra = Map::new();
        let field = |key: &str| {
            record
                .fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.to_string())
        };
        let location = field("location");
        let backtrace = field("backtrace");
        for (key, value) in &record.fields {
            if TAGS.contains(&key.as_str()) {
                tags.insert(key.clone(), json!(value.to_string()));
            } else if key != "backtrace" {
                extra.insert(key.clone(), json_value(value));
            }
        }
        let mut event = json!({
            "event_id": event_id,
            "timestamp": timestamp,
            "platform": "native",
            "level": if record.level == Level::Error { "error" } else { "warning" },
            "logger": record.target,
            "release": self.release,
            "tags": tags,
            "extra": extra,
        });
        let object = event.as_object_mut().expect("an object");
        if let Some(environment) = &self.environment {
            object.insert("environment".to_owned(), json!(environment));
        }
        if let Some(server) = &self.server_name {
            object.insert("server_name".to_owned(), json!(server));
        }
        if let Some(trace) = record.trace_id {
            let mut context = Map::new();
            context.insert("type".to_owned(), json!("trace"));
            context.insert("trace_id".to_owned(), json!(trace.to_string()));
            // Sentry wants a span id with every trace context.
            let span = record
                .span_id
                .map_or_else(|| format!("{:016x}", random() | 1), |id| id.to_string());
            context.insert("span_id".to_owned(), json!(span));
            object.insert("contexts".to_owned(), json!({ "trace": context }));
        }
        if record.target == PANIC {
            let mut exception = json!({
                "type": "panic",
                "value": record.message,
                "mechanism": { "type": "panic", "handled": false },
            });
            if let Some(backtrace) = backtrace {
                let frames = frames(&backtrace);
                if !frames.is_empty() {
                    exception["stacktrace"] = json!({ "frames": frames });
                }
            }
            object.insert("exception".to_owned(), json!({ "values": [exception] }));
            if let Some(location) = location {
                object.insert("culprit".to_owned(), json!(location));
            }
        } else {
            object.insert(
                "logentry".to_owned(),
                json!({ "formatted": record.message }),
            );
        }
        event
    }

    fn auth(&self) -> String {
        let mut auth = format!(
            "Sentry sentry_version=7, sentry_client=cachedaddy/{}, sentry_key={}",
            env!("CARGO_PKG_VERSION"),
            self.dsn.public_key
        );
        if let Some(secret) = &self.dsn.secret_key {
            auth.push_str(", sentry_secret=");
            auth.push_str(secret);
        }
        auth
    }
}

impl Exporter for Sentry {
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
        let mut pushes = Vec::new();
        for record in records.iter().filter(|r| r.level <= self.level) {
            if !self.sampled(record) {
                continue;
            }
            let event_id = format!("{:016x}{:016x}", random(), random());
            let event = serde_json::to_vec(&self.event(record, &event_id))
                .map_err(|error| Error::Other(Box::new(error)))?;
            let mut body = Vec::with_capacity(event.len() + 128);
            body.extend_from_slice(json!({ "event_id": event_id }).to_string().as_bytes());
            body.push(b'\n');
            body.extend_from_slice(
                json!({ "type": "event", "length": event.len() })
                    .to_string()
                    .as_bytes(),
            );
            body.push(b'\n');
            body.extend_from_slice(&event);
            body.push(b'\n');
            let mut headers = Headers::new();
            headers.append("content-type", "application/x-sentry-envelope");
            headers.append("x-sentry-auth", self.auth());
            pushes.push(Push {
                url: self.dsn.envelope.clone(),
                headers,
                body: Bytes::from(body),
                http2: false,
            });
        }
        Ok(pushes)
    }

    fn accepted(&self, answer: &Answer) -> std::result::Result<(), String> {
        match answer.status {
            200..=299 => Ok(()),
            429 => Err(format!(
                "rate limited (retry after {}s)",
                answer.headers.get("retry-after").unwrap_or("?")
            )),
            status => Err(format!(
                "answered {status}: {}",
                String::from_utf8_lossy(&answer.body).trim()
            )),
        }
    }
}

#[cfg(test)]
mod tests;
