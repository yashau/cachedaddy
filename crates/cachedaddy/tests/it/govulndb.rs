//! The Go vulnerability database end to end, in process, through the binary's own path: the
//! `go-vulndb` preset of `http` under `/govulndb`, asked what govulncheck asks of `-db <url>`
//! (a `HEAD` of `index/modules.json.gz` to see that the database is there, then the gzipped
//! index and reports), against a fake on 127.0.0.1 inside the test standing for vuln.go.dev. No
//! other network.
#![cfg(all(feature = "proto-http", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

/// The database's files, gzipped as vuln.go.dev serves them (`Content-Type: application/json`,
/// no `Content-Encoding`: the client unzips them itself). Any bytes do; these start as gzip does.
const DB: &[u8] = b"\x1f\x8b\x08\x00db: {\"modified\":\"2026-12-04T23:15:55Z\"}";
const MODULES: &[u8] = b"\x1f\x8b\x08\x00modules: [{\"path\":\"example.org/m\",\"vulns\":[]}]";
const REPORT: &[u8] = b"\x1f\x8b\x08\x00report: {\"id\":\"GO-2099-0001\"}";

const FILES: [(&str, &[u8]); 3] = [
    ("/index/db.json.gz", DB),
    ("/index/modules.json.gz", MODULES),
    ("/ID/GO-2099-0001.json.gz", REPORT),
];

#[derive(Debug, Default)]
struct Upstream {
    /// Requests by method and target.
    seen: Mutex<Vec<(Method, String)>>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t == target)
            .count()
    }
}

fn reply(status: u16, headers: &[(&str, &str)], body: &[u8]) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(Bytes::copy_from_slice(body)));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

/// vuln.go.dev: each file with an `ETag` and an hour's freshness; anything else 404 (an HTML
/// page, as the real one answers).
fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state
        .seen
        .lock()
        .unwrap()
        .push((request.method().clone(), target.clone()));
    let Some((_, body)) = FILES.iter().find(|(path, _)| *path == target) else {
        return reply(
            404,
            &[("content-type", "text/html")],
            b"<html>Not Found</html>",
        );
    };
    let etag = format!("\"{}\"", body.len());
    if request
        .headers()
        .get("if-none-match")
        .is_some_and(|tag| tag.as_bytes() == etag.as_bytes())
    {
        return reply(304, &[("etag", &etag)], b"");
    }
    reply(
        200,
        &[
            ("content-type", "application/json"),
            ("cache-control", "public, max-age=3600"),
            ("etag", &etag),
        ],
        body,
    )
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

struct Cache {
    upstream: Arc<Upstream>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// The preset at `/govulndb` on `cache.test`, its upstream the fake.
    async fn start() -> Self {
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
            name = "govulndb"
            type = "http"
            hosts = ["cache.test"]
            path_prefix = "/govulndb"
            preset = "go-vulndb"
            upstream = "http://{upstream_address}"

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
            upstream,
            address,
            server: Some(server),
            fetcher,
            _scratch: scratch,
        }
    }

    /// A request as govulncheck's Go HTTP client sends it: `Accept-Encoding: gzip`, which Go's
    /// transport adds and undoes by itself when an answer comes coded.
    async fn ask(&self, method: Method, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "cache.test")
            .header("user-agent", "Go-http-client/1.1")
            .header("accept-encoding", "gzip")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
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
    body: Vec<u8>,
}

/// govulncheck first asks `HEAD <db>/index/modules.json.gz` and refuses a database that does
/// not answer 200; then it reads `index/db.json.gz`, `index/modules.json.gz` and the reports
/// the index names, and unzips each body itself. The cache answers the `HEAD` cold, serves each
/// file byte for byte with no content coding of its own, and asks nothing upstream once warm.
#[tokio::test]
async fn govulncheck_reads_the_gzipped_database_through_the_cache() {
    let cache = Cache::start().await;
    let probe = cache
        .ask(Method::HEAD, "/govulndb/index/modules.json.gz")
        .await;
    assert_eq!(probe.status, 200, "govulncheck's probe of the database");
    assert_eq!(probe.body, b"", "a HEAD answer has no body");
    let mut asked = Vec::new();
    for round in ["cold", "warm"] {
        for (path, body) in FILES {
            let reply = cache.ask(Method::GET, &format!("/govulndb{path}")).await;
            assert_eq!(reply.status, 200, "{round} {path}");
            assert_eq!(reply.body, body, "{round} {path}: the bytes upstream sent");
            assert_eq!(
                reply.headers.get("content-encoding"),
                None,
                "{round} {path}: a gzipped file is not coded again"
            );
            assert!(reply.headers.get("etag").is_some(), "{round} {path}");
        }
        cache.fetcher.idle().await;
        asked.push(cache.upstream.seen.lock().unwrap().len());
    }
    assert_eq!(asked[0], asked[1], "warm hits ask nothing upstream");
    for (path, _) in FILES {
        let gets = cache
            .upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, target)| method == Method::GET && target == path)
            .count();
        assert_eq!(gets, 1, "{path}: fetched once, then served from the cache");
    }
    cache.stop().await;
}

/// A report the database does not have is a 404 to the client (govulncheck fails on any other
/// status than 200), and a path outside the database's API is never asked upstream.
#[tokio::test]
async fn a_missing_report_is_not_found_and_other_paths_are_not_fetched() {
    let cache = Cache::start().await;
    let missing = cache
        .ask(Method::GET, "/govulndb/ID/GO-2099-9999.json.gz")
        .await;
    assert_eq!(missing.status, 404);
    for path in ["/govulndb/index.json", "/govulndb/example.org/m.json"] {
        assert_eq!(cache.ask(Method::GET, path).await.status, 404, "{path}");
    }
    cache.fetcher.idle().await;
    assert_eq!(cache.upstream.count("/ID/GO-2099-9999.json.gz"), 1);
    assert_eq!(cache.upstream.count("/index.json"), 0);
    assert_eq!(cache.upstream.count("/example.org/m.json"), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints the preset expanded.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/govulndb.toml"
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
        r#"preset = "go-vulndb""#,
        r#"upstream = ["https://vuln.go.dev"]"#,
        r#"path = "/ID/**""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
