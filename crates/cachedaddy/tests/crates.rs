//! The `crates` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake sparse registry on 127.0.0.1
//! inside the test. No other network.
#![cfg(all(feature = "proto-crates", feature = "blob-fs", feature = "meta-redb"))]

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
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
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

const CRATE: &[u8] = b"serde-1.0.0.crate, a gzipped tar in real life";

fn sha256(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

/// serde's index file: one JSON line per version, long enough to be stored coded too.
fn index_file() -> String {
    (0..40)
        .map(|minor| {
            format!(
                r#"{{"name":"serde","vers":"1.{minor}.0","deps":[],"cksum":"{}","features":{{}},"yanked":false}}"#,
                sha256(CRATE)
            ) + "\n"
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The fake registry: index under /idx, files under /dl, the web API under /web.

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct FakeRegistry {
    seen: Mutex<Vec<Seen>>,
}

impl FakeRegistry {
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
    state: Arc<FakeRegistry>,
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
    // Like S3 behind index.crates.io: an ETag and a Last-Modified, and no coding of its own.
    let etag = "\"971e1a71\"";
    match target.as_str() {
        "/idx/config.json" => reply(
            200,
            &[("content-type", "application/octet-stream")],
            "{\n  \"dl\": \"https://static.example.org/crates\",\n  \"api\": \"https://web.example.org\"\n}",
        ),
        "/idx/se/rd/serde" => {
            if headers.get("if-none-match").is_some_and(|v| v == etag) {
                reply(304, &[("etag", etag)], "")
            } else {
                reply(
                    200,
                    &[
                        ("etag", etag),
                        ("last-modified", "Sat, 18 Jul 2026 23:05:14 GMT"),
                        ("cache-control", "public,max-age=600"),
                        ("content-type", "text/plain"),
                    ],
                    index_file(),
                )
            }
        }
        "/dl/serde/1.0.0/download" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &[("content-type", "application/gzip")], CRATE)
        }
        "/dl/evil/1.0.0/download" => reply(200, &[], "not the crate the index names"),
        "/web/api/v1/crates?q=serde" => reply(
            200,
            &[("content-type", "application/json")],
            r#"{"crates":[{"name":"serde","max_version":"1.39.0"}],"meta":{"total":1}}"#,
        ),
        _ => reply(404, &[], "<Error><Code>NoSuchKey</Code></Error>"),
    }
}

async fn start_registry() -> (SocketAddr, Arc<FakeRegistry>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRegistry::default());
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
    registry: Arc<FakeRegistry>,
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
        let (registry_address, registry) = start_registry().await;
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
            name = "crates"
            type = "crates"
            hosts = ["crates.test", "crates-old.test"]
            index = "sparse+http://{registry_address}/idx/"
            download = "http://{registry_address}/dl"
            api = "http://{registry_address}/web"
            index_ttl = "{ttl}ms"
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
        let spec = cachedaddy::serve::spec(&loaded.config, &instances.caches).unwrap();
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
        .await
        .unwrap();
        let address = server.addresses().await[0];
        Self {
            registry,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(
        &self,
        method: &str,
        host: &str,
        target: &str,
        headers: &[(&str, &str)],
    ) -> Reply {
        send(self.address, method, host, target, headers).await
    }

    /// A GET as cargo sends it (its `http_remote.rs`), with a token of the client's own, which
    /// must never go upstream.
    async fn get(&self, host: &str, target: &str, extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![
            ("authorization", "client-token"),
            ("user-agent", "cargo/1.100.0"),
            ("cargo-protocol", "version=1"),
            ("accept", "text/plain"),
        ];
        headers.extend_from_slice(extra);
        self.send("GET", host, target, &headers).await
    }

    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("crates").unwrap(),
            key: CacheKey::new(key),
        };
        for _ in 0..500 {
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
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{key:?} was never committed");
    }

    async fn absent(&self, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("crates").unwrap(),
            key: CacheKey::new(key),
        };
        self.instances
            .metadata
            .get_entry(key)
            .await
            .unwrap()
            .is_none()
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

async fn send(
    address: SocketAddr,
    method: &str,
    host: &str,
    target: &str,
    headers: &[(&str, &str)],
) -> Reply {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = http::Request::builder()
        .method(method)
        .uri(target)
        .header("host", host);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = sender
        .send_request(request.body(Full::new(Bytes::new())).unwrap())
        .await;
    // A body that fails verification can close the connection before its head is flushed.
    let Ok(response) = response else {
        return Reply {
            status: 0,
            headers: HeaderMap::new(),
            body: Vec::new(),
            aborted: true,
        };
    };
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
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&self.body)))
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn config_json_points_dl_at_the_cache_for_each_alias_with_the_checksum() {
    let cache = Cache::start().await;
    let config = cache.get("crates.test", "/index/config.json", &[]).await;
    assert_eq!(config.status, 200);
    assert_eq!(config.header("content-type"), "application/json");
    assert_eq!(
        config.json(),
        serde_json::json!({
            "dl": "http://crates.test/crates/{crate}/{version}/{sha256-checksum}/download",
            "api": "http://crates.test",
        })
    );
    let old = cache.get("crates-old.test", "/config.json", &[]).await;
    assert_eq!(
        old.json()["dl"],
        "http://crates-old.test/crates/{crate}/{version}/{sha256-checksum}/download"
    );
    cache
        .committed("/index/config.json#base=http://crates.test")
        .await;
    let again = cache.get("crates.test", "/index/config.json", &[]).await;
    assert_eq!(again.body, config.body);
    // One fetch per alias, none for the hit; the cache's token went, the client's not.
    let asked = cache.registry.requests("/idx/config.json");
    assert_eq!(asked.len(), 2);
    for seen in &asked {
        assert_eq!(seen.headers["authorization"], "upstream-token");
        assert_eq!(seen.headers["cargo-protocol"], "version=1");
        assert_eq!(seen.headers["accept"], "text/plain");
    }
    cache.stop().await;
}

#[tokio::test]
async fn an_index_file_is_kept_and_answered_304() {
    let cache = Cache::start().await;
    let first = cache.get("crates.test", "/index/se/rd/serde", &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, index_file().as_bytes());
    assert_eq!(first.header("etag"), "\"971e1a71\"");
    assert_eq!(
        first.header("last-modified"),
        "Sat, 18 Jul 2026 23:05:14 GMT"
    );
    cache.committed("/index/se/rd/serde").await;

    // Warm, inside the TTL: cargo's conditional request is answered here, at the root too.
    for path in ["/index/se/rd/serde", "/se/rd/serde"] {
        let warm = cache
            .get("crates.test", path, &[("if-none-match", "\"971e1a71\"")])
            .await;
        assert_eq!(warm.status, 304, "{path}");
        let since = cache
            .get(
                "crates.test",
                path,
                &[("if-modified-since", "Sat, 18 Jul 2026 23:05:14 GMT")],
            )
            .await;
        assert_eq!(since.status, 304, "{path}");
    }
    assert_eq!(cache.registry.requests("/idx/se/rd/serde").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn an_index_file_is_revalidated_with_its_etag_after_its_ttl() {
    let cache = Cache::start_with_ttl(TTL).await;
    let first = cache.get("crates.test", "/index/se/rd/serde", &[]).await;
    assert_eq!(first.status, 200);
    cache.committed("/index/se/rd/serde").await;

    // Past the TTL: revalidated upstream with the ETag, renewed by its 304. The renewed entry is
    // asked for once, straight after the 304: a single request, well inside the TTL.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let stale = cache.get("crates.test", "/index/se/rd/serde", &[]).await;
    assert_eq!((stale.status, &stale.body), (200, &first.body));
    let asked = cache.registry.requests("/idx/se/rd/serde");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].headers["if-none-match"], "\"971e1a71\"");
    let renewed = cache.get("crates.test", "/index/se/rd/serde", &[]).await;
    assert_eq!(renewed.body, first.body);
    assert_eq!(cache.registry.requests("/idx/se/rd/serde").len(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn an_index_file_travels_coded_to_a_client_that_accepts_gzip() {
    let cache = Cache::start().await;
    let first = cache.get("crates.test", "/index/se/rd/serde", &[]).await;
    assert_eq!(first.status, 200);
    cache.committed("/index/se/rd/serde").await;
    // The coded variants are derived after the commit.
    let mut coded = None;
    for _ in 0..100 {
        let reply = cache
            .get(
                "crates.test",
                "/index/se/rd/serde",
                &[("accept-encoding", "deflate, gzip")],
            )
            .await;
        if reply.header("content-encoding") == "gzip" {
            coded = Some(reply);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let coded = coded.expect("never served gzip");
    assert!(coded.body.len() < first.body.len());
    // A gzip member, whose trailer gives the plain length.
    assert_eq!(&coded.body[..2], b"\x1f\x8b");
    let size = u32::from_le_bytes(coded.body[coded.body.len() - 4..].try_into().unwrap());
    assert_eq!(size as usize, first.body.len());
    assert_eq!(cache.registry.requests("/idx/se/rd/serde").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_crate_is_verified_against_its_checksum_fetched_once_and_kept() {
    let cache = Cache::start_with_ttl(TTL).await;
    let config = cache.get("crates.test", "/index/config.json", &[]).await;
    let dl = config.json()["dl"].as_str().unwrap().to_owned();
    let url = dl
        .replace("{crate}", "serde")
        .replace("{version}", "1.0.0")
        .replace("{sha256-checksum}", &sha256(CRATE));
    let path = url.strip_prefix("http://crates.test").unwrap().to_owned();

    // Sixteen cargo processes asking at once: one upstream fetch.
    let replies = parallel(&cache, &path, 16).await;
    for reply in &replies {
        assert_eq!((reply.status, reply.body.as_slice()), (200, CRATE));
        assert!(!reply.aborted);
        assert_eq!(reply.header("content-encoding"), "");
    }
    assert_eq!(cache.registry.requests("/dl/serde/1.0.0/download").len(), 1);
    cache
        .committed(&format!("/crates/serde/1.0.0/{}", sha256(CRATE)))
        .await;

    // Well past the index TTL a crate is still fresh.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let warm = cache.get("crates.test", &path, &[]).await;
    assert_eq!(warm.body, CRATE);
    assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    let asked = cache.registry.requests("/dl/serde/1.0.0/download");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].headers["authorization"], "upstream-token");
    // cargo's default shape, without the checksum, is an entry of its own: fetched once, then
    // kept.
    for _ in 0..2 {
        let bare = cache
            .get("crates.test", "/crates/serde/1.0.0/download", &[])
            .await;
        assert_eq!(bare.body, CRATE);
        cache.committed("/crates/serde/1.0.0").await;
    }
    assert_eq!(cache.registry.requests("/dl/serde/1.0.0/download").len(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn a_client_naming_a_wrong_checksum_never_fails_one_naming_the_right_one() {
    let cache = Cache::start().await;
    let right = format!("/crates/serde/1.0.0/{}/download", sha256(CRATE));
    let wrong = format!("/crates/serde/1.0.0/{}/download", "0".repeat(64));
    let address = cache.address;
    let forged =
        tokio::spawn(async move { send(address, "GET", "crates.test", &wrong, &[]).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let honest = cache.get("crates.test", &right, &[]).await;
    assert_eq!((honest.status, honest.body.as_slice()), (200, CRATE));
    assert!(!honest.aborted);
    let forged = forged.await.unwrap();
    assert!(forged.status == 502 || forged.aborted, "{forged:?}");
    cache.stop().await;
}

async fn parallel(cache: &Cache, path: &str, n: usize) -> Vec<Reply> {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..n {
        let (address, path) = (cache.address, path.to_owned());
        tasks.spawn(async move { send(address, "GET", "crates.test", &path, &[]).await });
    }
    tasks.join_all().await
}

#[tokio::test]
async fn a_crate_that_does_not_match_its_checksum_is_refused_and_not_kept() {
    let cache = Cache::start().await;
    let path = format!("/crates/evil/1.0.0/{}/download", sha256(CRATE));
    let reply = cache.get("crates.test", &path, &[]).await;
    // Verified before the last byte: the client never gets the whole wrong body.
    assert!(reply.status == 502 || reply.aborted, "{reply:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        cache
            .absent(&format!("/crates/evil/1.0.0/{}", sha256(CRATE)))
            .await
    );
    let again = cache.get("crates.test", &path, &[]).await;
    assert!(again.status == 502 || again.aborted, "{again:?}");
    assert_eq!(cache.registry.requests("/dl/evil/1.0.0/download").len(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn a_missing_crate_is_404_remembered_and_search_is_forwarded() {
    let cache = Cache::start().await;
    for _ in 0..3 {
        let missing = cache
            .get("crates.test", "/index/no/ne/nonexistent", &[])
            .await;
        assert_eq!(missing.status, 404);
    }
    assert_eq!(cache.registry.requests("/idx/no/ne/nonexistent").len(), 1);

    let search = cache
        .send(
            "GET",
            "crates.test",
            "/api/v1/crates?q=serde",
            &[
                ("accept", "application/json"),
                ("authorization", "client-token"),
            ],
        )
        .await;
    assert_eq!(search.status, 200);
    assert_eq!(search.json()["meta"]["total"], 1);
    let asked = cache.registry.requests("/web/api/v1/crates?q=serde");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].headers["accept"], "application/json");
    cache.stop().await;
}

#[tokio::test]
async fn publish_and_other_api_calls_are_refused_as_cargo_prints_them() {
    let cache = Cache::start().await;
    for (method, target, status) in [
        ("PUT", "/api/v1/crates/new", 405),
        ("PUT", "/api/v1/crates/serde/1.0.0/unyank", 405),
        ("DELETE", "/api/v1/crates/serde/1.0.0/yank", 405),
        ("DELETE", "/api/v1/crates/serde/owners", 405),
        ("GET", "/api/v1/crates/serde/owners", 404),
        ("PUT", "/index/se/rd/serde", 405),
    ] {
        let reply = cache
            .send(
                method,
                "crates.test",
                target,
                &[("authorization", "client-token")],
            )
            .await;
        assert_eq!(reply.status, status, "{method} {target}");
        if target.starts_with("/api/") {
            // Cargo prints each error's `detail`.
            assert_eq!(reply.header("content-type"), "application/json", "{target}");
            let detail = &reply.json()["errors"][0]["detail"];
            assert!(detail.is_string(), "{method} {target}: {detail}");
        }
    }
    assert_eq!(cache.registry.total(), 0, "upstream was asked");
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/crates.toml"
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
        r#"index = "https://index.crates.io""#,
        r#"download = "https://static.crates.io/crates""#,
        r#"api = "https://crates.io""#,
        r#"index_ttl = "1m""#,
        r#"negative_ttl = "1m""#,
        r#"online = "pass-through""#,
        r"auth_required = false",
        r#"index = "https://cargo.internal.example.org/api/v1/crates""#,
        r#"online = "refuse""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
