//! A fake of Cloudflare's API (v4), in process, for the tests (and other crates' tests, with the
//! feature `testing`): one zone, the only one its token can see, its TXT records, and the calls
//! the provider makes, answered with Cloudflare's envelope and error codes. A hook
//! ([`FakeCloudflare::on_change`]) hands every change to a test, so a fake DNS server can serve
//! the records.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use cachedaddy_conformance::serve::FakePort;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

/// The token the fake takes.
pub const TOKEN: &str = "test-token";

/// The zone's id.
pub const ZONE_ID: &str = "0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone)]
struct Record {
    id: String,
    name: String,
    content: String,
}

/// What [`FakeCloudflare::on_change`] calls.
type Hook = Arc<dyn Fn(&str, Vec<String>) + Send + Sync>;

#[derive(Default)]
struct State {
    records: Vec<Record>,
    next: u64,
    /// Calls by method, path and query, for tests that check what was asked.
    calls: Vec<String>,
    hook: Option<Hook>,
}

impl State {
    /// Hands the values now at `name` to the hook.
    fn changed(&self, name: &str) {
        if let Some(hook) = &self.hook {
            hook(
                name,
                self.records
                    .iter()
                    .filter(|r| r.name == name)
                    .map(|r| r.content.trim_matches('"').to_owned())
                    .collect(),
            );
        }
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("records", &self.records)
            .field("calls", &self.calls)
            .finish_non_exhaustive()
    }
}

/// A running fake.
#[derive(Debug)]
pub struct FakeCloudflare {
    /// Its base URL, as `endpoint`.
    pub endpoint: String,
    zone: String,
    state: Arc<Mutex<State>>,
    port: FakePort,
}

fn answer(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn ok(result: &Value) -> Response<Full<Bytes>> {
    answer(
        StatusCode::OK,
        &json!({"success": true, "errors": [], "messages": [], "result": result}),
    )
}

fn error(status: StatusCode, code: u64, message: &str) -> Response<Full<Bytes>> {
    answer(
        status,
        &json!({"success": false, "errors": [{"code": code, "message": message}], "messages": [], "result": null}),
    )
}

fn query(uri: &http::Uri) -> HashMap<String, String> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

impl FakeCloudflare {
    /// Starts a fake holding `zone` (no trailing dot).
    ///
    /// # Panics
    ///
    /// If it cannot bind.
    #[must_use]
    pub fn start(zone: &str) -> Self {
        let (port, listener) = FakePort::bind();
        let state = Arc::new(Mutex::new(State::default()));
        let fake = Self {
            endpoint: format!("http://{}/client/v4", port.address()),
            zone: zone.to_owned(),
            state: Arc::clone(&state),
            port,
        };
        let zone = zone.to_owned();
        let connections = fake.port.tasks();
        fake.port.tasks().spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    continue;
                };
                let (state, zone) = (Arc::clone(&state), zone.clone());
                let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                    let (state, zone) = (Arc::clone(&state), zone.clone());
                    async move { Ok::<_, Infallible>(handle(&state, &zone, request).await) }
                });
                connections.spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        fake
    }

    /// Calls `hook` with a name (without its dot) and the TXT values there (unquoted) after
    /// every change at that name.
    pub fn on_change(&self, hook: impl Fn(&str, Vec<String>) + Send + Sync + 'static) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .hook = Some(Arc::new(hook));
    }

    /// The TXT values at `name` (with or without its dot), unquoted.
    #[must_use]
    pub fn values(&self, name: &str) -> Vec<String> {
        let name = name.trim_end_matches('.');
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .records
            .iter()
            .filter(|r| r.name == name)
            .map(|r| r.content.trim_matches('"').to_owned())
            .collect()
    }

    /// The records' content at `name` as sent, quotes and all.
    #[must_use]
    pub fn contents(&self, name: &str) -> Vec<String> {
        let name = name.trim_end_matches('.');
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .records
            .iter()
            .filter(|r| r.name == name)
            .map(|r| r.content.clone())
            .collect()
    }

    /// The calls made so far, as `METHOD /path` or `METHOD /path?query`.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .clone()
    }

    /// Stops answering, and returns once it has: the listener and every open connection are
    /// closed, and its port refuses connections.
    pub async fn go_away(&self) {
        self.port.go_away().await;
    }

    /// The zone it holds.
    #[must_use]
    pub fn zone(&self) -> &str {
        &self.zone
    }
}

async fn handle(
    state: &Mutex<State>,
    zone: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
    let path = parts.uri.path().to_owned();
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .push(format!("{} {}", parts.method, parts.uri));
    let token = parts
        .headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if token != format!("Bearer {TOKEN}") {
        return error(StatusCode::FORBIDDEN, 10000, "Authentication error");
    }
    let records = format!("/client/v4/zones/{ZONE_ID}/dns_records");
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    match (parts.method, path.as_str()) {
        (Method::GET, "/client/v4/zones") => {
            let wanted = query(&parts.uri).get("name").cloned().unwrap_or_default();
            if wanted == zone {
                ok(&json!([{"id": ZONE_ID, "name": zone}]))
            } else {
                ok(&json!([]))
            }
        }
        (Method::POST, p) if p == records => {
            let Ok(record) = serde_json::from_slice::<Value>(&body) else {
                return error(StatusCode::BAD_REQUEST, 9207, "Request body is invalid");
            };
            let (Some(name), Some(content)) = (record["name"].as_str(), record["content"].as_str())
            else {
                return error(StatusCode::BAD_REQUEST, 9000, "DNS name is invalid");
            };
            if record["type"] != "TXT" || !(name == zone || name.ends_with(&format!(".{zone}"))) {
                return error(StatusCode::BAD_REQUEST, 9000, "DNS name is invalid");
            }
            if state
                .records
                .iter()
                .any(|r| r.name == name && r.content == content)
            {
                return error(
                    StatusCode::BAD_REQUEST,
                    81058,
                    "An identical record already exists.",
                );
            }
            state.next += 1;
            let id = format!("{:032x}", state.next);
            state.records.push(Record {
                id: id.clone(),
                name: name.to_owned(),
                content: content.to_owned(),
            });
            state.changed(name);
            ok(&json!({"id": id, "type": "TXT", "name": name, "content": content}))
        }
        (Method::GET, p) if p == records => {
            let wanted = query(&parts.uri).get("name").cloned().unwrap_or_default();
            let listed: Vec<Value> = state
                .records
                .iter()
                .filter(|r| r.name == wanted)
                .map(|r| json!({"id": r.id, "type": "TXT", "name": r.name, "content": r.content}))
                .collect();
            ok(&Value::Array(listed))
        }
        (Method::DELETE, p) if p.starts_with(&format!("{records}/")) => {
            let id = &p[records.len() + 1..];
            let Some(gone) = state.records.iter().position(|r| r.id == id) else {
                return error(StatusCode::NOT_FOUND, 81044, "Record does not exist.");
            };
            let gone = state.records.remove(gone);
            state.changed(&gone.name);
            ok(&json!({"id": id}))
        }
        _ => error(StatusCode::NOT_FOUND, 7003, "Could not route to the path"),
    }
}
