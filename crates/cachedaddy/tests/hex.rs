//! The `hex` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch
//! directory), the fetcher and the server; against a fake Hex repository and builds host on
//! 127.0.0.1 inside the test. No other network.
#![cfg(all(feature = "proto-hex", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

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
use sha2::{Digest as _, Sha256, Sha512};
use tokio::net::{TcpListener, TcpStream};

/// The TTLs of a test that waits for an entry to expire.
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test.
const HOUR: Duration = Duration::from_secs(3600);

const TARBALL: &[u8] = b"demo-1.0.0.tar: VERSION, CHECKSUM, metadata.config, contents.tar.gz";
const NEW_TARBALL: &[u8] = b"demo-1.1.0.tar, released an hour ago";
const BUILD: &[u8] = b"hex-2.7.0-otp-27.ez, a zip of the Hex archive";
/// demo 1.0.0 once its publisher replaced it, within the repository's replace window.
const REPLACED_TARBALL: &[u8] = b"demo-1.0.0.tar, replaced: another contents.tar.gz";

// ---------------------------------------------------------------------------------------------
// Registry files, encoded as a repository writes them (registry/package.proto, signed.proto).

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap());
}

fn field(out: &mut Vec<u8>, number: u64, value: &[u8]) {
    varint(out, number << 3 | 2);
    varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn lowercase_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// `/packages/demo`: 1.0.0 released a year ago, 1.1.0 an hour ago, 2.0.0 whose checksum no
/// tarball matches; gzipped and signed. Made once, so every answer is the same file.
static PACKAGE: LazyLock<Vec<u8>> = LazyLock::new(|| package(TARBALL));

/// The same once 1.0.0 was replaced: its checksum is the new tarball's.
static REPLACED_PACKAGE: LazyLock<Vec<u8>> = LazyLock::new(|| package(REPLACED_TARBALL));

/// The key a tarball is kept under: its release's outer checksum.
fn tarball_key(file: &str, tarball: &[u8]) -> String {
    format!(
        "/tarballs/{file}@sha256:{}",
        lowercase_hex(&Sha256::digest(tarball))
    )
}

fn package(first: &[u8]) -> Vec<u8> {
    let release = |version: &str, tarball: &[u8], age: u64| {
        let mut release = Vec::new();
        field(&mut release, 1, version.as_bytes());
        field(&mut release, 2, &[7; 32]);
        field(&mut release, 5, &Sha256::digest(tarball));
        let mut time = Vec::new();
        varint(&mut time, 1 << 3);
        varint(&mut time, now() - age);
        field(&mut release, 7, &time);
        release
    };
    let mut payload = Vec::new();
    field(&mut payload, 1, &release("1.0.0", first, 365 * 86_400));
    field(&mut payload, 1, &release("1.1.0", NEW_TARBALL, 3600));
    field(
        &mut payload,
        1,
        &release("2.0.0", b"what 2.0.0 was", 86_400),
    );
    field(&mut payload, 2, b"demo");
    field(&mut payload, 3, b"hexpm");
    let mut signed = Vec::new();
    field(&mut signed, 1, &payload);
    field(&mut signed, 2, &[0x5a; 256]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&signed).unwrap();
    gz.finish().unwrap()
}

// ---------------------------------------------------------------------------------------------
// The fake repository, under /repo, and builds host, under /builds.

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct FakeServer {
    seen: Mutex<Vec<Seen>>,
    /// Each answer for a registry file signs its freshness again.
    signed: AtomicUsize,
    /// Whether demo 1.0.0 has been replaced.
    replaced: AtomicBool,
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

/// A registry file as Hex.pm serves it: its `ETag`, a freshness header signed for this answer,
/// and 304 for the `ETag`, which carries the header too.
fn registry_file(
    state: &FakeServer,
    headers: &HeaderMap,
    body: Vec<u8>,
    etag: &str,
) -> http::Response<Full<Bytes>> {
    let n = state.signed.fetch_add(1, Ordering::SeqCst) + 1;
    let freshness = format!("expires={}; key=00ff; sig=signed{n}", now() + 86_400);
    let fields = [
        ("etag", etag),
        ("x-hex-freshness", freshness.as_str()),
        ("cache-control", "public, max-age=3600"),
        ("content-type", "application/octet-stream"),
    ];
    if headers.get("if-none-match").is_some_and(|v| v == etag) {
        return reply(304, &fields[..2], "");
    }
    reply(200, &fields, body)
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
    match target.as_str() {
        "/repo/packages/demo" if state.replaced.load(Ordering::SeqCst) => {
            registry_file(&state, &headers, REPLACED_PACKAGE.clone(), "\"5e9b04d1\"")
        }
        "/repo/packages/demo" => registry_file(&state, &headers, PACKAGE.clone(), "\"13c0cff0\""),
        "/repo/tarballs/demo-1.0.0.tar" if state.replaced.load(Ordering::SeqCst) => {
            reply(200, &binary, REPLACED_TARBALL)
        }
        "/repo/tarballs/demo-1.0.0.tar" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &binary, TARBALL)
        }
        "/repo/tarballs/demo-1.1.0.tar" => reply(200, &binary, NEW_TARBALL),
        "/repo/tarballs/demo-2.0.0.tar" => reply(200, &binary, "not what the registry names"),
        "/builds/installs/hex.csv" => reply(
            200,
            &[("content-type", "text/csv")],
            format!(
                "2.6.0,{},1.18.0,27\n2.7.0,{},1.18.0,27\n",
                "00".repeat(64),
                lowercase_hex(&Sha512::digest(BUILD))
            ),
        ),
        "/builds/installs/1.18.0/hex-2.7.0-otp-27.ez"
        | "/builds/installs/1.18.0/hex-2.6.0-otp-27.ez" => reply(200, &binary, BUILD),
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
    async fn start() -> Self {
        Self::start_with(HOUR, "").await
    }

    /// A cache whose TTLs are `ttl`, with `extra` configuration at the top.
    async fn start_with(ttl: Duration, extra: &str) -> Self {
        let (upstream, server_state) = start_server().await;
        let scratch = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
            {extra}

            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "hex"
            type = "hex"
            hosts = ["hex.test"]
            path_prefix = "/hex"
            upstream = "http://{upstream}/repo/"
            builds_upstream = "http://{upstream}/builds"
            package_ttl = "{ttl}ms"
            index_ttl = "{ttl}ms"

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

    /// A request as Hex sends it, with credentials of the client's own, which must never go
    /// upstream.
    async fn send(&self, method: &str, path: &str, extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![
            ("authorization", "Basic Y2k6Y2xpZW50LXRva2Vu"),
            ("user-agent", "hex/2.7.0 (elixir/1.19.4) (otp/28.2)"),
        ];
        headers.extend_from_slice(extra);
        send(self.address, method, &format!("/hex{path}"), &headers).await
    }

    async fn get(&self, path: &str, extra: &[(&str, &str)]) -> Reply {
        self.send("GET", path, extra).await
    }

    fn upstream(&self, target: &str) -> Vec<Seen> {
        self.server_state.requests(target)
    }

    async fn entry(&self, key: &str) -> Option<cachedaddy_api::Entry> {
        self.fetcher.idle().await;
        let key = EntryKey {
            cache: CacheName::new("hex").unwrap(),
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
        .header("host", "hex.test");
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

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_registry_file_is_served_as_signed_with_its_freshness_renewed() {
    let cache = Cache::start_with(TTL, "").await;
    let first = cache.get("/packages/demo", &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, *PACKAGE, "byte for byte, never rewritten");
    assert_eq!(first.header("content-encoding"), "", "never coded");
    assert_eq!(first.header("etag"), "\"13c0cff0\"");
    assert!(
        first.header("x-hex-freshness").ends_with("sig=signed1"),
        "{first:?}"
    );
    assert!(cache.entry("/packages/demo").await.is_some());
    // A client's revalidation within the TTL: 304 from the cache, with the same header.
    let again = cache
        .get("/packages/demo", &[("if-none-match", "\"13c0cff0\"")])
        .await;
    assert_eq!(again.status, 304);
    assert!(again.header("x-hex-freshness").ends_with("sig=signed1"));
    assert_eq!(cache.upstream("/repo/packages/demo").len(), 1);
    // Past the TTL the cache revalidates; the upstream's 304 signs the freshness again, and
    // the client is served the new signature.
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    let renewed = cache
        .get("/packages/demo", &[("if-none-match", "\"13c0cff0\"")])
        .await;
    assert_eq!(renewed.status, 304);
    assert!(
        renewed.header("x-hex-freshness").ends_with("sig=signed2"),
        "{renewed:?}"
    );
    let seen = cache.upstream("/repo/packages/demo");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers["if-none-match"], "\"13c0cff0\"");
    for seen in &seen {
        assert!(
            seen.headers.get("authorization").is_none(),
            "client credentials stay"
        );
    }
    cache.stop().await;
}

#[tokio::test]
async fn tarballs_are_verified_against_their_outer_checksum_and_coalesced() {
    let cache = Cache::start().await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let address = cache.address;
        tasks.spawn(async move { send(address, "GET", "/hex/tarballs/demo-1.0.0.tar", &[]).await });
    }
    for reply in tasks.join_all().await {
        assert_eq!(reply.status, 200, "{reply:?}");
        assert_eq!(reply.body, TARBALL);
    }
    assert_eq!(cache.upstream("/repo/tarballs/demo-1.0.0.tar").len(), 1);
    // The package's registry file was read for the checksum, through the cache.
    assert_eq!(cache.upstream("/repo/packages/demo").len(), 1);
    assert!(cache.entry("/packages/demo").await.is_some());
    let key = tarball_key("demo-1.0.0.tar", TARBALL);
    assert!(cache.entry(&key).await.is_some());
    // Warm: nothing goes upstream.
    let warm = cache.get("/tarballs/demo-1.0.0.tar", &[]).await;
    assert_eq!(warm.body, TARBALL);
    assert!(warm.header("cache-control").contains("immutable"));
    assert_eq!(cache.upstream("/repo/tarballs/demo-1.0.0.tar").len(), 1);
    assert_eq!(cache.upstream("/repo/packages/demo").len(), 1);

    // A tarball whose bytes are not the ones the registry names is never stored.
    let wrong = cache.get("/tarballs/demo-2.0.0.tar", &[]).await;
    assert!(wrong.aborted || wrong.status >= 500, "{wrong:?}");
    let key = tarball_key("demo-2.0.0.tar", b"what 2.0.0 was");
    assert!(cache.entry(&key).await.is_none());
    cache.stop().await;
}

#[tokio::test]
async fn builds_come_from_the_builds_host_verified_against_their_list() {
    let cache = Cache::start().await;
    let build = cache.get("/installs/1.18.0/hex-2.7.0-otp-27.ez", &[]).await;
    assert_eq!(build.status, 200);
    assert_eq!(build.body, BUILD);
    assert_eq!(cache.upstream("/builds/installs/hex.csv").len(), 1);
    assert_eq!(
        cache
            .upstream("/builds/installs/1.18.0/hex-2.7.0-otp-27.ez")
            .len(),
        1
    );
    // The list names another digest for 2.6.0.
    let wrong = cache.get("/installs/1.18.0/hex-2.6.0-otp-27.ez", &[]).await;
    assert!(wrong.aborted || wrong.status >= 500, "{wrong:?}");
    assert!(
        cache
            .entry("/installs/1.18.0/hex-2.6.0-otp-27.ez")
            .await
            .is_none()
    );
    cache.stop().await;
}

#[tokio::test]
async fn organizations_writes_and_unknown_paths_never_reach_upstream() {
    let cache = Cache::start().await;
    for path in [
        "/repos/acme/packages/secret",
        "/repos/acme/tarballs/secret-1.0.0.tar",
        "/registry.ets.gz",
        "/api/packages/demo",
    ] {
        assert_eq!(cache.get(path, &[]).await.status, 404, "{path}");
    }
    let publish = cache.send("POST", "/packages/demo", &[]).await;
    assert_eq!(publish.status, 405);
    assert!(cache.server_state.seen.lock().unwrap().is_empty());
    // A package upstream does not have is 404, remembered.
    assert_eq!(cache.get("/packages/missing", &[]).await.status, 404);
    assert_eq!(cache.get("/packages/missing", &[]).await.status, 404);
    assert_eq!(cache.upstream("/repo/packages/missing").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_minimum_release_age_refuses_a_held_version_s_tarball() {
    let cache = Cache::start_with(HOUR, "[min_age]\nage = \"3d\"").await;
    let old = cache.get("/tarballs/demo-1.0.0.tar", &[]).await;
    assert_eq!(old.status, 200, "{old:?}");
    assert_eq!(old.body, TARBALL);
    let held = cache.get("/tarballs/demo-1.1.0.tar", &[]).await;
    assert_eq!(held.status, 404, "{held:?}");
    assert!(
        String::from_utf8_lossy(&held.body).contains("min_age"),
        "{held:?}"
    );
    assert!(cache.upstream("/repo/tarballs/demo-1.1.0.tar").is_empty());
    // The registry file itself is signed: served whole, the held release in it.
    let registry = cache.get("/packages/demo", &[]).await;
    assert_eq!(registry.body, *PACKAGE);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/hex.toml");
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
        r#"upstream = "https://repo.hex.pm""#,
        r#"upstream = "https://hex.internal.example.org/repo""#,
        r#"builds_upstream = "https://builds.hex.pm""#,
        r#"package_ttl = "1m""#,
        r#"package_ttl = "30s""#,
        r#"index_ttl = "5m""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}

/// A release replaced upstream (within the repository's replace window) names a new checksum in
/// its registry file: once that file is revalidated, the new tarball is fetched and verified,
/// never the old one served, which the client would refuse against the new checksum.
#[tokio::test]
async fn a_replaced_release_s_new_tarball_is_served_once_its_registry_file_names_it() {
    let cache = Cache::start_with(TTL, "").await;
    assert_eq!(cache.get("/packages/demo", &[]).await.body, *PACKAGE);
    let first = cache.get("/tarballs/demo-1.0.0.tar", &[]).await;
    assert_eq!((first.status, first.body.as_slice()), (200, TARBALL));
    assert!(
        cache
            .entry(&tarball_key("demo-1.0.0.tar", TARBALL))
            .await
            .is_some()
    );
    cache.server_state.replaced.store(true, Ordering::SeqCst);
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    // The client reads the registry file first, as Mix and rebar3 do; then the tarball.
    assert_eq!(
        cache.get("/packages/demo", &[]).await.body,
        *REPLACED_PACKAGE
    );
    let replaced = cache.get("/tarballs/demo-1.0.0.tar", &[]).await;
    assert_eq!(replaced.status, 200, "{replaced:?}");
    assert!(!replaced.aborted);
    assert_eq!(replaced.body, REPLACED_TARBALL);
    assert_eq!(cache.upstream("/repo/tarballs/demo-1.0.0.tar").len(), 2);
    assert!(
        cache
            .entry(&tarball_key("demo-1.0.0.tar", REPLACED_TARBALL))
            .await
            .is_some()
    );
    // Without the client reading it first, the stale registry file is revalidated all the same.
    cache.server_state.replaced.store(false, Ordering::SeqCst);
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    let back = cache.get("/tarballs/demo-1.0.0.tar", &[]).await;
    assert_eq!((back.status, back.body.as_slice()), (200, TARBALL));
    cache.stop().await;
}
