//! The instruction-count benchmarks of the hit and write paths (AGENTS.md, *Performance*, target
//! 4; tests/README.md). One scenario per process, run under Cachegrind by `scripts/insn-bench.sh`
//! (`mise run bench:insn`), which counts every instruction the process executes, in every thread.
//!
//! `insn <scenario> <iterations>` builds a cache as `serve` does (the configuration parsed with the
//! compiled-in registry, the filesystem blob store and the redb metadata store on a scratch
//! directory, the fetcher, the server with its listener, JSON access lines through the logging
//! writer thread, and the metrics), with a fake upstream on loopback inside the process, then runs
//! the scenario `iterations` times over one kept-alive plain HTTP/1.1 connection:
//! - `hit-small`: a warm hit of a stored 10 KiB entry, from the request's bytes to the last byte
//!   of the body (the core's own HTTP/1 path: the head and the small body in one write);
//! - `hit-fields`: `hit-small` with the fields of a typical request (a package manager's
//!   `user-agent`, `accept`, `accept-encoding`) and of a typical upstream answer (`content-type`,
//!   `etag`, `last-modified`, `cache-control`, beside ones a cache does not keep): the costs that
//!   grow with the fields, which `hit-small`'s bare request and answer leave out;
//! - `hit-large`: the same for a 4 MiB entry (the head, then `sendfile` in two windows);
//! - `fill`: a cold fill of a 1 MiB object, each iteration a new one: fetched from the upstream,
//!   hashed while it streams to the client and the spool, then committed to the stores (the blob
//!   written, the entry in redb), waited for until the fetcher is idle.
//!
//! Setup is the same whatever the count, and a counted run exits without its teardown, so the
//! script runs each scenario twice, with two counts, and takes the difference: the instructions of
//! the extra iterations alone, divided by their number. That holds only while the two runs'
//! setups are the same work, so everything runs on one current-thread runtime (the binary's
//! runtime has a thread per core, and its connection workers one each) and its blocking pool has one thread (`main` says why): each
//! run takes the same steps in the same order, and the threads beside it (the blocking pool, the
//! redb writer, the log writer) are the same threads doing the same work each time. The script
//! runs it with a C library allocator whose counts do not depend on how those threads interleave
//! (`scripts/insn-bench.sh`, `count`).
//!
//! With no scenario (`cargo bench`), every scenario runs a few times natively, as a smoke test.

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::{BufMut as _, Bytes, BytesMut};
use cachedaddy::config::{self, LogFormat};
use cachedaddy::registry::Registry;
use cachedaddy_core::{Fetcher, Handler as _, Inherited, Options, Server, Telemetry};
use http_body::{Frame, SizeHint};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// The small entry: 10 KiB, under the size the core sends with its head in one write.
const SMALL: usize = 10 * 1024;
/// The large entry: two of the core's 2 MiB `sendfile` windows.
const LARGE: usize = 4 * 1024 * 1024;
/// Each cold fill's object.
const FILL: usize = 1024 * 1024;

const SCENARIOS: [&str; 4] = ["hit-small", "hit-fields", "hit-large", "fill"];

/// A typical client's fields after `host` (`hit-fields`).
const REQUEST_FIELDS: &str = "user-agent: pip/24.0 CPython/3.12.3 Linux/6.8.0\r\n\
                              accept: */*\r\naccept-encoding: gzip, deflate\r\n";

/// A typical upstream answer's fields (`hit-fields`): what the entry keeps and serves, and ones
/// it drops.
const UPSTREAM_FIELDS: [(&str, &str); 7] = [
    ("server", "example"),
    ("content-type", "application/octet-stream"),
    ("etag", "\"5f3c-61e2b7a4c3d80\""),
    ("last-modified", "Tue, 01 Dec 2026 00:00:00 GMT"),
    ("cache-control", "public, max-age=300"),
    ("x-request-id", "4d6f1a9e2c7b4e1f"),
    ("vary", "accept-encoding"),
];

fn main() {
    // `cargo bench` passes `--bench`; flags are not ours.
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with("--"))
        .collect();
    // One blocking-pool thread, started by the first blocking task and kept for the process's
    // life: the pool starts a thread whenever a task finds none idle, which depends on how the
    // threads happen to interleave, and each start (a stack, its TLS, the thread's own setup) is
    // hundreds of thousands of instructions. In a run's setup it is not taken out by the
    // difference of the two runs, so one more thread in one of them moved a scenario's count per
    // iteration by up to 2%. The blocking tasks are leaf file work and never wait on each other,
    // so one thread runs them all, in turn. Idle for longer than a run, so it never exits in one
    // run and not the other (the default is ten seconds, which a run under Cachegrind can
    // outlast).
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .thread_keep_alive(std::time::Duration::from_secs(3600))
        .build()
        .expect("a runtime");
    match args.as_slice() {
        [] => {
            // One process, so logging is installed once for every scenario.
            for scenario in SCENARIOS {
                let started = Instant::now();
                runtime.block_on(async {
                    let (cache, client) = run(scenario, 3, scenario == SCENARIOS[0]).await;
                    drop(client);
                    cache.stop().await;
                });
                eprintln!("{scenario}: 3 iterations in {:?}", started.elapsed());
            }
        }
        [scenario, iterations] if SCENARIOS.contains(&scenario.as_str()) => {
            let iterations = iterations.parse().expect("iterations: a number");
            let done = runtime.block_on(run(scenario, iterations, true));
            // No teardown, which is the same work whatever the count but not the same number of
            // instructions: closing the connection reads the host's socket table (`linger`),
            // as long as whatever else the host runs makes it. The script deletes the scratch
            // directory.
            std::mem::forget(done);
            std::process::exit(0);
        }
        _ => {
            eprintln!(
                "usage: insn [<scenario> <iterations>]; scenarios: {}",
                SCENARIOS.join(", ")
            );
            std::process::exit(2);
        }
    }
}

/// Runs `scenario` `iterations` times; the cache, still serving, and the client's connection,
/// still open.
async fn run(scenario: &str, iterations: usize, log: bool) -> (Cache, Client) {
    let cache = Cache::start(log).await;
    let mut client = Client::connect(cache.address).await;
    match scenario {
        "hit-small" | "hit-fields" | "hit-large" => {
            let (path, len, fields, served): (_, _, _, &[&str]) = match scenario {
                "hit-small" => ("/files/small.bin", SMALL, "", &[]),
                // The stored fields a hit serves.
                "hit-fields" => (
                    "/files/fields.bin",
                    SMALL,
                    REQUEST_FIELDS,
                    &["content-type", "etag", "last-modified", "cache-control"],
                ),
                _ => ("/files/large.bin", LARGE, "", &[]),
            };
            // The fill, then a first hit (the entry joins the hot index) before the counted ones.
            assert_eq!(client.get(path, fields, &[]).await, len);
            cache.fetcher.idle().await;
            assert_eq!(client.get(path, fields, served).await, len);
            for _ in 0..iterations {
                assert_eq!(client.get(path, fields, &[]).await, len);
            }
        }
        "fill" => {
            for i in 0..iterations {
                assert_eq!(
                    client.get(&format!("/files/fill/{i}.bin"), "", &[]).await,
                    FILL
                );
                // The commit ends after the body: a fill is done when the fetcher is idle.
                cache.fetcher.idle().await;
            }
        }
        _ => unreachable!("checked in main"),
    }
    (cache, client)
}

/// The cache under test, built as `serve` builds it, with the parts that run on timers left
/// out (the evictor, the stats history, the blob store's health probe): they are not on these
/// paths, and their ticks would land in one run and not another.
struct Cache {
    address: SocketAddr,
    server: Server,
    fetcher: Arc<Fetcher>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start(log: bool) -> Self {
        let upstream = upstream().await;
        let scratch = scratch();
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [log]
            format = "json"
            access = true

            [limits]
            memory = "512MiB"
            max_size = "1GiB"

            # Flushed at shutdown, so never while the iterations run.
            [touches]
            interval = "1d"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "files"
            type = "http"
            hosts = ["files.example.org"]
            max_size = "1GiB"
            upstream = "http://{upstream}"
            paths = ["/files/**"]
            rules = [{{ path = "/files/**", class = "immutable" }}]

            [blob]
            type = "fs"
            path = "{blobs}"

            [metadata]
            type = "redb"
            path = "{metadata}"
            cache_size = "16MiB"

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
        .expect("the configuration");
        let config = &loaded.config;
        let telemetry = Telemetry::new();
        if log {
            // The access lines go to stdout as JSON, through the writer thread, as served. Its
            // flush guard is kept for the process's life: the lines need not be written out.
            let (_, flush) = cachedaddy::logging::init(
                LogFormat::Json,
                &config.log.level,
                config.log.access,
                &telemetry,
                false,
                config.log.overflow,
            )
            .expect("logging");
            std::mem::forget(flush);
        }
        let instances = loaded.plugins.build().await.expect("the plugins");
        let metrics = cachedaddy::serve::telemetry(&telemetry, config, &instances.exporters)
            .expect("the metrics");
        let spec = cachedaddy::serve::spec_of(config, &instances).expect("the routes");
        let fetcher = Arc::new(
            Fetcher::new(
                Arc::clone(&instances.blob),
                Arc::clone(&instances.metadata),
                Arc::clone(&instances.coordinator),
                &metrics,
                Options {
                    spool: config.spool.path.clone(),
                    memory: config.limits.memory.0,
                    set_aside: cachedaddy_core::connection_memory(&config.listener),
                    touch_interval: config.touches.interval.0,
                    upstream_roots: None,
                },
            )
            .expect("the fetcher"),
        );
        // With no connection workers, so the connection is served on this runtime too.
        let server = Server::start_without_workers(
            spec,
            Arc::clone(&fetcher) as _,
            metrics,
            Inherited::default(),
        )
        .expect("the server");
        let address = server.addresses().await[0];
        Self {
            address,
            server,
            fetcher,
            _scratch: scratch,
        }
    }

    async fn stop(self) {
        self.server
            .shutdown(std::time::Duration::from_secs(1))
            .await;
    }
}

/// A scratch directory for the stores, in `INSN_SCRATCH` if set, else the system's temporary
/// directory. Its filesystem must read without waiting (`preadv2` with `RWF_NOWAIT`), as a disk
/// filesystem does: on one that cannot (tmpfs), a hit is read and written rather than sent with
/// `sendfile` (*Serving a hit*), and the count would be of a path no server on a disk takes.
fn scratch() -> tempfile::TempDir {
    use std::io::Write as _;
    let parent = std::env::var_os("INSN_SCRATCH").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&parent).expect("the scratch directory's parent");
    let scratch = tempfile::Builder::new()
        .prefix("insn-")
        .tempdir_in(&parent)
        .expect("a scratch directory");
    let path = scratch.path().join("probe");
    std::fs::File::create(&path)
        .and_then(|mut file| file.write_all(b"probe"))
        .expect("a probe file");
    let file = std::fs::File::open(&path).expect("the probe file");
    let mut byte = [0u8; 1];
    let read = rustix::io::preadv2(
        &file,
        &mut [rustix::io::IoSliceMut::new(&mut byte)],
        0,
        rustix::io::ReadWriteFlags::NOWAIT,
    );
    assert!(
        matches!(read, Ok(1)),
        "{} cannot be read without waiting ({read:?}): put INSN_SCRATCH on a disk filesystem",
        parent.display()
    );
    scratch
}

/// The upstream: `/files/small.bin` and `/files/large.bin`, and `/files/fill/<n>.bin`, each a
/// 1 MiB object of its own (its first bytes are `n`), so every fill commits a new blob.
async fn upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let address = listener.local_addr().expect("its address");
    let small = pattern(SMALL);
    let large = pattern(LARGE);
    let fill = pattern(FILL);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (small, large, fill) = (small.clone(), large.clone(), fill.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: http::Request<_>| {
                    let path = request.uri().path();
                    let body = if path == "/files/small.bin" || path == "/files/fields.bin" {
                        Some(Frames::one(small.clone()))
                    } else if path == "/files/large.bin" {
                        Some(Frames::one(large.clone()))
                    } else {
                        path.strip_prefix("/files/fill/")
                            .and_then(|name| name.strip_suffix(".bin"))
                            .and_then(|n| n.parse::<u64>().ok())
                            .map(|n| Frames::unique(n, &fill))
                    };
                    let status = if body.is_some() {
                        http::StatusCode::OK
                    } else {
                        http::StatusCode::NOT_FOUND
                    };
                    let mut response =
                        http::Response::new(body.unwrap_or_else(|| Frames::one(Bytes::new())));
                    *response.status_mut() = status;
                    if path == "/files/fields.bin" {
                        for (name, value) in UPSTREAM_FIELDS {
                            response
                                .headers_mut()
                                .insert(name, http::HeaderValue::from_static(value));
                        }
                    }
                    async move { Ok::<_, Infallible>(response) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    address
}

/// `len` bytes, each its index modulo 251, copied a block at a time (setup, but every run pays it).
fn pattern(len: usize) -> Bytes {
    let block: Vec<u8> = (0..=250).collect();
    let mut bytes = Vec::with_capacity(len + block.len());
    while bytes.len() < len {
        bytes.extend_from_slice(&block);
    }
    bytes.truncate(len);
    bytes.into()
}

/// A body of up to two frames with its exact length: a fill's own first eight bytes, then the
/// shared rest, so no iteration copies a megabyte to make its object.
struct Frames {
    frames: [Option<Bytes>; 2],
    len: u64,
}

impl Frames {
    fn one(bytes: Bytes) -> Self {
        let len = bytes.len() as u64;
        Self {
            frames: [Some(bytes), None],
            len,
        }
    }

    fn unique(n: u64, shared: &Bytes) -> Self {
        let mut first = BytesMut::with_capacity(8);
        first.put_u64(n);
        Self {
            frames: [Some(first.freeze()), Some(shared.slice(8..))],
            len: shared.len() as u64,
        }
    }
}

impl http_body::Body for Frames {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let next = self.frames.iter_mut().find_map(Option::take);
        if let Some(bytes) = &next {
            self.len -= bytes.len() as u64;
        }
        Poll::Ready(next.map(|bytes| Ok(Frame::data(bytes))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.len)
    }
}

/// A plain HTTP/1.1 client on one kept-alive connection, as lean as it can be: its own work is
/// counted with the server's.
struct Client {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Client {
    async fn connect(address: SocketAddr) -> Self {
        Self {
            stream: TcpStream::connect(address).await.expect("a connection"),
            buffer: vec![0; 256 * 1024],
        }
    }

    /// GETs `path` with `fields` after `host` and reads the whole answer; the body's length.
    /// Panics unless it is a 200 with each of the fields `served`.
    async fn get(&mut self, path: &str, fields: &str, served: &[&str]) -> usize {
        let request = format!("GET {path} HTTP/1.1\r\nhost: files.example.org\r\n{fields}\r\n");
        self.stream
            .write_all(request.as_bytes())
            .await
            .expect("the request written");
        let mut filled = 0;
        let end = loop {
            let read = self
                .stream
                .read(&mut self.buffer[filled..])
                .await
                .expect("the answer read");
            assert_ne!(read, 0, "the connection closed before the head ended");
            filled += read;
            if let Some(at) = self.buffer[..filled]
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                break at + 4;
            }
        };
        let head = std::str::from_utf8(&self.buffer[..end]).expect("a text head");
        assert!(head.starts_with("HTTP/1.1 200 "), "not a 200: {head}");
        for field in served {
            assert!(
                head.lines().any(|line| line
                    .split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case(field))),
                "no {field}: {head}"
            );
        }
        let len: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .expect("a content-length");
        let mut left = len - (filled - end);
        while left > 0 {
            let want = left.min(self.buffer.len());
            let read = self
                .stream
                .read(&mut self.buffer[..want])
                .await
                .expect("the body read");
            assert_ne!(read, 0, "the connection closed before the body ended");
            left -= read;
        }
        len
    }
}
