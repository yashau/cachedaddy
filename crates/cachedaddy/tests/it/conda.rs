//! The `conda` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake channel host on 127.0.0.1 inside the test. Its
//! `conda-forge` channel has sharded repodata (a shard index and one shard, zstd-compressed
//! msgpack written here); its `pkgs/main` has none. No other network.
#![cfg(all(feature = "proto-conda", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

use crate::common;

/// The packages the fake channel serves; any bytes do here.
const OLD: &[u8] = b"numpy 2.2.0, built ten days ago\n";
const NEW: &[u8] = b"numpy 2.3.0, built an hour ago\n";
const UNDATED: &[u8] = b"numpy 1.10.4, built before records had times\n";
const LIE: &[u8] = b"numpy 2.1.0, as its shard names it\n";
const UNLISTED: &[u8] = b"zlib 1.3, in no shard\n";
const MAIN: &[u8] = b"zlib 1.3, from a channel without shards\n";
/// A subdir's repodata, at least 1 KiB, so the cache derives its codings: numpy's files as its
/// shard dates them (one undated), and others'. The same text for the whole run.
fn repodata() -> String {
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        let record = r#"{"build":"py312_0","depends":["python >=3.12"],"name":"demo","sha256":"00"}"#;
        let mut records: Vec<String> = (0..16)
            .map(|i| format!(r#""demo-1.{i}-py312_0.conda":{record}"#))
            .collect();
        let day = Duration::from_hours(24);
        for (file, ago) in [
            ("numpy-2.2.0-py312_0.conda", 10 * day),
            ("numpy-2.3.0-py312_0.conda", Duration::from_hours(1)),
        ] {
            records.push(format!(
                r#""{file}":{{"name":"numpy","timestamp":{}}}"#,
                millis_ago(ago)
            ));
        }
        format!(
            r#"{{"info":{{"subdir":"linux-64"}},"packages":{{"numpy-1.10.4-py27_0.tar.bz2":{{"name":"numpy"}}}},"packages.conda":{{{}}},"repodata_version":1}}"#,
            records.join(",")
        )
    })
    .clone()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

// MessagePack and zstd, written for the fake channel.

fn str(text: &str) -> Vec<u8> {
    let mut out = vec![0xd9, u8::try_from(text.len()).unwrap()];
    out.extend_from_slice(text.as_bytes());
    out
}

fn bin(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0xc4, u8::try_from(bytes.len()).unwrap()];
    out.extend_from_slice(bytes);
    out
}

fn map(pairs: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0xde];
    out.extend_from_slice(&u16::try_from(pairs.len()).unwrap().to_be_bytes());
    for (key, value) in pairs {
        out.extend(str(key));
        out.extend_from_slice(value);
    }
    out
}

/// One zstd frame of raw blocks (RFC 8878), which every decoder reads.
fn zstd(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let header = (u32::try_from(data.len()).unwrap() << 3) | 1;
    out.extend_from_slice(&header.to_le_bytes()[..3]);
    out.extend_from_slice(data);
    out
}

/// Milliseconds since 1970, `ago` before now.
fn millis_ago(ago: Duration) -> u64 {
    u64::try_from(
        (SystemTime::now() - ago)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// numpy's shard: each file's record with its sha256 and, but for the oldest, its timestamp.
fn shard() -> Vec<u8> {
    let record = |sha: [u8; 32], at: Option<u64>| {
        let mut pairs = vec![("name", str("numpy")), ("sha256", bin(&sha))];
        if let Some(at) = at {
            let mut time = vec![0xcf];
            time.extend_from_slice(&at.to_be_bytes());
            pairs.push(("timestamp", time));
        }
        map(&pairs)
    };
    let day = Duration::from_hours(24);
    zstd(&map(&[
        (
            "packages",
            map(&[("numpy-1.10.4-py27_0.tar.bz2", record(sha256(UNDATED), None))]),
        ),
        (
            "packages.conda",
            map(&[
                (
                    "numpy-2.2.0-py312_0.conda",
                    record(sha256(OLD), Some(millis_ago(10 * day))),
                ),
                (
                    "numpy-2.3.0-py312_0.conda",
                    record(sha256(NEW), Some(millis_ago(Duration::from_hours(1)))),
                ),
                (
                    "numpy-2.1.0-py312_0.conda",
                    record(sha256(b"other bytes"), Some(millis_ago(10 * day))),
                ),
            ]),
        ),
        ("removed", vec![0x90]),
    ]))
}

#[derive(Debug, Clone)]
struct Seen {
    target: String,
}

#[derive(Debug)]
struct Upstream {
    seen: Mutex<Vec<Seen>>,
    shard: Vec<u8>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.target == target)
            .count()
    }

    fn shard_path(&self) -> String {
        format!(
            "/conda-forge/linux-64/{}.msgpack.zst",
            hex(&sha256(&self.shard))
        )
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
    let path = request.uri().path().to_owned();
    // A `HEAD` is counted apart: `HEAD <path>`.
    let target = if request.method() == http::Method::HEAD {
        format!("HEAD {path}")
    } else {
        path.clone()
    };
    state.seen.lock().unwrap().push(Seen {
        target: target.clone(),
    });
    let binary = [("content-type", "application/octet-stream")];
    let package = |bytes: &[u8]| reply(200, &binary, bytes.to_vec());
    match path.as_str() {
        "/conda-forge/linux-64/repodata.json.zst" => {
            reply(200, &binary, zstd(repodata().as_bytes()))
        }
        "/conda-forge/linux-64/repodata.json" => reply(
            200,
            &[("content-type", "application/json"), ("etag", "\"r1\"")],
            repodata().into_bytes(),
        ),
        "/conda-forge/linux-64/repodata_shards.msgpack.zst" => {
            let index = map(&[
                ("version", vec![0x01]),
                ("info", map(&[("shards_base_url", str(""))])),
                ("shards", map(&[("numpy", bin(&sha256(&state.shard)))])),
            ]);
            reply(200, &binary, zstd(&index))
        }
        "/conda-forge/linux-64/numpy-2.2.0-py312_0.conda" => package(OLD),
        "/conda-forge/linux-64/numpy-2.3.0-py312_0.conda" => package(NEW),
        "/conda-forge/linux-64/numpy-1.10.4-py27_0.tar.bz2" => package(UNDATED),
        "/conda-forge/linux-64/numpy-2.1.0-py312_0.conda" => package(LIE),
        "/conda-forge/linux-64/zlib-1.3-h0_0.conda" => package(UNLISTED),
        "/pkgs/main/linux-64/zlib-1.3-h0_0.conda" => package(MAIN),
        path if path == state.shard_path() => reply(200, &binary, state.shard.clone()),
        _ => reply(404, &[], b"Not Found".to_vec()),
    }
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream {
        seen: Mutex::default(),
        shard: shard(),
    });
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
    /// A cache of the fake host's channels, with `extra` in its `[[cache]]` table.
    async fn start(extra: &str) -> Self {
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
            name = "conda"
            type = "conda"
            hosts = ["conda.test"]
            path_prefix = "/conda"
            upstream = "http://{upstream_address}/"
            {extra}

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
            instances,
            _scratch: scratch,
        }
    }

    /// Whether the cache holds an entry under `key` once every fetch has finished
    /// ([`common::settled_keys`]).
    async fn holds(&self, key: &str) -> bool {
        common::settled_keys(&self.fetcher, self.instances.metadata.as_ref(), "conda")
            .await
            .iter()
            .any(|held| held == key)
    }

    /// A `GET` as conda sends it.
    async fn get(&self, target: &str, headers: &[(&str, &str)]) -> Reply {
        self.send("GET", target, headers).await
    }

    async fn send(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(format!("/conda{target}"))
            .header("host", "conda.test")
            .header("user-agent", "conda/25.11.0 requests/2.32.5");
        for (name, value) in headers {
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
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

#[tokio::test]
async fn repodata_is_cached_and_packages_are_verified_against_their_shard() {
    let cache = Cache::start("").await;
    let up = &cache.upstream;

    // Repodata: fetched once, then served from the cache, in a coding the client accepts.
    let plain = cache.get("/conda-forge/linux-64/repodata.json", &[]).await;
    assert_eq!(plain.status, 200, "{}", plain.text());
    assert_eq!(plain.text(), repodata());
    // Its codings are derived once it is stored, by the fetch that stored it.
    assert!(
        cache
            .holds("/conda-forge/linux-64/repodata.json#coding=gzip")
            .await
    );
    let coded = cache
        .get(
            "/conda-forge/linux-64/repodata.json",
            &[("accept-encoding", "gzip")],
        )
        .await;
    assert_eq!(coded.status, 200);
    assert_eq!(coded.header("content-encoding"), "gzip");
    assert_eq!(up.count("/conda-forge/linux-64/repodata.json"), 1);

    // A probe for a compressed form is answered by the upstream and fills nothing; a `GET` of
    // it is cached as any repodata is.
    let zst = "/conda-forge/linux-64/repodata.json.zst";
    for _ in 0..2 {
        let probe = cache.send("HEAD", zst, &[]).await;
        assert_eq!(probe.status, 200);
        assert_eq!(probe.body, Vec::<u8>::new());
    }
    assert_eq!(up.count(&format!("HEAD {zst}")), 2);
    assert_eq!(up.count(zst), 0);
    assert!(!cache.holds(zst).await);
    for _ in 0..2 {
        let fetched = cache.get(zst, &[]).await;
        assert_eq!(fetched.status, 200);
        assert_eq!(fetched.body, zstd(repodata().as_bytes()));
    }
    assert_eq!(up.count(zst), 1);

    // A package: fetched once, beside its shard (through the shard index), then a hit.
    let file = "/conda-forge/linux-64/numpy-2.2.0-py312_0.conda";
    for _ in 0..2 {
        let package = cache.get(file, &[]).await;
        assert_eq!(package.status, 200, "{}", package.text());
        assert_eq!(package.body, OLD);
    }
    assert_eq!(up.count(file), 1);
    assert_eq!(
        up.count("/conda-forge/linux-64/repodata_shards.msgpack.zst"),
        1
    );
    assert_eq!(up.count(&up.shard_path()), 1);
    // The index and the shard are the entries clients asking for them get.
    let shard = cache.get(&up.shard_path(), &[]).await;
    assert_eq!(shard.status, 200);
    assert_eq!(shard.body, up.shard);
    let index = cache
        .get("/conda-forge/linux-64/repodata_shards.msgpack.zst", &[])
        .await;
    assert_eq!(index.status, 200);
    assert_eq!(index.header("content-encoding"), "");
    assert_eq!(up.count(&up.shard_path()), 1);
    assert_eq!(
        up.count("/conda-forge/linux-64/repodata_shards.msgpack.zst"),
        1
    );

    // Bytes that are not what the shard's sha256 names are never served whole, nor kept.
    let lie = "/conda-forge/linux-64/numpy-2.1.0-py312_0.conda";
    let lied = cache.get(lie, &[]).await;
    assert!(
        lied.aborted || lied.status >= 500,
        "a mismatch is refused: {lied:?}"
    );
    assert_ne!(lied.body, LIE);
    assert!(!cache.holds(lie).await, "the mismatch is not stored");

    // A package its shard index does not name, and one of a channel without shards: served
    // unverified (the client checks its own digest), the missing index asked for once.
    let unlisted = cache
        .get("/conda-forge/linux-64/zlib-1.3-h0_0.conda", &[])
        .await;
    assert_eq!(unlisted.status, 200);
    assert_eq!(unlisted.body, UNLISTED);
    let main = cache
        .get("/pkgs/main/linux-64/zlib-1.3-h0_0.conda", &[])
        .await;
    assert_eq!(main.status, 200);
    assert_eq!(main.body, MAIN);
    let again = cache
        .get("/pkgs/main/linux-64/numpy-2.2.0-py312_0.conda", &[])
        .await;
    assert_eq!(again.status, 404);
    assert_eq!(
        up.count("/pkgs/main/linux-64/repodata_shards.msgpack.zst"),
        1
    );

    // Nothing else is served.
    for target in [
        "/",
        "/conda-forge/linux-64/",
        "/conda-forge/linux-64/index.html",
        "/repodata.json",
    ] {
        assert_eq!(cache.get(target, &[]).await.status, 404, "{target}");
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_minimum_release_age_holds_packages_by_their_shards_timestamp() {
    let cache = Cache::start(r#"min_age = { age = "3d" }"#).await;
    let up = &cache.upstream;
    let old = cache
        .get("/conda-forge/linux-64/numpy-2.2.0-py312_0.conda", &[])
        .await;
    assert_eq!(old.status, 200, "{}", old.text());
    assert_eq!(old.body, OLD);
    let new = "/conda-forge/linux-64/numpy-2.3.0-py312_0.conda";
    let held = cache.get(new, &[]).await;
    assert_eq!(held.status, 404, "{}", held.text());
    assert!(
        held.text().contains("withheld by min_age"),
        "{}",
        held.text()
    );
    assert_eq!(up.count(new), 0, "a held package is never fetched");
    // A record without a timestamp is let through: conda's channels leave some files undated.
    let undated = cache
        .get("/conda-forge/linux-64/numpy-1.10.4-py27_0.tar.bz2", &[])
        .await;
    assert_eq!(undated.status, 200, "{}", undated.text());
    assert_eq!(undated.body, UNDATED);
    // So is a file its shard does not name, and one of a channel without shards.
    let unlisted = cache
        .get("/conda-forge/linux-64/zlib-1.3-h0_0.conda", &[])
        .await;
    assert_eq!(unlisted.status, 200, "{}", unlisted.text());
    let main = cache
        .get("/pkgs/main/linux-64/zlib-1.3-h0_0.conda", &[])
        .await;
    assert_eq!(main.status, 200, "{}", main.text());
    // Repodata is served without the held file, plain and in zstd; the rest as upstream wrote it.
    let mut expected: serde_json::Value = serde_json::from_str(&repodata()).unwrap();
    let conda = expected["packages.conda"].as_object_mut().unwrap();
    assert!(conda.remove("numpy-2.3.0-py312_0.conda").is_some());
    let served = cache.get("/conda-forge/linux-64/repodata.json", &[]).await;
    assert_eq!(served.status, 200, "{}", served.text());
    let left: serde_json::Value = serde_json::from_slice(&served.body).unwrap();
    assert_eq!(left, expected);
    let zst = cache
        .get("/conda-forge/linux-64/repodata.json.zst", &[])
        .await;
    assert_eq!(zst.status, 200, "{}", zst.text());
    let decoded = zstd::stream::decode_all(zst.body.as_slice()).unwrap();
    let left: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(left, expected);
    // The shard index is withheld from clients (its shards cannot be written again without the
    // held files), so they read repodata; the cache still reads it to judge packages.
    let index = cache
        .get("/conda-forge/linux-64/repodata_shards.msgpack.zst", &[])
        .await;
    assert_eq!(index.status, 404, "{}", index.text());
    // The shard index and the shard were each fetched once for all three.
    assert_eq!(
        up.count("/conda-forge/linux-64/repodata_shards.msgpack.zst"),
        1
    );
    assert_eq!(up.count(&up.shard_path()), 1);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/conda.toml"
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
        r#"upstream = "https://conda.anaconda.org""#,
        r#"upstream = "https://repo.anaconda.com""#,
        r#"channels = ["conda-forge", "bioconda"]"#,
        "channels = []",
        r#"repodata_ttl = "10m""#,
        r#"shard_index_ttl = "1m""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
