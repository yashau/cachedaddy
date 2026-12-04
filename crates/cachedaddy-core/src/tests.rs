//! In-process tests of the listeners, router and admin endpoints, on 127.0.0.1 ephemeral ports.

pub(crate) mod access;
mod admin;
mod auth;
mod docs;
mod handover;
mod ipv6;
mod listeners;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    AuthDecision, AuthScheme, BoxFuture, ByteSize, CacheKey, CacheName, Class, Credential, Error,
    HumanDuration, Plan, Principal, Protocol, Request, Result,
};
use http::{HeaderValue, StatusCode, header};
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc};

use crate::net::{AddrPrefix, Host, PathPrefix};
use crate::settings::{Admin, Listener, Tls};
use crate::{
    Body, Drained, Handler, Inherited, Metrics, Response, Route, RouteTable, Server, Spec,
};

/// A protocol that keys every request by its path; `/missing` is no rule's, `/bad` malformed.
#[derive(Debug)]
struct Echo;

impl Protocol for Echo {
    fn classify(&self, request: &Request) -> Result<Plan> {
        match request.path.as_str() {
            "/missing" => Err(Error::NotFound),
            "/bad" => Err(Error::Invalid("no such thing".to_owned())),
            path => Ok(Plan {
                key: CacheKey::new(path),
                class: Class::Immutable,
                upstreams: Vec::new(),
                expected_digest: None,
                rewrite: false,
                // The first segment, as a package name would be.
                group: path.split('/').nth(1).map(str::to_owned),
                fresh_after: Vec::new(),
            }),
        }
    }
}

/// Allows the token `good` and the user `tester` with the password `pass`.
#[derive(Debug)]
struct Token;

impl AuthScheme for Token {
    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision> {
        let allowed = match credential {
            Credential::Token(token) => token == "good",
            Credential::Password { user, password } => user == "tester" && password == "pass",
        };
        Box::pin(async move {
            if allowed {
                AuthDecision::Allow(Principal::configured("tester"))
            } else {
                AuthDecision::Deny
            }
        })
    }
}

/// Like an identity provider's tokens: `Bearer jwt-ok` is `alice@sso`, a name the token gives (so
/// not counted by name); `Bearer jwt-new` names a key that cannot be fetched now.
#[derive(Debug)]
struct Sso;

impl AuthScheme for Sso {
    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision> {
        let decision = match credential {
            Credential::Token(token) if token == "jwt-ok" => {
                AuthDecision::Allow(Principal::claimed("alice@sso"))
            }
            Credential::Token(token) if token == "jwt-new" => {
                AuthDecision::Unavailable("the issuer's keys cannot be fetched".to_owned())
            }
            _ => AuthDecision::Deny,
        };
        Box::pin(async move { decision })
    }
}

/// Holds every request until a permit is released, and says when one arrives.
#[derive(Debug)]
struct Gate {
    arrived: mpsc::UnboundedSender<()>,
    open: Arc<Semaphore>,
}

impl Handler for Gate {
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        let _ = self.arrived.send(());
        let open = Arc::clone(&self.open);
        Box::pin(async move {
            let _permit = open.acquire().await;
            PlanStub.serve(route, request, plan).await
        })
    }
}

/// Answers with a body that streams in two chunks.
#[derive(Debug)]
struct Streams;

impl Handler for Streams {
    fn serve(&self, _: Arc<Route>, _: Request, _: Plan) -> BoxFuture<'static, Result<Response>> {
        Box::pin(async {
            let chunks = [
                Ok(Bytes::from_static(b"one,")),
                Ok(Bytes::from_static(b"two")),
            ];
            Ok(Response::new(Body::stream(
                cachedaddy_api::ByteStream::new(Chunks(chunks.into_iter())),
            )))
        })
    }
}

struct Chunks<I>(I);

impl<I: Iterator<Item = std::io::Result<Bytes>> + Unpin> cachedaddy_api::Stream for Chunks<I> {
    type Item = std::io::Result<Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.next())
    }
}

fn prefixes(texts: &[&str]) -> Vec<AddrPrefix> {
    texts
        .iter()
        .map(|t| AddrPrefix::try_from((*t).to_owned()).unwrap())
        .collect()
}

pub(crate) fn route(name: &str, hosts: &[&str], prefix: &str) -> Route {
    Route {
        name: CacheName::new(name).unwrap(),
        ecosystem: "echo".to_owned(),
        hosts: hosts
            .iter()
            .map(|h| Host::try_from((*h).to_owned()).unwrap())
            .collect(),
        path_prefix: PathPrefix::try_from(prefix.to_owned()).unwrap(),
        listeners: None,
        allow: Vec::new(),
        max_request_body: 1024,
        protocol: Arc::new(Echo),
        auth: Vec::new(),
        anonymous_from: Vec::new(),
        validator: None,
        fetch: crate::settings::Fetch::default(),
        min_age: None,
        deny: None,
        uploads_cap: None,
        labels: crate::route::Labels::default(),
    }
}

/// The caches most tests use.
fn caches() -> Vec<Route> {
    let mut members = route("members", &["members.example.org"], "/");
    members.allow = prefixes(&["192.0.2.0/24"]);
    let mut private = route("private", &["private.example.org"], "/");
    private.auth = vec![("token".to_owned(), Arc::new(Token))];
    // Credentials needed, except from the documentation network (seen behind a trusted proxy).
    let mut lab = route("lab", &["lab.example.org"], "/");
    lab.auth = vec![("token".to_owned(), Arc::new(Token))];
    lab.anonymous_from = prefixes(&["192.0.2.0/24"]);
    // An identity provider's tokens, beside the static-like scheme.
    let mut sso = route("sso", &["sso.example.org"], "/");
    sso.auth = vec![
        ("sso".to_owned(), Arc::new(Sso)),
        ("token".to_owned(), Arc::new(Token)),
    ];
    vec![
        route("npm", &["npm.example.org", "npm-old.example.org"], "/"),
        route("pypi", &["cache.example.org"], "/pypi"),
        route("torch", &["cache.example.org"], "/pypi/torch"),
        route("root", &["cache.example.org"], "/"),
        members,
        private,
        lab,
        sso,
    ]
}

fn local() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// A port on 127.0.0.1 that refuses connections for as long as this lives: bound, never
/// listening, and without `SO_REUSEADDR`, so no other socket can take the port meanwhile. A port
/// bound and closed again is not enough: the next bind to port 0 may be handed it, and a
/// concurrent test's server then answers there.
pub(crate) struct ClosedPort {
    _socket: tokio::net::TcpSocket,
    pub(crate) address: SocketAddr,
}

impl ClosedPort {
    pub(crate) fn new() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(local()).unwrap();
        let address = socket.local_addr().unwrap();
        Self {
            _socket: socket,
            address,
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.address.port()
    }
}

#[tokio::test]
async fn a_closed_port_refuses_connections_and_keeps_its_port() {
    let closed = ClosedPort::new();
    let refused = TcpStream::connect(closed.address).await.unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    let taken = std::net::TcpListener::bind(closed.address).unwrap_err();
    assert_eq!(taken.kind(), std::io::ErrorKind::AddrInUse);
}

fn admin() -> Admin {
    Admin {
        address: local(),
        ..Admin::default()
    }
}

async fn start_with(listener: Listener, routes: Vec<Route>, handler: Arc<dyn Handler>) -> Server {
    Server::start(
        Spec {
            listeners: vec![listener],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(routes).unwrap(),
            certificates: crate::Certificates::new(),
        },
        handler,
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .unwrap()
}

async fn start(listener: Listener) -> (Server, SocketAddr) {
    let server = start_with(listener, caches(), Arc::new(PlanStub)).await;
    let address = server.addresses().await[0];
    (server, address)
}

/// A response read off the wire, the connection closed by the server.
#[derive(Debug)]
struct Reply {
    /// 0 if the server closed without a response.
    status: u16,
    head: String,
    body: String,
}

fn parse(raw: &[u8]) -> Reply {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Reply {
        status,
        head: head.to_ascii_lowercase(),
        body: body.to_owned(),
    }
}

async fn send(address: SocketAddr, raw: impl AsRef<[u8]>) -> Reply {
    let mut stream = TcpStream::connect(address).await.unwrap();
    // The server may close before reading everything (a refused body); that is a reply too.
    let _ = stream.write_all(raw.as_ref()).await;
    let mut read = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut read))
        .await
        .expect("the server neither answered nor closed");
    parse(&read)
}

fn get(host: &str, path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").into_bytes()
}

fn with_headers(host: &str, path: &str, headers: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Connection: close\r\n\r\n")
        .into_bytes()
}

#[tokio::test]
async fn routes_by_host_and_alias() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("npm.example.org", "/lodash")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(reply.body.contains("path: /lodash\n"), "{reply:?}");
    assert!(reply.body.contains("key: /lodash\n"), "{reply:?}");
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );

    let reply = send(address, &get("NPM-old.example.org:8080", "/lodash")).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(
        reply
            .body
            .contains("base_url: http://npm-old.example.org:8080\n"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn spellings_of_one_host_are_one_base_url() {
    let (_server, address) = start(Listener::new(local())).await;
    // The five spellings the Envoy run sent (case, port, trailing dot), and two more.
    for host in [
        "npm.example.org",
        "NPM.EXAMPLE.ORG",
        "npm.example.org:80",
        "npm.example.org.",
        "Npm.Example.Org.:80",
        "npm.example.org:",
        "npm.example.org:0080",
    ] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert!(reply.body.contains("cache: npm\n"), "{host}: {reply:?}");
        assert!(
            reply.body.contains("base_url: http://npm.example.org\n"),
            "{host}: {reply:?}"
        );
    }
    // Another port is another endpoint; so is 443 over plain HTTP.
    for (host, base) in [
        ("NPM.example.org.:8080", "http://npm.example.org:8080"),
        ("npm.example.org:443", "http://npm.example.org:443"),
    ] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert!(
            reply.body.contains(&format!("base_url: {base}\n")),
            "{host}: {reply:?}"
        );
    }
    // Behind a trusted proxy, the default port is the forwarded scheme's.
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    for (headers, base) in [
        (
            "X-Forwarded-Proto: https\r\nX-Forwarded-Host: NPM.example.org.:443\r\n",
            "https://npm.example.org",
        ),
        (
            "X-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org:80\r\n",
            "https://npm.example.org:80",
        ),
    ] {
        let reply = send(address, &with_headers("internal", "/lodash", headers)).await;
        assert!(
            reply.body.contains(&format!("base_url: {base}\n")),
            "{headers}: {reply:?}"
        );
    }
    let reply = send(
        address,
        &with_headers(
            "npm.example.org:443",
            "/lodash",
            "X-Forwarded-Proto: https\r\n",
        ),
    )
    .await;
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn a_host_that_is_not_a_host_and_port_is_400() {
    let (_server, address) = start(Listener::new(local())).await;
    for host in ["npm.example.org:99999", "npm.example.org:http", "[::1"] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert_eq!(reply.status, 400, "{host}: {reply:?}");
    }
}

#[tokio::test]
async fn routes_by_the_longest_path_prefix() {
    let (_server, address) = start(Listener::new(local())).await;
    for (path, cache, rest, base) in [
        ("/pypi/simple/x/", "pypi", "/simple/x/", "/pypi"),
        ("/pypi", "pypi", "/", "/pypi"),
        (
            "/pypi/torch/whl/cu121",
            "torch",
            "/whl/cu121",
            "/pypi/torch",
        ),
        ("/pypix", "root", "/pypix", ""),
        ("/other", "root", "/other", ""),
    ] {
        let reply = send(address, &get("cache.example.org", path)).await;
        assert!(
            reply.body.contains(&format!("cache: {cache}\n")),
            "{path}: {reply:?}"
        );
        assert!(
            reply.body.contains(&format!("path: {rest}\n")),
            "{path}: {reply:?}"
        );
        assert!(
            reply
                .body
                .contains(&format!("base_url: http://cache.example.org{base}\n")),
            "{path}: {reply:?}"
        );
    }
}

#[tokio::test]
async fn http2_routes_by_authority() {
    let (_server, address) = start(Listener::new(local())).await;
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("http://cache.example.org/pypi/simple/")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 501);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("cache: pypi\n"), "{body}");
    assert!(body.contains("path: /simple/\n"), "{body}");
}

#[tokio::test]
async fn unknown_hosts_and_paths_are_404_and_other_methods_405() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("unknown.example.org", "/x")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert_eq!(
        reply.body,
        "not found: no cache answers at unknown.example.org/x\n"
    );

    let reply = send(address, &get("npm.example.org", "/missing")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &get("npm.example.org", "/bad")).await;
    assert_eq!(reply.status, 400, "{reply:?}");
    assert!(reply.body.contains("no such thing"), "{reply:?}");

    for method in ["DELETE", "PATCH", "OPTIONS", "BREW"] {
        let raw = format!(
            "{method} /lodash HTTP/1.1\r\nHost: npm.example.org\r\nConnection: close\r\n\r\n"
        );
        let reply = send(address, raw.as_bytes()).await;
        assert_eq!(reply.status, 405, "{method}: {reply:?}");
        assert!(
            reply.head.contains("allow: get, head, post, put"),
            "{reply:?}"
        );
    }

    let reply = send(address, b"GET / HTTP/1.0\r\n\r\n").await;
    assert_eq!(reply.status, 400, "{reply:?}");
}

#[tokio::test]
async fn the_listener_allowlist_closes_other_peers() {
    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["192.0.2.0/24"]);
    let (_server, address) = start(listener).await;
    let reply = send(address, &get("npm.example.org", "/lodash")).await;
    assert_eq!(reply.status, 0, "{reply:?}");

    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    assert_eq!(
        send(address, &get("npm.example.org", "/lodash"))
            .await
            .status,
        501
    );
}

#[tokio::test]
async fn the_cache_allowlist_answers_403() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("members.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    assert!(reply.body.contains("cache members"), "{reply:?}");
}

#[tokio::test]
async fn allowlists_see_the_client_behind_a_trusted_proxy() {
    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["192.0.2.0/24"]);
    listener.trusted_proxies = prefixes(&["127.0.0.1"]);
    let (_server, address) = start(listener).await;
    // The proxy itself is not an allowed client...
    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    // ...the client it forwards for is, at the listener and at the cache.
    let forwarded = with_headers(
        "members.example.org",
        "/x",
        "X-Forwarded-For: 192.0.2.9\r\n",
    );
    assert_eq!(send(address, &forwarded).await.status, 501);
    let forwarded = with_headers("npm.example.org", "/x", "X-Forwarded-For: 198.51.100.1\r\n");
    assert_eq!(send(address, &forwarded).await.status, 403);
}

#[tokio::test]
async fn a_clients_forwarded_through_a_trusted_proxy_changes_nothing_by_default() {
    // What a client sends when the proxy (Envoy, nginx, Caddy, Traefik, ingress-nginx) passes
    // its `Forwarded` on, beside the `X-Forwarded-*` the proxy set.
    let proxy = "X-Forwarded-For: 198.51.100.9\r\nX-Forwarded-Proto: https\r\n";
    let spoof = "Forwarded: for=192.0.2.66;proto=http;host=members.example.org\r\n";
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    let honest = send(address, &with_headers("npm.example.org", "/x", proxy)).await;
    assert!(
        honest.body.contains("base_url: https://npm.example.org\n"),
        "{honest:?}"
    );
    let spoofed = send(
        address,
        &with_headers("npm.example.org", "/x", &format!("{spoof}{proxy}")),
    )
    .await;
    assert_eq!(spoofed.status, honest.status, "{spoofed:?}");
    assert_eq!(spoofed.body, honest.body);
    // The members cache admits 192.0.2.0/24: the client's claim to be in it is not believed.
    let reply = send(
        address,
        &with_headers("members.example.org", "/x", &format!("{spoof}{proxy}")),
    )
    .await;
    assert_eq!(reply.status, 403, "{reply:?}");
}

#[tokio::test]
async fn a_listener_reading_forwarded_ignores_x_forwarded() {
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    listener.forwarded_headers = crate::settings::ForwardedHeaders::Forwarded;
    let (_server, address) = start(listener).await;
    let claims = "X-Forwarded-For: 192.0.2.9\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org\r\n";
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &with_headers("npm.example.org", "/x", claims)).await;
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );
    // Its own family is believed.
    let forwarded = "Forwarded: for=192.0.2.9;proto=https;host=npm.example.org\r\nX-Forwarded-For: 203.0.113.1\r\n";
    let reply = send(address, &with_headers("internal", "/x", forwarded)).await;
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
    let reply = send(
        address,
        &with_headers(
            "members.example.org",
            "/x",
            "Forwarded: for=192.0.2.9\r\nX-Forwarded-For: 203.0.113.1\r\n",
        ),
    )
    .await;
    assert_eq!(reply.status, 501, "{reply:?}");
}

#[tokio::test]
async fn forwarded_headers_are_trusted_only_from_trusted_proxies() {
    let claims = "X-Forwarded-For: 192.0.2.9\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org\r\n";

    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
    // Behind the proxy, the members cache admits the forwarded client.
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 501, "{reply:?}");

    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &with_headers("npm.example.org", "/x", claims)).await;
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 403, "{reply:?}");
}

fn post(host: &str, body: &[u8], chunked: bool) -> Vec<u8> {
    let framing = if chunked {
        format!("Transfer-Encoding: chunked\r\n\r\n{:x}\r\n", body.len())
    } else {
        format!("Content-Length: {}\r\n\r\n", body.len())
    };
    let mut raw =
        format!("POST /git-upload-pack HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{framing}")
            .into_bytes();
    raw.extend_from_slice(body);
    if chunked {
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
    }
    raw
}

#[tokio::test]
async fn request_bodies_are_read_up_to_the_cache_limit() {
    let (_server, address) = start(Listener::new(local())).await;
    for chunked in [false, true] {
        let reply = send(address, &post("npm.example.org", &[b'x'; 1024], chunked)).await;
        assert_eq!(reply.status, 501, "chunked {chunked}: {reply:?}");
        assert!(reply.body.contains("body: 1024 bytes\n"), "{reply:?}");
        let reply = send(address, &post("npm.example.org", &[b'x'; 1025], chunked)).await;
        assert_eq!(reply.status, 413, "chunked {chunked}: {reply:?}");
    }
}

#[tokio::test]
async fn a_slow_body_times_out() {
    let mut listener = Listener::new(local());
    listener.body_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"POST /x HTTP/1.1\r\nHost: npm.example.org\r\nContent-Length: 10\r\n\r\nabc")
        .await
        .unwrap();
    let mut read = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut read))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parse(&read).status, 408);
}

#[tokio::test]
async fn heads_too_large_get_431() {
    let mut listener = Listener::new(local());
    listener.max_header_size = ByteSize(1024);
    let (_server, address) = start(listener).await;
    let big = format!("X-Big: {}\r\n", "y".repeat(2048));
    let reply = send(address, &with_headers("npm.example.org", "/x", &big)).await;
    assert_eq!(reply.status, 431, "{reply:?}");
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
}

/// Reads until the server closes the connection; panics if it does not within `limit`.
async fn closed_within(stream: &mut TcpStream, limit: Duration) -> Vec<u8> {
    let mut read = Vec::new();
    let _ = tokio::time::timeout(limit, stream.read_to_end(&mut read))
        .await
        .expect("the server kept the connection open");
    read
}

#[tokio::test]
async fn slow_or_silent_clients_are_cut_off() {
    let mut listener = Listener::new(local());
    listener.header_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    // Never sends a byte.
    let mut silent = TcpStream::connect(address).await.unwrap();
    // Sends half a head, then stalls.
    let mut slow = TcpStream::connect(address).await.unwrap();
    slow.write_all(b"GET /x HTTP/1.1\r\nHost: npm.example.org\r\n")
        .await
        .unwrap();
    // Sends a prefix of HTTP/2's preface, then stalls.
    let mut preface = TcpStream::connect(address).await.unwrap();
    preface.write_all(b"PRI * HTTP/2.0\r\n").await.unwrap();
    for stream in [&mut silent, &mut slow, &mut preface] {
        let read = closed_within(stream, Duration::from_secs(3)).await;
        let status = parse(&read).status;
        assert!(status == 0 || status == 408, "{read:?}");
    }
}

#[tokio::test]
async fn an_idle_connection_is_closed() {
    let mut listener = Listener::new(local());
    listener.idle_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    let stream = TcpStream::connect(address).await.unwrap();
    let (_sender, connection) = hyper::client::conn::http2::handshake::<_, _, Empty<Bytes>>(
        TokioExecutor::new(),
        TokioIo::new(stream),
    )
    .await
    .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(3), connection).await;
    assert!(ended.is_ok(), "an idle HTTP/2 connection was kept open");
}

#[tokio::test]
async fn connections_past_the_cap_wait() {
    let mut listener = Listener::new(local());
    listener.max_connections = 1;
    let (_server, address) = start(listener).await;
    let mut first = TcpStream::connect(address).await.unwrap();
    first
        .write_all(b"GET /x HTTP/1.1\r\nHost: npm.example.org\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0; 12];
    first.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 501");
    // The first connection is kept alive, so the second waits in the backlog.
    let second = tokio::spawn(send(address, get("npm.example.org", "/x")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !second.is_finished(),
        "a second connection was served past the cap"
    );
    drop(first);
    assert_eq!(second.await.unwrap().status, 501);
}

#[tokio::test]
async fn streamed_bodies_pass_through() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(Streams)).await;
    let address = server.addresses().await[0];
    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(
        reply.head.contains("transfer-encoding: chunked"),
        "{reply:?}"
    );
    assert_eq!(reply.body, "4\r\none,\r\n3\r\ntwo\r\n0\r\n\r\n");
}

#[tokio::test]
async fn health_endpoints() {
    let (server, _) = start(Listener::new(local())).await;
    let admin = server.admin_address();
    for path in ["/livez", "/readyz", "/startupz"] {
        let reply = send(admin, &get("localhost", path)).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
        assert_eq!(reply.body, "ok\n");
    }
    assert_eq!(send(admin, &get("localhost", "/nope")).await.status, 404);
    let post = b"POST /livez HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(send(admin, post).await.status, 405);
    server.health().set_draining();
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    assert_eq!(send(admin, &get("localhost", "/livez")).await.status, 200);
}

/// Requests reach the stats history from the router, with their cache, group and named client,
/// and the admin listener serves it as JSON, flushed or not.
#[tokio::test]
async fn the_stats_api_counts_routed_requests() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn cachedaddy_api::MetadataStore> = Arc::new(
        cachedaddy_meta_redb::RedbMetadataStore::open(
            dir.path().join("meta.redb"),
            cachedaddy_api::ByteSize(1 << 20),
        )
        .await
        .unwrap(),
    );
    let metrics = Arc::new(Metrics::new().unwrap());
    let mut settings = crate::settings::Stats::default();
    settings
        .clients
        .insert("local".to_owned(), prefixes(&["127.0.0.0/8"]));
    let stats = crate::Stats::new(
        &metrics,
        Arc::clone(&store),
        settings,
        vec![(CacheName::new("npm").unwrap(), "echo".to_owned())],
        Arc::new(crate::SystemClock),
    );
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(local())],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(caches()).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::clone(&metrics),
        Inherited::default(),
    )
    .unwrap();
    let address = server.addresses().await[0];
    let admin = server.admin_address();
    for path in ["/lodash/-/lodash-4.tgz", "/lodash", "/react"] {
        assert_eq!(
            send(address, &get("npm.example.org", path)).await.status,
            501
        );
    }
    let mut tries = 0;
    let top = loop {
        // The record is written when the response body ends, just after the client has it.
        let reply = send(admin, &get("localhost", "/stats/top?cache=npm")).await;
        assert_eq!(reply.status, 200, "{reply:?}");
        assert!(
            reply.head.contains("content-type: application/json"),
            "{reply:?}"
        );
        let top: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        tries += 1;
        if top["items"][1]["requests"] == 1 || tries == 50 {
            break top;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(top["items"][0]["name"], "lodash");
    assert_eq!(top["items"][0]["requests"], 2);
    assert_eq!(top["items"][0]["errors"], 2, "the stub answers 501");
    assert_eq!(top["items"][1]["name"], "react");
    stats.flush().await.unwrap();
    let reply = send(admin, &get("localhost", "/stats")).await;
    let summary: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(summary["caches"][0]["cache"], "npm");
    assert_eq!(summary["caches"][0]["24h"]["requests"], 3, "{summary}");
    assert!(
        summary["caches"][0]["24h"]["bytes_served"]
            .as_u64()
            .unwrap()
            > 0
    );
    let reply = send(admin, &get("localhost", "/stats?period=hour&client=local")).await;
    let series: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(series["points"][23]["requests"], 3, "{series}");
    for (path, status) in [
        ("/stats?cache=npm", 400),
        ("/stats/top?bogus=1", 400),
        ("/stats?period=hour&from=%zz", 400),
        ("/stats/top?by=package", 400),
    ] {
        let reply = send(admin, &get("localhost", path)).await;
        assert_eq!(reply.status, status, "{path}: {reply:?}");
        let error: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        assert!(error["error"].is_string(), "{path}: {reply:?}");
    }
    server.shutdown(Duration::from_secs(1)).await;
}

/// Without a stats history, the stats API says so.
#[tokio::test]
async fn the_stats_api_needs_a_history() {
    let (server, _) = start(Listener::new(local())).await;
    let reply = send(server.admin_address(), &get("localhost", "/stats")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert!(reply.body.contains("not running"), "{reply:?}");
}

/// A blob store whose probe answers as a test sets it: fine, failing, or never.
#[derive(Debug, Default)]
struct Probed {
    /// 0: answers, 1: fails, 2: hangs.
    state: AtomicUsize,
}

impl cachedaddy_api::BlobStore for Probed {
    fn put(
        &self,
        _: cachedaddy_api::Digest,
        _: u64,
        _: cachedaddy_api::ByteStream,
    ) -> BoxFuture<'_, Result<()>> {
        unimplemented!("only the probe is used")
    }

    fn get(
        &self,
        _: cachedaddy_api::Digest,
        _: cachedaddy_api::ByteRange,
    ) -> BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        unimplemented!("only the probe is used")
    }

    fn head(&self, _: cachedaddy_api::Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        unimplemented!("only the probe is used")
    }

    fn delete(&self, _: cachedaddy_api::Digest) -> BoxFuture<'_, Result<()>> {
        unimplemented!("only the probe is used")
    }

    fn list(&self, _: String) -> cachedaddy_api::BoxStream<'_, Result<cachedaddy_api::Digest>> {
        unimplemented!("only the probe is used")
    }

    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        let state = self.state.load(Ordering::SeqCst);
        Box::pin(async move {
            match state {
                0 => Ok(()),
                1 => Err(Error::Unavailable("the bucket is gone".to_owned())),
                _ => std::future::pending().await,
            }
        })
    }
}

#[tokio::test]
async fn readiness_needs_the_blob_store_to_answer_its_probe() {
    let (server, _) = start(Listener::new(local())).await;
    let admin = server.admin_address();
    let blob = Arc::new(Probed::default());
    server.health().probe_blob(Arc::clone(&blob) as _);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);

    blob.state.store(1, Ordering::SeqCst);
    let reply = send(admin, &get("localhost", "/readyz")).await;
    assert_eq!(reply.status, 503, "{reply:?}");
    assert_eq!(reply.body, "not ready\n");
    // Liveness and startup are the process's own; the store does not change them.
    assert_eq!(send(admin, &get("localhost", "/livez")).await.status, 200);
    assert_eq!(
        send(admin, &get("localhost", "/startupz")).await.status,
        200
    );

    blob.state.store(2, Ordering::SeqCst);
    let started = std::time::Instant::now();
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    let waited = started.elapsed();
    assert!(
        waited >= crate::admin::PROBE_TIMEOUT && waited < crate::admin::PROBE_TIMEOUT * 3,
        "a hung probe answered after {waited:?}"
    );

    blob.state.store(0, Ordering::SeqCst);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);
}

#[tokio::test]
async fn metrics_use_the_prometheus_names() {
    let (server, address) = start(Listener::new(local())).await;
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
    assert_eq!(
        send(address, &get("unknown.example.org", "/x"))
            .await
            .status,
        404
    );
    let admin = server.admin_address();
    let mut text = String::new();
    // The point is recorded when the response body ends, just after the client has it.
    for _ in 0..50 {
        text = send(admin, &get("localhost", "/metrics")).await.body;
        if text.contains("http_response_status_code=\"404\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        text.contains("# TYPE http_server_request_duration_seconds histogram"),
        "{text}"
    );
    let routed = text
        .lines()
        .find(|line| {
            line.starts_with("http_server_request_duration_seconds_count{")
                && line.contains("http_response_status_code=\"501\"")
        })
        .unwrap_or_else(|| panic!("no routed request in {text}"));
    for attribute in [
        "cache=\"npm\"",
        "ecosystem=\"echo\"",
        "http_request_method=\"GET\"",
        "network_protocol_version=\"1.1\"",
        "server_address=\"npm.example.org\"",
        "url_scheme=\"http\"",
        "error_type=\"501\"",
    ] {
        assert!(
            routed.contains(attribute),
            "{attribute} missing from {routed}"
        );
    }
    let unrouted = text
        .lines()
        .find(|line| {
            line.starts_with("http_server_request_duration_seconds_count{")
                && line.contains("http_response_status_code=\"404\"")
        })
        .unwrap_or_else(|| panic!("no 404 in {text}"));
    assert!(!unrouted.contains("server_address"), "{unrouted}");
    assert!(text.contains("le=\"0.005\""), "{text}");
    #[cfg(target_os = "linux")]
    assert!(text.contains("process_resident_memory_bytes"), "{text}");
}

/// Log output collected in memory.
#[derive(Clone, Default)]
pub(crate) struct Captured(pub(crate) Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn every_request_gets_one_access_line() {
    let captured = Captured::default();
    let writer = captured.clone();
    // With exactly one dispatcher registered, tracing-core computes a new callsite's interest
    // from the default of whichever thread reaches it first, and caches it for every thread: a
    // parallel test reaching the access line first, with no subscriber, would disable it here
    // too. A second dispatcher, kept alive for the test, makes it ask every dispatcher instead.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    // A current-thread runtime: the server's tasks run on this thread, under this subscriber.
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let (_server, address) = start(Listener::new(local())).await;
    let request = with_headers(
        "npm.example.org",
        "/lodash?token=secret",
        "traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\r\n",
    );
    let reply = send(address, &request).await;
    assert_eq!(reply.status, 501);
    let mut line = String::new();
    for _ in 0..50 {
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        if let Some(found) = text
            .lines()
            .find(|l| l.contains("\"target\":\"cachedaddy::access\""))
        {
            line = found.to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for field in [
        "\"method\":\"GET\"",
        "\"host\":\"npm.example.org\"",
        "\"path\":\"/lodash\"",
        "\"status\":501",
        &format!("\"bytes\":{}", reply.body.len()),
        "\"complete\":true",
        "\"duration_ms\":",
        "\"cache\":\"npm\"",
        "\"client\":\"127.0.0.1\"",
        "\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\"",
    ] {
        assert!(line.contains(field), "{field} missing from {line:?}");
    }
    assert!(
        !line.contains("secret"),
        "the query string was logged: {line}"
    );
}

fn gate() -> (Arc<Gate>, mpsc::UnboundedReceiver<()>, Arc<Semaphore>) {
    let (arrived, waiting) = mpsc::unbounded_channel();
    let open = Arc::new(Semaphore::new(0));
    let gate = Arc::new(Gate {
        arrived,
        open: Arc::clone(&open),
    });
    (gate, waiting, open)
}

async fn refused(address: SocketAddr) -> bool {
    for _ in 0..100 {
        if TcpStream::connect(address).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn shutdown_drains_in_flight_requests() {
    let (gate, mut waiting, open) = gate();
    let server = start_with(Listener::new(local()), caches(), gate).await;
    let address = server.addresses().await[0];
    let admin = server.admin_address();
    let in_flight = tokio::spawn(send(address, get("npm.example.org", "/x")));
    waiting.recv().await.unwrap();
    let shutdown = tokio::spawn(server.shutdown(Duration::from_secs(10)));
    assert!(refused(address).await, "still accepting while draining");
    // Time for a cut connection to reach the client, if it were cut.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!in_flight.is_finished(), "the in-flight request was cut");
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    open.add_permits(1);
    assert_eq!(in_flight.await.unwrap().status, 501);
    assert_eq!(shutdown.await.unwrap().cut, 0);
    assert!(
        refused(admin).await,
        "the admin listener outlived the shutdown"
    );
}

/// The router tests' handler, with work of its own running until `done` gives a permit: a fetch
/// whose clients have left.
#[derive(Debug)]
struct Busy {
    done: Arc<Semaphore>,
    aborted: Arc<AtomicUsize>,
}

impl Handler for Busy {
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        PlanStub.serve(route, request, plan)
    }

    fn idle(&self) -> BoxFuture<'static, ()> {
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            let _ = done.acquire().await;
        })
    }

    fn abort(&self) -> BoxFuture<'static, usize> {
        self.aborted.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(1))
    }
}

#[tokio::test]
async fn shutdown_waits_for_the_handlers_own_work_within_the_grace_period() {
    let done = Arc::new(Semaphore::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    let busy = || {
        Arc::new(Busy {
            done: Arc::clone(&done),
            aborted: Arc::clone(&aborted),
        })
    };
    let server = start_with(Listener::new(local()), caches(), busy()).await;
    let admin = server.admin_address();
    let shutdown = tokio::spawn(server.shutdown(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!shutdown.is_finished(), "the drain waits for the work");
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    done.add_permits(1);
    assert_eq!(shutdown.await.unwrap(), Drained { cut: 0, stopped: 0 });
    assert_eq!(aborted.load(Ordering::SeqCst), 0);

    // Past the grace period it is stopped.
    let done = Arc::new(Semaphore::new(0));
    let server = start_with(
        Listener::new(local()),
        caches(),
        Arc::new(Busy {
            done,
            aborted: Arc::clone(&aborted),
        }),
    )
    .await;
    let drained = server.shutdown(Duration::from_millis(100)).await;
    assert_eq!(drained, Drained { cut: 0, stopped: 1 });
    assert_eq!(aborted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_cuts_what_outlives_the_grace_period() {
    let (gate, mut waiting, _open) = gate();
    let server = start_with(Listener::new(local()), caches(), gate).await;
    let address = server.addresses().await[0];
    let in_flight = tokio::spawn(send(address, get("npm.example.org", "/x")));
    waiting.recv().await.unwrap();
    let drained = server.shutdown(Duration::from_millis(100)).await;
    assert_eq!(drained.cut, 1);
    assert_eq!(in_flight.await.unwrap().status, 0);
}

#[tokio::test]
async fn reload_swaps_routes_and_keeps_unchanged_listeners() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(PlanStub)).await;
    let address = server.addresses().await[0];
    assert!(
        send(address, &get("npm.example.org", "/x"))
            .await
            .body
            .contains("cache: npm\n")
    );
    // A keep-alive connection opened before the reload.
    let mut early = TcpStream::connect(address).await.unwrap();

    let routes = RouteTable::new(vec![route("npm-two", &["npm.example.org"], "/")]).unwrap();
    let reloaded = server
        .reload(
            vec![Listener::new(local())],
            &admin(),
            Vec::new(),
            routes,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.kept, [local()]);
    assert!(reloaded.added.is_empty() && reloaded.removed.is_empty());
    assert_eq!(server.addresses().await, [address]);

    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert!(reply.body.contains("cache: npm-two\n"), "{reply:?}");
    assert_eq!(
        send(address, &get("cache.example.org", "/x")).await.status,
        404
    );
    early
        .write_all(&get("npm.example.org", "/x"))
        .await
        .unwrap();
    let reply = parse(&closed_within(&mut early, Duration::from_secs(5)).await);
    assert!(reply.body.contains("cache: npm-two\n"), "{reply:?}");
}

#[tokio::test]
async fn reload_moves_listeners_and_refuses_a_bad_configuration() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(PlanStub)).await;
    let old = server.addresses().await[0];

    let mut broken = Listener::new(local());
    broken.tls = Some(Tls::files(
        PathBuf::from("/nonexistent/cert.pem"),
        PathBuf::from("/nonexistent/key.pem"),
    ));
    let error = server
        .reload(
            vec![broken],
            &admin(),
            Vec::new(),
            RouteTable::default(),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("/nonexistent/cert.pem"),
        "{error}"
    );
    assert!(
        send(old, &get("npm.example.org", "/x"))
            .await
            .body
            .contains("cache: npm\n")
    );

    let moved = SocketAddr::from(([127, 0, 0, 2], 0));
    let mut changed_admin = admin();
    changed_admin.allow = prefixes(&["127.0.0.0/8"]);
    let reloaded = server
        .reload(
            vec![Listener::new(moved)],
            &changed_admin,
            Vec::new(),
            RouteTable::new(caches()).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.added, [moved]);
    assert_eq!(reloaded.removed, [local()]);
    assert_eq!(reloaded.needs_restart.len(), 1, "{reloaded:?}");
    let new = server.addresses().await[0];
    assert_eq!(new.ip(), moved.ip());
    assert!(refused(old).await, "the removed listener still accepts");
    assert_eq!(send(new, &get("npm.example.org", "/x")).await.status, 501);
}

/// A temporary directory, removed (by exact paths) when dropped.
struct Scratch(PathBuf, Vec<PathBuf>);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cachedaddy-core-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir, Vec::new())
    }

    fn write(&mut self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        self.1.push(path.clone());
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for file in &self.1 {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[tokio::test]
async fn tls_serves_both_protocols_by_alpn() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mut scratch = Scratch::new();
    let mut listener = Listener::new(local());
    listener.tls = Some(Tls::files(
        scratch.write("cert.pem", &certified.cert.pem()),
        scratch.write("key.pem", &certified.signing_key.serialize_pem()),
    ));
    let server = start_with(
        listener,
        vec![route("local", &["localhost"], "/")],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    for alpn in [&b"h2"[..], b"http/1.1"] {
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
        config.alpn_protocols = vec![alpn.to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let tcp = TcpStream::connect(address).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tls = TokioIo::new(connector.connect(name, tcp).await.unwrap());
        let uri = format!("https://localhost:{}/x", address.port());
        let response = if alpn == b"h2" {
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), tls)
                    .await
                    .unwrap();
            tokio::spawn(connection);
            let request = http::Request::get(&uri)
                .body(Empty::<Bytes>::new())
                .unwrap();
            sender.send_request(request).await.unwrap()
        } else {
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(tls).await.unwrap();
            tokio::spawn(connection);
            let request = http::Request::get("/x")
                .header("host", format!("localhost:{}", address.port()))
                .body(Empty::<Bytes>::new())
                .unwrap();
            sender.send_request(request).await.unwrap()
        };
        let version = response.version();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("cache: local\n"), "{body}");
        assert!(
            body.contains(&format!("base_url: https://localhost:{}\n", address.port())),
            "{body}"
        );
        let expected = if alpn == b"h2" {
            http::Version::HTTP_2
        } else {
            http::Version::HTTP_11
        };
        assert_eq!(version, expected);
    }
}

#[tokio::test]
async fn inherited_sockets_are_used_for_their_address() {
    let socket = std::net::TcpListener::bind(local()).unwrap();
    let address = socket.local_addr().unwrap();
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(address)],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(caches()).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::from_sockets(vec![socket]),
    )
    .unwrap();
    assert_eq!(server.addresses().await, [address]);
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
}

/// The router tests' handler: `501 Not Implemented`, with the plan as text, so routing and
/// classification can be checked end to end without the fetcher.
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
        Class::Dependent => "dependent".to_owned(),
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
