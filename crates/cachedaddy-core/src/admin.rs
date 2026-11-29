//! The admin listener's endpoints: `/livez`, `/readyz`, `/startupz` (R40) and `/metrics`.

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
                _ => plain(
                    StatusCode::NOT_FOUND,
                    "not found: the admin listener serves /livez, /readyz, /startupz and /metrics\n",
                ),
            }
        };
        Box::pin(async move { response })
    }
}
