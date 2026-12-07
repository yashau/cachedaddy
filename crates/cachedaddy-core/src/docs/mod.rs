//! The documents a deployment serves about itself (the docs, *Self-description*), generated
//! from the live configuration on every request, so a reload changes them at once:
//!
//! - `/llms.txt` on the client listeners, in the llmstxt.org format: what the host serves, each
//!   cache with its URL, its clients' settings and what credentials it needs ([`llms_txt`]);
//! - `/openapi.json`, `OpenAPI` 3.1: on a client listener the host's caches in summary
//!   ([`client_openapi`]), on the admin listener the admin API ([`admin_openapi`]);
//! - `/openapi`: the same document as a page rendered here, with no script ([`page`]).
//!
//! A cache that answers one of these paths itself keeps it: the documents are served only where
//! no cache on the host would. Each document describes the caches the request may use: those
//! its address may reach and, for a cache with client authentication, whose credentials it
//! brought or whose `anonymous_from` it is in.

mod html;
mod llms;
mod openapi;
pub(crate) mod schema;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use bytes::Bytes;
use cachedaddy_api::{AuthDecision, ClientBase, Description, Headers, Method, Request};
use http::{HeaderValue, StatusCode, header};
use tokio::time::Instant;

use crate::auth::{self, Failures};
use crate::body::Body;
use crate::handler::{Outcome, Response};
use crate::net::allowed;
use crate::route::{Authority, Route, RouteTable};
use crate::settings::{AuthFailures, Docs};

pub use html::page;
pub use llms::llms_txt;
pub use openapi::{admin_openapi, client_openapi};

/// The project's home, linked from the documents.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// The published documentation site, ending in `/`: a page's source
/// `docs/src/content/docs/<path>.mdx` is served at `{DOCS_SITE}<path>/` (the docs, *Self-description*).
pub const DOCS_SITE: &str = "https://docs.cachedaddy.dev/";

/// The URL of the documentation's page at `path`: the path of its source below
/// `docs/src/content/docs` without `.mdx` (`ecosystems/npm`), optionally followed by an anchor
/// (`ecosystems/npm#clients`). Every page is at a directory URL, with the trailing `/` the site
/// would otherwise redirect to; `index` (or a `<dir>/index`) is its directory's URL.
#[must_use]
pub fn docs_page(path: &str) -> String {
    let (page, anchor) = path
        .split_once('#')
        .map_or((path, None), |(p, a)| (p, Some(a)));
    let page = page.trim_matches('/');
    let page = if page == "index" {
        ""
    } else {
        page.strip_suffix("/index").unwrap_or(page)
    };
    let mut url = String::from(DOCS_SITE);
    if !page.is_empty() {
        url.push_str(page);
        url.push('/');
    }
    if let Some(anchor) = anchor {
        url.push('#');
        url.push_str(anchor);
    }
    url
}

/// One of the documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doc {
    /// `/llms.txt`.
    Llms,
    /// `/openapi.json`.
    Spec,
    /// `/openapi`.
    Page,
}

impl Doc {
    /// The document at `path`, if it is one.
    pub(crate) fn at(path: &str) -> Option<Self> {
        match path {
            "/llms.txt" => Some(Self::Llms),
            "/openapi.json" => Some(Self::Spec),
            "/openapi" => Some(Self::Page),
            _ => None,
        }
    }

    /// Whether `docs` turns it on.
    pub(crate) fn on(self, docs: Docs) -> bool {
        match self {
            Self::Llms => docs.llms_txt,
            Self::Spec | Self::Page => docs.openapi,
        }
    }
}

/// How the request may use a cache a document shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The cache needs no credentials.
    Open,
    /// The cache needs credentials, but not from the request's address (`anonymous_from`).
    Anonymous,
    /// The cache needs credentials: the request brought ones it takes, or the document is
    /// rendered for every cache ([`View::everything`]).
    Credentials,
}

/// One cache a document shows.
#[derive(Debug, Clone)]
pub struct Shown {
    /// The cache.
    pub route: Arc<Route>,
    /// How the request may use it.
    pub access: Access,
}

impl Shown {
    /// How clients reach it at `authority`, and its other names on the same port.
    fn bases(&self, scheme: &str, authority: &Authority) -> (ClientBase, Vec<ClientBase>) {
        let prefix = self.route.path_prefix.as_str();
        let here = ClientBase::new(scheme, &authority.to_string(), prefix);
        let aliases = self
            .route
            .hosts
            .iter()
            .filter(|host| host.as_str() != authority.host())
            .map(|host| {
                ClientBase::new(
                    scheme,
                    &authority.with_host(host.as_str()).to_string(),
                    prefix,
                )
            })
            .collect();
        (here, aliases)
    }

    /// How its protocol describes it at `base`.
    fn describe(&self, base: &ClientBase) -> Description {
        self.route.protocol.describe(base)
    }
}

/// What a document describes: the host as the request named it and the caches it may use.
#[derive(Debug, Clone)]
pub struct View {
    /// `http` or `https`, as the request came (or as a trusted proxy said).
    pub scheme: String,
    /// The host and port as the request named them, normalised.
    pub authority: Authority,
    /// The caches shown, by path prefix.
    pub caches: Vec<Shown>,
    /// Whether caches on the host were left out because they need credentials the request did
    /// not bring.
    pub withheld: bool,
    /// Which documents are served, for the links between them.
    pub docs: Docs,
}

impl View {
    /// Every cache on the authority's host, as a client every one of them admits sees it.
    #[must_use]
    pub fn everything(routes: &RouteTable, scheme: &str, authority: Authority) -> Self {
        let caches = routes
            .on_host(authority.host())
            .iter()
            .map(|route| Shown {
                route: Arc::clone(route),
                access: if route.auth.is_empty() {
                    Access::Open
                } else {
                    Access::Credentials
                },
            })
            .collect();
        Self::new(scheme, authority, caches, false, routes.docs())
    }

    fn new(
        scheme: &str,
        authority: Authority,
        mut caches: Vec<Shown>,
        withheld: bool,
        docs: Docs,
    ) -> Self {
        caches.sort_by(|a, b| {
            (a.route.path_prefix.as_str(), a.route.name.as_str())
                .cmp(&(b.route.path_prefix.as_str(), b.route.name.as_str()))
        });
        Self {
            scheme: scheme.to_owned(),
            authority,
            caches,
            withheld,
            docs,
        }
    }

    /// The host's URL, without a trailing `/`.
    #[must_use]
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }
}

/// Whether a cache on `host` and the listener configured at `listener` answers `path` itself: its
/// protocol classifies a plain `GET` of it. The documents are served only where none does.
pub(crate) fn owned(
    routes: &RouteTable,
    listener: SocketAddr,
    host: &str,
    path: &str,
    base: &str,
) -> bool {
    let Some((route, rest)) = routes.route(listener, host, path) else {
        return false;
    };
    let request = Request {
        method: Method::Get,
        path: rest.to_owned(),
        query: None,
        headers: Headers::default(),
        base_url: base.to_owned(),
        body: Bytes::new(),
    };
    route.protocol.classify(&request).is_ok()
}

/// What a client listener needs to answer one of the documents.
pub(crate) struct Asked<'a> {
    pub(crate) doc: Doc,
    pub(crate) routes: &'a RouteTable,
    /// The listener's configured address: only its caches are described.
    pub(crate) listener: SocketAddr,
    pub(crate) scheme: &'a str,
    pub(crate) authority: Authority,
    pub(crate) client: IpAddr,
    pub(crate) authorization: Option<&'a str>,
    pub(crate) limit: (AuthFailures, &'a Failures),
}

/// Answers `asked` on a client listener: the document for the caches the request may use, or
/// the refusal a cache would give (403 for an address no cache on the host takes; 401 with a
/// `Basic` challenge when every cache it may reach needs credentials it did not bring, or it
/// brought credentials none of them takes, counted against its address; 429 past the limit).
#[expect(
    clippy::too_many_lines,
    reason = "admission as a cache's, every case in one place"
)]
pub(crate) async fn serve(asked: Asked<'_>) -> Response {
    let Asked {
        doc,
        routes,
        listener,
        scheme,
        authority,
        client,
        authorization,
        limit: (limit, failures),
    } = asked;
    let reachable: Vec<&Arc<Route>> = routes
        .on_listener(listener, authority.host())
        .into_iter()
        .filter(|route| allowed(&route.allow, client))
        .collect();
    if reachable.is_empty() {
        return refusal(
            StatusCode::FORBIDDEN,
            "forbidden",
            "forbidden: your address may not use any cache on this host",
        );
    }
    let mut shown = Vec::new();
    let mut needing = Vec::new();
    for route in reachable {
        if route.auth.is_empty() {
            shown.push(Shown {
                route: Arc::clone(route),
                access: Access::Open,
            });
        } else {
            needing.push(route);
        }
    }
    let mut withheld = false;
    match authorization {
        None => {
            for route in needing {
                if route.anonymous_from.iter().any(|p| p.contains(client)) {
                    shown.push(Shown {
                        route: Arc::clone(route),
                        access: Access::Anonymous,
                    });
                } else {
                    withheld = true;
                }
            }
        }
        Some(_) if needing.is_empty() => {}
        Some(value) => {
            if let Some(wait) = failures.retry_after(limit, client, Instant::now()) {
                let mut response = refusal(
                    StatusCode::TOO_MANY_REQUESTS,
                    "limited",
                    "too many requests: too many refused credentials from your address; try again later",
                );
                let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
                return response;
            }
            let credential = auth::credential(value);
            // Each scheme is asked once, however many caches name it.
            let mut decided: Vec<(String, bool, bool)> = Vec::new();
            let (mut allowed_any, mut unavailable) = (false, false);
            for route in needing {
                let mut admitted = false;
                for (name, scheme) in &route.auth {
                    let (allow, unknown) = if let Some(&(_, allow, unknown)) =
                        decided.iter().find(|(n, ..)| n == name)
                    {
                        (allow, unknown)
                    } else {
                        let decision = match &credential {
                            Some(credential) => scheme.authenticate(credential).await,
                            None => AuthDecision::Deny,
                        };
                        let answer = (
                            matches!(decision, AuthDecision::Allow(_)),
                            matches!(decision, AuthDecision::Unavailable(_)),
                        );
                        decided.push((name.clone(), answer.0, answer.1));
                        answer
                    };
                    unavailable |= unknown;
                    admitted |= allow;
                }
                if admitted {
                    allowed_any = true;
                    shown.push(Shown {
                        route: Arc::clone(route),
                        access: Access::Credentials,
                    });
                } else {
                    withheld = true;
                }
            }
            if !allowed_any {
                if unavailable {
                    return refusal(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "service unavailable: the credentials cannot be checked now; try again later",
                    );
                }
                // As a cache does: a credential sent is meant, so a wrong one is refused, never
                // ignored, and counted against the address.
                failures.refused(limit, client, Instant::now());
                return unauthorized("unauthorized: no cache on this host takes these credentials");
            }
        }
    }
    if shown.is_empty() {
        return unauthorized("unauthorized: the caches on this host need credentials");
    }
    let view = View::new(scheme, authority, shown, withheld, routes.docs());
    render(doc, &view)
}

/// `doc` for `view`.
fn render(doc: Doc, view: &View) -> Response {
    match doc {
        Doc::Llms => document(llms_txt(view), "text/markdown; charset=utf-8"),
        Doc::Spec => document(json(&client_openapi(view)), "application/json"),
        Doc::Page => document(page(&client_openapi(view)), "text/html; charset=utf-8"),
    }
}

/// A document's answer: never stored by a shared cache, since it depends on who asked.
pub(crate) fn document(body: impl Into<Bytes>, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::full(body.into()));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("authorization"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if content_type.starts_with("text/html") {
        // The page has no script and loads nothing: say so, so nothing injected could run.
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
        );
    }
    response.body_mut().note_mut().outcome = Some(Outcome {
        result: "docs",
        upstream: None,
    });
    response
}

/// A JSON document, pretty-printed and ending in a newline.
pub(crate) fn json(value: &serde_json::Value) -> Vec<u8> {
    let mut body = serde_json::to_vec_pretty(value).unwrap_or_default();
    body.push(b'\n');
    body
}

fn refusal(status: StatusCode, result: &'static str, message: &'static str) -> Response {
    let mut response = Response::new(Body::full(format!("{message}\n")));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.body_mut().note_mut().outcome = Some(Outcome {
        result,
        upstream: None,
    });
    if status.is_server_error() {
        response.body_mut().note_mut().error = Some(message.into());
    }
    response
}

fn unauthorized(message: &'static str) -> Response {
    let mut response = refusal(StatusCode::UNAUTHORIZED, "unauthorized", message);
    if let Ok(value) = HeaderValue::try_from(auth::challenge("cachedaddy")) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::docs_page;

    #[test]
    fn a_page_is_at_its_directory_url_on_the_site() {
        for (path, url) in [
            (
                "ecosystems/npm",
                "https://docs.cachedaddy.dev/ecosystems/npm/",
            ),
            (
                "security/client-authentication#tokens",
                "https://docs.cachedaddy.dev/security/client-authentication/#tokens",
            ),
            ("index", "https://docs.cachedaddy.dev/"),
            ("", "https://docs.cachedaddy.dev/"),
            ("concepts/index", "https://docs.cachedaddy.dev/concepts/"),
            ("index#install", "https://docs.cachedaddy.dev/#install"),
        ] {
            assert_eq!(docs_page(path), url, "{path}");
        }
    }
}
