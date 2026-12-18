//! In-process tests of the fetcher: a fake upstream (hyper on 127.0.0.1), the real server,
//! filesystem blobs and redb metadata in a temporary directory, and a hyper client.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    BlobStore, ByteSize, CacheKey, CacheName, Coordinator, Digest, EntryKey, HumanDuration,
    MetadataStore, Result, Secret,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_meta_redb::RedbMetadataStore;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use super::coding::{self, Coding};
use super::stream::{next, unfold};
use super::{Fetcher, Options};
use crate::body::Body;
use crate::handler::Handler;
use crate::net::{Host, PathPrefix};
use crate::settings::{Admin, Fetch, Listener};
use crate::tests::ClosedPort;
use crate::{Drained, InProcessCoordinator, Metrics, Route, RouteTable, Server, Spec};

use upstream::upstream_answer;

/// The requests the server has recorded, each once its response has gone out.
const REQUESTS: &str = "http_server_request_duration_seconds_count";

/// A request held after its lookup ([`Fetcher::hold_after_lookup`]).
pub(crate) struct Hold {
    pub(crate) reached: tokio::sync::oneshot::Sender<()>,
    pub(crate) resume: tokio::sync::oneshot::Receiver<()>,
}

mod answers;
mod classes;
mod credentials;
mod cycles;
mod deny;
mod dependent;
mod digests;
mod drift;
mod encodings;
mod flight;
mod floor;
mod freshness;
mod hold;
mod leases;
mod logging;
mod memory;
mod min_age;
mod parts;
mod pool;
mod proto;
mod ranges;
mod ratelimit;
mod renew;
mod replicas;
mod shutdown;
mod telemetry;
mod timeouts;
mod upstream;
mod write;

// ---------------------------------------------------------------------------------------------
// The fake upstream.

/// A request the upstream saw.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    method: http::Method,
    path: String,
    pub(crate) headers: HeaderMap,
}

#[derive(Debug)]
pub(crate) struct UpstreamState {
    seen: Mutex<Vec<Seen>>,
    port: Mutex<u16>,
    calls: AtomicUsize,
    /// When set, `tok123` is refused and the token endpoint hands out `tok999` instead.
    revoked: std::sync::atomic::AtomicBool,
    /// `/gated` waits here halfway through its body.
    pub(crate) gate: Semaphore,
}

impl Default for UpstreamState {
    fn default() -> Self {
        Self {
            seen: Mutex::default(),
            port: Mutex::default(),
            calls: AtomicUsize::default(),
            revoked: std::sync::atomic::AtomicBool::default(),
            gate: Semaphore::new(0),
        }
    }
}

impl UpstreamState {
    pub(crate) fn count(&self, path: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path == path)
            .count()
    }

    pub(crate) fn seen(&self, path: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path == path)
            .cloned()
            .collect()
    }
}

/// `len` deterministic bytes, chunk `i` of [`BLOCK`] bytes made from `i`, cheap to make again.
const BLOCK: usize = 64 * 1024;

fn block(index: u64) -> Bytes {
    Bytes::from(block_prefix(index, BLOCK))
}

/// The first `len` bytes of `block(index)`, without making the rest: a caller that wants a few
/// bytes per block (the packument's digests) would otherwise make 64 KiB for each, which in an
/// unoptimised test build is most of a large document's cost.
fn block_prefix(index: u64, len: usize) -> Vec<u8> {
    let mut state = index.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut bytes = Vec::with_capacity(len.next_multiple_of(8));
    while bytes.len() < len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        bytes.extend_from_slice(&state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

fn data_chunk(index: u64, len: u64) -> Bytes {
    let start = index * BLOCK as u64;
    let take = (len - start).min(BLOCK as u64);
    block(index).slice(..usize::try_from(take).unwrap())
}

/// The digest of `/data/<len>`'s body.
pub(crate) fn data_digest(len: u64) -> Digest {
    let mut hasher = Sha256::new();
    let mut index = 0;
    while index * (BLOCK as u64) < len {
        hasher.update(data_chunk(index, len));
        index += 1;
    }
    Digest::from_bytes(hasher.finalize().into())
}

pub(crate) fn data(len: u64) -> Vec<u8> {
    let mut all = Vec::new();
    let mut index = 0;
    while index * (BLOCK as u64) < len {
        all.extend_from_slice(&data_chunk(index, len));
        index += 1;
    }
    all
}

/// A streamed body of `/data/<len>`; with `gate`, it waits for a permit halfway.
fn data_body(len: u64, gate: Option<Arc<UpstreamState>>) -> Body {
    gated_body(len, gate, &[2])
}

/// A streamed body of `/data/<len>`; with `gate`, it waits for a permit at each of `quarters`
/// (2: halfway, 3: three quarters of the way).
fn gated_body(len: u64, gate: Option<Arc<UpstreamState>>, quarters: &'static [u64]) -> Body {
    let stops: Vec<u64> = quarters
        .iter()
        .map(|quarter| (len * quarter / 4 / BLOCK as u64).max(1))
        .collect();
    Body::stream(unfold(0u64, move |index| {
        let gate = gate.clone();
        let stop = stops.contains(&index);
        async move {
            if index * (BLOCK as u64) >= len {
                return None;
            }
            if stop && let Some(state) = gate {
                state.gate.acquire().await.unwrap().forget();
            }
            Some((Ok(data_chunk(index, len)), index + 1))
        }
    }))
}

fn reply(status: u16, headers: &[(&str, &str)], body: Body) -> http::Response<Body> {
    let mut response = http::Response::new(body);
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

fn text(status: u16, headers: &[(&str, &str)], body: &str) -> http::Response<Body> {
    let length = body.len().to_string();
    let mut all = vec![("content-length", length.as_str())];
    all.extend_from_slice(headers);
    reply(status, &all, Body::full(body.to_owned()))
}

/// A JSON document of at least `len` bytes, shaped like a packument: one version after another,
/// each with an integrity digest that does not compress, and a `{{BASE}}` for rewrites.
pub(crate) fn document(len: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut text = String::from("{\"tarball\":\"{{BASE}}/file\",\"versions\":{");
    let mut i = 0u64;
    while text.len() < len {
        let mut digest = String::new();
        for byte in &block_prefix(i, 48) {
            let _ = write!(digest, "{byte:02x}");
        }
        let _ = write!(
            text,
            "\"1.{i}.0\":{{\"name\":\"example\",\"version\":\"1.{i}.0\",\"dist\":{{\"integrity\":\"sha512-{digest}\",\"tarball\":\"https://registry.example/example/-/example-1.{i}.0.tgz\"}},\"engines\":{{\"node\":\">=18\"}}}},"
        );
        i += 1;
    }
    text.push_str("\"end\":{}}}");
    text.into_bytes()
}

/// The coding a token names; `None` for `identity`.
fn coding_named(token: &str) -> Option<Coding> {
    Coding::ALL.into_iter().find(|c| c.token() == token)
}

/// `plain` in `coding`.
pub(crate) async fn encoded(coding: Option<Coding>, plain: Vec<u8>) -> Vec<u8> {
    let Some(coding) = coding else { return plain };
    collect(coding::encode(coding, super::once(Bytes::from(plain)))).await
}

/// `coded` decoded from `coding`.
pub(crate) async fn decoded(coding: Option<Coding>, coded: Vec<u8>) -> Vec<u8> {
    let Some(coding) = coding else { return coded };
    collect(coding::decode(coding, super::once(Bytes::from(coded)))).await
}

async fn collect(mut body: cachedaddy_api::ByteStream) -> Vec<u8> {
    let mut all = Vec::new();
    while let Some(chunk) = next(&mut body).await {
        all.extend_from_slice(&chunk.unwrap());
    }
    all
}

/// A compressible document's answer: in `coding` whatever was asked, or by the request's
/// `Accept-Encoding` (`gzip` if it names it) when `coding` is `None`, as a registry answers.
async fn coded_answer(
    headers: &HeaderMap,
    coding: Option<&str>,
    len: usize,
) -> http::Response<Body> {
    let coding = match coding {
        Some(token) => coding_named(token),
        None => headers
            .get("accept-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("gzip"))
            .then_some(Coding::Gzip),
    };
    let body = encoded(coding, document(len)).await;
    let length = body.len().to_string();
    let mut fields = vec![
        ("content-length", length.as_str()),
        ("content-type", "application/json"),
        ("etag", "\"doc\""),
    ];
    if let Some(coding) = coding {
        fields.push(("content-encoding", coding.token()));
    }
    reply(200, &fields, Body::full(body))
}

/// The SHA-256 of `body`, in hex.
fn hex(body: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(body).into()).to_string()
}

async fn start_upstream() -> (SocketAddr, Arc<UpstreamState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(UpstreamState::default());
    *state.port.lock().unwrap() = address.port();
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(upstream_answer(state, request).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, state)
}

// ---------------------------------------------------------------------------------------------
// The test protocol: the first path segment picks the class.

#[derive(Debug)]
struct Proto {
    upstream: String,
    dead: String,
    /// The redirect hosts it names for `k` requests.
    redirect_hosts: Vec<String>,
    /// How many plans it has made from a document's bytes ([`cachedaddy_api::Protocol::resolve`]).
    resolved: Arc<AtomicUsize>,
}

// ---------------------------------------------------------------------------------------------
// The harness: upstream, stores, fetcher, server.

pub(crate) struct Harness {
    _dir: tempfile::TempDir,
    pub(crate) upstream: Arc<UpstreamState>,
    upstream_port: u16,
    /// The test protocol's upstream that refuses connections (`a`, `z`).
    pub(crate) dead: ClosedPort,
    server: Option<Server>,
    pub(crate) address: SocketAddr,
    pub(crate) fetcher: Arc<Fetcher>,
    pub(crate) blob: Arc<dyn BlobStore>,
    pub(crate) metadata: Arc<dyn MetadataStore>,
    pub(crate) metrics: Arc<Metrics>,
    /// The internal listener's address, when it runs one.
    pub(crate) internal: Option<SocketAddr>,
    /// How many plans the test protocol has made from a document's bytes.
    pub(crate) resolved: Arc<AtomicUsize>,
    /// For each response the fetcher returned, in order, the length of its body's file span, or
    /// `None` when its body is not one ([`Spanned`]).
    spans: Spans,
}

/// The file spans of the responses the fetcher returned ([`Harness::last_span`]).
type Spans = Arc<Mutex<Vec<Option<u64>>>>;

/// The fetcher, noting whether each response's body is a file span: what the listener sends
/// with `sendfile`, or moves into kernel TLS.
#[derive(Debug)]
struct Spanned {
    fetcher: Arc<Fetcher>,
    spans: Spans,
}

impl Handler for Spanned {
    fn serve(
        &self,
        route: Arc<Route>,
        request: cachedaddy_api::Request,
        plan: cachedaddy_api::Plan,
    ) -> cachedaddy_api::BoxFuture<'static, Result<crate::handler::Response>> {
        let served = Handler::serve(&*self.fetcher, route, request, plan);
        let spans = Arc::clone(&self.spans);
        Box::pin(async move {
            let response = served.await;
            if let Ok(response) = &response {
                let span = response.body().file_span().map(|(_, _, len)| len);
                spans.lock().unwrap().push(span);
            }
            response
        })
    }

    fn upload(
        &self,
        route: Arc<Route>,
        request: cachedaddy_api::Request,
        plan: cachedaddy_api::Plan,
        body: cachedaddy_api::ByteStream,
    ) -> cachedaddy_api::BoxFuture<'static, Result<crate::handler::Response>> {
        Handler::upload(&*self.fetcher, route, request, plan, body)
    }

    fn idle(&self) -> cachedaddy_api::BoxFuture<'static, ()> {
        Handler::idle(&*self.fetcher)
    }

    fn abort(&self) -> cachedaddy_api::BoxFuture<'static, usize> {
        Handler::abort(&*self.fetcher)
    }
}

/// Wraps the stores the harness opens, as a test double does.
pub(crate) type Wrap = Box<dyn FnOnce(Arc<dyn BlobStore>, Arc<dyn MetadataStore>) -> Stores + Send>;

/// A blob store and a metadata store.
pub(crate) type Stores = (Arc<dyn BlobStore>, Arc<dyn MetadataStore>);

/// What a test may change.
pub(crate) struct Setup {
    pub(crate) fetch: Fetch,
    pub(crate) memory: u64,
    pub(crate) touch_interval: Duration,
    pub(crate) wrap: Option<Wrap>,
    /// The coordinator, if not an in-process one with 30 s leases.
    pub(crate) coordinator: Option<Arc<dyn Coordinator>>,
    /// The exporters' telemetry, started, whose readers the metrics feed.
    pub(crate) telemetry: Option<crate::Telemetry>,
    /// The cache's auth schemes; none by default.
    pub(crate) auth: Vec<(String, Arc<dyn cachedaddy_api::AuthScheme>)>,
    /// The admin listener's auth schemes; none by default.
    pub(crate) admin_auth: Vec<Arc<dyn cachedaddy_api::AuthScheme>>,
    /// The cache's minimum release age; none by default.
    pub(crate) min_age: Option<Arc<crate::min_age::Policy>>,
    /// The cache's denylist; none by default.
    pub(crate) deny: Option<Arc<crate::deny::DenyList>>,
    /// The internal listener other replicas stream from; none by default.
    pub(crate) internal: Option<crate::settings::Internal>,
    /// The socket bound to the internal listener's address, held from before its address was
    /// chosen so no other test can take the port; bound at start when none.
    pub(crate) internal_socket: Option<std::net::TcpListener>,
    /// Timeouts of the fake upstream's own (`fetch.upstreams`, keyed by its URL and port).
    pub(crate) upstream_timeouts: Option<crate::settings::UpstreamSettings>,
}

impl Default for Setup {
    fn default() -> Self {
        let fetch = Fetch {
            redirect_hosts: vec!["localhost".to_owned()],
            // The test upstreams are on loopback, which a redirect to another host may not
            // reach unless allowed.
            redirect_private: ["127.0.0.0/8", "::1"]
                .into_iter()
                .map(|prefix| prefix.to_owned().try_into().unwrap())
                .collect(),
            headers: BTreeMap::from([(
                "authorization".to_owned(),
                Secret::new("Basic dXNlcjpwYXNz"),
            )]),
            connect_timeout: HumanDuration(Duration::from_secs(2)),
            response_timeout: HumanDuration(Duration::from_secs(5)),
            ..Fetch::default()
        };
        Self {
            fetch,
            memory: 64 << 20,
            touch_interval: Duration::from_hours(1),
            wrap: None,
            coordinator: None,
            telemetry: None,
            auth: Vec::new(),
            admin_auth: Vec::new(),
            min_age: None,
            deny: None,
            internal: None,
            internal_socket: None,
            upstream_timeouts: None,
        }
    }
}

/// The redb page cache the tests open, counted in the memory cap.
const META_CACHE: u64 = 1 << 20;

impl Harness {
    pub(crate) async fn new() -> Self {
        Self::with(Setup::default()).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the whole harness put together in one place, in the order it starts"
    )]
    pub(crate) async fn with(setup: Setup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (up, upstream) = start_upstream().await;
        // A port nothing listens on, held for the harness's life.
        let dead = ClosedPort::new();
        let resolved = Arc::new(AtomicUsize::new(0));
        let blob: Arc<dyn BlobStore> =
            Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap());
        let metadata: Arc<dyn MetadataStore> = Arc::new(
            RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(META_CACHE))
                .await
                .unwrap(),
        );
        let (blob, metadata) = match setup.wrap {
            Some(wrap) => wrap(blob, metadata),
            None => (blob, metadata),
        };
        let metrics = Arc::new(
            match &setup.telemetry {
                Some(telemetry) => Metrics::with_telemetry(telemetry),
                None => Metrics::new(),
            }
            .unwrap(),
        );
        let fetcher = Arc::new(
            Fetcher::new(
                Arc::clone(&blob),
                Arc::clone(&metadata),
                setup
                    .coordinator
                    .unwrap_or_else(|| Arc::new(InProcessCoordinator::new())),
                &metrics,
                Options {
                    spool: dir.path().join("spool"),
                    memory: setup.memory,
                    set_aside: 0,
                    touch_interval: setup.touch_interval,
                    upstream_roots: None,
                },
            )
            .unwrap(),
        );
        let route = Route {
            name: CacheName::new("test").unwrap(),
            ecosystem: "proto".to_owned(),
            hosts: vec![Host::try_from("cache.test".to_owned()).unwrap()],
            path_prefix: PathPrefix::default(),
            listeners: None,
            allow: Vec::new(),
            max_request_body: 1024,
            protocol: Arc::new(Proto {
                upstream: format!("http://{up}"),
                dead: format!("http://{}", dead.address),
                redirect_hosts: vec!["localhost".to_owned()],
                resolved: Arc::clone(&resolved),
            }),
            auth: setup.auth,
            anonymous_from: Vec::new(),
            validator: None,
            fetch: {
                let mut fetch = setup.fetch;
                if let Some(timeouts) = setup.upstream_timeouts {
                    fetch.upstreams.insert(format!("http://{up}"), timeouts);
                }
                fetch
            },
            min_age: setup.min_age,
            deny: setup.deny,
            uploads_cap: None,
            http_version: None,
            labels: crate::route::Labels::default(),
        };
        let spans = Spans::default();
        let server = Server::start(
            Spec {
                listeners: vec![Listener::new(SocketAddr::from(([127, 0, 0, 1], 0)))],
                admin: Admin {
                    address: SocketAddr::from(([127, 0, 0, 1], 0)),
                    ..Admin::default()
                },
                admin_auth: setup.admin_auth,
                routes: RouteTable::new(vec![route]).unwrap(),
                certificates: crate::Certificates::new(),
            },
            Arc::new(Spanned {
                fetcher: Arc::clone(&fetcher),
                spans: Arc::clone(&spans),
            }),
            Arc::clone(&metrics),
            crate::Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        let internal = internal(setup.internal, setup.internal_socket, &fetcher, &server);
        Self {
            _dir: dir,
            upstream,
            upstream_port: up.port(),
            dead,
            server: Some(server),
            address,
            fetcher,
            blob,
            metadata,
            metrics,
            internal,
            resolved,
            spans,
        }
    }

    /// The length of the file span the fetcher's last response had as its body, or `None` when
    /// its body was not one.
    pub(crate) fn last_span(&self) -> Option<u64> {
        *self.spans.lock().unwrap().last().expect("a response")
    }

    /// Sends a request and returns the response with its body unread.
    pub(crate) async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> http::Response<Incoming> {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder().method(method).uri(path);
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            request = request.header("host", "cache.test");
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        sender
            .send_request(request.body(Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap()
    }

    /// A whole response; then waits for the fetch it started, if any, to commit, so the next
    /// request sees the entry rather than joining the fetch, and for the server to have counted
    /// the request ([`Harness::recorded`]).
    pub(crate) async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let before = self.metric(REQUESTS);
        let reply = Reply::read(self.send("GET", path, headers).await).await;
        Handler::idle(&*self.fetcher).await;
        self.recorded(before).await;
        reply
    }

    /// Waits until the server has recorded a request past the `before` it had: a request's
    /// counts (its result, the bytes served) are added after its last byte has gone out, which
    /// the client can read before the server's thread (a connection worker's) gets that far.
    async fn recorded(&self, before: u64) {
        for _ in 0..500 {
            if self.metric(REQUESTS) > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn get(&self, path: &str) -> Reply {
        self.get_with(path, &[]).await
    }

    /// A whole response to a POST of `body`; then waits for the fetch it started, as
    /// [`Harness::get_with`] does.
    pub(crate) async fn post(&self, path: &str, body: &'static str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "cache.test")
            .body(Full::new(Bytes::from_static(body.as_bytes())))
            .unwrap();
        let before = self.metric(REQUESTS);
        let reply = Reply::read(sender.send_request(request).await.unwrap()).await;
        Handler::idle(&*self.fetcher).await;
        self.recorded(before).await;
        reply
    }

    /// The server, to wire what a test builds beside the fetcher (an evictor's purger).
    pub(crate) fn server(&self) -> &Server {
        self.server.as_ref().expect("the server runs until stop")
    }

    pub(crate) fn key(path: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("test").unwrap(),
            key: CacheKey::new(path.trim_start_matches('/')),
        }
    }

    pub(crate) fn metric(&self, name: &str) -> u64 {
        let text = self.metrics.render().unwrap();
        text.lines()
            .filter(|line| line.starts_with(name) && !line.starts_with('#'))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    /// [`Harness::metric`], only the series whose labels hold `label` (`result="answered"`).
    pub(crate) fn metric_with(&self, name: &str, label: &str) -> u64 {
        let text = self.metrics.render().unwrap();
        text.lines()
            .filter(|line| line.starts_with(name) && line.contains(label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    pub(crate) async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }

    /// Shuts down as `cachedaddy serve` does (the drain within `grace`, then the last touches),
    /// drops every store, and gives back their directory, so a test can open them again as the
    /// next process would.
    pub(crate) async fn shut_down(mut self, grace: Duration) -> (Drained, tempfile::TempDir) {
        let server = self.server.take().expect("serving");
        let drained = server.shutdown(grace).await;
        self.fetcher.shutdown().await;
        let Self { _dir: dir, .. } = self;
        (drained, dir)
    }
}

/// Streams between replicas when `settings` asks, on `socket` if one is bound already: the
/// internal listener's address.
fn internal(
    settings: Option<crate::settings::Internal>,
    socket: Option<std::net::TcpListener>,
    fetcher: &Fetcher,
    server: &Server,
) -> Option<SocketAddr> {
    let endpoint = fetcher.stream_between_replicas(&settings?).unwrap();
    let inherited = crate::Inherited::from_sockets(socket.into_iter().collect());
    Some(server.start_internal_from(endpoint, inherited).unwrap())
}

/// The metadata store in `dir`, opened again.
async fn reopen_metadata(dir: &std::path::Path) -> RedbMetadataStore {
    RedbMetadataStore::open(dir.join("meta.redb"), ByteSize(META_CACHE))
        .await
        .expect("every handle on the store is gone")
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    headers: HeaderMap,
    pub(crate) body: std::result::Result<Vec<u8>, String>,
}

impl Reply {
    pub(crate) async fn read(response: http::Response<Incoming>) -> Self {
        let (parts, body) = response.into_parts();
        let body = match body.collect().await {
            Ok(collected) => Ok(collected.to_bytes().to_vec()),
            Err(error) => Err(error.to_string()),
        };
        Self {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        }
    }

    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(self.body.as_ref().expect("a complete body")).into_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers the tests of several modules share.

/// proxy.golang.org's answer for a version that does not exist.
const EXPLAINED: &str = "not found: example.com/m@v9.9.9: invalid version: unknown revision v9.9.9";

/// Reads a response's body until at least `bytes` have arrived.
pub(crate) async fn read_some(body: &mut Incoming, bytes: usize) -> usize {
    let mut read = 0;
    while read < bytes {
        let frame = body.frame().await.unwrap().unwrap();
        read += frame.into_data().map_or(0, |d| d.len());
    }
    read
}

/// A blob store whose puts stop after their first chunk until `gate` gives a permit: a commit
/// in progress.
#[derive(Debug)]
struct SlowPut {
    inner: Arc<dyn BlobStore>,
    gate: Arc<Semaphore>,
}

impl BlobStore for SlowPut {
    fn put(
        &self,
        digest: Digest,
        size: u64,
        body: cachedaddy_api::ByteStream,
    ) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        let gate = Arc::clone(&self.gate);
        let body = unfold((body, gate, 0u32), |(mut body, gate, n)| async move {
            if n == 1 {
                gate.acquire().await.unwrap().forget();
            }
            let chunk = super::stream::next(&mut body).await?;
            Some((chunk, (body, gate, n + 1)))
        });
        self.inner.put(digest, size, body)
    }
    fn get(
        &self,
        digest: Digest,
        range: cachedaddy_api::ByteRange,
    ) -> cachedaddy_api::BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> cachedaddy_api::BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
}

fn slow_puts(gate: &Arc<Semaphore>) -> Setup {
    let gate = Arc::clone(gate);
    Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(SlowPut { inner: blob, gate });
            (blob, metadata)
        })),
        ..Setup::default()
    }
}

/// A GET of `path` on the cache at `address`, its body unread.
async fn send_to(address: SocketAddr, path: &str) -> http::Response<Incoming> {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::builder()
        .uri(path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    sender.send_request(request).await.unwrap()
}
