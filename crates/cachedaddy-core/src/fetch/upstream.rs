//! The upstream HTTP client (R13, R22): pooled connections over rustls, timeouts, hygiene,
//! redirects followed with a hop limit and an allowlist, failover along a plan's upstreams, and a
//! protocol's bearer-token flow.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{
    Challenge, Document, Headers, Method, Protocol, Secret, Stream, Token, UpstreamRequest,
    Validators,
};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use http_body::Body as _;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client as Pooled;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use opentelemetry::KeyValue;
use tokio::time::{Instant, Sleep};

use super::hygiene::{USER_AGENT, stripped};
use crate::metrics::CacheMetrics;
use crate::route::Route;

/// The most of a token endpoint's answer the core reads.
const MAX_TOKEN_ANSWER: usize = 64 * 1024;

/// How long an idle pooled connection is kept.
const POOL_IDLE: Duration = Duration::from_secs(90);

type Connector = HttpsConnector<HttpConnector>;

/// Why an upstream call gave no usable answer.
#[derive(Debug, Clone)]
pub(crate) enum Failure {
    /// The upstream could not be reached or did not answer in time: the next upstream is tried,
    /// and a stale copy may be served.
    Unreachable(String),
    /// The answer was refused: too many redirects, a redirect off the allowlist or to plain
    /// HTTP, a failed token flow. Not retried elsewhere.
    Refused(String),
}

impl Failure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unreachable(message) | Self::Refused(message) => message,
        }
    }
}

/// An upstream's answer, its body not yet read.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    body: Incoming,
    /// When the call (its last hop) started, for its duration.
    started: Instant,
    /// The duration metric's attributes, for the body's end.
    attributes: Vec<KeyValue>,
    /// Whether its duration is already recorded (at the head, for an answer other than 200).
    recorded: bool,
    /// From the first request to this answer's head, redirects and token flow included.
    pub(crate) elapsed: Duration,
}

/// One logical upstream request: what to send and with what.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Call<'a> {
    pub(crate) route: &'a Route,
    pub(crate) request: &'a UpstreamRequest,
    /// Validators for a revalidation, sent to the upstream's own origin.
    pub(crate) validators: Option<&'a Validators>,
    /// A body to send (a pass-through POST); empty for none.
    pub(crate) body: &'a Bytes,
}

/// The shared client: one connection pool per distinct connect timeout, tokens by challenge.
pub(crate) struct Client {
    tls: rustls::ClientConfig,
    pools: Mutex<HashMap<Duration, Pooled<Connector, Full<Bytes>>>>,
    tokens: Mutex<HashMap<String, (Secret, Instant)>>,
    metrics: CacheMetrics,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

/// The origin of a URL: scheme, host and port, compared to decide where credentials go.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

fn origin(uri: &Uri) -> Option<Origin> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = uri.host()?.trim_start_matches('[').trim_end_matches(']');
    Some(Origin {
        host: host.to_ascii_lowercase(),
        port: uri.port_u16().unwrap_or(default),
        scheme,
    })
}

/// `location` resolved against `base` (RFC 3986, enough for redirects: absolute, scheme-relative,
/// absolute-path and relative-path references).
fn resolve(base: &Uri, location: &str) -> Option<Uri> {
    if location.contains("://") {
        return location.parse().ok();
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?.as_str();
    let text = if let Some(rest) = location.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        let path = base.path();
        let dir = &path[..=path.rfind('/').unwrap_or(0)];
        format!("{scheme}://{authority}{dir}{location}")
    };
    text.parse().ok()
}

/// The first challenge of a `WWW-Authenticate` value.
pub(crate) fn parse_challenge(value: &str) -> Option<Challenge> {
    let value = value.trim();
    let (scheme, mut rest) = value.split_once(' ').unwrap_or((value, ""));
    if scheme.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    loop {
        rest = rest.trim_start_matches([' ', ',']);
        if rest.is_empty() {
            break;
        }
        let (name, after) = rest.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = None;
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '"' => {
                        end = Some(i + 1);
                        break;
                    }
                    c => value.push(c),
                }
            }
            (value, &quoted[end?..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_owned(), &after[end..])
        };
        // A second challenge starts here (`, Basic realm=...`): only the first is read.
        if name.contains(' ') {
            break;
        }
        params.push((name, value));
        rest = after;
    }
    Some(Challenge {
        scheme: scheme.to_ascii_lowercase(),
        params,
    })
}

fn method(method: Method) -> http::Method {
    match method {
        Method::Get => http::Method::GET,
        Method::Head => http::Method::HEAD,
        Method::Post => http::Method::POST,
        Method::Put => http::Method::PUT,
    }
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// The fields of one hop: the protocol's, less what hygiene strips, then the core's own.
fn outgoing_headers(route: &Route, request: &UpstreamRequest, extra: &Extra<'_>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in request.headers.iter() {
        if stripped(name) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.append(name, value);
        }
    }
    headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
    // The stored bytes are the upstream's bytes; asking for no encoding keeps them the bytes
    // every client gets.
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    if extra.credentials {
        for (name, value) in &route.fetch.headers {
            if let (Ok(name), Ok(mut value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value.expose()),
            ) {
                value.set_sensitive(true);
                headers.insert(name, value);
            }
        }
    }
    if let Some(validators) = extra.validators {
        if let Some(etag) = validators
            .etag
            .as_deref()
            .and_then(|v| HeaderValue::from_str(v).ok())
        {
            headers.insert(header::IF_NONE_MATCH, etag);
        }
        if let Some(date) = validators
            .last_modified
            .as_deref()
            .and_then(|v| HeaderValue::from_str(v).ok())
        {
            headers.insert(header::IF_MODIFIED_SINCE, date);
        }
    }
    if let Some(token) = extra.bearer
        && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
    {
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }
    headers
}

/// Where a redirect from `uri` (of origin `here`, on a request to `home`) to `location` leads,
/// if it may be followed: an HTTP or HTTPS URL, never from HTTPS to plain HTTP, on the upstream's
/// own host or one of `fetch.redirect_hosts`.
fn follow(
    uri: &Uri,
    here: &Origin,
    home: &Origin,
    location: &str,
    fetch: &crate::settings::Fetch,
) -> Result<Uri, Failure> {
    let next = resolve(uri, location).ok_or_else(|| {
        Failure::Refused(format!("a redirect to an unreadable location {location:?}"))
    })?;
    let target = origin(&next)
        .ok_or_else(|| Failure::Refused(format!("a redirect to a non-HTTP URL {location:?}")))?;
    if here.scheme == "https" && target.scheme != "https" {
        return Err(Failure::Refused(format!(
            "a redirect from HTTPS to plain HTTP ({next})"
        )));
    }
    if target.host != home.host && !fetch.redirect_allowed(&target.host) {
        return Err(Failure::Refused(format!(
            "a redirect to {}, which is not in this cache's fetch.redirect_hosts",
            target.host
        )));
    }
    Ok(next)
}

/// What a hop sends besides the protocol's fields.
struct Extra<'a> {
    /// Send the cache's configured credentials.
    credentials: bool,
    validators: Option<&'a Validators>,
    bearer: Option<&'a Secret>,
}

impl Client {
    /// A client verifying upstream TLS against `roots`, or the Mozilla roots built in.
    pub(crate) fn new(metrics: CacheMetrics, roots: Option<rustls::RootCertStore>) -> Self {
        let roots = roots.unwrap_or_else(|| {
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
        });
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Self {
            tls,
            pools: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            metrics,
        }
    }

    fn pool(&self, connect_timeout: Duration) -> Pooled<Connector, Full<Bytes>> {
        let mut pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        pools
            .entry(connect_timeout)
            .or_insert_with(|| {
                let mut http = HttpConnector::new();
                http.enforce_http(false);
                http.set_nodelay(true);
                http.set_connect_timeout(Some(connect_timeout));
                let https = hyper_rustls::HttpsConnectorBuilder::new()
                    .with_tls_config(self.tls.clone())
                    .https_or_http()
                    .enable_all_versions()
                    .wrap_connector(http);
                Pooled::builder(TokioExecutor::new())
                    .pool_idle_timeout(POOL_IDLE)
                    .pool_timer(TokioTimer::new())
                    .timer(TokioTimer::new())
                    .build(https)
            })
            .clone()
    }

    /// Sends the plan's upstream requests in order until one answers, moving on when one cannot
    /// be reached or answers 5xx; the last answer or failure stands.
    pub(crate) async fn first(
        &self,
        route: &Route,
        upstreams: &[UpstreamRequest],
        validators: Option<&Validators>,
        body: &Bytes,
    ) -> Result<Answer, Failure> {
        let mut last = Err(Failure::Refused(
            "the protocol named no upstream for this request".to_owned(),
        ));
        for (i, request) in upstreams.iter().enumerate() {
            let call = Call {
                route,
                request,
                validators,
                body,
            };
            let answer = self.send(call).await;
            let retry = match &answer {
                Ok(answer) => answer.status.is_server_error(),
                Err(Failure::Unreachable(_)) => true,
                Err(Failure::Refused(_)) => false,
            };
            if !retry || i + 1 == upstreams.len() {
                return answer;
            }
            if let Err(failure) = &answer {
                tracing::warn!(cache = %route.name, upstream = %request.url, error = failure.message(), "upstream failed; trying the next");
            }
            last = answer;
        }
        last
    }

    /// One logical request: redirects followed, a bearer challenge answered once.
    pub(crate) async fn send(&self, call: Call<'_>) -> Result<Answer, Failure> {
        let started = Instant::now();
        let first: Uri = call
            .request
            .url
            .parse()
            .map_err(|_| Failure::Refused(format!("not a URL: {}", call.request.url)))?;
        let home = origin(&first).ok_or_else(|| {
            Failure::Refused(format!("not an http or https URL: {}", call.request.url))
        })?;
        let fetch = &call.route.fetch;
        let mut uri = first;
        let mut verb = method(call.request.method);
        let mut body = call.body.clone();
        let mut hops = 0;
        let mut bearer: Option<Secret> = None;
        let mut challenged = false;
        loop {
            let here = origin(&uri)
                .ok_or_else(|| Failure::Refused(format!("not an http or https URL: {uri}")))?;
            let own = here == home;
            let extra = Extra {
                credentials: own,
                validators: if own { call.validators } else { None },
                bearer: if own { bearer.as_ref() } else { None },
            };
            let mut answer = self
                .hop(call.route, call.request, &verb, &uri, &body, &extra)
                .await?;
            if is_redirect(answer.status)
                && let Some(location) = answer
                    .headers
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
            {
                hops += 1;
                if hops > fetch.max_redirects {
                    return Err(Failure::Refused(format!(
                        "more than {} redirects from {}",
                        fetch.max_redirects, call.request.url
                    )));
                }
                let next = follow(&uri, &here, &home, location, fetch)?;
                let status = answer.status.as_u16();
                if status == 303 || (matches!(status, 301 | 302) && verb == http::Method::POST) {
                    verb = http::Method::GET;
                    body = Bytes::new();
                }
                uri = next;
                continue;
            }
            if answer.status == StatusCode::UNAUTHORIZED && own && !challenged {
                challenged = true;
                if let Some(challenge) = answer
                    .headers
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_challenge)
                    && let Some(token) =
                        self.token(call.route, &challenge)
                            .await
                            .map_err(|failure| {
                                Failure::Refused(format!(
                                    "the upstream's token flow failed: {}",
                                    failure.message()
                                ))
                            })?
                {
                    bearer = Some(token);
                    continue;
                }
            }
            answer.elapsed = started.elapsed();
            return Ok(answer);
        }
    }

    /// One HTTP exchange, to the response head.
    async fn hop(
        &self,
        route: &Route,
        request: &UpstreamRequest,
        verb: &http::Method,
        uri: &Uri,
        body: &Bytes,
        extra: &Extra<'_>,
    ) -> Result<Answer, Failure> {
        let mut outgoing = http::Request::new(Full::new(body.clone()));
        *outgoing.method_mut() = verb.clone();
        *outgoing.uri_mut() = uri.clone();
        *outgoing.headers_mut() = outgoing_headers(route, request, extra);
        self.exchange(route, outgoing).await
    }

    /// Sends one request and waits for its head, within the cache's timeouts, recording its
    /// duration unless it is a 200, whose body ends it.
    async fn exchange(
        &self,
        route: &Route,
        outgoing: http::Request<Full<Bytes>>,
    ) -> Result<Answer, Failure> {
        let verb = outgoing.method().clone();
        let uri = outgoing.uri().clone();

        let mut attributes = vec![
            KeyValue::new("http.request.method", verb.as_str().to_owned()),
            KeyValue::new("url.scheme", uri.scheme_str().unwrap_or("").to_owned()),
            KeyValue::new("server.address", uri.host().unwrap_or("").to_owned()),
            KeyValue::new("cache", route.name.as_str().to_owned()),
            KeyValue::new("ecosystem", route.ecosystem.clone()),
        ];
        if let Some(port) = uri.port_u16() {
            attributes.push(KeyValue::new("server.port", i64::from(port)));
        }
        let fetch = &route.fetch;
        let started = Instant::now();
        let pool = self.pool(fetch.connect_timeout.0);
        let sent = tokio::time::timeout(fetch.response_timeout.0, pool.request(outgoing)).await;
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                let kind = if error.is_connect() {
                    "connect"
                } else {
                    "request"
                };
                attributes.push(KeyValue::new("error.type", kind));
                self.metrics
                    .client_duration
                    .record(started.elapsed().as_secs_f64(), &attributes);
                let cause = std::error::Error::source(&error)
                    .map_or_else(|| error.to_string(), ToString::to_string);
                return Err(Failure::Unreachable(format!(
                    "{} {uri}: {kind} failed: {cause}",
                    verb.as_str()
                )));
            }
            Err(_) => {
                attributes.push(KeyValue::new("error.type", "timeout"));
                self.metrics
                    .client_duration
                    .record(started.elapsed().as_secs_f64(), &attributes);
                return Err(Failure::Unreachable(format!(
                    "{} {uri}: no response within {}",
                    verb.as_str(),
                    fetch.response_timeout
                )));
            }
        };
        let (parts, body) = response.into_parts();
        attributes.push(KeyValue::new(
            "http.response.status_code",
            i64::from(parts.status.as_u16()),
        ));
        if parts.status.is_server_error() {
            attributes.push(KeyValue::new(
                "error.type",
                parts.status.as_u16().to_string(),
            ));
        }
        // An answer other than 200 is a redirect, a challenge or a status: its duration ends at
        // its head. A 200's ends with its body.
        let recorded = parts.status != StatusCode::OK;
        if recorded {
            self.metrics
                .client_duration
                .record(started.elapsed().as_secs_f64(), &attributes);
        }
        Ok(Answer {
            status: parts.status,
            headers: parts.headers,
            body,
            started,
            attributes,
            recorded,
            elapsed: started.elapsed(),
        })
    }

    /// The token for `challenge`, from the cache of tokens or the protocol's token flow; `None`
    /// if the protocol does not answer this challenge.
    async fn token(&self, route: &Route, challenge: &Challenge) -> Result<Option<Secret>, Failure> {
        let protocol: &dyn Protocol = route.protocol.as_ref();
        let Some(token_request) = protocol.token_request(challenge) else {
            return Ok(None);
        };
        let key = format!("{}\n{:?}", route.name, challenge.params);
        if let Some((token, until)) = self
            .tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            && *until > Instant::now()
        {
            return Ok(Some(token.clone()));
        }
        let request = &token_request.request;
        let uri: Uri = request.url.parse().map_err(|_| {
            Failure::Refused(format!("a token URL that is not one: {}", request.url))
        })?;
        if origin(&uri).is_none() {
            return Err(Failure::Refused(format!(
                "a token URL that is not http or https: {}",
                request.url
            )));
        }
        let extra = Extra {
            credentials: token_request.credentials,
            validators: None,
            bearer: None,
        };
        let answer = self
            .hop(
                route,
                request,
                &method(request.method),
                &uri,
                &Bytes::new(),
                &extra,
            )
            .await?;
        if answer.status != StatusCode::OK {
            return Err(Failure::Refused(format!(
                "the token endpoint answered {}",
                answer.status
            )));
        }
        let mut headers = Headers::new();
        for (name, value) in &answer.headers {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        let read_timeout = route.fetch.read_timeout.0;
        let body = answer
            .read_whole(MAX_TOKEN_ANSWER, read_timeout, &self.metrics)
            .await
            .map_err(|error| Failure::Unreachable(format!("the token answer: {error}")))?;
        let Token { value, expires_in } = protocol
            .token(Document { headers, body })
            .map_err(|error| Failure::Refused(format!("the token answer: {error}")))?;
        if let Some(lifetime) = expires_in {
            // Kept until a tenth of its life (at most a minute) before it lapses.
            let margin = (lifetime / 10).min(Duration::from_secs(60));
            if let Some(until) = Instant::now().checked_add(lifetime.saturating_sub(margin)) {
                self.tokens
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key, (value.clone(), until));
            }
        }
        Ok(Some(value))
    }
}

impl Answer {
    /// The body as a stream of chunks: each must arrive within `read_timeout`; received bytes
    /// are counted; the call's duration is recorded when it ends.
    pub(crate) fn into_stream(self, read_timeout: Duration, metrics: &CacheMetrics) -> Upstream {
        Upstream {
            body: self.body,
            read_timeout,
            sleep: Box::pin(tokio::time::sleep(read_timeout)),
            metrics: metrics.clone(),
            attributes: self.attributes,
            started: self.started,
            recorded: self.recorded,
            done: false,
        }
    }

    /// The whole body, refused past `limit` bytes.
    pub(crate) async fn read_whole(
        self,
        limit: usize,
        read_timeout: Duration,
        metrics: &CacheMetrics,
    ) -> io::Result<Bytes> {
        let mut stream = self.into_stream(read_timeout, metrics);
        let mut all = BytesMut::new();
        while let Some(chunk) = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
        {
            let chunk = chunk?;
            if all.len() + chunk.len() > limit {
                return Err(io::Error::other(format!(
                    "the answer is longer than {limit} bytes"
                )));
            }
            all.extend_from_slice(&chunk);
        }
        Ok(all.freeze())
    }
}

/// An upstream body as a stream of chunks.
pub(crate) struct Upstream {
    body: Incoming,
    read_timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    metrics: CacheMetrics,
    attributes: Vec<KeyValue>,
    started: Instant,
    recorded: bool,
    done: bool,
}

impl Upstream {
    fn end(&mut self, error: Option<&'static str>) {
        self.done = true;
        if self.recorded {
            return;
        }
        self.recorded = true;
        if let Some(kind) = error {
            self.attributes.push(KeyValue::new("error.type", kind));
        }
        self.metrics
            .client_duration
            .record(self.started.elapsed().as_secs_f64(), &self.attributes);
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.end(Some("cancelled"));
    }
}

impl Stream for Upstream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    let Ok(data) = frame.into_data() else {
                        // Trailers carry nothing stored.
                        continue;
                    };
                    let deadline = Instant::now() + this.read_timeout;
                    this.sleep.as_mut().reset(deadline);
                    this.metrics
                        .upstream_bytes
                        .add(data.len() as u64, &this.attributes[3..5]);
                    return Poll::Ready(Some(Ok(data)));
                }
                Poll::Ready(Some(Err(error))) => {
                    this.end(Some("body"));
                    return Poll::Ready(Some(Err(io::Error::other(format!(
                        "the upstream body failed: {error}"
                    )))));
                }
                Poll::Ready(None) => {
                    this.end(None);
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    if this.sleep.as_mut().poll(cx).is_ready() {
                        this.end(Some("timeout"));
                        return Poll::Ready(Some(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "the upstream body sent nothing for {}s",
                                this.read_timeout.as_secs_f64()
                            ),
                        ))));
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use http::Uri;

    use super::{follow, origin, parse_challenge, resolve};
    use crate::settings::Fetch;

    #[test]
    fn redirects_stay_on_https_and_on_allowed_hosts() {
        let fetch = Fetch {
            redirect_hosts: vec!["*.cdn.example".to_owned()],
            ..Fetch::default()
        };
        let base: Uri = "https://registry.example/a".parse().unwrap();
        let home = origin(&base).unwrap();
        let check =
            |location: &str| follow(&base, &home, &home, location, &fetch).map(|u| u.to_string());
        assert_eq!(check("/b").unwrap(), "https://registry.example/b");
        assert_eq!(
            check("https://x.cdn.example/blob").unwrap(),
            "https://x.cdn.example/blob"
        );
        assert!(check("http://registry.example/b").is_err(), "a downgrade");
        assert!(
            check("https://cdn.example/blob").is_err(),
            "the apex is not below itself"
        );
        assert!(check("https://elsewhere.example/").is_err());
        assert!(check("ftp://registry.example/b").is_err());
        let plain: Uri = "http://registry.example/a".parse().unwrap();
        let here = origin(&plain).unwrap();
        assert!(
            follow(&plain, &here, &home, "https://registry.example/b", &fetch).is_ok(),
            "an upgrade"
        );
    }

    #[test]
    fn redirect_locations_resolve() {
        let base: Uri = "https://a.example/x/y?q=1".parse().unwrap();
        for (location, expected) in [
            ("https://b.example/z", "https://b.example/z"),
            ("//c.example/z", "https://c.example/z"),
            ("/z?w=2", "https://a.example/z?w=2"),
            ("z", "https://a.example/x/z"),
        ] {
            assert_eq!(resolve(&base, location).unwrap().to_string(), expected);
        }
    }

    #[test]
    fn bearer_challenges_parse() {
        let challenge = parse_challenge(
            r#"Bearer realm="https://auth.example/token",service="registry.example",scope="repository:a/b:pull""#,
        )
        .unwrap();
        assert_eq!(challenge.scheme, "bearer");
        assert_eq!(challenge.param("realm"), Some("https://auth.example/token"));
        assert_eq!(challenge.param("Scope"), Some("repository:a/b:pull"));
        let quoted = parse_challenge(r#"Bearer realm="a\"b", error=invalid_token"#).unwrap();
        assert_eq!(quoted.param("realm"), Some("a\"b"));
        assert_eq!(quoted.param("error"), Some("invalid_token"));
        assert!(parse_challenge("").is_none());
    }
}
