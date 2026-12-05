//! The `cran` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake repository on 127.0.0.1 inside the test, which can
//! publish a new index (moving the superseded package to its archive), or fail, mid-test. No
//! other network.
#![cfg(all(feature = "proto-cran", feature = "blob-fs", feature = "meta-redb"))]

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

// ---------------------------------------------------------------------------------------------
// The fake repository, whose index can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published index, from 1: version `n` of `demo` is current, every older one archived.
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

/// The index naming version `n` of `demo`, as R's `write_PACKAGES` writes it.
fn index(version: usize) -> String {
    format!("Package: demo\nVersion: {version}.0\nMD5sum: 0123456789abcdef0123456789abcdef\n\n")
}

/// The tarball of version `n` of `demo`.
fn tarball(version: usize) -> String {
    format!("gzip demo {version}.0")
}

const ZIP: &[u8] = b"PK\x03\x04 a fake binary";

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
    let version_of = |file: &str| -> Option<usize> {
        file.strip_prefix("demo_")?
            .strip_suffix(".0.tar.gz")?
            .parse()
            .ok()
    };
    // A mirror that has not synced anything yet.
    if target.starts_with("/lagging/") {
        return reply(404, &[], "not yet");
    }
    let Some(path) = target.strip_prefix("/repo/") else {
        return reply(404, &[], "not here");
    };
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["src", "contrib", "PACKAGES"] => {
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
        ["src", "contrib", file] if version_of(file) == Some(version) => {
            reply(200, &[], tarball(version))
        }
        ["src", "contrib", "Archive", "demo", file] => match version_of(file) {
            Some(n) if n < version => reply(200, &[], tarball(n)),
            _ => reply(404, &[], "not archived"),
        },
        ["bin", "windows", "contrib", "4.5", "demo_1.0.zip"] => reply(200, &[], ZIP),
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

// ---------------------------------------------------------------------------------------------
// The cache.

struct Cache {
    repository: Arc<FakeRepository>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    ttl: Duration,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        Self::start_with(HOUR, false).await
    }

    /// A cache with this index TTL; with `lagging_first`, its first upstream mirror answers 404
    /// to everything.
    async fn start_with(ttl: Duration, lagging_first: bool) -> Self {
        let (upstream, repository) = start_repository().await;
        let live = format!("\"http://localhost:{}/repo\"", upstream.port());
        let upstreams = if lagging_first {
            format!("[\"http://localhost:{}/lagging\", {live}]", upstream.port())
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
            name = "cran"
            type = "cran"
            hosts = ["cran.test"]
            index_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/cran"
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
            address,
            server: Some(server),
            fetcher,
            instances,
            ttl,
            _scratch: scratch,
        }
    }

    /// A request as R sends it.
    async fn send(&self, method: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "cran.test")
            .header(
                "user-agent",
                "R (4.5.2 x86_64-pc-linux-gnu x86_64 linux-gnu)",
            )
            .header("pragma", "no-cache")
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
        self.send("GET", &format!("/cran/{path}")).await
    }

    /// Waits for every fetch to leave, then checks that `key` (below the repository) is stored.
    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("cran").unwrap(),
            key: CacheKey::new(format!("/cran/{key}")),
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
    let first = cache.get("src/contrib/PACKAGES").await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), index(1), "served as upstream wrote it");
    assert_eq!(
        cache.get("src/contrib/demo_1.0.tar.gz").await.text(),
        tarball(1)
    );
    assert_eq!(
        cache
            .get("bin/windows/contrib/4.5/demo_1.0.zip")
            .await
            .bytes(),
        ZIP
    );
    cache.committed("src/contrib/PACKAGES").await;
    cache
        .committed("src/contrib/Archive/demo/demo_1.0.tar.gz")
        .await;
    cache
        .committed("bin/windows/contrib/4.5/demo_1.0.zip")
        .await;
    let upstream = cache.repository.total();
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(1));
    assert_eq!(
        cache.get("src/contrib/demo_1.0.tar.gz").await.text(),
        tarball(1)
    );
    // The archived path is the same entry.
    assert_eq!(
        cache
            .get("src/contrib/Archive/demo/demo_1.0.tar.gz")
            .await
            .text(),
        tarball(1)
    );
    assert_eq!(
        cache
            .get("bin/windows/contrib/4.5/demo_1.0.zip")
            .await
            .bytes(),
        ZIP
    );
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_package_superseded_since_its_index_was_read_is_fetched_from_the_archive() {
    let cache = Cache::start().await;
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(1));
    // Version 2 is out: version 1 moved to the archive, but the cached index still names it.
    cache.repository.publish();
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(1));
    let moved = cache.get("src/contrib/demo_1.0.tar.gz").await;
    assert_eq!(moved.status, 200, "{moved:?}");
    assert_eq!(moved.text(), tarball(1));
    assert_eq!(
        cache.repository.count("/repo/src/contrib/demo_1.0.tar.gz"),
        1
    );
    assert_eq!(
        cache
            .repository
            .count("/repo/src/contrib/Archive/demo/demo_1.0.tar.gz"),
        1
    );
    // The current version asked by its archived path: the archive first, then src/contrib.
    let current = cache.get("src/contrib/Archive/demo/demo_2.0.tar.gz").await;
    assert_eq!(current.text(), tarball(2));
    assert_eq!(
        cache.repository.count("/repo/src/contrib/demo_2.0.tar.gz"),
        1
    );
    // Neither here nor there: 404, both asked once, then remembered.
    assert_eq!(cache.get("src/contrib/demo_9.0.tar.gz").await.status, 404);
    assert_eq!(cache.get("src/contrib/demo_9.0.tar.gz").await.status, 404);
    assert_eq!(
        cache
            .repository
            .count("/repo/src/contrib/Archive/demo/demo_9.0.tar.gz"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn the_index_is_revalidated_past_its_ttl_and_the_last_good_one_served_when_upstream_fails() {
    let cache = Cache::start_with(TTL, false).await;
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(1));
    cache.committed("src/contrib/PACKAGES").await;
    let stored = Instant::now();
    cache.repository.publish();
    assert_eq!(
        cache.get("src/contrib/PACKAGES").await.text(),
        index(1),
        "fresh: from storage"
    );
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(2));
    cache.committed("src/contrib/PACKAGES").await;
    let stored = Instant::now();
    cache.repository.down.store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let stale = cache.get("src/contrib/PACKAGES").await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.text(), index(2), "the last good index");
    assert_eq!(cache.repository.count("/repo/src/contrib/PACKAGES"), 3);
    cache.stop().await;
}

#[tokio::test]
async fn a_mirror_missing_a_file_passes_to_the_next() {
    let cache = Cache::start_with(HOUR, true).await;
    assert_eq!(cache.get("src/contrib/PACKAGES").await.text(), index(1));
    assert_eq!(
        cache.get("src/contrib/demo_1.0.tar.gz").await.text(),
        tarball(1)
    );
    assert_eq!(
        cache
            .repository
            .count("/lagging/src/contrib/demo_1.0.tar.gz"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_layout_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache.send(method, "/cran/src/contrib/PACKAGES").await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    for path in [
        "src/contrib/",
        "src/contrib/Archive/demo/",
        "web/packages/demo/index.html",
        "bin/windows/base/R-4.5.2-win.exe",
    ] {
        assert_eq!(cache.get(path).await.status, 404, "{path}");
    }
    assert_eq!(
        cache
            .send("GET", "/other/src/contrib/PACKAGES")
            .await
            .status,
        404
    );
    assert_eq!(cache.get("src/contrib/%2e%2e/PACKAGES").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/cran.toml");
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
        r#"index_ttl = "5m""#,
        r#"binary_ttl = "1d""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/cran""#,
        r#"path = "/bioc""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
