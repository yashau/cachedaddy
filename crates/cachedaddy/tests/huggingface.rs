//! The `huggingface` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry, every plugin built (fs and redb on a
//! scratch directory), the fetcher and the server; against a fake Hub on 127.0.0.1 inside the
//! test, answering as the Hub does: a file in LFS with a redirect to its CDN (here `localhost`)
//! that names the file's commit, SHA-256 and size, a file in git with a redirect within the Hub,
//! a 404 that names its reason, the API documents and a gated repository. No other network.
#![cfg(all(
    feature = "proto-huggingface",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::CacheName;
use cachedaddy_core::{
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

const COMMIT: &str = "1110a243fdf4706b3f48f1d95db1a4f5529b4d41";
/// Weights in LFS, kept on the CDN.
const WEIGHTS: &[u8] = b"weights of a demo model, in LFS\n";
/// A file in git, served by the Hub itself; its git blob's SHA-1 is its `ETag`.
const CONFIG: &[u8] = b"{\"model_type\": \"demo\"}\n";
const CONFIG_BLOB: &str = "72b987fd805cfa2b58c4c8c952b274a11bfd5a00";
/// The cache's own token, for the Hub alone.
const TOKEN: &str = "Bearer hf_cache_token";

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

    fn all(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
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

/// The Hub's redirect to its CDN for a file in LFS, naming `named` as its SHA-256.
fn to_cdn(port: &str, object: &str, named: &[u8]) -> http::Response<Full<Bytes>> {
    let location = format!("http://localhost:{port}/xet-bridge/{object}?Expires=1&Signature=x");
    let etag = format!("\"{}\"", sha256(named));
    let size = named.len().to_string();
    let link = format!(
        "<http://127.0.0.1:{port}/api/models/o/m/xet-read-token/{COMMIT}>; rel=\"xet-auth\""
    );
    reply(
        302,
        &[
            ("location", &location),
            ("x-repo-commit", COMMIT),
            ("x-linked-etag", &etag),
            ("x-linked-size", &size),
            (
                "x-xet-hash",
                "789fdf16a3e59f4fbfb6002967ecee539a198dadb5be74ca549aa7dc9b1b55fb",
            ),
            ("link", &link),
            ("cache-control", "no-store"),
        ],
        b"Found. Redirecting".to_vec(),
    )
}

fn revision_document() -> Vec<u8> {
    format!(
        r#"{{"_id":"0","id":"o/m","private":false,"gated":false,"sha":"{COMMIT}","siblings":[{{"rfilename":"config.json"}},{{"rfilename":"model.safetensors"}}]}}"#
    )
    .into_bytes()
}

/// A page of the file listing, an entry naming a Xet hash, the next page linked absolutely.
fn tree_page(port: &str) -> http::Response<Full<Bytes>> {
    let json = ("content-type", "application/json; charset=utf-8");
    let link = format!(
        "<http://127.0.0.1:{port}/api/models/o/m/tree/{COMMIT}?recursive=true&expand=false&cursor=Mg%3D%3D>; rel=\"next\""
    );
    let page = format!(
        r#"[{{"type":"file","oid":"d49e","size":{size},"lfs":{{"oid":"{sha}","size":{size},"pointerSize":133}},"xetHash":"789f","path":"model.safetensors"}}]"#,
        size = WEIGHTS.len(),
        sha = sha256(WEIGHTS),
    );
    reply(200, &[json, ("link", &link)], page.into_bytes())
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
    let port = host.rsplit_once(':').unwrap().1;
    let at = |file: &str| format!("/o/m/resolve/{COMMIT}/{file}");
    let json = ("content-type", "application/json; charset=utf-8");
    match target.as_str() {
        t if t == at("model.safetensors") => to_cdn(port, "weights", WEIGHTS),
        t if t == at("lie.bin") => to_cdn(port, "lie", WEIGHTS),
        "/xet-bridge/weights?Expires=1&Signature=x" => reply(
            200,
            &[
                ("content-type", "application/octet-stream"),
                ("etag", "\"789fdf16a3e5\""),
            ],
            WEIGHTS.to_vec(),
        ),
        "/xet-bridge/lie?Expires=1&Signature=x" => reply(200, &[], b"other bytes\n".to_vec()),
        // A file in git: a redirect within the Hub, whose answer names the commit and the ETag.
        t if t == at("config.json") => {
            let location = format!(
                "/api/resolve-cache/models/o/m/{COMMIT}/config.json?etag=%22{CONFIG_BLOB}%22"
            );
            let etag = format!("\"{CONFIG_BLOB}\"");
            reply(
                307,
                &[
                    ("location", &location),
                    ("x-repo-commit", COMMIT),
                    ("x-linked-etag", &etag),
                    ("x-linked-size", &CONFIG.len().to_string()),
                ],
                Vec::new(),
            )
        }
        t if t.starts_with(&format!(
            "/api/resolve-cache/models/o/m/{COMMIT}/config.json"
        )) =>
        {
            let etag = format!("\"{CONFIG_BLOB}\"");
            reply(
                200,
                &[
                    ("content-type", "text/plain; charset=utf-8"),
                    ("etag", &etag),
                    ("x-repo-commit", COMMIT),
                ],
                CONFIG.to_vec(),
            )
        }
        t if t == at("nope.json") => reply(
            404,
            &[
                ("content-type", "text/plain; charset=utf-8"),
                ("x-repo-commit", COMMIT),
                ("x-error-code", "EntryNotFound"),
                ("x-error-message", "Entry not found"),
            ],
            b"Entry not found".to_vec(),
        ),
        "/o/m/resolve/nobranch/config.json" => reply(
            404,
            &[
                ("x-error-code", "RevisionNotFound"),
                ("x-error-message", "Invalid rev id: nobranch"),
            ],
            b"Invalid rev id: nobranch".to_vec(),
        ),
        "/api/models/o/m/revision/main" => reply(200, &[json], revision_document()),
        "/api/models/o/m/revision/nobranch" => reply(
            404,
            &[json, ("x-error-code", "RevisionNotFound")],
            b"{\"error\":\"Invalid rev id: nobranch\"}".to_vec(),
        ),
        t if t == format!("/api/models/o/m/tree/{COMMIT}?recursive=true&expand=false") => {
            tree_page(port)
        }
        // A gated repository the cache's token cannot read.
        t if t.starts_with("/gated/m/resolve/") => reply(
            401,
            &[
                ("x-error-code", "GatedRepo"),
                (
                    "www-authenticate",
                    "Bearer realm=\"Authentication required\"",
                ),
            ],
            b"Access to model gated/m is restricted.".to_vec(),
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
    instances: Instances,
    _scratch: tempfile::TempDir,
}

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
            name = "hf"
            type = "huggingface"
            hosts = ["hf.test"]
            path_prefix = "/hf"
            upstream = "http://{upstream_address}"
            fetch = {{ redirect_hosts = ["localhost"], redirect_private = ["127.0.0.0/8", "::1"], headers = {{ authorization = "{TOKEN}" }} }}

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
            instances,
            _scratch: scratch,
        }
    }

    /// How many entries the cache holds.
    async fn entries(&self) -> usize {
        let mut listing = self
            .instances
            .metadata
            .entries_by_last_used(CacheName::new("hf").unwrap());
        let mut count = 0;
        while let Some(entry) = std::future::poll_fn(|cx| listing.as_mut().poll_next(cx)).await {
            entry.unwrap();
            count += 1;
        }
        count
    }

    /// Waits until the number of entries stops changing, and returns it.
    async fn stable(&self) -> usize {
        let mut last = self.entries().await;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let now = self.entries().await;
            if now == last && now > 0 {
                return now;
            }
            last = now;
        }
        panic!("the cache's entries never settled");
    }

    /// A request as `huggingface_hub` sends it, with the user's own token.
    async fn send(&self, method: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(format!("/hf{target}"))
            .header("host", "hf.test")
            .header("user-agent", "huggingface_hub/2.5.0; python/3.12")
            .header("authorization", "Bearer hf_user_token")
            .header("accept-encoding", "identity")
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

    async fn get(&self, target: &str) -> Reply {
        self.send("GET", target).await
    }

    async fn head(&self, target: &str) -> Reply {
        self.send("HEAD", target).await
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

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap_or(""))
    }
}

#[tokio::test]
async fn a_file_in_lfs_is_named_as_the_hub_names_it_and_kept_by_its_commit() {
    let cache = Cache::start().await;
    let at_commit = format!("/o/m/resolve/{COMMIT}/model.safetensors");
    let linked = format!("\"{}\"", sha256(WEIGHTS));
    // `huggingface_hub`'s HEAD, then its GET: the Hub's fields exactly, never its Xet ones.
    let head = cache.head(&at_commit).await;
    assert_eq!(head.status, 200, "{head:?}");
    let get = cache.get(&at_commit).await;
    assert_eq!(get.status, 200);
    assert_eq!(get.body, WEIGHTS);
    for reply in [&head, &get] {
        assert_eq!(reply.header("x-repo-commit"), COMMIT);
        assert_eq!(reply.header("x-linked-etag"), linked);
        assert_eq!(reply.header("x-linked-size"), WEIGHTS.len().to_string());
        assert_eq!(reply.header("content-length"), WEIGHTS.len().to_string());
        assert_eq!(reply.header("x-xet-hash"), "", "{reply:?}");
        assert_eq!(reply.header("link"), "", "{reply:?}");
        assert_eq!(reply.header("location"), "", "{reply:?}");
    }
    // At a branch: planned from the revision's document, served from the commit's copy.
    for _ in 0..3 {
        let branch = cache.get("/o/m/resolve/main/model.safetensors").await;
        assert_eq!(branch.status, 200, "{branch:?}");
        assert_eq!(branch.body, WEIGHTS);
        assert_eq!(branch.header("x-repo-commit"), COMMIT);
        assert_eq!(branch.header("x-linked-etag"), linked);
    }
    assert_eq!(cache.upstream.count(&at_commit), 1, "fetched once");
    assert_eq!(
        cache
            .upstream
            .count("/xet-bridge/weights?Expires=1&Signature=x"),
        1
    );
    assert_eq!(cache.upstream.count("/api/models/o/m/revision/main"), 1);
    // The cache's token goes to the Hub alone; a client's token goes nowhere.
    for seen in cache.upstream.all() {
        let sent = seen
            .headers
            .get("authorization")
            .map(|v| v.to_str().unwrap());
        if seen.target.starts_with("/xet-bridge/") {
            assert_eq!(sent, None, "the CDN gets no token: {seen:?}");
        } else {
            assert_eq!(sent, Some(TOKEN), "{seen:?}");
        }
    }
    // Bytes that are not what the Hub's SHA-256 names are never served whole, nor kept.
    let entries = cache.stable().await;
    let lie = cache.get(&format!("/o/m/resolve/{COMMIT}/lie.bin")).await;
    assert!(lie.aborted || lie.status >= 500, "{lie:?}");
    assert_ne!(lie.body, b"other bytes\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(cache.entries().await, entries, "the mismatch is not stored");
    cache.stop().await;
}

#[tokio::test]
async fn a_file_in_git_and_the_hubs_404s_keep_what_clients_read() {
    let cache = Cache::start().await;
    // A file in git: the Hub's own answer after its redirect within the Hub.
    let config = cache
        .head(&format!("/o/m/resolve/{COMMIT}/config.json"))
        .await;
    assert_eq!(config.status, 200, "{config:?}");
    assert_eq!(config.header("x-repo-commit"), COMMIT);
    assert_eq!(config.header("etag"), format!("\"{CONFIG_BLOB}\""));
    assert_eq!(config.header("content-length"), CONFIG.len().to_string());
    assert_eq!(
        cache.get("/o/m/resolve/main/config.json").await.body,
        CONFIG
    );
    // A missing file says so, with the commit (`huggingface_hub` remembers it as missing there).
    for target in [
        format!("/o/m/resolve/{COMMIT}/nope.json"),
        "/o/m/resolve/main/nope.json".to_owned(),
    ] {
        for method in ["HEAD", "GET"] {
            let missing = cache.send(method, &target).await;
            assert_eq!(missing.status, 404, "{method} {target}");
            assert_eq!(missing.header("x-error-code"), "EntryNotFound");
            assert_eq!(missing.header("x-repo-commit"), COMMIT);
        }
    }
    assert_eq!(
        cache
            .upstream
            .count(&format!("/o/m/resolve/{COMMIT}/nope.json")),
        1,
        "remembered"
    );
    // A missing revision too: its document is not found, so the file is asked for at it.
    let revision = cache.get("/o/m/resolve/nobranch/config.json").await;
    assert_eq!(revision.status, 404, "{revision:?}");
    assert_eq!(revision.header("x-error-code"), "RevisionNotFound");
    // A gated repository the cache cannot read: the Hub's status, never its challenge.
    let gated = cache
        .head(&format!("/gated/m/resolve/{COMMIT}/config.json"))
        .await;
    assert_eq!(gated.status, 401, "{gated:?}");
    assert_eq!(gated.header("www-authenticate"), "");
    cache.stop().await;
}

#[tokio::test]
async fn a_file_listing_names_the_cache_and_no_xet_hash() {
    let cache = Cache::start().await;
    let listing = cache
        .get(&format!(
            "/api/models/o/m/tree/{COMMIT}?recursive=true&expand=false"
        ))
        .await;
    assert_eq!(listing.status, 200, "{listing:?}");
    assert_eq!(
        listing.header("link"),
        format!(
            "<http://hf.test/hf/api/models/o/m/tree/{COMMIT}?recursive=true&expand=false&cursor=Mg%3D%3D>; rel=\"next\""
        )
    );
    let entries: serde_json::Value = serde_json::from_slice(&listing.body).unwrap();
    assert!(entries[0].get("xetHash").is_none(), "{entries}");
    assert_eq!(entries[0]["lfs"]["oid"], sha256(WEIGHTS));
    // The revision's document as it came; writes are refused.
    let revision = cache.get("/api/models/o/m/revision/main").await;
    assert_eq!(revision.body, revision_document());
    let post = cache.send("POST", "/api/models/o/m/paths-info/main").await;
    assert_eq!(post.status, 405, "{post:?}");
    assert!(
        cache
            .upstream
            .requests("/api/models/o/m/paths-info/main")
            .is_empty()
    );
    assert_eq!(cache.get("/o/m/blob/main/config.json").await.status, 404);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/huggingface.toml"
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
        r#"upstream = "https://huggingface.co""#,
        r#"metadata_ttl = "1m""#,
        r#"metadata_ttl = "10m""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
