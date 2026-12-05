//! The `arch` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake pacman repository on 127.0.0.1 inside the test,
//! which can publish a new database, or fail, mid-test. No other network.
#![cfg(all(feature = "proto-arch", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::Write as _;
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
use flate2::Compression;
use flate2::write::GzEncoder;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

/// The database TTL of a test that waits for `core.db` to expire.
const TTL: Duration = Duration::from_millis(1500);

/// The database TTL of every other test.
const HOUR: Duration = Duration::from_secs(3600);

/// The repository's directory below the cache, as pacman's `$repo/os/$arch` makes it.
const REPO: &str = "/archlinux/core/os/x86_64";

/// The package every database version lists, with its true SHA-256.
const HELLO: &str = "hello-1.0-1-x86_64.pkg.tar.zst";
const HELLO_BYTES: &[u8] = b"\x28\xb5\x2f\xfd a fake package";
/// A package the database lists with a SHA-256 that is not its content's.
const LIAR: &str = "liar-1.0-1-x86_64.pkg.tar.zst";
/// A package no database lists.
const STRAY: &str = "stray-1.0-1-any.pkg.tar.zst";

// ---------------------------------------------------------------------------------------------
// The fake repository, whose database can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published database, from 1.
    version: AtomicUsize,
    /// Every request fails with a 503.
    down: AtomicBool,
    /// Only the database signature fails with a 503.
    signature_down: AtomicBool,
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

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

/// One ustar entry, its header and padded data.
fn entry(archive: &mut Vec<u8>, name: &str, kind: u8, data: &[u8]) {
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000644\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
    header[148..156].copy_from_slice(b"        ");
    header[156] = kind;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    archive.extend_from_slice(&header);
    archive.extend_from_slice(data);
    archive.resize(archive.len().div_ceil(512) * 512, 0);
}

/// `core.db` as `repo-add` writes it: a gzip-compressed tar archive with a `desc` per package.
/// Each version lists `hello` with its true SHA-256 and `liar` with a wrong one, and names its
/// version in a package of its own, so two versions differ.
fn database(version: usize) -> Vec<u8> {
    let mut archive = Vec::new();
    for (name, pkgver, file, sha256) in [
        ("hello", "1.0-1", HELLO.to_owned(), hex(HELLO_BYTES)),
        ("liar", "1.0-1", LIAR.to_owned(), hex(b"the truth")),
        (
            "version",
            &format!("{version}-1"),
            format!("version-{version}-1-any.pkg.tar.zst"),
            hex(b"v"),
        ),
    ] {
        let directory = format!("{name}-{pkgver}");
        entry(&mut archive, &format!("{directory}/"), b'5', b"");
        let desc = format!(
            "%FILENAME%\n{file}\n\n%NAME%\n{name}\n\n%VERSION%\n{pkgver}\n\n%SHA256SUM%\n{sha256}\n\n"
        );
        entry(
            &mut archive,
            &format!("{directory}/desc"),
            b'0',
            desc.as_bytes(),
        );
    }
    archive.extend_from_slice(&[0; 1024]);
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&archive).unwrap();
    encoder.finish().unwrap()
}

/// The detached signature of `database(version)`: here, a text naming the hash it signs.
fn signature(version: usize) -> String {
    format!("signs {}", hex(&database(version)))
}

/// The `Last-Modified` of a database version.
fn modified(version: usize) -> String {
    format!("Thu, 03 Dec 2026 08:{version:02}:00 GMT")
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
    state.seen.lock().unwrap().push(target.clone());
    let version = state.version.load(Ordering::SeqCst);
    if state.down.load(Ordering::SeqCst) {
        return reply(503, &[], "down");
    }
    let conditional = |etag: String, body: Vec<u8>| {
        if request
            .headers()
            .get("if-none-match")
            .is_some_and(|v| v.to_str().unwrap() == etag)
        {
            reply(304, &[("etag", &etag)], "")
        } else {
            reply(
                200,
                &[
                    ("etag", &etag),
                    ("last-modified", &modified(version)),
                    ("content-type", "application/octet-stream"),
                ],
                body,
            )
        }
    };
    let Some(name) = target.strip_prefix("/repo/core/os/x86_64/") else {
        return reply(404, &[], "not here");
    };
    match name {
        "core.db" => conditional(format!("\"d{version}\""), database(version)),
        "core.db.sig" if state.signature_down.load(Ordering::SeqCst) => reply(503, &[], "down"),
        "core.db.sig" => conditional(format!("\"s{version}\""), signature(version).into_bytes()),
        HELLO | LIAR | STRAY => reply(200, &[], HELLO_BYTES),
        name if name == format!("{HELLO}.sig") => reply(200, &[], "a package signature"),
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
        Self::start_with(HOUR).await
    }

    /// A cache with this database TTL.
    async fn start_with(ttl: Duration) -> Self {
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
            name = "arch"
            type = "arch"
            hosts = ["arch.test"]
            database_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/archlinux"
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
            address,
            server: Some(server),
            fetcher,
            instances,
            ttl,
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
            .header("host", "arch.test")
            .header("user-agent", "pacman/7.0.0 (Linux x86_64) libalpm/15.0.0");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Full::new(Bytes::new())).unwrap();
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

    async fn get(&self, file: &str) -> Reply {
        self.send("GET", &format!("{REPO}/{file}"), &[]).await
    }

    /// Whether `file` (in the repository's directory) is stored, once every fetch has left.
    async fn stored(&self, file: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("arch").unwrap(),
            key: CacheKey::new(format!("{REPO}/{file}")),
        };
        self.fetcher.idle().await;
        self.instances
            .metadata
            .get_entry(key)
            .await
            .unwrap()
            .is_some()
    }

    fn upstream(&self, file: &str) -> usize {
        self.repository
            .count(&format!("/repo/core/os/x86_64/{file}"))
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

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

/// What `pacman -Sy` does with `SigLevel = Required DatabaseRequired`: the database, then its
/// signature.
async fn refresh(cache: &Cache) -> (Reply, Reply) {
    let database = cache.get("core.db").await;
    let signature = cache.get("core.db.sig").await;
    (database, signature)
}

/// Whether a signature signs this database.
fn signs(signature: &Reply, database: &Reply) -> bool {
    signature.status == 200
        && database.status == 200
        && signature.bytes() == format!("signs {}", hex(database.bytes())).as_bytes()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn databases_and_packages_are_served_cold_then_warm() {
    let cache = Cache::start().await;
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.status, 200);
    assert_eq!(
        database.bytes(),
        self::database(1),
        "served as upstream wrote it"
    );
    assert!(signs(&signature, &database), "{signature:?}");
    let package = cache.get(HELLO).await;
    assert_eq!(package.bytes(), HELLO_BYTES);
    let package_signature = cache.get(&format!("{HELLO}.sig")).await;
    assert_eq!(package_signature.bytes(), b"a package signature");
    for file in ["core.db", HELLO, &format!("{HELLO}.sig")] {
        assert!(cache.stored(file).await, "{file} was never stored");
    }
    let upstream = cache.repository.total();
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.bytes(), self::database(1));
    assert!(signs(&signature, &database));
    assert_eq!(cache.get(HELLO).await.bytes(), HELLO_BYTES);
    assert_eq!(
        cache.get(&format!("{HELLO}.sig")).await.bytes(),
        b"a package signature"
    );
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    assert_eq!(cache.upstream("core.db"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_database_pacman_holds_is_not_modified() {
    let cache = Cache::start().await;
    let database = cache.get("core.db").await;
    assert_eq!(database.header("last-modified"), modified(1));
    assert!(cache.stored("core.db").await);
    // pacman asks again with the time of the database it holds.
    let again = cache
        .send(
            "GET",
            &format!("{REPO}/core.db"),
            &[("if-modified-since", &modified(1))],
        )
        .await;
    assert_eq!(again.status, 304, "{again:?}");
    assert_eq!(cache.upstream("core.db"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_package_that_does_not_match_its_database_is_refused() {
    let cache = Cache::start().await;
    assert_eq!(cache.get("core.db").await.status, 200);
    assert!(cache.stored("core.db").await);
    let lie = cache.get(LIAR).await;
    assert_eq!(lie.status, 200, "{lie:?}");
    assert_eq!(lie.body, None, "a mismatch is never served whole");
    assert!(!cache.stored(LIAR).await, "nothing was stored");
    cache.get(LIAR).await;
    assert_eq!(cache.upstream(LIAR), 2, "asked again");
    // One the database does not list is kept unverified, as is any without a database cached.
    assert_eq!(cache.get(STRAY).await.bytes(), HELLO_BYTES);
    assert!(cache.stored(STRAY).await);
    cache.stop().await;
}

#[tokio::test]
async fn without_its_database_cached_a_package_is_kept_unverified() {
    let cache = Cache::start().await;
    assert_eq!(cache.get(LIAR).await.bytes(), HELLO_BYTES);
    assert!(cache.stored(LIAR).await);
    assert_eq!(
        cache.upstream("core.db"),
        0,
        "the database is never fetched for it"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_signature_always_signs_the_database_served_beside_it() {
    let cache = Cache::start_with(TTL).await;
    let (database, signature) = refresh(&cache).await;
    assert!(signs(&signature, &database), "{signature:?}");
    assert!(cache.stored("core.db").await);
    let stored = Instant::now();
    // Republished upstream: while the cached database is fresh, the old pair is served.
    cache.repository.publish();
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.bytes(), self::database(1));
    assert!(signs(&signature, &database));
    assert_eq!(cache.upstream("core.db.sig"), 1);
    // Past the TTL, the new pair.
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.bytes(), self::database(2));
    assert!(signs(&signature, &database), "{signature:?}");
    cache.stop().await;
}

#[tokio::test]
async fn when_upstream_fails_the_last_good_database_and_signature_are_served() {
    let cache = Cache::start_with(TTL).await;
    let (database, signature) = refresh(&cache).await;
    assert!(signs(&signature, &database));
    assert_eq!(cache.get(HELLO).await.status, 200);
    assert!(cache.stored("core.db").await);
    let stored = Instant::now();
    cache.repository.publish();
    cache.repository.down.store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.status, 200);
    assert_eq!(
        database.bytes(),
        self::database(1),
        "the last good database"
    );
    assert!(signs(&signature, &database), "and its own signature");
    assert_eq!(cache.get(HELLO).await.bytes(), HELLO_BYTES);
    assert!(cache.upstream("core.db") >= 2, "upstream was asked");
    cache.stop().await;
}

#[tokio::test]
async fn a_signature_that_fails_alone_is_never_served_with_a_newer_database() {
    let cache = Cache::start_with(TTL).await;
    let (database, signature) = refresh(&cache).await;
    assert!(signs(&signature, &database));
    assert!(cache.stored("core.db").await);
    let stored = Instant::now();
    cache.repository.publish();
    cache
        .repository
        .signature_down
        .store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (database, signature) = refresh(&cache).await;
    assert_eq!(database.bytes(), self::database(2));
    assert_ne!(
        signature.status, 200,
        "no signature rather than the old one: {signature:?}"
    );
    cache
        .repository
        .signature_down
        .store(false, Ordering::SeqCst);
    let signature = cache.get("core.db.sig").await;
    assert!(signs(&signature, &database), "{signature:?}");
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_allowlist_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache.send(method, &format!("{REPO}/core.db"), &[]).await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.get("core.db.tar.gz").await.status, 404);
    assert_eq!(
        cache
            .send("GET", "/archlinux/iso/latest/archlinux-x86_64.iso", &[])
            .await
            .status,
        404
    );
    assert_eq!(
        cache
            .send("GET", "/other/core/os/x86_64/core.db", &[])
            .await
            .status,
        404
    );
    assert_eq!(cache.get("%2e%2e/x.pkg.tar.zst").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/arch.toml");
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
        r#"database_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/archlinux""#,
        r#"paths = ["/**/*.db", "/**/*.db.sig", "/**/*.files", "/**/*.files.sig", "/**/*.pkg.tar*"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
