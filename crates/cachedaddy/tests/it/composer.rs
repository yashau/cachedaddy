//! The `composer` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake Composer repository, its API
//! and a fake codeload on 127.0.0.1 inside the test. No other network. Archives are asked for as
//! Composer asks its preferred dist mirror: `/dists/<package>/<version>/<reference>.<type>`, and
//! as a lock written through a mirror without the version asks: `/dists/<package>/<reference>.
//! <type>`.
#![cfg(all(feature = "proto-composer", feature = "blob-fs", feature = "meta-redb"))]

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

use crate::common;

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

/// The commit of acme/lib 1.0.0, its GitHub archive's name.
const SHA: &str = "1f5f55bb4a9a230ff6d8a4ceccea31d10b0142ac";
const ZIP: &[u8] = b"acme/lib 1.0.0, a zip from codeload in real life";
/// acme/lib 1.1.0's archive, on another host, and the SHA-1 the metadata gives for it.
const OTHER: &[u8] = b"acme/lib 1.1.0, a zip on another host in real life";
const OTHER_SHA1: &str = "724c3fd560573d798c840aea41ed6921c947b699";
/// The dist references of acme/lib 1.1.0 and 1.2.0.
const REF_1_1: &str = "1111111111111111111111111111111111111111";
const REF_1_2: &str = "2222222222222222222222222222222222222222";
const LAST_MODIFIED: &str = "Mon, 16 Nov 2026 10:45:39 GMT";
/// The commit of acme/lib's branch `feature/x`, in its `~dev.json`, and its archive.
const REF_DEV: &str = "3333333333333333333333333333333333333333";
const DEV_ZIP: &[u8] = b"acme/lib dev-feature/x, a zip from codeload in real life";
/// `%version%` for `dev-feature/x`: its MD5, as it holds a `/`.
const DEV_VERSION: &str = "c59df8ffc3722ccf3e45eda9c4e4bf20";

/// The branches of `package` (acme/lib's `~dev.json`), one: `feature/x`, archived on GitHub.
fn dev_metadata(package: &str) -> String {
    format!(
        r#"{{"minified":"composer/2.0","packages":{{"{package}":[{{"name":"{package}","version":"dev-feature/x","version_normalized":"dev-feature/x","dist":{{"url":"https://api.github.com/repos/Acme/lib/zipball/{REF_DEV}","type":"zip","shasum":"","reference":"{REF_DEV}"}}}}]}},"security-advisories":[]}}"#
    )
}

/// acme/lib's metadata, minified as Packagist serves it, with three archives: on GitHub (released
/// long ago), on another host with its `shasum`, and on that host with a `shasum` it does not
/// match (both released in the far future). Long enough to be stored coded too.
fn metadata(host: &str) -> String {
    let filler = (0..40).fold(String::new(), |mut filler, n| {
        use std::fmt::Write as _;
        let _ = write!(
            filler,
            r#",{{"version":"0.{n}.0","version_normalized":"0.{n}.0.0","dist":{{"url":"https://example.net/acme-lib-0.{n}.zip","type":"zip","shasum":"","reference":"{n:040x}"}}}}"#
        );
        filler
    });
    format!(
        r#"{{"minified":"composer/2.0","packages":{{"acme/lib":[{{"name":"acme/lib","version":"1.0.0","version_normalized":"1.0.0.0","time":"2020-01-01T00:00:00+00:00","source":{{"url":"https://github.com/Acme/lib.git","type":"git","reference":"{SHA}"}},"dist":{{"url":"https://api.github.com/repos/Acme/lib/zipball/{SHA}","type":"zip","shasum":"","reference":"{SHA}"}}}},{{"version":"1.1.0","version_normalized":"1.1.0.0","time":"2099-01-01T00:00:00+00:00","dist":{{"url":"http://{host}/files/acme-lib-1.1.0.zip","type":"zip","shasum":"{OTHER_SHA1}","reference":"{REF_1_1}"}}}},{{"version":"1.2.0","version_normalized":"1.2.0.0","dist":{{"url":"http://{host}/files/bad.zip","type":"zip","shasum":"{OTHER_SHA1}","reference":"{REF_1_2}"}}}}{filler}]}},"security-advisories":[]}}"#
    )
}

/// The repository's `packages.json`, its URLs absolute as Packagist's are.
fn root(host: &str) -> String {
    format!(
        r#"{{"packages":[],"notify-batch":"http://{host}/web/downloads/","providers-url":"/p/%package%$%hash%.json","metadata-url":"http://{host}/repo/p2/%package%.json","metadata-changes-url":"http://{host}/web/metadata/changes.json","search":"http://{host}/web/search.json?q=%query%&type=%type%","security-advisories":{{"metadata":true,"api-url":"http://{host}/web/api/security-advisories/"}},"providers":[],"filter":{{"metadata":true,"lists":{{"malware":{{"enabled":true}}}},"summary-url":"http://{host}/repo/lists/all/summary.json"}}}}"#
    )
}

// ---------------------------------------------------------------------------------------------
// The fake repository: metadata under /repo, the API under /web, codeload under /cl, other
// archives under /files.

async fn answer(
    state: Arc<FakeRepository>,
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
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let json = ("content-type", "application/json");
    match target.as_str() {
        "/repo/packages.json" => reply(200, &[json, ("last-modified", LAST_MODIFIED)], root(&host)),
        "/repo/p2/acme/lib.json" => {
            if headers
                .get("if-modified-since")
                .is_some_and(|v| v == LAST_MODIFIED)
            {
                reply(304, &[("last-modified", LAST_MODIFIED)], "")
            } else {
                reply(
                    200,
                    &[
                        json,
                        ("last-modified", LAST_MODIFIED),
                        ("cache-control", "public, max-age=900"),
                    ],
                    metadata(&host),
                )
            }
        }
        "/repo/p2/acme/lib~dev.json" => reply(200, &[json], dev_metadata("acme/lib")),
        "/repo/p2/acme/only~dev.json" => reply(200, &[json], dev_metadata("acme/only")),
        "/repo/lists/all/summary.json" => reply(
            200,
            &[json, ("last-modified", LAST_MODIFIED)],
            r#"{"filter":{"malware":{"evil/pkg":"*"}}}"#,
        ),
        _ if target == format!("/cl/Acme/lib/legacy.zip/{SHA}") => {
            // Slow enough that parallel clients all arrive while it is in flight.
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &[("content-type", "application/zip")], ZIP)
        }
        _ if target == format!("/cl/Acme/lib/legacy.zip/{REF_DEV}") => {
            reply(200, &[("content-type", "application/zip")], DEV_ZIP)
        }
        "/files/acme-lib-1.1.0.zip" => reply(200, &[("content-type", "application/zip")], OTHER),
        "/files/bad.zip" => reply(200, &[], "not the archive the metadata names"),
        "/web/search.json?q=lib&type=" => reply(
            200,
            &[json],
            r#"{"results":[{"name":"acme/lib"}],"total":1}"#,
        ),
        "/web/downloads/" if request.method() == http::Method::POST => {
            reply(201, &[json], r#"{"status":"success"}"#)
        }
        _ => reply(404, &[], "Not Found"),
    }
}

#[derive(Debug, Clone)]
struct Seen {
    target: String,
    headers: HeaderMap,
}

#[derive(Debug, Default)]
struct FakeRepository {
    seen: Mutex<Vec<Seen>>,
}

impl FakeRepository {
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

async fn start_repository() -> (SocketAddr, Arc<FakeRepository>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRepository::default());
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
    upstream: Arc<FakeRepository>,
    upstream_address: SocketAddr,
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
        Self::start_with(ttl, "").await
    }

    /// A cache whose TTLs are `ttl`, with `extra` lines in its table.
    async fn start_with(ttl: Duration, extra: &str) -> Self {
        let (repository_address, upstream) = start_repository().await;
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
            name = "composer"
            type = "composer"
            hosts = ["composer.test", "packagist.test"]
            upstream = "http://{repository_address}/repo"
            api = "http://{repository_address}/web"
            codeload = "http://{repository_address}/cl"
            dist_hosts = ["{repository_address}"]
            metadata_ttl = "{ttl}ms"
            fetch = {{ headers = {{ authorization = "upstream-token" }} }}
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
            upstream,
            upstream_address: repository_address,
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
        body: &'static str,
    ) -> Reply {
        send(self.address, method, host, target, headers, body).await
    }

    /// A GET as Composer sends it, with a token of the client's own, which must never go
    /// upstream.
    async fn get(&self, host: &str, target: &str, extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![
            ("authorization", "Bearer client-token"),
            ("user-agent", "Composer/2.11.3 (Linux; PHP 8.3)"),
        ];
        headers.extend_from_slice(extra);
        self.send("GET", host, target, &headers, "").await
    }

    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("composer").unwrap(),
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

    /// Whether no entry is stored under `key` once every fetch has finished
    /// ([`common::settled_keys`]).
    async fn absent(&self, key: &str) -> bool {
        !common::settled_keys(&self.fetcher, self.instances.metadata.as_ref(), "composer")
            .await
            .iter()
            .any(|held| held == key)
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
    body: &'static str,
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
    // The head always arrives, also before a body that fails verification.
    let response = sender
        .send_request(
            request
                .body(Full::new(Bytes::from_static(body.as_bytes())))
                .unwrap(),
        )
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
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&self.body)))
    }
}

// ---------------------------------------------------------------------------------------------

impl Cache {
    /// The fake upstream's `host:port`, as the dist paths name it.
    fn upstream_host(&self) -> String {
        self.upstream_address.to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn packages_json_names_the_cache_for_each_alias() {
    let cache = Cache::start().await;
    let reply = cache.get("composer.test", "/packages.json", &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-type"), "application/json");
    assert_eq!(reply.header("last-modified"), LAST_MODIFIED);
    let root = reply.json();
    assert_eq!(
        root["metadata-url"],
        "http://composer.test/p2/%package%.json"
    );
    assert_eq!(root["notify-batch"], "http://composer.test/downloads/");
    assert_eq!(
        root["search"],
        "http://composer.test/search.json?q=%query%&type=%type%"
    );
    assert_eq!(
        root["security-advisories"]["api-url"],
        "http://composer.test/api/security-advisories/"
    );
    assert_eq!(
        root["filter"]["summary-url"],
        "http://composer.test/lists/all/summary.json"
    );
    assert_eq!(
        root["mirrors"],
        serde_json::json!([{
            "dist-url": "http://composer.test/dists/%package%/%version%/%reference%.%type%",
            "preferred": true,
        }])
    );
    assert!(root.get("providers-url").is_none());
    assert!(root.get("metadata-changes-url").is_none());
    let text = root.to_string();
    assert!(!text.contains("127.0.0.1"), "{text}");
    let old = cache
        .get("packagist.test", "/packages.json", &[])
        .await
        .json();
    assert_eq!(
        old["metadata-url"],
        "http://packagist.test/p2/%package%.json"
    );
    assert_eq!(
        old["mirrors"][0]["dist-url"],
        "http://packagist.test/dists/%package%/%version%/%reference%.%type%"
    );
    let summary = cache
        .get("composer.test", "/lists/all/summary.json", &[])
        .await;
    assert_eq!(summary.json()["filter"]["malware"]["evil/pkg"], "*");
    for seen in cache.upstream.requests("/repo/packages.json") {
        assert_eq!(seen.headers["authorization"], "upstream-token");
    }
    cache.stop().await;
}

#[tokio::test]
async fn metadata_is_served_as_upstream_sent_it_and_answered_304_on_if_modified_since() {
    let cache = Cache::start().await;
    let reply = cache.get("composer.test", "/p2/acme/lib.json", &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("last-modified"), LAST_MODIFIED);
    // Byte for byte: every dist URL stays upstream's.
    assert_eq!(reply.body, metadata(&cache.upstream_host()).into_bytes());
    cache.committed("/p2/acme/lib.json").await;
    // One entry for every alias.
    let alias = cache.get("packagist.test", "/p2/acme/lib.json", &[]).await;
    assert_eq!(alias.body, reply.body);
    // Composer revalidates what it holds with If-Modified-Since: the cache answers it itself.
    let again = cache
        .get(
            "composer.test",
            "/p2/acme/lib.json",
            &[("if-modified-since", LAST_MODIFIED)],
        )
        .await;
    assert_eq!(again.status, 304);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    // Coded for a client that accepts it, once the coding is derived: after the commit of a
    // document stored as upstream sent it.
    cache.committed("/p2/acme/lib.json#coding=gzip").await;
    let coded = cache
        .get(
            "composer.test",
            "/p2/acme/lib.json",
            &[("accept-encoding", "gzip")],
        )
        .await;
    assert_eq!(coded.status, 200);
    assert_eq!(coded.header("content-encoding"), "gzip");
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    // A package the repository does not have is 404, remembered.
    for _ in 0..3 {
        let missing = cache.get("composer.test", "/p2/acme/none.json", &[]).await;
        assert_eq!(missing.status, 404);
    }
    assert_eq!(cache.upstream.requests("/repo/p2/acme/none.json").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn metadata_past_its_ttl_is_revalidated_with_its_last_modified() {
    let cache = Cache::start_with_ttl(TTL).await;
    let reply = cache.get("composer.test", "/p2/acme/lib.json", &[]).await;
    assert_eq!(reply.status, 200);
    cache.committed("/p2/acme/lib.json").await;
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let stale = cache.get("composer.test", "/p2/acme/lib.json", &[]).await;
    assert_eq!(stale.status, 200);
    let seen = cache.upstream.requests("/repo/p2/acme/lib.json");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers["if-modified-since"], LAST_MODIFIED);
    cache.stop().await;
}

async fn parallel(cache: &Cache, path: &str, n: usize) -> Vec<Reply> {
    let mut clients = Vec::new();
    for _ in 0..n {
        let address = cache.address;
        let path = path.to_owned();
        clients.push(tokio::spawn(async move {
            send(address, "GET", "composer.test", &path, &[], "").await
        }));
    }
    let mut replies = Vec::new();
    for client in clients {
        replies.push(client.await.unwrap());
    }
    replies
}

#[tokio::test]
async fn a_mirror_request_for_a_github_archive_comes_from_codeload_once_and_is_kept() {
    let cache = Cache::start().await;
    // Cold: the metadata and the archive are each fetched once for sixteen clients.
    let path = format!("/dists/acme/lib/1.0.0.0/{SHA}.zip");
    for reply in parallel(&cache, &path, 16).await {
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, ZIP);
        assert_eq!(reply.header("content-encoding"), "");
    }
    let upstream = format!("/cl/Acme/lib/legacy.zip/{SHA}");
    assert_eq!(cache.upstream.requests(&upstream).len(), 1);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    cache
        .committed(&format!("/dists/github/acme/lib/{SHA}"))
        .await;
    // Through another alias, with another version naming the same reference: the same archive.
    let again = cache
        .get(
            "packagist.test",
            &format!("/dists/acme/lib/1.0.0.0/{SHA}.zip"),
            &[("accept-encoding", "gzip")],
        )
        .await;
    assert_eq!(again.status, 200);
    assert_eq!(again.body, ZIP);
    assert_eq!(again.header("content-encoding"), "");
    assert!(again.header("cache-control").contains("immutable"));
    assert_eq!(cache.upstream.requests(&upstream).len(), 1);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    for seen in cache.upstream.requests(&upstream) {
        assert_eq!(seen.headers["authorization"], "upstream-token");
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_mirror_request_for_an_archive_on_another_host_is_verified_by_its_shasum() {
    let cache = Cache::start().await;
    let host = cache.upstream_host();
    let good = format!("/dists/acme/lib/1.1.0.0/{REF_1_1}.zip");
    let reply = cache.get("composer.test", &good, &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, OTHER);
    cache
        .committed(&format!(
            "/dists/url/{OTHER_SHA1}/http/{host}/files/acme-lib-1.1.0.zip"
        ))
        .await;
    let bad = format!("/dists/acme/lib/1.2.0.0/{REF_1_2}.zip");
    let reply = cache.get("composer.test", &bad, &[]).await;
    assert_eq!(
        (reply.status, reply.aborted),
        (200, true),
        "a mismatch is an aborted body: {reply:?}"
    );
    assert!(
        cache
            .absent(&format!(
                "/dists/url/{OTHER_SHA1}/http/{host}/files/bad.zip"
            ))
            .await
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_mirror_request_the_cache_does_not_serve_is_404_and_asks_no_archive_host() {
    let cache = Cache::start().await;
    let before = cache.upstream.total();
    // On a host not allowed: Composer goes on to the dist URL itself.
    let reference = format!("{:040x}", 0);
    let other = cache
        .get(
            "composer.test",
            &format!("/dists/acme/lib/0.0.0.0/{reference}.zip"),
            &[],
        )
        .await;
    assert_eq!(other.status, 404);
    // A reference the fresh metadata does not have: 404, the metadata not asked again.
    let unknown = format!("/dists/acme/lib/9.0.0.0/{}.zip", "f".repeat(40));
    assert_eq!(cache.get("composer.test", &unknown, &[]).await.status, 404);
    // Another type than the version's.
    let tar = format!("/dists/acme/lib/1.0.0.0/{SHA}.tar");
    assert_eq!(cache.get("composer.test", &tar, &[]).await.status, 404);
    assert_eq!(cache.upstream.total(), before + 1, "only the metadata");
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    // A dev version is looked up in `~dev.json`, which does not have it.
    let dev = format!("/dists/acme/lib/dev-main/{SHA}.zip");
    assert_eq!(cache.get("composer.test", &dev, &[]).await.status, 404);
    assert_eq!(
        cache.upstream.requests("/repo/p2/acme/lib~dev.json").len(),
        1
    );
    // A package the repository does not have.
    let none = format!("/dists/acme/none/1.0.0.0/{SHA}.zip");
    assert_eq!(cache.get("composer.test", &none, &[]).await.status, 404);
    assert_eq!(cache.upstream.requests("/acme-lib-0.0.zip").len(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn a_dist_request_without_a_version_is_the_mirror_requests_entry() {
    let cache = Cache::start().await;
    // Cold: the metadata and the archive are each fetched once for sixteen clients.
    let path = format!("/dists/acme/lib/{SHA}.zip");
    for reply in parallel(&cache, &path, 16).await {
        assert_eq!((reply.status, reply.body.as_slice()), (200, ZIP));
    }
    let upstream = format!("/cl/Acme/lib/legacy.zip/{SHA}");
    assert_eq!(cache.upstream.requests(&upstream).len(), 1);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    cache
        .committed(&format!("/dists/github/acme/lib/{SHA}"))
        .await;
    // The mirror request for its version is the same entry, and so is a HEAD.
    let versioned = format!("/dists/acme/lib/1.0.0.0/{SHA}.zip");
    let reply = cache.get("packagist.test", &versioned, &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, ZIP));
    let head = send(cache.address, "HEAD", "composer.test", &path, &[], "").await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), ZIP.len().to_string());
    assert_eq!(cache.upstream.requests(&upstream).len(), 1);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    // Verified by the metadata's `shasum` as the mirror request is.
    let host = cache.upstream_host();
    let good = format!("/dists/acme/lib/{REF_1_1}.zip");
    let reply = cache.get("composer.test", &good, &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, OTHER));
    let bad = format!("/dists/acme/lib/{REF_1_2}.zip");
    let reply = cache.get("composer.test", &bad, &[]).await;
    assert_eq!((reply.status, reply.aborted), (200, true), "{reply:?}");
    assert!(
        cache
            .absent(&format!(
                "/dists/url/{OTHER_SHA1}/http/{host}/files/bad.zip"
            ))
            .await
    );
    // A reference neither file has, or of another type: 404, each file asked for once.
    let unknown = format!("/dists/acme/lib/{}.zip", "f".repeat(40));
    assert_eq!(cache.get("composer.test", &unknown, &[]).await.status, 404);
    let tar = format!("/dists/acme/lib/{SHA}.tar");
    assert_eq!(cache.get("composer.test", &tar, &[]).await.status, 404);
    let none = format!("/dists/acme/none/{SHA}.zip");
    assert_eq!(cache.get("composer.test", &none, &[]).await.status, 404);
    assert_eq!(cache.upstream.requests("/repo/p2/acme/lib.json").len(), 1);
    assert_eq!(
        cache.upstream.requests("/repo/p2/acme/lib~dev.json").len(),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_dist_request_without_a_version_looks_in_the_branches_next() {
    let cache = Cache::start().await;
    // Not a tagged release of acme/lib: found in its `~dev.json`.
    let path = format!("/dists/acme/lib/{REF_DEV}.zip");
    let reply = cache.get("composer.test", &path, &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, DEV_ZIP));
    // The mirror request names the branch hashed, as Composer fills `%version%`: the same entry.
    let versioned = format!("/dists/acme/lib/{DEV_VERSION}/{REF_DEV}.zip");
    let reply = cache.get("composer.test", &versioned, &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, DEV_ZIP));
    // A package with branches alone: its `.json` is not found, its `~dev.json` names it.
    let only = format!("/dists/acme/only/{REF_DEV}.zip");
    let reply = cache.get("composer.test", &only, &[]).await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, DEV_ZIP));
    assert_eq!(cache.upstream.requests("/repo/p2/acme/only.json").len(), 1);
    let codeload = format!("/cl/Acme/lib/legacy.zip/{REF_DEV}");
    assert_eq!(cache.upstream.requests(&codeload).len(), 1);
    assert_eq!(
        cache.upstream.requests("/repo/p2/acme/lib~dev.json").len(),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_dist_request_without_a_version_is_judged_by_min_age_and_deny_as_its_version() {
    let cache = Cache::start_with(
        HOUR,
        r#"min_age = { age = "3d" }
            deny = ["acme/lib@1.2.0.0"]"#,
    )
    .await;
    // Released long ago: served.
    let old = cache
        .get("composer.test", &format!("/dists/acme/lib/{SHA}.zip"), &[])
        .await;
    assert_eq!((old.status, old.body.as_slice()), (200, ZIP));
    // Too new, refused as the mirror request for its version is, which the path does not say.
    for path in [
        format!("/dists/acme/lib/{REF_1_1}.zip"),
        format!("/dists/acme/lib/1.1.0.0/{REF_1_1}.zip"),
    ] {
        let held = cache.get("composer.test", &path, &[]).await;
        assert_eq!(held.status, 404, "{path}: {held:?}");
        let text = String::from_utf8_lossy(&held.body);
        assert!(text.contains("min_age"), "{path}: {text}");
    }
    // Denied.
    let denied = cache
        .get(
            "composer.test",
            &format!("/dists/acme/lib/{REF_1_2}.zip"),
            &[],
        )
        .await;
    assert_eq!(denied.status, 403, "{denied:?}");
    assert_eq!(
        cache.upstream.requests("/files/acme-lib-1.1.0.zip").len(),
        0
    );
    assert_eq!(cache.upstream.requests("/files/bad.zip").len(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn online_endpoints_are_forwarded_and_writes_refused() {
    let cache = Cache::start().await;
    let search = cache
        .get("composer.test", "/search.json?q=lib&type=", &[])
        .await;
    assert_eq!(search.status, 200);
    assert_eq!(search.json()["total"], 1);
    let notify = cache
        .send(
            "POST",
            "composer.test",
            "/downloads/",
            &[("content-type", "application/json")],
            r#"{"downloads":[{"name":"acme/lib","version":"1.0.0.0"}]}"#,
        )
        .await;
    assert_eq!(notify.status, 201);
    let seen = cache.upstream.requests("/web/downloads/");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].headers["content-type"], "application/json");
    let before = cache.upstream.total();
    for (method, target, status) in [
        ("POST", "/packages.json", 405),
        ("PUT", "/p2/acme/lib.json", 405),
        ("GET", "/downloads/", 405),
        ("GET", "/p/acme/lib$abc.json", 404),
        ("GET", "/packages/acme/lib.json", 404),
        ("GET", "/api/create-package", 404),
        ("POST", "/api/create-package", 404),
    ] {
        let reply = cache
            .send(
                method,
                "composer.test",
                target,
                &[("authorization", "Bearer client-token")],
                "",
            )
            .await;
        assert_eq!(reply.status, status, "{method} {target}");
    }
    assert_eq!(cache.upstream.total(), before, "upstream was asked");
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/composer.toml"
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
        r#"upstream = "https://repo.packagist.org""#,
        r#"api = "https://packagist.org""#,
        r#"metadata_ttl = "10m""#,
        r#"negative_ttl = "1m""#,
        r#"online = "pass-through""#,
        r"dist_hosts = []",
        r#"codeload = "https://codeload.github.com""#,
        r#"dist_hosts = ["gitlab.com"]"#,
        r#"online = "refuse""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
