//! The `chef` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch
//! directory), the fetcher and the server; against a fake Supermarket on 127.0.0.1 inside the
//! test, which keeps its archives on a storage path it redirects to. No other network.
#![cfg(all(feature = "proto-chef", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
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

const ARCHIVE: &[u8] = b"\x1f\x8bdemo-1.0.0.tgz, a gzipped tar of demo/metadata.json";

/// Where the cache is reached in these tests.
const BASE: &str = "http://chef.test/chef";

/// The universe as the fake Supermarket writes it: its API with the default port spelled out
/// would not reach 127.0.0.1, so it names itself as configured.
fn universe(upstream: SocketAddr) -> String {
    let api = format!("http://{upstream}/up/api/v1");
    format!(
        r#"{{"demo":{{"1.0.0":{{"location_type":"opscode","location_path":"{api}","download_url":"{api}/cookbooks/demo/versions/1.0.0/download","dependencies":{{"base":">= 0.0.0"}}}}}},"base":{{"2.1.0":{{"location_type":"opscode","location_path":"{api}","download_url":"{api}/cookbooks/base/versions/2.1.0/download","dependencies":{{}}}}}}}}"#
    )
}

fn cookbook(upstream: SocketAddr) -> String {
    let api = format!("http://{upstream}/up/api/v1");
    format!(
        r#"{{"name":"demo","latest_version":"{api}/cookbooks/demo/versions/1.0.0","external_url":"https://github.com/example/demo","versions":["{api}/cookbooks/demo/versions/1.0.0"],"deprecated":false}}"#
    )
}

fn version(upstream: SocketAddr) -> String {
    let api = format!("http://{upstream}/up/api/v1");
    format!(
        r#"{{"license":"Apache-2.0","tarball_file_size":{},"version":"1.0.0","cookbook":"{api}/cookbooks/demo","file":"{api}/cookbooks/demo/versions/1.0.0/download","supports":{{"ubuntu":">= 22.04"}}}}"#,
        ARCHIVE.len()
    )
}

// ---------------------------------------------------------------------------------------------
// The fake Supermarket, under /up, with its storage under /store.

#[derive(Debug, Default)]
struct FakeServer {
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl FakeServer {
    fn requests(&self, target: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(seen, _)| seen == target).count()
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
    state
        .seen
        .lock()
        .unwrap()
        .push((target.clone(), request.headers().clone()));
    let json = [
        ("content-type", "application/json; charset=utf-8"),
        ("cache-control", "max-age=0, private, must-revalidate"),
    ];
    match target.as_str() {
        "/up/universe" => reply(200, &json, universe(upstream)),
        "/up/api/v1/cookbooks/demo" => reply(200, &json, cookbook(upstream)),
        "/up/api/v1/cookbooks/demo/versions/1.0.0" => reply(200, &json, version(upstream)),
        // The download path redirects to the storage, as supermarket.chef.io's does.
        "/up/api/v1/cookbooks/demo/versions/1.0.0/download" => reply(
            302,
            &[("location", "/store/tarballs/1/original/demo.tgz?1714639378")],
            "",
        ),
        "/store/tarballs/1/original/demo.tgz?1714639378" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &[("content-type", "application/gzip")], ARCHIVE)
        }
        _ => reply(
            404,
            &json[..1],
            r#"{"error_messages":["Resource does not exist."],"error_code":"NOT_FOUND"}"#,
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
            name = "chef"
            type = "chef"
            hosts = ["chef.test"]
            path_prefix = "/chef"
            upstream = "http://{upstream}/up/"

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

    /// A request as Berkshelf sends it.
    async fn send(&self, method: &str, target: &str) -> Reply {
        let headers = [(
            "user-agent",
            "Chef Client/19.4.46 (ruby-3.3.8; ohai-19.1.24)",
        )];
        send(self.address, method, &format!("/chef{target}"), &headers).await
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target).await
    }

    fn upstream(&self, target: &str) -> usize {
        self.server_state.requests(&format!("/up{target}"))
    }

    async fn committed(&self, key: &str) {
        self.fetcher.idle().await;
        let key = EntryKey {
            cache: CacheName::new("chef").unwrap(),
            key: CacheKey::new(key),
        };
        let entry = self
            .instances
            .metadata
            .get_entry(key.clone())
            .await
            .unwrap();
        assert!(entry.is_some(), "{key:?} was never committed");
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
        .header("host", "chef.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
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

/// `link` below the cache's prefix: it must be the cache's.
fn below_cache(link: &serde_json::Value) -> String {
    let link = link.as_str().unwrap();
    link.strip_prefix(BASE)
        .unwrap_or_else(|| panic!("{link} is not the cache's"))
        .to_owned()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn the_universe_points_every_version_at_the_cache_and_is_kept() {
    let cache = Cache::start().await;
    let first = cache.get("/universe").await;
    assert_eq!(first.status, 200, "{first:?}");
    let served = first.json();
    let demo = &served["demo"]["1.0.0"];
    assert_eq!(demo["location_path"], format!("{BASE}/api/v1"));
    assert_eq!(
        below_cache(&demo["download_url"]),
        "/api/v1/cookbooks/demo/versions/1.0.0/download"
    );
    // Nothing else changed.
    let original: serde_json::Value = serde_json::from_str(&universe(cache.upstream)).unwrap();
    assert_eq!(
        demo["dependencies"],
        original["demo"]["1.0.0"]["dependencies"]
    );
    assert_eq!(demo["location_type"], "opscode");
    assert_eq!(
        first.header("content-type"),
        "application/json; charset=utf-8"
    );
    cache.committed(&format!("/universe#base={BASE}")).await;
    let again = cache.get("/universe").await;
    assert_eq!((again.status, again.body), (200, first.body));
    assert_eq!(cache.upstream("/universe"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn berkshelf_finds_a_version_and_downloads_its_archive_through_the_cache() {
    let cache = Cache::start().await;
    let universe = cache.get("/universe").await.json();
    // Berkshelf asks for the version's document below `location_path`, with underscores.
    let api = below_cache(&universe["demo"]["1.0.0"]["location_path"]);
    let found = cache
        .get(&format!("{api}/cookbooks/demo/versions/1_0_0"))
        .await;
    assert_eq!(found.status, 200, "{found:?}");
    let document = found.json();
    assert_eq!(document["tarball_file_size"], ARCHIVE.len());
    assert_eq!(below_cache(&document["cookbook"]), "/api/v1/cookbooks/demo");
    let file = below_cache(&document["file"]);
    assert_eq!(file, "/api/v1/cookbooks/demo/versions/1.0.0/download");
    // The same version with dots is the same entry.
    let dotted = cache.get("/api/v1/cookbooks/demo/versions/1.0.0").await;
    assert_eq!((dotted.status, dotted.body), (200, found.body));
    assert_eq!(cache.upstream("/api/v1/cookbooks/demo/versions/1.0.0"), 1);

    let archive = cache.get(&file).await;
    assert_eq!((archive.status, archive.body.as_slice()), (200, ARCHIVE));
    assert!(!archive.aborted);
    assert_eq!(archive.header("content-type"), "application/gzip");
    cache
        .committed("/api/v1/cookbooks/demo/versions/1.0.0/download")
        .await;
    let total = cache.server_state.total();
    let warm = cache.get(&file).await;
    assert_eq!((warm.status, warm.body.as_slice()), (200, ARCHIVE));
    assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    assert_eq!(
        cache.server_state.total(),
        total,
        "a warm archive asked upstream"
    );

    // knife reads the cookbook's document first: its links are the cache's too.
    let cookbook = cache.get("/api/v1/cookbooks/demo").await.json();
    assert_eq!(
        below_cache(&cookbook["latest_version"]),
        "/api/v1/cookbooks/demo/versions/1.0.0"
    );
    assert_eq!(
        below_cache(&cookbook["versions"][0]),
        "/api/v1/cookbooks/demo/versions/1.0.0"
    );
    assert_eq!(cookbook["external_url"], "https://github.com/example/demo");
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_is_fetched_once_for_sixteen_clients() {
    let cache = Cache::start().await;
    let target = "/chef/api/v1/cookbooks/demo/versions/1.0.0/download";
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let address = cache.address;
        tasks.spawn(async move { send(address, "GET", target, &[]).await });
    }
    for reply in tasks.join_all().await {
        assert_eq!((reply.status, reply.body.as_slice()), (200, ARCHIVE));
        assert!(!reply.aborted);
    }
    assert_eq!(
        cache.upstream("/api/v1/cookbooks/demo/versions/1.0.0/download"),
        1
    );
    assert_eq!(
        cache
            .server_state
            .requests("/store/tarballs/1/original/demo.tgz?1714639378"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_missing_cookbook_is_404_a_write_405_and_other_paths_never_go_upstream() {
    let cache = Cache::start().await;
    let missing = cache.get("/api/v1/cookbooks/nothing").await;
    assert_eq!(missing.status, 404, "{missing:?}");
    assert_eq!(cache.upstream("/api/v1/cookbooks/nothing"), 1);
    let total = cache.server_state.total();
    let share = cache.send("POST", "/api/v1/cookbooks").await;
    assert_eq!(share.status, 405, "{share:?}");
    for path in [
        "/api/v1/search?q=demo",
        "/cookbooks/demo",
        "/api/v1/cookbooks/demo/versions/x",
    ] {
        let refused = cache.get(path).await;
        assert_eq!(refused.status, 404, "{path}: {refused:?}");
    }
    assert_eq!(
        cache.server_state.total(),
        total,
        "a refused path asked upstream"
    );
    cache.stop().await;
}
