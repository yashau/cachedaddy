//! GitHub's releases end to end, in process, through the binary's own path: a `github-releases`
//! cache verifying tagged assets against their release's JSON, and a `github-api` cache of the
//! REST API's listings, against a fake GitHub (its web host under `/web`, its API under `/api`,
//! its asset storage under `/assets`) on 127.0.0.1 inside the test. No other network. The web
//! host is reached as `localhost` and the API as `127.0.0.1`: two origins, as github.com and
//! api.github.com are, so a hold on the API does not stop downloads.
#![cfg(all(feature = "proto-http", feature = "blob-fs", feature = "meta-redb"))]

use std::collections::HashMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config;
use cachedaddy::registry::Registry;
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

/// The release JSON's TTL in the test that waits for it to lapse.
const TTL: Duration = Duration::from_millis(1500);

/// Every other test's: nothing lapses while it runs.
const HOUR: Duration = Duration::from_secs(3600);

/// The cache's API token, and a client's own credentials, which must never go upstream.
const TOKEN: &str = "Bearer cache-token";
const CLIENT: &str = "Bearer client-token";

// ---------------------------------------------------------------------------------------------
// The fake GitHub.

#[derive(Debug, Default)]
struct GitHub {
    port: Mutex<u16>,
    /// Requests by path and query, in order, with their fields.
    seen: Mutex<Vec<(String, HeaderMap)>>,
    /// Each asset's current bytes by `<tag>/<name>`; a replaced asset gets new ones.
    assets: Mutex<HashMap<String, Vec<u8>>>,
    /// Assets whose JSON names a digest other than their bytes'.
    lying: Mutex<Vec<String>>,
}

impl GitHub {
    fn count(&self, target: &str) -> usize {
        self.requests(target).len()
    }

    fn requests(&self, target: &str) -> Vec<HeaderMap> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == target)
            .map(|(_, headers)| headers.clone())
            .collect()
    }

    fn all(&self) -> Vec<(String, HeaderMap)> {
        self.seen.lock().unwrap().clone()
    }

    fn put(&self, asset: &str, bytes: &[u8]) {
        self.assets
            .lock()
            .unwrap()
            .insert(asset.to_owned(), bytes.to_vec());
    }

    /// A release's JSON: each of its assets with the digest of its current bytes (`v0`'s with
    /// `null`, as before GitHub computed them), and its `ETag`, which moves when they do.
    fn release(&self, tag: &str) -> (String, String) {
        let assets = self.assets.lock().unwrap();
        let lying = self.lying.lock().unwrap();
        let mut names: Vec<&String> = assets
            .keys()
            .filter(|key| key.starts_with(&format!("{tag}/")))
            .collect();
        names.sort();
        let entries: Vec<String> = names
            .iter()
            .map(|key| {
                let name = &key[tag.len() + 1..];
                let digest = if tag == "v0" {
                    "null".to_owned()
                } else if lying.contains(key) {
                    format!("\"sha256:{}\"", "0".repeat(64))
                } else {
                    format!("\"sha256:{}\"", hex(&Sha256::digest(&assets[*key])))
                };
                format!(r#"{{"name":"{name}","digest":{digest},"download_count":1}}"#)
            })
            .collect();
        let body = format!(r#"{{"tag_name":"{tag}","assets":[{}]}}"#, entries.join(","));
        let etag = format!("W/\"{}\"", &hex(&Sha256::digest(body.as_bytes()))[..16]);
        (body, etag)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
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

fn answer(state: &GitHub, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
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
    let path = target.split('?').next().unwrap_or_default();
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    match segments.as_slice() {
        // The web host: a tagged download answers with a signed storage URL.
        ["web", "o", "r", "releases", "download", tag, name] => {
            let asset = format!("{tag}/{name}");
            if state.assets.lock().unwrap().contains_key(&asset) {
                let location = format!("http://localhost:{port}/assets/{asset}?sig=1");
                reply(302, &[("location", &location)], "")
            } else {
                reply(404, &[], "Not Found")
            }
        }
        ["assets", tag, name] => {
            let asset = format!("{tag}/{name}");
            match state.assets.lock().unwrap().get(&asset) {
                Some(bytes) => reply(
                    200,
                    &[("content-type", "application/octet-stream")],
                    bytes.clone(),
                ),
                None => reply(404, &[], "Not Found"),
            }
        }
        // The API: a refused tag (rate limited), a failing one, and the rest.
        ["api", "repos", "o", "r", "releases", "tags", "v9"] => reply(
            403,
            &[("x-ratelimit-remaining", "0")],
            r#"{"message":"API rate limit exceeded"}"#,
        ),
        ["api", "repos", "o", "r", "releases", "tags", "v8"] => reply(503, &[], "unavailable"),
        ["api", "repos", "o", "r", "releases", "tags", tag] => {
            let (body, etag) = state.release(tag);
            if headers
                .get("if-none-match")
                .is_some_and(|v| v == etag.as_str())
            {
                reply(304, &[("etag", &etag)], "")
            } else {
                reply(
                    200,
                    &[
                        ("etag", &etag),
                        ("content-type", "application/json; charset=utf-8"),
                    ],
                    body,
                )
            }
        }
        ["api", "repos", "o", "r", "releases"] => {
            let link = format!(
                "<http://127.0.0.1:{port}/api/repositories/1/releases?per_page=1&page=2>; rel=\"next\", <http://127.0.0.1:{port}/api/repositories/1/releases?per_page=1&page=2>; rel=\"last\""
            );
            let etag = "W/\"page1\"";
            if headers.get("if-none-match").is_some_and(|v| v == etag) {
                reply(304, &[("etag", etag), ("link", &link)], "")
            } else {
                reply(
                    200,
                    &[
                        ("etag", etag),
                        ("link", &link),
                        ("content-type", "application/json"),
                    ],
                    r#"[{"tag_name":"v2"}]"#,
                )
            }
        }
        ["api", "repositories", "1", "releases"] => reply(
            200,
            &[
                ("etag", "W/\"page2\""),
                ("content-type", "application/json"),
            ],
            r#"[{"tag_name":"v1"}]"#,
        ),
        _ => reply(404, &[], r#"{"message":"Not Found"}"#),
    }
}

async fn start_github() -> (SocketAddr, Arc<GitHub>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(GitHub::default());
    *state.port.lock().unwrap() = address.port();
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
// The caches.

/// The two caches in front of the fake GitHub at `github`, the JSON fresh for `json_ttl` (and the
/// listings too), their storage below `scratch`.
fn configuration(github: SocketAddr, json_ttl: Duration, scratch: &std::path::Path) -> String {
    let port = github.port();
    format!(
        r#"
            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"
            max_size = "1GiB"

            [eviction]
            interval = "1s"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "releases"
            type = "http"
            hosts = ["releases.test"]
            preset = "github-releases"
            upstream = "http://localhost:{port}/web"
            github_api = "http://{github}/api"
            github_api_ttl = "{ttl}ms"
            # The storage host is on loopback, which a redirect reaches only when allowed.
            fetch = {{ redirect_hosts = ["localhost"], redirect_private = ["127.0.0.0/8", "::1"], connect_timeout = "2s", response_timeout = "5s", headers = {{ authorization = "{TOKEN}" }} }}

            [[cache]]
            name = "api"
            type = "http"
            hosts = ["api.test"]
            preset = "github-api"
            upstream = "http://{github}/api"
            ttl = "{ttl}ms"
            fetch = {{ connect_timeout = "2s", response_timeout = "5s", headers = {{ authorization = "{TOKEN}" }} }}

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
        ttl = json_ttl.as_millis(),
        blobs = scratch.join("blobs").display(),
        metadata = scratch.join("metadata.redb").display(),
        spool = scratch.join("spool").display(),
    )
}

struct Cache {
    github: Arc<GitHub>,
    address: SocketAddr,
    server: Option<Server>,
    evictor: Option<Evictor>,
    fetcher: Arc<Fetcher>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start(json_ttl: Duration) -> Self {
        let (github_address, github) = start_github().await;
        let scratch = tempfile::tempdir().unwrap();
        let text = configuration(github_address, json_ttl, scratch.path());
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
            github,
            address,
            server: Some(server),
            evictor: Some(evictor),
            fetcher,
            _scratch: scratch,
        }
    }

    async fn send(&self, host: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method("GET")
            .uri(target)
            .header("host", host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        // A body that fails verification is aborted: kept as an error, not a panic.
        let body = body.collect().await.map(|b| b.to_bytes().to_vec());
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        }
    }

    /// An asset through the releases cache, once every fetch it started has committed.
    async fn asset(&self, target: &str) -> Reply {
        let reply = self.send("releases.test", target, &[]).await;
        self.fetcher.idle().await;
        reply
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
    body: Result<Vec<u8>, hyper::Error>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> String {
        match &self.body {
            Ok(body) => String::from_utf8_lossy(body).into_owned(),
            Err(error) => format!("<aborted: {error}>"),
        }
    }
}

const ASSET: &str = "/o/r/releases/download/v1/tool.tar.gz";
const ASSET_UPSTREAM: &str = "/web/o/r/releases/download/v1/tool.tar.gz";
const STORED: &str = "/assets/v1/tool.tar.gz?sig=1";
const JSON_UPSTREAM: &str = "/api/repos/o/r/releases/tags/v1";

// ---------------------------------------------------------------------------------------------
// Release assets.

#[tokio::test]
async fn a_tagged_asset_is_verified_by_its_release_json_and_then_a_hit() {
    let cache = Cache::start(HOUR).await;
    cache.github.put("v1/tool.tar.gz", b"tool one");
    cache.github.put("v1/other.zip", b"other");
    let cold = cache.asset(ASSET).await;
    assert_eq!((cold.status, cold.text().as_str()), (200, "tool one"));
    let warm = cache.asset(ASSET).await;
    assert_eq!((warm.status, warm.text().as_str()), (200, "tool one"));
    assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    // One JSON for the release, whichever of its assets is asked; one download each.
    let other = cache.asset("/o/r/releases/download/v1/other.zip").await;
    assert_eq!(other.text(), "other");
    assert_eq!(cache.github.count(JSON_UPSTREAM), 1);
    assert_eq!(cache.github.count(ASSET_UPSTREAM), 1);
    assert_eq!(cache.github.count(STORED), 1);
    // The JSON is asked the same way every time, with the cache's token; the download host and
    // its storage never get the token.
    let json = &cache.github.requests(JSON_UPSTREAM)[0];
    assert_eq!(json.get("authorization").unwrap(), TOKEN);
    assert_eq!(json.get("accept").unwrap(), "application/vnd.github+json");
    assert_eq!(json.get("x-github-api-version").unwrap(), "2022-11-28");
    for (target, headers) in cache.github.all() {
        if !target.starts_with("/api/") {
            assert!(
                headers.get("authorization").is_none(),
                "{target} got the token"
            );
        }
    }
    cache.stop().await;
}

#[tokio::test]
async fn an_asset_its_json_names_another_digest_for_is_never_stored() {
    let cache = Cache::start(HOUR).await;
    cache.github.put("v1/tool.tar.gz", b"tampered");
    cache
        .github
        .lying
        .lock()
        .unwrap()
        .push("v1/tool.tar.gz".to_owned());
    for _ in 0..2 {
        let reply = cache.asset(ASSET).await;
        assert!(
            reply.status != 200 || reply.body.is_err(),
            "a body failing its digest was served whole: {} {}",
            reply.status,
            reply.text()
        );
    }
    // Nothing stored: the second request fetched again.
    assert_eq!(cache.github.count(STORED), 2);
    cache.stop().await;
}

#[tokio::test]
async fn an_asset_without_a_digest_is_stored_unverified() {
    let cache = Cache::start(HOUR).await;
    cache.github.put("v0/old.tar.gz", b"from before digests");
    for _ in 0..2 {
        let reply = cache.asset("/o/r/releases/download/v0/old.tar.gz").await;
        assert_eq!(reply.text(), "from before digests");
    }
    assert_eq!(cache.github.count("/assets/v0/old.tar.gz?sig=1"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn an_asset_whose_json_is_out_of_reach_is_served_unverified() {
    let cache = Cache::start(HOUR).await;
    cache.github.put("v9/tool.tar.gz", b"rate limited");
    cache.github.put("v8/tool.tar.gz", b"api down");
    for _ in 0..2 {
        let limited = cache.asset("/o/r/releases/download/v9/tool.tar.gz").await;
        assert_eq!(
            (limited.status, limited.text().as_str()),
            (200, "rate limited")
        );
        let down = cache.asset("/o/r/releases/download/v8/tool.tar.gz").await;
        assert_eq!((down.status, down.text().as_str()), (200, "api down"));
    }
    // The rate-limited API is held, so the hit after it does not ask the API again.
    assert_eq!(cache.github.count("/api/repos/o/r/releases/tags/v9"), 1);
    assert_eq!(cache.github.count("/assets/v9/tool.tar.gz?sig=1"), 1);
    assert_eq!(cache.github.count("/assets/v8/tool.tar.gz?sig=1"), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_replaced_asset_is_fetched_again_once_its_json_is_revalidated() {
    let cache = Cache::start(TTL).await;
    cache.github.put("v1/tool.tar.gz", b"tool one");
    cache.github.put("v1/kept.zip", b"kept");
    assert_eq!(cache.asset(ASSET).await.text(), "tool one");
    assert_eq!(
        cache
            .asset("/o/r/releases/download/v1/kept.zip")
            .await
            .text(),
        "kept"
    );
    // Deleted and uploaded again under its name, with other bytes.
    cache.github.put("v1/tool.tar.gz", b"tool two");
    // Not rechecked on every hit: while the JSON is fresh, the stored copy is served.
    assert_eq!(cache.asset(ASSET).await.text(), "tool one");
    assert_eq!(cache.github.count(JSON_UPSTREAM), 1);
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    // The JSON is revalidated (its ETag moved with the digest), and the copy it no longer
    // names is fetched again and verified.
    assert_eq!(cache.asset(ASSET).await.text(), "tool two");
    assert_eq!(cache.github.count(JSON_UPSTREAM), 2);
    assert_eq!(cache.github.count(STORED), 2);
    assert!(
        cache.github.requests(JSON_UPSTREAM)[1]
            .get("if-none-match")
            .is_some(),
        "the JSON was revalidated with its ETag"
    );
    // An asset whose digest did not move is still a hit.
    assert_eq!(
        cache
            .asset("/o/r/releases/download/v1/kept.zip")
            .await
            .text(),
        "kept"
    );
    assert_eq!(cache.github.count("/assets/v1/kept.zip?sig=1"), 1);
    // Unchanged since: the JSON's next revalidation is a 304, and nothing is fetched again.
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    assert_eq!(cache.asset(ASSET).await.text(), "tool two");
    assert_eq!(cache.github.count(JSON_UPSTREAM), 3);
    assert_eq!(cache.github.count(STORED), 2);
    cache.stop().await;
}

// ---------------------------------------------------------------------------------------------
// The API's listings.

#[tokio::test]
async fn the_api_listings_are_cached_with_the_cache_token_and_links_to_the_cache() {
    let cache = Cache::start(HOUR).await;
    let first = cache
        .send(
            "api.test",
            "/repos/o/r/releases?per_page=1",
            &[("authorization", CLIENT)],
        )
        .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), r#"[{"tag_name":"v2"}]"#);
    assert_eq!(first.header("content-type"), "application/json");
    let next = "http://api.test/repositories/1/releases?per_page=1&page=2";
    assert_eq!(
        first.header("link"),
        format!("<{next}>; rel=\"next\", <{next}>; rel=\"last\"")
    );
    cache.fetcher.idle().await;
    let again = cache
        .send("api.test", "/repos/o/r/releases?per_page=1", &[])
        .await;
    assert_eq!(again.text(), first.text());
    assert_eq!(again.header("link"), first.header("link"));
    // The next page, as the client follows the link.
    let page = cache
        .send(
            "api.test",
            "/repositories/1/releases?per_page=1&page=2",
            &[],
        )
        .await;
    assert_eq!(page.text(), r#"[{"tag_name":"v1"}]"#);
    assert_eq!(cache.github.count("/api/repos/o/r/releases?per_page=1"), 1);
    // The cache's token went upstream, never the client's.
    for (target, headers) in cache.github.all() {
        assert_eq!(headers.get("authorization").unwrap(), TOKEN, "{target}");
    }
    // No other API path is served or asked.
    for other in [
        "/repos/o/r",
        "/user",
        "/graphql",
        "/repos/o/r/releases/assets/1",
    ] {
        assert_eq!(
            cache.send("api.test", other, &[]).await.status,
            404,
            "{other}"
        );
    }
    assert!(
        cache
            .github
            .all()
            .iter()
            .all(|(t, _)| !t.contains("assets"))
    );
    cache.stop().await;
}

#[tokio::test]
async fn an_api_listing_is_revalidated_with_its_etag_and_keeps_its_link() {
    let cache = Cache::start(TTL).await;
    let first = cache.send("api.test", "/repos/o/r/releases", &[]).await;
    assert_eq!(first.status, 200);
    cache.fetcher.idle().await;
    tokio::time::sleep(TTL + Duration::from_millis(200)).await;
    let again = cache.send("api.test", "/repos/o/r/releases", &[]).await;
    assert_eq!((again.status, again.text()), (200, first.text()));
    assert_eq!(again.header("link"), first.header("link"));
    assert!(
        again
            .header("link")
            .starts_with("<http://api.test/repositories/1/")
    );
    let asked = cache.github.requests("/api/repos/o/r/releases");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].get("if-none-match").unwrap(), "W/\"page1\"");
    cache.stop().await;
}
