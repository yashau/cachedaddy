//! The `rubygems` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake gem server on 127.0.0.1 inside
//! the test. No other network.
#![cfg(all(feature = "proto-rubygems", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{CacheKey, CacheName, Digest, EntryKey};
use cachedaddy_core::{
    Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

const GEM: &[u8] = b"demo-1.0.0.gem, a tar of data.tar.gz and metadata.gz in real life";
const GEM_LINUX: &[u8] = b"demo-1.0.0-x86_64-linux.gem, with a compiled extension";

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

/// A digest field as RubyGems.org writes it.
fn digest_field(body: &[u8]) -> String {
    format!("sha-256=\"{}\"", STANDARD.encode(Sha256::digest(body)))
}

/// `/versions`: long enough for a range to be a small part of it.
fn versions() -> String {
    use std::fmt::Write as _;
    let mut text = "created_at: 2026-12-01T00:00:04Z\n---\n".to_owned();
    for n in 0..200 {
        let _ = writeln!(
            text,
            "gem{n} 1.0.{n},1.1.{n} 0123456789abcdef0123456789abcdef"
        );
    }
    text.push_str("demo 1.0.0,1.0.0-x86_64-linux 5f7099c9095197710c7a06b448708688\n");
    text
}

fn info_demo() -> String {
    format!(
        "---\n1.0.0 |checksum:{},ruby:>= 2.7,created_at:2026-01-02T03:04:05Z\n1.0.0-x86_64-linux |checksum:{},created_at:2026-01-02T03:04:06Z\n",
        hex(GEM),
        hex(GEM_LINUX)
    )
}

// ---------------------------------------------------------------------------------------------
// The fake gem server, under /rg.

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct FakeServer {
    seen: Mutex<Vec<Seen>>,
    /// `/versions` as the test sets it, answering ranges ([`growing`]); `None` for [`versions`].
    grown: Mutex<Option<String>>,
    /// The body bytes each answer for `/versions` carried, in order.
    sent: Mutex<Vec<usize>>,
}

impl FakeServer {
    fn requests(&self, target: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.target == target)
            .cloned()
            .collect()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn reply(
    status: u16,
    headers: &[(&str, &str)],
    body: impl Into<Bytes>,
) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(body.into()));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

/// An index file as RubyGems.org serves it: its `ETag`, both digest fields, and 304 for the `ETag`.
fn index_file(headers: &HeaderMap, etag: &str, body: String) -> http::Response<Full<Bytes>> {
    if headers.get("if-none-match").is_some_and(|v| v == etag) {
        return reply(304, &[("etag", etag)], "");
    }
    let digest = digest_field(body.as_bytes());
    reply(
        200,
        &[
            ("etag", etag),
            ("last-modified", "Fri, 04 Dec 2026 02:22:22 GMT"),
            ("cache-control", "max-age=60, public"),
            ("content-type", "text/plain; charset=utf-8"),
            ("digest", &digest),
            ("repr-digest", &digest),
            ("accept-ranges", "bytes"),
        ],
        body,
    )
}

/// `/versions` as the test last set it, with an `ETag` of its own and its digest, answering a
/// `Range: bytes=<n>-` with the rest of it (206), or 416 from past its end; a 304 for its `ETag`.
fn growing(state: &FakeServer, headers: &HeaderMap, body: &str) -> http::Response<Full<Bytes>> {
    let etag = format!("\"{}\"", &hex(body.as_bytes())[..16]);
    if headers.get("if-none-match").is_some_and(|v| *v == *etag) {
        state.sent.lock().unwrap().push(0);
        return reply(304, &[("etag", &etag)], "");
    }
    let digest = digest_field(body.as_bytes());
    let fields = [
        ("etag", etag.as_str()),
        ("content-type", "text/plain; charset=utf-8"),
        ("digest", &digest),
        ("repr-digest", &digest),
        ("accept-ranges", "bytes"),
    ];
    let from = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.strip_suffix('-'))
        .and_then(|v| v.parse::<usize>().ok());
    match from {
        Some(from) if from >= body.len() => {
            state.sent.lock().unwrap().push(0);
            reply(
                416,
                &[("content-range", &format!("bytes */{}", body.len()))],
                "",
            )
        }
        Some(from) => {
            let tail = body.as_bytes()[from..].to_vec();
            state.sent.lock().unwrap().push(tail.len());
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            let mut fields = fields.to_vec();
            fields.push(("content-range", &range));
            reply(206, &fields, tail)
        }
        None => {
            state.sent.lock().unwrap().push(body.len());
            reply(200, &fields, body.to_owned())
        }
    }
}

async fn answer(
    state: Arc<FakeServer>,
    request: http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = request.headers().clone();
    state.seen.lock().unwrap().push(Seen {
        target: target.clone(),
        headers: headers.clone(),
    });
    let binary = [("content-type", "application/octet-stream")];
    let grown = state.grown.lock().unwrap().clone();
    if let (Some(body), "/rg/versions") = (grown, target.as_str()) {
        return growing(&state, &headers, &body);
    }
    match target.as_str() {
        "/rg/versions" => index_file(&headers, "\"21aec470\"", versions()),
        "/rg/info/demo" => index_file(&headers, "\"842211a0\"", info_demo()),
        "/rg/info/evil" => index_file(
            &headers,
            "\"e1\"",
            format!("---\n1.0.0 |checksum:{}\n", hex(GEM)),
        ),
        "/rg/gems/demo-1.0.0.gem" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &binary, GEM)
        }
        "/rg/gems/demo-1.0.0-x86_64-linux.gem" => reply(200, &binary, GEM_LINUX),
        "/rg/gems/evil-1.0.0.gem" => reply(200, &binary, "not the gem the info file names"),
        "/rg/quick/Marshal.4.8/demo-1.0.0.gemspec.rz" => reply(200, &binary, "deflated marshal"),
        "/rg/specs.4.8.gz" => reply(200, &binary, &b"\x1f\x8bgzipped marshal"[..]),
        _ => reply(404, &[], "Not Found"),
    }
}

async fn start_server() -> (SocketAddr, Arc<FakeServer>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeServer::default());
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(answer(state, request).await) }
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
// The cache.

struct Cache {
    server_state: Arc<FakeServer>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// A cache whose entries stay fresh for the whole test.
    async fn start() -> Self {
        Self::start_with_ttl(HOUR).await
    }

    /// A cache whose TTLs are `ttl`, for a test that waits for an entry to expire.
    async fn start_with_ttl(ttl: Duration) -> Self {
        let (upstream, server_state) = start_server().await;
        let scratch = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "rubygems"
            type = "rubygems"
            hosts = ["gems.test"]
            path_prefix = "/rubygems"
            upstream = "http://{upstream}/rg/"
            index_ttl = "{ttl}ms"
            full_index_ttl = "{ttl}ms"
            fetch = {{ headers = {{ authorization = "upstream-token" }} }}

            [blob]
            type = "fs"
            path = "{blobs}"

            [metadata]
            type = "redb"
            path = "{metadata}"
            cache_size = "1MiB"

            [spool]
            path = "{spool}"
            "#,
            ttl = ttl.as_millis(),
            blobs = scratch.path().join("blobs").display(),
            metadata = scratch.path().join("metadata.redb").display(),
            spool = scratch.path().join("spool").display(),
        );
        let loaded = config::parse(
            &text,
            Vec::<(OsString, OsString)>::new(),
            &Registry::compiled_in(),
        )
        .unwrap();
        let instances = loaded.plugins.build().await.unwrap();
        let spec = cachedaddy::serve::spec_of(&loaded.config, &instances).unwrap();
        let metrics = Arc::new(Metrics::new().unwrap());
        let config = &loaded.config;
        let fetcher = Arc::new(
            Fetcher::new(
                Arc::clone(&instances.blob),
                Arc::clone(&instances.metadata),
                Arc::new(InProcessCoordinator::new()),
                &metrics,
                Options {
                    spool: config.spool.path.clone(),
                    memory: config.limits.memory.0,
                    set_aside: connection_memory(&config.listener),
                    touch_interval: config.touches.interval.0,
                    upstream_roots: None,
                },
            )
            .unwrap(),
        );
        let server = Server::start(
            spec,
            Arc::clone(&fetcher) as _,
            metrics,
            Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        Self {
            server_state,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as Bundler sends it, with credentials of the client's own, which must never go
    /// upstream.
    async fn send(&self, method: &str, path: &str, extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![
            ("authorization", "Basic Y2k6Y2xpZW50LXRva2Vu"),
            ("user-agent", "bundler/v2.4.20 rubygems/v3.4.20 ruby/v3.2.3"),
            ("x-gemfile-source", "https://rubygems.org/"),
        ];
        headers.extend_from_slice(extra);
        send(self.address, method, &format!("/rubygems{path}"), &headers).await
    }

    async fn get(&self, path: &str, extra: &[(&str, &str)]) -> Reply {
        self.send("GET", path, extra).await
    }

    fn upstream(&self, path: &str) -> Vec<Seen> {
        self.server_state.requests(&format!("/rg{path}"))
    }

    async fn committed(&self, key: &str) {
        self.fetcher.idle().await;
        assert!(
            self.entry(key).await.is_some(),
            "{key:?} was never committed"
        );
    }

    async fn entry(&self, key: &str) -> Option<cachedaddy_api::Entry> {
        let key = EntryKey {
            cache: CacheName::new("rubygems").unwrap(),
            key: CacheKey::new(key),
        };
        self.instances.metadata.get_entry(key).await.unwrap()
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

async fn send(address: SocketAddr, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = http::Request::builder()
        .method(method)
        .uri(target)
        .header("host", "gems.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    // The head always arrives, also before a body that fails verification.
    let response = sender
        .send_request(request.body(Full::new(Bytes::new())).unwrap())
        .await
        .expect("a response head");
    let (parts, body) = response.into_parts();
    let (body, aborted) = match body.collect().await {
        Ok(body) => (body.to_bytes().to_vec(), false),
        Err(_) => (Vec::new(), true),
    };
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body,
        aborted,
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    /// The body ended before its end: how a failed verification reaches a client.
    aborted: bool,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

async fn parallel(cache: &Cache, path: &str, n: usize) -> Vec<Reply> {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..n {
        let (address, target) = (cache.address, format!("/rubygems{path}"));
        tasks.spawn(async move { send(address, "GET", &target, &[]).await });
    }
    tasks.join_all().await
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn versions_is_served_whole_and_by_range_with_upstream_s_validators() {
    let cache = Cache::start().await;
    let whole = versions();
    let digest = digest_field(whole.as_bytes());
    // Bundler's first fetch: the whole file, which it may take gzipped; never coded here.
    let first = cache
        .get(
            "/versions",
            &[("accept-encoding", "gzip;q=1.0,deflate;q=0.6,identity;q=0.3")],
        )
        .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, whole.as_bytes());
    assert_eq!(first.header("content-encoding"), "");
    assert_eq!(first.header("etag"), "\"21aec470\"");
    assert_eq!(first.header("repr-digest"), digest);
    assert_eq!(first.header("digest"), digest);
    assert_eq!(first.header("accept-ranges"), "bytes");
    cache.committed("/versions").await;

    // Its next run: the bytes from its last one on, with its old ETag. The digest is the whole
    // file's, which Bundler checks its appended copy against.
    let size = whole.len();
    let from = size - 40;
    let tail = cache
        .get(
            "/versions",
            &[
                ("range", &format!("bytes={from}-")),
                ("if-none-match", "\"older\""),
            ],
        )
        .await;
    assert_eq!(tail.status, 206);
    assert_eq!(tail.body, &whole.as_bytes()[from..]);
    assert_eq!(
        tail.header("content-range"),
        format!("bytes {from}-{}/{size}", size - 1)
    );
    assert_eq!(tail.header("repr-digest"), digest);
    assert_eq!(tail.header("etag"), "\"21aec470\"");
    // Unchanged since: 304, the range aside.
    let unchanged = cache
        .get(
            "/versions",
            &[
                ("range", &format!("bytes={}-", size - 1)),
                ("if-none-match", "\"21aec470\""),
            ],
        )
        .await;
    assert_eq!(unchanged.status, 304);
    // A copy longer than the cache's: 416, and Bundler asks again without a range.
    let past = cache
        .get("/versions", &[("range", &format!("bytes={}-", size + 10))])
        .await;
    assert_eq!(past.status, 416);
    // One upstream fetch, whole, with the cache's credentials and not the client's.
    let asked = cache.upstream("/versions");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].headers["authorization"], "upstream-token");
    assert!(asked[0].headers.get("range").is_none());
    assert!(asked[0].headers.get("x-gemfile-source").is_none());
    cache.stop().await;
}

#[tokio::test]
async fn versions_is_revalidated_by_the_range_appended_to_it() {
    let cache = Cache::start_with_ttl(TTL).await;
    let state = Arc::clone(&cache.server_state);
    let mut body = versions();
    *state.grown.lock().unwrap() = Some(body.clone());
    let first = cache.get("/versions", &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, body.as_bytes());
    cache.committed("/versions").await;
    assert_eq!(*state.sent.lock().unwrap(), [body.len()]);

    // Appended to upstream: past the TTL, only what follows the copy's last byte is asked for
    // and sent, and the copy with it appended is served and kept.
    let size = body.len();
    let line = "rails 8.1.0 0123456789abcdef0123456789abcdef\n";
    body.push_str(line);
    *state.grown.lock().unwrap() = Some(body.clone());
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let appended = cache.get("/versions", &[]).await;
    assert_eq!(appended.status, 200);
    assert_eq!(appended.body, body.as_bytes());
    let asked = cache.upstream("/versions");
    assert_eq!(asked.len(), 2);
    assert_eq!(
        asked[1].headers.get("range").unwrap(),
        &format!("bytes={}-", size - 1)
    );
    assert!(asked[1].headers.get("if-none-match").is_some());
    // The upstream bytes: the whole file once, then the line and the byte before it.
    assert_eq!(*state.sent.lock().unwrap(), [size, line.len() + 1]);
    cache.committed("/versions").await;
    // A client's range of it is served from the new copy, its digest the whole file's.
    let warm = cache
        .get("/versions", &[("range", &format!("bytes={}-", size - 1))])
        .await;
    assert_eq!(warm.status, 206);
    assert_eq!(warm.body, body.as_bytes()[size - 1..]);
    assert_eq!(warm.header("repr-digest"), digest_field(body.as_bytes()));
    assert_eq!(cache.upstream("/versions").len(), 2);

    // Unchanged: the same range asked, a 304, nothing sent.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let same = cache.get("/versions", &[]).await;
    assert_eq!(same.status, 200);
    assert_eq!(same.body, body.as_bytes());
    let asked = cache.upstream("/versions");
    assert_eq!(asked.len(), 3);
    assert_eq!(
        asked[2].headers.get("range").unwrap(),
        &format!("bytes={}-", body.len() - 1)
    );
    assert_eq!(*state.sent.lock().unwrap(), [size, line.len() + 1, 0]);

    // Rewritten upstream (the monthly rewrite), longer than the copy: the range does not
    // append to it, so the file is fetched whole.
    let rewritten = format!(
        "created_at: 2027-01-01T00:00:00Z\n---\n{}",
        "x".repeat(body.len())
    );
    *state.grown.lock().unwrap() = Some(rewritten.clone());
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let whole = cache.get("/versions", &[]).await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body, rewritten.as_bytes());
    let asked = cache.upstream("/versions");
    assert_eq!(asked.len(), 5);
    assert!(asked[3].headers.get("range").is_some());
    assert!(asked[4].headers.get("range").is_none());
    assert!(asked[4].headers.get("if-none-match").is_none());
    assert_eq!(state.sent.lock().unwrap()[4], rewritten.len());
    cache.committed("/versions").await;

    // Shorter than the copy: 416, then the whole file.
    let short = "created_at: 2027-02-01T00:00:00Z\n---\n".to_owned();
    *state.grown.lock().unwrap() = Some(short.clone());
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let shrunk = cache.get("/versions", &[]).await;
    assert_eq!(shrunk.status, 200);
    assert_eq!(shrunk.body, short.as_bytes());
    assert_eq!(cache.upstream("/versions").len(), 7);
    cache.stop().await;
}

#[tokio::test]
async fn an_info_file_is_kept_answered_304_and_revalidated_with_its_etag() {
    let cache = Cache::start_with_ttl(TTL).await;
    let first = cache.get("/info/demo", &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, info_demo().as_bytes());
    assert_eq!(first.header("etag"), "\"842211a0\"");
    assert_eq!(
        first.header("repr-digest"),
        digest_field(info_demo().as_bytes())
    );
    cache.committed("/info/demo").await;
    let warm = cache
        .get("/info/demo", &[("if-none-match", "\"842211a0\"")])
        .await;
    assert_eq!(warm.status, 304);
    assert_eq!(cache.upstream("/info/demo").len(), 1);

    // Past the TTL: revalidated upstream with the ETag, renewed by its 304.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let stale = cache.get("/info/demo", &[]).await;
    assert_eq!((stale.status, &stale.body), (200, &first.body));
    let asked = cache.upstream("/info/demo");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].headers["if-none-match"], "\"842211a0\"");
    assert_eq!(stale.header("repr-digest"), first.header("repr-digest"));
    cache.stop().await;
}

#[tokio::test]
async fn a_gem_is_verified_against_its_info_file_and_fetched_once_for_sixteen_clients() {
    let cache = Cache::start().await;
    // Nothing cached yet: the info file is fetched through the cache beside the gem.
    let replies = parallel(&cache, "/gems/demo-1.0.0.gem", 16).await;
    for reply in &replies {
        assert_eq!((reply.status, reply.body.as_slice()), (200, GEM));
        assert!(!reply.aborted);
    }
    assert_eq!(cache.upstream("/gems/demo-1.0.0.gem").len(), 1);
    assert_eq!(cache.upstream("/info/demo").len(), 1);
    cache.committed("/gems/demo-1.0.0.gem").await;
    cache.committed("/info/demo").await;
    let warm = cache.get("/gems/demo-1.0.0.gem", &[]).await;
    assert_eq!(warm.body, GEM);
    assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    // A platform's gem, by its own line.
    let linux = cache.get("/gems/demo-1.0.0-x86_64-linux.gem", &[]).await;
    assert_eq!((linux.status, linux.body.as_slice()), (200, GEM_LINUX));
    assert!(!linux.aborted);
    cache.committed("/gems/demo-1.0.0-x86_64-linux.gem").await;
    assert_eq!(cache.upstream("/gems/demo-1.0.0.gem").len(), 1);
    assert_eq!(cache.upstream("/info/demo").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_gem_that_does_not_match_its_checksum_is_refused_and_not_kept() {
    let cache = Cache::start().await;
    let reply = cache.get("/gems/evil-1.0.0.gem", &[]).await;
    // Verified before the last byte: the client never gets the whole wrong body.
    assert_eq!((reply.status, reply.aborted), (200, true), "{reply:?}");
    cache.fetcher.idle().await;
    assert!(cache.entry("/gems/evil-1.0.0.gem").await.is_none());
    let again = cache.get("/gems/evil-1.0.0.gem", &[]).await;
    assert_eq!((again.status, again.aborted), (200, true), "{again:?}");
    assert_eq!(cache.upstream("/gems/evil-1.0.0.gem").len(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn gemspecs_and_the_marshal_indexes_are_kept() {
    let cache = Cache::start().await;
    for (path, body) in [
        (
            "/quick/Marshal.4.8/demo-1.0.0.gemspec.rz",
            b"deflated marshal".as_slice(),
        ),
        ("/specs.4.8.gz", b"\x1f\x8bgzipped marshal".as_slice()),
    ] {
        for _ in 0..2 {
            let reply = cache.get(path, &[("accept-encoding", "gzip")]).await;
            assert_eq!((reply.status, reply.body.as_slice()), (200, body), "{path}");
            assert_eq!(reply.header("content-encoding"), "", "{path}");
            cache.committed(path).await;
        }
        assert_eq!(cache.upstream(path).len(), 1, "{path}");
    }
    cache.stop().await;
}

#[tokio::test]
async fn writes_are_405_and_other_paths_404_without_asking_upstream() {
    let cache = Cache::start().await;
    for (method, path) in [
        ("POST", "/api/v1/gems"),
        ("DELETE", "/api/v1/gems/yank"),
        ("PUT", "/api/v1/gems/demo/owners"),
        ("PATCH", "/versions"),
    ] {
        let reply = cache.send(method, path, &[]).await;
        assert_eq!(reply.status, 405, "{method} {path}");
    }
    for path in [
        "/api/v1/dependencies?gems=demo",
        "/info/..",
        "/gems/demo.tgz",
    ] {
        assert_eq!(cache.get(path, &[]).await.status, 404, "{path}");
    }
    assert_eq!(cache.server_state.total(), 0, "upstream was asked");
    // A gem upstream does not have: 404, remembered.
    for _ in 0..2 {
        assert_eq!(cache.get("/info/nothing", &[]).await.status, 404);
    }
    assert_eq!(cache.upstream("/info/nothing").len(), 1);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/rubygems.toml"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
        .args(["check-config", "--config", example])
        .env_clear()
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for printed in [
        r#"upstream = "https://rubygems.org""#,
        r#"index_ttl = "1m""#,
        r#"full_index_ttl = "5m""#,
        r#"negative_ttl = "1m""#,
        r#"upstream = "https://gems.internal.example.org/private""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
