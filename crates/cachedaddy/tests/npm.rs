//! The `npm` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake registry on 127.0.0.1 inside the test. No other
//! network.
#![cfg(all(feature = "proto-npm", feature = "blob-fs", feature = "meta-redb"))]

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

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

const CORGI: &str = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

// ---------------------------------------------------------------------------------------------
// The fake registry.

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Debug, Default)]
struct FakeRegistry {
    address: Mutex<Option<SocketAddr>>,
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

/// A packument naming its tarballs on the registry, as registry.npmjs.org does.
fn packument(registry: SocketAddr, name: &str, file: &str, abbreviated: bool) -> String {
    let extra = if abbreviated {
        ""
    } else {
        r#","readme":"full""#
    };
    format!(
        r#"{{"name":"{name}","dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"name":"{name}","version":"1.0.0","dist":{{"integrity":"sha512-AAAA","tarball":"http://{registry}/{name}/-/{file}"}}}}}}{extra}}}"#
    )
}

/// The SRI of `good tarball`, of `scoped tarball` and of `evil tarball`, and the SHA-1 of `good
/// tarball`.
const GOOD_SRI: &str = "sha512-F6vZTjJToh7mRDVQu1YtRfzD6J2winTu/eka2kRJeNM2TiONYxRFe7dz2dxXd4vkL7v0z5aQc2HayEcw7uaT4w==";
const SCOPED_SRI: &str = "sha512-JBYtXUOXdzhAPg8ZwxlQHHRoK+CPbZRAaZgVsCTCrcKOaqb1/gGlqcPgRsDF0Z617SJ5XQ8f1t+z/8bO9bE6JQ==";
const EVIL_SRI: &str = "sha512-9L750v62GyVXujqNGd0keW3zXwaeqJe5IXu4ezdX1NF49AFMP84SZ7z1wxL9wiv4dDlK2dizfZvEtjC49EJvYA==";
const GOOD_SHA1: &str = "acbc68c4b62ac2a1d038dbab38ed6d17192a054b";

/// A packument of one version whose `dist.integrity` is `integrity`.
fn verified(
    registry: SocketAddr,
    name: &str,
    file: &str,
    integrity: &str,
    abbreviated: bool,
) -> http::Response<Full<Bytes>> {
    let content_type = if abbreviated {
        "application/vnd.npm.install-v1+json"
    } else {
        "application/json"
    };
    let body = format!(
        r#"{{"name":"{name}","versions":{{"0.9.0":{{"dist":{{"integrity":"sha512-x","tarball":"t"}}}},"1.0.0":{{"dist":{{"integrity":"{integrity}","shasum":"x","tarball":"http://{registry}/{name}/-/{file}"}}}}}}}}"#
    );
    reply(200, &[("content-type", content_type)], body)
}

async fn answer(
    state: Arc<FakeRegistry>,
    request: http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let method = request.method().to_string();
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = request.headers().clone();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    state.seen.lock().unwrap().push(Seen {
        method,
        target: target.clone(),
        headers: headers.clone(),
        body: body.clone(),
    });
    let registry = state.address.lock().unwrap().unwrap();
    let abbreviated = headers
        .get("accept")
        .is_some_and(|v| v.to_str().unwrap().contains("install-v1"));
    let (etag, content_type) = if abbreviated {
        ("\"c1\"", "application/vnd.npm.install-v1+json")
    } else {
        ("\"f1\"", "application/json")
    };
    let packument_of = |name: &str, file: &str| {
        if headers.get("if-none-match").is_some_and(|v| v == etag) {
            reply(304, &[("etag", etag)], "")
        } else {
            reply(
                200,
                &[("etag", etag), ("content-type", content_type)],
                packument(registry, name, file, abbreviated),
            )
        }
    };
    match target.as_str() {
        "/react" => packument_of("react", "react-1.0.0.tgz"),
        "/@types%2fnode" => packument_of("@types/node", "node-1.0.0.tgz"),
        "/react/-/react-1.0.0.tgz" => reply(
            200,
            &[("content-type", "application/octet-stream")],
            "react tarball",
        ),
        "/@types/node/-/node-1.0.0.tgz" => reply(200, &[], "node tarball"),
        // Packuments whose `dist` names real digests: `good` and `@scope/pkg` their tarballs',
        // `bad`, `evil` and `old` (a SHA-1 alone, as versions from before 2017) another body's.
        "/good" => verified(registry, "good", "good-1.0.0.tgz", GOOD_SRI, abbreviated),
        "/bad" => verified(registry, "bad", "bad-1.0.0.tgz", GOOD_SRI, abbreviated),
        "/evil" => verified(registry, "evil", "evil-1.0.0.tgz", GOOD_SRI, abbreviated),
        "/@scope%2fpkg" => verified(
            registry,
            "@scope/pkg",
            "pkg-1.0.0.tgz",
            SCOPED_SRI,
            abbreviated,
        ),
        "/old" => {
            let body = format!(
                r#"{{"name":"old","versions":{{"1.0.0":{{"dist":{{"shasum":"{GOOD_SHA1}","tarball":"http://{registry}/old/-/old-1.0.0.tgz"}}}}}}}}"#
            );
            reply(200, &[("content-type", "application/json")], body)
        }
        "/good/-/good-1.0.0.tgz" => reply(200, &[], "good tarball"),
        "/bad/-/bad-1.0.0.tgz" => reply(200, &[], "bad tarball"),
        "/@scope/pkg/-/pkg-1.0.0.tgz" => reply(200, &[], "scoped tarball"),
        "/old/-/old-1.0.0.tgz" => reply(200, &[], "old tarball"),
        "/evil/-/evil-1.0.0.tgz" => reply(200, &[], "evil tarball"),
        "/-/npm/v1/security/advisories/bulk" => reply(
            200,
            &[("content-type", "application/json")],
            format!("{{\"got\":{}}}", body.len()),
        ),
        _ => reply(404, &[], "{\"error\":\"Not found\"}"),
    }
}

async fn start_registry() -> (SocketAddr, Arc<FakeRegistry>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRegistry::default());
    *state.address.lock().unwrap() = Some(address);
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
            name = "npm"
            type = "npm"
            hosts = ["npm.test", "npm-old.test"]
            upstream = "http://{registry_address}"
            metadata_ttl = "{ttl}ms"
            fetch = {{ headers = {{ authorization = "Bearer upstream-token" }} }}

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
        body: &'static [u8],
    ) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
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
            .send_request(request.body(Full::new(Bytes::from_static(body))).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = body.collect().await;
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            aborted: body.is_err(),
            body: body.map_or_else(|_| Vec::new(), |body| body.to_bytes().to_vec()),
        }
    }

    /// A GET as npm sends it, with the client's own token, which must never go upstream.
    async fn get(&self, host: &str, target: &str, accept: Option<&str>) -> Reply {
        let mut headers = vec![
            ("authorization", "Bearer client-token"),
            ("npm-command", "install"),
        ];
        if let Some(accept) = accept {
            headers.push(("accept", accept));
        }
        self.send("GET", host, target, &headers, b"").await
    }

    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("npm").unwrap(),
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

    /// Whether an entry is stored under `key`.
    async fn stored(&self, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("npm").unwrap(),
            key: CacheKey::new(key),
        };
        self.instances
            .metadata
            .get_entry(key)
            .await
            .unwrap()
            .is_some()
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
    /// The body ended in an error, not at its end.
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

fn tarball(reply: &Reply) -> String {
    reply.json()["versions"]["1.0.0"]["dist"]["tarball"]
        .as_str()
        .unwrap()
        .to_owned()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn the_two_packument_forms_are_two_entries_each_rewritten_for_the_alias_used() {
    let cache = Cache::start().await;
    let corgi = cache.get("npm.test", "/react", Some(CORGI)).await;
    assert_eq!(corgi.status, 200);
    assert_eq!(
        corgi.header("content-type"),
        "application/vnd.npm.install-v1+json"
    );
    assert_eq!(tarball(&corgi), "http://npm.test/react/-/react-1.0.0.tgz");
    assert_eq!(corgi.json().get("readme"), None);
    assert_eq!(
        corgi.json()["versions"]["1.0.0"]["dist"]["integrity"],
        "sha512-AAAA"
    );

    let full = cache.get("npm.test", "/react", None).await;
    assert_eq!(full.header("content-type"), "application/json");
    assert_eq!(full.json()["readme"], "full");
    assert_eq!(tarball(&full), "http://npm.test/react/-/react-1.0.0.tgz");

    let old = cache.get("npm-old.test", "/react", Some(CORGI)).await;
    assert_eq!(tarball(&old), "http://npm-old.test/react/-/react-1.0.0.tgz");

    cache
        .committed("/react#install-v1#base=http://npm.test")
        .await;
    let again = cache.get("npm.test", "/react", Some(CORGI)).await;
    assert_eq!(again.body, corgi.body);

    let asked = cache.registry.requests("/react");
    let accepts: Vec<_> = asked
        .iter()
        .map(|seen| seen.headers["accept"].to_str().unwrap().to_owned())
        .collect();
    // One fetch per form and alias, none for the hit; the cache's token went, the client's not.
    assert_eq!(accepts, [CORGI, "application/json", CORGI]);
    for seen in &asked {
        assert_eq!(seen.headers["authorization"], "Bearer upstream-token");
        assert!(seen.headers.get("npm-command").is_none());
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_doubled_slash_is_one_entry_with_the_single_slash_path() {
    // A registry URL with a trailing slash makes clients (corepack) ask for `//react`.
    let cache = Cache::start().await;
    let doubled = cache.get("npm.test", "//react", None).await;
    assert_eq!(doubled.status, 200, "{doubled:?}");
    assert_eq!(doubled.json()["readme"], "full");
    cache.committed("/react#base=http://npm.test").await;
    let single = cache.get("npm.test", "/react", None).await;
    assert_eq!(single.status, 200);
    assert_eq!(single.body, doubled.body);
    let scoped = cache.get("npm.test", "//@types%2fnode", None).await;
    assert_eq!(scoped.status, 200, "{scoped:?}");
    let file = cache
        .get("npm.test", "//react//-//react-1.0.0.tgz", None)
        .await;
    assert_eq!(file.status, 200, "{file:?}");
    assert_eq!(file.body, b"react tarball");
    // Upstream saw one fetch of the packument and never a doubled slash.
    assert_eq!(cache.registry.requests("/react").len(), 1);
    assert!(
        cache
            .registry
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|seen| !seen.target.contains("//"))
    );
    cache.stop().await;
}

#[tokio::test]
async fn tarballs_come_through_the_rewritten_url_and_are_kept() {
    let cache = Cache::start_with_ttl(TTL).await;
    let packument = cache.get("npm.test", "/@types%2Fnode", Some(CORGI)).await;
    let url = tarball(&packument);
    assert_eq!(url, "http://npm.test/@types/node/-/node-1.0.0.tgz");
    let path = url.strip_prefix("http://npm.test").unwrap();
    let first = cache.get("npm.test", path, None).await;
    assert_eq!(
        (first.status, first.body.as_slice()),
        (200, &b"node tarball"[..])
    );
    cache.committed("/@types/node/-/node-1.0.0.tgz").await;
    // Well past the metadata TTL: a tarball is immutable, and its other spelling is one entry.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let second = cache
        .get("npm.test", "/@types%2fnode/-/node-1.0.0.tgz", None)
        .await;
    assert_eq!(second.body, b"node tarball");
    assert_eq!(
        cache
            .registry
            .requests("/@types/node/-/node-1.0.0.tgz")
            .len(),
        1
    );
    // The packument went upstream encoded, as npm sends it.
    assert_eq!(cache.registry.requests("/@types%2fnode").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_tarball_no_client_digest_names_is_verified_against_the_cached_packument() {
    let cache = Cache::start().await;
    // No packument cached: the tarball is kept unverified, and no packument is fetched for it.
    let unchecked = cache.get("npm.test", "/bad/-/bad-1.0.0.tgz", None).await;
    assert_eq!(
        (unchecked.status, unchecked.body.as_slice()),
        (200, &b"bad tarball"[..])
    );
    cache.committed("/bad/-/bad-1.0.0.tgz").await;
    assert!(cache.registry.requests("/bad").is_empty());

    // The abbreviated packument cached, as an installer leaves it: its integrity is checked.
    assert_eq!(
        cache.get("npm.test", "/good", Some(CORGI)).await.status,
        200
    );
    let good = cache.get("npm.test", "/good/-/good-1.0.0.tgz", None).await;
    assert_eq!(
        (good.status, good.body.as_slice()),
        (200, &b"good tarball"[..])
    );
    cache.committed("/good/-/good-1.0.0.tgz").await;

    // Scoped, through the full packument; the scope written plainly in the tarball's path.
    assert_eq!(
        cache.get("npm.test", "/@scope%2Fpkg", None).await.status,
        200
    );
    let scoped = cache
        .get("npm.test", "/@scope/pkg/-/pkg-1.0.0.tgz", None)
        .await;
    assert_eq!(scoped.body, b"scoped tarball");
    cache.committed("/@scope/pkg/-/pkg-1.0.0.tgz").await;

    // A tarball that does not match its packument's integrity (or, for a version from before
    // integrity, its shasum) reaches the client as an aborted body and is never kept.
    for (packument, path) in [
        ("/evil", "/evil/-/evil-1.0.0.tgz"),
        ("/old", "/old/-/old-1.0.0.tgz"),
    ] {
        assert_eq!(
            cache.get("npm.test", packument, Some(CORGI)).await.status,
            200
        );
        let wrong = cache.get("npm.test", path, None).await;
        assert!(wrong.aborted, "{path}: an aborted body, not a complete one");
        assert!(!cache.stored(path).await, "{path} was kept");
    }
    // A client that names the tarball's digest itself (pacote) is checked against that alone.
    let named = cache
        .send(
            "GET",
            "npm.test",
            "/evil/-/evil-1.0.0.tgz",
            &[("pacote-integrity", EVIL_SRI)],
            b"",
        )
        .await;
    assert_eq!(
        (named.aborted, named.body.as_slice()),
        (false, &b"evil tarball"[..])
    );
    cache.committed("/evil/-/evil-1.0.0.tgz").await;
    cache.stop().await;
}

#[tokio::test]
async fn a_stale_packument_is_revalidated_with_its_etag() {
    let cache = Cache::start_with_ttl(TTL).await;
    let first = cache.get("npm.test", "/react", Some(CORGI)).await;
    cache
        .committed("/react#install-v1#base=http://npm.test")
        .await;
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let again = cache.get("npm.test", "/react", Some(CORGI)).await;
    assert_eq!((again.status, &again.body), (200, &first.body));
    let asked = cache.registry.requests("/react");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].headers["if-none-match"], "\"c1\"");
    // The 304 made it fresh again: the next request is a hit, not another revalidation
    // (Verdaccio's issue 6115 is the bug where it was not). A single request straight after the
    // 304, well inside the TTL.
    let third = cache.get("npm.test", "/react", Some(CORGI)).await;
    assert_eq!(third.body, first.body);
    assert_eq!(third.header("vary"), "accept");
    assert_eq!(cache.registry.requests("/react").len(), 2);
    cache.stop().await;
}

#[tokio::test]
async fn audit_is_forwarded_and_writes_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for (method, target, status) in [
        ("PUT", "/react", 405),
        ("PUT", "/-/user/org.couchdb.user:someone", 405),
        ("POST", "/-/v1/login", 405),
        ("GET", "/-/whoami", 404),
        ("GET", "/-/npm/v1/tokens", 404),
    ] {
        let reply = cache
            .send(
                method,
                "npm.test",
                target,
                &[("authorization", "Bearer client-token")],
                b"{}",
            )
            .await;
        assert_eq!(reply.status, status, "{method} {target}");
        if status == 405 {
            // npm prints a JSON error's `error` after the status line.
            assert_eq!(reply.header("allow"), "GET, HEAD", "{method} {target}");
            assert_eq!(reply.header("content-type"), "application/json");
            let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
            assert!(
                body["error"].as_str().unwrap().contains("read-only"),
                "{body}"
            );
        }
    }
    assert_eq!(cache.registry.total(), 0, "upstream was asked");

    let audit = cache
        .send(
            "POST",
            "npm.test",
            "/-/npm/v1/security/advisories/bulk",
            &[
                ("content-type", "application/json"),
                ("content-encoding", "gzip"),
                ("authorization", "Bearer client-token"),
            ],
            b"\x1f\x8bgzipped",
        )
        .await;
    assert_eq!((audit.status, audit.json()["got"].as_u64()), (200, Some(9)));
    let asked = cache
        .registry
        .requests("/-/npm/v1/security/advisories/bulk");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].method, "POST");
    assert_eq!(asked[0].body.as_ref(), b"\x1f\x8bgzipped");
    assert_eq!(asked[0].headers["content-encoding"], "gzip");
    assert_eq!(asked[0].headers["content-type"], "application/json");
    assert_eq!(asked[0].headers["authorization"], "Bearer upstream-token");
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/npm.toml");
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
        r#"upstream = "https://registry.npmjs.org""#,
        r#"metadata_ttl = "30m""#,
        r#"negative_ttl = "1m""#,
        r#"online = "pass-through""#,
        r#"upstream = "https://npm.internal.example.org/api/npm/main""#,
        r#"online = "refuse""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
