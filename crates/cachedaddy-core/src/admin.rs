//! The admin listener's endpoints: `/livez`, `/readyz`, `/startupz` (R40), `/metrics` and the
//! stats API, `/stats` and `/stats/top` (R38; see `crate::stats`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cachedaddy_api::{BlobStore, BoxFuture};
use http::{HeaderValue, Method, StatusCode, header};
use hyper::body::Incoming;

use crate::body::Body;
use crate::handler::Response;
use crate::listener::{Conn, Service};
use crate::net::allowed;

/// How long `/readyz` waits for the blob store's probe before it answers 503.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The process's health, as the probes report it.
#[derive(Debug, Default)]
pub struct Health {
    started: AtomicBool,
    draining: AtomicBool,
    blob: OnceLock<Arc<dyn BlobStore>>,
}

impl Health {
    /// Startup is done: every listener is bound and serving.
    pub fn set_started(&self) {
        self.started.store(true, Ordering::Release);
    }

    /// Shutdown has begun: readiness drops so load balancers stop sending.
    pub fn set_draining(&self) {
        self.draining.store(true, Ordering::Release);
    }

    /// Whether startup is done.
    #[must_use]
    pub fn started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Whether the process should get traffic as far as its own state goes: started and not
    /// draining. `/readyz` also asks the blob store ([`Health::check`]).
    #[must_use]
    pub fn ready(&self) -> bool {
        self.started() && !self.draining.load(Ordering::Acquire)
    }

    /// Makes readiness also require `blob` to answer its probe. Set once; a later call is
    /// ignored.
    pub fn probe_blob(&self, blob: Arc<dyn BlobStore>) {
        let _ = self.blob.set(blob);
    }

    /// What `/readyz` answers: [`Health::ready`], and the blob store's probe succeeding within
    /// [`PROBE_TIMEOUT`]. A failed probe is logged with its cause.
    pub async fn check(&self) -> bool {
        if !self.ready() {
            return false;
        }
        let Some(blob) = self.blob.get() else {
            return true;
        };
        match tokio::time::timeout(PROBE_TIMEOUT, blob.probe()).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(%error, "not ready: the blob store's probe failed");
                false
            }
            Err(_) => {
                tracing::warn!(timeout = ?PROBE_TIMEOUT, "not ready: the blob store's probe timed out");
                false
            }
        }
    }
}

/// Serves the admin endpoints.
#[derive(Debug)]
pub(crate) struct Admin {
    pub(crate) health: Arc<Health>,
    pub(crate) metrics: Arc<crate::metrics::Metrics>,
}

fn text(status: StatusCode, body: impl Into<bytes::Bytes>, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::full(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    text(status, body, "text/plain; charset=utf-8")
}

fn probe(ok: bool) -> Response {
    if ok {
        plain(StatusCode::OK, "ok\n")
    } else {
        plain(StatusCode::SERVICE_UNAVAILABLE, "not ready\n")
    }
}

impl Service for Admin {
    fn call(&self, conn: &Conn, request: http::Request<Incoming>) -> BoxFuture<'static, Response> {
        let response = if !allowed(&conn.settings.allow, conn.peer.ip()) {
            plain(StatusCode::FORBIDDEN, "forbidden\n")
        } else if request.method() != Method::GET && request.method() != Method::HEAD {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            response
        } else {
            match request.uri().path() {
                "/livez" => probe(true),
                "/readyz" => {
                    let health = Arc::clone(&self.health);
                    return Box::pin(async move { probe(health.check().await) });
                }
                "/startupz" => probe(self.health.started()),
                "/metrics" => match self.metrics.render() {
                    Ok(body) => text(
                        StatusCode::OK,
                        body,
                        "text/plain; version=0.0.4; charset=utf-8",
                    ),
                    Err(error) => {
                        tracing::error!(%error, "cannot render /metrics");
                        plain(StatusCode::INTERNAL_SERVER_ERROR, "cannot render metrics\n")
                    }
                },
                path @ ("/stats" | "/stats/top") => {
                    let stats = self.metrics.stats();
                    let query = request.uri().query().map(str::to_owned);
                    let top = path == "/stats/top";
                    return Box::pin(
                        async move { stats_answer(stats, top, query.as_deref()).await },
                    );
                }
                _ => plain(
                    StatusCode::NOT_FOUND,
                    "not found: the admin listener serves /livez, /readyz, /startupz, /metrics, \
                     /stats and /stats/top\n",
                ),
            }
        };
        Box::pin(async move { response })
    }
}

/// The parameters `/stats` takes; with `period` it is a series.
const SERIES_PARAMS: [&str; 6] = ["period", "from", "to", "cache", "group", "client"];

/// The parameters `/stats/top` takes.
const TOP_PARAMS: [&str; 5] = ["by", "window", "sort", "limit", "cache"];

fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    let mut body = serde_json::to_vec_pretty(value).unwrap_or_default();
    body.push(b'\n');
    let mut response = text(status, body, "application/json");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn json_error(status: StatusCode, message: &str) -> Response {
    json(status, &serde_json::json!({ "error": message }))
}

/// `/stats` (the summary, or with `period` a series) or `/stats/top`.
async fn stats_answer(
    stats: Option<Arc<crate::Stats>>,
    top: bool,
    query: Option<&str>,
) -> Response {
    let Some(stats) = stats else {
        return json_error(StatusCode::NOT_FOUND, "the stats history is not running");
    };
    let Some(params) = crate::stats::Params::parse(query) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "the query string has a broken escape",
        );
    };
    let known: &[&str] = if top { &TOP_PARAMS } else { &SERIES_PARAMS };
    let unknown = params.unknown(known);
    if let Some(name) = unknown.first() {
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "unknown parameter {name:?}; this endpoint takes {}",
                known.join(", ")
            ),
        );
    }
    let answer = if top {
        stats.top(&params).await
    } else if params.get("period").is_some() {
        stats.series(&params).await
    } else if let Some(name) = params.unknown(&[]).first() {
        // A summary takes nothing; a series needs `period`.
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!("{name} needs period=hour or period=day"),
        );
    } else {
        stats.summary().await
    };
    match answer {
        Ok(value) => json(StatusCode::OK, &value),
        Err(cachedaddy_api::Error::Invalid(message)) => {
            json_error(StatusCode::BAD_REQUEST, &message)
        }
        Err(error) => {
            tracing::error!(%error, "cannot answer the stats API");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the metadata store failed; see the log",
            )
        }
    }
}
