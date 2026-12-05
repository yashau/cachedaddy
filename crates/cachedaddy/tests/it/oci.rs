//! The `oci` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake registry on 127.0.0.1 inside the test, shaped as
//! Docker Hub answers (a bearer token flow, blobs redirected to another host). No other network.
#![cfg(all(feature = "proto-oci", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_core::evict::built_in;
use cachedaddy_core::{
    Evictor, Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

mod referrers;

// ---------------------------------------------------------------------------------------------
// The fake registry.

const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const LAYER: &[u8] = b"a layer's bytes, gzipped in real life";
const CONFIG: &[u8] = br#"{"architecture":"amd64","os":"linux"}"#;
const LIAR: &[u8] = b"not the bytes the digest names";

fn sha256(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        cachedaddy_api::Digest::from_bytes(Sha256::digest(bytes).into())
    )
}

fn manifest() -> String {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST_TYPE}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{}}}]}}"#,
        sha256(CONFIG),
        CONFIG.len(),
        sha256(LAYER),
        LAYER.len()
    )
}

fn index(version: u32) -> String {
    let manifest = manifest();
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{INDEX_TYPE}","manifests":[{{"mediaType":"{MANIFEST_TYPE}","digest":"{}","size":{},"platform":{{"architecture":"amd64","os":"linux"}}}}],"annotations":{{"v":"{version}"}}}}"#,
        sha256(manifest.as_bytes()),
        manifest.len()
    )
}

const NOTARY: &str = "application/vnd.cncf.notary.signature";
const BUNDLE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";

/// A referrers list in Docker Hub's shape, never filtered: a signature and, once `signed`, an
/// attestation bundle too.
fn referrers(signed: bool) -> String {
    let descriptor = |kind: &str, n: u8| {
        format!(
            r#"{{"mediaType":"{MANIFEST_TYPE}","size":881,"digest":"sha256:{}","annotations":{{"org.opencontainers.image.created":"2026-11-29T12:08:22Z"}},"artifactType":"{kind}"}}"#,
            format!("{n:02x}").repeat(32)
        )
    };
    let mut manifests = vec![descriptor(NOTARY, 1)];
    if signed {
        manifests.push(descriptor(BUNDLE, 2));
    }
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{INDEX_TYPE}","manifests":[{}]}}"#,
        manifests.join(",")
    )
}

#[derive(Debug, Default)]
struct Upstream {
    port: Mutex<u16>,
    /// Requests by method, path and query, with their fields.
    seen: Mutex<Vec<(Method, String, HeaderMap)>>,
    /// When set, the tag `3.20` names a new index.
    moved: AtomicBool,
    /// When set, the referrers list has a second entry.
    signed: AtomicBool,
    /// When set, the referrers API answers 500.
    failing: AtomicBool,
}

impl Upstream {
    fn count(&self, method: &Method, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, t, _)| m == method && t == target)
            .count()
    }

    fn requests(&self, target: &str) -> Vec<(Method, HeaderMap)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t, _)| t == target)
            .map(|(m, _, h)| (m.clone(), h.clone()))
            .collect()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn tokens(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t, _)| t.starts_with("/token"))
            .count()
    }

    fn index(&self) -> String {
        index(u32::from(self.moved.load(Ordering::SeqCst)) + 1)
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

/// A manifest answer: its type, digest and (as Docker Hub does) an `ETag` of the digest.
fn manifest_reply(media: &str, body: &str, head: bool) -> http::Response<Full<Bytes>> {
    let digest = sha256(body.as_bytes());
    let etag = format!("\"{digest}\"");
    let length = body.len().to_string();
    let headers = [
        ("content-type", media),
        ("docker-content-digest", digest.as_str()),
        ("etag", etag.as_str()),
        ("content-length", length.as_str()),
        ("ratelimit-remaining", "99;w=21600"),
    ];
    reply(
        200,
        &headers,
        if head { String::new() } else { body.to_owned() },
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per object the fake registry serves"
)]
fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let method = request.method().clone();
    let headers = request.headers().clone();
    state
        .seen
        .lock()
        .unwrap()
        .push((method.clone(), target.clone(), headers.clone()));
    let port = *state.port.lock().unwrap();
    let head = method == Method::HEAD;
    let authorization = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let path = target.split('?').next().unwrap_or_default().to_owned();

    if path == "/token" {
        // `me:pw` gets the account's token, anyone else an anonymous one.
        let token = if authorization == "Basic bWU6cHc=" {
            "account"
        } else {
            "anonymous"
        };
        return reply(
            200,
            &[("content-type", "application/json")],
            format!(r#"{{"token":"{token}","expires_in":300}}"#),
        );
    }
    if let Some(rest) = path.strip_prefix("/cdn/") {
        // The blob store a registry redirects to: no token wanted.
        let body: &[u8] = match rest {
            r if r == sha256(LAYER) => LAYER,
            r if r == sha256(CONFIG) => CONFIG,
            _ => LIAR,
        };
        let length = body.len().to_string();
        return reply(
            200,
            &[
                ("content-length", &length),
                ("content-type", "application/octet-stream"),
            ],
            if head {
                Bytes::new()
            } else {
                Bytes::from_static(body)
            },
        );
    }
    let Some(rest) = path.strip_prefix("/v2/") else {
        return reply(404, &[], "");
    };
    let (name, object) = match rest.rsplit_once("/manifests/") {
        Some((name, reference)) => (name.to_owned(), ("manifests", reference.to_owned())),
        None => match rest
            .rsplit_once("/blobs/")
            .map(|(name, digest)| (name, ("blobs", digest)))
            .or_else(|| {
                rest.rsplit_once("/referrers/")
                    .map(|(name, digest)| (name, ("referrers", digest)))
            }) {
            Some((name, (kind, reference))) => (name.to_owned(), (kind, reference.to_owned())),
            None => return reply(404, &[], ""),
        },
    };
    // A private repository wants the account's token; the rest any token.
    let wanted: &[&str] = if name.starts_with("private/") {
        &["Bearer account"]
    } else {
        &["Bearer anonymous", "Bearer account"]
    };
    if !wanted.contains(&authorization.as_str()) {
        // The token service on the registry's own origin, however the client named it.
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let challenge = format!(
            "Bearer realm=\"http://{host}/token\",service=\"fake\",scope=\"repository:{name}:pull\""
        );
        let body = r#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#;
        return reply(401, &[("www-authenticate", &challenge)], body);
    }
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let index = state.index();
    let manifest = manifest();
    match object {
        ("manifests", reference) if reference == "3.20" || reference == "v1" => {
            // A client that cannot take an index gets the one platform's manifest.
            if accept.contains(INDEX_TYPE) {
                manifest_reply(INDEX_TYPE, &index, head)
            } else {
                manifest_reply(MANIFEST_TYPE, &manifest, head)
            }
        }
        ("manifests", reference) if reference == sha256(index.as_bytes()) => {
            manifest_reply(INDEX_TYPE, &index, head)
        }
        ("manifests", reference) if reference == sha256(manifest.as_bytes()) => {
            manifest_reply(MANIFEST_TYPE, &manifest, head)
        }
        // `legacy/app`'s registry has no referrers API (ghcr.io's answer): its referrers are
        // under the tag schema's tag; `broken/app`'s answers a manifest where a list belongs.
        ("manifests", reference) if name == "legacy/app" && reference.starts_with("sha256-") => {
            manifest_reply(INDEX_TYPE, &referrers(false), head)
        }
        ("referrers", _) if name == "legacy/app" => reply(
            404,
            &[("content-type", "application/json")],
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#,
        ),
        ("referrers", _) if name == "broken/app" => manifest_reply(MANIFEST_TYPE, &manifest, head),
        ("referrers", _) if state.failing.load(Ordering::SeqCst) => reply(500, &[], ""),
        ("referrers", _) => reply(
            200,
            &[("content-type", INDEX_TYPE)],
            referrers(state.signed.load(Ordering::SeqCst)),
        ),
        ("blobs", digest) => reply(
            307,
            &[("location", &format!("http://localhost:{port}/cdn/{digest}"))],
            "",
        ),
        _ => reply(
            404,
            &[("content-type", "application/json")],
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#,
        ),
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
    evictor: Option<Evictor>,
    fetcher: Arc<Fetcher>,
    _instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// A cache fronting the fake registry twice: as `docker.io` (anonymous, the default
    /// registry) and as `private.test` (an account), at two spellings of its address. Its tags
    /// stay fresh for an hour, longer than any test runs, however slow the machine.
    async fn start() -> Self {
        Self::start_with_ttl("1h").await
    }

    /// The same cache with the tags' ttl given: a test that waits for a tag to go stale sets a
    /// short one, and asserts nothing that needs it to stay fresh.
    async fn start_with_ttl(ttl: &str) -> Self {
        let (upstream_address, upstream) = start_upstream().await;
        let port = upstream_address.port();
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
            name = "oci"
            type = "oci"
            hosts = ["registry.test"]
            ttl = "{ttl}"
            list_ttl = "{ttl}"
            # The fake CDN is on loopback, which a redirect reaches only when allowed; it is
            # named as the registry's own storage host, as a well-known registry's are by default.
            fetch = {{ connect_timeout = "2s", response_timeout = "5s", redirect_private = ["127.0.0.0/8", "::1"] }}

            [cache.registries."docker.io"]
            upstream = "http://127.0.0.1:{port}"
            redirect_hosts = ["localhost"]

            [cache.registries."private.test"]
            upstream = "http://localhost:{port}"
            username = "me"
            password = "pw"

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
            address,
            server: Some(server),
            evictor: Some(evictor),
            fetcher,
            _instances: instances,
            _scratch: scratch,
        }
    }

    /// Sends a request; waits for any fetch it started to commit, so the next request sees it.
    async fn send(&self, method: Method, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "registry.test");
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
        self.fetcher.idle().await;
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            complete: body.is_ok(),
            body: body.unwrap_or_default(),
        }
    }

    async fn get(&self, target: &str) -> Reply {
        self.send(Method::GET, target, &[("accept", CONTAINERD)])
            .await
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

/// The `Accept` containerd sends for manifests.
const CONTAINERD: &str = "application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, */*";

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

    /// The specification's error code of an error body.
    fn code(&self) -> String {
        let value: serde_json::Value = serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON: {}", self.text()));
        value["errors"][0]["code"].as_str().unwrap().to_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one pull, step by step")]
async fn a_containerd_pull_cold_then_warm() {
    let cache = Cache::start().await;
    let index = index(1);
    let manifest = manifest();

    let ping = cache.get("/v2/").await;
    assert_eq!(ping.status, 200);
    assert_eq!(ping.text(), "{}");
    assert_eq!(
        ping.header("docker-distribution-api-version"),
        "registry/2.0"
    );

    // Resolve: a HEAD of the tag, with containerd's `ns`.
    let resolved = cache
        .send(
            Method::HEAD,
            "/v2/library/alpine/manifests/3.20?ns=docker.io",
            &[("accept", CONTAINERD)],
        )
        .await;
    assert_eq!(resolved.status, 200);
    assert_eq!(
        resolved.header("docker-content-digest"),
        sha256(index.as_bytes())
    );
    assert_eq!(resolved.header("content-type"), INDEX_TYPE);
    assert_eq!(resolved.header("content-length"), index.len().to_string());
    let tag = "/v2/library/alpine/manifests/3.20";
    assert_eq!(
        cache.upstream.count(&Method::GET, tag),
        2,
        "a 401, then the token"
    );
    assert_eq!(cache.upstream.tokens(), 1);

    // Fetch: the index by digest is the tag's answer, recorded under its digest: no upstream.
    let by_digest = cache
        .get(&format!(
            "/v2/library/alpine/manifests/{}",
            sha256(index.as_bytes())
        ))
        .await;
    assert_eq!(by_digest.status, 200);
    assert_eq!(by_digest.text(), index);
    assert_eq!(by_digest.header("content-type"), INDEX_TYPE);
    assert_eq!(
        by_digest.header("docker-content-digest"),
        sha256(index.as_bytes())
    );
    let index_path = format!("/v2/library/alpine/manifests/{}", sha256(index.as_bytes()));
    assert_eq!(cache.upstream.requests(&index_path).len(), 0);

    // The platform's manifest, then its blobs (redirected to another host).
    let platform = cache
        .get(&format!(
            "/v2/library/alpine/manifests/{}",
            sha256(manifest.as_bytes())
        ))
        .await;
    assert_eq!(platform.text(), manifest);
    assert_eq!(platform.header("content-type"), MANIFEST_TYPE);
    let manifest_path = format!(
        "/v2/library/alpine/manifests/{}",
        sha256(manifest.as_bytes())
    );
    let tries = cache.upstream.requests(&manifest_path);
    assert_eq!(
        tries.len(),
        1,
        "the token held for the repository goes first"
    );
    assert_eq!(tries[0].1["authorization"], "Bearer anonymous");
    let layer = cache
        .get(&format!("/v2/library/alpine/blobs/{}", sha256(LAYER)))
        .await;
    assert_eq!(layer.body, LAYER);
    let config = cache
        .get(&format!(
            "/v2/docker.io/library/alpine/blobs/{}",
            sha256(CONFIG)
        ))
        .await;
    assert_eq!(config.body, CONFIG);
    assert_eq!(cache.upstream.tokens(), 1, "one token for the whole pull");
    let cold = cache.upstream.total();

    // Warm, inside the tag's ttl: nothing goes upstream, whichever way the image is named.
    for prefix in [
        "/v2/library/alpine",
        "/v2/docker.io/library/alpine",
        "/v2/alpine",
    ] {
        let again = cache.get(&format!("{prefix}/manifests/3.20")).await;
        assert_eq!(again.text(), index);
        let blob = cache
            .get(&format!("{prefix}/blobs/{}", sha256(LAYER)))
            .await;
        assert_eq!(blob.body, LAYER);
    }
    let ranged = cache
        .send(
            Method::GET,
            &format!("/v2/library/alpine/blobs/{}", sha256(LAYER)),
            &[("range", "bytes=2-6")],
        )
        .await;
    assert_eq!(ranged.status, 206);
    assert_eq!(ranged.body, &LAYER[2..=6]);
    assert_eq!(
        cache.upstream.total(),
        cold,
        "the warm pull asked upstream nothing"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_tag_past_its_ttl_is_revalidated_with_a_head() {
    let cache = Cache::start_with_ttl("1s").await;
    let index = index(1);
    let tag = "/v2/library/alpine/manifests/3.20";
    assert_eq!(cache.get(tag).await.text(), index);
    let cold = cache.upstream.total();

    // Past the ttl, the tag is revalidated with a HEAD alone (Docker Hub counts GETs).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let revalidated = cache.get(tag).await;
    assert_eq!(revalidated.text(), index);
    assert_eq!(cache.upstream.count(&Method::HEAD, tag), 1);
    assert_eq!(
        cache.upstream.count(&Method::GET, tag),
        2,
        "no GET to revalidate"
    );
    assert_eq!(cache.upstream.total(), cold + 1);

    // A tag that moved: the HEAD sees a new digest, and the GET follows.
    cache.upstream.moved.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let moved = cache.get(tag).await;
    assert_eq!(moved.text(), self::index(2));
    assert_eq!(
        moved.header("docker-content-digest"),
        sha256(self::index(2).as_bytes())
    );
    assert_eq!(cache.upstream.count(&Method::GET, tag), 3);
    cache.stop().await;
}

#[tokio::test]
async fn a_client_that_takes_no_index_gets_its_own_answer() {
    let cache = Cache::start().await;
    let narrow = cache
        .send(
            Method::GET,
            "/v2/library/alpine/manifests/3.20",
            &[("accept", MANIFEST_TYPE)],
        )
        .await;
    assert_eq!(narrow.header("content-type"), MANIFEST_TYPE);
    assert_eq!(narrow.text(), manifest());
    let full = cache.get("/v2/library/alpine/manifests/3.20").await;
    assert_eq!(full.header("content-type"), INDEX_TYPE);
    cache.stop().await;
}

#[tokio::test]
async fn sixteen_cold_pulls_fetch_each_object_once() {
    let cache = Arc::new(Cache::start().await);
    let layer = format!("/v2/library/alpine/blobs/{}", sha256(LAYER));
    let mut pulls = Vec::new();
    for _ in 0..16 {
        let cache = Arc::clone(&cache);
        let layer = layer.clone();
        pulls.push(tokio::spawn(async move {
            let tag = cache.get("/v2/library/alpine/manifests/3.20").await;
            let blob = cache.get(&layer).await;
            (tag.status, blob.body)
        }));
    }
    for pull in pulls {
        let (status, body) = pull.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, LAYER);
    }
    assert_eq!(
        cache
            .upstream
            .count(&Method::GET, &format!("/cdn/{}", sha256(LAYER))),
        1
    );
    assert_eq!(
        cache
            .upstream
            .count(&Method::GET, "/v2/library/alpine/manifests/3.20"),
        2
    );
    Arc::try_unwrap(cache).ok().unwrap().stop().await;
}

#[tokio::test]
async fn an_account_registry_sends_its_credentials_to_the_token_endpoint_only() {
    let cache = Cache::start().await;
    let reply = cache.get("/v2/private.test/private/app/manifests/v1").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = cache
        .upstream
        .requests("/token?service=fake&scope=repository%3Aprivate%2Fapp%3Apull");
    assert_eq!(token.len(), 1);
    assert_eq!(token[0].1["authorization"], "Basic bWU6cHc=");
    for (_, headers) in cache.upstream.requests("/v2/private/app/manifests/v1") {
        let sent = headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_owned());
        assert_ne!(
            sent.as_deref(),
            Some("Basic bWU6cHc="),
            "never to the registry"
        );
    }
    // Anonymous access to the private repository through the default registry fails: its
    // token has no access, so to that client the name is unknown.
    let anonymous = cache.get("/v2/private/app/manifests/v1").await;
    assert_eq!(anonymous.status, 404);
    assert_eq!(anonymous.code(), "NAME_UNKNOWN");
    cache.stop().await;
}

#[tokio::test]
async fn pushes_are_refused_and_errors_are_the_specifications() {
    let cache = Cache::start().await;
    for (method, target) in [
        (Method::POST, "/v2/library/alpine/blobs/uploads/"),
        (Method::PUT, "/v2/library/alpine/manifests/latest"),
        (Method::PATCH, "/v2/library/alpine/blobs/uploads/0f3c"),
        (Method::DELETE, "/v2/library/alpine/manifests/latest"),
    ] {
        let refused = cache.send(method.clone(), target, &[]).await;
        assert_eq!(refused.status, 405, "{method} {target}");
        assert_eq!(refused.code(), "UNSUPPORTED", "{method} {target}");
        assert_eq!(refused.header("content-type"), "application/json");
        assert_ne!(refused.header("allow"), "");
    }
    assert_eq!(cache.upstream.total(), 0, "nothing went upstream");

    let missing = cache.get("/v2/library/alpine/manifests/nope").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.code(), "MANIFEST_UNKNOWN");
    let bad = cache.get("/v2/library/alpine/blobs/sha256:abc").await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.code(), "DIGEST_INVALID");
    let elsewhere = cache
        .get("/v2/library/alpine/manifests/3.20?ns=quay.io")
        .await;
    assert_eq!(elsewhere.status, 404, "a registry not configured");
    assert_eq!(elsewhere.code(), "MANIFEST_UNKNOWN");
    cache.stop().await;
}

/// Docker Hub answers a repository that does not exist, or is private, with a 401 even to a
/// fresh token: the client is told `NAME_UNKNOWN`, never challenged, and it is remembered.
#[tokio::test]
async fn a_repository_the_registry_refuses_is_name_unknown_and_remembered() {
    let cache = Cache::start().await;
    let layer = sha256(LAYER);
    for (target, upstream) in [
        (
            "/v2/private/app/manifests/v1".to_owned(),
            "/v2/private/app/manifests/v1".to_owned(),
        ),
        (
            format!("/v2/private/app/blobs/{layer}"),
            format!("/v2/private/app/blobs/{layer}"),
        ),
    ] {
        for _ in 0..3 {
            let refused = cache.get(&target).await;
            assert_eq!(refused.status, 404, "{target}: {}", refused.text());
            assert_eq!(refused.code(), "NAME_UNKNOWN", "{target}");
            assert_eq!(refused.header("www-authenticate"), "", "{target}");
            assert_eq!(refused.header("content-type"), "application/json");
        }
        assert_eq!(
            cache.upstream.count(&Method::GET, &upstream),
            2,
            "{target}: the first try and the token's retry, then remembered"
        );
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_blob_that_is_not_its_digest_is_never_stored() {
    let cache = Cache::start().await;
    let wrong = sha256(b"something else");
    let target = format!("/v2/library/alpine/blobs/{wrong}");
    let first = cache.get(&target).await;
    assert_eq!(
        (first.status, first.complete),
        (200, false),
        "a wrong body is an aborted body: {first:?}"
    );
    let _ = cache.get(&target).await;
    assert_eq!(
        cache.upstream.count(&Method::GET, &format!("/cdn/{wrong}")),
        2,
        "nothing was stored, so the second asks again"
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints it resolved, the
/// password redacted.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/oci.toml");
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
        r#"upstream = "https://registry-1.docker.io""#,
        r#"password = "<redacted>""#,
        r#"upstream = "https://registry.k8s.io""#,
        r#"upstream = "http://registry.internal.example.org:5000""#,
        r#"default_registry = "docker.io""#,
        r#"ttl = "10m""#,
        r#"redirect_hosts = ["production.cloudfront.docker.com"]"#,
        r#"redirect_hosts = ["*.pkg.dev", "cdn.registry.k8s.io", "*.amazonaws.com"]"#,
        "redirect_private = []",
    ] {
        assert!(stdout.contains(resolved), "{resolved} not in:\n{stdout}");
    }
    assert!(!stdout.contains("dckr_pat_example"), "{stdout}");
}
