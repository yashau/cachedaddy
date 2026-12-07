//! The request pipeline of a client listener: origin, method, route, admission, body,
//! classification, then the [`Handler`]; and one access log line and one metric point per
//! request, when its response body ends.

mod addr;
mod record;
mod redirect;
mod trace;

use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{AuthDecision, BoxFuture, Error, Headers, Method, Principal, Request};
use http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use http_body::Body as _;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use opentelemetry::KeyValue;
use tokio::time::Instant;
use tracing::field::Empty;
use tracing::{Instrument as _, Span, error, info_span, warn};

use crate::auth::{self, Failures};
use crate::body::{Body, RequestBody};
use crate::forwarded;
use crate::handler::{Handler, Note, Outcome, Response};
use crate::listener::{Conn, Service, Settings};
use crate::metrics::Metrics;
use crate::net::allowed;
use crate::route::{Authority, Route, RouteTable};
use crate::settings::AuthFailures;
use crate::telemetry::SPANS;

use trace::trace_context;

/// The route table every client listener reads; a reload replaces it whole.
pub(crate) type SharedRoutes = Arc<RwLock<Arc<RouteTable>>>;

/// Routes and serves client requests.
#[derive(Debug)]
pub(crate) struct Router {
    pub(crate) routes: SharedRoutes,
    pub(crate) handler: Arc<dyn Handler>,
    pub(crate) metrics: Arc<Metrics>,
    /// Refused client credentials per address, across every listener and reload.
    pub(crate) failures: Arc<Failures>,
}

impl Service for Router {
    fn call(
        &self,
        conn: &Conn,
        request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response> {
        let routes = Arc::clone(
            &self
                .routes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let handler = Arc::clone(&self.handler);
        let metrics = Arc::clone(&self.metrics);
        let failures = Arc::clone(&self.failures);
        let started = Instant::now();
        let origin = forwarded::resolve(
            conn.peer.ip(),
            conn.tls,
            request.headers(),
            &conn.settings.trusted_proxies,
            conn.settings.forwarded_headers,
        );
        let (parts, body) = request.into_parts();
        let trace = trace_context(&parts.headers);
        // Normalised once, here, for both the route and `base_url`.
        let authority = origin
            .host
            .as_deref()
            .or_else(|| parts.uri.authority().map(http::uri::Authority::as_str))
            .or_else(|| {
                parts
                    .headers
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
            })
            .and_then(|text| Authority::parse(text, origin.scheme));
        let host = authority.as_ref().map(|a| a.host().to_owned());
        // The request's span (when an exporter takes spans), parent of the lookup, fetch and
        // write spans; its trace is the client's when it sent a valid `traceparent`.
        let span = info_span!(
            target: SPANS,
            "request",
            otel.name = method_attribute(parts.method.as_str()),
            otel.kind = "server",
            otel.status_message = Empty,
            trace.id = %trace.id,
            trace.parent = trace.parent.as_deref(),
            trace.sampled = trace.sampled,
            http.request.method = method_attribute(parts.method.as_str()),
            url.path = parts.uri.path(),
            url.scheme = origin.scheme,
            server.address = host.as_deref(),
            client.address = %origin.client,
            network.protocol.version = version_name(parts.version),
            http.response.status_code = Empty,
            http.response.body.size = Empty,
            error.type = Empty,
            cachedaddy.cache = Empty,
            cachedaddy.ecosystem = Empty,
            cachedaddy.class = Empty,
            cachedaddy.result = Empty,
            cachedaddy.complete = Empty,
            cachedaddy.ttfb_ms = Empty,
            cachedaddy.upstream_status = Empty,
        );
        // Boxed once, here, for the body's tap: the future and the tap hold it without copying it.
        let record = Box::new(Record {
            method: parts.method.clone(),
            host,
            path: parts.uri.path().to_owned(),
            status: None,
            length: None,
            bytes: 0,
            cache: None,
            client: origin.client,
            scheme: origin.scheme,
            version: parts.version,
            trace_id: trace.id,
            span,
            started,
            ttfb: None,
            metrics,
            note: Note::default(),
            group: std::sync::OnceLock::new(),
            stats_type: std::sync::OnceLock::new(),
            principal: None,
            written: false,
        });
        let arrival = Arrival {
            parts,
            body,
            authority,
            scheme: origin.scheme,
            settings: Arc::clone(&conn.settings),
            failures,
        };
        let span = record.span.clone();
        Box::pin(respond(routes, handler, arrival, record).instrument(span))
    }
}

/// Serves `arrival` and taps its response's body with `record`, for the line and the point.
/// The arrival is held here alone, and [`serve`] borrows it: a future holds each of its fields
/// once, and a hit's future is copied whole into its box.
#[expect(
    clippy::manual_async_fn,
    reason = "an `async fn` copies a `mut` parameter into a local of its own: the future would \
              hold the arrival twice"
)]
fn respond(
    routes: Arc<RouteTable>,
    handler: Arc<dyn Handler>,
    mut arrival: Arrival,
    mut record: Box<Record>,
) -> impl Future<Output = Response> {
    async move {
        // Dropped here (the client left before the response head), the record still writes its
        // line and point.
        let mut response = serve(&routes, handler.as_ref(), &mut arrival, &mut record).await;
        record.head(&mut response);
        let (parts, body) = response.into_parts();
        http::Response::from_parts(parts, body.tapped(record))
    }
}

/// What [`serve`] needs of a request.
struct Arrival {
    parts: http::request::Parts,
    body: RequestBody,
    authority: Option<Authority>,
    scheme: &'static str,
    /// The listener's settings when the connection was accepted: allowlist, body timeout,
    /// the limit on refused credentials.
    settings: Arc<Settings>,
    failures: Arc<Failures>,
}

/// The URL a client reached a cache at: `<scheme>://<authority><prefix>`, without the prefix
/// when it is `/`.
fn base_url(scheme: &str, authority: &Authority, prefix: &str) -> String {
    let prefix = if prefix == "/" { "" } else { prefix };
    let mut url = String::with_capacity(scheme.len() + 3 + 64 + prefix.len());
    url.push_str(scheme);
    url.push_str("://");
    authority.push_to(&mut url);
    url.push_str(prefix);
    url
}

/// A plain-text response the router gives itself, with `result` for its access line; a 5xx's
/// message is the line's `error` too.
fn plain(status: StatusCode, result: &'static str, message: impl Into<String>) -> Response {
    let mut message = message.into();
    let error = status
        .is_server_error()
        .then(|| std::sync::Arc::<str>::from(message.as_str()));
    message.push('\n');
    let mut response = Response::new(Body::full(message));
    response.body_mut().note_mut().error = error;
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.body_mut().note_mut().outcome = Some(Outcome {
        result,
        upstream: None,
    });
    response
}

#[expect(
    clippy::too_many_lines,
    reason = "the pipeline's steps in order, the documents included, read in one place"
)]
async fn serve(
    routes: &RouteTable,
    handler: &dyn Handler,
    arrival: &mut Arrival,
    record: &mut Record,
) -> Response {
    let Arrival {
        parts,
        body,
        authority,
        scheme,
        settings,
        failures,
    } = arrival;
    let (parts, scheme, settings, failures) = (&*parts, *scheme, &**settings, &**failures);
    let body_timeout = settings.body_timeout;
    if !allowed(&settings.allow, record.client) {
        return plain(
            StatusCode::FORBIDDEN,
            "forbidden",
            "forbidden: your address may not use this listener",
        );
    }
    let Some(method) = method(&parts.method) else {
        return refuse_method(routes, settings.address, parts, record);
    };
    let Some(authority) = authority.as_ref() else {
        return plain(
            StatusCode::BAD_REQUEST,
            "rejected",
            "bad request: no Host, or one that is not a host and port",
        );
    };
    let host = authority.host();
    let path = parts.uri.path();
    let listener = settings.address;
    // The documents about this host, where no cache answers the path itself. Only the caches on
    // this listener are in them.
    if let Some(doc) = crate::docs::Doc::at(path)
        && doc.on(routes.docs())
        && matches!(method, Method::Get | Method::Head)
        && !routes.on_listener(listener, host).is_empty()
        && !crate::docs::owned(
            routes,
            listener,
            host,
            path,
            &format!("{scheme}://{authority}"),
        )
    {
        let authorization = parts
            .headers
            .get(header::AUTHORIZATION)
            .map(|value| value.to_str().unwrap_or_default());
        // Boxed: a hit's future holds none of the documents' state.
        return Box::pin(crate::docs::serve(crate::docs::Asked {
            doc,
            routes,
            listener,
            scheme,
            authority: authority.clone(),
            client: record.client,
            authorization,
            limit: (settings.auth_failures, failures),
        }))
        .await;
    }
    // A cache not on this listener is not there: the same 404 as an unknown host or path, so
    // nothing tells a client it exists elsewhere.
    let Some((route, rest)) = routes.route(listener, host, path) else {
        if let Some(location) =
            redirect::location(routes, settings, scheme, host, method, &parts.uri)
            && let Some(response) = redirect::redirect(&location)
        {
            return response;
        }
        return plain(
            StatusCode::NOT_FOUND,
            "no_route",
            format!("not found: no cache answers at {host}{path}"),
        );
    };
    record.cache = Some(Arc::clone(route));
    record.span.record("cachedaddy.cache", route.name.as_str());
    record
        .span
        .record("cachedaddy.ecosystem", route.ecosystem.as_str());
    // Every answer from here on is this cache's: its errors are worded by its protocol.
    let response = async {
        if !allowed(&route.allow, record.client) {
            return plain(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("forbidden: your address may not use cache {}", route.name),
            );
        }
        let prefix = route.path_prefix.as_str();
        let mut request = Request {
            method,
            path: rest.to_owned(),
            query: parts.uri.query().map(str::to_owned),
            headers: headers(&parts.headers),
            base_url: base_url(scheme, authority, prefix),
            body: Bytes::new(),
        };
        // The paths a hit does not take are boxed, so a hit's future holds none of their state:
        // a cache without auth schemes admits every request (as `authenticate` would), an upload
        // is streamed, and a request with a body reads it.
        if !route.auth.is_empty() {
            let limit = (settings.auth_failures, failures);
            if let Err(denied) = Box::pin(admit(route, &request, record, limit)).await {
                return *denied;
            }
        }
        let record = &*record;
        // In a block of its own, so the body is not held while the handler serves.
        {
            let body = std::mem::replace(body, RequestBody::Empty);
            // An upload's body is streamed to the handler, any size, never read whole.
            if route.protocol.streams_body(&request) {
                return Box::pin(upload(
                    route,
                    handler,
                    request,
                    streamed(body, body_timeout),
                    record,
                ))
                .await;
            }
            let read = if body.is_end_stream() {
                declared_within(&parts.headers, route.max_request_body).map(|()| Bytes::new())
            } else {
                Box::pin(read_body(
                    body,
                    &parts.headers,
                    route.max_request_body,
                    body_timeout,
                ))
                .await
            };
            request.body = match read {
                Ok(body) => body,
                Err((status, message)) => return plain(status, "rejected", message),
            };
        }
        let serving = match start(route, handler, request, record) {
            Ok(serving) => serving,
            Err(response) => return *response,
        };
        match serving.await {
            Ok(response) => response,
            Err(error) => failure(route, &error, "not_found", record),
        }
    }
    .await;
    let mut response = dress(route, rest, response);
    crate::cache_status::mark(&mut response, routes.cache_status());
    response
}

/// Classifies `request` and hands it to the handler: the handler's future, or the refusal. Not
/// async, so the plan is never held in the request's future.
fn start(
    route: &Arc<Route>,
    handler: &dyn Handler,
    request: Request,
    record: &Record,
) -> Result<BoxFuture<'static, cachedaddy_api::Result<Response>>, Box<Response>> {
    let plan = match route.protocol.classify(&request) {
        Ok(plan) => plan,
        // A path no rule allows is the protocol's 404 (R13).
        Err(error) => return Err(Box::new(failure(route, &error, "not_allowed", record))),
    };
    record
        .span
        .record("cachedaddy.class", class_name(&plan.class));
    if let Some(group) = &plan.group {
        let _ = record.group.set(group.clone());
    }
    if let Some(kind) = plan.stats_type {
        let _ = record.stats_type.set(kind);
    }
    Ok(handler.serve(Arc::clone(route), request, plan))
}

/// An error the core answered for `route`, its body in the protocol's own format when it has
/// one ([`cachedaddy_api::Protocol::error_document`]); the status and the other fields stay. An
/// upstream's answer passed through or kept (a 404's own body), and any streamed body, is left
/// alone; the core's own answer to a pass-through whose upstream did not answer (a 502, or a 503
/// for a held upstream) is dressed, so a client that reads the protocol's errors reads why.
fn dress(route: &Route, path: &str, response: Response) -> Response {
    let status = response.status();
    let note = response.body().note();
    let passed = note
        .outcome
        .is_some_and(|outcome| outcome.result == "pass" && outcome.upstream.is_some())
        || note.verbatim;
    if !(status.is_client_error() || status.is_server_error()) || passed {
        return response;
    }
    let Some(whole) = response.body().whole() else {
        return response;
    };
    let message = String::from_utf8_lossy(&whole);
    let Some(document) = route
        .protocol
        .error_document(path, status.as_u16(), message.trim_end())
    else {
        return response;
    };
    let (mut parts, mut body) = response.into_parts();
    parts.headers.remove(header::CONTENT_TYPE);
    parts.headers.remove(header::CONTENT_LENGTH);
    for (name, value) in document.headers.iter() {
        if let (Ok(name), Ok(value)) = (
            http::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            parts.headers.insert(name, value);
        }
    }
    let mut dressed = Body::full(document.body);
    *dressed.note_mut() = std::mem::take(body.note_mut());
    http::Response::from_parts(parts, dressed)
}

/// Runs the cache's auth schemes (R42): the principal the request was allowed as (`None` for a
/// cache without schemes), or the refusal. A request without a credential is admitted as
/// `anonymous` from the cache's `anonymous_from` prefixes, and otherwise gets 401 and the
/// challenge; one from an address out of refusals gets 429 without its credential being
/// checked; a credential any scheme allows admits the request, else it is refused (and counted)
/// with 401. The credential is never logged, and never goes upstream: the fetcher strips
/// `authorization` from every upstream request.
async fn authenticate(
    route: &Route,
    request: &Request,
    client: IpAddr,
    limit: AuthFailures,
    failures: &Failures,
    metrics: &Metrics,
) -> Result<Option<Principal>, Box<Response>> {
    if route.auth.is_empty() {
        return Ok(None);
    }
    let count = |result: &'static str, principal: Option<&Principal>, scheme: Option<&str>| {
        let [cache, ecosystem] = route.labels().clone();
        let mut attributes = vec![cache, ecosystem, KeyValue::new("result", result)];
        if let Some(scheme) = scheme {
            attributes.push(KeyValue::new("scheme", scheme.to_owned()));
        }
        // Only principals from the configuration, which are few: never a name a client sent,
        // nor one a token names (a JWT's subject), which the access line carries instead.
        if let Some(principal) = principal.filter(|principal| principal.configured) {
            attributes.push(KeyValue::new("principal", principal.name.clone()));
        }
        metrics.cache.auth.add(1, &attributes);
    };
    let Some(value) = request.headers.get("authorization") else {
        // From an `anonymous_from` prefix, no credential is needed. One sent is still checked
        // below, so a wrong one is refused rather than ignored and the right one is logged.
        if route
            .anonymous_from
            .iter()
            .any(|prefix| prefix.contains(client))
        {
            let anonymous = Principal::configured(Principal::ANONYMOUS);
            count("allowed", Some(&anonymous), None);
            return Ok(Some(anonymous));
        }
        count("missing", None, None);
        return Err(Box::new(unauthorized(
            route,
            format!("unauthorized: cache {} needs credentials", route.name),
        )));
    };
    if let Some(wait) = failures.retry_after(limit, client, Instant::now()) {
        count("limited", None, None);
        let mut response = plain(
            StatusCode::TOO_MANY_REQUESTS,
            "limited",
            "too many requests: too many refused credentials from your address; try again later",
        );
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        return Err(Box::new(response));
    }
    let mut unavailable = false;
    if let Some(credential) = auth::credential(value) {
        for (name, scheme) in &route.auth {
            match scheme.authenticate(&credential).await {
                AuthDecision::Allow(principal) => {
                    count("allowed", Some(&principal), Some(name));
                    return Ok(Some(principal));
                }
                AuthDecision::Unavailable(reason) => {
                    warn!(cache = %route.name, scheme = %name, %reason, "credentials not checked");
                    unavailable = true;
                }
                AuthDecision::Deny => {}
            }
        }
    }
    // A scheme that could not judge the credential (its identity provider's keys out of reach):
    // the credential may be good, so neither a 401 nor a refusal counted against the address.
    if unavailable {
        count("unavailable", None, None);
        return Err(Box::new(plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            format!(
                "service unavailable: cache {} cannot check the credentials now; try again later",
                route.name
            ),
        )));
    }
    failures.refused(limit, client, Instant::now());
    count("refused", None, None);
    Err(Box::new(unauthorized(
        route,
        format!("unauthorized: cache {} refused the credentials", route.name),
    )))
}

/// [`authenticate`] for the request `record` describes, noting its principal there.
async fn admit(
    route: &Route,
    request: &Request,
    record: &mut Record,
    (limit, failures): (AuthFailures, &Failures),
) -> Result<(), Box<Response>> {
    let principal = authenticate(
        route,
        request,
        record.client,
        limit,
        failures,
        &record.metrics,
    )
    .await?;
    record.principal = principal.map(|principal| principal.name);
    Ok(())
}

/// A 401 for `route`, with its challenge.
fn unauthorized(route: &Route, message: String) -> Response {
    let mut response = plain(StatusCode::UNAUTHORIZED, "unauthorized", message);
    if let Ok(value) = HeaderValue::try_from(auth::challenge(route.name.as_str())) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// The refusal of a body over `limit` bytes.
fn too_large(limit: u64) -> (StatusCode, String) {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("payload too large: this cache reads request bodies of at most {limit} bytes"),
    )
}

/// Refuses a request whose `Content-Length` declares more than `limit` bytes.
fn declared_within(headers: &HeaderMap, limit: u64) -> Result<(), (StatusCode, String)> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|declared| declared > limit) {
        return Err(too_large(limit));
    }
    Ok(())
}

/// Reads the whole body, at most `limit` bytes, within `timeout`; or the status and message to
/// refuse it with.
async fn read_body(
    body: RequestBody,
    headers: &HeaderMap,
    limit: u64,
    timeout: Duration,
) -> Result<Bytes, (StatusCode, String)> {
    declared_within(headers, limit)?;
    if body.is_end_stream() {
        return Ok(Bytes::new());
    }
    let limited = Limited::new(body, usize::try_from(limit).unwrap_or(usize::MAX));
    match tokio::time::timeout(timeout, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) if error.downcast_ref::<LengthLimitError>().is_some() => {
            Err(too_large(limit))
        }
        Ok(Err(_)) => Err((
            StatusCode::BAD_REQUEST,
            "bad request: the request body could not be read".to_owned(),
        )),
        Err(_) => Err((
            StatusCode::REQUEST_TIMEOUT,
            "request timeout: the request body did not arrive in time".to_owned(),
        )),
    }
}

/// The cache method for an HTTP method a cache serves.
fn method(method: &http::Method) -> Option<Method> {
    Some(match *method {
        http::Method::GET => Method::Get,
        http::Method::HEAD => Method::Head,
        http::Method::POST => Method::Post,
        http::Method::PUT => Method::Put,
        _ => return None,
    })
}

/// The 405 for a method no cache serves, worded by the cache at the path, if any.
fn refuse_method(
    routes: &RouteTable,
    listener: std::net::SocketAddr,
    parts: &http::request::Parts,
    record: &Record,
) -> Response {
    let mut response = plain(
        StatusCode::METHOD_NOT_ALLOWED,
        "rejected",
        format!(
            "method {} not allowed: a cache serves GET, HEAD, POST and PUT",
            parts.method
        ),
    );
    response.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("GET, HEAD, POST, PUT"),
    );
    // Refused whatever the path; a cache that answers there words the refusal.
    if let Some(host) = &record.host
        && let Some((route, rest)) = routes.route(listener, host, parts.uri.path())
    {
        return dress(route, rest, response);
    }
    response
}

/// Classifies an upload and hands it and its streamed body to the handler.
async fn upload(
    route: &Arc<Route>,
    handler: &dyn Handler,
    request: Request,
    body: cachedaddy_api::ByteStream,
    record: &Record,
) -> Response {
    let plan = match route.protocol.classify(&request) {
        Ok(plan) => plan,
        Err(error) => return failure(route, &error, "not_allowed", record),
    };
    record
        .span
        .record("cachedaddy.class", class_name(&plan.class));
    if let Some(group) = &plan.group {
        let _ = record.group.set(group.clone());
    }
    if let Some(kind) = plan.stats_type {
        let _ = record.stats_type.set(kind);
    }
    match handler.upload(Arc::clone(route), request, plan, body).await {
        Ok(response) => response,
        Err(error) => failure(route, &error, "not_found", record),
    }
}

/// A request body as a stream of its data chunks, each within `idle` of the one before; an
/// error ends it.
fn streamed(body: RequestBody, idle: Duration) -> cachedaddy_api::ByteStream {
    crate::fetch::stream::unfold(Some(body), move |body| async move {
        let mut body = body?;
        loop {
            match tokio::time::timeout(idle, body.frame()).await {
                Ok(None) => return None,
                Ok(Some(Ok(frame))) => {
                    // Trailers carry nothing a cache stores.
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Some((Ok(data), Some(body)));
                    }
                }
                Ok(Some(Err(error))) => return Some((Err(std::io::Error::other(error)), None)),
                Err(_) => {
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "the request body stalled",
                        )),
                        None,
                    ));
                }
            }
        }
    })
}

/// The response for a plugin's error; a [`Error::NotFound`] is logged as `not_found`.
fn failure(route: &Route, error: &Error, not_found: &'static str, record: &Record) -> Response {
    match error {
        Error::NotFound => plain(StatusCode::NOT_FOUND, not_found, "not found"),
        Error::Invalid(message) => plain(
            StatusCode::BAD_REQUEST,
            "rejected",
            format!("bad request: {message}"),
        ),
        Error::Unauthenticated(message) if !route.auth.is_empty() => {
            unauthorized(route, format!("unauthorized: {message}"))
        }
        Error::Unauthenticated(message) => plain(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            format!("unauthorized: {message}"),
        ),
        Error::Unsupported(message) => {
            let mut response = plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "rejected",
                format!("method not allowed: {message}"),
            );
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            response
        }
        Error::Unavailable(message) => plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            format!("service unavailable: {message}"),
        ),
        Error::Io(_) | Error::Other(_) => {
            error!(cache = %route.name, trace_id = %record.trace_id, %error, "request failed");
            let mut response = plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "error",
                "internal server error",
            );
            // The client is told nothing of it; the access line says what it was.
            response.body_mut().note_mut().error =
                Some(format!("internal server error: {error}").into());
            response
        }
    }
}

/// The client's header fields; a value that is not UTF-8 is dropped.
fn headers(map: &HeaderMap) -> Headers {
    let bytes = map
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len())
        .sum();
    let mut headers = Headers::with_capacity(map.len(), bytes);
    for (name, value) in map {
        if let Ok(value) = std::str::from_utf8(value.as_bytes()) {
            headers.append(name.as_str(), value);
        }
    }
    headers
}

/// A plan's class, as the request span's `cachedaddy.class` names it.
fn class_name(class: &cachedaddy_api::Class) -> &'static str {
    use cachedaddy_api::Class;
    match class {
        Class::Immutable => "immutable",
        Class::Mutable { .. } => "mutable",
        Class::Synthesised => "synthesised",
        Class::PassThrough => "pass-through",
        Class::Write => "write",
        Class::Dependent => "dependent",
    }
}

/// The `network.protocol.version` value.
fn version_name(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "0.9",
        Version::HTTP_10 => "1.0",
        Version::HTTP_2 => "2",
        Version::HTTP_3 => "3",
        _ => "1.1",
    }
}

/// One request's access line and metric point, written once: when its response body ends, or,
/// if the client leaves before the response head, when the request is dropped.
struct Record {
    method: http::Method,
    host: Option<String>,
    path: String,
    /// The response's status; `None` while there is no response.
    status: Option<u16>,
    /// The response's `Content-Length`, if it has one.
    length: Option<u64>,
    bytes: u64,
    cache: Option<Arc<Route>>,
    client: IpAddr,
    scheme: &'static str,
    version: Version,
    trace_id: trace::TraceText,
    /// The request's span, ended with the line.
    span: Span,
    started: Instant,
    /// From `started` to the response head the handler returned; `None` while there is none.
    ttfb: Option<Duration>,
    metrics: Arc<Metrics>,
    /// What the router and the handler said, taken from the response's body.
    note: Note,
    /// The stats group the protocol named for the request, once classified.
    group: std::sync::OnceLock<String>,
    /// The stats type the protocol named for the request (`Plan::stats_type`), once classified.
    stats_type: std::sync::OnceLock<&'static str>,
    /// Who the cache's auth schemes allowed the request as, if it has schemes.
    principal: Option<String>,
    /// The line and the point are written.
    written: bool,
}

impl Record {
    /// What the response head says, for the line: when it was ready, its status, length, and
    /// what the handler did (taken from the body, which needs it no more). Once per response:
    /// the body's chunks read no clock.
    fn head(&mut self, response: &mut Response) {
        self.ttfb = Some(self.started.elapsed());
        self.status = Some(response.status().as_u16());
        self.note = std::mem::take(response.body_mut().note_mut());
        self.length = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
    }
}

/// The `http.request.method` value: known methods by name, the rest `_OTHER`, as the semantic
/// conventions say, so a client cannot mint new series.
fn method_attribute(method: &str) -> &'static str {
    const KNOWN: [&str; 9] = [
        "CONNECT", "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
    ];
    KNOWN
        .into_iter()
        .find(|known| *known == method)
        .unwrap_or("_OTHER")
}

#[cfg(test)]
mod tests {
    use super::method_attribute;

    #[test]
    fn unknown_methods_are_other() {
        assert_eq!(method_attribute("GET"), "GET");
        assert_eq!(method_attribute("BREW"), "_OTHER");
    }
}
