//! The `apt` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake repository on 127.0.0.1 inside the test, which can
//! publish a new release mid-test. No other network.
#![cfg(all(feature = "proto-apt", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use tokio::time::Instant;

/// The release TTL of a test that waits for releases to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The release TTL of every other test: no test asserts freshness on a clock that a slow runner
/// can outrun.
const HOUR: Duration = Duration::from_secs(3600);

// ---------------------------------------------------------------------------------------------
// The fake repository: one suite, `stable`, whose release can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published release, from 1.
    version: AtomicUsize,
    /// While set, every answer is a 502.
    down: AtomicBool,
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl FakeRepository {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == target)
            .count()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn publish(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

fn packages(version: usize) -> String {
    format!(
        "Package: hello\nVersion: {version}.0\nFilename: pool/main/h/hello/hello_1.0_amd64.deb\n"
    )
}

/// A release listing its `Packages` by size and SHA-256, as a real one does (unsigned here; the
/// cache never reads it).
fn release(version: usize) -> String {
    let packages = packages(version);
    format!(
        "Origin: Fake\nSuite: stable\nDate: release {version}\nAcquire-By-Hash: yes\nSHA256:\n {} {} main/binary-amd64/Packages\n",
        hex(packages.as_bytes()),
        packages.len()
    )
}

/// The `Packages` hash a release names.
fn listed(release: &[u8]) -> String {
    let text = String::from_utf8_lossy(release);
    let line = text
        .lines()
        .find(|line| line.ends_with("main/binary-amd64/Packages"))
        .unwrap();
    line.split_whitespace().next().unwrap().to_owned()
}

const DEB: &[u8] = b"!<arch>\ndebian-binary   a fake package";

/// The signing key the repository publishes beside its archive, re-signed with each release.
fn signing_key(version: usize) -> String {
    format!(
        "-----BEGIN PGP PUBLIC KEY BLOCK-----\nkey, signatures of release {version}\n-----END PGP PUBLIC KEY BLOCK-----\n"
    )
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

fn answer(
    state: &FakeRepository,
    request: &http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state
        .seen
        .lock()
        .unwrap()
        .push((target.clone(), request.headers().clone()));
    if state.down.load(Ordering::SeqCst) {
        return reply(502, &[], "down");
    }
    let version = state.version.load(Ordering::SeqCst);
    let conditional = |etag: String, body: String| {
        if request
            .headers()
            .get("if-none-match")
            .is_some_and(|v| v.to_str().unwrap() == etag)
        {
            reply(304, &[("etag", &etag)], "")
        } else {
            reply(200, &[("etag", &etag)], body)
        }
    };
    let by_hash = "/repo/dists/stable/main/binary-amd64/by-hash/SHA256/";
    match target.as_str() {
        "/repo/dists/stable/InRelease" => conditional(format!("\"r{version}\""), release(version)),
        "/repo/ACCC4CF8.asc" => conditional(format!("\"k{version}\""), signing_key(version)),
        "/repo/dists/stable/main/binary-amd64/Packages" => {
            conditional(format!("\"p{version}\""), packages(version))
        }
        "/repo/pool/main/h/hello/hello_1.0_amd64.deb" => reply(
            200,
            &[("content-type", "application/vnd.debian.binary-package")],
            DEB,
        ),
        "/repo/pool/main/g/gcc/g%2B%2B_1.0_amd64.deb" => reply(200, &[], "g++"),
        path if path.starts_with(by_hash) => {
            let digest = &path[by_hash.len()..];
            // Every version stays published by hash (the format's rule: the current one and
            // older ones), and one lies.
            if let Some(v) = (1..=version).find(|&v| hex(packages(v).as_bytes()) == digest) {
                reply(200, &[], packages(v))
            } else if digest == hex(b"the truth") {
                reply(200, &[], "a lie")
            } else {
                reply(404, &[], "")
            }
        }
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
    /// The release TTL it runs with.
    ttl: Duration,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// A cache whose releases stay fresh for the whole test.
    async fn start() -> Self {
        Self::start_with_ttl(HOUR).await
    }

    async fn start_with_ttl(ttl: Duration) -> Self {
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
            name = "apt"
            type = "apt"
            hosts = ["apt.test", "localhost"]
            release_ttl = "{ttl}ms"
            key_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/fake"
            upstream = "http://localhost:{port}/repo"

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
            ttl,
            _scratch: scratch,
        }
    }

    /// A request as apt sends it: origin-form with `Host`, or absolute-form to a proxy.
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
            .header("user-agent", "Debian APT-HTTP/1.3 (3.2.1)")
            .header("cache-control", "max-age=0")
            .header("authorization", "Basic Y2xpZW50OnNlY3JldA==")
            .body(Full::new(Bytes::new()))
            .unwrap();
        // The head always arrives, also before a body that fails verification.
        let response = sender.send_request(request).await.expect("a response head");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            // A body that fails part way (a digest mismatch) arrives cut: no body.
            body: body
                .collect()
                .await
                .map_or_else(|_| None, |b| Some(b.to_bytes().to_vec())),
        }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send("GET", "apt.test", path).await
    }

    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("apt").unwrap(),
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

/// The first `apt-get update` of a test, with the index fetched half a TTL after its release
/// was stored: fresh by its own TTL past the release's expiry, so only the bond revalidates it
/// then. Returns when the release was stored (it was fetched no later), so that a test waits for
/// its expiry from there: a slow runner only makes the release older and the index younger.
async fn first_update(cache: &Cache) -> (Instant, Reply, Reply) {
    let release = cache.get("/fake/dists/stable/InRelease").await;
    cache.committed("/fake/dists/stable/InRelease").await;
    let stored = Instant::now();
    tokio::time::sleep_until(stored + cache.ttl / 2).await;
    let packages = cache
        .get("/fake/dists/stable/main/binary-amd64/Packages")
        .await;
    cache
        .committed("/fake/dists/stable/main/binary-amd64/Packages")
        .await;
    (stored, release, packages)
}

/// Past the release's TTL (it was stored at `stored`), inside its index's own.
async fn past_the_release_ttl(cache: &Cache, stored: Instant) {
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
}

/// What `apt-get update` does by name: the release, then the index it lists.
async fn update(cache: &Cache) -> (Reply, Reply) {
    let release = cache.get("/fake/dists/stable/InRelease").await;
    let packages = cache
        .get("/fake/dists/stable/main/binary-amd64/Packages")
        .await;
    (release, packages)
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn release_files_pool_files_and_by_hash_are_served_cold_then_warm() {
    let cache = Cache::start().await;
    let release = cache.get("/fake/dists/stable/InRelease").await;
    assert_eq!(release.status, 200);
    assert_eq!(
        release.text(),
        self::release(1),
        "served as upstream signed it"
    );
    let deb = cache
        .get("/fake/pool/main/h/hello/hello_1.0_amd64.deb")
        .await;
    assert_eq!(deb.status, 200);
    assert_eq!(deb.bytes(), DEB);
    assert_eq!(
        deb.header("content-type"),
        "application/vnd.debian.binary-package"
    );
    let by_hash = format!(
        "/fake/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
        listed(release.bytes())
    );
    assert_eq!(cache.get(&by_hash).await.text(), packages(1));
    cache.committed("/fake/dists/stable/InRelease").await;
    cache
        .committed("/fake/pool/main/h/hello/hello_1.0_amd64.deb")
        .await;
    let upstream = cache.repository.total();
    assert_eq!(
        cache.get("/fake/dists/stable/InRelease").await.body,
        release.body
    );
    assert_eq!(
        cache
            .get("/fake/pool/main/h/hello/hello_1.0_amd64.deb")
            .await
            .bytes(),
        DEB
    );
    assert_eq!(cache.get(&by_hash).await.text(), packages(1));
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    // apt's own spelling (`+` encoded, lowercase) and curl's are one object, fetched as apt
    // sends it.
    assert_eq!(
        cache
            .get("/fake/pool/main/g/gcc/g%2b%2b_1.0_amd64.deb")
            .await
            .text(),
        "g++"
    );
    assert_eq!(
        cache
            .get("/fake/pool/main/g/gcc/g++_1.0_amd64.deb")
            .await
            .text(),
        "g++"
    );
    assert_eq!(
        cache
            .repository
            .count("/repo/pool/main/g/gcc/g%2B%2B_1.0_amd64.deb"),
        1
    );
    // The client's credentials never go upstream.
    for (_, headers) in cache.repository.seen.lock().unwrap().iter() {
        assert!(headers.get("authorization").is_none());
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_by_hash_file_that_does_not_match_its_name_is_refused() {
    let cache = Cache::start().await;
    let path = format!(
        "/fake/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
        hex(b"the truth")
    );
    let lie = cache.get(&path).await;
    assert_eq!(lie.status, 200, "{lie:?}");
    assert_eq!(lie.body, None, "a mismatch is never served whole");
    // The cut body can reach the client before the failed fetch leaves; a request then would
    // join it rather than ask again.
    cache.fetcher.idle().await;
    cache.get(&path).await;
    let upstream = format!(
        "/repo/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
        hex(b"the truth")
    );
    assert_eq!(
        cache.repository.count(&upstream),
        2,
        "nothing was stored: asked again"
    );
    cache.stop().await;
}

#[tokio::test]
async fn while_its_release_is_fresh_the_old_release_and_index_are_served_together() {
    let cache = Cache::start().await;
    let (release, packages) = update(&cache).await;
    assert_eq!(listed(release.bytes()), hex(packages.bytes()));
    cache.committed("/fake/dists/stable/InRelease").await;
    cache
        .committed("/fake/dists/stable/main/binary-amd64/Packages")
        .await;
    // The archive publishes a new release. While the cached one is fresh, the cache serves the
    // old release and the old index together, from storage.
    cache.repository.publish();
    let (release, packages) = update(&cache).await;
    assert_eq!(release.text(), self::release(1));
    assert_eq!(
        listed(release.bytes()),
        hex(packages.bytes()),
        "no Hash Sum mismatch"
    );
    assert_eq!(cache.repository.count("/repo/dists/stable/InRelease"), 1);
    assert_eq!(
        cache
            .repository
            .count("/repo/dists/stable/main/binary-amd64/Packages"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn an_index_by_name_always_matches_the_release_the_cache_serves() {
    let cache = Cache::start_with_ttl(TTL).await;
    let (stored, release, packages) = first_update(&cache).await;
    assert_eq!(listed(release.bytes()), hex(packages.bytes()));
    // The archive publishes a new release. Past the TTL the release is revalidated and changed;
    // the index, though fresh by its own TTL, is older than its release now, so it is
    // revalidated too.
    cache.repository.publish();
    past_the_release_ttl(&cache, stored).await;
    let (release, packages) = update(&cache).await;
    assert_eq!(release.text(), self::release(2));
    assert_eq!(
        listed(release.bytes()),
        hex(packages.bytes()),
        "no Hash Sum mismatch"
    );
    assert_eq!(packages.text(), self::packages(2));
    // The old release's index is still served by hash, to clients that still hold it.
    let old = format!(
        "/fake/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
        hex(self::packages(1).as_bytes())
    );
    assert_eq!(cache.get(&old).await.text(), self::packages(1));
    cache.stop().await;
}

#[tokio::test]
async fn a_revalidated_release_revalidates_its_index_even_when_unchanged() {
    let cache = Cache::start_with_ttl(TTL).await;
    let (stored, _, _) = first_update(&cache).await;
    past_the_release_ttl(&cache, stored).await;
    let (release, packages) = update(&cache).await;
    assert_eq!(release.status, 200);
    assert_eq!(packages.text(), self::packages(1));
    let seen = cache.repository.seen.lock().unwrap().clone();
    let conditionals: Vec<&str> = seen
        .iter()
        .filter(|(_, headers)| headers.contains_key("if-none-match"))
        .map(|(target, _)| target.as_str())
        .collect();
    assert_eq!(
        conditionals,
        [
            "/repo/dists/stable/InRelease",
            "/repo/dists/stable/main/binary-amd64/Packages"
        ],
        "both revalidated with a 304"
    );
    cache.stop().await;
}

#[tokio::test]
async fn apt_as_a_proxy_client_reaches_the_same_entries() {
    let cache = Cache::start().await;
    let direct = cache
        .get("/fake/pool/main/h/hello/hello_1.0_amd64.deb")
        .await;
    assert_eq!(direct.status, 200);
    cache
        .committed("/fake/pool/main/h/hello/hello_1.0_amd64.deb")
        .await;
    let authority = format!("localhost:{}", cache.upstream.port());
    // `Acquire::http::Proxy`: absolute-form, the upstream's own host and path.
    let proxied = cache
        .send(
            "GET",
            &authority,
            &format!("http://{authority}/repo/pool/main/h/hello/hello_1.0_amd64.deb"),
        )
        .await;
    assert_eq!(proxied.status, 200);
    assert_eq!(proxied.bytes(), DEB);
    assert_eq!(
        cache
            .repository
            .count("/repo/pool/main/h/hello/hello_1.0_amd64.deb"),
        1,
        "one entry, by path or by proxy"
    );
    // Only the configured repositories: another path on the upstream's host is not served.
    let other = cache
        .send(
            "GET",
            &authority,
            &format!("http://{authority}/elsewhere/dists/x/InRelease"),
        )
        .await;
    assert_eq!(other.status, 404);
    assert_eq!(cache.repository.count("/elsewhere/dists/x/InRelease"), 0);
    // Nor any host the cache does not answer to.
    let stranger = cache
        .send(
            "GET",
            "example.org",
            "http://example.org/repo/dists/stable/InRelease",
        )
        .await;
    assert_eq!(stranger.status, 404);
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_a_repository_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache
            .send(method, "apt.test", "/fake/dists/stable/InRelease")
            .await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.get("/fake/README").await.status, 404);
    assert_eq!(cache.get("/other/dists/stable/InRelease").await.status, 404);
    assert_eq!(cache.get("/fake/dists/%2e%2e/pool/x.deb").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn a_signing_key_beside_the_repository_is_served_cold_then_warm() {
    let cache = Cache::start().await;
    let key = cache.get("/fake/ACCC4CF8.asc").await;
    assert_eq!(key.status, 200, "{key:?}");
    assert_eq!(key.text(), signing_key(1), "upstream's bytes, unchanged");
    cache.committed("/fake/ACCC4CF8.asc").await;
    assert_eq!(cache.get("/fake/ACCC4CF8.asc").await.text(), signing_key(1));
    assert_eq!(
        cache.repository.count("/repo/ACCC4CF8.asc"),
        1,
        "the warm read asks nobody"
    );
    // Only key names at the repository's root: nothing else is asked for.
    for path in ["/fake/keys/ACCC4CF8.asc", "/fake/README", "/fake/gpg.txt"] {
        assert_eq!(cache.get(path).await.status, 404, "{path}");
    }
    assert_eq!(cache.repository.total(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_signing_key_is_revalidated_after_its_ttl_and_served_stale_while_upstream_fails() {
    let cache = Cache::start_with_ttl(TTL).await;
    assert_eq!(cache.get("/fake/ACCC4CF8.asc").await.text(), signing_key(1));
    cache.committed("/fake/ACCC4CF8.asc").await;
    let stored = Instant::now();
    // Unchanged: revalidated with a 304.
    past_the_release_ttl(&cache, stored).await;
    assert_eq!(cache.get("/fake/ACCC4CF8.asc").await.text(), signing_key(1));
    cache.fetcher.idle().await;
    let revalidated = cache
        .repository
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(target, headers)| {
            target == "/repo/ACCC4CF8.asc" && headers.contains_key("if-none-match")
        })
        .count();
    assert_eq!(revalidated, 1, "never immutable: asked again past key_ttl");
    // Upstream fails: the stale key is served rather than an error.
    let stored = Instant::now();
    cache.repository.down.store(true, Ordering::SeqCst);
    past_the_release_ttl(&cache, stored).await;
    let stale = cache.get("/fake/ACCC4CF8.asc").await;
    assert_eq!(stale.status, 200, "{stale:?}");
    assert_eq!(stale.text(), signing_key(1));
    // The key is re-signed upstream: the new one is served once its TTL has passed.
    cache.fetcher.idle().await;
    cache.repository.down.store(false, Ordering::SeqCst);
    cache.repository.publish();
    let stored = Instant::now();
    past_the_release_ttl(&cache, stored).await;
    assert_eq!(cache.get("/fake/ACCC4CF8.asc").await.text(), signing_key(2));
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/apt.toml");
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
        r#"release_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        r#"key_ttl = "1h""#,
        r#"extra_files = ["/*.asc", "/*.gpg", "/*.key", "/gpg"]"#,
        r#"path = "/ubuntu""#,
        r#"upstream = ["http://archive.ubuntu.com/ubuntu", "http://us.archive.ubuntu.com/ubuntu"]"#,
        r#"paths = ["/dists/**", "/pool/**"]"#,
        r#"release_ttl = "1m""#,
        r#"paths = ["/dists/noble/**", "/dists/resolute/**", "/pool/**"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
