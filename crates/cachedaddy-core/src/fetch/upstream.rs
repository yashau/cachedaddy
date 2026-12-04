//! The upstream HTTP client (R13, R22): pooled connections over rustls, timeouts, hygiene,
//! redirects followed with a hop limit and an allowlist, failover along a plan's upstreams, and a
//! protocol's bearer-token flow.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{
    Challenge, Document, Headers, HumanDuration, Method, Protocol, Secret, Stream, Token,
    UpstreamRequest, Validators,
};
use cachedaddy_tls::Observed;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use http_body::Body as _;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client as Pooled;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use opentelemetry::KeyValue;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, Sleep};
use tracing::Instrument as _;
use tracing::field::Empty;

use self::dial::{Dialer, Guard};
use super::budget::Budgets;
use super::hold::{self, Holds};
use super::hygiene::{USER_AGENT, stripped};
use super::ratelimit::{self, Cause, Signal};
use super::{Warned, attributes};
use crate::metrics::CacheMetrics;
use crate::route::Route;
use crate::settings::{KeyExchange, Timeouts, host_matches};
use crate::telemetry::{self, SPANS};

/// The most of a token endpoint's answer the core reads.
const MAX_TOKEN_ANSWER: usize = 64 * 1024;

/// Origins remembered as unreachable by forwarded requests at most; past it, the ones whose
/// time is up are forgotten.
const MAX_DOWN: usize = 1024;

/// How long an idle pooled connection is kept: shorter than upstreams keep theirs (nginx 75 s,
/// load balancers 60 s, some fronts less), so the pool seldom hands out a connection the
/// upstream is closing. The race left is covered by [`Client::exchange`]'s one resend.
const POOL_IDLE: Duration = Duration::from_secs(15);

type Connector = Stamping<Observed<HttpsConnector<Dialer>>>;

/// When a pooled connection was made: kept in its [`Connected`] extras, so a failed request
/// can tell a connection reused from the pool from one made for it.
#[derive(Debug, Clone, Copy)]
struct Born(Instant);

/// A connector whose connections carry their [`Born`].
#[derive(Debug, Clone)]
pub(crate) struct Stamping<C>(C);

impl<C> tower_service::Service<Uri> for Stamping<C>
where
    C: tower_service::Service<Uri>,
    C::Future: Send + 'static,
{
    type Response = Stamped<C::Response>;
    type Error = C::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connecting = self.0.call(uri);
        Box::pin(async move {
            let io = connecting.await?;
            Ok(Stamped {
                io,
                born: Instant::now(),
            })
        })
    }
}

/// A connection and when it was made.
#[derive(Debug)]
pub(crate) struct Stamped<T> {
    io: T,
    born: Instant,
}

impl<T: Connection> Connection for Stamped<T> {
    fn connected(&self) -> Connected {
        self.io.connected().extra(Born(self.born))
    }
}

impl<T: hyper::rt::Read + Unpin> hyper::rt::Read for Stamped<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: hyper::rt::Write + Unpin> hyper::rt::Write for Stamped<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }
}

/// An error and every cause below it, joined: hyper's own message alone ("http2 error",
/// "connection error") does not say what happened.
pub(crate) fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let more = error.to_string();
        // Some errors repeat their source's message in their own.
        if !text.ends_with(&more) {
            text.push_str(": ");
            text.push_str(&more);
        }
        cause = error.source();
    }
    text
}

/// Whether `error`, from a request sent at `sent`, failed on a connection the pool had made
/// before: one the upstream may have closed as it was handed out.
fn on_reused_connection(error: &hyper_util::client::legacy::Error, sent: Instant) -> bool {
    let Some(connected) = error.connect_info() else {
        return false;
    };
    let mut extensions = http::Extensions::new();
    connected.get_extras(&mut extensions);
    extensions
        .get::<Born>()
        .is_some_and(|Born(born)| *born < sent)
}

/// Why an upstream call gave no usable answer.
#[derive(Debug, Clone)]
pub(crate) enum Failure {
    /// The upstream could not be reached or did not answer in time: the next upstream is tried,
    /// and a stale copy may be served.
    Unreachable(String),
    /// The answer was refused: too many redirects, a redirect off the allowlist or to plain
    /// HTTP, a failed token flow. Not retried elsewhere.
    Refused(String),
    /// The upstream's origin is held ([`super::hold`]): it answered 429, or 503 with
    /// `Retry-After`, now or recently, so nothing was sent. The next upstream is tried, and a
    /// stale copy may be served; a client without one is told to come back at `until`.
    Held {
        message: String,
        until: std::time::SystemTime,
    },
}

impl Failure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unreachable(message) | Self::Refused(message) | Self::Held { message, .. } => {
                message
            }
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
    /// The URL that gave it: the last hop's, after redirects. A part of the same object is
    /// asked there (see [`Call::at`]).
    pub(crate) url: Uri,
    /// Which of the plan's upstreams gave it ([`Client::first`]).
    pub(crate) upstream: usize,
    /// The stats group of the request whose fetch this is, for the stats history.
    group: Option<String>,
    /// How long its body may go without a byte: its upstream's `read_timeout`.
    read_timeout: Duration,
    /// What the upstream's own origin said of its rate limit, on this answer or on a redirect
    /// that led to it ([`ratelimit::read`]).
    pub(crate) rate: Option<Signal>,
    /// The concurrent slot of the upstream's request budget it holds, given back with its body.
    slot: Option<OwnedSemaphorePermit>,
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
    /// The `Accept-Encoding` sent: `identity`, or for a compressible document the codings the
    /// cache stores.
    pub(crate) accept_encoding: &'static str,
    /// The client's own `Authorization`, forwarded to the upstream's own origin only (never to a
    /// redirect's), for a protocol that must ([`cachedaddy_api::Protocol::forwards_authorization`]:
    /// the Actions cache's artifact calls to GitHub's results service, R22's one exception).
    pub(crate) authorization: Option<&'a Secret>,
    /// Where to send the request instead of `request.url`, which still names the upstream's own
    /// origin (for credentials and the redirect guard): the URL an earlier answer for the same
    /// object came from, after its redirects, for a part of it.
    pub(crate) at: Option<&'a Uri>,
    /// A part of the object: the `Range` and the `If-Range` sent, to every hop.
    pub(crate) range: Option<(&'a str, &'a str)>,
    /// The stats group of the request whose fetch this is ([`cachedaddy_api::Plan::group`]):
    /// the upstream bytes and errors count in it as well as in the cache.
    pub(crate) group: Option<&'a str>,
}

/// The shared client: one connection pool per distinct connect timeout and key exchange, tokens
/// by challenge.
pub(crate) struct Client {
    /// The roots upstreams' certificates are verified against.
    roots: Arc<rustls::RootCertStore>,
    /// Per connect timeout, redirect guard and key exchange: the pool, and a client that keeps
    /// no connection, for a resend that must go on a new one.
    pools: Mutex<HashMap<PoolKey, Pools>>,
    tokens: Mutex<HashMap<String, (Secret, Instant)>>,
    metrics: CacheMetrics,
    /// Upstream origins that asked the cache to slow down (429, or 503 with `Retry-After`).
    holds: Holds,
    /// The request budgets of upstreams, in this process ([`super::budget`]).
    budgets: Budgets,
    /// Requests refused for a spent budget, warned of per cache and origin.
    spent: Warned,
    /// Redirects refused for their host, warned of per cache and host.
    refused: Warned,
    /// Origins a forwarded request (one carrying the client's own `Authorization`) could not
    /// reach, why, and until when the next such request fails at once instead of waiting on them
    /// again: the cache's `connect_timeout` after the failure.
    down: Mutex<HashMap<String, (SystemTime, String)>>,
}

/// What a pool's connections are made with: the connect timeout, for redirects to other hosts
/// what they may reach (`None`: any address), and the key exchange.
type PoolKey = (Duration, Option<Guard>, KeyExchange);

#[derive(Clone)]
struct Pools {
    pooled: Pooled<Connector, Full<Bytes>>,
    fresh: Pooled<Connector, Full<Bytes>>,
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

/// A URI's host without the brackets of an IPv6 literal: what `server.address` and the
/// origin hold.
fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
}

fn origin(uri: &Uri) -> Option<Origin> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = unbracketed(uri.host()?);
    // An IP address in its canonical form, so two spellings of one address are one origin.
    let host = host
        .parse::<std::net::IpAddr>()
        .map_or_else(|_| host.to_ascii_lowercase(), |address| address.to_string());
    Some(Origin {
        host,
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

/// The method and body the hop after a redirect of `status` sends: a 303, and a 301 or 302 of a
/// POST unless the protocol's client keeps it ([`Protocol::redirect_keeps_post`]), continue as
/// a GET without a body.
fn as_redirected(call: &Call<'_>, status: StatusCode, verb: &mut http::Method, body: &mut Bytes) {
    let status = status.as_u16();
    let historical = matches!(status, 301 | 302)
        && *verb == http::Method::POST
        && !call.route.protocol.redirect_keeps_post(call.request);
    if status == 303 || historical {
        *verb = http::Method::GET;
        *body = Bytes::new();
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
    let suffix = &route.fetch.user_agent_suffix;
    let agent = if suffix.is_empty() {
        HeaderValue::from_static(USER_AGENT)
    } else {
        // Checked when the configuration is read.
        HeaderValue::from_str(&format!("{USER_AGENT} {suffix}"))
            .unwrap_or(HeaderValue::from_static(USER_AGENT))
    };
    headers.insert(header::USER_AGENT, agent);
    // The stored bytes are the upstream's bytes: `identity` for every object but a compressible
    // document, which the cache stores in the coding the upstream chose.
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static(extra.accept_encoding),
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
    if let Some((range, if_range)) = extra.range
        && let (Ok(range), Ok(if_range)) = (
            HeaderValue::from_str(range),
            HeaderValue::from_str(if_range),
        )
    {
        headers.insert(header::RANGE, range);
        headers.insert(header::IF_RANGE, if_range);
    }
    if let Some(authorization) = extra.authorization
        && let Ok(mut value) = HeaderValue::from_str(authorization.expose())
    {
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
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
/// own host, one of `fetch.redirect_hosts` or one of the protocol's for this upstream
/// ([`Protocol::redirect_hosts`]).
fn follow(
    uri: &Uri,
    here: &Origin,
    home: &Origin,
    location: &str,
    fetch: &crate::settings::Fetch,
    protocol_hosts: &[String],
) -> Result<Uri, Unfollowed> {
    let next = resolve(uri, location).ok_or_else(|| {
        Unfollowed::Refused(format!("a redirect to an unreadable location {location:?}"))
    })?;
    let target = origin(&next)
        .ok_or_else(|| Unfollowed::Refused(format!("a redirect to a non-HTTP URL {location:?}")))?;
    if here.scheme == "https" && target.scheme != "https" {
        return Err(Unfollowed::Refused(format!(
            "a redirect from HTTPS to plain HTTP ({next})"
        )));
    }
    if target.host != home.host
        && !fetch.redirect_allowed(&target.host)
        && !host_matches(protocol_hosts, &target.host)
    {
        return Err(Unfollowed::Host(target.host));
    }
    Ok(next)
}

/// Why a redirect is not followed.
#[derive(Debug)]
enum Unfollowed {
    /// An unreadable or non-HTTP location, or a downgrade to plain HTTP.
    Refused(String),
    /// To a host that is neither the upstream's own, nor in `fetch.redirect_hosts`, nor one of
    /// the protocol's for the upstream: one the operator may mean to allow.
    Host(String),
}

/// The key a token is held under for a [`Protocol::token_scope`]: the cache, the upstream's
/// origin and the scope.
fn scope_key(route: &Route, home: &Origin, scope: &str) -> String {
    format!(
        "{}\n{}://{}:{}\n{scope}",
        route.name, home.scheme, home.host, home.port
    )
}

/// What a hop sends besides the protocol's fields.
struct Extra<'a> {
    /// Send the cache's configured credentials.
    credentials: bool,
    validators: Option<&'a Validators>,
    bearer: Option<&'a Secret>,
    /// A protocol's own `Authorization` value, for a token request.
    authorization: Option<&'a Secret>,
    /// The `Accept-Encoding` sent.
    accept_encoding: &'static str,
    /// The `Range` and `If-Range` of a part.
    range: Option<(&'a str, &'a str)>,
    /// The stats group the exchange counts in, besides the cache.
    group: Option<&'a str>,
}

impl Client {
    /// A client verifying upstream TLS against `roots`, or the Mozilla roots built in.
    pub(crate) fn new(metrics: CacheMetrics, roots: Option<rustls::RootCertStore>) -> Self {
        let roots = roots.unwrap_or_else(|| {
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
        });
        Self {
            roots: Arc::new(roots),
            pools: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            metrics,
            holds: Holds::new(None),
            budgets: Budgets::default(),
            spent: Warned::default(),
            refused: Warned::default(),
            down: Mutex::new(HashMap::new()),
        }
    }

    /// The client, keeping its holds on upstream origins in `holds` (shared through the
    /// metadata store) rather than in this process alone.
    pub(crate) fn with_holds(self, holds: Holds) -> Self {
        Self { holds, ..self }
    }

    fn pools(&self, connect_timeout: Duration, guard: Option<Guard>, kx: KeyExchange) -> Pools {
        let mut pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        pools
            .entry((connect_timeout, guard.clone(), kx))
            .or_insert_with(|| {
                let http = Dialer::new(connect_timeout, guard.map(Arc::new));
                let tls = cachedaddy_tls::client_builder_with(cachedaddy_tls::provider(kx), kx)
                    .with_root_certificates(Arc::clone(&self.roots))
                    .with_no_client_auth();
                let https = Stamping(Observed::new(
                    hyper_rustls::HttpsConnectorBuilder::new()
                        .with_tls_config(tls)
                        .https_or_http()
                        .enable_all_versions()
                        .wrap_connector(http),
                    "upstream",
                    kx,
                ));
                let build = |max_idle| {
                    Pooled::builder(TokioExecutor::new())
                        .pool_idle_timeout(POOL_IDLE)
                        .pool_max_idle_per_host(max_idle)
                        .pool_timer(TokioTimer::new())
                        .timer(TokioTimer::new())
                        .build(https.clone())
                };
                Pools {
                    pooled: build(usize::MAX),
                    fresh: build(0),
                }
            })
            .clone()
    }

    /// Sends the plan's upstream requests in order until one answers, moving on when one cannot
    /// be reached or answers 5xx; the last answer or failure stands.
    pub(crate) async fn first(
        &self,
        (route, group): (&Route, Option<&str>),
        upstreams: &[UpstreamRequest],
        validators: Option<&Validators>,
        body: &Bytes,
        accept_encoding: &'static str,
    ) -> Result<Answer, Failure> {
        self.first_as(
            (route, group),
            upstreams,
            validators,
            body,
            accept_encoding,
            None,
        )
        .await
    }

    /// As [`Client::first`], sending `authorization` (the client's own) to each upstream's own
    /// origin.
    pub(crate) async fn first_as(
        &self,
        (route, group): (&Route, Option<&str>),
        upstreams: &[UpstreamRequest],
        validators: Option<&Validators>,
        body: &Bytes,
        accept_encoding: &'static str,
        authorization: Option<&Secret>,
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
                accept_encoding,
                authorization,
                at: None,
                range: None,
                group,
            };
            let mut answer = if authorization.is_some() {
                self.forward(call).await
            } else {
                self.held_send(call).await
            };
            if let Ok(answer) = &mut answer {
                answer.upstream = i;
            }
            let retry = match &answer {
                Ok(answer) => answer.status.is_server_error(),
                Err(Failure::Unreachable(_) | Failure::Held { .. }) => true,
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

    /// [`Client::send`] for a request carrying the client's own credential (the Actions cache's
    /// artifact calls). Its answer speaks for that client alone, so a 429 or a 503 is passed
    /// back as it is, never a hold on the origin for every client, and holds others started do
    /// not apply to it. An origin it cannot reach fails the forwarded requests after it at once,
    /// for the cache's `connect_timeout`, rather than each waiting out the same timeouts.
    async fn forward(&self, call: Call<'_>) -> Result<Answer, Failure> {
        let origin = hold::origin(&call.request.url);
        let now = SystemTime::now();
        if let Some(origin) = &origin {
            let mut down = self.down.lock().unwrap_or_else(PoisonError::into_inner);
            match down.get(origin) {
                Some((until, reason)) if *until > now => {
                    return Err(Failure::Held {
                        message: format!(
                            "{origin} could not be reached a moment ago ({reason}); it is not \
                             asked again until it may have recovered"
                        ),
                        until: *until,
                    });
                }
                Some(_) => {
                    down.remove(origin);
                }
                None => {}
            }
        }
        let answer = self.send(call).await;
        if let (Err(Failure::Unreachable(reason)), Some(origin)) = (&answer, origin) {
            let until = SystemTime::now() + call.route.fetch.connect_timeout.0;
            let mut down = self.down.lock().unwrap_or_else(PoisonError::into_inner);
            if down.len() >= MAX_DOWN {
                down.retain(|_, (until, _)| *until > now);
            }
            down.insert(origin, (until, reason.clone()));
        }
        answer
    }

    /// [`Client::send`], unless the request's origin is held: then nothing is sent. An answer
    /// that asks the cache to slow down (429, or 503 with `Retry-After`) holds the origin, and is
    /// a [`Failure::Held`] rather than an answer.
    pub(crate) async fn held_send(&self, call: Call<'_>) -> Result<Answer, Failure> {
        let Some(origin) = hold::origin(&call.request.url) else {
            return self.send(call).await;
        };
        if let Some(until) = self.holds.held(&origin).await {
            tracing::debug!(cache = %call.route.name, %origin, "the upstream is held; not asking it");
            return Err(Failure::Held {
                message: format!("{origin} asked the cache to slow down; held for now"),
                until,
            });
        }
        let slot = self.spend(call, &origin).await?;
        let mut answer = self.send(call).await?;
        answer.slot = slot;
        let now = std::time::SystemTime::now();
        let asked = answer
            .headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        if let Some(signal) = &answer.rate {
            self.metrics.upstream.remaining.record(
                signal.remaining,
                &[
                    KeyValue::new("cache", call.route.name.as_str().to_owned()),
                    KeyValue::new("origin", origin.clone()),
                    KeyValue::new("source", "headers"),
                ],
            );
        }
        let Some((hold, cause)) = ratelimit::hold(
            answer.status,
            asked,
            answer.rate.as_ref(),
            now,
            &call.route.fetch,
        ) else {
            return Ok(answer);
        };
        let until = now + hold;
        if self.holds.hold(&origin, until).await {
            let remaining = answer.rate.map(|signal| signal.remaining);
            let field = answer.rate.map_or("", |signal| signal.field);
            match cause {
                Cause::Status => tracing::warn!(
                    cache = %call.route.name,
                    %origin,
                    status = answer.status.as_u16(),
                    retry_after = asked.unwrap_or(""),
                    remaining,
                    hold = ?hold,
                    "the upstream asked the cache to slow down; holding it: stale copies are served and misses answered 503 until then"
                ),
                Cause::Headers => tracing::warn!(
                    cache = %call.route.name,
                    %origin,
                    status = answer.status.as_u16(),
                    field,
                    hold = ?hold,
                    "the upstream says its rate limit is spent; holding it until the limit resets: stale copies are served and misses answered 503 until then"
                ),
            }
            self.metrics.upstream.holds.add(
                1,
                &[
                    KeyValue::new("cache", call.route.name.as_str().to_owned()),
                    KeyValue::new("origin", origin.clone()),
                    KeyValue::new("status", i64::from(answer.status.as_u16())),
                    KeyValue::new("cause", cause.name()),
                ],
            );
        }
        match cause {
            // The answer stands; the requests after it wait for the reset.
            Cause::Headers => Ok(answer),
            Cause::Status => Err(Failure::Held {
                message: format!("{origin} answered {}", answer.status),
                until,
            }),
        }
    }

    /// Takes the request's share of its upstream's request budget, if it has one: the cache's
    /// `fetch.upstreams` budget for it, else, unless the cache's credentials go with it, the
    /// protocol's. A budget spent past `fetch.budget_wait` is a [`Failure::Held`] until it has
    /// room again, warned of at most once a minute per cache and origin.
    async fn spend(
        &self,
        call: Call<'_>,
        origin: &str,
    ) -> Result<Option<OwnedSemaphorePermit>, Failure> {
        let fetch = &call.route.fetch;
        let budget = match fetch.budget(&call.request.url) {
            Some(configured) => configured.budget(origin),
            None if !fetch.headers.is_empty()
                && call.route.protocol.upstream_credentials(call.request) =>
            {
                None
            }
            None => call.route.protocol.upstream_budget(call.request),
        };
        let Some(budget) = budget else {
            return Ok(None);
        };
        let labels = || {
            [
                KeyValue::new("cache", call.route.name.as_str().to_owned()),
                KeyValue::new("origin", origin.to_owned()),
            ]
        };
        match self.budgets.take(&budget, fetch.budget_wait.0).await {
            Ok(taken) => {
                if let Some(left) = taken.left {
                    let [cache, origin] = labels();
                    self.metrics.upstream.remaining.record(
                        u64::from(left),
                        &[cache, origin, KeyValue::new("source", "budget")],
                    );
                }
                Ok(taken.slot)
            }
            Err(wait) => {
                self.metrics.upstream.budget_spent.add(1, &labels());
                if let Some(suppressed) = self.spent.due(call.route.name.as_str(), origin) {
                    tracing::warn!(
                        cache = %call.route.name,
                        %origin,
                        scope = %budget.scope,
                        wait = ?wait,
                        suppressed,
                        "the upstream's request budget is spent; not asking it until it has room: stale copies are served and misses answered 503 until then"
                    );
                }
                Err(Failure::Held {
                    message: format!("the cache's request budget for {origin} is spent"),
                    until: std::time::SystemTime::now() + wait,
                })
            }
        }
    }

    /// A redirect from `from` to `host` was refused for its host: counted, and warned of at
    /// most once a minute per cache and host, naming the setting that would allow it. The
    /// client's 502 says it too, but clients rarely show a body (zypper: "temporarily
    /// unaccessible"), so without this an operator would see nothing on the server.
    fn redirect_refused(&self, route: &Route, from: &Uri, host: &str) {
        self.metrics
            .upstream
            .redirects_refused
            .add(1, &attributes(route));
        let Some(suppressed) = self.refused.due(route.name.as_str(), host) else {
            return;
        };
        tracing::warn!(
            cache = %route.name,
            host,
            from = from.host().unwrap_or_default(),
            suppressed,
            "a redirect to a host this cache may not reach was refused (the client got 502); \
             add the host to the cache's fetch.redirect_hosts to follow it"
        );
    }

    /// One logical request: redirects followed, a bearer challenge answered once.
    #[expect(
        clippy::too_many_lines,
        reason = "one loop over redirects and the token flow, read in one place"
    )]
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
        let protocol_hosts = call.route.protocol.redirect_hosts(call.request);
        // The protocol's fields of the last answer on the upstream's own origin that redirected,
        // carried onto an answer from another host ([`Protocol::redirect_fields`]).
        let carry = call.route.protocol.redirect_fields(call.request);
        let mut carried: Vec<(HeaderName, HeaderValue)> = Vec::new();
        let mut uri = call.at.cloned().unwrap_or(first);
        let mut verb = method(call.request.method);
        let mut body = call.body.clone();
        let mut hops = 0;
        // A token already held for the request's scope is tried first, saving the challenge's
        // round trip; one the upstream rejects is dropped and the challenge answered.
        let scope = call
            .route
            .protocol
            .token_scope(call.request)
            .map(|scope| scope_key(call.route, &home, &scope));
        let mut bearer: Option<Secret> = scope.as_deref().and_then(|key| self.held(key));
        let mut presented = bearer.is_some();
        let mut fetched: Option<(Secret, Option<Instant>)> = None;
        let mut challenged = false;
        let mut rate: Option<Signal> = None;
        loop {
            let here = origin(&uri)
                .ok_or_else(|| Failure::Refused(format!("not an http or https URL: {uri}")))?;
            let own = here == home;
            let extra = Extra {
                credentials: own && call.route.protocol.upstream_credentials(call.request),
                validators: if own { call.validators } else { None },
                bearer: if own { bearer.as_ref() } else { None },
                authorization: if own { call.authorization } else { None },
                accept_encoding: call.accept_encoding,
                range: call.range,
                group: call.group,
            };
            // A redirect to another host may reach no private address (SSRF): checked by the
            // pool's dialer after resolution, on the addresses it connects to.
            let guarded = here.host != home.host;
            let mut answer = self
                .hop(
                    call.route,
                    call.request,
                    &verb,
                    &uri,
                    &body,
                    &extra,
                    guarded,
                )
                .await?;
            // What the upstream's own origin says of its rate limit, on any of its answers.
            if own && let Some(signal) = ratelimit::read(&answer.headers, SystemTime::now()) {
                rate = Some(signal);
            }
            if is_redirect(answer.status)
                && let Some(location) = answer
                    .headers
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
            {
                if own && !carry.is_empty() {
                    carried = carry
                        .iter()
                        .filter_map(|name| {
                            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
                            let value = answer.headers.get(&name)?.clone();
                            Some((name, value))
                        })
                        .collect();
                }
                hops += 1;
                if hops > fetch.max_redirects {
                    return Err(Failure::Refused(format!(
                        "more than {} redirects from {}",
                        fetch.max_redirects, call.request.url
                    )));
                }
                uri = match follow(&uri, &here, &home, location, fetch, protocol_hosts) {
                    Ok(next) => next,
                    Err(Unfollowed::Refused(message)) => return Err(Failure::Refused(message)),
                    Err(Unfollowed::Host(host)) => {
                        self.redirect_refused(call.route, &uri, &host);
                        return Err(Failure::Refused(format!(
                            "a redirect to {host}, which is neither in this cache's \
                             fetch.redirect_hosts nor one of its protocol's hosts for this \
                             upstream"
                        )));
                    }
                };
                as_redirected(&call, answer.status, &mut verb, &mut body);
                continue;
            }
            if answer.status == StatusCode::UNAUTHORIZED && own && !challenged {
                challenged = true;
                // A held token that was refused (revoked, or its scope guessed wrong) is not
                // offered again, and the challenge gets a fresh one.
                let fresh = std::mem::take(&mut presented);
                if fresh && let Some(key) = &scope {
                    self.tokens().remove(key);
                }
                if let Some(challenge) = answer
                    .headers
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_challenge)
                    && let Some((token, until)) = self
                        .token(call.route, call.request, &challenge, fresh)
                        .await
                        .map_err(|failure| {
                            Failure::Refused(format!(
                                "the upstream's token flow failed: {}",
                                failure.message()
                            ))
                        })?
                {
                    bearer = Some(token.clone());
                    fetched = Some((token, until));
                    continue;
                }
            }
            // A token the upstream took is held for the request's scope.
            if answer.status != StatusCode::UNAUTHORIZED
                && let (Some(key), Some((token, Some(until)))) = (scope, fetched)
            {
                self.tokens().insert(key, (token, until));
            }
            if !own {
                for (name, value) in carried {
                    if !answer.headers.contains_key(&name) {
                        answer.headers.insert(name, value);
                    }
                }
            }
            answer.elapsed = started.elapsed();
            answer.rate = rate;
            return Ok(answer);
        }
    }

    fn tokens(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Secret, Instant)>> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts an upstream call that failed (no connection, no answer, a 5xx) in the stats
    /// history, for the cache and the fetch's group.
    fn failed(&self, route: &Route, group: Option<&str>) {
        self.metrics
            .stats
            .upstream(route.name.as_str(), group, 0, true);
    }

    /// One HTTP exchange, to the response head; `guarded` for a redirect to another host.
    #[expect(
        clippy::too_many_arguments,
        reason = "one hop's every part, from two callers"
    )]
    async fn hop(
        &self,
        route: &Route,
        request: &UpstreamRequest,
        verb: &http::Method,
        uri: &Uri,
        body: &Bytes,
        extra: &Extra<'_>,
        guarded: bool,
    ) -> Result<Answer, Failure> {
        // The query is left out: a signed URL's carries its signature.
        let url = format!(
            "{}://{}{}",
            uri.scheme_str().unwrap_or("http"),
            uri.authority().map_or("", |a| a.as_str()),
            uri.path()
        );
        let span = tracing::info_span!(
            target: SPANS,
            "upstream",
            otel.name = verb.as_str(),
            otel.kind = "client",
            otel.status_message = Empty,
            http.request.method = verb.as_str(),
            url.full = url,
            server.address = uri.host().map(unbracketed),
            server.port = uri.port_u16(),
            http.response.status_code = Empty,
            error.type = Empty,
            cachedaddy.cache = route.name.as_str(),
        );
        let mut headers = outgoing_headers(route, request, extra);
        // Only to the upstream's own origin, as its credentials, and only when configured.
        if route.fetch.trace_context
            && extra.credentials
            && let Some(value) = telemetry::traceparent(&span)
            && let Ok(value) = HeaderValue::from_str(&value)
        {
            headers.insert(HeaderName::from_static("traceparent"), value);
        }
        let mut outgoing = http::Request::new(Full::new(body.clone()));
        *outgoing.method_mut() = verb.clone();
        *outgoing.uri_mut() = uri.clone();
        *outgoing.headers_mut() = headers;
        // The upstream's own timeouts and key exchange (`fetch.upstreams`), also for its
        // redirects.
        let timeouts = route.fetch.timeouts(&request.url);
        let kx = route.fetch.key_exchange(&request.url);
        let answer = self
            .exchange(route, outgoing, guarded, extra.group, (timeouts, kx))
            .instrument(span.clone())
            .await;
        match &answer {
            Ok(answer) => {
                span.record("http.response.status_code", answer.status.as_u16());
                if answer.status.is_server_error() {
                    span.record("error.type", answer.status.as_u16().to_string());
                    span.record("otel.status_message", format!("answered {}", answer.status));
                }
            }
            Err(failure) => {
                span.record("error.type", "request");
                span.record("otel.status_message", failure.message());
            }
        }
        answer
    }

    /// Sends one request and waits for its head, within `timeouts`, recording its
    /// duration unless it is a 200, whose body ends it.
    ///
    /// A GET or HEAD that fails on a connection reused from the pool, before any of a response
    /// arrived, is sent once more on a new connection: a pool cannot tell a connection the
    /// upstream is just closing (an idle timeout, a GOAWAY) from a live one, and no answer was
    /// lost. hyper-util resends a request only if it was never written; this covers one that was.
    #[expect(
        clippy::too_many_lines,
        reason = "one exchange, its resend and its metrics, read in one place"
    )]
    async fn exchange(
        &self,
        route: &Route,
        outgoing: http::Request<Full<Bytes>>,
        guarded: bool,
        group: Option<&str>,
        (timeouts, kx): (Timeouts, KeyExchange),
    ) -> Result<Answer, Failure> {
        let duration = &self.metrics.upstream.client_duration;
        let verb = outgoing.method().clone();
        let uri = outgoing.uri().clone();
        let resend = matches!(verb, http::Method::GET | http::Method::HEAD).then(|| {
            let mut again = http::Request::new(outgoing.body().clone());
            *again.method_mut() = verb.clone();
            *again.uri_mut() = uri.clone();
            *again.headers_mut() = outgoing.headers().clone();
            again
        });

        let mut attributes = vec![
            KeyValue::new("http.request.method", verb.as_str().to_owned()),
            KeyValue::new("url.scheme", uri.scheme_str().unwrap_or("").to_owned()),
            KeyValue::new(
                "server.address",
                uri.host().map_or("", unbracketed).to_owned(),
            ),
            KeyValue::new("cache", route.name.as_str().to_owned()),
            KeyValue::new("ecosystem", route.ecosystem.clone()),
        ];
        if let Some(port) = uri.port_u16() {
            attributes.push(KeyValue::new("server.port", i64::from(port)));
        }
        let fetch = &route.fetch;
        let started = Instant::now();
        let deadline = started + timeouts.response;
        let guard = guarded.then(|| Guard {
            allowed: fetch.redirect_private.clone(),
            nat64: fetch.nat64_prefixes.clone(),
        });
        let pools = self.pools(timeouts.connect, guard, kx);
        let mut sent = tokio::time::timeout_at(deadline, pools.pooled.request(outgoing)).await;
        if let (Ok(Err(error)), Some(again)) = (&sent, resend)
            && !error.is_connect()
            && on_reused_connection(error, started)
        {
            tracing::info!(cache = %route.name, upstream = %uri, error = chain(error), "a reused upstream connection failed before an answer; sending once more on a new one");
            sent = tokio::time::timeout_at(deadline, pools.fresh.request(again)).await;
        }
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                let kind = if error.is_connect() {
                    "connect"
                } else {
                    "request"
                };
                attributes.push(KeyValue::new("error.type", kind));
                duration.record(started.elapsed().as_secs_f64(), &attributes);
                self.failed(route, group);
                let cause = chain(&error);
                let message = format!("{} {uri}: {kind} failed: {cause}", verb.as_str());
                // The guard refused every address: no network fault, so not retried elsewhere.
                return Err(if dial::refused(&error) {
                    Failure::Refused(message)
                } else {
                    Failure::Unreachable(message)
                });
            }
            Err(_) => {
                attributes.push(KeyValue::new("error.type", "timeout"));
                duration.record(started.elapsed().as_secs_f64(), &attributes);
                self.failed(route, group);
                return Err(Failure::Unreachable(format!(
                    "{} {uri}: no response within {}",
                    verb.as_str(),
                    HumanDuration(timeouts.response)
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
            self.failed(route, group);
        }
        // An answer other than 200 or 206 is a redirect, a challenge or a status: its duration
        // ends at its head. A 200's (or a part's) ends with its body.
        let recorded = !matches!(parts.status, StatusCode::OK | StatusCode::PARTIAL_CONTENT);
        if recorded {
            duration.record(started.elapsed().as_secs_f64(), &attributes);
        }
        Ok(Answer {
            status: parts.status,
            headers: parts.headers,
            body,
            started,
            attributes,
            recorded,
            elapsed: started.elapsed(),
            url: uri,
            upstream: 0,
            group: group.map(str::to_owned),
            read_timeout: timeouts.read,
            rate: None,
            slot: None,
        })
    }

    /// The token for `challenge` to `upstream`, and until when it is held: from the cache of
    /// tokens (unless `fresh`) or the protocol's token flow; `None` if the protocol does not
    /// answer this challenge.
    async fn token(
        &self,
        route: &Route,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
        fresh: bool,
    ) -> Result<Option<(Secret, Option<Instant>)>, Failure> {
        let protocol: &dyn Protocol = route.protocol.as_ref();
        let Some(token_request) = protocol.token_request(upstream, challenge) else {
            return Ok(None);
        };
        let key = format!("{}\n{:?}", route.name, challenge.params);
        if !fresh
            && let Some((token, until)) = self
                .tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
            && *until > Instant::now()
        {
            return Ok(Some((token.clone(), Some(*until))));
        }
        let request = &token_request.request;
        let uri: Uri = request.url.parse().map_err(|_| {
            Failure::Refused(format!("a token URL that is not one: {}", request.url))
        })?;
        let Some(realm) = origin(&uri) else {
            return Err(Failure::Refused(format!(
                "a token URL that is not http or https: {}",
                request.url
            )));
        };
        // The realm is the upstream's to choose: one on another host reaches no private
        // address unless `fetch.redirect_private` allows it, as a redirect would (SSRF).
        let guarded = upstream
            .url
            .parse::<Uri>()
            .ok()
            .and_then(|uri| origin(&uri))
            .is_none_or(|home| home.host != realm.host);
        let extra = Extra {
            credentials: token_request.credentials,
            validators: None,
            bearer: None,
            authorization: token_request.authorization.as_ref(),
            accept_encoding: "identity",
            range: None,
            // A token is the cache's, whichever request needed it.
            group: None,
        };
        let answer = self
            .hop(
                route,
                request,
                &method(request.method),
                &uri,
                &Bytes::new(),
                &extra,
                guarded,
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
        let body = answer
            .read_whole(MAX_TOKEN_ANSWER, &self.metrics)
            .await
            .map_err(|error| Failure::Unreachable(format!("the token answer: {error}")))?;
        let Token { value, expires_in } = protocol
            .token(Document { headers, body })
            .map_err(|error| Failure::Refused(format!("the token answer: {error}")))?;
        // Kept until a tenth of its life (at most a minute) before it lapses.
        let until = expires_in.and_then(|lifetime| {
            let margin = (lifetime / 10).min(Duration::from_secs(60));
            Instant::now().checked_add(lifetime.saturating_sub(margin))
        });
        if let Some(until) = until {
            self.tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, (value.clone(), until));
        }
        Ok(Some((value, until)))
    }

    /// The token held for a scope key, if it has not lapsed.
    fn held(&self, key: &str) -> Option<Secret> {
        let tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        let (token, until) = tokens.get(key)?;
        (*until > Instant::now()).then(|| token.clone())
    }
}

impl Answer {
    /// The body as a stream of chunks: each must arrive within its upstream's `read_timeout`; received bytes
    /// are counted; the call's duration is recorded when it ends.
    pub(crate) fn into_stream(self, metrics: &CacheMetrics) -> Upstream {
        let read_timeout = self.read_timeout;
        // The cache, for the stats history: the fourth attribute (see `exchange`).
        let cache = self
            .attributes
            .get(3)
            .map_or_else(String::new, |kv| kv.value.as_str().into_owned());
        Upstream {
            cache,
            group: self.group,
            bytes: 0,
            counted: false,
            body: self.body,
            read_timeout,
            sleep: Box::pin(tokio::time::sleep(read_timeout)),
            metrics: metrics.clone(),
            attributes: self.attributes,
            started: self.started,
            recorded: self.recorded,
            done: false,
            limit: None,
            slot: self.slot,
        }
    }

    /// The whole body, refused past `limit` bytes.
    pub(crate) async fn read_whole(
        self,
        limit: usize,
        metrics: &CacheMetrics,
    ) -> io::Result<Bytes> {
        let mut stream = self.into_stream(metrics);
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
    /// The cache the body is fetched for.
    cache: String,
    /// The stats group of the request whose fetch it is.
    group: Option<String>,
    /// The body's bytes so far.
    bytes: u64,
    /// The stats history has its bytes.
    counted: bool,
    body: Incoming,
    read_timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    metrics: CacheMetrics,
    attributes: Vec<KeyValue>,
    started: Instant,
    recorded: bool,
    done: bool,
    /// The bytes the reader takes, if it stops before the body's end ([`Upstream::up_to`]).
    limit: Option<u64>,
    /// The concurrent slot of the upstream's request budget, given back at the body's end.
    slot: Option<OwnedSemaphorePermit>,
}

impl Upstream {
    /// The body read only to its first `limit` bytes: a chunk running past them is cut there, the
    /// bytes past them are not counted as received, and the call ends as a success when they
    /// are in. For the first answer of a parts fetch, the whole object's `200`, of which only
    /// the first part is used: the rest is asked by range, so what arrived of it with the
    /// part's last bytes (up to the HTTP client's read buffer, a few hundred KiB) is dropped.
    pub(crate) fn up_to(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        if self.bytes >= limit {
            self.end(None);
        }
        self
    }

    /// The reader has all it asked for: the call ends as a success, though its body may run
    /// on (a part read to its length before the body's end was polled, or the first answer of
    /// a parts fetch, which is read only to its part's end). Dropped without this before its
    /// end, the call counts as cancelled.
    pub(crate) fn finished(&mut self) {
        self.end(None);
    }

    fn end(&mut self, error: Option<&'static str>) {
        self.done = true;
        self.slot = None;
        if !std::mem::replace(&mut self.counted, true) {
            // A body nobody reads any more is no upstream failure.
            let failed = error.is_some_and(|kind| kind != "cancelled");
            self.metrics
                .stats
                .upstream(&self.cache, self.group.as_deref(), self.bytes, failed);
        }
        if self.recorded {
            return;
        }
        self.recorded = true;
        if let Some(kind) = error {
            self.attributes.push(KeyValue::new("error.type", kind));
        }
        self.metrics
            .upstream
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
                    let Ok(mut data) = frame.into_data() else {
                        // Trailers carry nothing stored.
                        continue;
                    };
                    let deadline = Instant::now() + this.read_timeout;
                    this.sleep.as_mut().reset(deadline);
                    if let Some(limit) = this.limit {
                        let room = limit.saturating_sub(this.bytes);
                        if data.len() as u64 > room {
                            data.truncate(usize::try_from(room).unwrap_or(usize::MAX));
                        }
                    }
                    this.metrics
                        .upstream
                        .upstream_bytes
                        .add(data.len() as u64, &this.attributes[3..5]);
                    this.bytes += data.len() as u64;
                    if this.limit.is_some_and(|limit| this.bytes >= limit) {
                        this.end(None);
                    }
                    return Poll::Ready(Some(Ok(data)));
                }
                Poll::Ready(Some(Err(error))) => {
                    this.end(Some("body"));
                    return Poll::Ready(Some(Err(io::Error::other(format!(
                        "the upstream body failed: {}",
                        chain(&error)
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

mod dial;

#[cfg(test)]
mod kx_tests;
#[cfg(test)]
mod reuse_tests;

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
        let check = |location: &str| {
            follow(&base, &home, &home, location, &fetch, &[]).map(|u| u.to_string())
        };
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
        let protocol = ["blobs.example".to_owned(), "*.storage.example".to_owned()];
        for (location, allowed) in [
            ("https://blobs.example/x", true),
            ("https://eu.storage.example/x", true),
            ("https://elsewhere.example/", false),
        ] {
            assert_eq!(
                follow(&base, &home, &home, location, &fetch, &protocol).is_ok(),
                allowed,
                "{location}: the protocol's hosts are merged with fetch.redirect_hosts"
            );
        }
        assert!(check("ftp://registry.example/b").is_err());
        let plain: Uri = "http://registry.example/a".parse().unwrap();
        let here = origin(&plain).unwrap();
        assert!(
            follow(
                &plain,
                &here,
                &home,
                "https://registry.example/b",
                &fetch,
                &[]
            )
            .is_ok(),
            "an upgrade"
        );
    }

    #[test]
    fn an_ipv6_upstream_is_one_origin_however_its_address_is_spelled() {
        let base: Uri = "http://[2001:DB8:0::1]:8080/a".parse().unwrap();
        let home = origin(&base).unwrap();
        assert_eq!(home.host, "2001:db8::1");
        let fetch = Fetch {
            redirect_hosts: vec!["2001:db8::2".to_owned()],
            ..Fetch::default()
        };
        let check = |location: &str| follow(&base, &home, &home, location, &fetch, &[]).is_ok();
        assert!(check("http://[2001:db8::1]:8080/b"), "the same host");
        assert!(check("/b"), "a path on the same host");
        assert!(
            check("http://[2001:db8:0:0::2]/b"),
            "a redirect_hosts address"
        );
        assert!(!check("http://[2001:db8::3]/b"), "another address");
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
