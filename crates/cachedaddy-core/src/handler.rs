//! The seam between the router and what serves a request: the [`Handler`] trait. The router
//! admits and classifies; a handler looks up, fetches, coalesces and streams. Until the fetcher
//! exists, [`PlanStub`] answers every request with its plan.

use std::fmt::{self, Write as _};
use std::sync::Arc;

use cachedaddy_api::{BoxFuture, Class, Plan, Request, Result};
use http::{HeaderValue, StatusCode, header};

use crate::body::Body;
use crate::route::Route;

/// A response as a handler returns it.
pub type Response = http::Response<Body>;

/// Serves a request the router has admitted and its protocol has classified.
///
/// **The router guarantees:** the method is one of [`cachedaddy_api::Method`]; the listener and
/// cache allowlists and the cache's auth schemes passed; `request.body` holds the whole body,
/// within the cache's `max_request_body`; `plan` is the protocol's [`cachedaddy_api::Protocol::classify`]
/// of `request`. It writes the access log line and records the request metrics once the
/// response body ends, so a handler does neither.
///
/// **A handler must:** stream bodies ([`Body::stream`]), never collect one (R24); return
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

/// The handler until the fetcher arrives: `501 Not Implemented`, with the plan as text, so the
/// routing and classification can be seen end to end. Nothing is fetched.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlanStub;

impl Handler for PlanStub {
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        let text = describe(&route, &request, &plan);
        Box::pin(async move {
            let mut response = Response::new(Body::full(text));
            *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Ok(response)
        })
    }
}

fn describe(route: &Route, request: &Request, plan: &Plan) -> String {
    let class = match plan.class {
        Class::Immutable => "immutable".to_owned(),
        Class::Mutable { ttl } => format!("mutable, ttl {}s", ttl.as_secs()),
        Class::Synthesised => "synthesised".to_owned(),
        Class::PassThrough => "pass-through".to_owned(),
        Class::Write => "write".to_owned(),
    };
    let mut text = String::from("not served yet: this build routes and classifies only\n");
    let _ = writeln!(text, "cache: {}", route.name);
    let _ = writeln!(text, "ecosystem: {}", route.ecosystem);
    let _ = writeln!(text, "path: {}", request.path);
    let _ = writeln!(text, "base_url: {}", request.base_url);
    let _ = writeln!(text, "body: {} bytes", request.body.len());
    let _ = writeln!(text, "key: {}", plan.key);
    let _ = writeln!(text, "class: {class}");
    for upstream in &plan.upstreams {
        let _ = writeln!(text, "upstream: {:?} {}", upstream.method, upstream.url);
    }
    if let Some(digest) = &plan.expected_digest {
        let _ = writeln!(text, "expected digest: {digest}");
    }
    text
}
