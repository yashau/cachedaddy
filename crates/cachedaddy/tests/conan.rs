//! The `conan` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch
//! directory), the fetcher and the server; against a fake Conan remote on 127.0.0.1 inside the
//! test, which names each file's digests as Artifactory does. No other network.
#![cfg(all(feature = "proto-conan", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::fmt::Write as _;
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
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

/// zlib 1.3.1's recipe, with a stand-in `conanfile.py`: the manifest names it by its MD5, and the
/// revision is the manifest's summary.
const RECIPE: &str = "/v2/conans/zlib/1.3.1/_/_";
const RREV: &str = "8c510b6a57e22ec9c8ffee84d2b8b9d0";
/// A revision the manifest below does not sum to.
const WRONG_REV: &str = "b8bc2603263cf7eccbd6e17e66b0ed76";
const MANIFEST: &str = "1765284693\n\
    conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n\
    conanfile.py: d8f6b8fddcd38992880dbea5b45427d4\n\
    export_source/patches/1.3.1/0001-fix-cmake.patch: 258ad7382f40ea5933cd48a5501f843d\n";
/// zlib 1.3.1's real recipe revision and manifest, which name its real `conanfile.py`, not the
/// stand-in a remote without digest fields serves under it.
const REAL_REV: &str = "cac0f6daea041b0ccf42934163defb20";
const REAL_MANIFEST: &str = "1765284693\n\
    conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n\
    conanfile.py: 373b2b3b570caa67d7fcce21b9d484c1\n\
    export_source/patches/1.3.1/0001-fix-cmake.patch: 258ad7382f40ea5933cd48a5501f843d\n";
const CONANFILE: &[u8] = b"from conan import ConanFile\n\nclass ZlibConan(ConanFile):\n    pass\n";
const PACKAGE: &str = "c81087b06d1a5beef0ad711fc32d45f7a425a8f3";
const PREV: &str = "d3a7706ae25c74b78bafbb0b63cb5dcf";
const TGZ: &[u8] = b"\x1f\x8bconan_package.tgz, a gzipped tar of include/zlib.h and lib/libz.a";

fn package_path() -> String {
    format!("{RECIPE}/revisions/{RREV}/packages/{PACKAGE}/revisions/{PREV}/files")
}

fn sha256_hex(body: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(body) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

// ---------------------------------------------------------------------------------------------
// The fake remote, under /up.

#[derive(Debug, Default)]
struct FakeRemote {
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl FakeRemote {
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

/// A file as Artifactory serves it, with its SHA-256 named (`sha256` given, else its own).
fn file(
    content_type: &str,
    body: &'static [u8],
    sha256: Option<&str>,
) -> http::Response<Full<Bytes>> {
    let digest = sha256.map_or_else(|| sha256_hex(body), str::to_owned);
    reply(
        200,
        &[
            ("content-type", content_type),
            ("x-checksum-sha256", &digest),
        ],
        body,
    )
}

async fn answer(
    state: Arc<FakeRemote>,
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
    let json = [("content-type", "application/json")];
    let Some(path) = target.strip_prefix("/up") else {
        return reply(404, &[], "");
    };
    let package = package_path();
    if path == format!("{RECIPE}/latest") {
        reply(
            200,
            &json,
            format!(r#"{{"revision":"{RREV}","time":"2025-12-09T12:51:39.337+0000"}}"#),
        )
    } else if path == format!("{RECIPE}/revisions/{RREV}/files") {
        reply(
            200,
            &json,
            r#"{"files":{"conanfile.py":{},"conanmanifest.txt":{},"conan_export.tgz":{}}}"#,
        )
    } else if path == format!("{RECIPE}/revisions/{RREV}/files/conanmanifest.txt")
        || path == format!("{RECIPE}/revisions/{WRONG_REV}/files/conanmanifest.txt")
    {
        file("text/plain", MANIFEST.as_bytes(), None)
    } else if path == format!("{RECIPE}/revisions/{RREV}/files/conanfile.py") {
        file("text/x-python", CONANFILE, None)
    } else if path == format!("{RECIPE}/revisions/{REAL_REV}/files/conanmanifest.txt") {
        reply(200, &[("content-type", "text/plain")], REAL_MANIFEST)
    } else if path == format!("{RECIPE}/revisions/{REAL_REV}/files/conanfile.py") {
        // As a remote that names no digest serves it: nothing but the manifest to check it by.
        reply(200, &[("content-type", "text/x-python")], CONANFILE)
    } else if path == format!("{RECIPE}/revisions/{RREV}/files/conan_export.tgz") {
        // A digest the body does not have: corrupted on its way.
        file(
            "application/x-gzip",
            TGZ,
            Some(&sha256_hex(b"something else")),
        )
    } else if path == format!("{package}/conan_package.tgz") {
        // Slow enough that parallel clients all arrive while it is in flight.
        tokio::time::sleep(Duration::from_millis(200)).await;
        file("application/x-gzip", TGZ, None)
    } else if path == "/v2/conans/search?q=zlib%2F%2A" {
        reply(200, &json, r#"{"results":["zlib/1.3.1@_/_"]}"#)
    } else {
        reply(
            404,
            &json,
            r#"{"errors":[{"status":404,"message":"Not Found"}]}"#,
        )
    }
}

async fn start_remote() -> (SocketAddr, Arc<FakeRemote>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRemote::default());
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
    remote: Arc<FakeRemote>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        let (upstream, remote) = start_remote().await;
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
            name = "conan"
            type = "conan"
            hosts = ["conan.test"]
            path_prefix = "/conan"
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
            remote,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as the Conan client sends it.
    async fn send(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let mut all = vec![
            (
                "user-agent",
                "Conan/2.34.0 (Python 3.14.4) python-requests/2.32.5",
            ),
            (
                "x-client-anonymous-id",
                "0123456789abcdef0123456789abcdef01234567",
            ),
        ];
        all.extend_from_slice(headers);
        send(self.address, method, &format!("/conan{target}"), &all).await
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target, &[]).await
    }

    fn upstream(&self, target: &str) -> usize {
        self.remote.requests(&format!("/up{target}"))
    }

    async fn stored(&self, key: &str) -> bool {
        self.fetcher.idle().await;
        let key = EntryKey {
            cache: CacheName::new("conan").unwrap(),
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

async fn send(address: SocketAddr, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = http::Request::builder()
        .method(method)
        .uri(target)
        .header("host", "conan.test");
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
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn ping_claims_revisions_and_asks_nothing_upstream() {
    let cache = Cache::start().await;
    let ping = cache.get("/v1/ping").await;
    assert_eq!(ping.status, 200, "{ping:?}");
    assert_eq!(ping.header("x-conan-server-capabilities"), "revisions");
    assert_eq!(cache.remote.total(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn a_recipe_is_fetched_once_and_served_from_the_cache_after() {
    let cache = Cache::start().await;
    let latest = cache.get(&format!("{RECIPE}/latest")).await;
    assert_eq!(latest.status, 200, "{latest:?}");
    // Conan refuses JSON served as anything but `application/json`.
    assert_eq!(latest.header("content-type"), "application/json");
    assert!(String::from_utf8_lossy(&latest.body).contains(RREV));
    let files = cache.get(&format!("{RECIPE}/revisions/{RREV}/files")).await;
    assert_eq!(files.status, 200, "{files:?}");
    let manifest_path = format!("{RECIPE}/revisions/{RREV}/files/conanmanifest.txt");
    let manifest = cache.get(&manifest_path).await;
    assert_eq!(
        (manifest.status, manifest.body.as_slice()),
        (200, MANIFEST.as_bytes())
    );
    let conanfile_path = format!("{RECIPE}/revisions/{RREV}/files/conanfile.py");
    let conanfile = cache.get(&conanfile_path).await;
    assert_eq!(
        (conanfile.status, conanfile.body.as_slice()),
        (200, CONANFILE)
    );
    assert!(!conanfile.aborted);
    assert!(
        cache
            .stored(&format!("{manifest_path}#base=http://conan.test/conan"))
            .await
    );
    assert!(cache.stored(&conanfile_path).await);

    let total = cache.remote.total();
    for path in [&manifest_path, &conanfile_path] {
        let warm = cache.get(path).await;
        assert_eq!(warm.status, 200, "{path}: {warm:?}");
        assert_eq!(warm.header("cache-control"), "max-age=31536000, immutable");
    }
    let warm = cache.get(&format!("{RECIPE}/latest")).await;
    assert_eq!((warm.status, warm.body), (200, latest.body));
    assert_eq!(cache.remote.total(), total, "a warm request asked upstream");
    // The client's own fields never went upstream.
    let leaked = cache
        .remote
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|(_, headers)| headers.contains_key("x-client-anonymous-id"));
    assert!(!leaked, "a client's own field went upstream");
    cache.stop().await;
}

#[tokio::test]
async fn a_manifest_that_is_not_its_revisions_is_refused_and_never_kept() {
    let cache = Cache::start().await;
    let path = format!("{RECIPE}/revisions/{WRONG_REV}/files/conanmanifest.txt");
    let refused = cache.get(&path).await;
    assert_eq!(refused.status, 502, "{refused:?}");
    assert!(
        !cache
            .stored(&format!("{path}#base=http://conan.test/conan"))
            .await
    );
    let again = cache.get(&path).await;
    assert_eq!(again.status, 502, "{again:?}");
    assert_eq!(cache.upstream(&path), 2);
    cache.stop().await;
}

#[tokio::test]
async fn a_file_unlike_its_named_digest_is_cut_short_and_never_kept() {
    let cache = Cache::start().await;
    let path = format!("{RECIPE}/revisions/{RREV}/files/conan_export.tgz");
    let reply = cache.get(&path).await;
    assert!(reply.aborted || reply.status >= 500, "{reply:?}");
    assert!(!cache.stored(&path).await);
    cache.stop().await;
}

#[tokio::test]
async fn a_file_unlike_its_manifests_md5_is_cut_short_and_never_kept_without_digest_fields() {
    let cache = Cache::start().await;
    let path = format!("{RECIPE}/revisions/{REAL_REV}/files/conanfile.py");
    let reply = cache.get(&path).await;
    assert!(reply.aborted || reply.status >= 500, "{reply:?}");
    assert!(!cache.stored(&path).await);
    // The manifest was fetched beside it, through the cache, and kept: it is the revision's.
    let manifest = format!("{RECIPE}/revisions/{REAL_REV}/files/conanmanifest.txt");
    assert_eq!(cache.upstream(&manifest), 1);
    let kept = cache.get(&manifest).await;
    assert_eq!(kept.body.as_slice(), REAL_MANIFEST.as_bytes());
    assert_eq!(cache.upstream(&manifest), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_package_is_fetched_once_for_sixteen_clients() {
    let cache = Cache::start().await;
    let path = format!("{}/conan_package.tgz", package_path());
    let target = format!("/conan{path}");
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let address = cache.address;
        let target = target.clone();
        tasks.spawn(async move {
            send(
                address,
                "GET",
                &target,
                &[("accept-encoding", "gzip, zstd")],
            )
            .await
        });
    }
    for reply in tasks.join_all().await {
        assert_eq!((reply.status, reply.body.as_slice()), (200, TGZ));
        assert!(!reply.aborted);
        // Never coded: Conan checks a file's length against `Content-Length`.
        assert_eq!(reply.header("content-encoding"), "");
    }
    assert_eq!(cache.upstream(&path), 1);
    // Nor asked for coded: the remote's digests name the bytes as they are.
    let asked: Vec<String> = cache
        .remote
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, headers)| {
            let value = headers.get("accept-encoding");
            value.map_or_else(String::new, |v| v.to_str().unwrap_or_default().to_owned())
        })
        .collect();
    assert_eq!(asked, ["identity"]);
    cache.stop().await;
}

#[tokio::test]
async fn two_spellings_of_a_search_are_one_entry() {
    let cache = Cache::start().await;
    for query in ["q=zlib%2F%2A", "q=zlib/*&unknown=1"] {
        let search = cache.get(&format!("/v2/conans/search?{query}")).await;
        assert_eq!(search.status, 200, "{query}: {search:?}");
        assert!(String::from_utf8_lossy(&search.body).contains("zlib/1.3.1@_/_"));
    }
    assert_eq!(cache.upstream("/v2/conans/search?q=zlib%2F%2A"), 1);
    assert_eq!(cache.remote.total(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn a_login_gets_its_token_back_writes_are_405_and_unknown_paths_404() {
    let cache = Cache::start().await;
    // `ci:t0ken`.
    let login = cache
        .send(
            "GET",
            "/v2/users/authenticate",
            &[("authorization", "Basic Y2k6dDBrZW4=")],
        )
        .await;
    assert_eq!((login.status, login.body.as_slice()), (200, &b"t0ken"[..]));
    assert_eq!(login.header("cache-control"), "no-store");
    let anonymous = cache.get("/v2/users/authenticate").await;
    assert_eq!(anonymous.status, 401, "{anonymous:?}");
    let upload = cache
        .send(
            "PUT",
            &format!("{RECIPE}/revisions/{RREV}/files/conanfile.py"),
            &[],
        )
        .await;
    assert_eq!(upload.status, 405, "{upload:?}");
    for path in [
        "/v2/conans/zlib/1.3.1/_/_",
        "/v1/conans/zlib/1.3.1/_/_/download_urls",
        "/v2/ping",
    ] {
        let missing = cache.get(path).await;
        assert_eq!(missing.status, 404, "{path}: {missing:?}");
    }
    assert_eq!(cache.remote.total(), 0, "a refused request asked upstream");
    let gone = cache.get("/v2/conans/nothing/1.0/_/_/latest").await;
    assert_eq!(gone.status, 404, "{gone:?}");
    assert_eq!(cache.upstream("/v2/conans/nothing/1.0/_/_/latest"), 1);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default and no
/// secret.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/conan.toml"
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
        r#"upstream = "https://center2.conan.io""#,
        r#"list_ttl = "5m""#,
        r#"files_ttl = "1d""#,
        r#"negative_ttl = "1m""#,
        r#"upstream = "https://artifactory.example.org/artifactory/api/conan/conan-local""#,
        r#"list_ttl = "1m""#,
        r#"authorization = "<redacted>""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
    assert!(!stdout.contains("set from the environment"), "{stdout}");
}
