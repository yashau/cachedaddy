//! The `pypi` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake index on 127.0.0.1 inside the test. No other
//! network.
#![cfg(all(feature = "proto-pypi", feature = "blob-fs", feature = "meta-redb"))]

use std::collections::HashMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{CacheKey, CacheName, EntryKey};
use cachedaddy_core::evict::built_in;
use cachedaddy_core::{
    Evictor, Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

mod legacy;

// ---------------------------------------------------------------------------------------------
// The fake index.

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

const WHEEL: &[u8] = b"a wheel's bytes";
const METADATA: &[u8] = b"Metadata-Version: 2.1\nName: six\nVersion: 1.0\n";
const SDIST: &[u8] = b"an sdist's bytes";
const TORCH: &[u8] = b"a local version's wheel";

fn sha256(bytes: &[u8]) -> String {
    cachedaddy_api::Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

#[derive(Debug, Default)]
struct Upstream {
    port: Mutex<u16>,
    /// Requests by path and query, in order, with their fields.
    seen: Mutex<Vec<(String, HeaderMap)>>,
    /// Answers given for `/simple/lagging/`.
    lagging: std::sync::atomic::AtomicUsize,
}

impl Upstream {
    fn requests(&self, target: &str) -> Vec<HeaderMap> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == target)
            .map(|(_, headers)| headers.clone())
            .collect()
    }

    fn count(&self, target: &str) -> usize {
        self.requests(target).len()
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

/// six's page: the wheel by an absolute URL, with metadata, yanked; the sdist by a path
/// relative to the page; a file on a host the cache does not fetch from.
fn six_html() -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta name=\"pypi:repository-version\" content=\"1.1\"></head><body>\n\
<a href=\"/packages/ab/six-1.0-py3-none-any.whl#sha256={wheel}\" data-requires-python=\"&gt;=3.8\" data-core-metadata=\"sha256={metadata}\" data-dist-info-metadata=\"sha256={metadata}\" data-yanked=\"\">six-1.0-py3-none-any.whl</a><br/>\n\
<a href=\"../../packages/cd/six-1.0.tar.gz#sha256={sdist}\">six-1.0.tar.gz</a><br/>\n\
<a href=\"https://elsewhere.example.org/six-0.9.tar.gz#sha256={sdist}\">six-0.9.tar.gz</a>\n</body></html>\n",
        wheel = sha256(WHEEL),
        metadata = sha256(METADATA),
        sdist = sha256(SDIST),
    )
}

fn six_json(port: u16) -> String {
    format!(
        r#"{{"files":[{{"core-metadata":{{"sha256":"{metadata}"}},"filename":"six-1.0-py3-none-any.whl","hashes":{{"sha256":"{wheel}"}},"requires-python":">=3.8","size":{size},"upload-time":"2024-01-02T03:04:05.678901Z","url":"http://127.0.0.1:{port}/packages/ab/six-1.0-py3-none-any.whl","yanked":true}}],"meta":{{"api-version":"1.1"}},"name":"six","versions":["1.0"]}}"#,
        wheel = sha256(WHEEL),
        metadata = sha256(METADATA),
        size = WHEEL.len(),
    )
}

async fn answer(
    state: Arc<Upstream>,
    request: http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = request.headers().clone();
    state
        .seen
        .lock()
        .unwrap()
        .push((target.clone(), headers.clone()));
    let port = *state.port.lock().unwrap();
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let json = accept.starts_with("application/vnd.pypi.simple.v1+json");
    match target.as_str() {
        "/simple/six/" if json => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"j1\"") {
                return reply(304, &[("etag", "\"j1\"")], "");
            }
            reply(
                200,
                &[
                    ("content-type", "application/vnd.pypi.simple.v1+json"),
                    ("etag", "\"j1\""),
                ],
                six_json(port),
            )
        }
        "/simple/six/" => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"h1\"") {
                return reply(304, &[("etag", "\"h1\"")], "");
            }
            reply(
                200,
                &[("content-type", "text/html"), ("etag", "\"h1\"")],
                six_html(),
            )
        }
        "/simple/" => reply(
            200,
            &[("content-type", "text/html")],
            "<html><body><a href=\"/simple/six/\">six</a><a href=\"bad/\">bad</a></body></html>",
        ),
        // A page whose link publishes a digest its file does not have.
        "/simple/bad/" => reply(
            200,
            &[("content-type", "text/html")],
            format!(
                "<a href=\"/packages/bad-1.0.tar.gz#sha256={}\">bad-1.0.tar.gz</a>",
                sha256(b"other bytes")
            ),
        ),
        "/packages/ab/six-1.0-py3-none-any.whl" => reply(200, &[], WHEEL),
        "/packages/ab/six-1.0-py3-none-any.whl.metadata" => reply(200, &[], METADATA),
        "/packages/cd/six-1.0.tar.gz" => {
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply(200, &[], SDIST)
        }
        "/packages/bad-1.0.tar.gz" => reply(200, &[], "tampered"),
        // A local version's `+`, quoted in the link as the PyTorch index quotes it.
        "/simple/torch/" => reply(
            200,
            &[("content-type", "text/html")],
            format!(
                "<a href=\"/whl/torch-2.0%2Bcpu-cp312-cp312-linux_x86_64.whl#sha256={}\">torch-2.0+cpu-cp312-cp312-linux_x86_64.whl</a>",
                sha256(TORCH)
            ),
        ),
        "/whl/torch-2.0%2Bcpu-cp312-cp312-linux_x86_64.whl" => reply(200, &[], TORCH),
        // A CDN whose second node lags: serials 10, then 9, then 11.
        "/simple/lagging/" => {
            let n = state
                .lagging
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let serial = [10, 9, 11].get(n).copied().unwrap_or(11);
            reply(
                200,
                &[
                    ("content-type", "text/html"),
                    ("etag", &format!("\"l{serial}\"")),
                    ("x-pypi-last-serial", &serial.to_string()),
                ],
                format!(
                    "<a href=\"/packages/lagging-{serial}.tar.gz\">lagging-{serial}.tar.gz</a>"
                ),
            )
        }
        _ => reply(404, &[], "no such project"),
    }
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
    *state.port.lock().unwrap() = address.port();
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
    upstream: Arc<Upstream>,
    upstream_port: u16,
    address: SocketAddr,
    server: Option<Server>,
    evictor: Option<Evictor>,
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

    /// A cache whose TTLs are `ttl`, with `settings` added to the cache's table.
    async fn start_with(ttl: Duration, settings: &str) -> Self {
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
            name = "pypi"
            type = "pypi"
            hosts = ["pypi.test", "alias.test"]
            path_prefix = "/pypi"
            upstream = "http://{upstream_address}/simple/"
            ttl = "{ttl}ms"
            negative_ttl = "{ttl}ms"
            fetch = {{ connect_timeout = "2s", response_timeout = "5s" }}
            {settings}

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
        let limits = cachedaddy::serve::eviction_limits(config, &instances.caches);
        let evictor = Evictor::new(
            &fetcher,
            &metrics,
            config.eviction,
            built_in(&limits).await.unwrap(),
            cachedaddy::serve::eviction_caches(config),
        );
        let server = Server::start(
            spec,
            Arc::clone(&fetcher) as _,
            metrics,
            Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        evictor.spawn();
        Self {
            upstream,
            upstream_port: upstream_address.port(),
            address,
            server: Some(server),
            evictor: Some(evictor),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, host: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder().uri(target).header("host", host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        // The head always arrives, also before a body that fails verification.
        let response = sender
            .send_request(request.body(Empty::<Bytes>::new()).unwrap())
            .await
            .expect("a response head");
        let (parts, body) = response.into_parts();
        let body = body.collect().await.map(|b| b.to_bytes().to_vec());
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            complete: body.is_ok(),
            body: body.unwrap_or_default(),
        }
    }

    async fn get(&self, target: &str, accept: &str) -> Reply {
        self.send("pypi.test", target, &[("accept", accept)]).await
    }

    /// Waits until the entry for `key` is committed.
    async fn committed(&self, key: &str) {
        let key = EntryKey {
            cache: CacheName::new("pypi").unwrap(),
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

    /// The cache's link prefix for the fake index's files, as `pypi.test` sees it.
    fn files(&self) -> String {
        format!(
            "http://pypi.test/pypi/files/http/127.0.0.1:{}",
            self.upstream_port
        )
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        if let Some(evictor) = self.evictor.take() {
            evictor.shutdown().await;
        }
        self.fetcher.shutdown().await;
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    complete: bool,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

const PIP: &str = "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01";
const HTML: &str = "text/html";

/// The path of a link, below the cache's host.
fn path_of(link: &str) -> &str {
    let rest = link.strip_prefix("http://pypi.test").unwrap();
    rest.split('#').next().unwrap()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn an_html_page_links_every_file_through_the_cache() {
    let cache = Cache::start().await;
    let page = cache.get("/pypi/simple/Six", HTML).await;
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), "text/html");
    assert_eq!(page.header("vary"), "Accept");
    let files = cache.files();
    let (wheel, metadata, sdist) = (sha256(WHEEL), sha256(METADATA), sha256(SDIST));
    let expected = six_html()
        .replace(
            "\"/packages/ab/",
            &format!("\"{files}/{wheel}/{metadata}/packages/ab/"),
        )
        .replace(
            "\"../../packages/cd/",
            &format!("\"{files}/{sdist}/-/packages/cd/"),
        );
    assert_eq!(page.text(), expected);
    // Each link is served, verified, from the index's origin.
    let link = format!("{files}/{wheel}/{metadata}/packages/ab/six-1.0-py3-none-any.whl");
    let reply = cache.get(path_of(&link), "*/*").await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, WHEEL));
    let reply = cache
        .get(&format!("{}.metadata", path_of(&link)), "*/*")
        .await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, METADATA));
    let reply = cache
        .get(
            path_of(&format!("{files}/{sdist}/-/packages/cd/six-1.0.tar.gz")),
            "*/*",
        )
        .await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, SDIST));
    // Upstream got the normalised name, the Accept the cache chose, and no client field.
    let asked = cache.upstream.requests("/simple/six/");
    assert_eq!(asked.len(), 1);
    assert_eq!(
        asked[0].get("accept").unwrap(),
        "text/html, application/vnd.pypi.simple.v1+html;q=0.1"
    );
    cache.stop().await;
}

#[tokio::test]
async fn json_and_html_are_separate_and_warm_requests_stay_local() {
    let cache = Cache::start().await;
    let json = cache.get("/pypi/simple/six/", PIP).await;
    assert_eq!(
        json.header("content-type"),
        "application/vnd.pypi.simple.v1+json"
    );
    let files = cache.files();
    let link = format!(
        "{files}/{}/{}/packages/ab/six-1.0-py3-none-any.whl",
        sha256(WHEEL),
        sha256(METADATA)
    );
    assert_eq!(
        json.text(),
        six_json(cache.upstream_port).replace(
            &format!(
                "http://127.0.0.1:{}/packages/ab/six-1.0-py3-none-any.whl",
                cache.upstream_port
            ),
            &link
        )
    );
    let html = cache.get("/pypi/simple/six/", HTML).await;
    assert_eq!(html.header("content-type"), "text/html");
    assert_eq!(
        cache.upstream.count("/simple/six/"),
        2,
        "one fetch per serialisation"
    );
    assert_eq!(cache.get(path_of(&link), "*/*").await.body, WHEEL);
    cache
        .committed("/simple/six/#json#base=http://pypi.test/pypi")
        .await;
    cache
        .committed("/simple/six/#html#base=http://pypi.test/pypi")
        .await;
    cache
        .committed(path_of(&link).strip_prefix("/pypi").unwrap())
        .await;
    let before = cache.upstream.total();
    for _ in 0..3 {
        assert_eq!(cache.get("/pypi/simple/six/", PIP).await.body, json.body);
        assert_eq!(cache.get("/pypi/simple/SIX", HTML).await.body, html.body);
        assert_eq!(cache.get(path_of(&link), "*/*").await.body, WHEEL);
        // pip quotes each path segment before it fetches a link, so the port's `:` is `%3A`.
        let quoted = path_of(&link).replacen("127.0.0.1:", "127.0.0.1%3A", 1);
        assert_eq!(cache.get(&quoted, "*/*").await.body, WHEEL);
    }
    assert_eq!(
        cache.upstream.total(),
        before,
        "a warm request went upstream"
    );
    cache.stop().await;
}

#[tokio::test]
async fn links_follow_the_alias_the_client_used() {
    let cache = Cache::start().await;
    let page = cache
        .send("alias.test", "/pypi/simple/six/", &[("accept", HTML)])
        .await;
    let alias = cache.files().replace("pypi.test", "alias.test");
    assert!(
        page.text().contains(&format!("\"{alias}/")),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("pypi.test"), "{}", page.text());
    let main = cache.get("/pypi/simple/six/", HTML).await;
    assert!(main.text().contains(&format!("\"{}/", cache.files())));
    cache.stop().await;
}

#[tokio::test]
async fn a_page_is_revalidated_after_its_ttl() {
    let cache = Cache::start_with_ttl(TTL).await;
    let first = cache.get("/pypi/simple/six/", HTML).await;
    cache
        .committed("/simple/six/#html#base=http://pypi.test/pypi")
        .await;
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let again = cache.get("/pypi/simple/six/", HTML).await;
    assert_eq!((again.status, &again.body), (200, &first.body));
    let asked = cache.upstream.requests("/simple/six/");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].get("if-none-match").unwrap(), "\"h1\"");
    cache.stop().await;
}

#[tokio::test]
async fn a_page_older_than_the_cached_one_is_refused() {
    let cache = Cache::start_with_ttl(TTL).await;
    let key = "/simple/lagging/#html#base=http://pypi.test/pypi";
    let first = cache.get("/pypi/simple/lagging/", HTML).await;
    assert_eq!(first.status, 200);
    assert!(String::from_utf8_lossy(&first.body).contains("lagging-10.tar.gz"));
    assert_eq!(first.headers["x-pypi-last-serial"], "10");
    cache.committed(key).await;
    // Past its TTL, a node behind the first answers serial 9: the cached page stays, served as
    // a stale copy, and is not renewed.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let lagging = cache.get("/pypi/simple/lagging/", HTML).await;
    assert_eq!(lagging.status, 200);
    let body = String::from_utf8_lossy(&lagging.body).into_owned();
    assert!(body.contains("lagging-10.tar.gz"), "{body}");
    assert_eq!(lagging.headers["x-pypi-last-serial"], "10");
    assert!(
        lagging.headers.contains_key("warning"),
        "{:?}",
        lagging.headers
    );
    // So the next request asks again, and takes the newer page.
    let newer = cache.get("/pypi/simple/lagging/", HTML).await;
    let body = String::from_utf8_lossy(&newer.body).into_owned();
    assert!(body.contains("lagging-11.tar.gz"), "{body}");
    assert_eq!(newer.headers["x-pypi-last-serial"], "11");
    assert_eq!(cache.upstream.count("/simple/lagging/"), 3);
    cache.stop().await;
}

#[tokio::test]
async fn a_file_that_does_not_match_its_published_digest_is_never_stored() {
    let cache = Cache::start().await;
    let page = cache.get("/pypi/simple/bad/", HTML).await;
    let link = page
        .text()
        .split("href=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    for _ in 0..2 {
        let reply = cache.get(path_of(&link), "*/*").await;
        assert_eq!(
            (reply.status, reply.complete),
            (200, false),
            "a tampered file is an aborted body: {reply:?}"
        );
        assert_ne!(reply.body, b"tampered");
    }
    assert_eq!(
        cache.upstream.count("/packages/bad-1.0.tar.gz"),
        2,
        "a mismatch was stored"
    );
    cache.stop().await;
}

/// A file's head goes out before its body is verified, so it never says `stored`: this one fails,
/// and nothing is stored. The page that names it is committed before its head, which says so.
#[tokio::test]
async fn a_streamed_fill_that_fails_never_said_it_was_stored() {
    let cache = Cache::start().await;
    let page = cache.get("/pypi/simple/bad/", HTML).await;
    assert_eq!(
        page.header("cache-status"),
        "cachedaddy; fwd=uri-miss; fwd-status=200; stored"
    );
    let text = page.text();
    let link = path_of(text.split('"').nth(1).unwrap());
    let key = EntryKey {
        cache: CacheName::new("pypi").unwrap(),
        key: CacheKey::new(link.strip_prefix("/pypi").unwrap()),
    };
    for _ in 0..2 {
        let reply = cache.get(link, "*/*").await;
        assert_eq!((reply.status, reply.complete), (200, false), "{reply:?}");
        assert_eq!(
            reply.header("cache-status"),
            "cachedaddy; fwd=uri-miss; fwd-status=200"
        );
        cache.fetcher.idle().await;
        let entry = cache.instances.metadata.get_entry(key.clone()).await;
        assert!(entry.unwrap().is_none(), "nothing was stored");
    }
    cache.stop().await;
}

#[tokio::test]
async fn only_the_index_origin_and_valid_paths_are_fetched() {
    let cache = Cache::start().await;
    let page = cache.get("/pypi/simple/six/", HTML).await;
    // A link to a host the cache does not fetch from stays upstream's.
    assert!(
        page.text()
            .contains("href=\"https://elsewhere.example.org/six-0.9.tar.gz#sha256=")
    );
    for target in [
        "/pypi/files/https/elsewhere.example.org/-/-/six-0.9.tar.gz",
        "/pypi/files/http/127.0.0.2/-/-/x.whl",
        "/pypi/pypi/six/json",
        "/pypi/simple/-six/",
        "/pypi/",
    ] {
        assert_eq!(cache.get(target, "*/*").await.status, 404, "{target}");
    }
    let traversal = format!(
        "/pypi/files/http/127.0.0.1:{}/-/-/a/%2e%2e/simple/six/",
        cache.upstream_port
    );
    assert_eq!(cache.get(&traversal, "*/*").await.status, 400);
    assert_eq!(cache.upstream.count("/simple/six/"), 1);
    assert_eq!(cache.upstream.total(), 1, "a refused path went upstream");
    cache.stop().await;
}

#[tokio::test]
async fn the_project_list_links_to_the_cache_and_a_missing_project_is_remembered() {
    let cache = Cache::start().await;
    let list = cache.get("/pypi/simple/", HTML).await;
    assert_eq!(
        list.text(),
        "<html><body><a href=\"http://pypi.test/pypi/simple/six/\">six</a><a href=\"http://pypi.test/pypi/simple/bad/\">bad</a></body></html>"
    );
    assert_eq!(cache.get("/pypi/simple/nothing/", PIP).await.status, 404);
    assert_eq!(cache.get("/pypi/simple/Nothing", PIP).await.status, 404);
    assert_eq!(cache.upstream.count("/simple/nothing/"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn sixteen_cold_installers_make_one_fetch_per_object() {
    let cache = Arc::new(Cache::start().await);
    let link = format!(
        "{}/{}/-/packages/cd/six-1.0.tar.gz",
        cache.files(),
        sha256(SDIST)
    );
    let mut clients = Vec::new();
    for _ in 0..16 {
        let cache = Arc::clone(&cache);
        let link = link.clone();
        clients.push(tokio::spawn(async move {
            let page = cache.get("/pypi/simple/six/", PIP).await;
            let file = cache.get(path_of(&link), "*/*").await;
            (page.body, file.body)
        }));
    }
    let mut seen = HashMap::new();
    for client in clients {
        *seen.entry(client.await.unwrap()).or_insert(0) += 1;
    }
    assert_eq!(seen.len(), 1, "every client got the same bytes");
    assert_eq!(seen.keys().next().unwrap().1, SDIST);
    assert_eq!(cache.upstream.count("/simple/six/"), 1);
    assert_eq!(cache.upstream.count("/packages/cd/six-1.0.tar.gz"), 1);
    Arc::into_inner(cache).unwrap().stop().await;
}

#[tokio::test]
async fn every_index_path_serves_one_entry_from_one_fetch() {
    let cache = Cache::start_with(HOUR, r#"index_paths = ["/simple", "/index"]"#).await;
    let (html, json) = (
        cache.get("/pypi/index/six/", HTML).await,
        cache.get("/pypi/index/Six", PIP).await,
    );
    assert_eq!((html.status, json.status), (200, 200));
    assert_eq!(html.header("content-type"), "text/html");
    assert_eq!(
        json.header("content-type"),
        "application/vnd.pypi.simple.v1+json"
    );
    // Every fetch has committed once the fetcher is idle.
    cache.fetcher.idle().await;
    // The other path, and the first again, are the same pages from the same entries.
    let mut pages = Vec::new();
    for target in ["/pypi/simple/six/", "/pypi/simple/SIX", "/pypi/index/six/"] {
        pages.push((
            target,
            cache.get(target, HTML).await,
            cache.get(target, PIP).await,
        ));
    }
    assert_eq!(
        cache.upstream.count("/simple/six/"),
        2,
        "one fetch per serialisation, whichever path asked"
    );
    for (target, other_html, other_json) in pages {
        assert_eq!(other_html.body, html.body, "{target}");
        assert_eq!(other_json.body, json.body, "{target}");
    }
    cache
        .committed("/simple/six/#html#base=http://pypi.test/pypi")
        .await;
    cache
        .committed("/simple/six/#json#base=http://pypi.test/pypi")
        .await;
    // The file links of a page asked for under `/index/` work for that client.
    let link = format!(
        "{}/{}/{}/packages/ab/six-1.0-py3-none-any.whl",
        cache.files(),
        sha256(WHEEL),
        sha256(METADATA)
    );
    assert!(
        html.text().contains(&format!("\"{link}#sha256=")),
        "{}",
        html.text()
    );
    let file = cache.get(path_of(&link), "*/*").await;
    assert_eq!((file.status, file.body.as_slice()), (200, WHEEL));
    cache.stop().await;
}

#[tokio::test]
async fn the_project_list_links_below_the_path_the_client_used() {
    let cache = Cache::start_with(HOUR, r#"index_paths = ["/simple", "/index"]"#).await;
    for path in ["/simple", "/index"] {
        let list = cache.get(&format!("/pypi{path}/"), HTML).await;
        assert_eq!(
            list.text(),
            format!(
                "<html><body><a href=\"http://pypi.test/pypi{path}/six/\">six</a><a href=\"http://pypi.test/pypi{path}/bad/\">bad</a></body></html>"
            )
        );
        let project = cache
            .get(path_of(&format!("http://pypi.test/pypi{path}/six/")), HTML)
            .await;
        assert_eq!(project.status, 200, "{path}");
    }
    assert_eq!(cache.upstream.count("/simple/six/"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn by_default_only_simple_is_served() {
    let cache = Cache::start().await;
    for target in ["/pypi/index/six/", "/pypi/index/"] {
        assert_eq!(cache.get(target, HTML).await.status, 404, "{target}");
    }
    assert_eq!(cache.upstream.total(), 0, "a refused path went upstream");
    assert_eq!(cache.get("/pypi/simple/six/", HTML).await.status, 200);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints each cache resolved.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/pypi.toml");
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
    for resolved in [
        r#"upstream = "https://pypi.org/simple""#,
        r#"file_hosts = ["files.pythonhosted.org"]"#,
        r#"index_paths = ["/simple", "/index"]"#,
        r#"legacy_files = ["project"]"#,
        r#"index_paths = ["/simple"]"#,
        r#"upstream = "https://download.pytorch.org/whl/cpu""#,
        r#"upstream = "https://download.pytorch.org/whl/cu128""#,
        r#"file_hosts = ["download-r2.pytorch.org", "files.pythonhosted.org"]"#,
        r#"upstream = "https://pypi.nvidia.com""#,
        r#"project_list_ttl = "1d""#,
    ] {
        assert!(stdout.contains(resolved), "{resolved} not in:\n{stdout}");
    }
}
