//! Homebrew end to end, in process, through the binary's own path: one name with an `oci` cache
//! at its root whose default registry is ghcr.io (bottles, `HOMEBREW_ARTIFACT_DOMAIN`) and the
//! `homebrew-api` preset of `http` at `/api` (`HOMEBREW_API_DOMAIN`); requests shaped as brew 7
//! sends them, against a fake on 127.0.0.1 inside the test standing for both ghcr.io (a bearer
//! token flow) and formulae.brew.sh. No other network.
#![cfg(all(
    feature = "proto-oci",
    feature = "proto-http",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// A bottle (a gzip archive in real life) and bytes that are not the bottle its digest names.
const BOTTLE: &[u8] = b"jq--1.8.1.x86_64_linux.bottle.tar.gz, any bytes do here\n";
const LIE: &[u8] = b"not the bottle the digest names\n";
/// A signed API file: brew checks the signature over the payload, so not a byte may change.
const PACKAGES: &[u8] = br#"{"payload":"{\"formulae\":{\"jq\":{}}}","signatures":[{"protected":"eyJhbGciOiJQUzUxMiJ9","signature":"c2lnbmVk","header":{"kid":"homebrew-1"}}]}"#;
const PACKAGES_PATH: &str = "/api/internal/packages.x86_64_linux.jws.json";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// One bottle's manifest, with the tab brew reads from its annotations.
fn manifest() -> String {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST_TYPE}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:{}","size":2}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"sha256:{}","size":{}}}],"annotations":{{"sh.brew.tab":"{{}}"}}}}"#,
        sha256(b"{}"),
        sha256(BOTTLE),
        BOTTLE.len()
    )
}

#[derive(Debug, Default)]
struct Upstream {
    /// Requests by target, with their fields.
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == target)
            .count()
    }

    fn authorizations(&self, target: &str) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == target)
            .filter_map(|(_, headers)| headers.get("authorization"))
            .map(|value| value.to_str().unwrap().to_owned())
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

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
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
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let authorization = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    // formulae.brew.sh: the file as it is, with a weak ETag and its own freshness.
    if path == PACKAGES_PATH {
        if headers
            .get("if-none-match")
            .is_some_and(|tag| tag == "W/\"packages-1\"")
        {
            return reply(304, &[("etag", "W/\"packages-1\"")], Vec::new());
        }
        return reply(
            200,
            &[
                ("content-type", "application/json; charset=utf-8"),
                ("etag", "W/\"packages-1\""),
                ("cache-control", "max-age=600"),
            ],
            PACKAGES.to_vec(),
        );
    }
    // ghcr.io: an anonymous token for any repository, wanted by every object.
    if path == "/token" {
        return reply(
            200,
            &[("content-type", "application/json")],
            br#"{"token":"anonymous","expires_in":300}"#.to_vec(),
        );
    }
    if !path.starts_with("/v2/") {
        return reply(404, &[], b"Not Found".to_vec());
    }
    if authorization != "Bearer anonymous" {
        let host = headers.get("host").unwrap().to_str().unwrap();
        let challenge = format!(
            "Bearer realm=\"http://{host}/token\",service=\"ghcr.io\",scope=\"repository:homebrew/core/jq:pull\""
        );
        return reply(
            401,
            &[("www-authenticate", &challenge)],
            br#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#.to_vec(),
        );
    }
    let manifest = manifest();
    let bottle = format!("/v2/homebrew/core/jq/blobs/sha256:{}", sha256(BOTTLE));
    let liar = format!("/v2/homebrew/core/liar/blobs/sha256:{}", sha256(BOTTLE));
    let by_digest = format!(
        "/v2/homebrew/core/jq/manifests/sha256:{}",
        sha256(manifest.as_bytes())
    );
    let octets = ("content-type", "application/octet-stream");
    match path.as_str() {
        p if p == bottle => reply(200, &[octets], BOTTLE.to_vec()),
        p if p == liar => reply(200, &[octets], LIE.to_vec()),
        p if p == by_digest => {
            let digest = format!("sha256:{}", sha256(manifest.as_bytes()));
            reply(
                200,
                &[
                    ("content-type", MANIFEST_TYPE),
                    ("docker-content-digest", &digest),
                ],
                manifest.into_bytes(),
            )
        }
        _ => reply(
            404,
            &[("content-type", "application/json")],
            br#"{"errors":[{"code":"BLOB_UNKNOWN","message":"blob unknown"}]}"#.to_vec(),
        ),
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
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    /// One name, `homebrew.test`: ghcr.io at its root, the API at `/api`, both upstreams the fake.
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
            name = "homebrew-api"
            type = "http"
            hosts = ["homebrew.test"]
            path_prefix = "/api"
            preset = "homebrew-api"
            upstream = "http://{upstream_address}/api"

            [[cache]]
            name = "homebrew"
            type = "oci"
            hosts = ["homebrew.test"]
            default_registry = "ghcr.io"
            [cache.registries."ghcr.io"]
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
        .await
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

    /// A `GET` as brew's curl sends it, with the fields given.
    async fn get(&self, target: &str, fields: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .uri(target)
            .header("host", "homebrew.test")
            .header(
                "user-agent",
                "Homebrew/7.0.19 (Linux; x86_64 Ubuntu 26.04) curl/8.18.0",
            );
        for (name, value) in fields {
            request = request.header(*name, *value);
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

    /// Waits until the upstream has seen `target` `count` times: a fetch commits after its body
    /// is served.
    async fn fetched(&self, target: &str, count: usize) {
        for _ in 0..200 {
            if self.upstream.count(target) == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.upstream.count(target), count, "{target}");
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
    aborted: bool,
}

/// `brew update` fetches `internal/packages.<tag>.jws.json` from `HOMEBREW_API_DOMAIN`, then
/// again with `--etag-compare`: the cache serves the signed file byte for byte, once fetched,
/// and answers the conditional request with a 304.
#[tokio::test]
async fn the_signed_api_file_is_served_untouched_and_revalidated_by_its_etag() {
    let cache = Cache::start().await;
    let first = cache.get(PACKAGES_PATH, &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, PACKAGES, "not a byte of a signed file changes");
    let etag = first
        .headers
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    cache.fetched(PACKAGES_PATH, 1).await;
    let again = cache.get(PACKAGES_PATH, &[]).await;
    assert_eq!((again.status, again.body.as_slice()), (200, PACKAGES));
    // Once the fetch has committed (a request joining it gets the whole body), the cache
    // answers brew's conditional request itself.
    let mut unchanged = 0;
    for _ in 0..200 {
        unchanged = cache
            .get(PACKAGES_PATH, &[("if-none-match", &etag)])
            .await
            .status;
        if unchanged == 304 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(unchanged, 304);
    assert_eq!(cache.upstream.count(PACKAGES_PATH), 1, "hits ask nothing");
    // Outside the API's files nothing is fetched.
    let analytics = cache.get("/api/analytics/install/30d.json", &[]).await;
    assert_eq!(analytics.status, 404);
    assert_eq!(cache.upstream.count("/api/analytics/install/30d.json"), 0);
    cache.stop().await;
}

/// With `HOMEBREW_ARTIFACT_DOMAIN` at the cache, brew asks for a bottle's manifest by the digest
/// the API names and for the bottle by its blob digest, at ghcr.io's own paths below the cache:
/// the default registry fetches them with ghcr.io's token, verifies each against its digest and
/// keeps it.
#[tokio::test]
async fn bottles_and_their_manifests_come_from_ghcr_verified_and_kept() {
    let cache = Cache::start().await;
    // A body that is not the bottle its digest names is never served whole, nor kept. (Asked
    // first: an anonymous registry's blobs are kept by digest alone, so once the real bottle is
    // kept, any repository's request for that digest is a hit.)
    let liar = format!("/v2/homebrew/core/liar/blobs/sha256:{}", sha256(BOTTLE));
    let lie = cache.get(&liar, &[]).await;
    assert!(
        lie.aborted || lie.status >= 500,
        "{} {:?}",
        lie.status,
        String::from_utf8_lossy(&lie.body)
    );
    assert_ne!(lie.body, LIE);
    let manifest = manifest();
    let manifest_path = format!(
        "/v2/homebrew/core/jq/manifests/sha256:{}",
        sha256(manifest.as_bytes())
    );
    let accept = [("accept", MANIFEST_TYPE)];
    let reply = cache.get(&manifest_path, &accept).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, manifest.as_bytes());
    assert_eq!(
        reply.headers.get("content-type").unwrap(),
        MANIFEST_TYPE,
        "brew reads the manifest as the registry typed it"
    );
    let bottle_path = format!("/v2/homebrew/core/jq/blobs/sha256:{}", sha256(BOTTLE));
    for _ in 0..2 {
        let reply = cache.get(&bottle_path, &[]).await;
        assert_eq!((reply.status, reply.body.as_slice()), (200, BOTTLE));
        cache.fetched(&bottle_path, 1).await;
    }
    let again = cache.get(&manifest_path, &accept).await;
    assert_eq!(again.body, manifest.as_bytes());
    // The manifest met the challenge; the bottle, of the same repository, used its token
    // straight away. Neither is asked again once kept.
    assert_eq!(
        cache.upstream.authorizations(&bottle_path),
        ["Bearer anonymous"]
    );
    assert_eq!(cache.upstream.count(&manifest_path), 2);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints the preset expanded.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/homebrew.toml"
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
        r#"upstream = ["https://formulae.brew.sh/api"]"#,
        r#"default_registry = "ghcr.io""#,
        r#"upstream = "https://ghcr.io""#,
        r#"redirect_hosts = ["pkg-containers.githubusercontent.com"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
