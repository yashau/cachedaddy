//! The `cpan` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake CPAN tree and a fake private tree without
//! `CHECKSUMS` on 127.0.0.1 inside the test. No other network. The requests are cpanm's: the
//! index with `If-Modified-Since` once it has a copy, then each distribution by its path below
//! `authors/id/`.
#![cfg(all(feature = "proto-cpan", feature = "blob-fs", feature = "meta-redb"))]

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

const AUTHOR: &str = "/cpan/authors/id/E/EX/EXAMPLE";
const INDEX: &str = "/cpan/modules/02packages.details.txt.gz";
const LAST_MODIFIED: &str = "Sat, 05 Dec 2026 05:00:00 GMT";

const FOO: &[u8] = b"\x1f\x8b\x08 Foo-Bar-1.0, a distribution";
const BAD: &[u8] = b"\x1f\x8b\x08 Bad-1.0, not what CHECKSUMS says";
const NEW: &[u8] = b"\x1f\x8b\x08 New-1.0, uploaded after CHECKSUMS was read";
const LOCAL: &[u8] = b"\x1f\x8b\x08 Local-1.0, from a tree without CHECKSUMS";

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            write!(out, "{b:02x}").unwrap();
            out
        })
}

/// The author directory's `CHECKSUMS`, as PAUSE writes it (signature cut short): it names
/// Foo-Bar's digest, a digest Bad's bytes do not have, and nothing for New.
fn checksums() -> String {
    format!(
        "0&&<<''; # this PGP-signed message is also valid perl
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA512

# CHECKSUMS file written on Sat Dec  5 05:00:00 2026 GMT by CPAN::Checksums (v2.14)
$cksum = {{
  'Bad-1.0.tar.gz' => {{
    'cpan_path' => 'E/EX/EXAMPLE',
    'mtime' => '2026-12-05',
    'sha256' => '{bad}',
    'size' => {size}
  }},
  'Foo-Bar-1.0.tar.gz' => {{
    'cpan_path' => 'E/EX/EXAMPLE',
    'md5' => '00000000000000000000000000000000',
    'mtime' => '2026-12-05',
    'sha256' => '{foo}',
    'sha256-ungz' => '{bad}',
    'size' => {size}
  }}
}};
__END__
-----BEGIN PGP SIGNATURE-----

iQIzBAEBCgAdFiEE
-----END PGP SIGNATURE-----
",
        foo = sha256_hex(FOO),
        bad = sha256_hex(b"something else"),
        size = FOO.len(),
    )
}

// ---------------------------------------------------------------------------------------------
// The fake trees.

#[derive(Debug, Default)]
struct FakeTrees {
    seen: Mutex<Vec<String>>,
}

impl FakeTrees {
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

fn answer(state: &FakeTrees, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request.uri().path().to_owned();
    state.seen.lock().unwrap().push(target.clone());
    let author = "/up/authors/id/E/EX/EXAMPLE";
    match target.as_str() {
        "/up/modules/02packages.details.txt.gz" => {
            if request
                .headers()
                .get("if-modified-since")
                .is_some_and(|v| v.to_str().unwrap() == LAST_MODIFIED)
            {
                reply(304, &[("last-modified", LAST_MODIFIED)], "")
            } else {
                reply(
                    200,
                    &[("last-modified", LAST_MODIFIED)],
                    &b"\x1f\x8b\x08 the package index"[..],
                )
            }
        }
        path if path == format!("{author}/CHECKSUMS") => reply(200, &[], checksums()),
        path if path == format!("{author}/Foo-Bar-1.0.tar.gz") => reply(200, &[], FOO),
        path if path == format!("{author}/Bad-1.0.tar.gz") => reply(200, &[], BAD),
        path if path == format!("{author}/New-1.0.tar.gz") => reply(200, &[], NEW),
        path if path == format!("{author}/Foo-Bar-1.0.readme") => reply(200, &[], "README"),
        "/dark/authors/id/L/LO/LOCAL/Local-1.0.tar.gz" => reply(200, &[], LOCAL),
        _ => reply(404, &[], "not here"),
    }
}

async fn start_trees() -> (SocketAddr, Arc<FakeTrees>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(FakeTrees::default());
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
    trees: Arc<FakeTrees>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        let (upstream, trees) = start_trees().await;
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
            name = "cpan"
            type = "cpan"
            hosts = ["cpan.test"]

            [[cache.repository]]
            path = "/cpan"
            upstream = "http://localhost:{port}/up"

            [[cache.repository]]
            path = "/darkpan"
            upstream = "http://localhost:{port}/dark"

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
            trees,
            address,
            server: Some(server),
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    /// A request as cpanm sends it, with its extra fields.
    async fn send(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", "cpan.test")
            .header("user-agent", "cpanminus/1.7048");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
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
        self.send("GET", target, &[]).await
    }

    /// Whether `path` is stored, once every fetch has left.
    async fn stored(&self, path: &str) -> bool {
        let key = EntryKey {
            cache: CacheName::new("cpan").unwrap(),
            key: CacheKey::new(path),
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

    fn text(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn cpanm_reads_the_index_and_a_verified_distribution_cold_then_warm() {
    let cache = Cache::start().await;
    let index = cache.get(INDEX).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.bytes(), b"\x1f\x8b\x08 the package index");
    assert_eq!(
        index.header("content-encoding"),
        "",
        "served as upstream sent it"
    );
    let dist = format!("{AUTHOR}/Foo-Bar-1.0.tar.gz");
    assert_eq!(cache.get(&dist).await.bytes(), FOO);
    assert!(cache.stored(INDEX).await);
    assert!(cache.stored(&dist).await);
    assert!(
        cache.stored(&format!("{AUTHOR}/CHECKSUMS")).await,
        "the CHECKSUMS it was verified by is an entry clients read too"
    );
    assert_eq!(
        cache.trees.count("/up/authors/id/E/EX/EXAMPLE/CHECKSUMS"),
        1
    );
    let upstream = cache.trees.total();
    // cpanm's next run: the index with its copy's date, then the same distribution.
    let again = cache
        .send("GET", INDEX, &[("if-modified-since", LAST_MODIFIED)])
        .await;
    assert_eq!(again.status, 304);
    assert_eq!(cache.get(&dist).await.bytes(), FOO);
    assert!(
        cache
            .get(&format!("{AUTHOR}/CHECKSUMS"))
            .await
            .text()
            .contains("'Foo-Bar-1.0.tar.gz'")
    );
    assert_eq!(cache.trees.total(), upstream, "the warm reads ask nobody");
    cache.stop().await;
}

#[tokio::test]
async fn a_distribution_whose_bytes_are_not_what_checksums_names_is_never_stored() {
    let cache = Cache::start().await;
    let path = format!("{AUTHOR}/Bad-1.0.tar.gz");
    let wrong = cache.get(&path).await;
    assert!(wrong.body.is_none() || wrong.status >= 500, "{wrong:?}");
    assert!(!cache.stored(&path).await);
    let again = cache.get(&path).await;
    assert!(again.body.is_none() || again.status >= 500, "{again:?}");
    assert_eq!(
        cache
            .trees
            .count("/up/authors/id/E/EX/EXAMPLE/Bad-1.0.tar.gz"),
        2,
        "asked again: nothing was kept"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_distribution_checksums_does_not_name_or_a_tree_without_checksums_is_kept_unverified() {
    let cache = Cache::start().await;
    let new = format!("{AUTHOR}/New-1.0.tar.gz");
    assert_eq!(cache.get(&new).await.bytes(), NEW);
    assert!(cache.stored(&new).await);
    let local = "/darkpan/authors/id/L/LO/LOCAL/Local-1.0.tar.gz";
    assert_eq!(cache.get(local).await.bytes(), LOCAL);
    assert!(cache.stored(local).await);
    assert_eq!(
        cache.trees.count("/dark/authors/id/L/LO/LOCAL/CHECKSUMS"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn writes_and_paths_outside_the_layout_are_refused_without_asking_upstream() {
    let cache = Cache::start().await;
    for method in ["POST", "PUT"] {
        let write = cache.send(method, INDEX, &[]).await;
        assert_eq!(write.status, 405, "{method}");
        assert_eq!(write.header("allow"), "GET, HEAD", "{method}");
    }
    for path in [
        "/cpan/authors/id/E/EX/EXAMPLE/",
        "/cpan/src/5.0/perl-5.40.1.tar.gz",
        "/cpan/index.html",
        "/other/modules/02packages.details.txt.gz",
    ] {
        assert_eq!(cache.get(path).await.status, 404, "{path}");
    }
    assert_eq!(
        cache.get("/cpan/authors/id/%2e%2e/x.tar.gz").await.status,
        400
    );
    assert_eq!(cache.trees.total(), 0);
    // A README an author may upload again: served, never checked against CHECKSUMS.
    let readme = cache.get(&format!("{AUTHOR}/Foo-Bar-1.0.readme")).await;
    assert_eq!(readme.bytes(), b"README");
    assert_eq!(
        cache.trees.count("/up/authors/id/E/EX/EXAMPLE/CHECKSUMS"),
        0
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/cpan.toml");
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
        r#"type = "cpan""#,
        r#"index_ttl = "5m""#,
        r#"negative_ttl = "1m""#,
        r#"path = "/cpan""#,
        r#"upstream = "https://www.cpan.org""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
