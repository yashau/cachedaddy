//! The `git` protocol end to end, in process, through the binary's own path: the configuration
//! loaded with the compiled-in registry, every plugin built (fs and redb on a scratch directory),
//! the fetcher and the server; against a fake smart-HTTP git server on 127.0.0.1 inside the
//! test, answering as GitHub does (an `ERR` or a pack in a `200`, a `401` for a repository it
//! will not admit to). The request bodies are git 2.53's (`GIT_TRACE_PACKET`, 2026-11-29). No
//! other network.
#![cfg(all(feature = "proto-git", feature = "blob-fs", feature = "meta-redb"))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::Write as _;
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

const OID: &str = "7fd1a60b01f91b314f59955a4e4d4e80d8edf11d";
const OID2: &str = "b1b3f9723831141a31a1a7252a213e216ea76e56";
const REPO: &str = "/octocat/hello.git";
const REFS: &str = "/octocat/hello.git/info/refs?service=git-upload-pack";
const UPLOAD: &str = "/octocat/hello.git/git-upload-pack";

/// A body of pkt-lines: `0000` and `0001` as given, anything else framed.
fn pkts(lines: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        if matches!(*line, "0000" | "0001") {
            out.extend_from_slice(line.as_bytes());
        } else {
            out.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
        }
    }
    out
}

/// `git clone` over protocol v2, from a client with this agent.
fn clone_v2(agent: &str) -> Vec<u8> {
    pkts(&[
        "command=fetch\n",
        &format!("agent={agent}\n"),
        "object-format=sha1\n",
        "0001",
        "thin-pack\n",
        "ofs-delta\n",
        &format!("want {OID}\n"),
        &format!("want {OID2}\n"),
        "done\n",
        "0000",
    ])
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// ---------------------------------------------------------------------------------------------
// The fake git server, under /scm.

#[derive(Debug, Clone)]
struct Seen {
    method: http::Method,
    target: String,
    headers: HeaderMap,
    body: Bytes,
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

async fn answer(state: &Upstream, request: http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let method = request.method().clone();
    let headers = request.headers().clone();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let calls = {
        let mut seen = state.seen.lock().unwrap();
        seen.push(Seen {
            method: method.clone(),
            target: target.clone(),
            headers: headers.clone(),
            body,
        });
        seen.len()
    };
    let no_cache = ("cache-control", "no-cache, max-age=0, must-revalidate");
    match target.as_str() {
        t if t == format!("/scm{REFS}") => {
            let v2 = headers
                .get("git-protocol")
                .is_some_and(|v| v == "version=2");
            let body = if v2 {
                pkts(&[
                    "# service=git-upload-pack\n",
                    "0000",
                    "version 2\n",
                    "agent=git/github-test\n",
                    "ls-refs=unborn\n",
                    "fetch=shallow wait-for-done filter\n",
                    "object-format=sha1\n",
                    "0000",
                ])
            } else {
                pkts(&[
                    "# service=git-upload-pack\n",
                    "0000",
                    &format!(
                        "{OID} HEAD\0multi_ack side-band-64k ofs-delta agent=git/github-test\n"
                    ),
                    &format!("{OID} refs/heads/master\n"),
                    "0000",
                ])
            };
            reply(
                200,
                &[
                    (
                        "content-type",
                        "application/x-git-upload-pack-advertisement",
                    ),
                    no_cache,
                ],
                body,
            )
        }
        // Every answer is new (a pack is generated per request): it names the call, so a test
        // tells a cached answer from a fresh one.
        t if t == format!("/scm{UPLOAD}") && method == http::Method::POST => reply(
            200,
            &[
                ("content-type", "application/x-git-upload-pack-result"),
                no_cache,
            ],
            format!("0008NAK\nPACK call {calls}").into_bytes(),
        ),
        "/scm/private/repo/info/refs?service=git-upload-pack" => reply(
            401,
            &[("www-authenticate", "Basic realm=\"GitHub\"")],
            Vec::new(),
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
                    async move { Ok::<_, Infallible>(answer(&state, request).await) }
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
            name = "github"
            type = "git"
            hosts = ["git.test"]
            path_prefix = "/github"
            upstream = "http://{upstream_address}/scm"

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
        let spec =
            cachedaddy::serve::spec(&loaded.config, &instances.caches, &instances.validators)
                .unwrap();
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
            .entries_by_last_used(CacheName::new("github").unwrap());
        let mut count = 0;
        while let Some(entry) = std::future::poll_fn(|cx| listing.as_mut().poll_next(cx)).await {
            entry.unwrap();
            count += 1;
        }
        count
    }

    /// Waits until the cache holds `count` entries: the fetches so far committed, so the next
    /// request finds them instead of joining a fetch.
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

    /// A request as git sends it (its user agent, and credentials a credential helper added),
    /// read whole.
    async fn send(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(format!("/github{target}"))
            .header("host", "git.test")
            .header("user-agent", "git/2.53.0")
            .header("authorization", "Basic dXNlcjpwYXNz");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::from(body))).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        }
    }

    async fn post(&self, headers: &[(&str, &str)], body: Vec<u8>) -> Reply {
        let mut all = vec![("content-type", "application/x-git-upload-pack-request")];
        all.extend_from_slice(headers);
        self.send("POST", UPLOAD, &all, body).await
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
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// The client's credentials and user agent never reach the upstream.
fn assert_clean(seen: &Seen) {
    assert!(seen.headers.get("authorization").is_none(), "{seen:?}");
    assert_ne!(
        seen.headers.get("user-agent").map(|v| v.to_str().unwrap()),
        Some("git/2.53.0")
    );
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn the_ref_advertisement_is_cached_per_protocol_version() {
    let cache = Cache::start().await;
    let v0 = cache.send("GET", REFS, &[], Vec::new()).await;
    assert_eq!(v0.status, 200);
    cache.settled(1).await;
    assert!(v0.text().contains("refs/heads/master"), "{}", v0.text());
    assert_eq!(
        v0.header("content-type"),
        "application/x-git-upload-pack-advertisement"
    );
    assert_eq!(
        v0.header("cache-control"),
        "no-cache, max-age=0, must-revalidate"
    );
    let v2 = cache
        .send("GET", REFS, &[("git-protocol", "version=2")], Vec::new())
        .await;
    assert!(v2.text().contains("version 2"), "{}", v2.text());
    cache.settled(2).await;
    // Both again: hits.
    assert_eq!(cache.send("GET", REFS, &[], Vec::new()).await.body, v0.body);
    assert_eq!(
        cache
            .send("GET", REFS, &[("git-protocol", "version=2")], Vec::new())
            .await
            .body,
        v2.body
    );
    let seen = cache.upstream.requests(&format!("/scm{REFS}"));
    assert_eq!(seen.len(), 2, "one fetch per protocol version");
    assert_eq!(seen[0].headers.get("git-protocol"), None);
    assert_eq!(seen[1].headers.get("git-protocol").unwrap(), "version=2");
    for seen in &seen {
        assert_clean(seen);
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_clone_is_fetched_once_with_its_body_whatever_the_agent_or_coding() {
    let cache = Cache::start().await;
    let v2 = [("git-protocol", "version=2")];
    let first = cache.post(&v2, clone_v2("git/2.53.0-Linux")).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), "0008NAK\nPACK call 1");
    cache.settled(1).await;
    assert_eq!(
        first.header("content-type"),
        "application/x-git-upload-pack-result"
    );
    // Another git version, gzip-coded as git sends a body over 1 KiB: the same request.
    let again = cache
        .post(
            &[("git-protocol", "version=2"), ("content-encoding", "gzip")],
            gzip(&clone_v2("git/2.40.1")),
        )
        .await;
    assert_eq!(
        again.text(),
        "0008NAK\nPACK call 1",
        "served from the cache"
    );
    let seen = cache.upstream.requests(&format!("/scm{UPLOAD}"));
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, http::Method::POST);
    assert_eq!(seen[0].body, Bytes::from(clone_v2("git/2.53.0-Linux")));
    assert_eq!(seen[0].headers.get("git-protocol").unwrap(), "version=2");
    assert_eq!(
        seen[0].headers.get("content-type").unwrap(),
        "application/x-git-upload-pack-request"
    );
    assert_eq!(
        seen[0].headers.get("accept").unwrap(),
        "application/x-git-upload-pack-result"
    );
    assert_clean(&seen[0]);

    // A shallow clone of the same commits is another request; so is a v0 clone.
    let shallow = pkts(&[
        "command=fetch\n",
        "object-format=sha1\n",
        "0001",
        "thin-pack\n",
        "ofs-delta\n",
        "deepen 1\n",
        &format!("want {OID}\n"),
        "done\n",
        "0000",
    ]);
    assert_eq!(
        cache.post(&v2, shallow.clone()).await.text(),
        "0008NAK\nPACK call 2"
    );
    cache.settled(2).await;
    assert_eq!(
        cache.post(&v2, shallow).await.text(),
        "0008NAK\nPACK call 2"
    );
    let v0 = pkts(&[
        &format!("want {OID} multi_ack_detailed side-band-64k ofs-delta agent=git/2.53.0\n"),
        "0000",
        "done\n",
    ]);
    assert_eq!(
        cache.post(&[], v0.clone()).await.text(),
        "0008NAK\nPACK call 3"
    );
    cache.settled(3).await;
    assert_eq!(cache.post(&[], v0).await.text(), "0008NAK\nPACK call 3");
    assert_eq!(cache.upstream.requests(&format!("/scm{UPLOAD}")).len(), 3);
    cache.stop().await;
}

#[tokio::test]
async fn ls_refs_is_cached_and_a_fetch_with_haves_is_forwarded() {
    let cache = Cache::start().await;
    let v2 = [("git-protocol", "version=2")];
    let ls = pkts(&[
        "command=ls-refs\n",
        "agent=git/2.53.0\n",
        "object-format=sha1\n",
        "0001",
        "peel\n",
        "symrefs\n",
        "ref-prefix HEAD\n",
        "0000",
    ]);
    assert_eq!(
        cache.post(&v2, ls.clone()).await.text(),
        "0008NAK\nPACK call 1"
    );
    cache.settled(1).await;
    assert_eq!(cache.post(&v2, ls).await.text(), "0008NAK\nPACK call 1");
    let fetch = pkts(&[
        "command=fetch\n",
        "object-format=sha1\n",
        "0001",
        &format!("want {OID}\n"),
        &format!("have {OID2}\n"),
        "done\n",
        "0000",
    ]);
    let forwarded = cache.post(&v2, fetch.clone()).await;
    assert_eq!(forwarded.text(), "0008NAK\nPACK call 2");
    assert_eq!(
        cache.post(&v2, fetch.clone()).await.text(),
        "0008NAK\nPACK call 3"
    );
    let seen = cache.upstream.requests(&format!("/scm{UPLOAD}"));
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].body, Bytes::from(fetch));
    assert_clean(&seen[2]);
    // git's probe before a chunked request is forwarded too.
    assert_eq!(cache.post(&v2, b"0000".to_vec()).await.status, 200);
    assert_eq!(cache.upstream.requests(&format!("/scm{UPLOAD}")).len(), 4);
    cache.settled(1).await;
    cache.stop().await;
}

#[tokio::test]
async fn push_is_refused_and_a_repository_upstream_will_not_admit_to_is_not_found() {
    let cache = Cache::start().await;
    let push = cache
        .send(
            "GET",
            &format!("{REPO}/info/refs?service=git-receive-pack"),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(push.status, 405);
    let push = cache
        .send(
            "POST",
            &format!("{REPO}/git-receive-pack"),
            &[],
            b"0000".to_vec(),
        )
        .await;
    assert_eq!(push.status, 405);
    let dumb = cache
        .send("GET", &format!("{REPO}/info/refs"), &[], Vec::new())
        .await;
    assert_eq!(dumb.status, 404);

    let private = "/private/repo/info/refs?service=git-upload-pack";
    for _ in 0..2 {
        let refused = cache.send("GET", private, &[], Vec::new()).await;
        assert_eq!(refused.status, 404, "{}", refused.text());
        assert_eq!(refused.header("www-authenticate"), "");
    }
    assert_eq!(
        cache.upstream.requests(&format!("/scm{private}")).len(),
        1,
        "the refusal is remembered"
    );
    assert!(
        cache
            .upstream
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|seen| !seen.target.contains("receive-pack")),
        "no push request reaches the upstream"
    );
    cache.stop().await;
}

/// The shipped example configuration is valid, and check-config prints every default.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/git.toml");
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
        r#"upstream = "https://github.com""#,
        r#"upstream = "https://gitlab.com""#,
        r#"upstream = "https://git.example.org""#,
        r#"refs_ttl = "1m""#,
        r#"refs_ttl = "30s""#,
        r#"pack_ttl = "1h""#,
        r#"pack_ttl = "1d""#,
        r#"negative_ttl = "1m""#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
