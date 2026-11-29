//! The `go` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake module proxy and a fake checksum database on
//! 127.0.0.1 inside the test, shaped as proxy.golang.org and sum.golang.org answer (an `ETag`
//! naming each body's SHA-256). No other network.
#![cfg(all(feature = "proto-go", feature = "blob-fs", feature = "meta-redb"))]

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

const MOD: &str = "/github.com/!burnt!sushi/toml/@v/v1.3.2.mod";
const ZIP: &str = "/github.com/!burnt!sushi/toml/@v/v1.3.2.zip";
const INFO: &str = "/github.com/!burnt!sushi/toml/@v/v1.3.2.info";
const LIST: &str = "/github.com/!burnt!sushi/toml/@v/list";
const MOD_BODY: &str = "module github.com/BurntSushi/toml\n\ngo 1.18\n";
const ZIP_BODY: &str = "PK\u{3}\u{4} zip bytes";
const LOOKUP: &str = "/lookup/github.com/!burnt!sushi/toml@v1.3.2";
const LOOKUP_BODY: &str = "123\ngithub.com/BurntSushi/toml v1.3.2 h1:x=\n\ngo.sum database tree\n";
const TILE: &str = "/tile/8/0/x001/234.p/5";

fn sha256(body: &str) -> String {
    Digest::from_bytes(Sha256::digest(body.as_bytes()).into()).to_string()
}

/// A version list long enough to be stored coded too (a coding is derived from 1 KiB up).
fn list_body() -> String {
    let mut list = String::new();
    for minor in 0..200 {
        list.push_str("v1.");
        list.push_str(&minor.to_string());
        list.push_str(".0\n");
    }
    list
}

/// proxy.golang.org's and sum.golang.org's `ETag`: the body's SHA-256.
fn etag(body: &str) -> String {
    format!("\"{}\"", sha256(body))
}

// ---------------------------------------------------------------------------------------------
// The fake upstreams: a module proxy under /proxy, a checksum database under /sum.

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct Upstream {
    seen: Mutex<Vec<Seen>>,
}

impl Upstream {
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

fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(Bytes::from(body.to_owned())));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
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
    let text = ("content-type", "text/plain; charset=UTF-8");
    let escaped = |path: &str| path.replace('!', "%21");
    match target.as_str() {
        t if t == format!("/proxy{}", escaped(MOD)) => {
            reply(200, &[text, ("etag", &etag(MOD_BODY))], MOD_BODY)
        }
        t if t == format!("/proxy{}", escaped(ZIP)) => reply(
            200,
            &[
                ("content-type", "application/zip"),
                ("etag", &etag(ZIP_BODY)),
            ],
            ZIP_BODY,
        ),
        t if t == format!("/proxy{}", escaped(INFO)) => reply(
            200,
            &[("content-type", "application/json")],
            r#"{"Version":"v1.3.2","Time":"2022-06-08T13:56:46Z"}"#,
        ),
        t if t == format!("/proxy{}", escaped(LIST)) => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"l1\"") {
                reply(304, &[("etag", "\"l1\"")], "")
            } else {
                reply(200, &[text, ("etag", "\"l1\"")], &list_body())
            }
        }
        // A body that does not match the SHA-256 its ETag names.
        "/proxy/example.com/bad/@v/v1.0.0.zip" => {
            reply(200, &[("etag", &etag("the real zip"))], "a corrupted zip")
        }
        t if t == format!("/sum{}", escaped(LOOKUP)) => {
            reply(200, &[text, ("etag", &etag(LOOKUP_BODY))], LOOKUP_BODY)
        }
        t if t == format!("/sum{TILE}") => reply(200, &[], "0123456789"),
        "/sum/latest" => reply(200, &[text], "go.sum database tree\n123\n"),
        _ => reply(404, &[text], "not found: unknown revision"),
    }
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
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
    upstream: Arc<Upstream>,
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
        let (upstream_address, upstream) = start_upstream().await;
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
            name = "go"
            type = "go"
            hosts = ["go.test"]
            path_prefix = "/go"
            upstream = "http://{upstream_address}/proxy/"
            metadata_ttl = "{ttl}ms"
            sumdb = {{ "sum.golang.org" = "http://{upstream_address}/sum" }}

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
            upstream,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, method: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        // What the go command's net/http client sends, and a GOPROXY URL's credentials.
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "go.test")
            .header("user-agent", "Go-http-client/1.1")
            .header("accept-encoding", "gzip")
            .header("authorization", "Basic dXNlcjpwYXNz")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = match sender.send_request(request).await {
            Ok(response) => response,
            // A body that fails verification before its head was written: the connection is
            // closed with no answer, which the client sees as an aborted download too.
            Err(error) => {
                return Reply {
                    status: 0,
                    headers: HeaderMap::new(),
                    body: Err(error.to_string()),
                };
            }
        };
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body
                .collect()
                .await
                .map(|body| body.to_bytes().to_vec())
                .map_err(|error| error.to_string()),
        }
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target).await
    }

    async fn committed(&self, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("go").unwrap(),
            key: CacheKey::new(key),
        };
        for _ in 0..100 {
            if self
                .instances
                .metadata
                .get_entry(key.clone())
                .await
                .unwrap()
                .is_some()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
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
    /// The body as served, or why it did not arrive whole (an aborted stream).
    body: Result<Vec<u8>, String>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> &str {
        std::str::from_utf8(self.body.as_deref().unwrap()).unwrap()
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_versions_files_are_fetched_once_under_either_spelling_of_the_path() {
    let cache = Cache::start().await;
    // The go command sends `!` as `%21`.
    let first = cache.get(&format!("/go{}", MOD.replace('!', "%21"))).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), MOD_BODY);
    assert!(cache.committed(MOD).await);
    let again = cache.get(&format!("/go{MOD}")).await;
    assert_eq!(again.text(), MOD_BODY);
    assert!(again.header("cache-control").contains("immutable"));
    let head = cache.send("HEAD", &format!("/go{MOD}")).await;
    assert_eq!(head.status, 200);

    let zip = cache.get(&format!("/go{ZIP}")).await;
    assert_eq!(zip.text(), ZIP_BODY);
    // An archive is never served with a content coding.
    assert_eq!(zip.header("content-encoding"), "");
    assert!(cache.committed(ZIP).await);
    assert_eq!(cache.get(&format!("/go{ZIP}")).await.text(), ZIP_BODY);
    assert_eq!(cache.get(&format!("/go{INFO}")).await.status, 200);
    assert!(cache.committed(INFO).await);
    assert_eq!(cache.get(&format!("/go{INFO}")).await.status, 200);

    for path in [MOD, ZIP, INFO] {
        let seen = cache
            .upstream
            .requests(&format!("/proxy{}", path.replace('!', "%21")));
        assert_eq!(seen.len(), 1, "{path} fetched once");
        for name in ["authorization", "user-agent"] {
            assert!(
                seen[0]
                    .headers
                    .get(name)
                    .is_none_or(|v| v != "Basic dXNlcjpwYXNz" && v != "Go-http-client/1.1"),
                "the client's {name} was sent upstream"
            );
        }
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_list_is_served_coded_from_the_cache() {
    let cache = Cache::start().await;
    let target = format!("/go{LIST}");
    let first = cache.get(&target).await;
    assert_eq!(first.text(), list_body());
    assert!(cache.committed(LIST).await);
    // The go command's net/http asks for gzip and decodes it. The variant is derived once the
    // list is committed.
    let mut coded = cache.get(&target).await;
    for _ in 0..100 {
        if coded.header("content-encoding") == "gzip" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        coded = cache.get(&target).await;
    }
    assert_eq!(coded.header("content-encoding"), "gzip");
    assert!(coded.body.as_ref().unwrap().starts_with(&[0x1f, 0x8b]));
    let upstream = format!("/proxy{}", LIST.replace('!', "%21"));
    assert_eq!(cache.upstream.requests(&upstream).len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_list_is_revalidated_after_its_ttl() {
    let cache = Cache::start_with_ttl(TTL).await;
    let target = format!("/go{LIST}");
    assert_eq!(cache.get(&target).await.text(), list_body());
    assert!(cache.committed(LIST).await);
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    assert_eq!(cache.get(&target).await.status, 200);
    let upstream = format!("/proxy{}", LIST.replace('!', "%21"));
    let seen = cache.upstream.requests(&upstream);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers.get("if-none-match").unwrap(), "\"l1\"");
    cache.stop().await;
}

#[tokio::test]
async fn a_404_is_remembered_and_what_go_never_asks_never_goes_upstream() {
    let cache = Cache::start().await;
    // `go get` probing a package path's prefixes for its module.
    let missing = "/go/github.com/!burnt!sushi/toml/internal/@v/list";
    for _ in 0..3 {
        let reply = cache.get(missing).await;
        assert_eq!(reply.status, 404);
    }
    assert_eq!(
        cache
            .upstream
            .requests("/proxy/github.com/%21burnt%21sushi/toml/internal/@v/list")
            .len(),
        1
    );
    let before = cache.upstream.total();
    for target in [
        "/go/github.com/!burnt!sushi/toml/@v/master.mod",
        "/go/github.com/!burnt!sushi/toml/@v/v1.3.zip",
        "/go/github.com/BurntSushi/toml/@v/list",
        "/go/github.com/!burnt!sushi/toml",
        "/go/robots.txt",
        "/go/sumdb/sum.golang.org/lookup/github.com/!burnt!sushi/toml@v1.3",
        "/go/sumdb/other.example/supported",
        "/go/sumdb/sum.golang.org/tile/8/0/0001",
    ] {
        assert_eq!(cache.get(target).await.status, 404, "{target}");
    }
    let put = cache.send("PUT", &format!("/go{ZIP}")).await;
    assert_eq!(put.status, 405);
    assert_eq!(cache.upstream.total(), before, "none of them went upstream");
    cache.stop().await;
}

#[tokio::test]
async fn a_body_is_verified_against_the_sha256_its_etag_names() {
    let cache = Cache::start().await;
    let bad = cache.get("/go/example.com/bad/@v/v1.0.0.zip").await;
    assert!(bad.body.is_err(), "a mismatch is an aborted body: {bad:?}");
    assert!(!cache.committed("/example.com/bad/@v/v1.0.0.zip").await);
    // Asked again, asked upstream again: nothing was kept.
    let _ = cache.get("/go/example.com/bad/@v/v1.0.0.zip").await;
    assert_eq!(
        cache
            .upstream
            .requests("/proxy/example.com/bad/@v/v1.0.0.zip")
            .len(),
        2
    );
    cache.stop().await;
}

#[tokio::test]
async fn the_checksum_database_is_proxied_and_supported_is_answered_by_the_cache() {
    let cache = Cache::start().await;
    let supported = cache.get("/go/sumdb/sum.golang.org/supported").await;
    assert_eq!(supported.status, 200);
    assert_eq!(supported.text(), "");
    assert_eq!(cache.upstream.total(), 0, "supported is the cache's own");

    let lookup = format!("/go/sumdb/sum.golang.org{}", LOOKUP.replace('!', "%21"));
    assert_eq!(cache.get(&lookup).await.text(), LOOKUP_BODY);
    assert!(
        cache
            .committed(&format!("/sumdb/sum.golang.org{LOOKUP}"))
            .await
    );
    assert_eq!(cache.get(&lookup).await.text(), LOOKUP_BODY);
    let tile = format!("/go/sumdb/sum.golang.org{TILE}");
    let first = cache.get(&tile).await;
    assert_eq!(first.text(), "0123456789");
    assert_eq!(first.header("content-encoding"), "");
    assert!(
        cache
            .committed(&format!("/sumdb/sum.golang.org{TILE}"))
            .await
    );
    assert_eq!(cache.get(&tile).await.text(), "0123456789");
    assert_eq!(
        cache.get("/go/sumdb/sum.golang.org/latest").await.text(),
        "go.sum database tree\n123\n"
    );
    assert_eq!(
        cache
            .upstream
            .requests(&format!("/sum{}", LOOKUP.replace('!', "%21")))
            .len(),
        1
    );
    assert_eq!(cache.upstream.requests(&format!("/sum{TILE}")).len(), 1);
    assert_eq!(cache.upstream.requests("/sum/latest").len(), 1);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/go.toml");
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
        r#"upstream = "https://proxy.golang.org""#,
        r#"upstream = "https://goproxy.cn""#,
        r#"metadata_ttl = "10m""#,
        r#"metadata_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        "etag_sha256 = true",
        r#""sum.golang.org" = "https://sum.golang.org""#,
        r#""sum.golang.org" = "https://goproxy.cn/sumdb/sum.golang.org""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
