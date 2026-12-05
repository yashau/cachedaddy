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

use bytes::Bytes;
use cachedaddy_api::{HumanDuration, Secret, UpstreamRequest, Validators};
use cachedaddy_tls::Observed;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client as Pooled;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use opentelemetry::KeyValue;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;
use tracing::Instrument as _;
use tracing::field::Empty;

use self::budget::Budgets;
use self::dial::{Dialer, Guard};
use self::ratelimit::Signal;
use super::Warned;
use super::hold::{self, Holds};
use super::hygiene::stripped;
use crate::metrics::CacheMetrics;
use crate::route::Route;
use crate::settings::{KeyExchange, Timeouts};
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
    /// A part of the object: the `Range` and the `If-Range` sent, to every hop (no `If-Range`
    /// when it is empty).
    pub(crate) range: Option<(&'a str, &'a str)>,
    /// The stats group of the request whose fetch this is ([`cachedaddy_api::Plan::group`]):
    /// the upstream bytes and errors count in it as well as in the cache.
    pub(crate) group: Option<&'a str>,
}

/// The shared client: one connection pool per distinct connect timeout and key exchange, and the
/// tokens of upstreams' bearer challenges.
pub(crate) struct Client {
    /// The roots upstreams' certificates are verified against.
    roots: Arc<rustls::RootCertStore>,
    /// Per connect timeout, redirect guard and key exchange: the pool, and a client that keeps
    /// no connection, for a resend that must go on a new one.
    pools: Mutex<HashMap<PoolKey, Pools>>,
    tokens: token::Tokens,
    metrics: CacheMetrics,
    /// Upstream origins that asked the cache to slow down (429, or 503 with `Retry-After`).
    holds: Holds,
    /// The request budgets of upstreams, in this process ([`budget`]).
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
    headers.insert(header::USER_AGENT, limits::user_agent(route));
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
        if !if_range.is_empty() {
            headers.insert(header::IF_RANGE, if_range);
        }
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
            tokens: token::Tokens::default(),
            metrics,
            holds: Holds::new(None),
            budgets: Budgets::default(),
            spent: Warned::default(),
            refused: Warned::default(),
            down: Mutex::new(HashMap::new()),
        }
    }

    /// The client, sharing its holds on upstream origins and its request budgets with the other
    /// replicas through `metadata`, rather than keeping them in this process alone.
    pub(crate) fn shared_through(self, metadata: &Arc<dyn cachedaddy_api::MetadataStore>) -> Self {
        Self {
            holds: Holds::new(Some(Arc::clone(metadata))),
            budgets: Budgets::shared(Arc::clone(metadata)),
            ..self
        }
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
    /// be reached or answers 5xx (or 404 or 410, where the protocol says so:
    /// [`cachedaddy_api::Protocol::missing_tries_next`]); the last answer or failure stands.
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

    /// As [`Client::first`], asking each upstream for `range` (a `Range` value) alone, without
    /// `If-Range`: the revalidation of an append-only document by what follows its copy.
    pub(crate) async fn first_range(
        &self,
        (route, group): (&Route, Option<&str>),
        upstreams: &[UpstreamRequest],
        validators: Option<&Validators>,
        accept_encoding: &'static str,
        range: &str,
    ) -> Result<Answer, Failure> {
        self.first_with(
            (route, group),
            upstreams,
            validators,
            &Bytes::new(),
            accept_encoding,
            (None, Some(range)),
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
        self.first_with(
            (route, group),
            upstreams,
            validators,
            body,
            accept_encoding,
            (authorization, None),
        )
        .await
    }

    /// [`Client::first_as`] and [`Client::first_range`]'s work.
    async fn first_with(
        &self,
        (route, group): (&Route, Option<&str>),
        upstreams: &[UpstreamRequest],
        validators: Option<&Validators>,
        body: &Bytes,
        accept_encoding: &'static str,
        (authorization, range): (Option<&Secret>, Option<&str>),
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
                range: range.map(|range| (range, "")),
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
                Ok(answer) => {
                    answer.status.is_server_error()
                        || (matches!(answer.status.as_u16(), 404 | 410)
                            && route.protocol.missing_tries_next(request))
                }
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
        let mut fetched: Option<(Secret, Option<Instant>)> = None;
        // None held: one for the challenge this origin sent last, so a new scope skips it too.
        if bearer.is_none()
            && scope.is_some()
            && let Some((token, until)) = self.foreseen(call.route, call.request, &home).await
        {
            bearer = Some(token.clone());
            fetched = Some((token, until));
        }
        let mut presented = bearer.is_some();
        // The challenge a token was fetched for, kept as the origin's once the upstream takes it.
        let mut answered = None;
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
                    answered = Some(challenge);
                    continue;
                }
            }
            // A token the upstream took is held for the request's scope.
            if answer.status != StatusCode::UNAUTHORIZED {
                self.took(call.route, &home, scope, fetched, answered);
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

    /// Counts an upstream call in the stats history, for the cache and the fetch's group: one
    /// request, whether it `failed` (no connection, no answer, a 5xx) or was `not_found`.
    fn called(&self, route: &Route, group: Option<&str>, failed: bool, not_found: bool) {
        self.metrics
            .stats
            .upstream_call(route.name.as_str(), group, failed, not_found);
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
                self.called(route, group, true, false);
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
                self.called(route, group, true, false);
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
        }
        let not_found = matches!(parts.status, StatusCode::NOT_FOUND | StatusCode::GONE);
        self.called(route, group, parts.status.is_server_error(), not_found);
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
}

mod body;
mod budget;
mod dial;
mod limits;
pub(crate) mod ratelimit;
mod redirect;
mod token;

pub(crate) use body::Upstream;
use redirect::{
    Origin, Unfollowed, as_redirected, follow, is_redirect, method, origin, unbracketed,
};
use token::{parse_challenge, scope_key};

#[cfg(test)]
mod kx_tests;
#[cfg(test)]
mod reuse_tests;
