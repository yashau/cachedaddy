//! The `swift` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake Swift package registry on
//! 127.0.0.1 inside the test, below a path and with links relative to its origin as some
//! registries write them, or absolute as the specification's examples do. No other network.
#![cfg(all(feature = "proto-swift", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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

const HOUR: Duration = Duration::from_secs(3600);

/// Where the fake registry answers, below its origin.
const ROOT: &str = "/api/registry/swift";

const ZIP: &[u8] = b"PK\x03\x04 LinkedList-1.1.1.zip: the package's sources in real life";
const ZIP_OLD: &[u8] = b"PK\x03\x04 LinkedList-1.0.0.zip, served from the registry's storage";
const ZIP_EVIL: &[u8] = b"PK\x03\x04 not the archive the metadata names";
const MANIFEST: &str = "// swift-tools-version:5.7\nimport PackageDescription\n\nlet package = Package(name: \"LinkedList\")\n";
const MANIFEST_58: &str = "// swift-tools-version:5.8\nimport PackageDescription\n\nlet package = Package(name: \"LinkedList\")\n";
const SIGNATURE: &str = "bm90IGEgcmVhbCBzaWduYXR1cmUsIGtlcHQgYXMgd3JpdHRlbg==";

/// The token of principal `ci` of the `/swift-auth` cache's auth scheme, and its SHA-256.
const TOKEN: &str = "swift-client-token";
const TOKEN_SHA256: &str = "809d3386e811c0280659a4e11bd94878bbc46b6e4b6ce8c46ee9c04bf971c917";

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

fn metadata(version: &str, checksum: &str) -> String {
    format!(
        r#"{{"id":"mona.LinkedList","version":"{version}","resources":[{{"name":"source-archive","type":"application/zip","checksum":"{checksum}","signing":{{"signatureBase64Encoded":"{SIGNATURE}","signatureFormat":"cms-1.0.0"}}}}],"metadata":{{"repositoryURLs":["https://example.org/mona/LinkedList"]}},"publishedAt":"2026-01-02T03:04:05.000Z"}}"#
    )
}

// ---------------------------------------------------------------------------------------------
// The fake registry.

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

fn json(body: String, link: &str) -> http::Response<Full<Bytes>> {
    let mut headers = vec![
        ("content-type", "application/json; charset=utf-8"),
        ("content-version", "1"),
        ("cache-control", "max-age=0, private, must-revalidate"),
    ];
    if !link.is_empty() {
        headers.push(("link", link));
    }
    reply(200, &headers, body)
}

fn problem(status: u16, detail: &str) -> http::Response<Full<Bytes>> {
    reply(
        status,
        &[
            ("content-type", "application/problem+json"),
            ("content-version", "1"),
        ],
        format!(r#"{{"detail":"{detail}"}}"#),
    )
}

fn manifest(body: &str, link: &str, filename: &str) -> http::Response<Full<Bytes>> {
    let disposition = format!("attachment; filename=\"{filename}\"");
    let mut headers = vec![
        ("content-type", "text/x-swift"),
        ("content-version", "1"),
        ("cache-control", "public, immutable"),
        ("content-disposition", disposition.as_str()),
    ];
    if !link.is_empty() {
        headers.push(("link", link));
    }
    reply(200, &headers, body.to_owned())
}

fn archive(body: &'static [u8], digest: Option<&str>) -> http::Response<Full<Bytes>> {
    let mut headers = vec![
        ("content-type", "application/zip"),
        ("content-version", "1"),
        ("cache-control", "public, immutable"),
        (
            "content-disposition",
            "attachment; filename=\"LinkedList-1.1.1.zip\"",
        ),
        ("x-swift-package-signature-format", "cms-1.0.0"),
        ("x-swift-package-signature", SIGNATURE),
    ];
    if let Some(digest) = digest {
        headers.push(("digest", digest));
    }
    reply(200, &headers, body)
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
        headers,
    });
    let Some(path) = target.strip_prefix(ROOT) else {
        // The registry's storage, which its archives redirect to.
        return match target.as_str() {
            "/storage/LinkedList-1.0.0.zip?signed=1" => {
                reply(200, &[("content-type", "application/zip")], ZIP_OLD)
            }
            _ => reply(404, &[], "no such object"),
        };
    };
    let digest = format!("sha-256={}", STANDARD.encode(Sha256::digest(ZIP)));
    match path {
        // Two pages, linked relative to the origin, then absolutely.
        "/mona/LinkedList" => json(
            format!(
                r#"{{"releases":{{"1.1.1":{{"url":"{ROOT}/mona/LinkedList/1.1.1"}},"1.1.0":{{"url":"{ROOT}/mona/LinkedList/1.1.0","problem":{{"status":410,"title":"Gone","detail":"this release was removed from the registry"}}}}}}}}"#
            ),
            &format!(
                "<https://example.org/mona/LinkedList>; rel=\"canonical\", <{ROOT}/mona/LinkedList/1.1.1>; rel=\"latest-version\", <{ROOT}/mona/LinkedList?page=2>; rel=\"next\""
            ),
        ),
        "/mona/LinkedList?page=2" => json(
            r#"{"releases":{"1.0.0":{}}}"#.to_owned(),
            &format!("<{ROOT}/mona/LinkedList>; rel=\"first\""),
        ),
        "/mona/LinkedList/1.1.1" => json(
            metadata("1.1.1", &hex(ZIP)),
            &format!(
                "<{ROOT}/mona/LinkedList/1.1.1>; rel=\"latest-version\", <{ROOT}/mona/LinkedList/1.0.0>; rel=\"predecessor-version\""
            ),
        ),
        "/mona/LinkedList/1.0.0" => json(metadata("1.0.0", &hex(ZIP_OLD)), ""),
        "/mona/LinkedList/6.6.6" => json(metadata("6.6.6", &hex(ZIP)), ""),
        "/mona/LinkedList/7.7.7" => json(metadata("7.7.7", &hex(ZIP)), ""),
        "/mona/LinkedList/1.1.1/Package.swift" => manifest(
            MANIFEST,
            &format!(
                "<{ROOT}/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8>; rel=\"alternate\"; filename=\"Package@swift-5.8.swift\"; swift-tools-version=\"5.8\""
            ),
            "Package.swift",
        ),
        "/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8" => {
            manifest(MANIFEST_58, "", "Package@swift-5.8.swift")
        }
        "/mona/LinkedList/1.1.1/Package.swift?swift-version=6.0" => reply(
            303,
            &[
                (
                    "location",
                    &format!("{ROOT}/mona/LinkedList/1.1.1/Package.swift"),
                ),
                ("content-version", "1"),
            ],
            "",
        ),
        "/mona/LinkedList/1.1.1.zip" => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            archive(ZIP, Some(&digest))
        }
        "/mona/LinkedList/1.0.0.zip" => reply(
            303,
            &[("location", "/storage/LinkedList-1.0.0.zip?signed=1")],
            "",
        ),
        // The metadata names another archive.
        "/mona/LinkedList/6.6.6.zip" => archive(ZIP_EVIL, None),
        // The metadata names it, the answer's digest field another.
        "/mona/LinkedList/7.7.7.zip" => archive(
            ZIP,
            Some("sha-256=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ),
        "/identifiers?url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList" => {
            json(r#"{"identifiers":["mona.LinkedList"]}"#.to_owned(), "")
        }
        // A client probing layouts asks for a path that reads as a release with a version the
        // registry rejects.
        "/api/registry/LinkedList" => problem(400, "LinkedList is not a valid version"),
        _ => problem(404, "not found"),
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
    async fn start() -> Self {
        let (upstream, registry) = start_registry().await;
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
            name = "swift"
            type = "swift"
            hosts = ["swift.test"]
            path_prefix = "/swift"
            upstream = "http://{upstream}{ROOT}/"
            list_ttl = "{hour}ms"
            release_ttl = "{hour}ms"
            fetch = {{ headers = {{ authorization = "Bearer upstream-token" }} }}

            [[auth]]
            name = "local"
            type = "static"
            principals = [{{ name = "ci", token_sha256 = "{TOKEN_SHA256}" }}]

            [[cache]]
            name = "swift-auth"
            type = "swift"
            hosts = ["swift.test"]
            path_prefix = "/swift-auth"
            upstream = "http://{upstream}{ROOT}/"
            auth = ["local"]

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
            hour = HOUR.as_millis(),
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
            registry,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as `SwiftPM` sends it (its `Accept` for the endpoint), with credentials of the
    /// client's own, which must never go upstream.
    async fn send(&self, method: &str, path: &str, accept: &str) -> Reply {
        let accept = format!("application/vnd.swift.registry.v1+{accept}");
        let headers = [
            ("authorization", "Basic Y2k6Y2xpZW50LXRva2Vu"),
            ("user-agent", "SwiftPackageManager/6.4.3"),
            ("accept", accept.as_str()),
        ];
        send(self.address, method, &format!("/swift{path}"), &headers).await
    }

    async fn get(&self, path: &str, accept: &str) -> Reply {
        self.send("GET", path, accept).await
    }

    fn upstream(&self, path: &str) -> Vec<Seen> {
        self.registry.requests(&format!("{ROOT}{path}"))
    }

    async fn committed(&self, key: &str) {
        self.fetcher.idle().await;
        assert!(
            self.entry(key).await.is_some(),
            "{key:?} was never committed"
        );
    }

    /// A rewritten document's entry, kept per base URL the client reached the cache at.
    async fn committed_document(&self, key: &str) {
        self.committed(&format!("{key}#base=http://swift.test/swift"))
            .await;
    }

    async fn entry(&self, key: &str) -> Option<cachedaddy_api::Entry> {
        let key = EntryKey {
            cache: CacheName::new("swift").unwrap(),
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
        .header("host", "swift.test");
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

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

async fn parallel(cache: &Cache, path: &str, n: usize) -> Vec<Reply> {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..n {
        let (address, target) = (cache.address, format!("/swift{path}"));
        tasks.spawn(async move {
            let accept = [("accept", "application/vnd.swift.registry.v1+zip")];
            send(address, "GET", &target, &accept).await
        });
    }
    tasks.join_all().await
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_release_list_and_its_pages_name_the_cache_and_keep_their_api_version() {
    let cache = Cache::start().await;
    let base = "http://swift.test/swift";
    let list = cache.get("/mona/LinkedList", "json").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.header("content-version"), "1");
    assert_eq!(
        list.header("content-type"),
        "application/json; charset=utf-8"
    );
    assert_eq!(
        list.text(),
        format!(
            r#"{{"releases":{{"1.1.1":{{"url":"{base}/mona/LinkedList/1.1.1"}},"1.1.0":{{"url":"{base}/mona/LinkedList/1.1.0","problem":{{"status":410,"title":"Gone","detail":"this release was removed from the registry"}}}}}}}}"#
        )
    );
    assert_eq!(
        list.header("link"),
        format!(
            "<https://example.org/mona/LinkedList>; rel=\"canonical\", <{base}/mona/LinkedList/1.1.1>; rel=\"latest-version\", <{base}/mona/LinkedList?page=2>; rel=\"next\""
        )
    );
    // SwiftPM follows the next page where the link points: the cache.
    let page = cache.get("/mona/LinkedList?page=2", "json").await;
    assert_eq!(page.status, 200);
    assert_eq!(page.text(), r#"{"releases":{"1.0.0":{}}}"#);
    assert_eq!(
        page.header("link"),
        format!("<{base}/mona/LinkedList>; rel=\"first\"")
    );
    cache.committed_document("/mona/linkedlist").await;
    cache.committed_document("/mona/linkedlist?page=2").await;

    // Warm, in any case: nothing more upstream. Upstream had the cache's credentials only.
    let again = cache.get("/MONA/linkedlist.json", "json").await;
    assert_eq!(again.body, list.body);
    assert_eq!(again.header("link"), list.header("link"));
    assert_eq!(again.header("content-version"), "1");
    let asked = cache.upstream("/mona/LinkedList");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].headers["authorization"], "Bearer upstream-token");
    assert_eq!(
        asked[0].headers["accept"],
        "application/vnd.swift.registry.v1+json"
    );
    assert_eq!(cache.registry.total(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn metadata_and_manifests_come_as_the_registry_wrote_them_with_links_moved() {
    let cache = Cache::start().await;
    let base = "http://swift.test/swift";
    let release = cache.get("/mona/LinkedList/1.1.1", "json").await;
    assert_eq!(release.status, 200);
    assert_eq!(release.text(), metadata("1.1.1", &hex(ZIP)));
    assert_eq!(release.header("content-version"), "1");
    assert_eq!(
        release.header("link"),
        format!(
            "<{base}/mona/LinkedList/1.1.1>; rel=\"latest-version\", <{base}/mona/LinkedList/1.0.0>; rel=\"predecessor-version\""
        )
    );

    let manifest = cache
        .get("/mona/LinkedList/1.1.1/Package.swift", "swift")
        .await;
    assert_eq!(manifest.status, 200);
    assert_eq!(manifest.text(), MANIFEST);
    assert_eq!(manifest.header("content-type"), "text/x-swift");
    assert_eq!(manifest.header("content-version"), "1");
    assert_eq!(
        manifest.header("content-disposition"),
        "attachment; filename=\"Package.swift\""
    );
    assert_eq!(
        manifest.header("link"),
        format!(
            "<{base}/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8>; rel=\"alternate\"; filename=\"Package@swift-5.8.swift\"; swift-tools-version=\"5.8\""
        )
    );
    assert_eq!(
        manifest.header("cache-control"),
        "public, max-age=31536000, immutable"
    );
    let variant = cache
        .get(
            "/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8",
            "swift",
        )
        .await;
    assert_eq!((variant.status, variant.text()), (200, MANIFEST_58));
    // A version the release has no manifest for: the registry's 303 to the unqualified one,
    // followed.
    let other = cache
        .get(
            "/mona/LinkedList/1.1.1/Package.swift?swift-version=6.0",
            "swift",
        )
        .await;
    assert_eq!((other.status, other.text()), (200, MANIFEST));
    cache.fetcher.idle().await;
    let before = cache.registry.total();
    for (path, accept) in [
        ("/mona/LinkedList/1.1.1", "json"),
        ("/mona/linkedlist/1.1.1/Package.swift", "swift"),
        (
            "/Mona/LinkedList/1.1.1/Package.swift?swift-version=5.8",
            "swift",
        ),
        (
            "/mona/LinkedList/1.1.1/Package.swift?swift-version=6.0",
            "swift",
        ),
    ] {
        assert_eq!(cache.get(path, accept).await.status, 200, "{path}");
    }
    assert_eq!(cache.registry.total(), before, "warm: nothing upstream");
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_is_verified_and_fetched_once_for_sixteen_clients() {
    let cache = Cache::start().await;
    // Nothing cached yet: the metadata is fetched through the cache beside the archive.
    let replies = parallel(&cache, "/mona/LinkedList/1.1.1.zip", 16).await;
    for reply in &replies {
        assert_eq!((reply.status, reply.body.as_slice()), (200, ZIP));
        assert!(!reply.aborted);
    }
    assert_eq!(cache.upstream("/mona/LinkedList/1.1.1.zip").len(), 1);
    assert_eq!(cache.upstream("/mona/LinkedList/1.1.1").len(), 1);
    cache.committed("/mona/linkedlist/1.1.1.zip").await;
    cache.committed_document("/mona/linkedlist/1.1.1").await;
    let warm = cache.get("/mona/LinkedList/1.1.1.zip", "zip").await;
    assert_eq!(warm.body, ZIP);
    assert_eq!(warm.header("content-type"), "application/zip");
    assert_eq!(warm.header("x-swift-package-signature-format"), "cms-1.0.0");
    assert_eq!(warm.header("x-swift-package-signature"), SIGNATURE);
    assert_eq!(
        warm.header("digest"),
        format!("sha-256={}", STANDARD.encode(Sha256::digest(ZIP)))
    );
    assert_eq!(cache.upstream("/mona/LinkedList/1.1.1.zip").len(), 1);
    // SwiftPM's next resolve reads the same metadata: cached.
    let release = cache.get("/mona/LinkedList/1.1.1", "json").await;
    assert_eq!(release.status, 200);
    assert_eq!(cache.upstream("/mona/LinkedList/1.1.1").len(), 1);

    // An archive the registry redirects to its storage.
    let stored = cache.get("/mona/LinkedList/1.0.0.zip", "zip").await;
    assert_eq!((stored.status, stored.body.as_slice()), (200, ZIP_OLD));
    assert!(!stored.aborted);
    cache.stop().await;
}

#[tokio::test]
async fn an_archive_that_is_not_the_one_named_is_never_stored() {
    let cache = Cache::start().await;
    for path in ["/mona/LinkedList/6.6.6.zip", "/mona/LinkedList/7.7.7.zip"] {
        let reply = cache.get(path, "zip").await;
        assert!(
            reply.aborted || reply.status >= 500,
            "{path}: {} {:?}",
            reply.status,
            reply.text()
        );
        cache.fetcher.idle().await;
        let key = path.to_ascii_lowercase();
        assert!(cache.entry(&key).await.is_none(), "{path} was stored");
    }
    cache.stop().await;
}

#[tokio::test]
async fn lookups_availability_and_errors_answer_as_a_registry_does() {
    let cache = Cache::start().await;
    let lookup = cache
        .get(
            "/identifiers?url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList",
            "json",
        )
        .await;
    assert_eq!(lookup.status, 200);
    assert_eq!(lookup.text(), r#"{"identifiers":["mona.LinkedList"]}"#);
    assert_eq!(lookup.header("content-version"), "1");

    let available = cache.get("/availability", "json").await;
    assert_eq!(available.status, 200);
    assert_eq!(available.header("content-version"), "1");

    // Not found upstream: the registry's own answer, which SwiftPM reads by its status.
    let missing = cache.get("/mona/NoSuchPackage", "json").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.header("content-type"), "application/problem+json");
    assert_eq!(missing.text(), r#"{"detail":"not found"}"#);
    // Remembered: asked upstream once.
    assert_eq!(cache.get("/mona/NoSuchPackage", "json").await.status, 404);
    assert_eq!(cache.upstream("/mona/NoSuchPackage").len(), 1);

    // A probe the registry rejects with 400: its own answer, never a 502, and not remembered.
    for asked in 1..=2 {
        let probe = cache.get("/api/registry/LinkedList", "json").await;
        assert_eq!(probe.status, 400, "{probe:?}");
        assert_eq!(probe.header("content-type"), "application/problem+json");
        assert_eq!(probe.header("content-version"), "1");
        assert_eq!(
            probe.text(),
            r#"{"detail":"LinkedList is not a valid version"}"#
        );
        assert_eq!(cache.upstream("/api/registry/LinkedList").len(), asked);
    }

    let before = cache.registry.total();
    let publish = cache.send("PUT", "/mona/LinkedList/1.2.0", "json").await;
    assert_eq!(publish.status, 405);
    assert_eq!(publish.header("content-version"), "1");
    // The cache's own errors: problem details in version 1, as a registry answers them.
    let lookup = cache.get("/identifiers", "json").await;
    assert_eq!(lookup.status, 400);
    assert_eq!(lookup.header("content-type"), "application/problem+json");
    assert_eq!(lookup.header("content-version"), "1");
    let detail: serde_json::Value = serde_json::from_slice(&lookup.body).unwrap();
    assert_eq!(detail["status"], 400);
    assert!(
        detail["detail"].as_str().unwrap().contains("url"),
        "{detail}"
    );
    let v2 = send(
        cache.address,
        "GET",
        "/swift/mona/LinkedList",
        &[("accept", "application/vnd.swift.registry.v2+json")],
    )
    .await;
    assert_eq!(v2.status, 400);
    assert_eq!(v2.header("content-type"), "application/problem+json");
    let odd = cache.get("/mona/Linked.List", "json").await;
    assert_eq!(odd.status, 404);
    assert_eq!(
        cache.registry.total(),
        before,
        "none of these asked upstream"
    );
    cache.stop().await;
}

/// `swift package-registry login` against a cache with client authentication: its auth scheme
/// checks the credentials (Basic or Bearer), wrong or missing ones get 401, and the cache answers
/// a login with good ones itself, at `/login` and at its root (where `SwiftPM` posts for a URL
/// with a path); the registry is served only to a client that sends them, and they never go
/// upstream.
#[tokio::test]
async fn a_login_is_checked_by_the_auth_scheme_and_answered_by_the_cache() {
    let cache = Cache::start().await;
    let json = "application/vnd.swift.registry.v1+json";
    let basic = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
    let bearer = format!("Bearer {TOKEN}");
    let before = cache.registry.total();
    for credential in [basic.as_str(), bearer.as_str()] {
        for target in ["/swift-auth/login", "/swift-auth"] {
            let headers = [("authorization", credential), ("accept", json)];
            let login = send(cache.address, "POST", target, &headers).await;
            assert_eq!(login.status, 200, "{target} {credential}");
            assert_eq!(login.header("content-version"), "1");
        }
    }
    for credential in [
        Some("Bearer not-the-token-at-all"),
        Some("Basic Y2k6d3Jvbmc="),
        None,
    ] {
        let headers: Vec<_> = credential
            .map(|c| ("authorization", c))
            .into_iter()
            .collect();
        let login = send(cache.address, "POST", "/swift-auth/login", &headers).await;
        assert_eq!(login.status, 401, "{credential:?}");
    }
    // A cache without auth schemes admits everyone: a login there succeeds too.
    assert_eq!(cache.send("POST", "/login", "json").await.status, 200);
    assert_eq!(
        cache.registry.total(),
        before,
        "a login never asks upstream"
    );

    let anonymous = send(
        cache.address,
        "GET",
        "/swift-auth/mona/LinkedList",
        &[("accept", json)],
    )
    .await;
    assert_eq!(anonymous.status, 401);
    let listed = send(
        cache.address,
        "GET",
        "/swift-auth/mona/LinkedList",
        &[("authorization", bearer.as_str()), ("accept", json)],
    )
    .await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.header("content-version"), "1");
    let asked = cache.upstream("/mona/LinkedList");
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].headers.get("authorization").is_none(),
        "the client's credentials went upstream"
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/swift.toml"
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
        r#"upstream = "https://tuist.dev/api/registry/swift""#,
        r#"list_ttl = "10m""#,
        r#"release_ttl = "1h""#,
        r#"negative_ttl = "1m""#,
        r#"upstream = "https://swift.internal.example.org""#,
        r#"list_ttl = "1m""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
