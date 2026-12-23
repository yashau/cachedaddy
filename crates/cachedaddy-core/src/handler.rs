//! The seam between the router and what serves a request: the [`Handler`] trait. The router
//! admits and classifies; a handler (the [`crate::Fetcher`]) looks up, fetches, coalesces and
//! streams.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{BoxFuture, ByteStream, Plan, Request, Result};

use crate::route::Route;

/// A response as a handler returns it.
pub type Response = http::Response<crate::body::Body>;

/// Serves a request the router has admitted and its protocol has classified.
///
/// **The router guarantees:** the method is one of [`cachedaddy_api::Method`]; the listener and
/// cache allowlists and the cache's auth schemes passed; `request.body` holds the whole body,
/// within the cache's `max_request_body`; `plan` is the protocol's [`cachedaddy_api::Protocol::classify`]
/// of `request`. It writes the access log line and records the request metrics once the
/// response body ends, so a handler does neither; a handler says what it did in the body's
/// [`Note`] ([`crate::Body::note_mut`]), which the access line reports.
///
/// **A handler must:** stream bodies ([`crate::Body::stream`]), never collect one (R24); return
/// [`cachedaddy_api::Error`] for failures it does not answer itself, which the router maps to
/// 404, 400, 401, 503 or 500.
pub trait Handler: Send + Sync + fmt::Debug + 'static {
    /// Serves one request for the cache `route`.
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>>;

    /// Serves a request whose body is streamed ([`cachedaddy_api::Protocol::streams_body`]): an
    /// Actions cache upload. As [`Handler::serve`], except that `request.body` is empty and the
    /// body arrives as `body`, any size, each chunk within the listener's `body_timeout`. The
    /// default refuses.
    fn upload(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        body: ByteStream,
    ) -> BoxFuture<'static, Result<Response>> {
        let _ = (route, request, plan, body);
        Box::pin(std::future::ready(Err(cachedaddy_api::Error::Unsupported(
            "this handler takes no uploads".to_owned(),
        ))))
    }

    /// Resolves once the work the handler runs apart from its requests is done: for the
    /// [`crate::Fetcher`], every fetch in flight, including those whose clients have left or
    /// already have every byte, run to its commit. A shutdown waits for it within the grace
    /// period, once every connection has finished (so no new work starts). None by default.
    fn idle(&self) -> BoxFuture<'static, ()> {
        Box::pin(std::future::ready(()))
    }

    /// Stops that work at once and resolves when it has stopped, storing nothing half done: a
    /// shutdown calls it when the grace period runs out. Returns how many pieces of work it
    /// stopped.
    fn abort(&self) -> BoxFuture<'static, usize> {
        Box::pin(std::future::ready(0))
    }
}

/// What the router and a handler say about a response, for its access line and the router's
/// error wording: carried in its body ([`crate::Body::note`]), not in `http`'s extensions, which
/// allocate a map and a box for each value on every response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Note {
    /// What was done with the request; a response without one is logged `unknown`.
    pub outcome: Option<Outcome>,
    /// The entry a cached answer is about.
    pub served: Option<Served>,
    /// What the cache's minimum release age did, if anything.
    pub min_age: Option<MinAgeNote>,
    /// How the request went upstream, for the response's `Cache-Status`; `None` when it was
    /// served from storage or the cache answered it itself.
    pub(crate) forward: Option<Forward>,
    /// Its head already carries `Cache-Status: cachedaddy; hit`: it is an entry's shared head
    /// ([`crate::cache_status`]).
    pub(crate) hit_field: bool,
    /// The stats group a write counts under, known only once its job token or signed URL is
    /// verified (the Actions cache's repository); a plan's group is the router's already.
    pub(crate) group: Option<String>,
    /// The response is the upstream's own answer, or a write's answer the protocol worded
    /// itself ([`cachedaddy_api::Protocol::write_answer`]), which the protocol's error wording
    /// ([`cachedaddy_api::Protocol::error_document`]) leaves alone.
    pub(crate) verbatim: bool,
    /// Why the cache answered a 5xx, for its access line's `error`: the message it answered
    /// with. `None` for every other answer, so a hit allocates nothing for it; upstream's own 5xx
    /// passed on is named by the access line from its `Cache-Status` status.
    pub(crate) error: Option<Arc<str>>,
}

/// The entry a cached answer is about, for its access line (`key`, `fetched_at_ms`,
/// `stale_fetched_at_ms`). Two requests for one path can be two entries
/// (an npm packument's abbreviated and full forms, each alias of a rewritten document), and a
/// miss can be a first fetch or the refetch of a stale entry: the line says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// The entry's key within its cache.
    pub key: String,
    /// When the entry served was fetched; `None` for one being fetched now.
    pub fetched_at: Option<SystemTime>,
    /// When the stale entry a fetch revalidated was fetched; `None` for a first fetch.
    pub stale_fetched_at: Option<SystemTime>,
}

/// How a fetcher forwarded a request, for the response's `Cache-Status` field (RFC 9211; the
/// docs, *Response headers*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Forward {
    /// Why it went upstream (`fwd`).
    pub(crate) reason: Fwd,
    /// What the next hop (upstream, or the replica fetching it) last answered (`fwd-status`);
    /// `None` when this process did not ask (it waited for another replica's commit).
    pub(crate) status: Option<http::StatusCode>,
    /// The answer is stored (`stored`): committed before its head was written. Never for one
    /// streamed while it is fetched, whose body may still fail to verify or to be stored.
    pub(crate) stored: bool,
    /// It was served from another request's fetch (`collapsed`): a fetch in flight it joined,
    /// here or on another replica.
    pub(crate) collapsed: bool,
}

impl Forward {
    /// Forwarded for `reason`, answered `status`, not stored.
    pub(crate) const fn unstored(reason: Fwd, status: http::StatusCode) -> Self {
        Self {
            reason,
            status: Some(status),
            stored: false,
            collapsed: false,
        }
    }

    /// The same, stored if `stored`.
    #[must_use]
    pub(crate) const fn stored(self, stored: bool) -> Self {
        Self { stored, ..self }
    }

    /// The same, collapsed too if `collapsed`.
    #[must_use]
    pub(crate) const fn collapsed(self, collapsed: bool) -> Self {
        Self {
            collapsed: self.collapsed || collapsed,
            ..self
        }
    }
}

/// Why a request went upstream: RFC 9211's `fwd` values the cache uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fwd {
    /// Nothing stored for it (`uri-miss`).
    UriMiss,
    /// A stored copy past its freshness (`stale`).
    Stale,
    /// A path the cache never stores (`bypass`).
    Bypass,
}

impl Fwd {
    /// Its token.
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::UriMiss => "uri-miss",
            Self::Stale => "stale",
            Self::Bypass => "bypass",
        }
    }
}

/// What a cache's minimum release age did with a request, for its access line (`min_age`,
/// `min_age_held`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinAgeNote {
    /// `filtered` (a listing served without its held versions) or `withheld` (refused, as a
    /// held artefact or a listing naming only a held version).
    pub decision: &'static str,
    /// How many versions it held back.
    pub held: usize,
}

/// What a handler did with a request, for its access line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The cache result: `hit`, `miss`, `revalidated`, `stale`, `coalesced`, `negative`,
    /// `pass`, `synthesised`, `filtered`, `withheld` or `error`. The router sets its own for the
    /// requests it answers itself (see the docs, *Observability*); a response without one is
    /// logged `unknown`.
    pub result: &'static str,
    /// How long upstream took to answer (to its response head), if it was asked.
    pub upstream: Option<Duration>,
}
