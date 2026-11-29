//! The `tuf` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake TUF repository on 127.0.0.1 inside the test,
//! shaped as tuf-repo-cdn.sigstore.dev answers (consistent snapshots, `Last-Modified` and an
//! `ETag` on every file, 404 for the next root). No other network.
#![cfg(all(feature = "proto-tuf", feature = "blob-fs", feature = "meta-redb"))]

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
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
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

const ROOT2: &str = r#"{"signed":{"_type":"root","version":2,"consistent_snapshot":true}}"#;
const SNAPSHOT5: &str = r#"{"signed":{"_type":"snapshot","version":5}}"#;
const TARGETS4: &str = r#"{"signed":{"_type":"targets","version":4}}"#;
const TRUSTED_ROOT: &str = r#"{"mediaType":"application/vnd.dev.sigstore.trustedroot+json"}"#;
const KEYS: &str = r#"{"keys":[]}"#;
const PLAIN_SNAPSHOT: &str = r#"{"signed":{"_type":"snapshot","version":7}}"#;

const LAST_MODIFIED: [&str; 3] = [
    "Fri, 27 Nov 2026 19:23:02 GMT",
    "Sat, 28 Nov 2026 19:23:02 GMT",
    "Sun, 29 Nov 2026 19:23:02 GMT",
];

fn sha256(body: &str) -> String {
    hex(&Sha256::digest(body.as_bytes()))
}

fn sha512(body: &str) -> String {
    hex(&Sha512::digest(body.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// The `timestamp.json` of version `version`.
fn timestamp(version: u32) -> String {
    format!(r#"{{"signed":{{"_type":"timestamp","version":{version}}}}}"#)
}

fn trusted_root_path() -> String {
    format!("/targets/{}.trusted_root.json", sha256(TRUSTED_ROOT))
}

// ---------------------------------------------------------------------------------------------
// The fake repository, under /repo.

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

/// tuf-repo-cdn.sigstore.dev's fields: JSON, `no-store`, an `ETag` and `Last-Modified`.
fn json(body: &str, etag: &str, last_modified: &str) -> http::Response<Full<Bytes>> {
    reply(
        200,
        &[
            ("content-type", "application/json"),
            ("cache-control", "no-store"),
            ("etag", etag),
            ("last-modified", last_modified),
        ],
        body,
    )
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = request.headers().clone();
    let asked = {
        let mut seen = state.seen.lock().unwrap();
        seen.push(Seen {
            target: target.clone(),
            headers: headers.clone(),
        });
        seen.iter().filter(|seen| seen.target == target).count()
    };
    let lm = LAST_MODIFIED[1];
    let Some(path) = target.strip_prefix("/repo") else {
        return reply(404, &[], "");
    };
    match path {
        "/2.root.json" => json(ROOT2, "\"r2\"", lm),
        "/5.snapshot.json" => json(SNAPSHOT5, "\"s5\"", lm),
        "/4.targets.json" => json(TARGETS4, "\"t4\"", lm),
        // The first answer is version 848; the second comes from a node behind it (847, an older
        // `Last-Modified`); the third is 849.
        "/timestamp.json" => {
            let n = asked.min(3);
            let version = [848, 847, 849][n - 1];
            let etag = format!("\"ts{version}\"");
            if headers.get("if-none-match").is_some_and(|v| *v == *etag) {
                return reply(304, &[("etag", &etag)], "");
            }
            let last_modified = [LAST_MODIFIED[1], LAST_MODIFIED[0], LAST_MODIFIED[2]][n - 1];
            json(&timestamp(version), &etag, last_modified)
        }
        // A repository without consistent snapshots names its snapshot plainly.
        "/snapshot.json" => {
            if headers
                .get("if-none-match")
                .is_some_and(|v| v == "\"plain\"")
            {
                return reply(304, &[("etag", "\"plain\"")], "");
            }
            json(PLAIN_SNAPSHOT, "\"plain\"", lm)
        }
        // S3 and GCS answer 403 for an object that does not exist when listing is denied.
        "/8.root.json" => reply(403, &[("content-type", "application/xml")], "AccessDenied"),
        p if p == format!("/targets/{}.trusted_root.json", sha256(TRUSTED_ROOT)) => {
            json(TRUSTED_ROOT, "\"tr\"", lm)
        }
        p if p == format!("/targets/registry.npmjs.org/{}.keys.json", sha512(KEYS)) => {
            json(KEYS, "\"k\"", lm)
        }
        // Bodies that do not hash to the digest their names give.
        p if p == format!("/targets/{}.bad.json", sha256("the real file")) => {
            json("a corrupted file", "\"b\"", lm)
        }
        p if p == format!("/targets/{}.bad.json", sha512("the real file")) => {
            json("a corrupted file", "\"b5\"", lm)
        }
        _ => reply(404, &[("content-type", "application/xml")], "NoSuchKey"),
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

// ---------------------------------------------------------------------------------------------
// The cache.

struct Cache {
    upstream: Arc<Upstream>,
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
            name = "tuf"
            type = "tuf"
            hosts = ["tuf.test"]
            path_prefix = "/tuf"
            upstream = "http://{upstream_address}/repo/"
            metadata_ttl = "{ttl}ms"
            negative_ttl = "{ttl}ms"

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
        let spec = cachedaddy::serve::spec(&loaded.config, &instances.caches).unwrap();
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
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, method: &str, target: &str) -> Reply {
        send(self.address, method, target).await
    }

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target).await
    }

    async fn committed(&self, key: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("tuf").unwrap(),
            key: CacheKey::new(key),
        };
        for _ in 0..100 {
            if self
                .instances
                .metadata
                .get_entry(key.clone())
                .await
                .unwrap()
                .is_some()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

/// One request as go-tuf's fetcher sends it (sigstore-go, cosign), with a credential that must
/// not go upstream.
async fn send(address: SocketAddr, method: &str, target: &str) -> Reply {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::builder()
        .method(method)
        .uri(target)
        .header("host", "tuf.test")
        .header("user-agent", "cosign/v3.0.2 (linux; amd64)")
        .header("accept-encoding", "gzip")
        .header("authorization", "Bearer client-secret")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = match sender.send_request(request).await {
        Ok(response) => response,
        // A body that fails verification before its head was written: the connection is
        // closed with no answer, which the client sees as an aborted download too.
        Err(error) => {
            return Reply {
                status: 0,
                headers: HeaderMap::new(),
                body: Err(error.to_string()),
            };
        }
    };
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: body
            .collect()
            .await
            .map(|body| body.to_bytes().to_vec())
            .map_err(|error| error.to_string()),
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    /// The body as served, or why it did not arrive whole (an aborted stream).
    body: Result<Vec<u8>, String>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> &str {
        std::str::from_utf8(self.body.as_deref().unwrap()).unwrap()
    }
}

/// What a client with root version 1 fetches to initialise, in its order (python-tuf's and
/// go-tuf's `Refresh`, then `DownloadTarget`): the next roots until a 404, the timestamp, the
/// snapshot and targets it names, and the trusted root.
async fn initialise(cache: &Cache) -> Vec<Reply> {
    let mut replies = Vec::new();
    for path in [
        "/2.root.json".to_owned(),
        "/3.root.json".to_owned(),
        "/timestamp.json".to_owned(),
        "/5.snapshot.json".to_owned(),
        "/4.targets.json".to_owned(),
        trusted_root_path(),
    ] {
        replies.push(cache.get(&format!("/tuf{path}")).await);
    }
    replies
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_cold_initialisation_is_fetched_once_and_a_warm_one_asks_nothing() {
    let cache = Cache::start().await;
    let cold = initialise(&cache).await;
    let statuses: Vec<u16> = cold.iter().map(|reply| reply.status).collect();
    assert_eq!(statuses, [200, 404, 200, 200, 200, 200]);
    assert_eq!(cold[0].text(), ROOT2);
    assert_eq!(cold[2].text(), timestamp(848));
    assert_eq!(cold[5].text(), TRUSTED_ROOT);
    for key in [
        "/2.root.json",
        "/timestamp.json",
        "/5.snapshot.json",
        "/4.targets.json",
        &trusted_root_path(),
    ] {
        assert!(cache.committed(key).await, "{key}");
    }
    assert_eq!(cache.upstream.total(), 6);

    // Warm: the same refresh asks upstream nothing, the next root's 404 included.
    let warm = initialise(&cache).await;
    for (cold, warm) in cold.iter().zip(&warm) {
        assert_eq!(warm.status, cold.status);
        if warm.status == 200 {
            assert_eq!(warm.body, cold.body);
        }
    }
    assert_eq!(cache.upstream.total(), 6, "the warm refresh went upstream");

    // Versioned metadata and hashed targets are immutable to the client's HTTP cache too; the
    // timestamp only for what is left of its TTL.
    for reply in [&warm[0], &warm[3], &warm[4], &warm[5]] {
        assert!(
            reply.header("cache-control").contains("immutable"),
            "{reply:?}"
        );
    }
    let left = warm[2].header("cache-control");
    assert!(left.starts_with("max-age="), "{left}");
    assert!(!left.contains("immutable"), "{left}");
    assert_eq!(warm[2].header("content-encoding"), "");
    assert_eq!(warm[2].header("content-type"), "application/json");

    // Nothing of the client's went upstream.
    for seen in cache.upstream.seen.lock().unwrap().iter() {
        assert!(seen.headers.get("authorization").is_none(), "{seen:?}");
        assert!(
            seen.headers
                .get("user-agent")
                .is_none_or(|v| !v.to_str().unwrap().starts_with("cosign")),
            "{seen:?}"
        );
    }
    cache.stop().await;
}

#[tokio::test]
async fn sixteen_cold_clients_make_one_upstream_request_per_file() {
    let cache = Cache::start().await;
    let mut clients = Vec::new();
    for _ in 0..16 {
        let address = cache.address;
        clients.push(tokio::spawn(async move {
            let mut bodies = Vec::new();
            for path in ["/2.root.json", "/timestamp.json", "/5.snapshot.json"] {
                let reply = send(address, "GET", &format!("/tuf{path}")).await;
                assert_eq!(reply.status, 200, "{path}");
                bodies.push(reply.body.unwrap());
            }
            bodies
        }));
    }
    let mut timestamps = Vec::new();
    for client in clients {
        timestamps.push(client.await.unwrap().swap_remove(1));
    }
    for path in ["/2.root.json", "/timestamp.json", "/5.snapshot.json"] {
        assert_eq!(
            cache.upstream.requests(&format!("/repo{path}")).len(),
            1,
            "{path}"
        );
    }
    for body in timestamps {
        assert_eq!(body, timestamp(848).as_bytes());
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_target_that_does_not_hash_to_its_name_is_never_stored() {
    let cache = Cache::start().await;
    for (hash, kind) in [
        (sha256("the real file"), "SHA-256"),
        (sha512("the real file"), "SHA-512"),
    ] {
        let path = format!("/targets/{hash}.bad.json");
        let bad = cache.get(&format!("/tuf{path}")).await;
        assert!(
            bad.body.is_err(),
            "{kind}: a mismatch is an aborted body: {bad:?}"
        );
        assert!(!cache.committed(&path).await, "{kind}");
        // Asked again, asked upstream again: nothing was kept.
        let _ = cache.get(&format!("/tuf{path}")).await;
        assert_eq!(
            cache.upstream.requests(&format!("/repo{path}")).len(),
            2,
            "{kind}"
        );
    }
    // One named by its SHA-512, in a delegated role's directory, is served and kept.
    let path = format!("/targets/registry.npmjs.org/{}.keys.json", sha512(KEYS));
    let good = cache.get(&format!("/tuf{path}")).await;
    assert_eq!(good.text(), KEYS);
    assert!(cache.committed(&path).await);
    assert_eq!(cache.get(&format!("/tuf{path}")).await.text(), KEYS);
    assert_eq!(cache.upstream.requests(&format!("/repo{path}")).len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn an_upstream_403_for_the_next_root_is_a_remembered_404() {
    let cache = Cache::start().await;
    for _ in 0..3 {
        let probe = cache.get("/tuf/8.root.json").await;
        // go-tuf stops looking for newer roots only on a 404.
        assert_eq!(probe.status, 404);
        assert_eq!(probe.header("www-authenticate"), "");
    }
    assert_eq!(cache.upstream.requests("/repo/8.root.json").len(), 1);
    cache.stop().await;
}

#[tokio::test]
async fn what_no_client_asks_for_never_goes_upstream() {
    let cache = Cache::start().await;
    for target in [
        "/tuf/",
        "/tuf/index.html",
        "/tuf/0.root.json",
        "/tuf/metadata/1.root.json",
        "/tuf/targets/",
        "/tuf/targets/a%2Fb",
    ] {
        assert_eq!(cache.get(target).await.status, 404, "{target}");
    }
    for method in ["POST", "PUT"] {
        assert_eq!(cache.send(method, "/tuf/timestamp.json").await.status, 405);
    }
    assert_eq!(cache.upstream.total(), 0);
    cache.stop().await;
}

#[tokio::test]
async fn a_plainly_named_snapshot_is_never_older_than_the_cached_timestamp() {
    let cache = Cache::start().await;
    // With no timestamp cached, a plain snapshot.json is revalidated on every request.
    assert_eq!(cache.get("/tuf/snapshot.json").await.text(), PLAIN_SNAPSHOT);
    assert!(cache.committed("/snapshot.json").await);
    assert_eq!(cache.get("/tuf/snapshot.json").await.text(), PLAIN_SNAPSHOT);
    assert_eq!(cache.upstream.requests("/repo/snapshot.json").len(), 2);
    // A timestamp fetched after it makes it stale, whatever its TTL...
    assert_eq!(cache.get("/tuf/timestamp.json").await.status, 200);
    assert!(cache.committed("/timestamp.json").await);
    assert_eq!(cache.get("/tuf/snapshot.json").await.text(), PLAIN_SNAPSHOT);
    let seen = cache.upstream.requests("/repo/snapshot.json");
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].headers["if-none-match"], "\"plain\"");
    // ...and once renewed after it, it is fresh.
    assert_eq!(cache.get("/tuf/snapshot.json").await.text(), PLAIN_SNAPSHOT);
    assert_eq!(cache.upstream.requests("/repo/snapshot.json").len(), 3);
    cache.stop().await;
}

#[tokio::test]
async fn past_its_ttl_the_timestamp_is_revalidated_and_an_older_one_is_not_taken() {
    let cache = Cache::start_with_ttl(TTL).await;
    let first = cache.get("/tuf/timestamp.json").await;
    assert_eq!(first.text(), timestamp(848));
    assert!(cache.committed("/timestamp.json").await);
    // Past its TTL, a CDN node behind the first answers version 847: the cached 848 stays,
    // served as a stale copy, and is not renewed.
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    let lagging = cache.get("/tuf/timestamp.json").await;
    assert_eq!(lagging.status, 200);
    assert_eq!(lagging.text(), timestamp(848));
    assert!(lagging.header("warning").contains("110"), "{lagging:?}");
    let seen = cache.upstream.requests("/repo/timestamp.json");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers["if-none-match"], "\"ts848\"");
    // So the next request asks again, and takes the newer one.
    let newer = cache.get("/tuf/timestamp.json").await;
    assert_eq!(newer.text(), timestamp(849));
    assert_eq!(cache.upstream.requests("/repo/timestamp.json").len(), 3);
    cache.stop().await;
}

#[tokio::test]
async fn the_next_roots_404_is_asked_again_past_the_negative_ttl() {
    let cache = Cache::start_with_ttl(TTL).await;
    assert_eq!(cache.get("/tuf/3.root.json").await.status, 404);
    tokio::time::sleep(TTL + Duration::from_millis(300)).await;
    assert_eq!(cache.get("/tuf/3.root.json").await.status, 404);
    assert_eq!(cache.upstream.requests("/repo/3.root.json").len(), 2);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/tuf.toml");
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
        r#"upstream = "https://tuf-repo-cdn.sigstore.dev""#,
        r#"targets = "https://tuf-repo-cdn.sigstore.dev/targets""#,
        r#"upstream = "https://tuf-repo-cdn.sigstage.dev""#,
        r#"metadata_ttl = "1m""#,
        r#"negative_ttl = "1m""#,
        "verify_target_hashes = true",
    ] {
        assert!(
            stdout.contains(printed),
            "{printed} missing from:\n{stdout}"
        );
    }
}
