//! Two replicas in one process on the shared backends replicas use: an S3 bucket (a prefix of
//! the test's own), PostgreSQL metadata and the PostgreSQL coordinator (a schema of the test's
//! own), each replica with its own fetcher, server and evictor, built through the binary's
//! configuration path. One replica's eviction and sweep must not delete bytes the other is
//! reading or renewing (the docs, *Eviction*, *Across replicas*); the core's own tests hold each
//! race open with gates, and these show the leases work on the real lease table and bucket.
//!
//! With internal listeners, a replica streams the other's fetch in flight from it, its leases
//! naming its endpoint in the real lease table (the docs, *Coalescing*, *Streaming between
//! replicas*).
//!
//! They need both servers, so they run only where `CACHEDADDY_TEST_PG=1` and
//! `CACHEDADDY_TEST_S3=1` are both set (`mise run test:pg`, the test VMs), with the variables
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
use std::sync::atomic::{AtomicU64, Ordering};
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
use http_body::Frame;
use http_body_util::{BodyExt as _, Either, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};

/// Why these tests cannot run here, if they cannot.
fn skip() -> Option<String> {
    let pg = std::env::var("CACHEDADDY_TEST_PG").as_deref() == Ok("1");
    let s3 = std::env::var("CACHEDADDY_TEST_S3").as_deref() == Ok("1");
    (!(pg && s3)).then(|| {
        "needs PostgreSQL and an S3-compatible server: set CACHEDADDY_TEST_PG=1 and CACHEDADDY_TEST_S3=1 with their variables (mise run test:pg does)".to_owned()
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
    /// `/files/gated.bin` waits here halfway through its body.
    gate: tokio::sync::Notify,
}

/// A body sent from a task, chunk by chunk.
struct Channel(tokio::sync::mpsc::Receiver<Bytes>);

impl http_body::Body for Channel {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|c| Ok(Frame::data(c))))
    }
}

type Reply = http::Response<Either<Full<Bytes>, Channel>>;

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

fn reply(status: u16, etag: &str, body: impl Into<Bytes>) -> Reply {
    let mut response = http::Response::new(Either::Left(Full::new(body.into())));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response
        .headers_mut()
        .insert("etag", http::HeaderValue::from_str(etag).unwrap());
    response
}

/// The big object, its second half once the gate opens.
fn gated(state: Arc<Upstream>) -> Reply {
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        let body = Bytes::from(big());
        for (i, chunk) in body.chunks(1 << 20).enumerate() {
            if i == BIG / 2 / (1 << 20) {
                state.gate.notified().await;
            }
            if sender.send(body.slice_ref(chunk)).await.is_err() {
                return;
            }
        }
    });
    let mut response = http::Response::new(Either::Right(Channel(receiver)));
    response
        .headers_mut()
        .insert("content-length", http::HeaderValue::from(BIG));
    response
}

fn answer(state: &Arc<Upstream>, request: &http::Request<Incoming>) -> Reply {
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    state
        .seen
        .lock()
        .unwrap()
        .push((path.clone(), headers.clone()));
    match path.as_str() {
        "/files/big.bin" => reply(200, "\"b1\"", big()),
        "/files/gated.bin" => gated(Arc::clone(state)),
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
    /// than `grace` and evicting entries unused for a second; with an internal listener if
    /// `streaming`.
    async fn start(
        name: &str,
        upstream: SocketAddr,
        schema: &str,
        prefix: &str,
        grace: &str,
        streaming: bool,
    ) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        // Its leases name the replica, or with an internal listener [internal] names its
        // endpoint in them. The listener's socket is bound now and held until it starts, so no
        // other test takes the port its configuration names.
        let (owner, internal, socket) = if streaming {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            (
                String::new(),
                format!(
                    "[internal]\naddress = \"127.0.0.1:{port}\"\nsecret = \"{}\"\n",
                    "k".repeat(32)
                ),
                Some(socket),
            )
        } else {
            (format!("owner = \"{name}\""), String::new(), None)
        };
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
            {owner}

            [spool]
            path = "{spool}"

            {internal}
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
        let endpoint = config
            .internal
            .as_ref()
            .map(|internal| fetcher.stream_between_replicas(internal).unwrap());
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
        .unwrap();
        let address = server.addresses().await[0];
        if let Some(endpoint) = endpoint {
            let inherited = Inherited::from_sockets(socket.into_iter().collect());
            server.start_internal_from(endpoint, inherited).unwrap();
        }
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

/// A's passes while B reads `digest`, past the read's mark: A evicts the entry and leaves the
/// bytes. Each step is checked on its own, so a failure says which side let the bytes go: gone
/// before A's sweep, B's mark gone, or the sweep deleting what a read holds.
async fn a_sweeps_while_b_reads(a: &Replica, b: &Replica, digest: Digest) {
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let big_len = Some(BIG as u64);
    assert_eq!(
        a.instances.blob.head(digest).await.unwrap(),
        big_len,
        "the bytes, before A's passes"
    );
    assert!(
        b.reading(digest).await,
        "B's read still marked, before A's passes"
    );
    let pass = a.evictor.pass().await.unwrap();
    assert_eq!(pass.evicted, 1, "A evicts the entry B is reading");
    assert_eq!(pass.deleted, 0, "A's first pass deletes nothing B reads");
    assert!(
        b.reading(digest).await,
        "B's read still marked, after A's first pass"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        a.evictor.pass().await.unwrap().deleted,
        0,
        "nor deletes its bytes"
    );
    assert_eq!(
        a.instances.blob.head(digest).await.unwrap(),
        big_len,
        "the bytes, after A's passes"
    );
}

/// A bucket prefix of the test's own.
fn prefix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    prefix_at(nanos)
}

/// A bucket prefix of the test's own, for a test starting at `nanos`: with a count, as the tests
/// here run at once in one process and one bucket, and two may start in the same instant.
fn prefix_at(nanos: u128) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var("CACHEDADDY_TEST_S3_PREFIX")
        .unwrap_or_else(|_| "cachedaddy-test/".to_owned());
    format!(
        "{base}replicas-{}-{nanos}-{}/",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Two tests starting in the same instant still get prefixes of their own: one sharing another's
/// would find its bytes deleted by the other's sweep or clean-up.
#[test]
fn two_tests_starting_at_once_get_prefixes_of_their_own() {
    assert_ne!(prefix_at(1), prefix_at(1));
}

/// Replica B streams a large object slowly; replica A evicts it and sweeps. B's read lease, in
/// the real lease table, keeps A's sweep off the object in the real bucket until the read ends;
/// then the sweep deletes it. And C's 304 for an index whose bytes A deleted fetches it whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_replicas_sweep_leaves_what_another_reads_and_renews() {
    if let Some(reason) = skip() {
        println!("skipped: {reason}");
        return;
    }
    let schema = Scratch::new();
    let prefix = prefix();
    let (upstream_address, upstream) = start_upstream().await;
    // A sweeps whatever is orphaned at once. B's reads take a lease after 4 s. C's hot index
    // serves an entry for 15 s before reading the store again: its renewal below comes after
    // A's two passes, which on a slow runner take longer than B's 2 s.
    let a = Replica::start(
        "rep-a",
        upstream_address,
        &schema.schema,
        &prefix,
        "1ms",
        false,
    )
    .await;
    let b = Replica::start(
        "rep-b",
        upstream_address,
        &schema.schema,
        &prefix,
        "8s",
        false,
    )
    .await;
    let c = Replica::start(
        "rep-c",
        upstream_address,
        &schema.schema,
        &prefix,
        "1m",
        false,
    )
    .await;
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
    a_sweeps_while_b_reads(&a, &b, digest).await;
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

    // A renewal on C of bytes A deleted.
    let index = digest_of(b"the index");
    assert_eq!(
        a.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    a.committed("/lists/index.json").await;
    assert_eq!(
        c.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(a.evictor.pass().await.unwrap().evicted, 1);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(a.evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(blob.head(index).await.unwrap(), None);
    assert_eq!(
        c.get("/lists/index.json").await,
        (200, b"the index".to_vec())
    );
    // A's fetch, C's first revalidation, then C's second: a 304, and the whole index again.
    let seen = upstream.requests("/lists/index.json");
    let validated: Vec<bool> = seen
        .iter()
        .map(|h| h.contains_key("if-none-match"))
        .collect();
    assert_eq!(validated, [false, true, true, false]);
    c.committed("/lists/index.json").await;
    assert_eq!(blob.head(index).await.unwrap(), Some(9), "stored again");

    c.stop().await;
    b.stop().await;
    a.stop().await;
    let _ = blob.delete(index).await;
}

/// The first non-empty chunk of a body.
async fn first_chunk(body: &mut Incoming) -> Vec<u8> {
    loop {
        if let Ok(data) = body.frame().await.unwrap().unwrap().into_data()
            && !data.is_empty()
        {
            return data.to_vec();
        }
    }
}

/// With internal listeners, B's client gets its first bytes while A's fetch is held halfway: B
/// found A's lease in the real lease table naming A's endpoint, and streams A's spool. One
/// upstream fetch; both bodies whole; A commits, and B's next request is a hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_streams_another_replicas_fetch_in_flight() {
    if let Some(reason) = skip() {
        println!("skipped: {reason}");
        return;
    }
    let schema = Scratch::new();
    let prefix = prefix();
    let (upstream_address, upstream) = start_upstream().await;
    let a = Replica::start(
        "rep-a",
        upstream_address,
        &schema.schema,
        &prefix,
        "10m",
        true,
    )
    .await;
    let b = Replica::start(
        "rep-b",
        upstream_address,
        &schema.schema,
        &prefix,
        "10m",
        true,
    )
    .await;
    let blob = Arc::clone(&a.instances.blob);
    let path = "/files/gated.bin";
    let on_a = a.send(path).await;
    assert_eq!(
        on_a.headers()["cache-status"],
        "cachedaddy; fwd=uri-miss; fwd-status=200; stored"
    );
    let mut on_a = on_a.into_body();
    let mut got_a = first_chunk(&mut on_a).await;
    let on_b = tokio::time::timeout(Duration::from_secs(10), b.send(path))
        .await
        .expect("B answers while A's upstream is held");
    assert_eq!(on_b.status(), 200);
    // Collapsed into A's fetch: A answered B's request for it.
    assert_eq!(
        on_b.headers()["cache-status"],
        "cachedaddy; fwd=uri-miss; fwd-status=200; stored; collapsed"
    );
    let mut on_b = on_b.into_body();
    let mut got_b = tokio::time::timeout(Duration::from_secs(10), first_chunk(&mut on_b))
        .await
        .expect("a first byte on B while A's fetch is held halfway");
    assert_eq!(upstream.requests(path).len(), 1, "one upstream fetch");
    upstream.gate.notify_one();
    got_a.extend_from_slice(&on_a.collect().await.unwrap().to_bytes());
    got_b.extend_from_slice(&on_b.collect().await.unwrap().to_bytes());
    assert!(got_a == big(), "A's client gets the object");
    assert!(got_b == big(), "B's client gets the object");
    a.committed(path).await;
    let (status, body) = b.get(path).await;
    assert_eq!(status, 200);
    assert!(body == big());
    assert_eq!(upstream.requests(path).len(), 1, "still one upstream fetch");
    b.stop().await;
    a.stop().await;
    let _ = blob.delete(digest_of(&big())).await;
}
