//! The admin listener's endpoints: `/livez`, `/readyz`, `/startupz` (R40), `/metrics`, the
//! stats API, `/stats` and `/stats/top` (R38; see `crate::stats`), and `POST /purge`, which drops
//! a cache's entries by key prefix. With `[admin] auth`, every endpoint but the probes needs a
//! credential one of those schemes allows (R43); `/purge` is refused without it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use cachedaddy_api::{AuthDecision, AuthScheme, BlobStore, BoxFuture, CacheName};
use http::{HeaderValue, Method, StatusCode, header};
use hyper::body::Incoming;
use tokio::time::Instant;

use crate::auth::{self, Failures};
use crate::body::Body;
use crate::evict::{PurgeFailed, Purger};
use crate::handler::Response;
use crate::listener::{Conn, Service};
use crate::net::allowed;
use crate::settings::AuthFailures;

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
    health: Arc<Health>,
    metrics: Arc<crate::metrics::Metrics>,
    /// The schemes `[admin] auth` names; empty leaves the endpoints to `allow` alone. A reload
    /// swaps in the rebuilt instances (rotated secrets), never other schemes: `[admin]` itself
    /// needs a restart.
    auth: RwLock<Arc<[Arc<dyn AuthScheme>]>>,
    /// The limit on refused credentials per client address.
    auth_failures: AuthFailures,
    failures: Arc<Failures>,
    /// What `/purge` drops entries with, once the evictor is built.
    purger: OnceLock<Purger>,
}

impl Admin {
    pub(crate) fn new(
        health: Arc<Health>,
        metrics: Arc<crate::metrics::Metrics>,
        auth: Vec<Arc<dyn AuthScheme>>,
        auth_failures: AuthFailures,
    ) -> Self {
        Self {
            health,
            metrics,
            auth: RwLock::new(auth.into()),
            auth_failures,
            failures: Arc::default(),
            purger: OnceLock::new(),
        }
    }

    /// Lets `/purge` drop entries with `purger`. Set once; a later call is ignored.
    pub(crate) fn set_purger(&self, purger: Purger) {
        let _ = self.purger.set(purger);
    }

    /// Replaces the auth schemes' instances (a reload's, rebuilt from the same names).
    pub(crate) fn set_auth(&self, auth: Vec<Arc<dyn AuthScheme>>) {
        *self
            .auth
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = auth.into();
    }

    fn schemes(&self) -> Arc<[Arc<dyn AuthScheme>]> {
        Arc::clone(
            &self
                .auth
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The admin listener's 401: a `Basic` challenge, which Prometheus, curl and browsers answer.
fn unauthorized(message: &'static str) -> Response {
    let mut response = plain(StatusCode::UNAUTHORIZED, message);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"cachedaddy-admin\", charset=\"UTF-8\""),
    );
    response
}

/// Checks the request's credential against `schemes` (R43), as a cache does (R42): none is
/// 401, a refused one 401 and counted against the client's address, which past `limit` gets 429
/// without its credential being checked. When allowed, the principal (`None` when there are no
/// schemes).
async fn authenticate(
    schemes: &[Arc<dyn AuthScheme>],
    (limit, failures): (AuthFailures, &Failures),
    client: std::net::IpAddr,
    authorization: Option<&HeaderValue>,
) -> std::result::Result<Option<String>, Box<Response>> {
    if schemes.is_empty() {
        return Ok(None);
    }
    let Some(value) = authorization else {
        return Err(Box::new(unauthorized(
            "unauthorized: the admin listener needs credentials\n",
        )));
    };
    if let Some(wait) = failures.retry_after(limit, client, Instant::now()) {
        let mut response = plain(
            StatusCode::TOO_MANY_REQUESTS,
            "too many refused credentials from this address\n",
        );
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        return Err(Box::new(response));
    }
    let mut unavailable = false;
    if let Some(credential) = value.to_str().ok().and_then(auth::credential) {
        for scheme in schemes {
            match scheme.authenticate(&credential).await {
                AuthDecision::Allow(principal) => {
                    tracing::debug!(principal = principal.name, "admin request allowed");
                    return Ok(Some(principal.name));
                }
                AuthDecision::Unavailable(reason) => {
                    tracing::warn!(%client, %reason, "admin credentials not checked");
                    unavailable = true;
                }
                AuthDecision::Deny => {}
            }
        }
    }
    // As on a cache: a credential no scheme could judge now (its issuer's keys out of reach) may
    // be good, so 503 rather than 401, and no refusal counted against the address.
    if unavailable {
        return Err(Box::new(plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "service unavailable: the admin listener cannot check the credentials now; try again later\n",
        )));
    }
    failures.refused(limit, client, Instant::now());
    tracing::info!(%client, "admin request refused: wrong credentials");
    Err(Box::new(unauthorized(
        "unauthorized: the admin listener refused the credentials\n",
    )))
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

fn ready(response: Response) -> BoxFuture<'static, Response> {
    Box::pin(async move { response })
}

impl Service for Admin {
    fn call(&self, conn: &Conn, request: http::Request<Incoming>) -> BoxFuture<'static, Response> {
        if !allowed(&conn.settings.allow, conn.peer.ip()) {
            return ready(plain(StatusCode::FORBIDDEN, "forbidden\n"));
        }
        // `/purge` is the one endpoint that changes anything, so the one that takes a POST.
        let purging = request.uri().path() == "/purge";
        let (method, allow) = if purging {
            (request.method() == Method::POST, "POST")
        } else {
            (
                request.method() == Method::GET || request.method() == Method::HEAD,
                "GET, HEAD",
            )
        };
        if !method {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(allow));
            return ready(response);
        }
        // The probes never need credentials: the kubelet and systemd send none.
        match request.uri().path() {
            "/livez" => return ready(probe(true)),
            "/readyz" => {
                let health = Arc::clone(&self.health);
                return Box::pin(async move { probe(health.check().await) });
            }
            "/startupz" => return ready(probe(self.health.started())),
            _ => {}
        }
        let schemes = self.schemes();
        let metrics = Arc::clone(&self.metrics);
        let path = request.uri().path().to_owned();
        let query = request.uri().query().map(str::to_owned);
        let failures = Arc::clone(&self.failures);
        let limit = self.auth_failures;
        let client = conn.peer.ip();
        let authorization = request.headers().get(header::AUTHORIZATION).cloned();
        let purger = self.purger.get().cloned();
        Box::pin(async move {
            let principal =
                match authenticate(&schemes, (limit, &failures), client, authorization.as_ref())
                    .await
                {
                    Ok(principal) => principal,
                    Err(refusal) => return *refusal,
                };
            if purging {
                // Dropping entries needs to know who asked: never on `allow` alone.
                let Some(principal) = principal else {
                    return json_error(
                        StatusCode::FORBIDDEN,
                        "/purge needs [admin] auth: set it to name who may purge",
                    );
                };
                return purge(purger.as_ref(), &principal, client, query.as_deref()).await;
            }
            endpoint(&metrics, &path, query.as_deref()).await
        })
    }
}

/// `POST /purge?cache=<name>&prefix=<key prefix>`: drops the cache's entries whose keys start
/// with the prefix (every entry for `prefix=`), as `principal` asked; logged.
async fn purge(
    purger: Option<&Purger>,
    principal: &str,
    client: std::net::IpAddr,
    query: Option<&str>,
) -> Response {
    let Some(purger) = purger else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the evictor is not running yet; try again shortly",
        );
    };
    let Some(params) = crate::stats::Params::parse(query) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "the query string has a broken escape",
        );
    };
    if let Some(name) = params.unknown(&PURGE_PARAMS).first() {
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!("unknown parameter {name:?}; /purge takes cache and prefix"),
        );
    }
    let (Some(cache), Some(prefix)) = (params.get("cache"), params.get("prefix")) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "/purge needs cache=<name> and prefix=<key prefix> (prefix= for every entry)",
        );
    };
    let Ok(name) = CacheName::new(cache) else {
        return json_error(StatusCode::NOT_FOUND, &format!("no cache named {cache:?}"));
    };
    match purger.purge(&name, prefix).await {
        Ok(done) => {
            tracing::warn!(
                cache,
                prefix,
                principal,
                %client,
                purged = done.purged,
                in_use = done.in_use,
                "entries purged on request"
            );
            json(
                StatusCode::OK,
                &serde_json::json!({
                    "cache": cache,
                    "prefix": prefix,
                    "purged": done.purged,
                    "in_use": done.in_use,
                }),
            )
        }
        Err(PurgeFailed {
            error: cachedaddy_api::Error::NotFound,
            ..
        }) => json_error(StatusCode::NOT_FOUND, &format!("no cache named {cache:?}")),
        // The store is gone for now (handed over to a process taking over) or did not answer:
        // nothing applied in part, and a purge again (of the process now serving) finishes it.
        Err(PurgeFailed {
            purged,
            error: error @ cachedaddy_api::Error::Unavailable(_),
        }) => {
            tracing::warn!(cache, prefix, principal, %client, purged, %error, "a purge stopped: the metadata store is unavailable");
            json(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({
                    "error": format!("the metadata store is unavailable ({error}); purge again"),
                    "cache": cache,
                    "prefix": prefix,
                    "purged": purged,
                }),
            )
        }
        Err(PurgeFailed { purged, error }) => {
            tracing::error!(cache, prefix, principal, %client, purged, %error, "a purge failed");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({
                    "error": "the metadata store failed; see the log; purge again",
                    "cache": cache,
                    "prefix": prefix,
                    "purged": purged,
                }),
            )
        }
    }
}

/// The parameters `/purge` takes.
const PURGE_PARAMS: [&str; 2] = ["cache", "prefix"];

/// `/metrics`, the stats API, or 404.
async fn endpoint(metrics: &crate::metrics::Metrics, path: &str, query: Option<&str>) -> Response {
    match path {
        "/metrics" => match metrics.render() {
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
        "/stats" | "/stats/top" => stats_answer(metrics.stats(), path == "/stats/top", query).await,
        _ => plain(
            StatusCode::NOT_FOUND,
            "not found: the admin listener serves /livez, /readyz, /startupz, /metrics, /stats, \
             /stats/top and POST /purge\n",
        ),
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
