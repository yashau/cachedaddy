//! The `helm` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake chart repository on 127.0.0.1 inside the test,
//! whose index links one chart relatively, one on another host (here `localhost`, standing for
//! GitHub's release assets) and one whose bytes are not what its digest names. No other network.
#![cfg(all(feature = "proto-helm", feature = "blob-fs", feature = "meta-redb"))]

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

/// The charts the fake repository serves: as `helm package` writes them they are gzip
/// archives; any bytes do here.
const OWN: &[u8] = b"demo 1.0.0, kept beside the index\n";
const ELSEWHERE: &[u8] = b"demo 0.9.0, kept on another host\n";
const LIE: &[u8] = b"demo 0.1.0, as its digest names it\n";
const PROVENANCE: &[u8] = b"-----BEGIN PGP SIGNED MESSAGE-----\n";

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

/// The repository's index, in `helm repo index`'s layout, for a repository at `host`.
fn index(host: &str) -> String {
    let port = host.rsplit_once(':').unwrap().1;
    format!(
        "apiVersion: v1
entries:
  demo:
  - apiVersion: v2
    created: \"2026-11-30T05:00:00Z\"
    digest: {own}
    name: demo
    urls:
    - charts/demo-1.0.0.tgz
    version: 1.0.0
  - apiVersion: v2
    created: \"2026-11-29T05:00:00Z\"
    digest: {elsewhere}
    name: demo
    urls:
    - http://localhost:{port}/assets/demo-0.9.0.tgz
    version: 0.9.0
  - apiVersion: v2
    created: \"2026-11-28T05:00:00Z\"
    digest: {lie}
    name: demo
    urls:
    - charts/demo-0.1.0.tgz
    version: 0.1.0
generated: \"2026-11-30T05:00:00Z\"
",
        own = sha256(OWN),
        elsewhere = sha256(ELSEWHERE),
        lie = sha256(LIE),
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
    let archive = ("content-type", "application/gzip");
    match target.as_str() {
        "/repo/index.yaml" => reply(
            200,
            &[("content-type", "text/yaml"), ("etag", "\"index-1\"")],
            index(host).into_bytes(),
        ),
        "/repo/charts/demo-1.0.0.tgz" => reply(200, &[archive], OWN.to_vec()),
        "/repo/charts/demo-1.0.0.tgz.prov" => reply(200, &[], PROVENANCE.to_vec()),
        "/assets/demo-0.9.0.tgz" => reply(200, &[archive], ELSEWHERE.to_vec()),
        "/repo/charts/demo-0.1.0.tgz" => reply(200, &[archive], b"other bytes\n".to_vec()),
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
            name = "demo"
            type = "helm"
            hosts = ["helm.test"]
            path_prefix = "/helm/demo"
            upstream = "http://{upstream_address}/repo/"
            chart_hosts = ["localhost"]
            fetch = {{ headers = {{ authorization = "Bearer repository-token" }} }}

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
            .entries_by_last_used(CacheName::new("demo").unwrap());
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

    /// Waits until the cache holds `count` entries.
    async fn settled(&self, count: usize) {
        for _ in 0..200 {
            if self.entries().await == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "the cache holds {} entries, not {count}",
            self.entries().await
        );
    }

    /// A `GET` as Helm sends it, with credentials `helm repo add --username` would add.
    async fn get(&self, target: &str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .uri(format!("/helm/demo{target}"))
            .header("host", "helm.test")
            .header("user-agent", "Helm/3.19.2")
            .header("authorization", "Basic dXNlcjpwYXNz")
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
    body: Vec<u8>,
    aborted: bool,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// The link the rewritten index gives for a chart, as a target below the cache's prefix.
fn link(index: &str, file: &str) -> String {
    let line = index
        .lines()
        .find(|line| line.contains(file))
        .unwrap_or_else(|| panic!("{file} not in:\n{index}"));
    let url = line.trim().trim_start_matches("- ").trim_matches('"');
    url.strip_prefix("http://helm.test/helm/demo")
        .unwrap_or_else(|| panic!("{url} does not name the cache"))
        .to_owned()
}

#[tokio::test]
async fn the_index_names_the_cache_and_charts_are_cached_and_verified() {
    let cache = Cache::start().await;
    let first = cache.get("/index.yaml").await;
    assert_eq!(first.status, 200, "{}", first.text());
    let index = first.text();
    let own = link(&index, "demo-1.0.0.tgz");
    let elsewhere = link(&index, "demo-0.9.0.tgz");
    let lie = link(&index, "demo-0.1.0.tgz");
    assert_eq!(
        own,
        format!(
            "/charts/demo/{}/http/{}/repo/charts/demo-1.0.0.tgz",
            sha256(OWN),
            cache.upstream.requests("/repo/index.yaml")[0]
                .headers
                .get("host")
                .unwrap()
                .to_str()
                .unwrap()
        )
    );
    // Everything but the links is as the repository wrote it.
    assert!(
        index.contains("    created: \"2026-11-29T05:00:00Z\"\n"),
        "{index}"
    );
    assert!(
        index.ends_with("generated: \"2026-11-30T05:00:00Z\"\n"),
        "{index}"
    );
    // The index is stored with the codings derived from it: count from what it left.
    let index_entries = cache.stable().await;
    let again = cache.get("/index.yaml").await;
    assert_eq!(again.body, first.body);
    let fetched = cache.upstream.requests("/repo/index.yaml");
    assert_eq!(fetched.len(), 1, "the index is fetched once");
    assert_eq!(
        fetched[0].headers.get("authorization").unwrap(),
        "Bearer repository-token",
        "the repository gets the cache's credentials, never the client's"
    );

    // A chart beside the index: fetched once with the repository's credentials, then a hit.
    for _ in 0..2 {
        let chart = cache.get(&own).await;
        assert_eq!(chart.status, 200, "{}", chart.text());
        assert_eq!(chart.body, OWN);
        cache.settled(index_entries + 1).await;
    }
    let fetched = cache.upstream.requests("/repo/charts/demo-1.0.0.tgz");
    assert_eq!(fetched.len(), 1);
    assert_eq!(
        fetched[0].headers.get("authorization").unwrap(),
        "Bearer repository-token"
    );

    // Its provenance file, at the chart's link with `.prov`.
    let prov = cache.get(&format!("{own}.prov")).await;
    assert_eq!(prov.status, 200, "{}", prov.text());
    assert_eq!(prov.body, PROVENANCE);
    cache.settled(index_entries + 2).await;

    // A chart on another host: fetched without the repository's credentials.
    let chart = cache.get(&elsewhere).await;
    assert_eq!(chart.status, 200, "{}", chart.text());
    assert_eq!(chart.body, ELSEWHERE);
    let fetched = cache.upstream.requests("/assets/demo-0.9.0.tgz");
    assert_eq!(fetched.len(), 1);
    assert!(
        fetched[0].headers.get("authorization").is_none(),
        "another host never gets the repository's credentials: {fetched:?}"
    );
    cache.settled(index_entries + 3).await;

    // Bytes that are not what the digest names are never served whole, nor kept.
    let lied = cache.get(&lie).await;
    assert!(
        lied.aborted || lied.status >= 500,
        "a mismatch is refused: {lied:?}"
    );
    assert_ne!(lied.body, b"other bytes\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        cache.entries().await,
        index_entries + 3,
        "the mismatch is not stored"
    );

    // Nothing else is served.
    for target in ["/", "/charts/demo-1.0.0.tgz", "/repo/index.yaml"] {
        assert_eq!(cache.get(target).await.status, 404, "{target}");
    }
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/helm.toml");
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
        r#"upstream = "https://charts.jetstack.io""#,
        r#"upstream = "https://prometheus-community.github.io/helm-charts""#,
        r#"chart_hosts = ["github.com"]"#,
        "chart_hosts = []",
        r#"index_ttl = "10m""#,
        r#"index_ttl = "1h""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
