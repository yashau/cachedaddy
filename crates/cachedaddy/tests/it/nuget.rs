//! The `nuget` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake v3 feed on 127.0.0.1 inside the test, whose
//! service index puts search on another host (here `localhost`), whose registration hive answers
//! gzip-coded as nuget.org's does, and whose package storage names each package's SHA-512 in
//! `x-ms-meta-sha512` (one of them wrongly), and whose `fresh` package has a version too new for
//! a minimum release age and one on a denylist. No other network.
#![cfg(all(feature = "proto-nuget", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

use crate::common;

/// The packages the fake feed serves: a `.nupkg` is a zip archive; any bytes do here.
const PACKAGE: &[u8] = b"demo 1.0.0, a zip archive as nuget pack writes it\n";
const LIE: &[u8] = b"demo 0.9.0, as its storage names it\n";
const NUSPEC: &[u8] =
    b"<?xml version=\"1.0\"?><package><metadata><id>Demo</id></metadata></package>";

fn sha512(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes))
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read as _;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .unwrap();
    out
}

#[derive(Debug, Clone)]
struct Seen {
    host: String,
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
}

fn reply(status: u16, headers: &[(&str, &str)], body: Vec<u8>) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

/// The feed's service index: everything on its own host but search, on `localhost`.
fn service_index(port: u16) -> String {
    let own = format!("http://127.0.0.1:{port}");
    let other = format!("http://localhost:{port}");
    format!(
        r#"{{
  "version": "3.0.0",
  "resources": [
    {{ "@id": "{other}/query", "@type": "SearchQueryService/3.5.0" }},
    {{ "@id": "{own}/v3/registration-gz/", "@type": "RegistrationsBaseUrl/3.6.0" }},
    {{ "@id": "{own}/v3-flatcontainer/", "@type": "PackageBaseAddress/3.0.0" }},
    {{ "@id": "{own}/api/v2/package", "@type": "PackagePublish/2.0.0" }},
    {{ "@id": "{own}/v3/catalog0/index.json", "@type": "Catalog/3.0.0" }}
  ]
}}"#
    )
}

/// The registration index of `demo`, with its one page inlined.
fn registration(port: u16) -> String {
    let own = format!("http://127.0.0.1:{port}");
    format!(
        r#"{{"@id":"{own}/v3/registration-gz/demo/index.json","count":1,"items":[{{"@id":"{own}/v3/registration-gz/demo/index.json#page/1.0.0/1.0.0","count":1,"items":[{{"@id":"{own}/v3/registration-gz/demo/1.0.0.json","catalogEntry":{{"@id":"{own}/v3/catalog0/data/demo.1.0.0.json","id":"Demo","version":"1.0.0"}},"packageContent":"{own}/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg","registration":"{own}/v3/registration-gz/demo/index.json"}}],"parent":"{own}/v3/registration-gz/demo/index.json","lower":"1.0.0","upper":"1.0.0"}}]}}"#
    )
}

/// The registration index of `fresh`: 1.0.0 old, 2.0.0 published after any test runs, 3.0.0 old
/// (and denied by the test's configuration).
fn fresh_registration(port: u16) -> String {
    let own = format!("http://127.0.0.1:{port}");
    let leaf = |version: &str, published: &str| {
        format!(
            r#"{{"@id":"{own}/v3/registration-gz/fresh/{version}.json","catalogEntry":{{"id":"Fresh","version":"{version}","published":"{published}","listed":true}},"packageContent":"{own}/v3-flatcontainer/fresh/{version}/fresh.{version}.nupkg"}}"#
        )
    };
    format!(
        r#"{{"@id":"{own}/v3/registration-gz/fresh/index.json","count":1,"items":[{{"@id":"{own}/v3/registration-gz/fresh/index.json#page/1.0.0/3.0.0","count":3,"items":[{},{},{}],"lower":"1.0.0","upper":"3.0.0"}}]}}"#,
        leaf("1.0.0", "2020-01-01T00:00:00+00:00"),
        leaf("2.0.0", "2999-01-01T00:00:00+00:00"),
        leaf("3.0.0", "2020-02-01T00:00:00+00:00"),
    )
}

/// A `fresh` package's bytes.
fn fresh(version: &str) -> Vec<u8> {
    format!("fresh {version}, a zip archive\n").into_bytes()
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let host = request
        .headers()
        .get("host")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    state.seen.lock().unwrap().push(Seen {
        host: host.clone(),
        target: target.clone(),
        headers: request.headers().clone(),
    });
    let port: u16 = host.rsplit_once(':').unwrap().1.parse().unwrap();
    let json = ("content-type", "application/json");
    let package = ("content-type", "application/octet-stream");
    match target.as_str() {
        "/v3/index.json" => reply(200, &[json], service_index(port).into_bytes()),
        // As nuget.org's hive answers: gzip-coded whatever the request accepts.
        "/v3/registration-gz/demo/index.json" => reply(
            200,
            &[json, ("content-encoding", "gzip")],
            gzip(registration(port).as_bytes()),
        ),
        "/v3-flatcontainer/demo/index.json" => reply(
            200,
            &[json, ("etag", "\"versions-1\"")],
            br#"{"versions":["0.9.0","1.0.0"]}"#.to_vec(),
        ),
        "/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg" => reply(
            200,
            &[package, ("x-ms-meta-SHA512", &sha512(PACKAGE))],
            PACKAGE.to_vec(),
        ),
        "/v3-flatcontainer/demo/0.9.0/demo.0.9.0.nupkg" => reply(
            200,
            &[package, ("x-ms-meta-SHA512", &sha512(LIE))],
            b"other bytes\n".to_vec(),
        ),
        "/v3/registration-gz/fresh/index.json" => reply(
            200,
            &[json, ("content-encoding", "gzip")],
            gzip(fresh_registration(port).as_bytes()),
        ),
        "/v3-flatcontainer/fresh/index.json" => reply(
            200,
            &[json],
            br#"{"versions":["1.0.0","2.0.0","3.0.0"]}"#.to_vec(),
        ),
        t if t.starts_with("/v3-flatcontainer/fresh/") && t.contains("/fresh.") => {
            let version = t.split('/').nth(3).unwrap();
            let body = fresh(version);
            reply(200, &[package, ("x-ms-meta-SHA512", &sha512(&body))], body)
        }
        "/v3-flatcontainer/demo/1.0.0/demo.nuspec" => {
            reply(200, &[("content-type", "text/xml")], NUSPEC.to_vec())
        }
        t if t.starts_with("/query?") && host.starts_with("localhost:") => reply(
            200,
            &[json],
            br#"{"totalHits":1,"data":[{"id":"Demo","version":"1.0.0"}]}"#.to_vec(),
        ),
        _ => reply(404, &[], b"Not Found".to_vec()),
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

struct Cache {
    upstream: Arc<Upstream>,
    /// The fake feed's port: its own host is `127.0.0.1`, search's `localhost`.
    port: u16,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: cachedaddy::config::Instances,
    _scratch: tempfile::TempDir,
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    aborted: bool,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Cache {
    async fn start() -> Self {
        Self::start_with("").await
    }

    /// A cache with `extra` settings of its own.
    async fn start_with(extra: &str) -> Self {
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
            name = "demo"
            type = "nuget"
            hosts = ["nuget.test"]
            path_prefix = "/nuget"
            upstream = "http://{upstream_address}/v3/index.json"
            resource_hosts = ["localhost"]
            fetch = {{ headers = {{ authorization = "Bearer feed-token" }} }}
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
            upstream,
            port: upstream_address.port(),
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// How many entries the cache holds once every fetch has finished
    /// ([`common::settled_keys`]).
    async fn stable(&self) -> usize {
        common::settled_keys(&self.fetcher, self.instances.metadata.as_ref(), "demo")
            .await
            .len()
    }

    /// A request as the `NuGet` client sends it, with the credentials a `nuget.config`
    /// `<packageSourceCredentials>` entry would add. `target` is below the cache's prefix, or a
    /// link the cache gave.
    async fn send(&self, method: &str, target: &str, gzip: bool) -> Reply {
        let target = target
            .strip_prefix("http://nuget.test")
            .map_or_else(|| format!("/nuget{target}"), str::to_owned);
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "nuget.test")
            .header("user-agent", "NuGet .NET Core MSBuild Task/7.0.0")
            .header("x-nuget-session-id", "0b5a9d77-2ad7-4b5c-9e43-2a1e3c1f0e11")
            .header("authorization", "Basic dXNlcjpwYXNz");
        if gzip {
            request = request.header("accept-encoding", "gzip, deflate");
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::new())).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        // A body that fails part way (a digest mismatch) arrives cut.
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

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target, false).await
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

/// The `@id` of the service index's resource of `kind`.
fn resource(index: &serde_json::Value, kind: &str) -> String {
    index["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["@type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {index}"))["@id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one restore's requests, step by step"
)]
async fn a_restore_goes_through_the_cache_and_packages_are_kept_and_verified() {
    let cache = Cache::start().await;
    let port = cache.port;

    // The service index names the cache for every resource the client fetches.
    let first = cache.get("/v3/index.json").await;
    assert_eq!(first.status, 200, "{}", first.text());
    let index: serde_json::Value = serde_json::from_slice(&first.body).unwrap();
    let flat = resource(&index, "PackageBaseAddress/3.0.0");
    assert_eq!(
        flat,
        format!("http://nuget.test/nuget/flat/http/127.0.0.1:{port}/v3-flatcontainer/")
    );
    let hive = resource(&index, "RegistrationsBaseUrl/3.6.0");
    assert_eq!(
        hive,
        format!("http://nuget.test/nuget/registration/http/127.0.0.1:{port}/v3/registration-gz/")
    );
    let search = resource(&index, "SearchQueryService/3.5.0");
    assert_eq!(
        search,
        format!("http://nuget.test/nuget/search/http/localhost:{port}/query")
    );
    assert_eq!(
        resource(&index, "PackagePublish/2.0.0"),
        "http://nuget.test/nuget/publish"
    );
    assert_eq!(
        resource(&index, "Catalog/3.0.0"),
        format!("http://127.0.0.1:{port}/v3/catalog0/index.json"),
        "a resource no client of the cache fetches stays as the feed wrote it"
    );
    let index_entries = cache.stable().await;
    assert_eq!(cache.get("/v3/index.json").await.body, first.body);
    let fetched = cache.upstream.requests("/v3/index.json");
    assert_eq!(fetched.len(), 1, "the service index is fetched once");
    assert_eq!(
        fetched[0].headers.get("authorization").unwrap(),
        "Bearer feed-token",
        "the feed gets the cache's credentials, never the client's"
    );

    // The version list, as restore asks for it: fetched once.
    for _ in 0..2 {
        let versions = cache.get(&format!("{flat}demo/index.json")).await;
        assert_eq!(versions.status, 200, "{}", versions.text());
        assert_eq!(versions.body, br#"{"versions":["0.9.0","1.0.0"]}"#);
    }
    assert_eq!(
        cache
            .upstream
            .requests("/v3-flatcontainer/demo/index.json")
            .len(),
        1
    );
    let after_versions = cache.stable().await;
    assert!(after_versions > index_entries);

    // The package, verified by the SHA-512 its answer names, then a hit; and its manifest.
    for _ in 0..2 {
        let package = cache
            .get(&format!("{flat}demo/1.0.0/demo.1.0.0.nupkg"))
            .await;
        assert_eq!(package.status, 200, "{}", package.text());
        assert_eq!(package.body, PACKAGE);
        assert_eq!(package.headers.get("content-encoding"), None);
    }
    assert_eq!(
        cache
            .upstream
            .requests("/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg")
            .len(),
        1
    );
    let nuspec = cache.get(&format!("{flat}demo/1.0.0/demo.nuspec")).await;
    assert_eq!(nuspec.status, 200, "{}", nuspec.text());
    assert_eq!(nuspec.body, NUSPEC);
    let kept = cache.stable().await;
    assert_eq!(kept, after_versions + 2);

    // Bytes that are not what the storage names are never served whole, nor kept.
    let lied = cache
        .get(&format!("{flat}demo/0.9.0/demo.0.9.0.nupkg"))
        .await;
    assert!(
        lied.aborted || lied.status >= 500,
        "a mismatch is refused: {lied:?}"
    );
    assert_ne!(lied.body, b"other bytes\n");
    assert_eq!(cache.stable().await, kept, "the mismatch is not stored");

    // The gzip-coded registration index: decoded, its links pointed at the cache, and served
    // coded or not as the client accepts.
    let plain = cache.get(&format!("{hive}demo/index.json")).await;
    assert_eq!(plain.status, 200, "{}", plain.text());
    assert_eq!(plain.headers.get("content-encoding"), None);
    let registration: serde_json::Value = serde_json::from_slice(&plain.body).unwrap();
    let leaf = &registration["items"][0]["items"][0];
    assert_eq!(
        leaf["packageContent"],
        format!("{flat}demo/1.0.0/demo.1.0.0.nupkg")
    );
    assert_eq!(leaf["@id"], format!("{hive}demo/1.0.0.json"));
    assert_eq!(
        registration["items"][0]["@id"],
        format!("{hive}demo/index.json#page/1.0.0/1.0.0")
    );
    assert_eq!(
        leaf["catalogEntry"]["@id"],
        format!("http://127.0.0.1:{port}/v3/catalog0/data/demo.1.0.0.json")
    );
    // A client that accepts gzip gets the same rewritten document: this one is too small for
    // the core to derive codings of, so plain.
    let coded = cache
        .send("GET", &format!("{hive}demo/index.json"), true)
        .await;
    assert_eq!(coded.status, 200);
    let body = match coded.headers.get("content-encoding") {
        Some(coding) if coding == "gzip" => gunzip(&coded.body),
        None => coded.body.clone(),
        Some(other) => panic!("served as {other:?}"),
    };
    assert_eq!(body, plain.body);
    assert_eq!(
        cache
            .upstream
            .requests("/v3/registration-gz/demo/index.json")
            .len(),
        1
    );

    // Search goes to its own host, each time, without the feed's credentials.
    for _ in 0..2 {
        let found = cache.get(&format!("{search}?q=demo&take=20")).await;
        assert_eq!(found.status, 200, "{}", found.text());
        assert!(found.text().contains("\"Demo\""), "{}", found.text());
    }
    let searched = cache.upstream.requests("/query?q=demo&take=20");
    assert_eq!(searched.len(), 2, "search is passed through, never kept");
    assert!(
        searched
            .iter()
            .all(|seen| seen.host.starts_with("localhost:"))
    );
    assert!(
        searched
            .iter()
            .all(|seen| seen.headers.get("authorization").is_none()),
        "another host never gets the feed's credentials: {searched:?}"
    );

    // Publishing is refused, and nothing reaches the feed.
    for (method, target) in [
        ("PUT", "/publish"),
        ("DELETE", "/publish/Demo/1.0.0"),
        ("POST", "/publish/Demo/1.0.0"),
        ("PUT", "/v3/index.json"),
    ] {
        let refused = cache.send(method, target, false).await;
        assert_eq!(refused.status, 405, "{method} {target}: {}", refused.text());
    }
    assert!(
        cache
            .upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|seen| !seen.target.starts_with("/api/v2/package"))
    );

    // Nothing else is served.
    for target in [
        "/",
        "/v3-flatcontainer/demo/index.json",
        "/flat/http/evil.example/v3-flatcontainer/demo/index.json",
        "/catalog/http/127.0.0.1/v3/catalog0/index.json",
    ] {
        assert_eq!(cache.get(target).await.status, 404, "{target}");
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_minimum_release_age_and_the_denylist_hold_versions_back() {
    let cache = Cache::start_with(
        r#"min_age = { age = "3d" }
            deny = ["Fresh@3.0"]"#,
    )
    .await;
    let port = cache.port;
    let flat = format!("/flat/http/127.0.0.1:{port}/v3-flatcontainer/fresh");
    let hive = format!("/registration/http/127.0.0.1:{port}/v3/registration-gz/fresh");

    // The version list as restore reads it: dated by the registration, which the service index
    // names; 2.0.0 is too new, 3.0.0 denied.
    for _ in 0..2 {
        let versions = cache.get(&format!("{flat}/index.json")).await;
        assert_eq!(versions.status, 200, "{}", versions.text());
        assert_eq!(versions.body, br#"{"versions":["1.0.0"]}"#);
    }
    // The registration, as other commands read it, filtered the same way.
    let registration = cache.get(&format!("{hive}/index.json")).await;
    assert_eq!(registration.status, 200, "{}", registration.text());
    let registration: serde_json::Value = serde_json::from_slice(&registration.body).unwrap();
    let page = &registration["items"][0];
    assert_eq!(page["count"], 1);
    assert_eq!(page["items"][0]["catalogEntry"]["version"], "1.0.0");
    assert_eq!(
        page["items"][0]["packageContent"],
        format!("http://nuget.test/nuget{flat}/1.0.0/fresh.1.0.0.nupkg")
    );
    // Each document fetched once.
    for target in [
        "/v3/index.json",
        "/v3/registration-gz/fresh/index.json",
        "/v3-flatcontainer/fresh/index.json",
    ] {
        assert_eq!(cache.upstream.requests(target).len(), 1, "{target}");
    }

    // A held version's package is 404, a denied one's 403; neither asked upstream.
    let held = cache.get(&format!("{flat}/2.0.0/fresh.2.0.0.nupkg")).await;
    assert_eq!(held.status, 404, "{}", held.text());
    assert!(held.text().contains("min_age"), "{}", held.text());
    let nuspec = cache.get(&format!("{flat}/2.0.0/fresh.nuspec")).await;
    assert_eq!(nuspec.status, 404, "{}", nuspec.text());
    let denied = cache.get(&format!("{flat}/3.0.0/fresh.3.0.0.nupkg")).await;
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert!(denied.text().contains("denylist"), "{}", denied.text());
    for version in ["2.0.0", "3.0.0"] {
        assert!(
            cache
                .upstream
                .requests(&format!(
                    "/v3-flatcontainer/fresh/{version}/fresh.{version}.nupkg"
                ))
                .is_empty(),
            "{version}"
        );
    }
    // An old one is served.
    let served = cache.get(&format!("{flat}/1.0.0/fresh.1.0.0.nupkg")).await;
    assert_eq!(served.status, 200, "{}", served.text());
    assert_eq!(served.body, fresh("1.0.0"));
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/nuget.toml"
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
        r#"upstream = "https://api.nuget.org/v3/index.json""#,
        r#"resource_hosts = ["*.nuget.org"]"#,
        "resource_hosts = []",
        r#"index_ttl = "1h""#,
        r#"metadata_ttl = "10m""#,
        r#"negative_ttl = "1m""#,
        "verify_blob_sha512 = true",
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
