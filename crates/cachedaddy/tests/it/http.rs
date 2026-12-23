//! The `http` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake upstream on 127.0.0.1 inside the test. No other
//! network.
#![cfg(all(feature = "proto-http", feature = "blob-fs", feature = "meta-redb"))]

use std::collections::HashMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{CacheKey, CacheName, EntryKey};
use cachedaddy_core::evict::built_in;
use cachedaddy_core::{
    Evictor, Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

// ---------------------------------------------------------------------------------------------
// The fake upstream.

#[derive(Debug, Default)]
struct Upstream {
    port: Mutex<u16>,
    /// Requests by path and query, in order, with their fields.
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == target)
            .count()
    }

    fn requests(&self, target: &str) -> Vec<HeaderMap> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == target)
            .map(|(_, headers)| headers.clone())
            .collect()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// 1000 bytes, each its index modulo 251.
fn data() -> Vec<u8> {
    (0..1000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect()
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

async fn answer(
    state: Arc<Upstream>,
    request: http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = request.headers().clone();
    let calls = {
        let mut seen = state.seen.lock().unwrap();
        seen.push((target.clone(), headers.clone()));
        seen.iter().filter(|(seen, _)| *seen == target).count()
    };
    let port = *state.port.lock().unwrap();
    let path = target.split('?').next().unwrap_or_default();
    match path {
        "/files/v1/tool.tar.gz" | "/files/v1/head.bin" => reply(
            200,
            &[("etag", "\"t1\""), ("content-type", "application/gzip")],
            "tool v1",
        ),
        "/lists/index.json" => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"l1\"") {
                reply(304, &[("etag", "\"l1\"")], "")
            } else {
                reply(200, &[("etag", "\"l1\"")], "index")
            }
        }
        "/lists/flaky.json" => {
            if calls == 1 {
                reply(200, &[("etag", "\"f1\"")], "flaky but fine")
            } else {
                reply(503, &[], "down")
            }
        }
        "/files/latest/tool.tar.gz" => reply(302, &[("location", "/files/v2/tool.tar.gz")], ""),
        "/files/v2/tool.tar.gz" => {
            // A signed storage URL that changes every time, on another host.
            let location = format!("http://localhost:{port}/storage/blob?sig={calls}");
            reply(302, &[("location", &location)], "")
        }
        "/storage/blob" => reply(200, &[], "tool v2"),
        "/pass/now.txt" => reply(200, &[], "now"),
        "/files/v1/data.bin" => reply(200, &[], data()),
        "/files/slow/big.bin" => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            reply(200, &[], vec![7u8; 256 * 1024])
        }
        _ => reply(404, &[], "no such file"),
    }
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
    *state.port.lock().unwrap() = address.port();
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
// The cache: the binary's configuration path, real storage on a scratch directory.

struct Cache {
    upstream: Arc<Upstream>,
    address: SocketAddr,
    server: Option<Server>,
    evictor: Option<Evictor>,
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
        Self::start_with(ttl, "").await
    }

    /// A cache whose TTLs are `ttl`, with `top` (top-level keys) first in its configuration.
    async fn start_with(ttl: Duration, top: &str) -> Self {
        let (upstream_address, upstream) = start_upstream().await;
        let scratch = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
            {top}

            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"
            max_size = "1GiB"

            # Eviction runs every second throughout, under limits these tests never reach.
            [eviction]
            interval = "1s"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "files"
            type = "http"
            hosts = ["files.test"]
            max_size = "100MiB"
            max_idle = "1d"
            upstream = "http://{upstream_address}"
            paths = ["/files/**", "/lists/**", "/pass/**"]
            deny_paths = ["/files/private/**"]
            ttl = "{ttl}ms"
            negative_ttl = "{ttl}ms"
            rules = [
                {{ path = "/files/latest/**", class = "mutable", ttl = "1h" }},
                {{ path = "/files/**", class = "immutable" }},
                {{ path = "/pass/**", class = "pass-through" }},
            ]
            # The test's CDN is on loopback, which a redirect reaches only when allowed.
            fetch = {{ redirect_hosts = ["localhost"], redirect_private = ["127.0.0.0/8", "::1"], connect_timeout = "2s", response_timeout = "5s" }}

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
        // As `serve` builds and starts it.
        let limits = cachedaddy::serve::eviction_limits(config, &instances.caches);
        let evictor = Evictor::new(
            &fetcher,
            &metrics,
            config.eviction,
            built_in(&limits).await.unwrap(),
            cachedaddy::serve::eviction_caches(config),
        );
        let server = Server::start(
            spec,
            Arc::clone(&fetcher) as _,
            metrics,
            Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        evictor.spawn();
        evictor.spawn_reconcile();
        Self {
            upstream,
            address,
            server: Some(server),
            evictor: Some(evictor),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "files.test");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target, &[]).await
    }

    /// Waits until the entry for `key` is committed, so the next request finds it rather than
    /// joining the fetch.
    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("files").unwrap(),
            key: CacheKey::new(key),
        };
        // Every fetch has left once the fetcher is idle, and a fetch leaves after its
        // commit: no timer for a loaded runner to outrun.
        self.fetcher.idle().await;
        if self
            .instances
            .metadata
            .get_entry(key.clone())
            .await
            .unwrap()
            .is_some()
        {
            return;
        }
        panic!("{key:?} was never committed");
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        if let Some(evictor) = self.evictor.take() {
            evictor.shutdown().await;
        }
        self.fetcher.shutdown().await;
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Its `Cache-Status` (RFC 9211), `""` if it has none.
    fn cache_status(&self) -> &str {
        self.header("cache-status")
    }
}

/// The `Cache-Status` of a miss streamed while it is fetched: its head goes out before the
/// commit, so it does not say `stored`.
const STREAMED: &str = "cachedaddy; fwd=uri-miss; fwd-status=200";
/// The `Cache-Status` of a hit.
const HIT: &str = "cachedaddy; hit";

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_miss_then_a_hit() {
    let cache = Cache::start().await;
    let first = cache.get("/files/v1/tool.tar.gz").await;
    assert_eq!((first.status, first.text().as_str()), (200, "tool v1"));
    assert_eq!(first.header("content-type"), "application/gzip");
    assert_eq!(first.cache_status(), STREAMED);
    cache.committed("/files/v1/tool.tar.gz").await;
    let second = cache.get("/files/v1/tool.tar.gz").await;
    assert_eq!((second.status, second.text().as_str()), (200, "tool v1"));
    assert_eq!(second.header("etag"), "\"t1\"");
    assert_eq!(second.cache_status(), HIT);
    assert_eq!(cache.upstream.count("/files/v1/tool.tar.gz"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_fresh_mutable_file_is_served_from_storage() {
    let cache = Cache::start().await;
    assert_eq!(cache.get("/lists/index.json").await.text(), "index");
    cache.committed("/lists/index.json").await;
    assert_eq!(cache.get("/lists/index.json").await.text(), "index");
    assert_eq!(cache.upstream.count("/lists/index.json"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_mutable_file_is_revalidated_with_its_etag() {
    let cache = Cache::start_with_ttl(TTL).await;
    assert_eq!(cache.get("/lists/index.json").await.text(), "index");
    cache.committed("/lists/index.json").await;
    // Past the cache's ttl: revalidated, answered 304, served from storage.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let again = cache.get("/lists/index.json").await;
    assert_eq!((again.status, again.text().as_str()), (200, "index"));
    assert_eq!(
        again.cache_status(),
        "cachedaddy; fwd=stale; fwd-status=304; stored"
    );
    let requests = cache.upstream.requests("/lists/index.json");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].get("if-none-match").unwrap(), "\"l1\"");
    cache.stop().await;
}

#[tokio::test]
async fn an_immutable_file_is_never_revalidated() {
    let cache = Cache::start_with_ttl(TTL).await;
    cache.get("/files/v1/tool.tar.gz").await;
    cache.committed("/files/v1/tool.tar.gz").await;
    // Well past the ttl mutable paths get.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let later = cache.get("/files/v1/tool.tar.gz").await;
    assert_eq!((later.status, later.text().as_str()), (200, "tool v1"));
    assert_eq!(cache.upstream.count("/files/v1/tool.tar.gz"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn paths_outside_the_allowlist_are_404_and_never_asked() {
    let cache = Cache::start().await;
    for target in ["/other/tool.tar.gz", "/", "/files/private/key", "/filesx/a"] {
        let reply = cache.get(target).await;
        assert_eq!(reply.status, 404, "{target}");
        // Refused by the cache, not looked up: no `Cache-Status`.
        assert_eq!(reply.cache_status(), "", "{target}");
    }
    for target in [
        "/files/..%2Fprivate/key",
        "/files/%2e%2e/lists/index.json",
        "/files/a%2fb",
    ] {
        let reply = cache.get(target).await;
        assert_eq!(reply.status, 400, "{target}");
    }
    for method in ["POST", "PUT"] {
        let reply = cache.send(method, "/files/tool.tar.gz", &[]).await;
        assert_eq!(reply.status, 405, "{method}");
        assert_eq!(reply.cache_status(), "", "{method}");
        assert_eq!(reply.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.upstream.total(), 0, "the upstream was asked");
    cache.stop().await;
}

#[tokio::test]
async fn redirects_are_followed_and_keyed_by_the_clients_url() {
    let cache = Cache::start().await;
    let first = cache.get("/files/latest/tool.tar.gz").await;
    assert_eq!((first.status, first.text().as_str()), (200, "tool v2"));
    assert_eq!(cache.upstream.count("/storage/blob?sig=1"), 1);
    cache.committed("/files/latest/tool.tar.gz").await;
    // A hit under the client's URL, though the signed URL would differ now.
    let second = cache.get("/files/latest/tool.tar.gz").await;
    assert_eq!(second.text(), "tool v2");
    assert_eq!(cache.upstream.count("/files/latest/tool.tar.gz"), 1);
    assert_eq!(cache.upstream.total(), 3, "one request per hop, once");
    cache.stop().await;
}

#[tokio::test]
async fn ranges_and_head_are_served() {
    let cache = Cache::start().await;
    let all = data();
    let miss = cache
        .send("GET", "/files/v1/data.bin", &[("range", "bytes=10-19")])
        .await;
    assert_eq!(miss.status, 206);
    assert_eq!(miss.body, all[10..20]);
    // Upstream answered the whole file (200), the client a range of it.
    assert_eq!(miss.cache_status(), STREAMED);
    cache.committed("/files/v1/data.bin").await;
    let hit = cache
        .send("GET", "/files/v1/data.bin", &[("range", "bytes=990-")])
        .await;
    assert_eq!(hit.status, 206);
    assert_eq!(hit.header("content-range"), "bytes 990-999/1000");
    assert_eq!(hit.cache_status(), HIT);
    assert_eq!(hit.body, all[990..]);
    let head = cache.send("HEAD", "/files/v1/data.bin", &[]).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), "1000");
    assert_eq!(head.header("accept-ranges"), "bytes");
    assert_eq!(head.body, b"");
    assert_eq!(head.cache_status(), HIT);
    assert_eq!(cache.upstream.count("/files/v1/data.bin"), 1);
    // A HEAD that misses is fetched with GET and fills the cache.
    let head = cache.send("HEAD", "/files/v1/head.bin", &[]).await;
    assert_eq!((head.status, head.header("content-length")), (200, "7"));
    assert_eq!(head.cache_status(), STREAMED);
    cache.committed("/files/v1/head.bin").await;
    assert_eq!(cache.get("/files/v1/head.bin").await.text(), "tool v1");
    let requests = cache.upstream.requests("/files/v1/head.bin");
    assert_eq!(requests.len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_404_is_remembered() {
    let cache = Cache::start().await;
    let first = cache.get("/files/v1/missing.tar.gz").await;
    assert_eq!(first.status, 404);
    assert_eq!(
        first.cache_status(),
        "cachedaddy; fwd=uri-miss; fwd-status=404"
    );
    let second = cache.get("/files/v1/missing.tar.gz").await;
    assert_eq!(second.status, 404);
    assert_eq!(second.cache_status(), HIT, "remembered");
    assert_eq!(cache.upstream.count("/files/v1/missing.tar.gz"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_404_is_asked_again_past_the_negative_ttl() {
    let cache = Cache::start_with_ttl(TTL).await;
    assert_eq!(cache.get("/files/v1/missing.tar.gz").await.status, 404);
    // Past the cache's negative_ttl.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    assert_eq!(cache.get("/files/v1/missing.tar.gz").await.status, 404);
    assert_eq!(cache.upstream.count("/files/v1/missing.tar.gz"), 2);
    cache.stop().await;
}

#[tokio::test]
async fn a_stale_copy_is_served_when_the_upstream_fails() {
    let cache = Cache::start_with_ttl(TTL).await;
    assert_eq!(
        cache.get("/lists/flaky.json").await.text(),
        "flaky but fine"
    );
    cache.committed("/lists/flaky.json").await;
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let stale = cache.get("/lists/flaky.json").await;
    assert_eq!(
        (stale.status, stale.text().as_str()),
        (200, "flaky but fine")
    );
    assert!(
        stale.header("warning").contains("110"),
        "{:?}",
        stale.headers
    );
    assert_eq!(stale.cache_status(), "cachedaddy; hit; detail=stale");
    assert_eq!(cache.upstream.count("/lists/flaky.json"), 2);
    cache.stop().await;
}

#[tokio::test]
async fn thirty_two_cold_clients_make_one_upstream_fetch() {
    let cache = Arc::new(Cache::start().await);
    let mut clients = Vec::new();
    for _ in 0..32 {
        let cache = Arc::clone(&cache);
        clients.push(tokio::spawn(async move {
            cache.get("/files/slow/big.bin").await
        }));
    }
    let mut bodies = HashMap::new();
    let mut statuses: HashMap<String, usize> = HashMap::new();
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(reply.status, 200);
        *statuses.entry(reply.cache_status().to_owned()).or_default() += 1;
        *bodies.entry(reply.body).or_insert(0) += 1;
    }
    // One led the fetch; the rest joined it while upstream took its time.
    assert_eq!(
        statuses,
        HashMap::from([
            (STREAMED.to_owned(), 1),
            (format!("{STREAMED}; collapsed"), 31)
        ])
    );
    assert_eq!(bodies.len(), 1, "every client got the same body");
    assert_eq!(bodies.keys().next().unwrap(), &vec![7u8; 256 * 1024]);
    assert_eq!(cache.upstream.count("/files/slow/big.bin"), 1);
    Arc::into_inner(cache).unwrap().stop().await;
}

#[tokio::test]
async fn a_pass_through_path_is_forwarded_every_time() {
    let cache = Cache::start().await;
    for _ in 0..2 {
        let reply = cache.get("/pass/now.txt").await;
        assert_eq!((reply.status, reply.text().as_str()), (200, "now"));
        assert_eq!(
            reply.cache_status(),
            "cachedaddy; fwd=bypass; fwd-status=200"
        );
    }
    assert_eq!(cache.upstream.count("/pass/now.txt"), 2);
    cache.stop().await;
}

#[tokio::test]
async fn cache_status_false_leaves_the_field_out() {
    let cache = Cache::start_with(HOUR, "cache_status = false").await;
    let miss = cache.get("/files/v1/tool.tar.gz").await;
    cache.committed("/files/v1/tool.tar.gz").await;
    let hit = cache.get("/files/v1/tool.tar.gz").await;
    for reply in [miss, hit] {
        assert_eq!(reply.text(), "tool v1");
        assert_eq!(reply.headers.get("cache-status"), None, "{reply:?}");
    }
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints the presets expanded.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/http.toml");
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
    for expanded in [
        r#"upstream = ["https://codeload.github.com"]"#,
        r#"path = "/*/*/legacy.zip/{sha}""#,
        r#"upstream = ["https://mise-versions.jdx.dev"]"#,
        r#"path = "/*/*/releases/download/**""#,
        r#"github_api = "https://api.github.com""#,
        r#"upstream = ["https://api.github.com"]"#,
        r#"upstream = ["https://formulae.brew.sh/api"]"#,
        r#"upstream = ["https://vuln.go.dev"]"#,
        r#"upstream = ["https://pkg.julialang.org"]"#,
        "rewrite_links = true",
    ] {
        assert!(stdout.contains(expanded), "{expanded} not in:\n{stdout}");
    }
}
