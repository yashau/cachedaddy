//! The request pipeline of a client listener: origin, method, route, admission, body,
//! classification, then the [`Handler`]; and one access log line and one metric point per
//! request, when its response body ends.

use std::hash::{BuildHasher as _, RandomState};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{AuthDecision, BoxFuture, Error, Headers, Method, Principal, Request};
use http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use http_body::Body as _;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use hyper::body::Incoming;
use opentelemetry::KeyValue;
use tokio::time::Instant;
use tracing::{error, info};

use crate::auth::{self, Failures};
use crate::body::{Body, Tap};
use crate::forwarded;
use crate::handler::{Handler, Outcome, Response, Verbatim};
use crate::listener::{Conn, Service};
use crate::metrics::Metrics;
use crate::net::allowed;
use crate::route::{Route, RouteTable, host_name};
use crate::settings::AuthFailures;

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
    fn call(&self, conn: &Conn, request: http::Request<Incoming>) -> BoxFuture<'static, Response> {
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
        );
        let (parts, body) = request.into_parts();
        let authority = origin
            .host
            .clone()
            .or_else(|| parts.uri.authority().map(|a| a.as_str().to_owned()))
            .or_else(|| {
                parts
                    .headers
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            });
        let mut record = Record {
            method: parts.method.as_str().to_owned(),
            host: authority.as_deref().and_then(host_name),
            path: parts.uri.path().to_owned(),
            status: None,
            length: None,
            bytes: 0,
            cache: None,
            client: origin.client,
            scheme: origin.scheme,
            version: parts.version,
            trace_id: trace_id(&parts.headers),
            started,
            metrics,
            outcome: None,
            principal: None,
            written: false,
        };
        let allow = conn.settings.allow.clone();
        let body_timeout = conn.settings.body_timeout;
        let auth_failures = conn.settings.auth_failures;
        Box::pin(async move {
            let request = Arrival {
                parts,
                body,
                authority,
                scheme: origin.scheme,
                listener_allow: allow,
                body_timeout,
                auth_failures,
                failures,
            };
            // Dropped here (the client left before the response head), the record still writes
            // its line and point.
            let response = serve(&routes, handler.as_ref(), request, &mut record).await;
            record.status = Some(response.status().as_u16());
            record.outcome = response.extensions().get::<Outcome>().copied();
            record.length = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok());
            let (parts, body) = response.into_parts();
            http::Response::from_parts(parts, body.tapped(Box::new(record)))
        })
    }
}

/// What [`serve`] needs of a request.
struct Arrival {
    parts: http::request::Parts,
    body: hyper::body::Incoming,
    authority: Option<String>,
    scheme: &'static str,
    listener_allow: Vec<crate::net::AddrPrefix>,
    body_timeout: Duration,
    auth_failures: AuthFailures,
    failures: Arc<Failures>,
}

/// A plain-text response the router gives itself, with `result` for its access line.
fn plain(status: StatusCode, result: &'static str, message: impl Into<String>) -> Response {
    let mut message = message.into();
    message.push('\n');
    let mut response = Response::new(Body::full(message));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.extensions_mut().insert(Outcome {
        result,
        upstream: None,
    });
    response
}

async fn serve(
    routes: &RouteTable,
    handler: &dyn Handler,
    arrival: Arrival,
    record: &mut Record,
) -> Response {
    let Arrival {
        parts,
        body,
        authority,
        scheme,
        listener_allow,
        body_timeout,
        auth_failures,
        failures,
    } = arrival;
    if !allowed(&listener_allow, record.client) {
        return plain(
            StatusCode::FORBIDDEN,
            "forbidden",
            "forbidden: your address may not use this listener",
        );
    }
    let Some(method) = method(&parts.method) else {
        return refuse_method(routes, &parts, record);
    };
    let (Some(authority), Some(host)) = (authority, record.host.clone()) else {
        return plain(StatusCode::BAD_REQUEST, "rejected", "bad request: no Host");
    };
    let path = parts.uri.path();
    let Some((route, rest)) = routes.route(&host, path) else {
        return plain(
            StatusCode::NOT_FOUND,
            "no_route",
            format!("not found: no cache answers at {host}{path}"),
        );
    };
    record.cache = Some(Arc::clone(route));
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
            base_url: format!(
                "{scheme}://{authority}{}",
                if prefix == "/" { "" } else { prefix }
            ),
            body: Bytes::new(),
        };
        let admitted = authenticate(
            route,
            &request,
            record.client,
            auth_failures,
            &failures,
            &record.metrics,
        )
        .await;
        match admitted {
            Ok(principal) => record.principal = principal.map(|principal| principal.0),
            Err(denied) => return *denied,
        }
        let record = &*record;
        // An upload's body is streamed to the handler, any size, never read whole.
        if route.protocol.streams_body(&request) {
            return upload(
                route,
                handler,
                request,
                streamed(body, body_timeout),
                record,
            )
            .await;
        }
        request.body =
            match read_body(body, &parts.headers, route.max_request_body, body_timeout).await {
                Ok(body) => body,
                Err((status, message)) => return plain(status, "rejected", message),
            };
        let plan = match route.protocol.classify(&request) {
            Ok(plan) => plan,
            // A path no rule allows is the protocol's 404 (R13).
            Err(error) => return failure(route, &error, "not_allowed", record),
        };
        match handler.serve(Arc::clone(route), request, plan).await {
            Ok(response) => response,
            Err(error) => failure(route, &error, "not_found", record),
        }
    }
    .await;
    dress(route, rest, response)
}

/// An error the core answered for `route`, its body in the protocol's own format when it has
/// one ([`cachedaddy_api::Protocol::error_document`]); the status and the other fields stay. An
/// upstream's answer passed through or kept (a 404's own body), and any streamed body, is left
/// alone.
fn dress(route: &Route, path: &str, response: Response) -> Response {
    let status = response.status();
    let passed = response
        .extensions()
        .get::<Outcome>()
        .is_some_and(|outcome| outcome.result == "pass")
        || response.extensions().get::<Verbatim>().is_some();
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
    let (mut parts, _) = response.into_parts();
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
    http::Response::from_parts(parts, Body::full(document.body))
}

/// Runs the cache's auth schemes (R42): the principal the request was allowed as (`None` for a
/// cache without schemes), or the refusal. A request without a credential gets 401 and the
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
    let count = |result: &'static str, principal: Option<&Principal>| {
        let mut attributes = vec![
            KeyValue::new("cache", route.name.as_str().to_owned()),
            KeyValue::new("ecosystem", route.ecosystem.clone()),
            KeyValue::new("result", result),
        ];
        // Principals come from the configuration, so they are few; a name a client sent is
        // never an attribute.
        if let Some(principal) = principal {
            attributes.push(KeyValue::new("principal", principal.0.clone()));
        }
        metrics.cache.auth.add(1, &attributes);
    };
    let Some(value) = request.headers.get("authorization") else {
        count("missing", None);
        return Err(Box::new(unauthorized(
            route,
            format!("unauthorized: cache {} needs credentials", route.name),
        )));
    };
    if let Some(wait) = failures.retry_after(limit, client, Instant::now()) {
        count("limited", None);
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
    if let Some(credential) = auth::credential(value) {
        for scheme in &route.auth {
            if let AuthDecision::Allow(principal) = scheme.authenticate(&credential).await {
                count("allowed", Some(&principal));
                return Ok(Some(principal));
            }
        }
    }
    failures.refused(limit, client, Instant::now());
    count("refused", None);
    Err(Box::new(unauthorized(
        route,
        format!("unauthorized: cache {} refused the credentials", route.name),
    )))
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

/// Reads the whole body, at most `limit` bytes, within `timeout`; or the status and message to
/// refuse it with.
async fn read_body(
    body: hyper::body::Incoming,
    headers: &HeaderMap,
    limit: u64,
    timeout: Duration,
) -> Result<Bytes, (StatusCode, String)> {
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("payload too large: this cache reads request bodies of at most {limit} bytes"),
        )
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|declared| declared > limit) {
        return Err(too_large());
    }
    if body.is_end_stream() {
        return Ok(Bytes::new());
    }
    let limited = Limited::new(body, usize::try_from(limit).unwrap_or(usize::MAX));
    match tokio::time::timeout(timeout, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) if error.downcast_ref::<LengthLimitError>().is_some() => Err(too_large()),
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
fn refuse_method(routes: &RouteTable, parts: &http::request::Parts, record: &Record) -> Response {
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
        && let Some((route, rest)) = routes.route(host, parts.uri.path())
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
    match handler.upload(Arc::clone(route), request, plan, body).await {
        Ok(response) => response,
        Err(error) => failure(route, &error, "not_found", record),
    }
}

/// A request body as a stream of its data chunks, each within `idle` of the one before; an
/// error ends it.
fn streamed(body: hyper::body::Incoming, idle: Duration) -> cachedaddy_api::ByteStream {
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
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "error",
                "internal server error",
            )
        }
    }
}

/// The client's header fields; a value that is not UTF-8 is dropped.
fn headers(map: &HeaderMap) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in map {
        if let Ok(value) = std::str::from_utf8(value.as_bytes()) {
            headers.append(name.as_str(), value);
        }
    }
    headers
}

/// The request's trace id: the W3C `traceparent`'s when it has a valid one, so the access line
/// joins the caller's trace, else a new random one.
fn trace_id(headers: &HeaderMap) -> String {
    let given = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(|value| {
            let mut fields = value.split('-');
            let version = fields.next()?;
            let id = fields.next()?;
            let parent = fields.next()?;
            let flags = fields.next()?;
            let hex = |s: &str, len: usize| {
                s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            };
            (hex(version, 2)
                && version != "ff"
                && hex(id, 32)
                && id.bytes().any(|b| b != b'0')
                && hex(parent, 16)
                && hex(flags, 2))
            .then(|| id.to_owned())
        });
    given.unwrap_or_else(|| {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        // Each `RandomState` is freshly keyed, so these are unpredictable; trace ids need no more.
        let high = RandomState::new().hash_one(sequence);
        let low = RandomState::new().hash_one(sequence);
        format!("{high:016x}{low:016x}")
    })
}

/// One request's access line and metric point, written once: when its response body ends, or,
/// if the client leaves before the response head, when the request is dropped.
struct Record {
    method: String,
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
    trace_id: String,
    started: Instant,
    metrics: Arc<Metrics>,
    /// What the router or the handler did, if it said.
    outcome: Option<Outcome>,
    /// Who the cache's auth schemes allowed the request as, if it has schemes.
    principal: Option<String>,
    /// The line and the point are written.
    written: bool,
}

/// The result of a request whose client left before the response head.
const CLIENT_GONE: &str = "client_gone";

impl Drop for Record {
    fn drop(&mut self) {
        if !self.written {
            self.outcome = Some(Outcome {
                result: CLIENT_GONE,
                upstream: None,
            });
            self.finished(false);
        }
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

impl Tap for Record {
    fn sent(&mut self, len: usize) {
        self.bytes += len as u64;
    }

    fn finished(&mut self, complete: bool) {
        if std::mem::replace(&mut self.written, true) {
            return;
        }
        // HTTP/1 stops polling a body once its `Content-Length` is sent, so it never sees the
        // end: a body that sent that many bytes went out whole.
        let complete = complete || self.length.is_some_and(|length| self.bytes == length);
        let elapsed = self.started.elapsed();
        let cache = self.cache.as_ref().map(|route| route.name.as_str());
        // A handler that does not say what it did.
        let result = self.outcome.map_or("unknown", |outcome| outcome.result);
        let upstream_ms = self
            .outcome
            .and_then(|outcome| outcome.upstream)
            .map(|upstream| upstream.as_secs_f64() * 1000.0);
        info!(
            target: "cachedaddy::access",
            method = %self.method,
            host = self.host.as_deref().unwrap_or(""),
            path = %self.path,
            status = self.status,
            bytes = self.bytes,
            complete,
            duration_ms = elapsed.as_secs_f64() * 1000.0,
            cache = cache.unwrap_or(""),
            result,
            upstream_ms,
            principal = self.principal.as_deref(),
            client = %self.client,
            trace_id = %self.trace_id,
            "request"
        );
        let version = match self.version {
            Version::HTTP_09 => "0.9",
            Version::HTTP_10 => "1.0",
            Version::HTTP_2 => "2",
            Version::HTTP_3 => "3",
            _ => "1.1",
        };
        let mut attributes = vec![
            KeyValue::new("http.request.method", method_attribute(&self.method)),
            KeyValue::new("url.scheme", self.scheme),
            KeyValue::new("network.protocol.version", version),
        ];
        match self.status {
            Some(status) => {
                attributes.push(KeyValue::new(
                    "http.response.status_code",
                    i64::from(status),
                ));
                if status >= 500 {
                    attributes.push(KeyValue::new("error.type", status.to_string()));
                }
            }
            None => attributes.push(KeyValue::new("error.type", CLIENT_GONE)),
        }
        // Only routed requests name their host and cache: an unknown Host must not mint series.
        if let Some(route) = &self.cache {
            if let Some(host) = &self.host {
                attributes.push(KeyValue::new("server.address", host.clone()));
            }
            attributes.push(KeyValue::new("cache", route.name.as_str().to_owned()));
            attributes.push(KeyValue::new("ecosystem", route.ecosystem.clone()));
            let cache = &attributes[attributes.len() - 2..];
            self.metrics.cache.bytes_served.add(self.bytes, cache);
        }
        self.metrics.request(elapsed.as_secs_f64(), &attributes);
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;

    use super::{method_attribute, trace_id};

    #[test]
    fn a_valid_traceparent_gives_the_trace_id() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                .parse()
                .unwrap(),
        );
        assert_eq!(trace_id(&headers), "4bf92f3577b34da6a3ce929d0e0e4736");
    }

    #[test]
    fn otherwise_a_fresh_id_each_time() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01"
                .parse()
                .unwrap(),
        );
        let first = trace_id(&headers);
        let second = trace_id(&HeaderMap::new());
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second);
        assert_ne!(first, "0".repeat(32));
    }

    #[test]
    fn unknown_methods_are_other() {
        assert_eq!(method_attribute("GET"), "GET");
        assert_eq!(method_attribute("BREW"), "_OTHER");
    }
}
