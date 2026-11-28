//! The seam between the router and what serves a request: the [`Handler`] trait. The router
//! admits and classifies; a handler (the [`crate::Fetcher`]) looks up, fetches, coalesces and
//! streams.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{BoxFuture, Plan, Request, Result};

use crate::route::Route;

/// A response as a handler returns it.
pub type Response = http::Response<crate::body::Body>;

/// Serves a request the router has admitted and its protocol has classified.
///
/// **The router guarantees:** the method is one of [`cachedaddy_api::Method`]; the listener and
/// cache allowlists and the cache's auth schemes passed; `request.body` holds the whole body,
/// within the cache's `max_request_body`; `plan` is the protocol's [`cachedaddy_api::Protocol::classify`]
/// of `request`. It writes the access log line and records the request metrics once the
/// response body ends, so a handler does neither; a handler adds what it did as an [`Outcome`]
/// in the response's extensions, which the access line reports.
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
}

/// What a handler did with a request, for its access line: a response extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The cache result: `hit`, `miss`, `revalidated`, `stale`, `coalesced`, `negative`,
    /// `pass`, `synthesised` or `error`.
    pub result: &'static str,
    /// How long upstream took to answer (to its response head), if it was asked.
    pub upstream: Option<Duration>,
}
