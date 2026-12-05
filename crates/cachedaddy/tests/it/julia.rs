//! Julia's package server protocol end to end, in process, through the binary's own path: the
//! `julia` preset of `http` under `/julia`, asked what Pkg asks of `JULIA_PKG_SERVER=<url>`
//! (`/registries`, then a registry, package and artifact tarball by tree hash, each with Pkg's
//! `Accept-Encoding: zstd, gzip` and `Julia-*` fields), against a fake on 127.0.0.1 inside the
//! test standing for a package server and its storage server. No other network.
#![cfg(all(feature = "proto-http", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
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

const REGISTRY_UUID: &str = "23338594-aafe-5451-b93e-139f81909106";
const OLD_REGISTRY: &str = "8c98d7e0d70b2d64781b4bfd36901523cdd0b2c7";
const NEW_REGISTRY: &str = "1f2b5c8d9e0a3b4c5d6e7f8091a2b3c4d5e6f708";
const PACKAGE: &str =
    "/package/7876af07-990d-54b4-ab0e-23690620f79a/0f2aa8e32d511f758a2ce49208181f7733a0936a";
const ARTIFACT: &str = "/artifact/4cf3bb3d8f9c2f6b5e1a1c4b6e9d0a7f3c2b1a09";

/// A tarball as storage serves it, gzip (any bytes do; these start as gzip does); its zstd
/// form, which a package server sends a client that names `zstd` in `Accept-Encoding`, starts
/// as zstd does.
fn gzip(path: &str) -> Vec<u8> {
    [b"\x1f\x8b\x08\x00".as_slice(), path.as_bytes()].concat()
}

fn zstd(path: &str) -> Vec<u8> {
    [b"\x28\xb5\x2f\xfd".as_slice(), path.as_bytes()].concat()
}

#[derive(Debug, Default)]
struct Upstream {
    /// The storage server's name for the redirects (`localhost:<port>`).
    storage: Mutex<String>,
    /// Whether `/registries` names the newer registry.
    updated: AtomicBool,
    /// Requests by host, target and `Accept-Encoding`.
    seen: Mutex<Vec<(String, String, String)>>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(_, t, _)| t == target).count()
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

/// A package server on `127.0.0.1` and its storage server on `localhost`, as they answer:
/// `/registries` a 302 to `/registries.conservative` on the same host, which lists the
/// registries; a tarball a 302 to storage, to its `.tar.zst` form when the request accepts
/// `zstd`; storage the tarball, or a 404 for a tree it does not have.
fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let host = request
        .headers()
        .get("host")
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let target = request.uri().path().to_owned();
    let coding = request
        .headers()
        .get("accept-encoding")
        .and_then(|coding| coding.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    state
        .seen
        .lock()
        .unwrap()
        .push((host.clone(), target.clone(), coding.clone()));
    let storage = state.storage.lock().unwrap().clone();
    if host == storage {
        let tarball = |path: &str| {
            [
                format!("/registry/{REGISTRY_UUID}/{OLD_REGISTRY}"),
                format!("/registry/{REGISTRY_UUID}/{NEW_REGISTRY}"),
                PACKAGE.to_owned(),
                ARTIFACT.to_owned(),
            ]
            .contains(&path.to_owned())
        };
        return match target.strip_suffix(".tar.zst") {
            Some(path) if tarball(path) => {
                reply(200, &[("content-type", "binary/octet-stream")], &zstd(path))
            }
            None if tarball(&target) => reply(
                200,
                &[("content-type", "binary/octet-stream")],
                &gzip(&target),
            ),
            _ => reply(
                404,
                &[("content-type", "application/xml")],
                b"<Error>NoSuchKey</Error>",
            ),
        };
    }
    match target.as_str() {
        "/registries" => reply(302, &[("location", "/registries.conservative")], b""),
        "/registries.conservative" => {
            let tree = if state.updated.load(Ordering::SeqCst) {
                NEW_REGISTRY
            } else {
                OLD_REGISTRY
            };
            let list = format!("/registry/{REGISTRY_UUID}/{tree}\n");
            reply(200, &[("content-type", "text/plain")], list.as_bytes())
        }
        path if ["/registry/", "/package/", "/artifact/"]
            .iter()
            .any(|kind| path.starts_with(kind)) =>
        {
            let form = if coding.contains("zstd") {
                ".tar.zst"
            } else {
                ""
            };
            let location = format!("http://{storage}{path}{form}");
            reply(302, &[("location", &location)], b"")
        }
        _ => reply(404, &[("content-type", "text/plain")], b"not found"),
    }
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
    *state.storage.lock().unwrap() = format!("localhost:{}", address.port());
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
    /// The preset at `/julia` on `cache.test`, its upstream the fake, `/registries` fresh for
    /// `ttl`.
    async fn start(ttl: &str) -> Self {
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
            name = "julia"
            type = "http"
            hosts = ["cache.test"]
            path_prefix = "/julia"
            preset = "julia"
            upstream = "http://{upstream_address}"
            ttl = "{ttl}"
            # The test's storage server is on loopback, which a redirect reaches only when
            # allowed.
            fetch = {{ redirect_hosts = ["localhost"], redirect_private = ["127.0.0.0/8", "::1"] }}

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

    /// A request as Pkg sends it to a package server: its `Julia-*` fields, and for a tarball
    /// `Accept-Encoding: zstd, gzip`.
    async fn ask(&self, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(Method::GET)
            .uri(target)
            .header("host", "cache.test")
            .header("user-agent", "Pkg.jl (https://github.com/JuliaLang/Pkg.jl)")
            .header("julia-pkg-protocol", "1.0")
            .header("julia-pkg-server", "http://cache.test/julia")
            .header("julia-version", "1.12.2")
            .header("julia-ci-variables", "CI=t");
        if !target.contains("/registries") {
            request = request.header("accept-encoding", "zstd, gzip");
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::new())).unwrap())
            .await
            .unwrap();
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

/// What `Pkg.add` asks: `/registries`, then the registry it names, a package and an artifact,
/// each by tree hash. The cache follows the package server's redirects, stores the gzip
/// tarballs (the form every Pkg reads; Pkg tells the format by its first bytes), serves them
/// unchanged though Pkg accepts zstd, and asks nothing upstream once warm.
#[tokio::test]
async fn pkg_reads_the_registry_packages_and_artifacts_through_the_cache() {
    let cache = Cache::start("1m").await;
    let registry = format!("/registry/{REGISTRY_UUID}/{OLD_REGISTRY}");
    let mut asked = Vec::new();
    for round in ["cold", "warm"] {
        let list = cache.ask("/julia/registries").await;
        assert_eq!(list.status, 200, "{round} /registries");
        assert_eq!(
            String::from_utf8_lossy(&list.body),
            format!("{registry}\n"),
            "{round}: the redirect followed, the list as the server sent it"
        );
        for path in [registry.as_str(), PACKAGE, ARTIFACT] {
            let reply = cache.ask(&format!("/julia{path}")).await;
            assert_eq!(reply.status, 200, "{round} {path}");
            assert_eq!(
                reply.body,
                gzip(path),
                "{round} {path}: storage's gzip tarball"
            );
            assert_eq!(
                reply.headers.get("content-encoding"),
                None,
                "{round} {path}"
            );
        }
        cache.fetcher.idle().await;
        asked.push(cache.upstream.seen.lock().unwrap().len());
    }
    assert_eq!(asked[0], asked[1], "warm hits ask nothing upstream");
    for path in [registry.as_str(), PACKAGE, ARTIFACT] {
        assert_eq!(
            cache.upstream.count(path),
            2,
            "{path}: the server and storage, once each"
        );
        assert_eq!(
            cache.upstream.count(&format!("{path}.tar.zst")),
            0,
            "{path}"
        );
    }
    let seen = cache.upstream.seen.lock().unwrap().clone();
    assert!(
        seen.iter().all(|(_, _, coding)| !coding.contains("zstd")),
        "the cache never asks for zstd: {seen:?}"
    );
    cache.stop().await;
}

/// `/registries` is fresh for its TTL, then asked again: a registry update reaches clients.
#[tokio::test]
async fn a_registry_update_is_served_once_the_list_is_stale() {
    let cache = Cache::start("1s").await;
    let old = format!("/registry/{REGISTRY_UUID}/{OLD_REGISTRY}\n");
    let new = format!("/registry/{REGISTRY_UUID}/{NEW_REGISTRY}\n");
    assert_eq!(
        String::from_utf8_lossy(&cache.ask("/julia/registries").await.body),
        old
    );
    cache.upstream.updated.store(true, Ordering::SeqCst);
    assert_eq!(
        String::from_utf8_lossy(&cache.ask("/julia/registries").await.body),
        old,
        "fresh: served from the cache"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut body = String::new();
    // A stale copy may be served once while it is revalidated.
    for _ in 0..20 {
        body = String::from_utf8_lossy(&cache.ask("/julia/registries").await.body).into_owned();
        if body == new {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(body, new, "stale: asked again, the new registry named");
    let tarball = cache
        .ask(&format!("/julia/registry/{REGISTRY_UUID}/{NEW_REGISTRY}"))
        .await;
    assert_eq!(tarball.status, 200);
    cache.stop().await;
}

/// A tree storage does not have is a 404 to the client; a path outside the protocol is never
/// asked upstream, and a query is refused.
#[tokio::test]
async fn a_missing_tree_is_not_found_and_other_paths_are_not_fetched() {
    let cache = Cache::start("1m").await;
    let missing = "/artifact/0000000000000000000000000000000000000000";
    assert_eq!(cache.ask(&format!("/julia{missing}")).await.status, 404);
    for path in [
        "/julia/meta",
        "/julia/package/x/y",
        "/julia/artifact/abc.tar.gz",
    ] {
        assert_eq!(cache.ask(path).await.status, 404, "{path}");
    }
    assert_eq!(
        cache.ask(&format!("/julia{ARTIFACT}?x=1")).await.status,
        400
    );
    cache.fetcher.idle().await;
    assert_eq!(cache.upstream.count(missing), 2, "the server, then storage");
    for path in ["/meta", "/package/x/y", "/artifact/abc.tar.gz", ARTIFACT] {
        assert_eq!(cache.upstream.count(path), 0, "{path}");
    }
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints the preset expanded.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/julia.toml"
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
        r#"preset = "julia""#,
        r#"upstream = ["https://pkg.julialang.org"]"#,
        r#"path = "/artifact/{sha}""#,
        r#"query = "refuse""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
