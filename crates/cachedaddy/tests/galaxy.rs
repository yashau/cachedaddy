//! The `galaxy` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake Galaxy server on 127.0.0.1
//! inside the test. No other network. The requests are `ansible-galaxy collection install`'s:
//! the API root, a collection's versions page by page (the first by the short path, which the
//! server redirects, the next by the link it gave), one version's document, then the artefact by
//! its `download_url`, which the server redirects to its storage.
#![cfg(all(feature = "proto-galaxy", feature = "blob-fs", feature = "meta-redb"))]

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
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

const INDEX: &str = "/api/v3/plugin/ansible/content/published/collections/index";
const ARTIFACTS: &str = "/api/v3/plugin/ansible/content/published/collections/artifacts";

const DEMO: &[u8] = b"\x1f\x8b\x08 example-demo-1.0.0, a collection";
const BAD: &[u8] = b"\x1f\x8b\x08 example-bad-1.0.0, not what its version says";
const LONE: &[u8] = b"\x1f\x8b\x08 example-lone-1.0.0, a version without a document";
/// `example.fresh`'s versions and when each was created: 0.9.0 and 1.0.0 long ago, 2.0.0 in the
/// future, so any minimum release age holds it. Each artefact's bytes are its file's name.
const FRESH: [(&str, &str); 3] = [
    ("0.9.0", "2020-01-01T00:00:00.000000Z"),
    ("1.0.0", "2021-01-01T00:00:00.000000Z"),
    ("2.0.0", "2099-01-01T00:00:00.000000Z"),
];

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            write!(out, "{b:02x}").unwrap();
            out
        })
}

// ---------------------------------------------------------------------------------------------
// The fake Galaxy server.

#[derive(Debug, Default)]
struct FakeGalaxy {
    /// Every request's target, path and query.
    seen: Mutex<Vec<String>>,
    /// Its own origin, `http://localhost:<port>`, which its documents' absolute links name.
    origin: Mutex<String>,
}

impl FakeGalaxy {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| *seen == target)
            .count()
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

fn json_reply(value: &Value) -> http::Response<Full<Bytes>> {
    reply(
        200,
        &[("content-type", "application/json")],
        serde_json::to_vec(value).unwrap(),
    )
}

/// One version's document, as galaxy.ansible.com writes it: `href` a path on its host,
/// `download_url` absolute.
fn version(origin: &str, name: &str, sha256: &str) -> Value {
    json!({
        "version": "1.0.0",
        "href": format!("{INDEX}/example/{name}/versions/1.0.0/"),
        "artifact": {
            "filename": format!("example-{name}-1.0.0.tar.gz"),
            "sha256": sha256,
            "size": 40
        },
        "collection": {"name": name, "href": format!("{INDEX}/example/{name}/")},
        "download_url": format!("{origin}{ARTIFACTS}/example-{name}-1.0.0.tar.gz"),
        "namespace": {"name": "example"},
        "signatures": [],
        "metadata": {"dependencies": {}}
    })
}

/// A version of `example.fresh`, created at `created`, as an entry of a page (`full` false) or
/// as its own document.
fn fresh(origin: &str, version: &str, created: &str, full: bool) -> Value {
    let mut value = json!({
        "version": version,
        "href": format!("{INDEX}/example/fresh/versions/{version}/"),
        "created_at": created,
        "updated_at": created,
        "requires_ansible": ">=2.15.0",
        "marks": []
    });
    if full {
        let file = format!("example-fresh-{version}.tar.gz");
        value["artifact"] = json!({"filename": file, "sha256": sha256_hex(file.as_bytes())});
        value["collection"] = json!({"name": "fresh"});
        value["download_url"] = json!(format!("{origin}{ARTIFACTS}/{file}"));
        value["namespace"] = json!({"name": "example"});
        value["metadata"] = json!({"dependencies": {}});
    }
    value
}

fn answer(state: &FakeGalaxy, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |t| t.as_str())
        .to_owned();
    state.seen.lock().unwrap().push(target.clone());
    let origin = state.origin.lock().unwrap().clone();
    let versions = format!("{INDEX}/example/demo/versions/");
    if let Some((version, created)) = FRESH
        .iter()
        .find(|(v, _)| target == format!("{INDEX}/example/fresh/versions/{v}/"))
    {
        return json_reply(&fresh(&origin, version, created, true));
    }
    match target.as_str() {
        "/api/" => json_reply(&json!({"available_versions": {"v3": "v3/", "v1": "v1/"}})),
        // The short paths redirect to the published distribution's.
        "/api/v3/collections/example/demo/versions/?limit=100" => {
            reply(302, &[("location", &format!("{versions}?limit=100"))], "")
        }
        "/api/v3/collections/example/demo/versions/1.0.0/" => {
            reply(302, &[("location", &format!("{versions}1.0.0/"))], "")
        }
        t if t == format!("{versions}?limit=100") => json_reply(&json!({
            "meta": {"count": 2},
            "links": {
                "first": format!("{versions}?limit=100&offset=0"),
                "previous": null,
                "next": format!("{versions}?limit=100&offset=100"),
                "last": format!("{versions}?limit=100&offset=100")
            },
            "data": [{"version": "1.0.0", "href": format!("{versions}1.0.0/")}]
        })),
        t if t == format!("{versions}?limit=100&offset=100") => json_reply(&json!({
            "meta": {"count": 2},
            "links": {"first": format!("{versions}?limit=100&offset=0"), "previous": null,
                      "next": null, "last": format!("{versions}?limit=100&offset=100")},
            "data": [{"version": "0.9.0", "href": format!("{versions}0.9.0/")}]
        })),
        t if t == format!("{versions}1.0.0/") => {
            json_reply(&version(&origin, "demo", &sha256_hex(DEMO)))
        }
        t if t == format!("{INDEX}/example/fresh/versions/?limit=100") => json_reply(&json!({
            "meta": {"count": 3},
            "links": {"first": format!("{INDEX}/example/fresh/versions/?limit=100&offset=0"),
                      "previous": null, "next": null,
                      "last": format!("{INDEX}/example/fresh/versions/?limit=100&offset=0")},
            "data": FRESH
                .iter()
                .rev()
                .map(|(version, created)| fresh(&origin, version, created, false))
                .collect::<Vec<_>>()
        })),
        t if t.starts_with("/storage/example-fresh-") => {
            let file = t
                .trim_start_matches("/storage/")
                .trim_end_matches("?token=1");
            reply(200, &[], file.to_owned())
        }
        t if t == format!("{INDEX}/example/bad/versions/1.0.0/") => {
            json_reply(&version(&origin, "bad", &sha256_hex(b"something else")))
        }
        // An artefact's URL redirects to the server's storage.
        t if t.starts_with(&format!("{ARTIFACTS}/")) => {
            let file = t.rsplit('/').next().unwrap();
            reply(
                302,
                &[("location", &format!("{origin}/storage/{file}?token=1"))],
                "",
            )
        }
        "/storage/example-demo-1.0.0.tar.gz?token=1" => reply(200, &[], DEMO),
        "/storage/example-bad-1.0.0.tar.gz?token=1" => reply(200, &[], BAD),
        "/storage/example-lone-1.0.0.tar.gz?token=1" => reply(200, &[], LONE),
        _ => reply(404, &[], "not here"),
    }
}

async fn start_galaxy() -> (SocketAddr, Arc<FakeGalaxy>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeGalaxy::default());
    *state.origin.lock().unwrap() = format!("http://localhost:{}", address.port());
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
    galaxy: Arc<FakeGalaxy>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        Self::start_with("").await
    }

    /// With `extra` among the cache's keys.
    async fn start_with(extra: &str) -> Self {
        let (upstream, galaxy) = start_galaxy().await;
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
            name = "galaxy"
            type = "galaxy"
            hosts = ["galaxy.test"]
            {extra}

            [[cache.repository]]
            path = "/galaxy"
            upstream = "http://localhost:{port}"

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
            port = upstream.port(),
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
            galaxy,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as ansible-galaxy sends it.
    async fn send(&self, method: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "galaxy.test")
            .header("user-agent", "ansible-galaxy/2.22.1 (Linux; python:3.13.5)")
            .header("accept", "application/json");
        let response = sender
            .send_request(request.body(Full::new(Bytes::new())).unwrap())
            .await
            .expect("a response head");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body
                .collect()
                .await
                .map_or_else(|_| None, |b| Some(b.to_bytes().to_vec())),
        }
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target).await
    }

    /// A document, read as JSON.
    async fn json(&self, target: &str) -> Value {
        let reply = self.get(target).await;
        assert_eq!(reply.status, 200, "{target}: {reply:?}");
        serde_json::from_slice(reply.bytes()).unwrap()
    }

    /// Whether `key` is stored, once every fetch has left.
    async fn stored(&self, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("galaxy").unwrap(),
            key: CacheKey::new(key),
        };
        self.fetcher.idle().await;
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
    /// `None` if the body was cut off.
    body: Option<Vec<u8>>,
}

impl Reply {
    fn bytes(&self) -> &[u8] {
        self.body.as_deref().expect("a whole body")
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

/// A link the cache wrote, as the path a client sends it on: below `http://galaxy.test`.
fn on_cache(link: &Value) -> String {
    link.as_str()
        .and_then(|l| l.strip_prefix("http://galaxy.test"))
        .unwrap_or_else(|| panic!("{link} does not name the cache"))
        .to_owned()
}

// ---------------------------------------------------------------------------------------------
// The tests.

/// One `ansible-galaxy collection install example.demo`, as it asks: the documents a client
/// reads, then the artefact the version's `download_url` names.
async fn install(cache: &Cache) {
    // As ansible-galaxy asks for it: its URL join drops the `/`.
    let root = cache.json("/galaxy/api").await;
    assert_eq!(root, json!({"available_versions": {"v3": "v3/"}}));
    let first = cache
        .json("/galaxy/api/v3/collections/example/demo/versions/?limit=100")
        .await;
    assert_eq!(first["data"][0]["version"], "1.0.0");
    let next = on_cache(&first["links"]["next"]);
    assert_eq!(
        next,
        format!("/galaxy{INDEX}/example/demo/versions/?limit=100&offset=100")
    );
    let second = cache.json(&next).await;
    assert_eq!(second["data"][0]["version"], "0.9.0");
    assert_eq!(second["links"]["next"], Value::Null);
    let version = cache
        .json("/galaxy/api/v3/collections/example/demo/versions/1.0.0/")
        .await;
    assert_eq!(version["artifact"]["sha256"], sha256_hex(DEMO));
    let download = on_cache(&version["download_url"]);
    assert_eq!(
        download,
        format!("/galaxy{ARTIFACTS}/example-demo-1.0.0.tar.gz")
    );
    let artefact = cache.get(&download).await;
    assert_eq!(artefact.status, 200);
    assert_eq!(artefact.bytes(), DEMO);
    assert_eq!(artefact.header("content-encoding"), "");
}

#[tokio::test]
async fn ansible_galaxy_installs_a_verified_collection_cold_then_warm() {
    let cache = Cache::start().await;
    install(&cache).await;
    let artefact_key = format!("/galaxy{ARTIFACTS}/example-demo-1.0.0.tar.gz");
    assert!(cache.stored(&artefact_key).await);
    assert_eq!(
        cache
            .galaxy
            .count(&format!("{INDEX}/example/demo/versions/1.0.0/")),
        1,
        "the version's document was read once: the client's copy verified the artefact"
    );
    assert_eq!(
        cache
            .galaxy
            .count(&format!("{ARTIFACTS}/example-demo-1.0.0.tar.gz")),
        1
    );
    let upstream = cache.galaxy.total();
    install(&cache).await;
    assert_eq!(
        cache.galaxy.total(),
        upstream,
        "the warm install asks nobody"
    );
    cache.stop().await;
}

#[tokio::test]
async fn an_artefact_asked_for_first_reads_its_version_document_which_clients_then_hit() {
    let cache = Cache::start().await;
    let artefact = cache
        .get(&format!("/galaxy{ARTIFACTS}/example-demo-1.0.0.tar.gz"))
        .await;
    assert_eq!(artefact.bytes(), DEMO);
    assert_eq!(
        cache
            .galaxy
            .count(&format!("{INDEX}/example/demo/versions/1.0.0/")),
        1
    );
    let upstream = cache.galaxy.total();
    // The client's short path is the same entry as the one the cache read.
    let version = cache
        .json("/galaxy/api/v3/collections/example/demo/versions/1.0.0/")
        .await;
    assert_eq!(version["artifact"]["sha256"], sha256_hex(DEMO));
    assert_eq!(cache.galaxy.total(), upstream, "a hit");
    cache.stop().await;
}

#[tokio::test]
async fn an_artefact_whose_bytes_are_not_what_its_version_names_is_never_stored() {
    let cache = Cache::start().await;
    let path = format!("/galaxy{ARTIFACTS}/example-bad-1.0.0.tar.gz");
    let wrong = cache.get(&path).await;
    assert!(wrong.body.is_none() || wrong.status >= 500, "{wrong:?}");
    assert!(!cache.stored(&path).await);
    let again = cache.get(&path).await;
    assert!(again.body.is_none() || again.status >= 500, "{again:?}");
    assert_eq!(
        cache
            .galaxy
            .count(&format!("{ARTIFACTS}/example-bad-1.0.0.tar.gz")),
        2,
        "asked again: nothing was kept"
    );
    // One whose version has no document is kept unverified, as it would be without the cache.
    let lone = format!("/galaxy{ARTIFACTS}/example-lone-1.0.0.tar.gz");
    assert_eq!(cache.get(&lone).await.bytes(), LONE);
    assert!(cache.stored(&lone).await);
    cache.stop().await;
}

#[tokio::test]
async fn roles_other_paths_and_writes_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for path in [
        "/galaxy/",
        "/galaxy/api/v1/roles/?owner__username=example&name=demo",
        "/galaxy/api/v3/namespaces/",
        "/galaxy/api/v3/plugin/ansible/search/collection-versions/",
        "/galaxy/api/v3/artifacts/collections/",
        "/other/api/",
    ] {
        assert_eq!(cache.get(path).await.status, 404, "{path}");
    }
    for method in ["POST", "PUT"] {
        let write = cache
            .send(method, "/galaxy/api/v3/artifacts/collections/")
            .await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.galaxy.total(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn a_minimum_release_age_and_a_denylist_hold_versions_back() {
    let cache = Cache::start_with(
        r#"min_age = { age = "3d" }
            deny = ["Example.Fresh@1.0.0"]"#,
    )
    .await;
    // The page without 2.0.0 (too new) and 1.0.0 (denied), every other member as written.
    let page = cache
        .json(&format!("/galaxy{INDEX}/example/fresh/versions/?limit=100"))
        .await;
    let versions: Vec<&str> = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["0.9.0"]);
    assert_eq!(page["meta"]["count"], 3);
    assert_eq!(page["links"]["next"], Value::Null);
    // The version left is served: its document and its artefact.
    let version = cache
        .json(&format!("/galaxy{INDEX}/example/fresh/versions/0.9.0/"))
        .await;
    let artefact = cache.get(&on_cache(&version["download_url"])).await;
    assert_eq!(artefact.status, 200, "{artefact:?}");
    assert_eq!(artefact.bytes(), b"example-fresh-0.9.0.tar.gz");
    // The held version's document and artefact are refused with 404, the denied one's artefact
    // with 403 (its document, under a minimum release age too, with the withheld status);
    // neither artefact is asked of upstream.
    for (version, document, artefact, why) in [
        ("2.0.0", 404, 404, "min_age"),
        ("1.0.0", 404, 403, "denylist"),
    ] {
        for (path, status) in [
            (
                format!("/galaxy{INDEX}/example/fresh/versions/{version}/"),
                document,
            ),
            (
                format!("/galaxy{ARTIFACTS}/example-fresh-{version}.tar.gz"),
                artefact,
            ),
        ] {
            let refused = cache.get(&path).await;
            assert_eq!(refused.status, status, "{path}: {refused:?}");
            let body = String::from_utf8_lossy(refused.bytes()).into_owned();
            assert!(body.contains(why), "{path}: {body}");
        }
        assert_eq!(
            cache
                .galaxy
                .count(&format!("{ARTIFACTS}/example-fresh-{version}.tar.gz")),
            0,
            "{version}"
        );
    }
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/galaxy.toml"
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
        r#"type = "galaxy""#,
        r#"index_ttl = "5m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/galaxy""#,
        r#"upstream = "https://galaxy.ansible.com""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
