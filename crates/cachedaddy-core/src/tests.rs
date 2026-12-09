//! In-process tests of the listeners, router and admin endpoints, on 127.0.0.1 ephemeral ports.

pub(crate) mod access;
mod admin;
mod alpn;
mod auth;
mod connections;
mod docs;
mod endpoints;
mod handover;
mod ipv6;
mod lifecycle;
mod listeners;
mod peers;
mod redirect;
mod routing;
mod tls;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    AuthDecision, AuthScheme, BoxFuture, CacheKey, CacheName, Class, Credential, Error, Plan,
    Principal, Protocol, Request, Result,
};
use http::{HeaderValue, StatusCode, header};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc};

use crate::net::{AddrPrefix, Host, PathPrefix};
use crate::settings::{Admin, Listener};
use crate::{Body, Handler, Inherited, Metrics, Response, Route, RouteTable, Server, Spec};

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
                stats_type: None,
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
        http_version: None,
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

/// Reads until the server closes the connection; panics if it does not within `limit`.
async fn closed_within(stream: &mut TcpStream, limit: Duration) -> Vec<u8> {
    let mut read = Vec::new();
    let _ = tokio::time::timeout(limit, stream.read_to_end(&mut read))
        .await
        .expect("the server kept the connection open");
    read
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
