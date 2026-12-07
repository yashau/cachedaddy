//! The admin listener's endpoints: `/livez`, `/readyz`, `/startupz` (R40), `/metrics`, the
//! stats API, `/stats` and `/stats/top` (R38; see `crate::stats`), `POST /purge`, which drops
//! a cache's entries by key prefix, `POST /log-level`, which changes the log level for a while,
//! and the admin API's own description, `/openapi.json` and `/openapi` (see `crate::docs`). With
//! `[admin] auth`, every endpoint but the probes needs a credential one of those schemes allows
//! (R43); `/purge` and `/log-level` are refused without it.
//!
//! [`ROUTES`] lists every endpoint once: the listener answers only what it lists, and the
//! `OpenAPI` document is generated from it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use cachedaddy_api::{
    AuthDecision, AuthScheme, BlobStore, BoxFuture, CacheName, HumanDuration, MetadataStore,
};
use http::{HeaderValue, Method, StatusCode, header};
use tokio::time::Instant;

use crate::auth::{self, Failures};
use crate::body::{Body, RequestBody};
use crate::evict::{PurgeFailed, Purger};
use crate::handler::Response;
use crate::listener::{Conn, Service};
use crate::log_level::LogLevel;
use crate::net::allowed;
use crate::settings::{AuthFailures, Docs};

/// How long `/readyz` waits for the blob store's probe before it answers 503.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The process's health, as the probes report it.
#[derive(Debug, Default)]
pub struct Health {
    started: AtomicBool,
    draining: AtomicBool,
    blob: OnceLock<Arc<dyn BlobStore>>,
    metadata: OnceLock<Arc<dyn MetadataStore>>,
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

    /// Makes readiness also require `metadata` to answer its probe and be in service
    /// ([`cachedaddy_api::MetadataCondition::in_service`]): not while its server cannot be
    /// reached, nor while it is being opened again after a failed write, when it answers
    /// nothing. A store refusing writes for want of room stays ready: it still serves what it
    /// holds. Set once; a later call is ignored.
    pub fn probe_metadata(&self, metadata: Arc<dyn MetadataStore>) {
        let _ = self.metadata.set(metadata);
    }

    /// What `/readyz` answers: [`Health::ready`], the metadata store's probe succeeding within
    /// [`PROBE_TIMEOUT`] and the store in service, and the blob store's probe succeeding within
    /// [`PROBE_TIMEOUT`]. A failed probe is logged with its cause.
    pub async fn check(&self) -> bool {
        if !self.ready() {
            return false;
        }
        if let Some(metadata) = self.metadata.get() {
            // The probe first: a store that tracks its condition from its calls updates it.
            match tokio::time::timeout(PROBE_TIMEOUT, metadata.probe()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "not ready: the metadata store's probe failed");
                    return false;
                }
                Err(_) => {
                    tracing::warn!(timeout = ?PROBE_TIMEOUT, "not ready: the metadata store's probe timed out");
                    return false;
                }
            }
            if !metadata.condition().in_service {
                tracing::warn!("not ready: the metadata store is out of service");
                return false;
            }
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
    /// What `/log-level` changes, once logging is up.
    log_level: OnceLock<Arc<LogLevel>>,
    /// Whether `/openapi.json` and `/openapi` are served (`[docs] openapi`, read at start).
    docs: Docs,
}

impl Admin {
    pub(crate) fn new(
        health: Arc<Health>,
        metrics: Arc<crate::metrics::Metrics>,
        auth: Vec<Arc<dyn AuthScheme>>,
        auth_failures: AuthFailures,
        docs: Docs,
    ) -> Self {
        Self {
            health,
            metrics,
            auth: RwLock::new(auth.into()),
            auth_failures,
            failures: Arc::default(),
            purger: OnceLock::new(),
            log_level: OnceLock::new(),
            docs,
        }
    }

    /// Lets `/purge` drop entries with `purger`. Set once; a later call is ignored.
    pub(crate) fn set_purger(&self, purger: Purger) {
        let _ = self.purger.set(purger);
    }

    /// Lets `/log-level` change `level`. Set once; a later call is ignored.
    pub(crate) fn set_log_level(&self, level: Arc<LogLevel>) {
        let _ = self.log_level.set(level);
    }

    /// The documents it serves, as `[docs]` was at start.
    pub(crate) fn docs(&self) -> Docs {
        self.docs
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
    fn call(
        &self,
        conn: &Conn,
        request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response> {
        if !allowed(&conn.settings.allow, conn.peer.ip()) {
            return ready(plain(StatusCode::FORBIDDEN, "forbidden\n"));
        }
        // A path it does not serve is 404 once past the credentials, as any other.
        let route = ROUTES
            .iter()
            .find(|route| route.path == request.uri().path() && route.on(self.docs));
        // `/purge` and `/log-level` change things, so they are the ones that take a POST.
        let posting = route.is_some_and(|route| route.method == AdminMethod::Post);
        let (method, allow) = if posting {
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
        match route.map(|route| route.path) {
            Some("/livez") => return ready(probe(true)),
            Some("/readyz") => {
                let health = Arc::clone(&self.health);
                return Box::pin(async move { probe(health.check().await) });
            }
            Some("/startupz") => return ready(probe(self.health.started())),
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
        let log_level = self.log_level.get().cloned();
        let configured = !schemes.is_empty();
        let (served, docs) = (route.is_some(), self.docs);
        Box::pin(async move {
            let principal =
                match authenticate(&schemes, (limit, &failures), client, authorization.as_ref())
                    .await
                {
                    Ok(principal) => principal,
                    Err(refusal) => return *refusal,
                };
            if posting {
                // A change needs to know who asked: never on `allow` alone.
                let Some(principal) = principal else {
                    return json_error(
                        StatusCode::FORBIDDEN,
                        &format!("{path} needs [admin] auth: set it to name who may use it"),
                    );
                };
                if path == "/log-level" {
                    return set_log_level(log_level.as_ref(), &principal, client, query.as_deref());
                }
                return purge(purger.as_ref(), &principal, client, query.as_deref()).await;
            }
            if !served {
                return not_found(docs);
            }
            endpoint(&metrics, &path, query.as_deref(), configured).await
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

/// `POST /log-level?level=<mode>&for=<duration>`: the process logs at `level` for `for`, then at
/// its configured level again, as `principal` asked; logged at warn.
fn set_log_level(
    log_level: Option<&Arc<LogLevel>>,
    principal: &str,
    client: std::net::IpAddr,
    query: Option<&str>,
) -> Response {
    let Some(log_level) = log_level else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the log level cannot be changed in this process",
        );
    };
    let Some(params) = crate::stats::Params::parse(query) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "the query string has a broken escape",
        );
    };
    if let Some(name) = params.unknown(&LOG_LEVEL_PARAMS).first() {
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!("unknown parameter {name:?}; /log-level takes level and for"),
        );
    }
    let (Some(level), Some(duration)) = (params.get("level"), params.get("for")) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "/log-level needs level=<debug|info|warning|error> and for=<a duration, such as 10m>",
        );
    };
    let duration = match duration.parse::<HumanDuration>() {
        Ok(duration) => duration.0,
        Err(error) => {
            return json_error(StatusCode::BAD_REQUEST, &format!("for: {error}"));
        }
    };
    let announce = |was: &str| {
        tracing::warn!(
            level,
            was,
            r#for = %HumanDuration(duration),
            principal,
            %client,
            "log level changed on request, until its time is up"
        );
    };
    match log_level.set_for(level, duration, announce) {
        Ok(status) => json(StatusCode::OK, &log_level_json(&status)),
        Err(error) => json_error(StatusCode::BAD_REQUEST, &error),
    }
}

/// A log level's status, as `/log-level` answers it.
fn log_level_json(status: &crate::log_level::Status) -> serde_json::Value {
    let until = status.until.map(crate::stats::rfc3339);
    serde_json::json!({
        "level": status.level,
        "configured": status.configured,
        "until": until,
    })
}

/// The parameters `/log-level` takes.
pub(crate) const LOG_LEVEL_PARAMS: [&str; 2] = ["level", "for"];

/// The parameters `/purge` takes.
pub(crate) const PURGE_PARAMS: [&str; 2] = ["cache", "prefix"];

/// `/metrics`, the stats API, the admin API's description, or 404. `auth` says whether `[admin]
/// auth` is set, for the description.
async fn endpoint(
    metrics: &crate::metrics::Metrics,
    path: &str,
    query: Option<&str>,
    auth: bool,
) -> Response {
    match path {
        "/openapi.json" => crate::docs::document(
            crate::docs::json(&crate::docs::admin_openapi(auth)),
            "application/json",
        ),
        "/openapi" => crate::docs::document(
            crate::docs::page(&crate::docs::admin_openapi(auth)),
            "text/html; charset=utf-8",
        ),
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
        _ => not_found(Docs::default()),
    }
}

/// The 404 for a path the admin listener does not serve, naming those it does.
fn not_found(docs: Docs) -> Response {
    let served: Vec<String> = ROUTES
        .iter()
        .filter(|route| route.on(docs))
        .map(|route| match route.method {
            AdminMethod::Get => route.path.to_owned(),
            AdminMethod::Post => format!("POST {}", route.path),
        })
        .collect();
    text(
        StatusCode::NOT_FOUND,
        format!(
            "not found: the admin listener serves {}\n",
            served.join(", ")
        ),
        "text/plain; charset=utf-8",
    )
}

/// How an admin endpoint is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdminMethod {
    /// `GET` and `HEAD`.
    Get,
    /// `POST` alone.
    Post,
}

/// What an admin endpoint answers with one status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Plain text.
    Text,
    /// Prometheus's text exposition format.
    Metrics,
    /// JSON, by the name of its schema in [`crate::docs::schema`].
    Json(&'static str),
    /// JSON, one of two schemas.
    Either(&'static str, &'static str),
    /// An `OpenAPI` document.
    Spec,
    /// An HTML page.
    Html,
}

/// One admin endpoint, as the listener serves it and its `OpenAPI` document describes it.
#[derive(Debug)]
pub(crate) struct AdminRoute {
    /// The path.
    pub(crate) path: &'static str,
    /// How it is asked.
    pub(crate) method: AdminMethod,
    /// Whether `[admin] auth`, when set, guards it (every endpoint but the probes).
    pub(crate) guarded: bool,
    /// Whether it is one of the documents `[docs] openapi` turns off.
    pub(crate) document: bool,
    /// What it does.
    pub(crate) summary: &'static str,
    /// The query parameters it takes, each described by [`crate::docs::schema::parameter`].
    pub(crate) parameters: &'static [&'static str],
    /// Its answers: status, what it means, and the body.
    pub(crate) answers: &'static [(u16, &'static str, Answer)],
}

impl AdminRoute {
    /// Whether the listener serves it under `docs`.
    pub(crate) fn on(&self, docs: Docs) -> bool {
        !self.document || docs.openapi
    }
}

/// The answers of an endpoint `[admin] auth` guards, besides its own.
pub(crate) const GUARD_ANSWERS: [(u16, &str, Answer); 3] = [
    (
        401,
        "no credentials, or refused ones (with a `Basic` challenge)",
        Answer::Text,
    ),
    (
        429,
        "too many refused credentials from this address",
        Answer::Text,
    ),
    (503, "the credentials cannot be checked now", Answer::Text),
];

/// Every admin endpoint.
pub(crate) const ROUTES: [AdminRoute; 10] = [
    AdminRoute {
        path: "/livez",
        method: AdminMethod::Get,
        guarded: false,
        document: false,
        summary: "Liveness: the process answers",
        parameters: &[],
        answers: &[(200, "alive: `ok`", Answer::Text)],
    },
    AdminRoute {
        path: "/readyz",
        method: AdminMethod::Get,
        guarded: false,
        document: false,
        summary: "Readiness: started, not draining, and the blob store answers its probe",
        parameters: &[],
        answers: &[
            (200, "ready: `ok`", Answer::Text),
            (503, "not ready", Answer::Text),
        ],
    },
    AdminRoute {
        path: "/startupz",
        method: AdminMethod::Get,
        guarded: false,
        document: false,
        summary: "Startup: every listener is bound and serving",
        parameters: &[],
        answers: &[
            (200, "started: `ok`", Answer::Text),
            (503, "still starting", Answer::Text),
        ],
    },
    AdminRoute {
        path: "/metrics",
        method: AdminMethod::Get,
        guarded: true,
        document: false,
        summary: "The process's metrics, for Prometheus",
        parameters: &[],
        answers: &[
            (200, "the metrics", Answer::Metrics),
            (500, "the metrics cannot be rendered", Answer::Text),
        ],
    },
    AdminRoute {
        path: "/stats",
        method: AdminMethod::Get,
        guarded: true,
        document: false,
        summary: "The stats history: every cache's counts over 24 hours, 7 and 30 days; with \
                  `period`, a series of one point per bucket",
        parameters: &SERIES_PARAMS,
        answers: &[
            (
                200,
                "the summary, or with `period` a series",
                Answer::Either("Summary", "Series"),
            ),
            (400, "a bad or unknown parameter", Answer::Json("Error")),
            (
                404,
                "the stats history is not running",
                Answer::Json("Error"),
            ),
            (500, "the metadata store failed", Answer::Json("Error")),
        ],
    },
    AdminRoute {
        path: "/stats/top",
        method: AdminMethod::Get,
        guarded: true,
        document: false,
        summary: "The groups, named clients or types with the most of one count over a window, \
                  or the groups holding the most now",
        parameters: &TOP_PARAMS,
        answers: &[
            (200, "the ranking, most first", Answer::Json("Top")),
            (400, "a bad or unknown parameter", Answer::Json("Error")),
            (
                404,
                "the stats history is not running",
                Answer::Json("Error"),
            ),
            (500, "the metadata store failed", Answer::Json("Error")),
        ],
    },
    AdminRoute {
        path: "/purge",
        method: AdminMethod::Post,
        guarded: true,
        document: false,
        summary: "Drops a cache's entries whose keys start with a prefix (every entry for an \
                  empty prefix); needs `[admin] auth`, and is logged",
        parameters: &PURGE_PARAMS,
        answers: &[
            (
                200,
                "the entries dropped, and those in use kept",
                Answer::Json("Purged"),
            ),
            (
                400,
                "a missing, bad or unknown parameter",
                Answer::Json("Error"),
            ),
            (
                403,
                "`[admin] auth` is not set, so nobody may purge",
                Answer::Json("Error"),
            ),
            (404, "no such cache", Answer::Json("Error")),
            (
                500,
                "the metadata store failed; purge again",
                Answer::Json("PurgeStopped"),
            ),
            (
                503,
                "the evictor is not running yet, or the metadata store is unavailable; purge again",
                Answer::Either("Error", "PurgeStopped"),
            ),
        ],
    },
    AdminRoute {
        path: "/log-level",
        method: AdminMethod::Post,
        guarded: true,
        document: false,
        summary: "Logs at another level for a while, then at the configured one again; needs \
                  `[admin] auth`, and is logged",
        parameters: &LOG_LEVEL_PARAMS,
        answers: &[
            (
                200,
                "the level in force, the configured one, and when it goes back",
                Answer::Json("LogLevel"),
            ),
            (
                400,
                "a missing, bad or unknown parameter",
                Answer::Json("Error"),
            ),
            (
                403,
                "`[admin] auth` is not set, so nobody may change it",
                Answer::Json("Error"),
            ),
            (
                503,
                "the log level cannot be changed in this process",
                Answer::Json("Error"),
            ),
        ],
    },
    AdminRoute {
        path: "/openapi.json",
        method: AdminMethod::Get,
        guarded: true,
        document: true,
        summary: "This document: the admin API, OpenAPI 3.1",
        parameters: &[],
        answers: &[(200, "the document", Answer::Spec)],
    },
    AdminRoute {
        path: "/openapi",
        method: AdminMethod::Get,
        guarded: true,
        document: true,
        summary: "This document as a page",
        parameters: &[],
        answers: &[(200, "the page", Answer::Html)],
    },
];

/// The parameters `/stats` takes; with `period` it is a series.
pub(crate) const SERIES_PARAMS: [&str; 7] =
    ["period", "from", "to", "cache", "group", "client", "type"];

/// The parameters `/stats/top` takes.
pub(crate) const TOP_PARAMS: [&str; 5] = ["by", "window", "sort", "limit", "cache"];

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
