//! The `freebsd` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake pkg repository on 127.0.0.1
//! inside the test, which can publish a new build mid-test. No other network.
#![cfg(all(feature = "proto-freebsd", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// The catalogue TTL of a test that waits for it to expire.
const TTL: Duration = Duration::from_millis(1500);

/// The catalogue TTL of every other test.
const HOUR: Duration = Duration::from_secs(3600);

/// The repository below the cache, as a client's `url` names it with its `${ABI}` filled in.
const REPO: &str = "/freebsd/FreeBSD:14:amd64/latest";

/// The same repository on the fake upstream.
const UPSTREAM: &str = "/pkg/FreeBSD:14:amd64/latest";

/// `meta.conf`, which never changes between builds (as on the project's own repositories).
const META: &str = "version = 2;\npacking_format = \"tzst\";\nmanifests = \"packagesite.yaml\";\n\
data = \"data\";\nfilesite = \"files\";\nmanifests_archive = \"packagesite\";\n\
filesite_archive = \"files\";\n";

/// Its `Last-Modified`, long before any build's.
const META_MODIFIED: &str = "Mon, 20 Jul 2026 17:02:36 GMT";

/// A package named by its hash, as `pkg repo --hash` writes it.
const HASHED: &str = "All/Hashed/jq-1.8.1~2$abcdefgh.pkg";

// ---------------------------------------------------------------------------------------------
// The fake repository, whose build can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published build, from 1.
    build: AtomicUsize,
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
        self.build.fetch_add(1, Ordering::SeqCst);
    }
}

/// A build's catalogue archive (its signature inside, as `pkg repo` writes it; never read by the
/// cache).
fn data(build: usize) -> String {
    format!("data.sig\0signed\0{{\"packages\":[{{\"name\":\"jq\",\"build\":{build}}}]}}")
}

/// A package not named by its hash, rebuilt in place by each build.
fn rebuilt(build: usize) -> String {
    format!("curl, as build {build} linked it")
}

/// `Latest/pkg.pkg` and its signature, by build.
fn bootstrap(build: usize) -> String {
    format!("pkg {build}")
}

fn signature(build: usize) -> String {
    format!("signature of pkg {build}")
}

const PACKAGE: &[u8] = b"\x28\xb5\x2f\xfd a fake package";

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

/// A file that changes with each build: answered with its `ETag`, 304 when the request has it.
fn versioned(
    request: &http::Request<Incoming>,
    build: usize,
    name: &str,
    body: String,
) -> http::Response<Full<Bytes>> {
    let etag = format!("\"{name}{build}\"");
    let day = ["Tue", "Wed", "Thu", "Fri"][build - 1];
    let modified = format!("{day}, 0{build} Dec 2026 00:45:00 GMT");
    let headers = [
        ("etag", etag.as_str()),
        ("last-modified", modified.as_str()),
    ];
    if request
        .headers()
        .get("if-none-match")
        .is_some_and(|v| v.to_str().unwrap() == etag)
    {
        reply(304, &headers, "")
    } else {
        reply(200, &headers, body)
    }
}

fn answer(
    state: &FakeRepository,
    request: &http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state.seen.lock().unwrap().push(target.clone());
    let build = state.build.load(Ordering::SeqCst);
    let Some(below) = target.strip_prefix(&format!("{UPSTREAM}/")) else {
        return reply(404, &[], "not here");
    };
    match below {
        "meta.conf" => {
            let headers = [("etag", "\"meta\""), ("last-modified", META_MODIFIED)];
            if request
                .headers()
                .get("if-none-match")
                .is_some_and(|v| v == "\"meta\"")
            {
                reply(304, &headers, "")
            } else {
                reply(200, &headers, META)
            }
        }
        "data.pkg" => versioned(request, build, "data", data(build)),
        "All/curl-8.17.0.pkg" => versioned(request, build, "curl", rebuilt(build)),
        "Latest/pkg.pkg" => versioned(request, build, "pkg", bootstrap(build)),
        "Latest/pkg.pkg.sig" => versioned(request, build, "sig", signature(build)),
        // `~` arrives encoded, `$` as it is.
        "All/Hashed/jq-1.8.1%7E2$abcdefgh.pkg" => reply(200, &[], PACKAGE),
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
    upstream: SocketAddr,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// A cache with this catalogue TTL.
    async fn start(ttl: Duration) -> Self {
        let (upstream, repository) = start_repository().await;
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
            name = "freebsd"
            type = "freebsd"
            hosts = ["pkg.test", "localhost"]
            index_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/freebsd"
            upstream = "http://localhost:{port}/pkg"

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
            port = upstream.port(),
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
            _scratch: scratch,
        }
    }

    /// A request as pkg's fetcher sends it: origin-form with `Host`, or absolute-form to a
    /// proxy, with any further fields.
    async fn send(&self, method: &str, host: &str, target: &str, fields: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", host)
            .header("user-agent", "pkg/2.9.4");
        for (name, value) in fields {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::new())).unwrap())
            .await
            .expect("a response head");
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
        self.send("GET", "pkg.test", &format!("{REPO}/{path}"), &[])
            .await
    }

    /// The number of times upstream was asked for `path` below the repository.
    fn asked(&self, path: &str) -> usize {
        self.repository.count(&format!("{UPSTREAM}/{path}"))
    }

    /// Waits for every fetch to leave, then checks that `path` (below the repository) is stored.
    async fn committed(&self, path: &str) {
        let key = EntryKey {
            cache: CacheName::new("freebsd").unwrap(),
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
async fn the_catalogue_and_packages_are_served_cold_then_warm() {
    let cache = Cache::start(HOUR).await;
    // `pkg update`, then `pkg fetch`.
    let meta = cache.get("meta.conf").await;
    assert_eq!(meta.status, 200);
    assert_eq!(meta.text(), META);
    assert_eq!(meta.header("last-modified"), META_MODIFIED);
    assert_eq!(cache.get("data.pkg").await.text(), data(1), "as signed");
    assert_eq!(cache.get(HASHED).await.bytes(), PACKAGE);
    for path in ["meta.conf", "data.pkg", HASHED] {
        cache.committed(path).await;
    }
    let upstream = cache.repository.total();
    assert_eq!(cache.get("meta.conf").await.text(), META);
    assert_eq!(cache.get("data.pkg").await.text(), data(1));
    assert_eq!(cache.get(HASHED).await.bytes(), PACKAGE);
    // Both spellings of `~` and `$` are one entry.
    assert_eq!(
        cache
            .get("All/Hashed/jq-1.8.1%7e2%24abcdefgh.pkg")
            .await
            .bytes(),
        PACKAGE
    );
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    cache.stop().await;
}

#[tokio::test]
async fn pkg_update_with_a_current_catalogue_is_answered_not_modified() {
    let cache = Cache::start(HOUR).await;
    assert_eq!(cache.get("meta.conf").await.status, 200);
    let data = cache.get("data.pkg").await;
    cache.committed("meta.conf").await;
    cache.committed("data.pkg").await;
    // pkg sends its catalogue's time as If-Modified-Since, for meta.conf and the archive alike.
    let since = data.header("last-modified").to_owned();
    assert!(!since.is_empty(), "served with its Last-Modified");
    for path in ["meta.conf", "data.pkg"] {
        let again = cache
            .send(
                "GET",
                "pkg.test",
                &format!("{REPO}/{path}"),
                &[("if-modified-since", &since)],
            )
            .await;
        assert_eq!(again.status, 304, "{path}");
    }
    cache.stop().await;
}

#[tokio::test]
async fn revalidating_meta_conf_revalidates_the_catalogue_and_unhashed_packages() {
    let cache = Cache::start(TTL).await;
    assert_eq!(cache.get("meta.conf").await.text(), META);
    cache.committed("meta.conf").await;
    let meta_stored = Instant::now();
    // Fetched after meta.conf: fresh until a TTL after this.
    tokio::time::sleep(TTL / 2).await;
    assert_eq!(cache.get("data.pkg").await.text(), data(1));
    assert_eq!(cache.get("All/curl-8.17.0.pkg").await.text(), rebuilt(1));
    cache.committed("data.pkg").await;
    cache.committed("All/curl-8.17.0.pkg").await;
    cache.repository.publish();
    // meta.conf past its TTL, revalidated (unchanged: 304); the archive and the package still
    // within theirs, but fetched before that revalidation.
    tokio::time::sleep_until(meta_stored + TTL + Duration::from_millis(100)).await;
    assert_eq!(cache.get("meta.conf").await.text(), META);
    cache.committed("meta.conf").await;
    assert_eq!(cache.asked("meta.conf"), 2, "meta.conf was revalidated");
    assert_eq!(
        cache.get("data.pkg").await.text(),
        data(2),
        "the new build's catalogue, not the one fetched before meta.conf was revalidated"
    );
    assert_eq!(
        cache.get("All/curl-8.17.0.pkg").await.text(),
        rebuilt(2),
        "the package as the new catalogue names it"
    );
    cache.committed("data.pkg").await;
    // Renewed after meta.conf: fresh again, from storage.
    let asked = cache.asked("data.pkg");
    assert_eq!(cache.get("data.pkg").await.text(), data(2));
    assert_eq!(cache.asked("data.pkg"), asked);
    cache.stop().await;
}

#[tokio::test]
async fn a_latest_signature_is_refetched_after_the_file_it_signs() {
    let cache = Cache::start(TTL).await;
    assert_eq!(cache.get("Latest/pkg.pkg").await.text(), bootstrap(1));
    cache.committed("Latest/pkg.pkg").await;
    let file_stored = Instant::now();
    tokio::time::sleep(TTL / 2).await;
    assert_eq!(cache.get("Latest/pkg.pkg.sig").await.text(), signature(1));
    cache.committed("Latest/pkg.pkg.sig").await;
    cache.repository.publish();
    // The base system's bootstrap: the file, then its signature, which is still within its TTL
    // but older than the file now served.
    tokio::time::sleep_until(file_stored + TTL + Duration::from_millis(100)).await;
    assert_eq!(cache.get("Latest/pkg.pkg").await.text(), bootstrap(2));
    cache.committed("Latest/pkg.pkg").await;
    assert_eq!(
        cache.get("Latest/pkg.pkg.sig").await.text(),
        signature(2),
        "the signature of the file served, not of the one before it"
    );
    cache.stop().await;
}

#[tokio::test]
async fn pkg_through_http_proxy_reaches_the_same_entries() {
    let cache = Cache::start(HOUR).await;
    assert_eq!(cache.get(HASHED).await.status, 200);
    cache.committed(HASHED).await;
    let authority = format!("localhost:{}", cache.upstream.port());
    let proxied = cache
        .send(
            "GET",
            &authority,
            &format!("http://{authority}{UPSTREAM}/All/Hashed/jq-1.8.1~2$abcdefgh.pkg"),
            &[],
        )
        .await;
    assert_eq!(proxied.bytes(), PACKAGE);
    assert_eq!(
        cache.asked("All/Hashed/jq-1.8.1%7E2$abcdefgh.pkg"),
        1,
        "one entry, by path or by proxy"
    );
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_allowlist_are_refused_without_asking_upstream() {
    let cache = Cache::start(HOUR).await;
    for method in ["POST", "PUT"] {
        let write = cache
            .send(method, "pkg.test", &format!("{REPO}/meta.conf"), &[])
            .await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.get("").await.status, 404, "no directory listing");
    assert_eq!(cache.get("index.html").await.status, 404);
    assert_eq!(cache.get("meta").await.status, 404);
    assert_eq!(
        cache
            .send("GET", "pkg.test", "/other/latest/meta.conf", &[])
            .await
            .status,
        404
    );
    assert_eq!(cache.get("%2e%2e/meta.conf").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/freebsd.toml"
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
        r#"index_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/freebsd""#,
        r#"paths = ["/**/meta.conf", "/**/meta.txz", "/**/*.pkg", "/**/*.tzst", "/**/*.txz", "/**/*.tbz", "/**/*.tgz", "/**/*.tar", "/**/Latest/*.sig"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
