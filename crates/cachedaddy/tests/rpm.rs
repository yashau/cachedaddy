//! The `rpm` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake repository on 127.0.0.1 inside the test, which can
//! publish new metadata, or fail, mid-test. No other network.
#![cfg(all(feature = "proto-rpm", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

/// The metadata TTL of a test that waits for `repomd.xml` to expire.
const TTL: Duration = Duration::from_millis(1500);

/// The metadata TTL of every other test.
const HOUR: Duration = Duration::from_secs(3600);

const REPO: &str = "/fake/43/x86_64";

// ---------------------------------------------------------------------------------------------
// The fake repository, whose metadata can be republished.

#[derive(Debug, Default)]
struct FakeRepository {
    /// The published metadata, from 1.
    version: AtomicUsize,
    /// Every request fails with a 503.
    down: AtomicBool,
    /// Only the signature fails with a 503.
    signature_down: AtomicBool,
    seen: Mutex<Vec<String>>,
}

impl FakeRepository {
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

    fn publish(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

fn hex(bytes: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}

fn primary(version: usize) -> String {
    format!("<metadata packages=\"1\"><package><version ver=\"{version}\"/></package></metadata>")
}

fn comps(version: usize) -> String {
    format!("<comps><group><id>v{version}</id></group></comps>")
}

/// A `repomd.xml` listing each metadata file with the SHA-256 of its bytes, as `createrepo_c`
/// writes it, and one whose listed checksum is not its content's.
fn repomd(version: usize) -> String {
    let primary = primary(version);
    let primary_hex = hex(primary.as_bytes());
    let comps = comps(version);
    let lie = hex(b"the truth");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<repomd xmlns="http://linux.duke.edu/metadata/repo" xmlns:rpm="http://linux.duke.edu/metadata/rpm">
  <revision>{version}</revision>
  <data type="primary">
    <checksum type="sha256">{primary_hex}</checksum>
    <location href="repodata/{primary_hex}-primary.xml.gz"/>
  </data>
  <data type="group">
    <checksum type="sha256">{}</checksum>
    <location href="repodata/comps.xml"/>
  </data>
  <data type="other">
    <checksum type="sha256">{lie}</checksum>
    <location href="repodata/{lie}-other.xml.gz"/>
  </data>
</repomd>
"#,
        hex(comps.as_bytes())
    )
}

/// The detached signature of `repomd(version)`: here, a text naming the hash it signs.
fn signature(version: usize) -> String {
    format!(
        "-----BEGIN PGP SIGNATURE-----\nsigns {}\n-----END PGP SIGNATURE-----\n",
        hex(repomd(version).as_bytes())
    )
}

const RPM: &[u8] = b"\xed\xab\xee\xdb a fake package";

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

fn answer(
    state: &FakeRepository,
    request: &http::Request<Incoming>,
) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state.seen.lock().unwrap().push(target.clone());
    let version = state.version.load(Ordering::SeqCst);
    if state.down.load(Ordering::SeqCst) {
        return reply(503, &[], "down");
    }
    let conditional = |etag: String, body: String| {
        if request
            .headers()
            .get("if-none-match")
            .is_some_and(|v| v.to_str().unwrap() == etag)
        {
            reply(304, &[("etag", &etag)], "")
        } else {
            reply(200, &[("etag", &etag)], body)
        }
    };
    let repodata = "/repo/43/x86_64/repodata/";
    let Some(name) = target.strip_prefix(repodata) else {
        return match target.as_str() {
            "/repo/43/x86_64/Packages/h/hello-1.0-1.fc43.x86_64.rpm" => {
                reply(200, &[("content-type", "application/x-rpm")], RPM)
            }
            _ => reply(404, &[], "not here"),
        };
    };
    match name {
        "repomd.xml" => conditional(format!("\"m{version}\""), repomd(version)),
        "repomd.xml.asc" if state.signature_down.load(Ordering::SeqCst) => reply(503, &[], "down"),
        "repomd.xml.asc" => conditional(format!("\"s{version}\""), signature(version)),
        "comps.xml" => conditional(format!("\"c{version}\""), comps(version)),
        name if name == format!("{}-other.xml.gz", hex(b"the truth")) => reply(200, &[], "a lie"),
        name => {
            // Every version's primary stays published under its own name.
            match (1..=version)
                .find(|&v| name == format!("{}-primary.xml.gz", hex(primary(v).as_bytes())))
            {
                Some(v) => reply(200, &[], primary(v)),
                None => reply(404, &[], ""),
            }
        }
    }
}

async fn start_repository() -> (SocketAddr, Arc<FakeRepository>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeRepository::default());
    state.publish();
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

/// A port nothing listens on: bound without listening, so a connection to it is refused, and
/// held as long as the socket is, so nothing else can take it meanwhile.
fn closed_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

// ---------------------------------------------------------------------------------------------
// The cache.

struct Cache {
    repository: Arc<FakeRepository>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    ttl: Duration,
    /// The dead mirror's port, held while the cache runs.
    _closed: Option<(tokio::net::TcpSocket, u16)>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        Self::start_with(HOUR, false).await
    }

    /// A cache with this metadata TTL; with `dead_first`, its first upstream mirror refuses
    /// every connection.
    async fn start_with(ttl: Duration, dead_first: bool) -> Self {
        let (upstream, repository) = start_repository().await;
        let live = format!("\"http://localhost:{}/repo\"", upstream.port());
        let closed = dead_first.then(closed_port);
        let upstreams = if let Some((_, port)) = &closed {
            format!("[\"http://localhost:{port}/repo\", {live}]")
        } else {
            live
        };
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
            name = "rpm"
            type = "rpm"
            hosts = ["rpm.test"]
            metadata_ttl = "{ttl}ms"

            [[cache.repository]]
            path = "/fake"
            upstream = {upstreams}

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
        .unwrap();
        let address = server.addresses().await[0];
        Self {
            repository,
            address,
            server: Some(server),
            fetcher,
            instances,
            ttl,
            _closed: closed,
            _scratch: scratch,
        }
    }

    async fn send(&self, method: &str, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "rpm.test")
            .header(
                "user-agent",
                "libdnf (Fedora Linux 43; container; Linux.x86_64)",
            )
            .header("authorization", "Basic Y2xpZW50OnNlY3JldA==")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.expect("a response head");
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

    async fn get(&self, path: &str) -> Reply {
        self.send("GET", &format!("{REPO}/{path}")).await
    }

    /// Waits for every fetch to leave, then checks that `path` (below the repository) is stored.
    async fn committed(&self, path: &str) {
        let key = EntryKey {
            cache: CacheName::new("rpm").unwrap(),
            key: CacheKey::new(format!("{REPO}/{path}")),
        };
        self.fetcher.idle().await;
        assert!(
            self.instances
                .metadata
                .get_entry(key.clone())
                .await
                .unwrap()
                .is_some(),
            "{key:?} was never committed"
        );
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

    fn text(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

/// What dnf does with `repo_gpgcheck=1`: `repomd.xml`, then its signature.
async fn refresh(cache: &Cache) -> (Reply, Reply) {
    let index = cache.get("repodata/repomd.xml").await;
    let signature = cache.get("repodata/repomd.xml.asc").await;
    (index, signature)
}

/// Whether a signature signs this `repomd.xml`.
fn signs(signature: &Reply, index: &Reply) -> bool {
    signature.status == 200
        && index.status == 200
        && signature
            .text()
            .contains(&format!("signs {}", hex(index.bytes())))
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn metadata_and_packages_are_served_cold_then_warm() {
    let cache = Cache::start().await;
    let index = cache.get("repodata/repomd.xml").await;
    assert_eq!(index.status, 200);
    assert_eq!(index.text(), repomd(1), "served as upstream wrote it");
    let primary_path = format!("repodata/{}-primary.xml.gz", hex(primary(1).as_bytes()));
    let primary = cache.get(&primary_path).await;
    assert_eq!(primary.text(), self::primary(1));
    let comps = cache.get("repodata/comps.xml").await;
    assert_eq!(comps.text(), self::comps(1));
    let package = cache.get("Packages/h/hello-1.0-1.fc43.x86_64.rpm").await;
    assert_eq!(package.bytes(), RPM);
    assert_eq!(package.header("content-type"), "application/x-rpm");
    for path in [
        "repodata/repomd.xml",
        &primary_path,
        "repodata/comps.xml",
        "Packages/h/hello-1.0-1.fc43.x86_64.rpm",
    ] {
        cache.committed(path).await;
    }
    let upstream = cache.repository.total();
    assert_eq!(cache.get("repodata/repomd.xml").await.text(), repomd(1));
    assert_eq!(cache.get(&primary_path).await.text(), self::primary(1));
    assert_eq!(cache.get("repodata/comps.xml").await.text(), self::comps(1));
    assert_eq!(
        cache
            .get("Packages/h/hello-1.0-1.fc43.x86_64.rpm")
            .await
            .bytes(),
        RPM
    );
    assert_eq!(
        cache.repository.total(),
        upstream,
        "the warm reads ask nobody"
    );
    assert_eq!(
        cache
            .repository
            .count("/repo/43/x86_64/repodata/repomd.xml"),
        1,
        "repomd.xml was fetched once, for the client and for the checksums"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_metadata_file_that_does_not_match_repomd_is_refused() {
    let cache = Cache::start().await;
    let path = format!("repodata/{}-other.xml.gz", hex(b"the truth"));
    let lie = cache.get(&path).await;
    assert_eq!(lie.status, 200, "{lie:?}");
    assert_eq!(lie.body, None, "a mismatch is never served whole");
    // The cut body can reach the client before the failed fetch leaves; a request then would
    // join it rather than ask again.
    cache.fetcher.idle().await;
    cache.get(&path).await;
    assert_eq!(
        cache.repository.count(&format!("/repo/43/x86_64/{path}")),
        2,
        "nothing was stored: asked again"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_signature_always_signs_the_repomd_served_beside_it() {
    let cache = Cache::start_with(TTL, false).await;
    let (index, signature) = refresh(&cache).await;
    assert!(signs(&signature, &index), "{signature:?}");
    cache.committed("repodata/repomd.xml").await;
    let stored = Instant::now();
    // Republished upstream: while the cached repomd.xml is fresh, the old pair is served.
    cache.repository.publish();
    let (index, signature) = refresh(&cache).await;
    assert_eq!(index.text(), repomd(1));
    assert!(signs(&signature, &index));
    assert_eq!(
        cache
            .repository
            .count("/repo/43/x86_64/repodata/repomd.xml.asc"),
        1
    );
    // Past the TTL, the new pair.
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (index, signature) = refresh(&cache).await;
    assert_eq!(index.text(), repomd(2));
    assert!(signs(&signature, &index), "{signature:?}");
    // A file by a plain name is never older than the repomd.xml served.
    assert_eq!(cache.get("repodata/comps.xml").await.text(), comps(2));
    cache.stop().await;
}

#[tokio::test]
async fn when_upstream_fails_the_last_good_metadata_is_served() {
    let cache = Cache::start_with(TTL, false).await;
    let (index, signature) = refresh(&cache).await;
    assert!(signs(&signature, &index));
    let primary_path = format!("repodata/{}-primary.xml.gz", hex(primary(1).as_bytes()));
    assert_eq!(cache.get(&primary_path).await.status, 200);
    cache.committed("repodata/repomd.xml").await;
    let stored = Instant::now();
    cache.repository.publish();
    cache.repository.down.store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (index, signature) = refresh(&cache).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.text(), repomd(1), "the last good repomd.xml");
    assert!(signs(&signature, &index), "and its own signature");
    assert_eq!(cache.get(&primary_path).await.text(), primary(1));
    assert!(
        cache
            .repository
            .count("/repo/43/x86_64/repodata/repomd.xml")
            >= 2,
        "upstream was asked"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_signature_that_fails_alone_is_never_served_with_a_newer_repomd() {
    let cache = Cache::start_with(TTL, false).await;
    let (index, signature) = refresh(&cache).await;
    assert!(signs(&signature, &index));
    cache.committed("repodata/repomd.xml").await;
    let stored = Instant::now();
    cache.repository.publish();
    cache
        .repository
        .signature_down
        .store(true, Ordering::SeqCst);
    tokio::time::sleep_until(stored + cache.ttl + Duration::from_millis(150)).await;
    let (index, signature) = refresh(&cache).await;
    assert_eq!(index.text(), repomd(2));
    assert_ne!(
        signature.status, 200,
        "no signature rather than the old one: {signature:?}"
    );
    cache
        .repository
        .signature_down
        .store(false, Ordering::SeqCst);
    let signature = cache.get("repodata/repomd.xml.asc").await;
    assert!(signs(&signature, &index), "{signature:?}");
    cache.stop().await;
}

#[tokio::test]
async fn the_next_mirror_is_tried_when_one_is_down() {
    let cache = Cache::start_with(HOUR, true).await;
    let (index, signature) = refresh(&cache).await;
    assert_eq!(index.text(), repomd(1));
    assert!(signs(&signature, &index));
    assert_eq!(
        cache
            .get("Packages/h/hello-1.0-1.fc43.x86_64.rpm")
            .await
            .bytes(),
        RPM
    );
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_allowlist_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache
            .send(method, &format!("{REPO}/repodata/repomd.xml"))
            .await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    assert_eq!(cache.get("images/boot.iso").await.status, 404);
    assert_eq!(
        cache.send("GET", "/other/repodata/repomd.xml").await.status,
        404
    );
    assert_eq!(cache.get("repodata/%2e%2e/x.rpm").await.status, 400);
    assert_eq!(cache.repository.total(), 0);
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/rpm.toml");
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
        r#"metadata_ttl = "2m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/fedora""#,
        r#"paths = ["/**/repodata/*", "/**/*.rpm", "/**/*.drpm", "/**/media.1/media", "/**/content", "/**/gpg-pubkey-*.asc"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
