//! The `apk` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake repository on 127.0.0.1 inside the test, which can
//! publish a new index, or fail, mid-test. No other network.
#![cfg(all(feature = "proto-apk", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{CacheKey, CacheName, EntryKey};
use cachedaddy_core::{
    Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

/// The index TTL of a test that waits for the index to expire.
const TTL: Duration = Duration::from_millis(1500);

/// The index TTL of every other test.
const HOUR: Duration = Duration::from_secs(3600);

const REPO: &str = "/fake/v3.22/main/x86_64";

// ---------------------------------------------------------------------------------------------
// The fake repository, whose index can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published index, from 1.
    version: AtomicUsize,
    /// Every request fails with a 503.
    down: AtomicBool,
    seen: Mutex<Vec<String>>,
}

impl FakeRepository {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| *seen == target)
            .count()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn publish(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

/// An index (its signature inside, as `abuild-sign` writes it; never read by the cache).
fn index(version: usize) -> String {
    format!(".SIGN.RSA.alpine-devel.rsa.pub\0signed\0P:hello\nV:{version}.0-r0\nC:Q1abc=\n")
}

const APK: &[u8] = b"\x1f\x8b\x08 a fake package";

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

fn answer(
    state: &FakeRepository,
    request: &http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state.seen.lock().unwrap().push(target.clone());
    if state.down.load(Ordering::SeqCst) {
        return reply(503, &[], "down");
    }
    let version = state.version.load(Ordering::SeqCst);
    match target.as_str() {
        "/repo/v3.22/main/x86_64/APKINDEX.tar.gz" => {
            let etag = format!("\"i{version}\"");
            if request
                .headers()
                .get("if-none-match")
                .is_some_and(|v| v.to_str().unwrap() == etag)
            {
                reply(304, &[("etag", &etag)], "")
            } else {
                reply(200, &[("etag", &etag)], index(version))
            }
        }
        "/repo/v3.22/main/x86_64/hello-1.0-r0.apk" => reply(200, &[], APK),
        "/repo/v3.22/main/x86_64/libstdc%2B%2B-14.2.0-r6.apk" => reply(200, &[], "libstdc++"),
        _ => reply(404, &[], "not here"),
    }
}

async fn start_repository() -> (SocketAddr, Arc<FakeRepository>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRepository::default());
    state.publish();
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(answer(&state, &request)) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, state)
}

/// A port nothing listens on: bound without listening, so a connection to it is refused, and
/// held as long as the socket is, so nothing else can take it meanwhile.
fn closed_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

// ---------------------------------------------------------------------------------------------
// The cache.

struct Cache {
    repository: Arc<FakeRepository>,
    upstream: SocketAddr,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    ttl: Duration,
    /// The dead mirror's port, held while the cache runs.
    _closed: Option<(tokio::net::TcpSocket, u16)>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        Self::start_with(HOUR, false).await
    }

    /// A cache with this index TTL; with `dead_first`, its first upstream mirror refuses every
    /// connection.
    async fn start_with(ttl: Duration, dead_first: bool) -> Self {
        let (upstream, repository) = start_repository().await;
        let live = format!("\"http://localhost:{}/repo\"", upstream.port());
        let closed = dead_first.then(closed_port);
        let upstreams = if let Some((_, port)) = &closed {
            format!("[\"http://localhost:{port}/repo\", {live}]")
        } else {
            live
        };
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
            name = "apk"
            type = "apk"
            hosts = ["apk.test", "localhost"]
            index_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/fake"
            upstream = {upstreams}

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
            repository,
            upstream,
            address,
            server: Some(server),
            fetcher,
            instances,
            ttl,
            _closed: closed,
            _scratch: scratch,
        }
    }

    /// A request as apk sends it: origin-form with `Host`, or absolute-form to a proxy.
    async fn send(&self, method: &str, host: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", host)
            .header("user-agent", "apk-tools/2.14.13")
            .header("authorization", "Basic Y2xpZW50OnNlY3JldA==")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.expect("a response head");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body
                .collect()
                .await
                .map_or_else(|_| None, |b| Some(b.to_bytes().to_vec())),
        }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send("GET", "apk.test", &format!("{REPO}/{path}"))
            .await
    }

    /// Waits for every fetch to leave, then checks that `path` (below the repository) is stored.
    async fn committed(&self, path: &str) {
        let key = EntryKey {
            cache: CacheName::new("apk").unwrap(),
            key: CacheKey::new(format!("{REPO}/{path}")),
        };
        self.fetcher.idle().await;
        assert!(
            self.instances
                .metadata
                .get_entry(key.clone())
                .await
                .unwrap()
                .is_some(),
            "{key:?} was never committed"
        );
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    /// `None` if the body was cut off.
    body: Option<Vec<u8>>,
}

impl Reply {
    fn bytes(&self) -> &[u8] {
        self.body.as_deref().expect("a whole body")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn the_index_and_packages_are_served_cold_then_warm() {
    let cache = Cache::start().await;
    let index = cache.get("APKINDEX.tar.gz").await;
    assert_eq!(index.status, 200);
    assert_eq!(index.text(), self::index(1), "served as upstream signed it");
    assert_eq!(cache.get("hello-1.0-r0.apk").await.bytes(), APK);
    cache.committed("APKINDEX.tar.gz").await;
    cache.committed("hello-1.0-r0.apk").await;
    let upstream = cache.repository.total();
    assert_eq!(cache.get("APKINDEX.tar.gz").await.text(), self::index(1));
    assert_eq!(cache.get("hello-1.0-r0.apk").await.bytes(), APK);
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    // `+` sent encoded upstream; both spellings one entry.
    assert_eq!(
        cache.get("libstdc++-14.2.0-r6.apk").await.text(),
        "libstdc++"
    );
    assert_eq!(
        cache.get("libstdc%2b%2b-14.2.0-r6.apk").await.text(),
        "libstdc++"
    );
    assert_eq!(
        cache
            .repository
            .count("/repo/v3.22/main/x86_64/libstdc%2B%2B-14.2.0-r6.apk"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn the_index_is_revalidated_past_its_ttl_and_the_last_good_one_served_when_upstream_fails() {
    let cache = Cache::start_with(TTL, false).await;
    assert_eq!(cache.get("APKINDEX.tar.gz").await.text(), index(1));
    cache.committed("APKINDEX.tar.gz").await;
    let stored = Instant::now();
    cache.repository.publish();
    assert_eq!(
        cache.get("APKINDEX.tar.gz").await.text(),
        index(1),
        "fresh: from storage"
    );
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    assert_eq!(cache.get("APKINDEX.tar.gz").await.text(), index(2));
    cache.committed("APKINDEX.tar.gz").await;
    let stored = Instant::now();
    cache.repository.down.store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let stale = cache.get("APKINDEX.tar.gz").await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.text(), index(2), "the last good index");
    assert_eq!(
        cache
            .repository
            .count("/repo/v3.22/main/x86_64/APKINDEX.tar.gz"),
        3,
        "upstream was asked"
    );
    cache.stop().await;
}

#[tokio::test]
async fn the_next_mirror_is_tried_when_one_is_down() {
    let cache = Cache::start_with(HOUR, true).await;
    assert_eq!(cache.get("APKINDEX.tar.gz").await.text(), index(1));
    assert_eq!(cache.get("hello-1.0-r0.apk").await.bytes(), APK);
    cache.stop().await;
}

#[tokio::test]
async fn apk_through_http_proxy_reaches_the_same_entries() {
    let cache = Cache::start().await;
    assert_eq!(cache.get("hello-1.0-r0.apk").await.status, 200);
    cache.committed("hello-1.0-r0.apk").await;
    let authority = format!("localhost:{}", cache.upstream.port());
    let proxied = cache
        .send(
            "GET",
            &authority,
            &format!("http://{authority}/repo/v3.22/main/x86_64/hello-1.0-r0.apk"),
        )
        .await;
    assert_eq!(proxied.bytes(), APK);
    assert_eq!(
        cache
            .repository
            .count("/repo/v3.22/main/x86_64/hello-1.0-r0.apk"),
        1,
        "one entry, by path or by proxy"
    );
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_allowlist_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache
            .send(method, "apk.test", &format!("{REPO}/APKINDEX.tar.gz"))
            .await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.get("alpine-minirootfs.tar.gz").await.status, 404);
    assert_eq!(
        cache
            .send("GET", "apk.test", "/other/x86_64/APKINDEX.tar.gz")
            .await
            .status,
        404
    );
    assert_eq!(cache.get("%2e%2e/x.apk").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/apk.toml");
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
        r#"index_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/alpine""#,
        r#"paths = ["/**/APKINDEX.tar.gz", "/**/Packages.adb", "/**/*.apk"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
