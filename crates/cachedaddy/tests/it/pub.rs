//! The `pub` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch
//! directory), the fetcher and the server; against a fake pub repository on 127.0.0.1 inside the
//! test. No other network.
#![cfg(all(feature = "proto-pub", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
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

const ARCHIVE: &[u8] = b"\x1f\x8bdemo-1.0.0.tar.gz, a gzipped tar of lib/ and pubspec.yaml";
const ARCHIVE_PLUS: &[u8] = b"\x1f\x8bdemo-1.1.0+1.tar.gz";

/// Where the cache is reached in these tests.
const BASE: &str = "http://pub.test/pub";

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

/// `demo`'s listing as the fake repository writes it, its archives on its own host: 1.0.0 and
/// 1.1.0+1 with their digests, 0.9.0 with a digest its archive does not have. Each is dated by
/// `published` (pub.dev's own field) but 1.0.0, and 1.1.0+1's date is after any test runs, so a
/// minimum release age holds it.
fn listing(upstream: SocketAddr) -> String {
    let latest = version(upstream, "1.1.0+1");
    format!(
        r#"{{"name":"demo","advisoriesUpdated":"2026-01-02T00:00:00.000Z","latest":{latest},"versions":[{},{},{latest}]}}"#,
        version(upstream, "0.9.0"),
        version(upstream, "1.0.0"),
    )
}

/// One version's object, in the listing and as its own (deprecated) document.
fn version(upstream: SocketAddr, version: &str) -> String {
    let (file, sha, published) = match version {
        "0.9.0" => (
            "demo-0.9.0.tar.gz",
            hex(b"not this"),
            r#","published":"2026-01-02T03:04:05.000Z""#,
        ),
        "1.0.0" => ("demo-1.0.0.tar.gz", hex(ARCHIVE), ""),
        _ => (
            "demo-1.1.0%2B1.tar.gz",
            hex(ARCHIVE_PLUS),
            r#","published":"2099-01-02T03:04:05.000Z""#,
        ),
    };
    format!(
        r#"{{"version":"{version}","pubspec":{{"name":"demo","version":"{version}"}},"archive_url":"http://{upstream}/up/api/archives/{file}","archive_sha256":"{sha}"{published}}}"#
    )
}

const ADVISORIES: &str = r#"{"advisories":[],"advisoriesUpdated":"2026-01-02T00:00:00.000Z"}"#;

// ---------------------------------------------------------------------------------------------
// The fake repository, under /up.

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct FakeServer {
    seen: Mutex<Vec<Seen>>,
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

async fn answer(
    state: Arc<FakeServer>,
    upstream: SocketAddr,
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
    let json = [
        ("content-type", "application/json; charset=\"utf-8\""),
        ("etag", "W/\"listing-1\""),
    ];
    let binary = [("content-type", "application/octet-stream")];
    match target.as_str() {
        "/up/api/packages/demo" => {
            if headers
                .get("if-none-match")
                .is_some_and(|v| v == "W/\"listing-1\"")
            {
                return reply(304, &json[1..], "");
            }
            reply(200, &json, listing(upstream))
        }
        "/up/api/packages/demo/advisories" => reply(200, &json[..1], ADVISORIES),
        "/up/api/packages/demo/versions/1.1.0%2B1" => {
            reply(200, &json[..1], version(upstream, "1.1.0+1"))
        }
        // The download path redirects to the archive, as pub.dev's does.
        "/up/packages/demo/versions/1.0.0.tar.gz" => reply(
            303,
            &[("location", "/up/api/archives/demo-1.0.0.tar.gz")],
            "",
        ),
        "/up/api/archives/demo-1.0.0.tar.gz" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &binary, ARCHIVE)
        }
        "/up/packages/demo/versions/1.1.0%2B1.tar.gz" => reply(200, &binary, ARCHIVE_PLUS),
        "/up/packages/demo/versions/0.9.0.tar.gz" => {
            reply(200, &binary, "not the archive the listing names")
        }
        _ => reply(
            404,
            &json[..1],
            r#"{"error":{"code":"NotFound","message":"Could not find it."}}"#,
        ),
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
                    async move { Ok::<_, Infallible>(answer(state, address, request).await) }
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
    upstream: SocketAddr,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        Self::start_with("").await
    }

    /// A cache with `extra` in its `[[cache]]` table.
    async fn start_with(extra: &str) -> Self {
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
            name = "pub"
            type = "pub"
            hosts = ["pub.test"]
            path_prefix = "/pub"
            upstream = "http://{upstream}/up/"
            fetch = {{ headers = {{ authorization = "Bearer upstream-token" }} }}
            {extra}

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
            upstream,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as `dart pub` sends it, with a token of the client's own, which must never go
    /// upstream.
    async fn send(&self, method: &str, target: &str, extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![
            ("authorization", "Bearer client-token"),
            ("user-agent", "Dart pub 3.10.0"),
            ("accept", "application/vnd.pub.v2+json"),
        ];
        headers.extend_from_slice(extra);
        send(self.address, method, &format!("/pub{target}"), &headers).await
    }

    async fn get(&self, target: &str, extra: &[(&str, &str)]) -> Reply {
        self.send("GET", target, extra).await
    }

    fn upstream(&self, target: &str) -> Vec<Seen> {
        self.server_state.requests(&format!("/up{target}"))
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
            cache: CacheName::new("pub").unwrap(),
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
        .header("host", "pub.test");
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

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }
}

/// The archive URL the cache's listing gives `version`, below the cache's prefix.
fn served_url(listing: &serde_json::Value, version: &str) -> String {
    let url = listing["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["version"] == version)
        .unwrap()["archive_url"]
        .as_str()
        .unwrap()
        .to_owned();
    url.strip_prefix(BASE)
        .unwrap_or_else(|| panic!("{url} is not the cache's"))
        .to_owned()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_listing_points_every_archive_at_the_cache_and_is_kept() {
    let cache = Cache::start().await;
    let first = cache.get("/api/packages/demo", &[]).await;
    assert_eq!(first.status, 200, "{first:?}");
    let original: serde_json::Value = serde_json::from_str(&listing(cache.upstream)).unwrap();
    let listing = first.json();
    assert_eq!(
        served_url(&listing, "1.0.0"),
        format!(
            "/packages/demo/versions/1.0.0.tar.gz?sha256={}",
            hex(ARCHIVE)
        )
    );
    assert_eq!(
        listing["latest"]["archive_url"],
        format!(
            "{BASE}/packages/demo/versions/1.1.0%2B1.tar.gz?sha256={}",
            hex(ARCHIVE_PLUS)
        )
    );
    // Nothing else changed: the digests the client checks among it.
    assert_eq!(listing["versions"][1]["archive_sha256"], hex(ARCHIVE));
    assert_eq!(listing["advisoriesUpdated"], original["advisoriesUpdated"]);
    assert_eq!(
        listing["versions"][1]["pubspec"],
        original["versions"][1]["pubspec"]
    );
    let etag = first.header("etag").to_owned();
    assert_ne!(etag, "");
    cache
        .committed(&format!("/api/packages/demo#base={BASE}"))
        .await;

    // The client's next run asks with its ETag: 304, upstream not asked.
    let again = cache
        .get("/api/packages/demo", &[("if-none-match", &etag)])
        .await;
    assert_eq!(again.status, 304);
    // One upstream fetch, in the API's version 2, with the cache's token and not the client's.
    let asked = cache.upstream("/api/packages/demo");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].headers["accept"], "application/vnd.pub.v2+json");
    assert_eq!(asked[0].headers["authorization"], "Bearer upstream-token");
    assert!(asked[0].headers.get("if-none-match").is_none());

    // Advisories as the repository wrote them, kept too.
    for _ in 0..2 {
        let advisories = cache.get("/api/packages/demo/advisories", &[]).await;
        assert_eq!(
            (advisories.status, advisories.body.as_slice()),
            (200, ADVISORIES.as_bytes())
        );
        cache.committed("/api/packages/demo/advisories").await;
    }
    assert_eq!(cache.upstream("/api/packages/demo/advisories").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_is_fetched_once_for_sixteen_clients_through_the_redirect_and_kept() {
    let cache = Cache::start().await;
    let listing = cache.get("/api/packages/demo", &[]).await.json();
    let target = served_url(&listing, "1.0.0");
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let (address, target) = (cache.address, format!("/pub{target}"));
        tasks.spawn(async move { send(address, "GET", &target, &[]).await });
    }
    for reply in tasks.join_all().await {
        assert_eq!((reply.status, reply.body.as_slice()), (200, ARCHIVE));
        assert!(!reply.aborted);
    }
    assert_eq!(
        cache.upstream("/packages/demo/versions/1.0.0.tar.gz").len(),
        1
    );
    assert_eq!(cache.upstream("/api/archives/demo-1.0.0.tar.gz").len(), 1);
    let key = format!(
        "/packages/demo/versions/1.0.0.tar.gz?sha256={}",
        hex(ARCHIVE)
    );
    cache.committed(&key).await;
    let total = cache.server_state.total();
    let warm = cache.get(&target, &[]).await;
    assert_eq!((warm.status, warm.body.as_slice()), (200, ARCHIVE));
    assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    assert_eq!(
        cache.server_state.total(),
        total,
        "a warm archive asked upstream"
    );
    // A version with build metadata, by the URL the listing gives it.
    let plus = cache.get(&served_url(&listing, "1.1.0+1"), &[]).await;
    assert_eq!((plus.status, plus.body.as_slice()), (200, ARCHIVE_PLUS));
    assert!(!plus.aborted);
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_that_does_not_match_its_digest_is_refused_and_not_kept() {
    let cache = Cache::start().await;
    let listing = cache.get("/api/packages/demo", &[]).await.json();
    // By the listing's URL, which names the digest.
    let target = served_url(&listing, "0.9.0");
    let reply = cache.get(&target, &[]).await;
    assert_eq!((reply.status, reply.aborted), (200, true), "{reply:?}");
    cache.fetcher.idle().await;
    let key = format!(
        "/packages/demo/versions/0.9.0.tar.gz?sha256={}",
        hex(b"not this")
    );
    assert!(cache.entry(&key).await.is_none());
    // By the plain path an older client asks for: verified against the listing all the same.
    let plain = cache.get("/packages/demo/versions/0.9.0.tar.gz", &[]).await;
    assert_eq!((plain.status, plain.aborted), (200, true), "{plain:?}");
    cache.fetcher.idle().await;
    assert!(
        cache
            .entry("/packages/demo/versions/0.9.0.tar.gz")
            .await
            .is_none()
    );
    // A digest made up by a client is checked as well, and fails its own object only.
    let made_up = cache
        .get(
            &format!(
                "/packages/demo/versions/1.0.0.tar.gz?sha256={}",
                "0".repeat(64)
            ),
            &[],
        )
        .await;
    assert_eq!(
        (made_up.status, made_up.aborted),
        (200, true),
        "{made_up:?}"
    );
    assert_eq!(
        cache.upstream("/packages/demo/versions/0.9.0.tar.gz").len(),
        2
    );
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_asked_for_without_its_digest_is_verified_against_the_listing() {
    let cache = Cache::start().await;
    // Nothing cached yet: the listing is fetched through the cache beside the archive.
    let reply = cache.get("/packages/demo/versions/1.0.0.tar.gz", &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, ARCHIVE));
    assert!(!reply.aborted);
    cache
        .committed("/packages/demo/versions/1.0.0.tar.gz")
        .await;
    cache
        .committed(&format!("/api/packages/demo#base={BASE}"))
        .await;
    assert_eq!(cache.upstream("/api/packages/demo").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn writes_are_405_and_errors_the_spec_s_json_without_asking_upstream() {
    let cache = Cache::start().await;
    for (method, target) in [
        ("GET", "/api/packages/versions/new"),
        ("POST", "/api/packages/versions/newUpload"),
        ("PUT", "/api/packages/demo"),
    ] {
        let reply = cache.send(method, target, &[]).await;
        assert_eq!(reply.status, 405, "{method} {target}");
        assert_eq!(reply.header("content-type"), "application/vnd.pub.v2+json");
        let error = reply.json();
        assert_eq!(error["error"]["code"], "MethodNotAllowed");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("read-only cache"),
            "{error}"
        );
    }
    for target in [
        "/api/archives/demo-1.0.0.tar.gz",
        "/api/packages/a-b",
        "/packages/demo/versions/1.0.0.zip",
    ] {
        let reply = cache.get(target, &[]).await;
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["error"]["code"], "NotFound");
    }
    assert_eq!(cache.server_state.total(), 0, "upstream was asked");
    // A package upstream does not have: 404, remembered.
    for _ in 0..2 {
        assert_eq!(cache.get("/api/packages/nothing", &[]).await.status, 404);
    }
    assert_eq!(cache.upstream("/api/packages/nothing").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_minimum_release_age_holds_versions_by_their_published_time() {
    let cache = Cache::start_with(r#"min_age = { age = "3d" }"#).await;
    // The listing without 1.1.0+1, its `latest` the newest version left; 1.0.0, which has no
    // `published`, is let through.
    let listing = cache.get("/api/packages/demo", &[]).await;
    assert_eq!(listing.status, 200, "{listing:?}");
    let value = listing.json();
    let versions: Vec<&str> = value["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| version["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["0.9.0", "1.0.0"]);
    assert_eq!(value["latest"]["version"], "1.0.0");
    assert_eq!(
        served_url(&value, "1.0.0"),
        format!(
            "/packages/demo/versions/1.0.0.tar.gz?sha256={}",
            hex(ARCHIVE)
        )
    );
    // A client's next run asks with the filtered listing's ETag: 304.
    let etag = listing.header("etag").to_owned();
    let again = cache
        .get("/api/packages/demo", &[("if-none-match", &etag)])
        .await;
    assert_eq!(again.status, 304, "{again:?}");

    // The held version's archive (by either URL) and document are refused with the spec's
    // 404, without fetching the archive.
    for target in [
        format!(
            "/packages/demo/versions/1.1.0%2B1.tar.gz?sha256={}",
            hex(ARCHIVE_PLUS)
        ),
        "/packages/demo/versions/1.1.0+1.tar.gz".to_owned(),
        "/api/packages/demo/versions/1.1.0%2B1".to_owned(),
    ] {
        let held = cache.get(&target, &[]).await;
        assert_eq!(held.status, 404, "{target}: {held:?}");
        assert_eq!(held.json()["error"]["code"], "NotFound", "{target}");
        assert!(
            held.json()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("min_age"),
            "{target}: {held:?}"
        );
    }
    assert_eq!(
        cache
            .upstream("/packages/demo/versions/1.1.0%2B1.tar.gz")
            .len(),
        0
    );
    // An undated version's archive is served.
    let archive = cache
        .get(
            &format!(
                "/packages/demo/versions/1.0.0.tar.gz?sha256={}",
                hex(ARCHIVE)
            ),
            &[],
        )
        .await;
    assert_eq!(
        (archive.status, archive.body.as_slice()),
        (200, ARCHIVE),
        "{archive:?}"
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/pub.toml");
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
        r#"upstream = "https://pub.dev""#,
        r#"metadata_ttl = "10m""#,
        r#"negative_ttl = "1m""#,
        r#"age = "3d""#,
        r#"upstream = "https://pub.internal.example.org/private""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
