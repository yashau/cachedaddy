//! The `maven` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake repository on 127.0.0.1 inside the test, shaped as
//! Maven Central (checksum fields in every answer, `.sha512` files beside some) and Google's
//! repository (`.sha256` files beside each file, no fields). No other network.
#![cfg(all(feature = "proto-maven", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{CacheKey, CacheName, Digest, EntryKey};
use cachedaddy_core::{
    Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256, Sha512};
use tokio::net::{TcpListener, TcpStream};

/// The TTLs of a test that waits for an entry to expire ([`Cache::start_with_ttl`]).
const TTL: Duration = Duration::from_millis(1500);

/// The TTLs of every other test: no test asserts freshness on a clock that a slow runner can
/// outrun.
const HOUR: Duration = Duration::from_secs(3600);

const POM: &str = "/org/example/lib/1.0/lib-1.0.pom";
const JAR: &str = "/org/example/lib/1.0/lib-1.0.jar";
const METADATA: &str = "/org/example/lib/maven-metadata.xml";
const SNAPSHOT: &str = "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.jar";
/// The SHA-1s of the POM's and the metadata's bodies, which the core now verifies.
const SHA1: &str = "31a6e1717665b9fb4646a906d52abae65a7eefbc";
const METADATA_SHA1: &str = "1126a334b87160e2fcad658dec76c2a23299d348";

fn sha256(body: &str) -> String {
    Digest::from_bytes(Sha256::digest(body.as_bytes()).into()).to_string()
}

fn sha512(body: &str) -> String {
    use std::fmt::Write as _;
    Sha512::digest(body.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Central artefacts with a `.sha512` beside them: `summed` its own, `missummed` another body's
/// (and no checksum fields, so the file is all that can tell).
const SUMMED: &str = "/org/example/summed/1.0/summed-1.0.jar";
const MISSUMMED: &str = "/org/example/missummed/1.0/missummed-1.0.jar";

// ---------------------------------------------------------------------------------------------
// The fake repository.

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

fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(Bytes::from(body.to_owned())));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

fn answer(
    state: &FakeRepository,
    request: &http::Request<Incoming>,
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
    let central = |path: &str| format!("/maven2{path}");
    match target.as_str() {
        t if t == central(POM) => reply(
            200,
            &[
                ("content-type", "text/xml"),
                ("etag", "\"p1\""),
                ("x-checksum-sha1", SHA1),
                ("x-checksum-md5", "2ca70b2523f9e50d427c613c83392f8d"),
                ("set-cookie", "upstream=1"),
            ],
            "<project/>",
        ),
        t if t == central(JAR) => reply(
            200,
            &[("x-checksum-sha256", &sha256("jar bytes"))],
            "jar bytes",
        ),
        "/maven2/org/example/bad/1.0/bad-1.0.jar" => reply(
            200,
            &[("x-checksum-sha256", &sha256("other bytes"))],
            "jar bytes",
        ),
        t if t == central(METADATA) => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"m1\"") {
                reply(304, &[("etag", "\"m1\"")], "")
            } else {
                reply(
                    200,
                    &[("etag", "\"m1\""), ("x-checksum-sha1", METADATA_SHA1)],
                    "<metadata/>",
                )
            }
        }
        t if t == central(SNAPSHOT) => reply(200, &[], "snapshot bytes"),
        t if t == central(SUMMED) || t == central(MISSUMMED) => reply(200, &[], "summed jar"),
        t if t == format!("/maven2{SUMMED}.sha512") => reply(
            200,
            &[("content-type", "text/plain")],
            &format!("{}  summed-1.0.jar\n", sha512("summed jar")),
        ),
        t if t == format!("/maven2{MISSUMMED}.sha512") => reply(200, &[], &sha512("other jar")),
        "/maven2/org/example/plus/1.0+b1/plus-1.0+b1.pom" => reply(200, &[], "plus"),
        "/google/androidx/core/core/1.15.0/core-1.15.0.pom" => reply(200, &[], "google pom"),
        "/google/androidx/core/core/1.15.0/core-1.15.0.pom.sha256" => {
            reply(200, &[], &sha256("google pom"))
        }
        "/google/androidx/core/core/1.15.0/core-1.15.0.aar" => reply(200, &[], "google aar"),
        "/google/androidx/core/core/1.15.0/core-1.15.0.aar.sha256" => {
            reply(200, &[], &sha256("tampered aar"))
        }
        _ => reply(404, &[], "Not Found"),
    }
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
    repository: Arc<FakeRepository>,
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
        let (repository_address, repository) = start_repository().await;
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
            name = "central"
            type = "maven"
            hosts = ["maven.test", "maven-old.test"]
            path_prefix = "/central"
            upstream = "http://{repository_address}/maven2/"
            metadata_ttl = "{ttl}ms"
            snapshot_ttl = "{ttl}ms"
            # As Maven Central gets by default.
            checksum_files = ["sha512"]

            [[cache]]
            name = "google"
            type = "maven"
            hosts = ["maven.test"]
            path_prefix = "/google"
            upstream = "http://{repository_address}/google"
            checksum_files = ["sha256"]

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
            repository,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, method: &str, host: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        // What Maven Resolver sends: its no-cache fields, and a user's repository credentials.
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", host)
            .header("cache-control", "no-cache, no-store")
            .header("pragma", "no-cache")
            .header("authorization", "Basic dXNlcjpwYXNz")
            .body(Full::new(Bytes::new()))
            .unwrap();
        // The head always arrives, also before a body that fails verification.
        let response = sender.send_request(request).await.expect("a response head");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body
                .collect()
                .await
                .map(|body| String::from_utf8_lossy(&body.to_bytes()).into_owned())
                .map_err(|error| error.to_string()),
        }
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", "maven.test", target).await
    }

    async fn committed(&self, cache: &str, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new(cache).unwrap(),
            key: CacheKey::new(key),
        };
        // Every fetch has left once the fetcher is idle, and a fetch leaves after its
        // commit: no timer for a loaded runner to outrun.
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
    /// The body, or why it did not arrive whole (an aborted stream).
    body: Result<String, String>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> &str {
        self.body.as_deref().unwrap()
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_release_file_is_fetched_once_and_served_with_its_checksum_fields() {
    let cache = Cache::start().await;
    let target = format!("/central{POM}");
    let first = cache.get(&target).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), "<project/>");
    // Maven Resolver and Gradle read these instead of fetching the `.sha1`.
    assert_eq!(first.header("x-checksum-sha1"), SHA1);
    assert_eq!(
        first.header("x-checksum-md5"),
        "2ca70b2523f9e50d427c613c83392f8d"
    );
    assert_eq!(first.header("content-type"), "text/xml");
    assert_eq!(first.header("set-cookie"), "");
    assert!(cache.committed("central", POM).await);
    // A hit, through the other alias, by GET and by HEAD, ignoring the client's no-cache.
    let again = cache.send("GET", "maven-old.test", &target).await;
    assert_eq!(again.text(), "<project/>");
    assert_eq!(again.header("x-checksum-sha1"), SHA1);
    let head = cache.send("HEAD", "maven.test", &target).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("x-checksum-sha1"), SHA1);
    assert_eq!(head.header("content-length"), "10");
    let seen = cache.repository.requests(&format!("/maven2{POM}"));
    assert_eq!(seen.len(), 1, "fetched once");
    // Nothing of the client's goes upstream.
    for name in ["authorization", "cache-control", "pragma"] {
        assert!(
            seen[0].headers.get(name).is_none(),
            "{name} was sent upstream"
        );
    }
    cache.stop().await;
}

#[tokio::test]
async fn fresh_metadata_is_served_from_storage() {
    let cache = Cache::start().await;
    let target = format!("/central{METADATA}");
    assert_eq!(cache.get(&target).await.text(), "<metadata/>");
    assert!(cache.committed("central", METADATA).await);
    assert_eq!(cache.get(&target).await.text(), "<metadata/>");
    assert_eq!(
        cache
            .repository
            .requests(&format!("/maven2{METADATA}"))
            .len(),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn metadata_is_revalidated_after_its_ttl_and_snapshots_are_refetched() {
    let cache = Cache::start_with_ttl(TTL).await;
    let target = format!("/central{METADATA}");
    assert_eq!(cache.get(&target).await.text(), "<metadata/>");
    assert!(cache.committed("central", METADATA).await);
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let renewed = cache.get(&target).await;
    assert_eq!(renewed.text(), "<metadata/>");
    assert_eq!(renewed.header("x-checksum-sha1"), METADATA_SHA1);
    let seen = cache.repository.requests(&format!("/maven2{METADATA}"));
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers.get("if-none-match").unwrap(), "\"m1\"");

    let snapshot = format!("/central{SNAPSHOT}");
    assert_eq!(cache.get(&snapshot).await.text(), "snapshot bytes");
    assert!(cache.committed("central", SNAPSHOT).await);
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    assert_eq!(cache.get(&snapshot).await.text(), "snapshot bytes");
    assert_eq!(
        cache
            .repository
            .requests(&format!("/maven2{SNAPSHOT}"))
            .len(),
        2
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_404_is_remembered_and_paths_outside_the_layout_and_writes_never_go_upstream() {
    let cache = Cache::start().await;
    let missing = "/org/example/none/1.0/none-1.0.pom";
    for _ in 0..3 {
        assert_eq!(cache.get(&format!("/central{missing}")).await.status, 404);
    }
    assert_eq!(
        cache
            .repository
            .requests(&format!("/maven2{missing}"))
            .len(),
        1
    );
    // The missing pom's `.sha512`, fetched beside it, may still be on its way upstream.
    cache.fetcher.idle().await;
    let before = cache.repository.total();
    for target in [
        "/central/org/example/lib/",
        "/central/robots.txt",
        "/central/org/example/lib/1.0/other-1.0.jar",
    ] {
        assert_eq!(cache.get(target).await.status, 404, "{target}");
    }
    let put = cache
        .send("PUT", "maven.test", &format!("/central{POM}"))
        .await;
    assert_eq!(put.status, 405);
    assert_eq!(put.header("allow"), "GET, HEAD");
    assert_eq!(
        cache
            .get("/central/org/example/../lib/1.0/lib-1.0.pom")
            .await
            .status,
        400
    );
    assert_eq!(
        cache.repository.total(),
        before,
        "none of them went upstream"
    );
    // An escaped `+` is the same file, asked for as Maven writes it.
    let plus = cache
        .get("/central/org/example/plus/1.0%2Bb1/plus-1.0%2bb1.pom")
        .await;
    assert_eq!(plus.text(), "plus");
    assert_eq!(
        cache
            .repository
            .requests("/maven2/org/example/plus/1.0+b1/plus-1.0+b1.pom")
            .len(),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn an_artefact_is_verified_against_the_upstreams_sha256() {
    let cache = Cache::start().await;
    // Named in the answer's field.
    assert_eq!(
        cache.get(&format!("/central{JAR}")).await.text(),
        "jar bytes"
    );
    assert!(cache.committed("central", JAR).await);
    let bad = cache.get("/central/org/example/bad/1.0/bad-1.0.jar").await;
    assert_eq!(bad.status, 200, "{bad:?}");
    assert!(bad.body.is_err(), "a mismatch is an aborted body: {bad:?}");
    assert!(
        !cache
            .committed("central", "/org/example/bad/1.0/bad-1.0.jar")
            .await
    );

    // Published as a `.sha256` file, fetched beside it.
    let pom = "/androidx/core/core/1.15.0/core-1.15.0.pom";
    assert_eq!(
        cache.get(&format!("/google{pom}")).await.text(),
        "google pom"
    );
    assert!(cache.committed("google", pom).await);
    let mut order: Vec<String> = cache
        .repository
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.target.starts_with("/google"))
        .map(|seen| seen.target.clone())
        .collect();
    order.sort();
    assert_eq!(
        order,
        [format!("/google{pom}"), format!("/google{pom}.sha256")]
    );
    let aar = "/androidx/core/core/1.15.0/core-1.15.0.aar";
    let tampered = cache.get(&format!("/google{aar}")).await;
    assert_eq!(tampered.status, 200, "{tampered:?}");
    assert!(tampered.body.is_err(), "{tampered:?}");
    assert!(!cache.committed("google", aar).await);
    // The checksum file itself is served as a file of its own, unverified, and was kept by the
    // artefact's fetch, so it does not go upstream again.
    let sum = cache.get(&format!("/google{pom}.sha256")).await;
    assert_eq!(sum.text(), sha256("google pom"));
    assert_eq!(
        cache
            .repository
            .requests(&format!("/google{pom}.sha256"))
            .len(),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_central_artefact_is_verified_against_its_sha512_file_when_there_is_one() {
    let cache = Cache::start().await;
    let summed = cache.get(&format!("/central{SUMMED}")).await;
    assert_eq!(summed.text(), "summed jar");
    assert!(cache.committed("central", SUMMED).await);
    let mut order: Vec<String> = cache
        .repository
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.target.clone())
        .collect();
    order.sort();
    assert_eq!(
        order,
        [
            format!("/maven2{SUMMED}"),
            format!("/maven2{SUMMED}.sha512")
        ]
    );
    // Maven or Gradle asking for the file after the artefact gets the entry its fetch kept.
    let file = cache.get(&format!("/central{SUMMED}.sha512")).await;
    assert_eq!(
        file.text(),
        format!("{}  summed-1.0.jar\n", sha512("summed jar"))
    );
    assert_eq!(file.header("content-type"), "text/plain");
    assert_eq!(
        cache
            .repository
            .requests(&format!("/maven2{SUMMED}.sha512"))
            .len(),
        1
    );

    let wrong = cache.get(&format!("/central{MISSUMMED}")).await;
    assert_eq!(wrong.status, 200, "{wrong:?}");
    assert!(
        wrong.body.is_err(),
        "a mismatch is an aborted body: {wrong:?}"
    );
    assert!(!cache.committed("central", MISSUMMED).await);

    // No `.sha512` published (most of Central): the artefact is served and kept all the same,
    // checked by its fields, and the file's 404 is remembered for the client that asks next.
    assert_eq!(
        cache.get(&format!("/central{POM}")).await.text(),
        "<project/>"
    );
    assert!(cache.committed("central", POM).await);
    assert_eq!(
        cache.get(&format!("/central{POM}.sha512")).await.status,
        404
    );
    assert_eq!(
        cache
            .repository
            .requests(&format!("/maven2{POM}.sha512"))
            .len(),
        1
    );
    // A SNAPSHOT's files and checksum files themselves ask for none.
    assert_eq!(
        cache.get(&format!("/central{SNAPSHOT}")).await.text(),
        "snapshot bytes"
    );
    assert!(
        cache
            .repository
            .requests(&format!("/maven2{SNAPSHOT}.sha512"))
            .is_empty()
    );
    assert!(
        cache
            .repository
            .requests(&format!("/maven2{POM}.sha512.sha512"))
            .is_empty()
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/maven.toml"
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
        r#"upstream = ["https://repo.maven.apache.org/maven2", "https://repo1.maven.org/maven2"]"#,
        r#"upstream = "https://plugins.gradle.org/m2""#,
        r#"metadata_ttl = "10m""#,
        r#"snapshot_ttl = "2m""#,
        r#"negative_ttl = "2m""#,
        r#"versions = "release""#,
        r#"layout = "strict""#,
        r#"checksum_files = ["sha256"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
