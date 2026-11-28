//! The admin listener's endpoints: `/livez`, `/readyz`, `/startupz` (R40) and `/metrics`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cachedaddy_api::BoxFuture;
use http::{HeaderValue, Method, StatusCode, header};
use hyper::body::Incoming;

use crate::body::Body;
use crate::handler::Response;
use crate::listener::{Conn, Service};
use crate::net::allowed;

/// The process's health, as the probes report it.
#[derive(Debug, Default)]
pub struct Health {
    started: AtomicBool,
    draining: AtomicBool,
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

    /// Whether the process should get traffic: started and not draining. The storage backends'
    /// own checks join here once their traits have a probe.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.started() && !self.draining.load(Ordering::Acquire)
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
            let probe = |ok: bool| {
                if ok {
                    plain(StatusCode::OK, "ok\n")
                } else {
                    plain(StatusCode::SERVICE_UNAVAILABLE, "not ready\n")
                }
            };
            match request.uri().path() {
                "/livez" => probe(true),
                "/readyz" => probe(self.health.ready()),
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
