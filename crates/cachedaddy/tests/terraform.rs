//! The `terraform` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake registry on 127.0.0.1 inside
//! the test that answers the provider and module registry protocols as the public registries
//! do (a module's download step as a 204 with `X-Terraform-Get`, or a 200 with a JSON
//! `location`). No other network.
#![cfg(all(
    feature = "proto-terraform",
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
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};

/// The packages the fake registry serves: zip archives in life; any bytes do here.
const LINUX: &[u8] = b"terraform-provider-null 1.0.0 for linux_amd64\n";
const DARWIN: &[u8] = b"terraform-provider-null 1.0.0 for darwin_arm64\n";
const WINDOWS: &[u8] = b"terraform-provider-null 1.0.0 for windows_amd64\n";
const ARCHIVE: &[u8] = b"acme/net/aws 1.0.0, a tar.gz in life\n";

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

#[derive(Debug, Clone)]
struct Seen {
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

    fn count(&self, target: &str) -> usize {
        self.requests(target).len()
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

const JSON: (&str, &str) = ("content-type", "application/json");

/// A provider version's download document, as registry.terraform.io writes one.
fn download(host: &str, kind: &str, os: &str, arch: &str, shasum: &str) -> Vec<u8> {
    let file = format!("terraform-provider-{kind}_1.0.0_{os}_{arch}.zip");
    json!({
        "protocols": ["5.0"],
        "os": os,
        "arch": arch,
        "filename": file,
        "download_url": format!("http://{host}/files/{kind}/{file}"),
        "shasums_url": format!("http://{host}/files/{kind}/terraform-provider-{kind}_1.0.0_SHA256SUMS"),
        "shasums_signature_url": format!("http://{host}/files/{kind}/terraform-provider-{kind}_1.0.0_SHA256SUMS.sig"),
        "shasum": shasum,
        "signing_keys": {"gpg_public_keys": [{"key_id": "34365D9472D7468F"}]}
    })
    .to_string()
    .into_bytes()
}

fn sums() -> String {
    format!(
        "{}  terraform-provider-null_1.0.0_darwin_arm64.zip\n\
         {}  terraform-provider-null_1.0.0_linux_amd64.zip\n\
         {}  terraform-provider-null_1.0.0_windows_amd64.zip\n\
         0000000000000000000000000000000000000000000000000000000000000000  terraform-provider-null_1.0.0_manifest.json\n",
        sha256(DARWIN),
        sha256(LINUX),
        sha256(WINDOWS)
    )
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    state.seen.lock().unwrap().push(Seen {
        target: target.clone(),
        headers: request.headers().clone(),
    });
    let host = request.headers().get("host").unwrap().to_str().unwrap();
    let zip = ("content-type", "application/zip");
    match target.as_str() {
        "/v1/providers/hashicorp/null/versions" => reply(
            200,
            &[JSON],
            br#"{"id":"hashicorp/null","versions":[{"version":"1.0.0","protocols":["5.0"],
                "platforms":[{"os":"linux","arch":"amd64"},{"os":"darwin","arch":"arm64"},
                {"os":"windows","arch":"amd64"}]}],"warnings":null}"#
                .to_vec(),
        ),
        "/v1/providers/hashicorp/null/1.0.0/download/linux/amd64" => reply(
            200,
            &[JSON],
            download(host, "null", "linux", "amd64", &sha256(LINUX)),
        ),
        "/v1/providers/hashicorp/null/1.0.0/download/darwin/arm64" => reply(
            200,
            &[JSON],
            download(host, "null", "darwin", "arm64", &sha256(DARWIN)),
        ),
        // The registry names a SHA-256 the package's bytes do not have.
        "/v1/providers/hashicorp/null/1.0.0/download/windows/amd64" => reply(
            200,
            &[JSON],
            download(host, "null", "windows", "amd64", &sha256(b"other bytes")),
        ),
        "/files/null/terraform-provider-null_1.0.0_SHA256SUMS" => {
            reply(200, &[("content-type", "text/plain")], sums().into_bytes())
        }
        "/files/null/terraform-provider-null_1.0.0_linux_amd64.zip" => {
            reply(200, &[zip], LINUX.to_vec())
        }
        "/files/null/terraform-provider-null_1.0.0_darwin_arm64.zip" => {
            reply(200, &[zip], DARWIN.to_vec())
        }
        "/files/null/terraform-provider-null_1.0.0_windows_amd64.zip" => {
            reply(200, &[zip], WINDOWS.to_vec())
        }
        // A provider published for Apple silicon only: no linux_amd64 document.
        "/v1/providers/acme/maconly/versions" => reply(
            200,
            &[JSON],
            br#"{"versions":[{"version":"1.0.0","platforms":[{"os":"darwin","arch":"arm64"}]}]}"#
                .to_vec(),
        ),
        "/v1/modules/acme/net/aws/versions" => reply(
            200,
            &[JSON],
            br#"{"modules":[{"versions":[{"version":"1.0.0"}]}]}"#.to_vec(),
        ),
        // registry.terraform.io's form: a 204 and the field.
        "/v1/modules/acme/net/aws/1.0.0/download" => reply(
            204,
            &[(
                "x-terraform-get",
                "./net-1.0.0.tar.gz//modules/vpc?archive=tar.gz",
            )],
            Vec::new(),
        ),
        "/v1/modules/acme/net/aws/1.0.0/net-1.0.0.tar.gz" => reply(
            200,
            &[("content-type", "application/gzip")],
            ARCHIVE.to_vec(),
        ),
        // registry.opentofu.org's form: a 200 and a JSON body.
        "/v1/modules/acme/git/aws/1.0.0/download" => reply(
            200,
            &[("content-type", "application/octet-stream")],
            br#"{"location": "git::https://github.com/acme/terraform-aws-git?ref=v1.0.0"}"#
                .to_vec(),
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
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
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

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

/// The cache's URL as the clients reach it in these tests.
const BASE: &str = "http://terraform.test/terraform";

impl Cache {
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
            name = "terraform"
            type = "terraform"
            hosts = ["terraform.test"]
            path_prefix = "/terraform"
            git = {{ "github.com" = "/github" }}
            fetch = {{ headers = {{ authorization = "Bearer registry-token" }} }}

            [[cache.registry]]
            host = "registry.test"
            providers = "http://{upstream_address}/v1/providers/"
            modules = "http://{upstream_address}/v1/modules/"
            credentials = true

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

    /// A `GET` as the CLIs send it, with a credential the CLI configuration may hold for the
    /// cache's host.
    async fn get(&self, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .uri(format!("/terraform{target}"))
            .header("host", "terraform.test")
            .header("user-agent", "Terraform/1.14.0")
            .header("authorization", "Bearer client-token")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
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

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

const NULL: &str = "/providers/registry.test/hashicorp/null";

#[tokio::test]
async fn the_mirror_documents_come_from_the_registry_and_packages_are_verified() {
    let cache = Cache::start().await;

    // index.json, from the version listing: fetched once with the cache's credentials.
    for _ in 0..2 {
        let index = cache.get(&format!("{NULL}/index.json")).await;
        assert_eq!(index.status, 200, "{}", index.text());
        assert_eq!(index.header("content-type"), "application/json");
        assert_eq!(index.json(), json!({"versions": {"1.0.0": {}}}));
    }
    let listing = cache
        .upstream
        .requests("/v1/providers/hashicorp/null/versions");
    assert_eq!(listing.len(), 1);
    assert_eq!(
        listing[0].headers.get("authorization").unwrap(),
        "Bearer registry-token",
        "the registry gets the cache's credentials, never the client's"
    );

    // <version>.json, from the checksum file the linux_amd64 document names.
    let version = cache.get(&format!("{NULL}/1.0.0.json")).await;
    assert_eq!(version.status, 200, "{}", version.text());
    assert_eq!(version.header("content-type"), "application/json");
    let archives = version.json()["archives"].clone();
    assert_eq!(archives.as_object().unwrap().len(), 3, "{archives}");
    assert_eq!(
        archives["linux_amd64"],
        json!({
            "url": "1.0.0/terraform-provider-null_1.0.0_linux_amd64.zip",
            "hashes": [format!("zh:{}", sha256(LINUX))]
        })
    );
    assert_eq!(
        cache.get(&format!("{NULL}/1.0.0.json")).await.body,
        version.body
    );
    assert_eq!(
        cache
            .upstream
            .count("/v1/providers/hashicorp/null/1.0.0/download/linux/amd64"),
        1
    );
    let sums = cache
        .upstream
        .requests("/files/null/terraform-provider-null_1.0.0_SHA256SUMS");
    assert_eq!(sums.len(), 1);
    assert!(
        sums[0].headers.get("authorization").is_none(),
        "a download host gets no credentials"
    );

    // A package at the link the document gives, relative to it: fetched once, then a hit.
    for _ in 0..2 {
        let package = cache
            .get(&format!(
                "{NULL}/1.0.0/terraform-provider-null_1.0.0_linux_amd64.zip"
            ))
            .await;
        assert_eq!(package.status, 200, "{}", package.text());
        assert_eq!(package.body, LINUX);
    }
    assert_eq!(
        cache
            .upstream
            .count("/files/null/terraform-provider-null_1.0.0_linux_amd64.zip"),
        1
    );
    // The linux_amd64 document served both: still asked once.
    assert_eq!(
        cache
            .upstream
            .count("/v1/providers/hashicorp/null/1.0.0/download/linux/amd64"),
        1
    );

    // A package whose bytes are not what its document names is never served whole or kept.
    for _ in 0..2 {
        let lie = cache
            .get(&format!(
                "{NULL}/1.0.0/terraform-provider-null_1.0.0_windows_amd64.zip"
            ))
            .await;
        assert!(
            lie.aborted || lie.status >= 500,
            "{} {}",
            lie.status,
            lie.text()
        );
    }
    assert_eq!(
        cache
            .upstream
            .count("/files/null/terraform-provider-null_1.0.0_windows_amd64.zip"),
        2
    );

    // A platform nobody published, and a provider the registry does not have.
    let missing = cache
        .get(&format!(
            "{NULL}/1.0.0/terraform-provider-null_1.0.0_plan9_amd64.zip"
        ))
        .await;
    assert_eq!(missing.status, 404);
    let unknown = cache
        .get("/providers/registry.test/hashicorp/nothing/index.json")
        .await;
    assert_eq!(unknown.status, 404);
    cache.stop().await;
}

#[tokio::test]
async fn parallel_cold_installs_fetch_each_object_once() {
    let cache = Arc::new(Cache::start().await);
    let package = format!("{NULL}/1.0.0/terraform-provider-null_1.0.0_darwin_arm64.zip");
    let mut installs = Vec::new();
    for _ in 0..16 {
        let cache = Arc::clone(&cache);
        let package = package.clone();
        installs.push(tokio::spawn(async move {
            let index = cache.get(&format!("{NULL}/index.json")).await;
            assert_eq!(index.status, 200);
            let version = cache.get(&format!("{NULL}/1.0.0.json")).await;
            assert_eq!(version.status, 200, "{}", version.text());
            let zip = cache.get(&package).await;
            assert_eq!(zip.status, 200, "{}", zip.text());
            assert_eq!(zip.body, DARWIN);
        }));
    }
    for install in installs {
        install.await.unwrap();
    }
    for target in [
        "/v1/providers/hashicorp/null/versions",
        "/v1/providers/hashicorp/null/1.0.0/download/linux/amd64",
        "/v1/providers/hashicorp/null/1.0.0/download/darwin/arm64",
        "/files/null/terraform-provider-null_1.0.0_SHA256SUMS",
        "/files/null/terraform-provider-null_1.0.0_darwin_arm64.zip",
    ] {
        assert_eq!(cache.upstream.count(target), 1, "{target}");
    }
    Arc::into_inner(cache).unwrap().stop().await;
}

#[tokio::test]
async fn a_provider_without_linux_amd64_lists_its_platforms_without_hashes() {
    let cache = Cache::start().await;
    let version = cache
        .get("/providers/registry.test/acme/maconly/1.0.0.json")
        .await;
    assert_eq!(version.status, 200, "{}", version.text());
    assert_eq!(
        version.json(),
        json!({"archives": {"darwin_arm64": {
            "url": "1.0.0/terraform-provider-maconly_1.0.0_darwin_arm64.zip"
        }}})
    );
    cache.stop().await;
}

const NET: &str = "/modules/registry.test/acme/net/aws";

#[tokio::test]
async fn module_locations_point_at_the_cache() {
    let cache = Cache::start().await;
    let versions = cache.get(&format!("{NET}/versions")).await;
    assert_eq!(versions.status, 200, "{}", versions.text());
    assert_eq!(
        versions.json(),
        json!({"modules": [{"versions": [{"version": "1.0.0"}]}]})
    );

    // The 204 with its field becomes a 200 carrying the location twice, as both CLIs read it.
    let original = "./net-1.0.0.tar.gz//modules/vpc?archive=tar.gz";
    let hash = &sha256(original.as_bytes())[..16];
    let link =
        format!("{BASE}{NET}/1.0.0/archive/{hash}/net-1.0.0.tar.gz//modules/vpc?archive=tar.gz");
    for _ in 0..2 {
        let step = cache.get(&format!("{NET}/1.0.0/download")).await;
        assert_eq!(step.status, 200, "{}", step.text());
        assert_eq!(step.header("x-terraform-get"), link);
        assert_eq!(step.header("content-type"), "application/json");
        assert_eq!(step.json(), json!({ "location": link }));
    }
    assert_eq!(
        cache
            .upstream
            .count("/v1/modules/acme/net/aws/1.0.0/download"),
        1
    );

    // The archive, as go-getter asks for it: the subdirectory and `archive=` taken off.
    let target = format!("{NET}/1.0.0/archive/{hash}/net-1.0.0.tar.gz");
    for _ in 0..2 {
        let archive = cache.get(&target).await;
        assert_eq!(archive.status, 200, "{}", archive.text());
        assert_eq!(archive.body, ARCHIVE);
    }
    let fetched = cache
        .upstream
        .requests("/v1/modules/acme/net/aws/1.0.0/net-1.0.0.tar.gz");
    assert_eq!(fetched.len(), 1);
    assert_eq!(
        fetched[0].headers.get("authorization").unwrap(),
        "Bearer registry-token",
        "an archive below the registry's own API is the registry's"
    );
    let stale = cache
        .get(&format!(
            "{NET}/1.0.0/archive/0000000000000000/net-1.0.0.tar.gz"
        ))
        .await;
    assert_eq!(stale.status, 404);

    // OpenTofu's registry form, a git source: pointed at the git cache on the same origin.
    let git = cache
        .get("/modules/registry.test/acme/git/aws/1.0.0/download")
        .await;
    assert_eq!(git.status, 200, "{}", git.text());
    assert_eq!(
        git.json()["location"],
        "git::http://terraform.test/github/acme/terraform-aws-git?ref=v1.0.0"
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/terraform.toml"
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
        r#"host = "registry.terraform.io""#,
        r#"providers = "https://registry.terraform.io/v1/providers""#,
        r#"download_hosts = ["releases.hashicorp.com", "github.com"]"#,
        r#"host = "registry.opentofu.org""#,
        r#"providers = "https://registry.example.com/api/v1/providers""#,
        "credentials = true",
        r#""github.com" = "/github""#,
        r#"index_ttl = "10m""#,
        r#"version_ttl = "1d""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
