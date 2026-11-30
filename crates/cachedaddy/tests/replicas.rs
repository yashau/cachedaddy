//! Two replicas in one process on the shared backends replicas use: an S3 bucket (a prefix of
//! the test's own), PostgreSQL metadata and the PostgreSQL coordinator (a schema of the test's
//! own), each replica with its own fetcher, server and evictor, built through the binary's
//! configuration path. One replica's eviction and sweep must not delete bytes the other is
//! reading or renewing (design.md, *Eviction*, *Across replicas*); the core's own tests hold each
//! race open with gates, and these show the leases work on the real lease table and bucket.
//!
//! They need both servers, so they run only where `CACHEDADDY_TEST_PG=1` and
//! `CACHEDADDY_TEST_S3=1` are both set (`mise run test:replicas`, the test VMs), with the variables
//! of `cachedaddy-meta-pg`'s `testing` and of `cachedaddy-blob-s3`'s tests; elsewhere they skip.
#![cfg(all(
    feature = "proto-http",
    feature = "blob-s3",
    feature = "meta-pg",
    feature = "coord-pg"
))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_api::{Acquired, CacheKey, CacheName, Digest, EntryKey, LeaseKey};
use cachedaddy_core::evict::built_in;
use cachedaddy_core::{
    Evictor, Fetcher, Handler as _, Inherited, Metrics, Options, Server, connection_memory,
};
use cachedaddy_meta_pg::testing::Scratch;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

/// Why these tests cannot run here, if they cannot.
fn skip() -> Option<String> {
    let pg = std::env::var("CACHEDADDY_TEST_PG").as_deref() == Ok("1");
    let s3 = std::env::var("CACHEDADDY_TEST_S3").as_deref() == Ok("1");
    (!(pg && s3)).then(|| {
        "needs PostgreSQL and an S3-compatible server: set CACHEDADDY_TEST_PG=1 and CACHEDADDY_TEST_S3=1 with their variables (mise run test:replicas does)".to_owned()
    })
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set"))
}

/// The large object: more than the loopback socket buffers hold, so a slow client's read is still
/// going on the replica's side.
const BIG: usize = 32 << 20;

fn big() -> Vec<u8> {
    (0..BIG).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

fn digest_of(bytes: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(bytes).into())
}

// ---------------------------------------------------------------------------------------------
// The fake upstream.

#[derive(Debug, Default)]
struct Upstream {
    seen: Mutex<Vec<(String, HeaderMap)>>,
}

impl Upstream {
    fn requests(&self, path: &str) -> Vec<HeaderMap> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == path)
            .map(|(_, headers)| headers.clone())
            .collect()
    }
}

fn reply(status: u16, etag: &str, body: impl Into<Bytes>) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(body.into()));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response
        .headers_mut()
        .insert("etag", http::HeaderValue::from_str(etag).unwrap());
    response
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    state
        .seen
        .lock()
        .unwrap()
        .push((path.clone(), headers.clone()));
    match path.as_str() {
        "/files/big.bin" => reply(200, "\"b1\"", big()),
        "/lists/index.json" if headers.get("if-none-match").is_some_and(|v| v == "\"l1\"") => {
            reply(304, "\"l1\"", "")
        }
        "/lists/index.json" => reply(200, "\"l1\"", "the index"),
        _ => reply(404, "\"none\"", "no such file"),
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
// A replica.

struct Replica {
    address: SocketAddr,
    server: Option<Server>,
    evictor: Evictor,
    fetcher: Arc<Fetcher>,
    instances: Instances,
    _scratch: tempfile::TempDir,
}

impl Replica {
    /// A replica named `name` on the shared schema and bucket prefix, sweeping orphans older
    /// than `grace` and evicting entries unused for a second.
    async fn start(
        name: &str,
        upstream: SocketAddr,
        schema: &str,
        prefix: &str,
        grace: &str,
    ) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let tls =
            std::env::var("CACHEDADDY_TEST_PG_TLS").unwrap_or_else(|_| "verify-full".to_owned());
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "128MiB"

            # Passes only when the test runs one.
            [eviction]
            interval = "1h"
            orphan_grace = "{grace}"

            [touches]
            interval = "1h"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 16

            [[cache]]
            name = "files"
            type = "http"
            hosts = ["files.test"]
            max_idle = "1s"
            upstream = "http://{upstream}"
            paths = ["/files/**", "/lists/**"]
            ttl = "0s"
            rules = [{{ path = "/files/**", class = "immutable" }}]
            fetch = {{ connect_timeout = "2s", response_timeout = "10s" }}

            [blob]
            type = "s3"
            endpoint = "{endpoint}"
            region = "{region}"
            bucket = "{bucket}"
            prefix = "{prefix}"

            [metadata]
            type = "postgres"
            schema = "{schema}"
            tls = "{tls}"

            [coordination]
            type = "postgres"
            schema = "{schema}"
            tls = "{tls}"
            owner = "{name}"

            [spool]
            path = "{spool}"
            "#,
            endpoint = var("CACHEDADDY_TEST_S3_ENDPOINT"),
            region = std::env::var("CACHEDADDY_TEST_S3_REGION")
                .unwrap_or_else(|_| "us-east-1".to_owned()),
            bucket = var("CACHEDADDY_TEST_S3_BUCKET"),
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
                Arc::clone(&instances.coordinator),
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
        let limits = cachedaddy::serve::eviction_limits(config, &instances.caches);
        let evictor = Evictor::new(
            &fetcher,
            &metrics,
            config.eviction,
            built_in(&limits).await.unwrap(),
            cachedaddy::serve::eviction_caches(config),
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
            address,
            server: Some(server),
            evictor,
            fetcher,
            instances,
            _scratch: scratch,
        }
    }

    async fn send(&self, path: &str) -> http::Response<Incoming> {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::get(path)
            .header("host", "files.test")
            .body(Empty::<Bytes>::new())
            .unwrap();
        sender.send_request(request).await.unwrap()
    }

    /// A whole response's status and body.
    async fn get(&self, path: &str) -> (u16, Vec<u8>) {
        let response = self.send(path).await;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, body)
    }

    /// Waits until the entry for `path` is committed and its fetch's lease released, so another
    /// replica's next request finds the entry rather than waiting for the lease.
    async fn committed(&self, path: &str) {
        // This replica's fetch leaves after its commit and its lease's release.
        self.fetcher.idle().await;
        let key = EntryKey {
            cache: CacheName::new("files").unwrap(),
            key: CacheKey::new(path),
        };
        let metadata = &self.instances.metadata;
        eventually(async || metadata.get_entry(key.clone()).await.unwrap().is_some()).await;
        let coordinator = &self.instances.coordinator;
        eventually(async || {
            match coordinator
                .acquire(LeaseKey::fetch(key.clone()))
                .await
                .unwrap()
            {
                Acquired::Granted(lease) => {
                    coordinator.release(lease).await.unwrap();
                    true
                }
                Acquired::Held { .. } => false,
            }
        })
        .await;
    }

    async fn reading(&self, digest: Digest) -> bool {
        self.instances.coordinator.reading(digest).await.unwrap()
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(2)).await;
        }
        self.evictor.shutdown().await;
        self.fetcher.shutdown().await;
    }
}

/// Waits up to ten seconds for `done`.
async fn eventually(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within ten seconds");
}

/// A bucket prefix of the test's own.
fn prefix() -> String {
    let base = std::env::var("CACHEDADDY_TEST_S3_PREFIX")
        .unwrap_or_else(|_| "cachedaddy-test/".to_owned());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{base}replicas-{}-{nanos}/", std::process::id())
}

/// Replica B streams a large object slowly; replica A evicts it and sweeps. B's read lease, in
/// the real lease table, keeps A's sweep off the object in the real bucket until the read ends;
/// then the sweep deletes it. And B's 304 for an index whose bytes A deleted fetches it whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_replicas_sweep_leaves_what_another_reads_and_renews() {
    if let Some(reason) = skip() {
        println!("skipped: {reason}");
        return;
    }
    let schema = Scratch::new();
    let prefix = prefix();
    let (upstream_address, upstream) = start_upstream().await;
    // A sweeps whatever is orphaned at once. B's reads take a lease after 4 s, and its hot index
    // serves an entry for 2 s before reading the store again.
    let a = Replica::start("rep-a", upstream_address, &schema.schema, &prefix, "1ms").await;
    let b = Replica::start("rep-b", upstream_address, &schema.schema, &prefix, "8s").await;
    let blob = Arc::clone(&a.instances.blob);

    // A long read on B.
    let digest = digest_of(&big());
    assert_eq!(a.get("/files/big.bin").await.0, 200);
    a.committed("/files/big.bin").await;
    let mut body = b.send("/files/big.bin").await.into_body();
    let mut read = 0;
    while read == 0 {
        read += body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .map_or(0, |d| d.len());
    }
    eventually(async || b.reading(digest).await).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let pass = a.evictor.pass().await.unwrap();
    assert_eq!(pass.evicted, 1, "A evicts the entry B is reading");
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        a.evictor.pass().await.unwrap().deleted,
        0,
        "nor deletes its bytes"
    );
    assert_eq!(blob.head(digest).await.unwrap(), Some(BIG as u64));
    let mut rest = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.unwrap().into_data() {
            rest.extend_from_slice(&data);
        }
    }
    assert_eq!(read + rest.len(), BIG, "B's client gets the whole object");
    assert_eq!(rest[..], big()[read..]);
    drop(body);
    eventually(async || !b.reading(digest).await).await;
    assert_eq!(
        a.evictor.pass().await.unwrap().deleted,
        1,
        "deleted once read"
    );
    assert_eq!(blob.head(digest).await.unwrap(), None);

    // A renewal on B of bytes A deleted.
    let index = digest_of(b"the index");
    assert_eq!(
        a.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    a.committed("/lists/index.json").await;
    assert_eq!(
        b.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(a.evictor.pass().await.unwrap().evicted, 1);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(a.evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(blob.head(index).await.unwrap(), None);
    assert_eq!(
        b.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    // A's fetch, B's first revalidation, then B's second: a 304, and the whole index again.
    let seen = upstream.requests("/lists/index.json");
    let validated: Vec<bool> = seen
        .iter()
        .map(|h| h.contains_key("if-none-match"))
        .collect();
    assert_eq!(validated, [false, true, true, false]);
    b.committed("/lists/index.json").await;
    assert_eq!(blob.head(index).await.unwrap(), Some(9), "stored again");

    b.stop().await;
    a.stop().await;
    let _ = blob.delete(index).await;
}
