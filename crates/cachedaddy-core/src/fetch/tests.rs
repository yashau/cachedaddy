//! In-process tests of the fetcher: a fake upstream (hyper on 127.0.0.1), the real server,
//! filesystem blobs and redb metadata in a temporary directory, and a hyper client.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Acquired, BlobStore, ByteSize, CacheKey, CacheName, Challenge, Checksum, ChecksumDocument,
    Class, Coordinator, Digest, Document, EntryKey, Error, Headers, HumanDuration, Lease, LeaseKey,
    MetadataStore, Method, Plan, Protocol, Refusal, Request, Result, Secret, Token, TokenRequest,
    UpstreamRequest,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_meta_redb::RedbMetadataStore;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use super::coding::{self, Coding, MIN_DERIVE};
use super::stream::{next, unfold};
use super::{FETCH_BUFFER, Fetcher, Options};
use crate::body::Body;
use crate::net::{Host, PathPrefix};
use crate::settings::{Admin, Fetch, Listener};
use crate::tests::ClosedPort;
use crate::{Drained, InProcessCoordinator, Metrics, Route, RouteTable, Server, Spec};

mod deny;
mod dependent;
mod hold;
mod min_age;
mod parts;
mod ratelimit;
mod renew;
mod replicas;
mod telemetry;
mod timeouts;
mod write;

// ---------------------------------------------------------------------------------------------
// The fake upstream.

/// A request the upstream saw.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    method: http::Method,
    path: String,
    pub(crate) headers: HeaderMap,
}

#[derive(Debug)]
pub(crate) struct UpstreamState {
    seen: Mutex<Vec<Seen>>,
    port: Mutex<u16>,
    calls: AtomicUsize,
    /// When set, `tok123` is refused and the token endpoint hands out `tok999` instead.
    revoked: std::sync::atomic::AtomicBool,
    /// `/gated` waits here halfway through its body.
    pub(crate) gate: Semaphore,
}

impl Default for UpstreamState {
    fn default() -> Self {
        Self {
            seen: Mutex::default(),
            port: Mutex::default(),
            calls: AtomicUsize::default(),
            revoked: std::sync::atomic::AtomicBool::default(),
            gate: Semaphore::new(0),
        }
    }
}

impl UpstreamState {
    pub(crate) fn count(&self, path: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path == path)
            .count()
    }

    pub(crate) fn seen(&self, path: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path == path)
            .cloned()
            .collect()
    }
}

/// `len` deterministic bytes, chunk `i` of [`BLOCK`] bytes made from `i`, cheap to make again.
const BLOCK: usize = 64 * 1024;

fn block(index: u64) -> Bytes {
    Bytes::from(block_prefix(index, BLOCK))
}

/// The first `len` bytes of `block(index)`, without making the rest: a caller that wants a few
/// bytes per block (the packument's digests) would otherwise make 64 KiB for each, which in an
/// unoptimised test build is most of a large document's cost.
fn block_prefix(index: u64, len: usize) -> Vec<u8> {
    let mut state = index.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut bytes = Vec::with_capacity(len.next_multiple_of(8));
    while bytes.len() < len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        bytes.extend_from_slice(&state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

fn data_chunk(index: u64, len: u64) -> Bytes {
    let start = index * BLOCK as u64;
    let take = (len - start).min(BLOCK as u64);
    block(index).slice(..usize::try_from(take).unwrap())
}

/// The digest of `/data/<len>`'s body.
pub(crate) fn data_digest(len: u64) -> Digest {
    let mut hasher = Sha256::new();
    let mut index = 0;
    while index * (BLOCK as u64) < len {
        hasher.update(data_chunk(index, len));
        index += 1;
    }
    Digest::from_bytes(hasher.finalize().into())
}

pub(crate) fn data(len: u64) -> Vec<u8> {
    let mut all = Vec::new();
    let mut index = 0;
    while index * (BLOCK as u64) < len {
        all.extend_from_slice(&data_chunk(index, len));
        index += 1;
    }
    all
}

/// A streamed body of `/data/<len>`; with `gate`, it waits for a permit halfway.
fn data_body(len: u64, gate: Option<Arc<UpstreamState>>) -> Body {
    let half = len / 2 / BLOCK as u64;
    Body::stream(unfold(0u64, move |index| {
        let gate = gate.clone();
        async move {
            if index * (BLOCK as u64) >= len {
                return None;
            }
            if index == half.max(1)
                && let Some(state) = gate
            {
                state.gate.acquire().await.unwrap().forget();
            }
            Some((Ok(data_chunk(index, len)), index + 1))
        }
    }))
}

fn reply(status: u16, headers: &[(&str, &str)], body: Body) -> http::Response<Body> {
    let mut response = http::Response::new(body);
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

fn text(status: u16, headers: &[(&str, &str)], body: &str) -> http::Response<Body> {
    let length = body.len().to_string();
    let mut all = vec![("content-length", length.as_str())];
    all.extend_from_slice(headers);
    reply(status, &all, Body::full(body.to_owned()))
}

/// A JSON document of at least `len` bytes, shaped like a packument: one version after another,
/// each with an integrity digest that does not compress, and a `{{BASE}}` for rewrites.
pub(crate) fn document(len: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut text = String::from("{\"tarball\":\"{{BASE}}/file\",\"versions\":{");
    let mut i = 0u64;
    while text.len() < len {
        let mut digest = String::new();
        for byte in &block_prefix(i, 48) {
            let _ = write!(digest, "{byte:02x}");
        }
        let _ = write!(
            text,
            "\"1.{i}.0\":{{\"name\":\"example\",\"version\":\"1.{i}.0\",\"dist\":{{\"integrity\":\"sha512-{digest}\",\"tarball\":\"https://registry.example/example/-/example-1.{i}.0.tgz\"}},\"engines\":{{\"node\":\">=18\"}}}},"
        );
        i += 1;
    }
    text.push_str("\"end\":{}}}");
    text.into_bytes()
}

/// The coding a token names; `None` for `identity`.
fn coding_named(token: &str) -> Option<Coding> {
    Coding::ALL.into_iter().find(|c| c.token() == token)
}

/// `plain` in `coding`.
pub(crate) async fn encoded(coding: Option<Coding>, plain: Vec<u8>) -> Vec<u8> {
    let Some(coding) = coding else { return plain };
    collect(coding::encode(coding, super::once(Bytes::from(plain)))).await
}

/// `coded` decoded from `coding`.
pub(crate) async fn decoded(coding: Option<Coding>, coded: Vec<u8>) -> Vec<u8> {
    let Some(coding) = coding else { return coded };
    collect(coding::decode(coding, super::once(Bytes::from(coded)))).await
}

async fn collect(mut body: cachedaddy_api::ByteStream) -> Vec<u8> {
    let mut all = Vec::new();
    while let Some(chunk) = next(&mut body).await {
        all.extend_from_slice(&chunk.unwrap());
    }
    all
}

/// A compressible document's answer: in `coding` whatever was asked, or by the request's
/// `Accept-Encoding` (`gzip` if it names it) when `coding` is `None`, as a registry answers.
async fn coded_answer(
    headers: &HeaderMap,
    coding: Option<&str>,
    len: usize,
) -> http::Response<Body> {
    let coding = match coding {
        Some(token) => coding_named(token),
        None => headers
            .get("accept-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("gzip"))
            .then_some(Coding::Gzip),
    };
    let body = encoded(coding, document(len)).await;
    let length = body.len().to_string();
    let mut fields = vec![
        ("content-length", length.as_str()),
        ("content-type", "application/json"),
        ("etag", "\"doc\""),
    ];
    if let Some(coding) = coding {
        fields.push(("content-encoding", coding.token()));
    }
    reply(200, &fields, Body::full(body))
}

#[expect(clippy::too_many_lines, reason = "one arm per fake upstream path")]
async fn upstream_answer(
    state: Arc<UpstreamState>,
    request: http::Request<Incoming>,
) -> http::Response<Body> {
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    state.seen.lock().unwrap().push(Seen {
        method: request.method().clone(),
        path: path.clone(),
        headers: request.headers().clone(),
    });
    // Answers with the request's body, so a test sees what body went upstream.
    if path == "/echo-body" {
        let method = request.method().clone();
        let body = request.into_body().collect().await.unwrap().to_bytes();
        return text(
            200,
            &[],
            &format!("{method} got {}", String::from_utf8_lossy(&body)),
        );
    }
    let headers = request.headers();
    let port = *state.port.lock().unwrap();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["hello"] => text(
            200,
            &[
                ("etag", "\"v1\""),
                ("last-modified", "Sun, 29 Nov 2026 10:00:00 GMT"),
                ("content-type", "text/plain"),
                ("set-cookie", "upstream=1"),
            ],
            "hello world",
        ),
        ["revalidate"] => {
            if headers.get("if-none-match").is_some_and(|v| v == "\"v1\"") {
                reply(304, &[("etag", "\"v1\"")], Body::empty())
            } else {
                text(200, &[("etag", "\"v1\"")], "the same every time")
            }
        }
        // A stored field signed again on each answer, the 304s too.
        ["refreshed"] => {
            let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let field = [("etag", "\"r1\""), ("x-sum-sha1", &format!("signed {n}"))];
            if headers.get("if-none-match").is_some_and(|v| v == "\"r1\"") {
                reply(304, &field, Body::empty())
            } else {
                text(200, &field, "the same every time")
            }
        }
        ["changing"] => {
            let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
            text(
                200,
                &[("etag", &format!("\"v{n}\""))],
                &format!("version {n}"),
            )
        }
        ["flaky"] => {
            if state.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                text(200, &[("etag", "\"f1\"")], "fresh copy")
            } else {
                text(503, &[], "down")
            }
        }
        // Asks the cache to slow down: `limited/<status>/<retry-after>`, with no `Retry-After`
        // for `-`; served fresh on the first call of a `limited/<status>/<retry-after>/once`.
        ["limited", status, after, rest @ ..] => {
            if rest == ["once"] && state.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return text(200, &[("etag", "\"l1\"")], "before the limit");
            }
            let mut fields = vec![];
            if *after != "-" {
                fields.push(("retry-after", *after));
            }
            text(status.parse().unwrap(), &fields, "slow down")
        }
        // Says what is left of its rate limit: `rated/<status>/<family>/<remaining>`, with
        // GitHub's fields (`gh`, a reset 30 s on), Docker Hub's (`docker`, no reset), the IETF
        // draft's (`ietf`, 30 s), or none but `Retry-After: 30` (`retry`).
        ["rated", status, family, remaining, ..] => {
            let reset = (std::time::SystemTime::now() + Duration::from_secs(30))
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .to_string();
            let docker = format!("{remaining};w=21600");
            let ietf = format!("\"resolvers\";r={remaining};t=30");
            let fields: Vec<(&str, &str)> = match *family {
                "gh" => vec![
                    ("x-ratelimit-remaining", remaining),
                    ("x-ratelimit-reset", &reset),
                ],
                "docker" => vec![("ratelimit-remaining", &docker)],
                "ietf" => vec![("ratelimit", &ietf)],
                _ => vec![("retry-after", "30")],
            };
            text(status.parse().unwrap(), &fields, "rated")
        }
        ["budgeted", ..] => text(200, &[], "budgeted"),
        // Fast on its first call, then 300 ms before each answer, a new version each time.
        ["sluggish"] => {
            let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n > 1 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            text(
                200,
                &[("etag", &format!("\"s{n}\""))],
                &format!("version {n}"),
            )
        }
        ["missing"] => text(404, &[], "no"),
        // A 404 with nothing to say, which the core words.
        ["unexplained"] => text(404, &[], "\n"),
        // A 404 that explains itself, as proxy.golang.org's do: plain, gzip-coded, too long.
        ["explained"] => text(
            404,
            &[("content-type", "text/plain; charset=UTF-8")],
            EXPLAINED,
        ),
        ["explained-gzip"] => {
            let body = encoded(Some(Coding::Gzip), EXPLAINED.as_bytes().to_vec()).await;
            let length = body.len().to_string();
            reply(
                404,
                &[
                    ("content-length", &length),
                    ("content-type", "text/plain; charset=UTF-8"),
                    ("content-encoding", "gzip"),
                ],
                Body::full(body),
            )
        }
        ["explained-at-length"] => text(404, &[("content-type", "text/html")], &"x".repeat(5000)),
        ["gone"] => text(410, &[], "gone"),
        ["redirect", n] => {
            let n: u32 = n.parse().unwrap();
            if n == 0 {
                text(200, &[], "landed")
            } else {
                reply(
                    302,
                    &[("location", &format!("/redirect/{}", n - 1))],
                    Body::empty(),
                )
            }
        }
        // `/moved/<status>`: redirected to `/echo-body` with that status.
        ["moved", status] => reply(
            status.parse().unwrap(),
            &[("location", "/echo-body")],
            Body::empty(),
        ),
        ["away"] => reply(
            302,
            &[("location", "http://elsewhere.invalid/x")],
            Body::empty(),
        ),
        // `/signed/<away or near>/<right or wrong>`: redirected to `/hello` on another host
        // (`localhost`) or on its own, naming the SHA-1 of `hello world`, or of other bytes, in
        // a field the protocol carries across a redirect to another host.
        ["signed", place, right] => {
            use sha1::Digest as _;
            let named: &[u8] = if *right == "right" {
                b"hello world"
            } else {
                b"another body"
            };
            let sha1 = sha1::Sha1::digest(named)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .concat();
            let location = if *place == "away" {
                format!("http://localhost:{port}/hello")
            } else {
                "/hello".to_owned()
            };
            reply(
                302,
                &[("location", &location), ("x-sum-sha1", &sha1)],
                Body::empty(),
            )
        }
        // A 404 whose reason is in a field the protocol stores, with a body or without one.
        ["reasoned"] => text(
            404,
            &[
                ("content-type", "text/plain"),
                ("x-sum-sha1", "EntryNotFound"),
            ],
            "Entry not found",
        ),
        ["reasoned-bare"] => text(404, &[("x-sum-sha1", "EntryNotFound")], ""),
        ["away-allowed"] => reply(
            302,
            &[("location", &format!("http://localhost:{port}/hello"))],
            Body::empty(),
        ),
        ["echo"] | ["uncredited", "echo"] => text(200, &[], "echoed"),
        [kind @ ("protected" | "scoped" | "own" | "far-realm"), _] => {
            let valid = if state.revoked.load(Ordering::SeqCst) {
                "Bearer tok999"
            } else {
                "Bearer tok123"
            };
            if headers.get("authorization").is_some_and(|v| v == valid) {
                text(200, &[], "secret")
            } else {
                let realm = if *kind == "own" { "token-own" } else { "token" };
                // `far-realm`: the token server is on another host (a name for loopback).
                let host = if *kind == "far-realm" {
                    "localhost"
                } else {
                    "127.0.0.1"
                };
                let challenge = format!(
                    "Bearer realm=\"http://{host}:{port}/{realm}\",service=\"test\",scope=\"repo:pull\""
                );
                reply(401, &[("www-authenticate", &challenge)], Body::empty())
            }
        }
        // Refused whatever the token: a repository that does not exist, or is private.
        ["denied", status, ..] => {
            let challenge = format!(
                "Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"test\",scope=\"repo:pull\""
            );
            reply(
                status.parse().unwrap(),
                &[("www-authenticate", &challenge)],
                Body::empty(),
            )
        }
        [token] if token.starts_with("token") => {
            if headers
                .get("authorization")
                .is_some_and(|v| v == "Basic dXNlcjpwYXNz")
            {
                if state.revoked.load(Ordering::SeqCst) {
                    text(200, &[], "tok999 300")
                } else {
                    text(200, &[], "tok123 300")
                }
            } else {
                text(401, &[], "who are you")
            }
        }
        ["digested"] => text(
            200,
            &[("docker-content-digest", "sha256:one"), ("etag", "\"d1\"")],
            "digested body",
        ),
        ["redigested"] => {
            let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
            text(
                200,
                &[("docker-content-digest", &format!("sha256:n{n}"))],
                &format!("redigested {n}"),
            )
        }
        ["data", len] => {
            let len: u64 = len.parse().unwrap();
            let length = len.to_string();
            reply(200, &[("content-length", &length)], data_body(len, None))
        }
        ["delayed", len] => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let len: u64 = len.parse().unwrap();
            let length = len.to_string();
            reply(200, &[("content-length", &length)], data_body(len, None))
        }
        ["gated", len, ..] => {
            let len: u64 = len.parse().unwrap();
            let length = len.to_string();
            reply(
                200,
                &[("content-length", &length)],
                data_body(len, Some(Arc::clone(&state))),
            )
        }
        // `/gated` without a length: only the stream's end says whether the body is whole.
        ["gated-chunked", len] => {
            let len: u64 = len.parse().unwrap();
            reply(200, &[], data_body(len, Some(Arc::clone(&state))))
        }
        ["ranged", mode, len] => parts::ranged(&state, headers, mode, len.parse().unwrap()),
        ["chunked", len] => {
            let len: u64 = len.parse().unwrap();
            reply(200, &[], data_body(len, None))
        }
        ["broken"] => reply(
            200,
            &[],
            Body::stream(unfold(0u32, |n| async move {
                match n {
                    0 => Some((Ok(Bytes::from(vec![7u8; 100_000])), 1)),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Some((Err(std::io::Error::other("upstream broke")), 2))
                    }
                    _ => None,
                }
            })),
        ),
        ["doc"] => text(200, &[("content-type", "text/plain")], "see {{BASE}}/file"),
        // A module registry's download step: no content, the answer in a field.
        ["nocontent"] => reply(204, &[("x-sum-sha1", "elsewhere")], Body::empty()),
        ["coded", coding, len] => coded_answer(headers, Some(coding), len.parse().unwrap()).await,
        ["packument", len] => coded_answer(headers, None, len.parse().unwrap()).await,
        ["cc"] => text(
            200,
            &[
                ("cache-control", "public, max-age=300"),
                ("cache-control", "must-revalidate, no-transform"),
            ],
            "cache-controlled",
        ),
        ["dated"] => text(
            200,
            &[
                ("etag", "\"dated\""),
                ("last-modified", "Sat, 01 Jan 2022 00:00:00 GMT"),
            ],
            "see {{BASE}}/file, as of 2022",
        ),
        ["n", n] => text(200, &[], n),
        // Listings for a minimum release age: `rel/<v>:<seconds ago>,...` lists each version with
        // its release time (`u` for none, `!` alone for an unreadable document); `names/...`
        // lists them without, each dated by `info/<v>:<seconds ago>`.
        ["rel", spec] => text(
            200,
            &[("content-type", "text/plain")],
            &min_age::released(spec),
        ),
        ["names", spec] => text(200, &[], &spec.replace(',', "\n")),
        ["info", item] => text(200, &[], &min_age::released(item)),
        ["blob", version] => text(200, &[], &format!("artefact {version}")),
        // Bodies naming their own SHA-256 in a field, rightly or not, and checksum files beside
        // bodies, one wrong, one missing.
        ["summed"] => {
            let sum = hex(b"summed body");
            text(
                200,
                &[("x-sum-sha1", "not checked"), ("x-sum-sha256", &sum)],
                "summed body",
            )
        }
        // A body naming its SHA-1 and SHA-512, each right or wrong.
        ["multisummed", sha1, sha512] => {
            use sha1::Digest as _;
            let body = b"multisummed body";
            let other = b"another body";
            let pick = |right: &str| {
                if right == "right" {
                    &body[..]
                } else {
                    &other[..]
                }
            };
            let to_hex = |bytes: Vec<u8>| {
                bytes
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .concat()
            };
            let sha1 = to_hex(sha1::Sha1::digest(pick(sha1)).to_vec());
            let sha512 = to_hex(sha2::Sha512::digest(pick(sha512)).to_vec());
            text(
                200,
                &[("x-sum-sha1", &sha1), ("x-sum-sha512", &sha512)],
                "multisummed body",
            )
        }
        // A mebibyte, so the head and the first bytes reach the client before the mismatch.
        ["missummed"] => reply(
            200,
            &[
                ("content-length", "1048576"),
                ("x-sum-sha256", &hex(b"another body")),
            ],
            data_body(1 << 20, None),
        ),
        ["wrongsum"] => reply(
            200,
            &[("content-length", "1048576")],
            data_body(1 << 20, None),
        ),
        ["checked"] => text(200, &[], "checked body"),
        ["checked.sha256"] => text(200, &[], &format!("{}  checked\n", hex(b"checked body"))),
        ["wrongsum.sha256" | "storedwrong.sum" | "unstored.sum"] => {
            text(200, &[], &hex(b"another body"))
        }
        ["nosum"] => text(200, &[], "unsummed body"),
        ["stored" | "storedwrong"] => text(200, &[], "stored body"),
        ["stored.sum"] => text(200, &[], &hex(b"stored body")),
        ["unstored"] => text(200, &[], "unstored body"),
        // Documents naming the path of another object, for requests planned from them.
        ["pointer", rest @ ..] => text(200, &[], &format!("/{}", rest.join("/"))),
        ["gzpointer", rest @ ..] => {
            let body = encoded(
                Some(Coding::Gzip),
                format!("/{}", rest.join("/")).into_bytes(),
            )
            .await;
            let length = body.len().to_string();
            reply(
                200,
                &[("content-length", &length), ("content-encoding", "gzip")],
                Body::full(body),
            )
        }
        ["flakypointer"] => {
            if state.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                text(200, &[("etag", "\"p1\"")], "/i/hello")
            } else {
                text(503, &[], "down")
            }
        }
        _ => text(404, &[], "no such path"),
    }
}

/// The SHA-256 of `body`, in hex.
fn hex(body: &[u8]) -> String {
    Digest::from_bytes(Sha256::digest(body).into()).to_string()
}

async fn start_upstream() -> (SocketAddr, Arc<UpstreamState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(UpstreamState::default());
    *state.port.lock().unwrap() = address.port();
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(upstream_answer(state, request).await) }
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
// The test protocol: the first path segment picks the class.

#[derive(Debug)]
struct Proto {
    upstream: String,
    dead: String,
    /// The redirect hosts it names for `k` requests.
    redirect_hosts: Vec<String>,
}

impl Protocol for Proto {
    fn forwards_authorization(&self, request: &Request, _plan: &Plan) -> bool {
        request.path.starts_with("/f/")
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per kind of request the tests make, read in one place"
    )]
    fn classify(&self, request: &Request) -> Result<Plan> {
        let path = request.path.trim_start_matches('/');
        let (kind, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut headers = Headers::new();
        // The worst case for hygiene: every client field copied upstream.
        for (name, value) in request.headers.iter() {
            headers.append(name, value);
        }
        let upstream = |url: String| UpstreamRequest {
            method: if request.method == Method::Post {
                Method::Post
            } else {
                Method::Get
            },
            url,
            headers: headers.clone(),
        };
        let mut plan = Plan {
            key: CacheKey::new(path),
            class: Class::Immutable,
            upstreams: vec![upstream(format!("{}/{rest}", self.upstream))],
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
        };
        match kind {
            // `j`: its errors are worded by the protocol; `q`: so are they, and a final 401 or
            // 403 is answered as a 404; `c` and `n`: checked against a checksum document
            // ([`Proto::checksum_documents`]); `o`: against one planned from another document.
            "i" | "j" | "q" | "c" | "n" | "o" | "mi" => {}
            // `k`: the protocol names `localhost` as a redirect host for it; `y`: a POST keeps
            // its method and body through a 301 or 302.
            "k" | "y" => {
                for upstream in &mut plan.upstreams {
                    upstream.headers.append("x-kind", kind);
                }
            }
            // `v`: revalidated with a HEAD by `docker-content-digest`.
            "m" | "v" => {
                plan.class = Class::Mutable {
                    ttl: Duration::ZERO,
                }
            }
            // `t`: recorded under its digest too, as `d/<digest>/<rest>`; `g`: compressible
            // ([`Proto::compressible`]).
            "h" | "t" | "g" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                }
            }
            // `b/<anchor>/<path>`: fresh for an hour, but never older than `m/<anchor>`.
            "b" => {
                let (anchor, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                plan.fresh_after = vec![CacheKey::new(format!("m/{anchor}"))];
                plan.upstreams = vec![upstream(format!("{}/{rest}", self.upstream))];
            }
            "d" => {
                let (hex, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.expected_digest = Some(hex.parse()?);
                plan.upstreams = vec![upstream(format!("{}/{rest}", self.upstream))];
            }
            // `f`: passed through with the client's own `Authorization`; `f/dead/<path>` to an
            // upstream nothing listens on.
            "p" | "f" => {
                plan.class = Class::PassThrough;
                if let Some(rest) = rest.strip_prefix("dead/") {
                    plan.upstreams = vec![upstream(format!("{}/{rest}", self.dead))];
                }
            }
            "s" => {
                plan.class = Class::Synthesised;
                plan.upstreams.clear();
            }
            // `e` is compressible too ([`Proto::compressible`]), as `g` is.
            "r" | "e" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                plan.rewrite = true;
            }
            "a" => {
                plan.upstreams
                    .insert(0, upstream(format!("{}/{rest}", self.dead)));
            }
            // `x/<path>`: planned from the document at `/<path>`, which names the object's path.
            "x" => {
                plan.class = Class::Dependent;
                plan.upstreams.clear();
            }
            "w" => return Err(Error::Unsupported("this cache is read-only".to_owned())),
            // Minimum release age (see `min_age`): listings, fresh for an hour...
            "ml" | "mw" | "mn" | "mo" | "mf" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                let listed = rest.split_once("/rel/").map_or(rest, |(_, spec)| spec);
                if kind == "mo" {
                    plan.upstreams = vec![upstream(format!("{}/rel/{listed}", self.upstream))];
                }
            }
            // ... and artefacts (`mi/info/...`, plain, dates a `names` listing): `mz/<version>/rel/<spec>`, refused with 404, `mg/...` with 403.
            // `md/...`: dated by a listing planned from another document.
            "mz" | "mg" | "md" => {
                let (version, _) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.upstreams = vec![upstream(format!("{}/blob/{version}", self.upstream))];
            }
            // `mx/<version>/<len>/rel/<spec>`: an artefact of that listing whose upstream is
            // `/gated/<len>`, held halfway until the test lets it go.
            "mx" => {
                let mut parts = rest.splitn(3, '/');
                let (_, len) = (parts.next(), parts.next().ok_or(Error::NotFound)?);
                plan.upstreams = vec![upstream(format!("{}/gated/{len}", self.upstream))];
            }
            "z" => plan.upstreams = vec![upstream(format!("{}/{rest}", self.dead))],
            _ => return Err(Error::NotFound),
        }
        Ok(plan)
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let text = String::from_utf8(document.body.to_vec())
            .map_err(|_| Error::Invalid("not text".to_owned()))?;
        Ok(Document {
            headers: document.headers,
            body: Bytes::from(text.replace("{{BASE}}", &request.base_url)),
        })
    }

    fn dependency(&self, request: &Request) -> Result<String> {
        let rest = request.path.strip_prefix("/x/").ok_or(Error::NotFound)?;
        Ok(format!("/{rest}"))
    }

    /// The document is the object's path; `unreadable` cannot be read, anything else that is
    /// not a path names nothing.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let text = String::from_utf8_lossy(&dependency.body).into_owned();
        if text == "unreadable" {
            return Err(Error::Invalid("not a path".to_owned()));
        }
        if !text.starts_with('/') {
            return Err(Error::NotFound);
        }
        self.classify(&Request {
            path: text,
            ..request.clone()
        })
    }

    /// `x/<path>/fallback`: `/i/hello` when its document is out of reach.
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        request.path.ends_with("/fallback").then(|| {
            self.classify(&Request {
                path: "/i/hello".to_owned(),
                ..request.clone()
            })
            .unwrap()
        })
    }

    /// Objects below `/uncredited/` never get the cache's `fetch.headers`.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        !upstream.url.contains("/uncredited/")
    }

    fn synthesise(&self, request: &Request) -> Result<Document> {
        let mut headers = Headers::new();
        headers.append("content-type", "text/plain");
        Ok(Document {
            headers,
            body: Bytes::from(format!("made for {}", request.base_url)),
        })
    }

    fn token_request(
        &self,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
    ) -> Option<TokenRequest> {
        let realm = challenge.param("realm")?;
        let scope = challenge.param("scope")?;
        // `/own/` objects take the protocol's own credentials, not the cache's.
        let own = upstream.url.contains("/own/");
        Some(TokenRequest {
            request: UpstreamRequest {
                method: Method::Get,
                url: format!("{realm}?scope={scope}"),
                headers: Headers::new(),
            },
            credentials: !own,
            authorization: own.then(|| Secret::new("Basic dXNlcjpwYXNz")),
        })
    }

    fn token_scope(&self, upstream: &UpstreamRequest) -> Option<String> {
        (upstream.url.contains("/scoped/") || upstream.url.contains("/own/"))
            .then(|| "repo:pull".to_owned())
    }

    fn head_validator(&self, plan: &Plan) -> Option<&'static str> {
        plan.key
            .as_str()
            .starts_with("v/")
            .then_some("docker-content-digest")
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &["x-sum-sha1"]
    }

    fn answer_checksums(&self, _plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        ["x-sum-sha256", "x-sum-sha1", "x-sum-sha512"]
            .iter()
            .filter_map(|name| Checksum::from_hex(headers.get(name)?))
            .collect()
    }

    /// pacote's way: the client names the digest it expects (here in hex).
    fn request_checksums(&self, request: &Request, _plan: &Plan) -> Vec<Checksum> {
        request
            .headers
            .get("x-integrity")
            .and_then(Checksum::from_hex)
            .into_iter()
            .collect()
    }

    /// `c/<path>`: checked against `/i/<path>.sha256`, fetched through the cache when it is
    /// not; `n/<path>`: against `/h/<path>.sum`, only when that is cached.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let document = |path: String, fetch| ChecksumDocument {
            path,
            headers: Headers::new(),
            fetch,
        };
        if let Some(rest) = request.path.strip_prefix("/c/") {
            vec![document(format!("/i/{rest}.sha256"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/o/") {
            // Planned from a document naming its path (`x`, `pointer`).
            vec![document(format!("/x/i/pointer/i/{rest}.sha256"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/n/") {
            vec![
                document(format!("/h/{rest}.none"), false),
                document(format!("/h/{rest}.sum"), false),
            ]
        } else {
            Vec::new()
        }
    }

    fn document_checksums(
        &self,
        _request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        std::str::from_utf8(&document.body)
            .ok()
            .and_then(|text| text.split_whitespace().next())
            .and_then(Checksum::from_hex)
            .into_iter()
            .collect()
    }

    fn digest_key(&self, plan: &Plan, digest: &Digest) -> Option<CacheKey> {
        let rest = plan.key.as_str().strip_prefix("t/")?;
        Some(CacheKey::new(format!("d/{digest}/{rest}")))
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        if upstream.headers.get("x-kind") == Some("k") {
            &self.redirect_hosts
        } else {
            &[]
        }
    }

    fn redirect_fields(&self, _upstream: &UpstreamRequest) -> &'static [&'static str] {
        &["x-sum-sha1"]
    }

    fn redirect_keeps_post(&self, upstream: &UpstreamRequest) -> bool {
        upstream.headers.get("x-kind") == Some("y")
    }

    fn compressible(&self, plan: &Plan) -> bool {
        ["g/", "e/"]
            .iter()
            .any(|kind| plan.key.as_str().starts_with(kind))
    }

    /// Two requests an hour to the fake upstream's `/budgeted/...`.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<cachedaddy_api::Budget> {
        upstream
            .url
            .contains("/budgeted/")
            .then(|| cachedaddy_api::Budget::per("test-budget", 2, Duration::from_hours(1)))
    }

    fn upstream_refused(&self, plan: &Plan, status: u16) -> Option<Refusal> {
        plan.key.as_str().starts_with("q/").then(|| Refusal {
            status: 404,
            message: format!("name unknown: upstream answered {status}"),
        })
    }

    fn error_document(&self, path: &str, status: u16, message: &str) -> Option<Document> {
        if !["/j/", "/q/", "/f/"]
            .iter()
            .any(|kind| path.starts_with(kind))
        {
            return None;
        }
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        Some(Document {
            headers,
            body: Bytes::from(format!("{{\"status\":{status},\"message\":{message:?}}}")),
        })
    }

    /// `i/v/<package>/<version>/...`: a download of that version, which only this hook names (as
    /// apt's and OCI's do); everything else as `aged` says.
    fn artefact_version(&self, request: &Request, plan: &Plan) -> Option<(String, String)> {
        if let Some(rest) = request.path.strip_prefix("/i/v/") {
            let mut parts = rest.splitn(3, '/');
            return Some((parts.next()?.to_owned(), parts.next()?.to_owned()));
        }
        match self.aged(request, plan)? {
            cachedaddy_api::Aged::Artefact(a) => Some((a.package, a.version)),
            cachedaddy_api::Aged::Listing(_) => None,
        }
    }

    fn aged(&self, request: &Request, _plan: &Plan) -> Option<cachedaddy_api::Aged> {
        min_age::aged(request)
    }

    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[cachedaddy_api::Sourced],
        _cutoff: SystemTime,
    ) -> Result<cachedaddy_api::Releases> {
        min_age::release_times(request, document, sources)
    }

    fn withhold(
        &self,
        request: &Request,
        document: Document,
        _sources: &[cachedaddy_api::Sourced],
        held: &[String],
    ) -> Result<Document> {
        min_age::withhold(request, document, held)
    }

    fn withheld_status(&self, request: &Request) -> u16 {
        if request.path.starts_with("/mg/") {
            403
        } else {
            404
        }
    }

    fn token(&self, answer: Document) -> Result<Token> {
        let text = String::from_utf8_lossy(&answer.body).into_owned();
        let (token, expires) = text
            .split_once(' ')
            .ok_or_else(|| Error::Invalid("no token".to_owned()))?;
        Ok(Token {
            value: Secret::new(token),
            expires_in: expires.parse().ok().map(Duration::from_secs),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The harness: upstream, stores, fetcher, server.

pub(crate) struct Harness {
    _dir: tempfile::TempDir,
    pub(crate) upstream: Arc<UpstreamState>,
    upstream_port: u16,
    /// The test protocol's upstream that refuses connections (`a`, `z`).
    pub(crate) dead: ClosedPort,
    server: Option<Server>,
    pub(crate) address: SocketAddr,
    pub(crate) fetcher: Arc<Fetcher>,
    pub(crate) blob: Arc<dyn BlobStore>,
    pub(crate) metadata: Arc<dyn MetadataStore>,
    pub(crate) metrics: Arc<Metrics>,
    /// The internal listener's address, when it runs one.
    pub(crate) internal: Option<SocketAddr>,
}

/// Wraps the stores the harness opens, as a test double does.
pub(crate) type Wrap = Box<dyn FnOnce(Arc<dyn BlobStore>, Arc<dyn MetadataStore>) -> Stores + Send>;

/// A blob store and a metadata store.
pub(crate) type Stores = (Arc<dyn BlobStore>, Arc<dyn MetadataStore>);

/// What a test may change.
pub(crate) struct Setup {
    pub(crate) fetch: Fetch,
    pub(crate) memory: u64,
    pub(crate) touch_interval: Duration,
    pub(crate) wrap: Option<Wrap>,
    /// The coordinator, if not an in-process one with 30 s leases.
    pub(crate) coordinator: Option<Arc<dyn Coordinator>>,
    /// The exporters' telemetry, started, whose readers the metrics feed.
    pub(crate) telemetry: Option<crate::Telemetry>,
    /// The cache's auth schemes; none by default.
    pub(crate) auth: Vec<(String, Arc<dyn cachedaddy_api::AuthScheme>)>,
    /// The admin listener's auth schemes; none by default.
    pub(crate) admin_auth: Vec<Arc<dyn cachedaddy_api::AuthScheme>>,
    /// The cache's minimum release age; none by default.
    pub(crate) min_age: Option<Arc<crate::min_age::Policy>>,
    /// The cache's denylist; none by default.
    pub(crate) deny: Option<Arc<crate::deny::DenyList>>,
    /// The internal listener other replicas stream from; none by default.
    pub(crate) internal: Option<crate::settings::Internal>,
    /// The socket bound to the internal listener's address, held from before its address was
    /// chosen so no other test can take the port; bound at start when none.
    pub(crate) internal_socket: Option<std::net::TcpListener>,
    /// Timeouts of the fake upstream's own (`fetch.upstreams`, keyed by its URL and port).
    pub(crate) upstream_timeouts: Option<crate::settings::UpstreamSettings>,
}

impl Default for Setup {
    fn default() -> Self {
        let fetch = Fetch {
            redirect_hosts: vec!["localhost".to_owned()],
            // The test upstreams are on loopback, which a redirect to another host may not
            // reach unless allowed.
            redirect_private: ["127.0.0.0/8", "::1"]
                .into_iter()
                .map(|prefix| prefix.to_owned().try_into().unwrap())
                .collect(),
            headers: BTreeMap::from([(
                "authorization".to_owned(),
                Secret::new("Basic dXNlcjpwYXNz"),
            )]),
            connect_timeout: HumanDuration(Duration::from_secs(2)),
            response_timeout: HumanDuration(Duration::from_secs(5)),
            ..Fetch::default()
        };
        Self {
            fetch,
            memory: 64 << 20,
            touch_interval: Duration::from_hours(1),
            wrap: None,
            coordinator: None,
            telemetry: None,
            auth: Vec::new(),
            admin_auth: Vec::new(),
            min_age: None,
            deny: None,
            internal: None,
            internal_socket: None,
            upstream_timeouts: None,
        }
    }
}

/// The redb page cache the tests open, counted in the memory cap.
const META_CACHE: u64 = 1 << 20;

impl Harness {
    pub(crate) async fn new() -> Self {
        Self::with(Setup::default()).await
    }

    pub(crate) async fn with(setup: Setup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (up, upstream) = start_upstream().await;
        // A port nothing listens on, held for the harness's life.
        let dead = ClosedPort::new();
        let blob: Arc<dyn BlobStore> =
            Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap());
        let metadata: Arc<dyn MetadataStore> = Arc::new(
            RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(META_CACHE))
                .await
                .unwrap(),
        );
        let (blob, metadata) = match setup.wrap {
            Some(wrap) => wrap(blob, metadata),
            None => (blob, metadata),
        };
        let metrics = Arc::new(
            match &setup.telemetry {
                Some(telemetry) => Metrics::with_telemetry(telemetry),
                None => Metrics::new(),
            }
            .unwrap(),
        );
        let fetcher = Arc::new(
            Fetcher::new(
                Arc::clone(&blob),
                Arc::clone(&metadata),
                setup
                    .coordinator
                    .unwrap_or_else(|| Arc::new(InProcessCoordinator::new())),
                &metrics,
                Options {
                    spool: dir.path().join("spool"),
                    memory: setup.memory,
                    set_aside: 0,
                    touch_interval: setup.touch_interval,
                    upstream_roots: None,
                },
            )
            .unwrap(),
        );
        let route = Route {
            name: CacheName::new("test").unwrap(),
            ecosystem: "proto".to_owned(),
            hosts: vec![Host::try_from("cache.test".to_owned()).unwrap()],
            path_prefix: PathPrefix::default(),
            listeners: None,
            allow: Vec::new(),
            max_request_body: 1024,
            protocol: Arc::new(Proto {
                upstream: format!("http://{up}"),
                dead: format!("http://{}", dead.address),
                redirect_hosts: vec!["localhost".to_owned()],
            }),
            auth: setup.auth,
            anonymous_from: Vec::new(),
            validator: None,
            fetch: {
                let mut fetch = setup.fetch;
                if let Some(timeouts) = setup.upstream_timeouts {
                    fetch.upstreams.insert(format!("http://{up}"), timeouts);
                }
                fetch
            },
            min_age: setup.min_age,
            deny: setup.deny,
            labels: crate::route::Labels::default(),
        };
        let server = Server::start(
            Spec {
                listeners: vec![Listener::new(SocketAddr::from(([127, 0, 0, 1], 0)))],
                admin: Admin {
                    address: SocketAddr::from(([127, 0, 0, 1], 0)),
                    ..Admin::default()
                },
                admin_auth: setup.admin_auth,
                routes: RouteTable::new(vec![route]).unwrap(),
                certificates: crate::Certificates::new(),
            },
            Arc::clone(&fetcher) as _,
            Arc::clone(&metrics),
            crate::Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        let internal = internal(setup.internal, setup.internal_socket, &fetcher, &server);
        Self {
            _dir: dir,
            upstream,
            upstream_port: up.port(),
            dead,
            server: Some(server),
            address,
            fetcher,
            blob,
            metadata,
            metrics,
            internal,
        }
    }

    /// Sends a request and returns the response with its body unread.
    pub(crate) async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> http::Response<Incoming> {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder().method(method).uri(path);
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            request = request.header("host", "cache.test");
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        sender
            .send_request(request.body(Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap()
    }

    /// A whole response; then waits for the fetch it started, if any, to commit, so the next
    /// request sees the entry rather than joining the fetch.
    pub(crate) async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let reply = Reply::read(self.send("GET", path, headers).await).await;
        self.fetcher.idle().await;
        reply
    }

    pub(crate) async fn get(&self, path: &str) -> Reply {
        self.get_with(path, &[]).await
    }

    /// A whole response to a POST of `body`; then waits for the fetch it started, as
    /// [`Harness::get_with`] does.
    pub(crate) async fn post(&self, path: &str, body: &'static str) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "cache.test")
            .body(Full::new(Bytes::from_static(body.as_bytes())))
            .unwrap();
        let reply = Reply::read(sender.send_request(request).await.unwrap()).await;
        self.fetcher.idle().await;
        reply
    }

    /// The server, to wire what a test builds beside the fetcher (an evictor's purger).
    pub(crate) fn server(&self) -> &Server {
        self.server.as_ref().expect("the server runs until stop")
    }

    pub(crate) fn key(path: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("test").unwrap(),
            key: CacheKey::new(path.trim_start_matches('/')),
        }
    }

    pub(crate) fn metric(&self, name: &str) -> u64 {
        let text = self.metrics.render().unwrap();
        text.lines()
            .filter(|line| line.starts_with(name) && !line.starts_with('#'))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    /// [`Harness::metric`], only the series whose labels hold `label` (`result="answered"`).
    pub(crate) fn metric_with(&self, name: &str, label: &str) -> u64 {
        let text = self.metrics.render().unwrap();
        text.lines()
            .filter(|line| line.starts_with(name) && line.contains(label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    pub(crate) async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }

    /// Shuts down as `cachedaddy serve` does (the drain within `grace`, then the last touches),
    /// drops every store, and gives back their directory, so a test can open them again as the
    /// next process would.
    pub(crate) async fn shut_down(mut self, grace: Duration) -> (Drained, tempfile::TempDir) {
        let server = self.server.take().expect("serving");
        let drained = server.shutdown(grace).await;
        self.fetcher.shutdown().await;
        let Self { _dir: dir, .. } = self;
        (drained, dir)
    }
}

/// Streams between replicas when `settings` asks, on `socket` if one is bound already: the
/// internal listener's address.
fn internal(
    settings: Option<crate::settings::Internal>,
    socket: Option<std::net::TcpListener>,
    fetcher: &Fetcher,
    server: &Server,
) -> Option<SocketAddr> {
    let endpoint = fetcher.stream_between_replicas(&settings?).unwrap();
    let inherited = crate::Inherited::from_sockets(socket.into_iter().collect());
    Some(server.start_internal_from(endpoint, inherited).unwrap())
}

/// The metadata store in `dir`, opened again.
async fn reopen_metadata(dir: &std::path::Path) -> RedbMetadataStore {
    RedbMetadataStore::open(dir.join("meta.redb"), ByteSize(META_CACHE))
        .await
        .expect("every handle on the store is gone")
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    headers: HeaderMap,
    pub(crate) body: std::result::Result<Vec<u8>, String>,
}

impl Reply {
    pub(crate) async fn read(response: http::Response<Incoming>) -> Self {
        let (parts, body) = response.into_parts();
        let body = match body.collect().await {
            Ok(collected) => Ok(collected.to_bytes().to_vec()),
            Err(error) => Err(error.to_string()),
        };
        Self {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        }
    }

    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(self.body.as_ref().expect("a complete body")).into_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn a_miss_then_a_hit() {
    let h = Harness::new().await;
    let first = h.get("/i/hello").await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), "hello world");
    assert_eq!(first.header("content-length"), "11");
    assert_eq!(first.header("etag"), "\"v1\"");
    assert_eq!(first.header("content-type"), "text/plain");
    assert_eq!(
        first.header("last-modified"),
        "Sun, 29 Nov 2026 10:00:00 GMT"
    );
    assert_eq!(
        first.header("set-cookie"),
        "",
        "upstream cookies are not replayed"
    );
    let second = h.get("/i/hello").await;
    assert_eq!(second.status, 200);
    assert_eq!(second.text(), "hello world");
    for name in ["content-length", "etag", "content-type", "last-modified"] {
        assert_eq!(second.header(name), first.header(name), "{name}");
    }
    assert_eq!(second.header("accept-ranges"), "bytes");
    assert_eq!(h.upstream.count("/hello"), 1, "the hit asks nobody");
    assert_eq!(h.metric("cachedaddy_misses_total"), 1);
    assert_eq!(h.metric("cachedaddy_hits_total"), 1);
    assert!(h.metric("cachedaddy_bytes_served_bytes_total") >= 22);
    assert!(h.metric("cachedaddy_upstream_bytes_bytes_total") >= 11);
    assert!(h.metric("http_client_request_duration_seconds_count") >= 1);
    let stats = h.metrics.stats.totals("test");
    assert_eq!(
        stats.upstream_bytes,
        h.metric("cachedaddy_upstream_bytes_bytes_total"),
        "the stats history counts the upstream bytes the instrument does"
    );
    assert_eq!(stats.upstream_errors, 0);
    // A client's conditional request on a hit.
    let conditional = h.get_with("/i/hello", &[("if-none-match", "\"v1\"")]).await;
    assert_eq!(conditional.status, 304);
    h.stop().await;
}

#[tokio::test]
async fn a_fresh_mutable_entry_is_not_revalidated() {
    let h = Harness::new().await;
    assert_eq!(h.get("/h/changing").await.text(), "version 1");
    assert_eq!(h.get("/h/changing").await.text(), "version 1");
    assert_eq!(h.upstream.count("/changing"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_304_renews_the_entry() {
    let h = Harness::new().await;
    assert_eq!(h.get("/m/revalidate").await.text(), "the same every time");
    let before = h
        .metadata
        .get_entry(Harness::key("/m/revalidate"))
        .await
        .unwrap()
        .unwrap();
    let second = h.get("/m/revalidate").await;
    assert_eq!(second.status, 200);
    assert_eq!(second.text(), "the same every time");
    let seen = h.upstream.seen("/revalidate");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].headers["if-none-match"], "\"v1\"");
    let after = h
        .metadata
        .get_entry(Harness::key("/m/revalidate"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.digest, before.digest);
    assert!(after.fetched_at > before.fetched_at, "renewed");
    assert_eq!(h.metric("cachedaddy_revalidations_total"), 1);
    assert_eq!(h.metric("cachedaddy_not_modified_total"), 1);
    h.stop().await;
}

#[tokio::test]
async fn an_entry_is_fresh_only_while_no_older_than_its_anchor() {
    let h = Harness::new().await;
    // No anchor cached: revalidated whatever its TTL.
    assert_eq!(h.get("/b/absent/changing").await.text(), "version 1");
    assert_eq!(h.get("/b/absent/changing").await.text(), "version 2");
    // Fetched after its anchor: fresh for its TTL.
    assert_eq!(h.get("/m/revalidate").await.status, 200);
    assert_eq!(h.get("/b/revalidate/changing").await.text(), "version 3");
    assert_eq!(h.get("/b/revalidate/changing").await.text(), "version 3");
    assert_eq!(h.upstream.count("/changing"), 3);
    // The anchor revalidated (a 304 renews it): the entry is older, so it is revalidated too.
    assert_eq!(h.get("/m/revalidate").await.status, 200);
    assert_eq!(h.upstream.count("/revalidate"), 2);
    assert_eq!(h.get("/b/revalidate/changing").await.text(), "version 4");
    assert_eq!(h.get("/b/revalidate/changing").await.text(), "version 4");
    assert_eq!(h.upstream.count("/changing"), 4);
    h.stop().await;
}

#[tokio::test]
async fn a_200_on_revalidation_replaces_the_entry() {
    let h = Harness::new().await;
    assert_eq!(h.get("/m/changing").await.text(), "version 1");
    let second = h.get("/m/changing").await;
    assert_eq!(second.text(), "version 2");
    assert_eq!(second.header("etag"), "\"v2\"");
    let seen = h.upstream.seen("/changing");
    assert_eq!(seen[1].headers["if-none-match"], "\"v1\"");
    assert_eq!(h.get("/m/changing").await.text(), "version 3");
    h.stop().await;
}

#[tokio::test]
async fn upstream_failure_serves_the_stale_copy_marked_stale() {
    let h = Harness::new().await;
    assert_eq!(h.get("/m/flaky").await.text(), "fresh copy");
    let stale = h.get("/m/flaky").await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.text(), "fresh copy");
    assert!(stale.header("warning").starts_with("110 "), "{stale:?}");
    assert_eq!(h.metric("cachedaddy_stale_total"), 1);
    assert!(
        h.metrics.stats.totals("test").upstream_errors >= 1,
        "the failed upstream call is in the stats history"
    );
    h.stop().await;

    // With no stale allowance, the failure is the client's.
    let mut setup = Setup::default();
    setup.fetch.stale_if_error = HumanDuration(Duration::ZERO);
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/m/flaky").await.text(), "fresh copy");
    let failed = h.get("/m/flaky").await;
    assert_eq!(failed.status, 502, "{failed:?}");
    assert_eq!(failed.header("warning"), "");
    h.stop().await;
}

#[tokio::test]
async fn an_unreachable_upstream_fails_over_to_the_next() {
    let h = Harness::new().await;
    let reply = h.get("/a/hello").await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(reply.text(), "hello world");
    h.stop().await;
}

/// The unreachable upstream keeps its port while the harness lives: another test's upstream
/// handed it would answer in its place, turning a dependent request's 502 into a 200.
#[tokio::test]
async fn the_unreachable_upstream_keeps_its_port() {
    let h = Harness::new().await;
    assert!(
        TcpListener::bind(h.dead.address).await.is_err(),
        "another server took the unreachable upstream's port"
    );
    assert_eq!(h.get("/x/z/pointer/i/hello").await.status, 502);
    h.stop().await;
}

/// proxy.golang.org's answer for a version that does not exist.
const EXPLAINED: &str = "not found: example.com/m@v9.9.9: invalid version: unknown revision v9.9.9";

#[tokio::test]
async fn an_upstream_404s_own_body_reaches_the_client_and_is_remembered() {
    let h = Harness::new().await;
    // `j` words the core's errors as JSON: an upstream's own answer is left alone.
    for path in ["/i/explained", "/j/explained", "/g/explained-gzip"] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(reply.text(), EXPLAINED, "{path} {result}");
            assert_eq!(
                reply.header("content-type"),
                "text/plain; charset=UTF-8",
                "{path} {result}"
            );
            assert_eq!(reply.header("content-encoding"), "", "{path} {result}");
        }
    }
    assert_eq!(h.upstream.count("/explained"), 2);
    assert_eq!(h.upstream.count("/explained-gzip"), 1);
    let head = Reply::read(h.send("HEAD", "/i/explained", &[]).await).await;
    assert_eq!((head.status, head.text()), (404, String::new()));
    // A page rather than an explanation, or nothing at all: the core's own words.
    for path in ["/i/explained-at-length", "/i/unexplained"] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(reply.header("content-type"), "text/plain; charset=utf-8");
            assert!(reply.text().starts_with("not found"), "{path} {result}");
        }
    }
    h.stop().await;
}

#[tokio::test]
async fn upstream_404s_and_410s_are_remembered() {
    let h = Harness::new().await;
    for _ in 0..3 {
        assert_eq!(h.get("/i/missing").await.status, 404);
        assert_eq!(h.get("/i/gone").await.status, 410);
    }
    assert_eq!(h.upstream.count("/missing"), 1);
    assert_eq!(h.upstream.count("/gone"), 1);
    assert_eq!(h.metric("cachedaddy_negative_hits_total"), 4);
    h.stop().await;

    let mut setup = Setup::default();
    setup.fetch.negative_ttl = Some(HumanDuration(Duration::ZERO));
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(
        h.upstream.count("/missing"),
        2,
        "a zero TTL remembers nothing"
    );
    h.stop().await;
}

#[tokio::test]
async fn redirects_are_followed_within_the_hop_limit_and_the_allowlist() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/redirect/5").await.text(), "landed");
    assert_eq!(h.upstream.count("/redirect/0"), 1);
    let too_many = h.get("/i/redirect/6").await;
    assert_eq!(too_many.status, 502);
    assert!(
        too_many.text().contains("more than 5 redirects"),
        "{too_many:?}"
    );
    assert_eq!(
        h.upstream.count("/redirect/0"),
        1,
        "the sixth hop is never taken"
    );

    let away = h.get("/i/away").await;
    assert_eq!(away.status, 502);
    assert!(away.text().contains("elsewhere.invalid"), "{away:?}");

    // An allowed host of another origin: followed, without the cache's credentials.
    let allowed = h.get("/i/away-allowed").await;
    assert_eq!(allowed.text(), "hello world");
    let landed = h.upstream.seen("/hello");
    assert_eq!(landed.len(), 1);
    assert_eq!(
        landed[0].headers["host"],
        format!("localhost:{}", h.upstream_port)
    );
    assert!(!landed[0].headers.contains_key("authorization"));
    // The result is keyed by the client's URL.
    assert_eq!(h.get("/i/away-allowed").await.text(), "hello world");
    assert_eq!(h.upstream.count("/away-allowed"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_protocols_fields_of_a_redirect_to_another_host_are_carried_onto_its_answer() {
    use sha1::Digest as _;
    let h = Harness::new().await;
    let named = sha1::Sha1::digest(b"hello world")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .concat();
    // Carried onto the other host's answer: stored and served with it, and checked.
    for result in ["miss", "hit"] {
        let away = h.get("/i/signed/away/right").await;
        assert_eq!((away.status, away.text().as_str()), (200, "hello world"));
        assert_eq!(away.header("x-sum-sha1"), named, "{result}");
    }
    assert_eq!(h.upstream.count("/signed/away/right"), 1);
    let wrong = h.get("/i/signed/away/wrong").await;
    assert_eq!(wrong.status, 200);
    assert!(
        wrong.body.is_err(),
        "a carried checksum is checked: {wrong:?}"
    );
    // A redirect within the upstream's own origin: the answer keeps its own fields alone.
    let near = h.get("/i/signed/near/wrong").await;
    assert_eq!((near.status, near.text().as_str()), (200, "hello world"));
    assert_eq!(near.header("x-sum-sha1"), "");
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_404_keeps_the_protocols_stored_fields() {
    let h = Harness::new().await;
    for (path, body) in [("/i/reasoned", "Entry not found"), ("/i/reasoned-bare", "")] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(
                reply.header("x-sum-sha1"),
                "EntryNotFound",
                "{path} {result}"
            );
            assert_eq!(reply.text(), body, "{path} {result}");
        }
        let head = Reply::read(h.send("HEAD", path, &[]).await).await;
        assert_eq!(head.status, 404, "{path}");
        assert_eq!(head.header("x-sum-sha1"), "EntryNotFound", "{path} HEAD");
    }
    assert_eq!(h.upstream.count("/reasoned"), 1);
    assert_eq!(h.upstream.count("/reasoned-bare"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_protocol_may_name_redirect_hosts_for_an_upstream() {
    let mut setup = Setup::default();
    setup.fetch.redirect_hosts.clear();
    let h = Harness::with(setup).await;
    let refused = h.get("/i/away-allowed").await;
    assert_eq!(refused.status, 502, "{refused:?}");
    assert!(
        refused.text().contains("a redirect to localhost"),
        "{refused:?}"
    );
    let followed = h.get("/k/away-allowed").await;
    assert_eq!(followed.status, 200, "{followed:?}");
    assert_eq!(followed.text(), "hello world");
    h.stop().await;
}

#[tokio::test]
async fn a_redirect_to_another_host_reaches_no_private_address_unless_allowed() {
    let mut setup = Setup::default();
    setup.fetch.redirect_private.clear();
    let h = Harness::with(setup).await;
    for _ in 0..2 {
        let refused = h.get("/i/away-allowed").await;
        assert_eq!(refused.status, 502, "{refused:?}");
        let text = refused.text();
        assert!(text.starts_with("bad gateway: "), "{text}");
        assert!(text.contains("cannot connect to localhost: "), "{text}");
        assert!(
            text.contains(
                "not tried: a loopback address, which another host's redirect or token realm reaches \
                 only when fetch.redirect_private allows it"
            ),
            "{text}"
        );
    }
    assert_eq!(h.upstream.count("/hello"), 0, "never sent");
    assert_eq!(
        h.upstream.count("/away-allowed"),
        2,
        "the upstream's own host is not guarded, and a refusal is not remembered"
    );
    // The upstream itself is on loopback, and reached as configured.
    assert_eq!(h.get("/i/redirect/1").await.text(), "landed");
    h.stop().await;
}

#[tokio::test]
async fn a_token_realm_on_another_host_reaches_no_private_address_unless_allowed() {
    let mut setup = Setup::default();
    setup.fetch.redirect_private.clear();
    let h = Harness::with(setup).await;
    let refused = h.get("/i/far-realm/a").await;
    assert_eq!(refused.status, 502, "{refused:?}");
    let text = refused.text();
    assert!(text.contains("the upstream's token flow failed"), "{text}");
    assert!(text.contains("cannot connect to localhost: "), "{text}");
    assert!(
        text.contains(
            "not tried: a loopback address, which another host's redirect or token realm reaches \
             only when fetch.redirect_private allows it"
        ),
        "{text}"
    );
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 0, "never sent");
    // A realm on the upstream's own host is not guarded, as its redirects are not.
    assert_eq!(h.get("/i/protected/a").await.text(), "secret");
    h.stop().await;

    // `fetch.redirect_private` lets it through.
    let h = Harness::new().await;
    let allowed = h.get("/i/far-realm/a").await;
    assert_eq!(allowed.status, 200, "{allowed:?}");
    assert_eq!(allowed.text(), "secret");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_protocol_may_forward_the_clients_authorization_to_its_own_origin_only() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    assert_eq!(h.get_with("/f/echo", &job).await.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[0].headers["authorization"],
        "Bearer job-token",
        "the client's own, in place of the cache's"
    );
    // Not to another origin it is redirected to.
    assert_eq!(
        h.get_with("/f/away-allowed", &job).await.text(),
        "hello world"
    );
    let landed = h.upstream.seen("/hello");
    assert!(!landed[0].headers.contains_key("authorization"));
    // And never for a protocol that does not ask.
    assert_eq!(h.get_with("/p/echo", &job).await.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[1].headers["authorization"],
        "Basic dXNlcjpwYXNz"
    );
    h.stop().await;
}

/// Allows every credential, as `client`.
#[derive(Debug)]
struct AnyCredential;

impl cachedaddy_api::AuthScheme for AnyCredential {
    fn authenticate<'a>(
        &'a self,
        _: &'a cachedaddy_api::Credential,
    ) -> cachedaddy_api::BoxFuture<'a, cachedaddy_api::AuthDecision> {
        Box::pin(async {
            cachedaddy_api::AuthDecision::Allow(cachedaddy_api::Principal::configured("client"))
        })
    }
}

#[tokio::test]
async fn a_forwarded_429_is_passed_back_and_holds_no_one() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    // A 429 answered to one job's credential is that job's: passed back as it is, with its
    // `Retry-After`, and the next forwarded call is sent again.
    for n in 1..=2 {
        let limited = h.get_with("/f/limited/429/30", &job).await;
        assert_eq!(limited.status, 429, "{limited:?}");
        assert_eq!(limited.header("retry-after"), "30");
        assert_eq!(limited.text(), "slow down", "the upstream's own answer");
        assert_eq!(h.upstream.count("/limited/429/30"), n);
    }
    assert_eq!(h.metric("cachedaddy_upstream_holds_total"), 0);
    // A hold another request started on the origin does not stop a forwarded call either.
    assert_eq!(h.get("/i/limited/429/60").await.status, 503);
    assert_eq!(h.get("/i/echo").await.status, 503, "the origin is held");
    let forwarded = h.get_with("/f/echo", &job).await;
    assert_eq!(forwarded.status, 200, "{forwarded:?}");
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"answered\""),
        3
    );
    h.stop().await;
}

#[tokio::test]
async fn a_forwarded_call_to_an_unreachable_upstream_fails_fast_and_says_why() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    // The first call waits on the upstream, and is told why in the protocol's own words.
    let first = h.get_with("/f/dead/twirp/x", &job).await;
    assert_eq!(first.status, 502, "{first:?}");
    assert_eq!(first.header("content-type"), "application/json");
    assert!(first.text().contains("bad gateway"), "{}", first.text());
    // The next ones, within the cache's connect timeout, are answered at once: 503, with when to
    // come back.
    for _ in 0..3 {
        let fast = h.get_with("/f/dead/twirp/y", &job).await;
        assert_eq!(fast.status, 503, "{fast:?}");
        assert_eq!(fast.header("content-type"), "application/json");
        assert!(
            fast.text().contains("could not be reached a moment ago"),
            "{}",
            fast.text()
        );
        let after: u64 = fast.header("retry-after").parse().unwrap();
        assert!((1..=2).contains(&after), "{after}");
    }
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"unreachable\""),
        1
    );
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"failed_fast\""),
        3
    );
    // Other origins are not affected, and a request that forwards nothing is not either.
    assert_eq!(h.get_with("/f/echo", &job).await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn a_cache_with_auth_never_forwards_the_clients_authorization() {
    let h = Harness::with(Setup {
        auth: vec![("any".to_owned(), Arc::new(AnyCredential))],
        ..Setup::default()
    })
    .await;
    // On a cache with auth schemes, `Authorization` is this cache's credential: even a protocol
    // that forwards it (the Actions cache's artifact calls) sends the cache's own instead.
    let reply = h
        .get_with("/f/echo", &[("authorization", "Bearer cache-credential")])
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[0].headers["authorization"],
        "Basic dXNlcjpwYXNz"
    );
    h.stop().await;
}

#[tokio::test]
async fn the_cache_credentials_go_only_where_the_protocol_says() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/echo").await.status, 200);
    assert_eq!(h.get("/i/uncredited/echo").await.status, 200);
    let credited = &h.upstream.seen("/echo")[0].headers;
    assert_eq!(credited["authorization"], "Basic dXNlcjpwYXNz");
    let uncredited = &h.upstream.seen("/uncredited/echo")[0].headers;
    assert!(
        !uncredited.contains_key("authorization"),
        "the cache's credentials went to an upstream they do not belong to"
    );
    h.stop().await;
}

#[tokio::test]
async fn client_credentials_cookies_and_forwarding_never_go_upstream() {
    let h = Harness::new().await;
    let reply = h
        .get_with(
            "/i/echo",
            &[
                ("authorization", "Bearer client-secret"),
                ("cookie", "session=client-cookie"),
                ("proxy-authorization", "Basic client-proxy"),
                ("x-forwarded-for", "198.51.100.7"),
                ("x-forwarded-host", "client.example"),
                ("forwarded", "for=198.51.100.7"),
                ("via", "1.1 client-proxy"),
                ("x-real-ip", "198.51.100.7"),
                ("user-agent", "client-agent"),
                ("accept-encoding", "gzip"),
                ("range", "bytes=0-1"),
                ("accept", "text/plain"),
            ],
        )
        .await;
    assert_eq!(
        reply.status, 206,
        "the client's range is served from the cache"
    );
    let seen = &h.upstream.seen("/echo")[0].headers;
    let all = format!("{seen:?}");
    for leaked in [
        "client-secret",
        "client-cookie",
        "client-proxy",
        "198.51.100.7",
        "client.example",
        "client-agent",
    ] {
        assert!(!all.contains(leaked), "{leaked} went upstream: {all}");
    }
    for name in [
        "cookie",
        "forwarded",
        "via",
        "x-forwarded-for",
        "x-real-ip",
        "range",
    ] {
        assert!(!seen.contains_key(name), "{name} went upstream");
    }
    assert_eq!(
        seen["authorization"], "Basic dXNlcjpwYXNz",
        "the cache's own credentials"
    );
    assert!(
        seen["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("cachedaddy/")
    );
    assert_eq!(seen["accept-encoding"], "identity");
    assert_eq!(seen["accept"], "text/plain", "other fields pass");
    h.stop().await;
}

#[tokio::test]
async fn a_bearer_challenge_is_answered_with_the_protocols_token_flow() {
    let h = Harness::new().await;
    let reply = h.get("/i/protected/a").await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(reply.text(), "secret");
    let token = h.upstream.seen("/token?scope=repo:pull");
    assert_eq!(token.len(), 1);
    assert_eq!(token[0].headers["authorization"], "Basic dXNlcjpwYXNz");
    let tries = h.upstream.seen("/protected/a");
    assert_eq!(tries.len(), 2);
    assert_eq!(tries[1].headers["authorization"], "Bearer tok123");
    // Another object under the same challenge reuses the token.
    assert_eq!(h.get("/i/protected/b").await.text(), "secret");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_token_held_for_a_scope_is_tried_before_any_challenge() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/scoped/a").await.text(), "secret");
    assert_eq!(
        h.upstream.count("/scoped/a"),
        2,
        "the first meets the challenge"
    );
    assert_eq!(h.get("/i/scoped/b").await.text(), "secret");
    let tries = h.upstream.seen("/scoped/b");
    assert_eq!(
        tries.len(),
        1,
        "no 401 round trip: the held token goes first"
    );
    assert_eq!(tries[0].headers["authorization"], "Bearer tok123");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);

    // Refused (revoked), the held token is dropped and the challenge answered afresh.
    h.upstream
        .revoked
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(h.get("/i/scoped/c").await.text(), "secret");
    let tries = h.upstream.seen("/scoped/c");
    assert_eq!(tries.len(), 2, "the held token's 401 is the challenge");
    assert_eq!(tries[0].headers["authorization"], "Bearer tok123");
    assert_eq!(tries[1].headers["authorization"], "Bearer tok999");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 2);
    // The new one is held in its place.
    assert_eq!(h.get("/i/scoped/d").await.text(), "secret");
    assert_eq!(h.upstream.count("/scoped/d"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_token_request_carries_the_protocols_own_credentials() {
    let mut setup = Setup::default();
    // No cache-wide credentials: only the protocol's reach the token endpoint.
    setup.fetch.headers.clear();
    let h = Harness::with(setup).await;
    let reply = h.get("/i/own/a").await;
    assert_eq!(reply.text(), "secret", "{reply:?}");
    let token = h.upstream.seen("/token-own?scope=repo:pull");
    assert_eq!(token.len(), 1);
    assert_eq!(token[0].headers["authorization"], "Basic dXNlcjpwYXNz");
    let tries = h.upstream.seen("/own/a");
    assert!(
        tries[0].headers.get("authorization").is_none(),
        "the token's credentials go to the token endpoint only"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_protocol_may_revalidate_with_a_head_by_a_stored_field() {
    let h = Harness::new().await;
    assert_eq!(h.get("/v/digested").await.text(), "digested body");
    let again = h.get("/v/digested").await;
    assert_eq!(again.text(), "digested body");
    assert_eq!(again.header("docker-content-digest"), "sha256:one");
    let methods: Vec<_> = h
        .upstream
        .seen("/digested")
        .iter()
        .map(|seen| seen.method.clone())
        .collect();
    assert_eq!(methods, [http::Method::GET, http::Method::HEAD]);
    assert_eq!(h.metric("cachedaddy_not_modified_total"), 1);

    // A changed field: the HEAD, then the GET.
    assert_eq!(h.get("/v/redigested").await.text(), "redigested 1");
    assert_eq!(h.get("/v/redigested").await.text(), "redigested 3");
    let methods: Vec<_> = h
        .upstream
        .seen("/redigested")
        .iter()
        .map(|seen| seen.method.clone())
        .collect();
    assert_eq!(
        methods,
        [http::Method::GET, http::Method::HEAD, http::Method::GET]
    );
    // Other protocols' revalidations stay a conditional GET.
    assert_eq!(h.get("/m/revalidate").await.status, 200);
    assert_eq!(h.get("/m/revalidate").await.status, 200);
    assert!(
        h.upstream
            .seen("/revalidate")
            .iter()
            .all(|seen| seen.method == http::Method::GET)
    );
    h.stop().await;
}

#[tokio::test]
async fn a_head_revalidation_that_fails_serves_the_stale_copy_without_a_get() {
    let h = Harness::new().await;
    assert_eq!(h.get("/v/flaky").await.text(), "fresh copy");
    let stale = h.get("/v/flaky").await;
    assert_eq!(stale.text(), "fresh copy");
    assert!(stale.header("warning").starts_with("110 "), "{stale:?}");
    let methods: Vec<_> = h
        .upstream
        .seen("/flaky")
        .iter()
        .map(|seen| seen.method.clone())
        .collect();
    assert_eq!(methods, [http::Method::GET, http::Method::HEAD]);
    h.stop().await;
}

#[tokio::test]
async fn a_protocol_may_record_an_object_under_its_digest_too() {
    let h = Harness::new().await;
    assert_eq!(h.get("/t/hello").await.text(), "hello world");
    let digest = Digest::from_bytes(Sha256::digest(b"hello world").into());
    let by_digest = h.get(&format!("/d/{digest}/hello")).await;
    assert_eq!(by_digest.status, 200);
    assert_eq!(by_digest.text(), "hello world");
    assert_eq!(by_digest.header("content-type"), "text/plain");
    assert_eq!(h.upstream.count("/hello"), 1, "the digest's entry is a hit");
    assert!(
        h.metadata
            .get_entry(Harness::key(&format!("/d/{digest}/hello")))
            .await
            .unwrap()
            .is_some(),
        "recorded in the store, not only the index"
    );
    h.stop().await;
}

#[tokio::test]
async fn unsupported_requests_are_405_and_errors_may_be_worded_by_the_protocol() {
    let h = Harness::new().await;
    let refused = h.get("/w/anything").await;
    assert_eq!(refused.status, 405);
    assert_eq!(refused.header("allow"), "GET, HEAD");

    let missing = h.get("/j/unexplained").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.header("content-type"), "application/json");
    assert!(
        missing.text().starts_with("{\"status\":404,"),
        "{missing:?}"
    );
    let delete = Reply::read(h.send("DELETE", "/j/x", &[]).await).await;
    assert_eq!(delete.status, 405);
    assert_eq!(delete.header("allow"), "GET, HEAD, POST, PUT");
    assert!(delete.text().starts_with("{\"status\":405,"), "{delete:?}");
    // Paths the protocol leaves alone keep the core's text.
    assert_eq!(
        h.get("/i/unexplained").await.header("content-type"),
        "text/plain; charset=utf-8"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_final_401_or_403_is_502_unless_the_protocol_answers_it_and_never_a_challenge() {
    let h = Harness::new().await;
    for status in ["401", "403"] {
        let path = format!("/denied/{status}/i");
        for asked in 1..=2 {
            let reply = h.get(&format!("/i{path}")).await;
            assert_eq!(reply.status, 502, "{reply:?}");
            assert_eq!(
                reply.text(),
                format!(
                    "bad gateway: upstream answered {status} {}\n",
                    reason(status)
                )
            );
            assert!(reply.headers.get("www-authenticate").is_none(), "{reply:?}");
            assert_eq!(
                h.upstream.count(&path),
                if status == "401" { 2 * asked } else { asked },
                "a 502 is not remembered; a 401 has its token flow and one retry"
            );
        }
    }
    let tries = h.upstream.seen("/denied/401/i");
    assert_eq!(
        tries[1].headers["authorization"], "Bearer tok123",
        "the token flow ran"
    );

    for status in ["401", "403"] {
        let path = format!("/denied/{status}/q");
        for _ in 0..3 {
            let reply = h.get(&format!("/q{path}")).await;
            assert_eq!(reply.status, 404, "{reply:?}");
            assert!(reply.headers.get("www-authenticate").is_none(), "{reply:?}");
            assert_eq!(reply.header("content-type"), "application/json");
            assert_eq!(
                reply.text(),
                format!(
                    "{{\"status\":404,\"message\":\"name unknown: upstream answered {status}\"}}"
                ),
                "worded by the protocol, and the same once remembered"
            );
        }
        assert_eq!(
            h.upstream.count(&path),
            if status == "401" { 2 } else { 1 },
            "remembered like a 404"
        );
    }
    assert_eq!(h.metric("cachedaddy_negative_hits_total"), 4);
    h.stop().await;
}

fn reason(status: &str) -> &'static str {
    if status == "401" {
        "Unauthorized"
    } else {
        "Forbidden"
    }
}

#[tokio::test]
async fn every_expected_digest_is_verified_whatever_its_algorithm() {
    use sha1::Digest as _;
    let h = Harness::new().await;
    let good = h.get("/i/multisummed/right/right").await;
    assert_eq!(good.text(), "multisummed body");
    let stored = h
        .metadata
        .get_entry(Harness::key("/i/multisummed/right/right"))
        .await
        .unwrap()
        .expect("stored");
    // The content address is still the body's SHA-256.
    assert_eq!(
        stored.digest,
        Digest::from_bytes(Sha256::digest(b"multisummed body").into())
    );
    for path in ["/i/multisummed/wrong/right", "/i/multisummed/right/wrong"] {
        // The head goes out whenever the body fails: an aborted body after a 200.
        let bad = h.get(path).await;
        assert_eq!(bad.status, 200, "{path}");
        assert!(bad.body.is_err(), "{path}: an aborted body");
        let entry = h.metadata.get_entry(Harness::key(path)).await.unwrap();
        assert!(entry.is_none(), "{path}: stored");
    }
    // A digest the request names, in SHA-512 (pacote's `pacote-integrity`).
    let sha512 = |body: &[u8]| {
        sha2::Sha512::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .concat()
    };
    let right = h
        .get_with("/i/n/5", &[("x-integrity", &sha512(b"5"))])
        .await;
    assert_eq!(right.text(), "5");
    let wrong = h
        .get_with("/i/n/6", &[("x-integrity", &sha512(b"5"))])
        .await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "an aborted body");
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/6"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 3);
    h.stop().await;
}

#[tokio::test]
async fn a_digest_mismatch_commits_nothing_and_aborts_every_waiter() {
    let h = Harness::new().await;
    let len = 1 << 20;
    let wrong = Digest::from_bytes([7; 32]);
    let path = format!("/d/{wrong}/delayed/{len}");
    let h = Arc::new(h);
    let mut clients = Vec::new();
    for _ in 0..3 {
        let h = Arc::clone(&h);
        let path = path.clone();
        clients.push(tokio::spawn(async move {
            Reply::read(h.send("GET", &path, &[]).await).await
        }));
    }
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.body.is_err(), "an aborted stream, not a complete one");
    }
    let key = Harness::key(&path);
    assert!(h.metadata.get_entry(key).await.unwrap().is_none());
    assert_eq!(h.blob.head(data_digest(len)).await.unwrap(), None);
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    // Nothing was stored, so the next request fetches again.
    let again = h.get(&path).await;
    assert!(again.body.is_err());
    assert_eq!(h.upstream.count(&format!("/delayed/{len}")), 2);

    // The right digest is stored.
    let right = format!("/d/{}/data/{len}", data_digest(len));
    assert_eq!(h.get(&right).await.body.unwrap(), data(len));
    assert_eq!(h.blob.head(data_digest(len)).await.unwrap(), Some(len));
    Arc::into_inner(h).unwrap().stop().await;
}

#[tokio::test]
async fn a_protocols_own_fields_are_stored_and_replayed() {
    let h = Harness::new().await;
    for result in ["miss", "hit"] {
        let reply = h.get("/i/summed").await;
        assert_eq!(reply.text(), "summed body", "{result}");
        assert_eq!(reply.header("x-sum-sha1"), "not checked", "{result}");
        // Only the fields the protocol names.
        assert_eq!(reply.header("x-sum-sha256"), "", "{result}");
    }
    assert_eq!(h.upstream.count("/summed"), 1);
    let entry = h
        .metadata
        .get_entry(Harness::key("/i/summed"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.headers.get("x-sum-sha1"), Some("not checked"));
    h.stop().await;
}

#[tokio::test]
async fn a_body_is_verified_against_the_digest_its_answer_names() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/summed").await.text(), "summed body");
    let wrong = h.get("/i/missummed").await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "an aborted stream, not a complete one");
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/missummed"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_published_checksum_file_is_fetched_first_and_verifies_the_body() {
    let h = Harness::new().await;
    for _ in 0..2 {
        assert_eq!(h.get("/c/checked").await.text(), "checked body");
    }
    // Asked once, beside the body; a hit asks for neither.
    let mut order: Vec<String> = h
        .upstream
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.path.clone())
        .collect();
    order.sort();
    assert_eq!(order, ["/checked", "/checked.sha256"]);

    let wrong = h.get("/c/wrongsum").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/c/wrongsum"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // No checksum file published: stored unverified.
    assert_eq!(h.get("/c/nosum").await.text(), "unsummed body");
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/c/nosum"))
            .await
            .unwrap()
            .is_some()
    );
    // Objects of other plans never ask for one.
    assert_eq!(h.get("/i/checked").await.text(), "checked body");
    assert_eq!(h.upstream.count("/checked.sha256"), 1);

    // Fetched through the cache: the checksum file is the entry its clients get, and its 404 is
    // remembered, so neither goes upstream again.
    let file = h.get("/i/checked.sha256").await;
    assert_eq!(file.text(), format!("{}  checked\n", hex(b"checked body")));
    assert_eq!(h.get("/i/nosum.sha256").await.status, 404);
    assert_eq!(h.upstream.count("/checked.sha256"), 1);
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_planned_from_another_document_verifies_the_body() {
    let h = Harness::new().await;
    for _ in 0..2 {
        assert_eq!(h.get("/o/checked").await.text(), "checked body");
    }
    // The document naming it and the checksum file, each asked once; a hit asks for neither.
    assert_eq!(h.upstream.count("/checked"), 1);
    assert_eq!(h.upstream.count("/pointer/i/checked.sha256"), 1);
    assert_eq!(h.upstream.count("/checked.sha256"), 1);
    // Both are the entries clients asking for them get.
    assert_eq!(
        h.get("/i/checked.sha256").await.text(),
        format!("{}  checked\n", hex(b"checked body"))
    );
    assert_eq!(h.upstream.count("/checked.sha256"), 1);

    let wrong = h.get("/o/wrongsum").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/o/wrongsum"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // The document it names is not found: stored unverified.
    assert_eq!(h.get("/o/nosum").await.text(), "unsummed body");
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/o/nosum"))
            .await
            .unwrap()
            .is_some()
    );
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_only_read_when_stored_is_waited_for_while_a_client_fetches_it() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    // The document's client has every byte; its commit is held, so it is still being fetched.
    // (Not `get`, which waits for the fetch to end.)
    let document = Reply::read(h.send("GET", "/h/storedwrong.sum", &[]).await).await;
    assert_eq!(document.status, 200);
    let wrong = Reply::read(h.send("GET", "/n/storedwrong", &[]).await).await;
    assert!(
        wrong.body.is_err(),
        "verified against the document in flight"
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    assert_eq!(h.upstream.count("/storedwrong.sum"), 1);
    gate.add_permits(16);
    h.stop().await;
}

/// A checksum document only read when stored, missed in the store while its fetch was
/// committing and found no longer in flight after, is looked up again: the object is still
/// verified against it.
#[tokio::test]
async fn a_checksum_document_committed_during_its_lookup_still_verifies_the_object() {
    let put = Arc::new(Semaphore::new(0));
    let gate = Arc::new(crate::evict::tests::Gate::new());
    let h = Harness::with(Setup {
        wrap: Some(Box::new({
            let put = Arc::clone(&put);
            let gate = Arc::clone(&gate);
            move |blob, metadata| {
                let blob: Arc<dyn BlobStore> = Arc::new(SlowPut {
                    inner: blob,
                    gate: put,
                });
                let metadata: Arc<dyn MetadataStore> = Arc::new(crate::evict::tests::Gated {
                    inner: metadata,
                    gate,
                });
                (blob, metadata)
            }
        })),
        ..Setup::default()
    })
    .await;
    // The document's client has every byte; its commit is held.
    let document = Reply::read(h.send("GET", "/h/storedwrong.sum", &[]).await).await;
    assert_eq!(document.status, 200);
    // The object's fetch looks the document up in the store, reads nothing, and stops there.
    let key = Harness::key("/h/storedwrong.sum");
    *gate.at_get_of.lock().unwrap() = Some(key.clone());
    let arrived = gate.arrived.notified();
    let wrong = tokio::spawn({
        let address = h.address;
        async move { Reply::read(send_to(address, "/n/storedwrong").await).await }
    });
    arrived.await;
    // Meanwhile the document commits and its fetch leaves.
    put.add_permits(16);
    while h.fetcher.fetching(&key) {
        tokio::task::yield_now().await;
    }
    gate.release.add_permits(1);
    let wrong = wrong.await.unwrap();
    assert!(
        wrong.body.is_err(),
        "verified against the document committed meanwhile"
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    assert_eq!(h.upstream.count("/storedwrong.sum"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_only_read_when_stored_never_goes_upstream() {
    let h = Harness::new().await;
    // Not cached: the object is stored unverified, and the document is never fetched for it.
    assert_eq!(h.get("/n/unstored").await.text(), "unstored body");
    assert_eq!(h.upstream.count("/unstored.sum"), 0);
    assert!(
        h.metadata
            .get_entry(Harness::key("/n/unstored"))
            .await
            .unwrap()
            .is_some()
    );

    // Cached (by a client's request for it): the object is verified against it.
    assert_eq!(h.get("/h/stored.sum").await.status, 200);
    assert_eq!(h.get("/n/stored").await.text(), "stored body");
    assert_eq!(h.upstream.count("/stored.sum"), 1);

    assert_eq!(h.get("/h/storedwrong.sum").await.status, 200);
    let wrong = h.get("/n/storedwrong").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/n/storedwrong"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // A digest the client names comes first: the document is not read.
    let named = h
        .send(
            "GET",
            "/n/storedwrong",
            &[("x-integrity", &hex(b"stored body"))],
        )
        .await;
    assert_eq!(Reply::read(named).await.text(), "stored body");
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    h.stop().await;
}

/// The access lines' fields, as JSON, waiting for `count` of them.
async fn access_fields(captured: &crate::tests::Captured, count: usize) -> Vec<serde_json::Value> {
    crate::tests::access::access_lines(captured, count)
        .await
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["fields"].clone())
        .collect()
}

/// When an entry was fetched, in milliseconds since the epoch, as access lines write it.
fn epoch_ms(at: SystemTime) -> u64 {
    u64::try_from(
        at.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[tokio::test]
async fn the_access_line_names_the_entry_and_when_it_and_the_one_it_replaced_were_fetched() {
    let (captured, _logging) = crate::tests::access::capture();
    let h = Harness::new().await;
    // A first fetch, then a hit; `m/` is fresh for no time, so its second request refetches.
    for path in ["/i/checked", "/i/checked", "/m/checked", "/m/checked"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    let fields = access_fields(&captured, 4).await;
    assert_eq!(fields.len(), 4, "{fields:#?}");
    let immutable = h
        .metadata
        .get_entry(Harness::key("/i/checked"))
        .await
        .unwrap()
        .unwrap();
    let results: Vec<&str> = fields
        .iter()
        .map(|f| f["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["miss", "hit", "miss", "miss"], "{fields:#?}");
    let keys: Vec<&str> = fields.iter().map(|f| f["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["i/checked", "i/checked", "m/checked", "m/checked"]);
    // A first fetch names no entry fetched before; a hit names the one it served.
    assert_eq!(fields[0].get("fetched_at_ms"), None, "{fields:#?}");
    assert_eq!(fields[0].get("stale_fetched_at_ms"), None, "{fields:#?}");
    assert_eq!(fields[1]["fetched_at_ms"], epoch_ms(immutable.fetched_at));
    assert_eq!(fields[2].get("stale_fetched_at_ms"), None, "{fields:#?}");
    // A refetch names when the entry it replaced was fetched.
    let first = fields[3]["stale_fetched_at_ms"]
        .as_u64()
        .expect("the stale entry's time");
    let replaced = h
        .metadata
        .get_entry(Harness::key("/m/checked"))
        .await
        .unwrap()
        .unwrap();
    assert!(first <= epoch_ms(replaced.fetched_at), "{fields:#?}");
    h.stop().await;
}

#[tokio::test]
async fn a_failed_upstream_body_reaches_every_waiter() {
    let h = Harness::new().await;
    let first = h.send("GET", "/i/broken", &[]).await;
    let second = h.send("GET", "/i/broken", &[]).await;
    for reply in [Reply::read(first).await, Reply::read(second).await] {
        assert_eq!(reply.status, 200);
        assert!(
            reply.body.is_err(),
            "an aborted stream, not a truncated success"
        );
        assert_eq!(
            reply.header("content-length"),
            "",
            "chunked, as upstream sent it"
        );
    }
    assert_eq!(h.upstream.count("/broken"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/broken"))
            .await
            .unwrap()
            .is_none()
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixty_four_clients_on_one_cold_key_make_one_upstream_request() {
    let h = Arc::new(Harness::new().await);
    let len = 1 << 20;
    let path = format!("/i/delayed/{len}");
    let mut clients = Vec::new();
    for _ in 0..64 {
        let h = Arc::clone(&h);
        let path = path.clone();
        clients.push(tokio::spawn(async move { h.get(&path).await }));
    }
    let expected = data(len);
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("content-length"), len.to_string());
        assert!(
            reply.body.as_ref().unwrap() == &expected,
            "identical bodies"
        );
    }
    assert_eq!(h.upstream.count(&format!("/delayed/{len}")), 1);
    assert_eq!(
        h.metric("cachedaddy_coalesced_total") + h.metric("cachedaddy_hits_total"),
        63
    );
    assert!(h.metric("cachedaddy_coalesced_total") > 0);
    Arc::into_inner(h).unwrap().stop().await;
}

/// Reads a response's body until at least `bytes` have arrived.
pub(crate) async fn read_some(body: &mut Incoming, bytes: usize) -> usize {
    let mut read = 0;
    while read < bytes {
        let frame = body.frame().await.unwrap().unwrap();
        read += frame.into_data().map_or(0, |d| d.len());
    }
    read
}

#[tokio::test]
async fn one_client_leaving_mid_stream_leaves_the_others_their_body() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}");
    let leaver = h.send("GET", &path, &[]).await;
    let stayer = h.send("GET", &path, &[]).await;
    let mut leaving = leaver.into_body();
    assert!(read_some(&mut leaving, 1).await > 0);
    drop(leaving);
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.upstream.gate.add_permits(1);
    let reply = Reply::read(stayer).await;
    assert_eq!(reply.body.unwrap(), data(len));
    // Committed: the next request is a hit.
    assert_eq!(h.get(&path).await.body.unwrap(), data(len));
    assert_eq!(h.upstream.count(&format!("/gated/{len}")), 1);
    h.stop().await;
}

#[tokio::test]
async fn the_fetch_completes_after_the_last_client_leaves() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/alone");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    h.upstream.gate.add_permits(1);
    let key = Harness::key(&path);
    let mut stored = None;
    for _ in 0..200 {
        stored = h.metadata.get_entry(key.clone()).await.unwrap();
        if stored.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(stored.expect("committed").size, len);
    assert_eq!(h.get(&path).await.body.unwrap(), data(len));
    assert_eq!(h.upstream.count(&format!("/gated/{len}/alone")), 1);
    h.stop().await;
}

fn varies_by_encoding(reply: &Reply) -> bool {
    reply
        .headers
        .get_all("vary")
        .iter()
        .any(|v| v.to_str().unwrap_or("").contains("accept-encoding"))
}

#[tokio::test]
async fn a_compressible_document_is_served_in_the_best_coding_each_client_accepts() {
    let plain = document(20_000);
    for upstream in ["identity", "gzip", "br", "zstd"] {
        let h = Harness::new().await;
        let path = format!("/g/coded/{upstream}/20000");
        // Cold, to a client that takes gzip alone: as upstream sent it, or decoded on the way.
        let cold = h
            .get_with(&path, &[("accept-encoding", "gzip, deflate")])
            .await;
        assert_eq!(cold.status, 200, "{upstream}: {cold:?}");
        let asked = &h.upstream.seen(&format!("/coded/{upstream}/20000"))[0].headers;
        assert_eq!(asked["accept-encoding"], "zstd, br, gzip");
        let cold_coding = if upstream == "gzip" { "gzip" } else { "" };
        assert_eq!(cold.header("content-encoding"), cold_coding, "{upstream}");
        let body = cold.body.clone().unwrap();
        assert!(
            decoded(coding_named(cold_coding), body).await == plain,
            "{upstream}: the cold body"
        );
        assert!(varies_by_encoding(&cold), "{upstream}: {cold:?}");
        assert_eq!(
            cold.header("accept-ranges"),
            "",
            "a coded document is served whole"
        );

        // Warm, with every coding derived: each client gets the best it accepts.
        let mut tags = std::collections::HashSet::new();
        for (accept, served) in [
            ("zstd", "zstd"),
            ("br", "br"),
            ("gzip", "gzip"),
            ("gzip, zstd", "zstd"),
            ("br;q=1, zstd;q=0.5", "br"),
            ("identity", ""),
            ("", ""),
        ] {
            let mut fields = vec![];
            if !accept.is_empty() {
                fields.push(("accept-encoding", accept));
            }
            let reply = h.get_with(&path, &fields).await;
            assert_eq!(reply.status, 200, "{upstream}, {accept:?}: {reply:?}");
            assert_eq!(
                reply.header("content-encoding"),
                served,
                "{upstream}, {accept:?}"
            );
            assert!(varies_by_encoding(&reply), "{upstream}, {accept:?}");
            let body = reply.body.clone().unwrap();
            if served.is_empty() {
                // Decoded as it streams, with no length, or the stored plain bytes.
                let length = if upstream == "identity" {
                    plain.len().to_string()
                } else {
                    String::new()
                };
                assert_eq!(reply.header("content-length"), length, "{upstream}");
            } else {
                assert_eq!(reply.header("content-length"), body.len().to_string());
                assert!(body.len() * 3 < plain.len(), "{upstream}, {served}: coded");
            }
            assert!(
                decoded(coding_named(served), body).await == plain,
                "{upstream}, {accept:?}: the document"
            );
            let etag = reply.header("etag").to_owned();
            tags.insert((served, etag.clone()));
            fields.push(("if-none-match", &etag));
            let again = h.get_with(&path, &fields).await;
            assert_eq!(again.status, 304, "{upstream}, {accept:?}: its own tag");
        }
        let served: std::collections::HashSet<&str> = tags.iter().map(|(s, _)| *s).collect();
        let distinct: std::collections::HashSet<&String> = tags.iter().map(|(_, t)| t).collect();
        assert_eq!(
            served.len(),
            distinct.len(),
            "{upstream}: one tag per coding: {tags:?}"
        );
        // A range of a coded document is not served: the whole one is.
        let ranged = h
            .get_with(
                &path,
                &[("accept-encoding", "gzip"), ("range", "bytes=0-9")],
            )
            .await;
        assert_eq!(ranged.status, 200, "{upstream}");
        let head = Reply::read(h.send("HEAD", &path, &[("accept-encoding", "zstd")]).await).await;
        assert_eq!(head.header("content-encoding"), "zstd", "{upstream}: HEAD");
        assert_eq!(
            h.upstream.count(&format!("/coded/{upstream}/20000")),
            1,
            "{upstream}: fetched once"
        );
        let derived = if upstream == "identity" { 3 } else { 2 };
        assert_eq!(h.metric("cachedaddy_variants_total"), derived, "{upstream}");
        h.stop().await;
    }
}

#[tokio::test]
async fn a_rewritten_compressible_document_is_decoded_rewritten_and_coded_again() {
    let h = Harness::new().await;
    let path = "/e/coded/br/20000";
    let expected = String::from_utf8(document(20_000))
        .unwrap()
        .replace("{{BASE}}", "http://cache.test")
        .into_bytes();
    for (accept, served) in [("gzip", "gzip"), ("zstd", "zstd"), ("", ""), ("br", "br")] {
        let mut fields = vec![];
        if !accept.is_empty() {
            fields.push(("accept-encoding", accept));
        }
        let reply = h.get_with(path, &fields).await;
        assert_eq!(reply.status, 200, "{accept:?}: {reply:?}");
        assert_eq!(reply.header("content-encoding"), served, "{accept:?}");
        assert!(
            decoded(coding_named(served), reply.body.clone().unwrap()).await == expected,
            "{accept:?}: rewritten"
        );
    }
    assert_eq!(h.upstream.count("/coded/br/20000"), 1);
    assert_eq!(
        h.metric("cachedaddy_variants_total"),
        3,
        "stored plain, each coding derived"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_small_document_has_no_variants_and_an_artefact_is_never_coded() {
    let h = Harness::new().await;
    // Below the threshold: stored and served as upstream sent it.
    let small = usize::try_from(MIN_DERIVE).unwrap() / 2;
    let path = format!("/g/coded/identity/{small}");
    h.get(&path).await;
    let reply = h.get_with(&path, &[("accept-encoding", "gzip")]).await;
    assert_eq!(reply.header("content-encoding"), "");
    assert_eq!(h.metric("cachedaddy_variants_total"), 0);

    // An object no protocol marked compressible: asked as identity, and an upstream's
    // `Content-Encoding` regardless (a static server's for a `.tar.gz`) is not passed on, so no
    // client unpacks the file it asked for.
    let gz = h
        .get_with("/i/coded/gzip/20000", &[("accept-encoding", "gzip")])
        .await;
    assert_eq!(
        h.upstream.seen("/coded/gzip/20000")[0].headers["accept-encoding"],
        "identity"
    );
    assert_eq!(gz.header("content-encoding"), "", "{gz:?}");
    assert_eq!(gz.header("accept-ranges"), "bytes");
    let stored = h.get("/i/coded/gzip/20000").await;
    assert_eq!(stored.header("content-encoding"), "");
    assert!(
        stored.body.unwrap() == encoded(Some(Coding::Gzip), document(20_000)).await,
        "the bytes as upstream sent them"
    );
    assert_eq!(h.metric("cachedaddy_variants_total"), 0);
    h.stop().await;
}

/// The bytes from upstream and to clients for a large packument, before (fetched and served as
/// identity, as an object no protocol marks compressible) and after.
#[tokio::test]
async fn a_large_packument_travels_coded_both_ways() {
    const LEN: usize = 4 << 20;
    let h = Harness::new().await;
    let measure = |before: (u64, u64)| {
        (
            h.metric("cachedaddy_upstream_bytes_bytes_total") - before.0,
            h.metric("cachedaddy_bytes_served_bytes_total") - before.1,
        )
    };
    let start = (0, 0);
    let npm = [("accept-encoding", "gzip,deflate")];
    // Before: npm asks as it does; the cache takes and serves identity.
    h.get_with(&format!("/i/packument/{LEN}"), &npm).await;
    let (up_before, cold_before) = measure(start);
    let mark = measure((0, 0));
    h.get_with(&format!("/i/packument/{LEN}"), &npm).await;
    let (_, warm_before) = measure(mark);
    // After.
    let mark = measure((0, 0));
    h.get_with(&format!("/g/packument/{LEN}"), &npm).await;
    let (up_after, cold_after) = measure(mark);
    let mark = measure((0, 0));
    h.get_with(&format!("/g/packument/{LEN}"), &npm).await;
    let (_, warm_after) = measure(mark);
    let mark = measure((0, 0));
    h.get_with(
        &format!("/g/packument/{LEN}"),
        &[("accept-encoding", "gzip, zstd")],
    )
    .await;
    let (_, warm_zstd) = measure(mark);
    println!(
        "a {LEN}-byte packument: from upstream {up_before} -> {up_after} bytes; to npm cold \
         {cold_before} -> {cold_after}, warm {warm_before} -> {warm_after}; to pnpm or uv (zstd) \
         warm {warm_zstd}"
    );
    assert!(up_before >= LEN as u64 && cold_before >= LEN as u64);
    assert!(up_after * 3 < up_before, "{up_after} of {up_before}");
    assert!(cold_after * 3 < cold_before && warm_after * 3 < warm_before);
    assert!(warm_zstd <= warm_after, "{warm_zstd} > {warm_after}");
    h.stop().await;
}

#[tokio::test]
async fn cache_control_is_the_caches_own_freshness() {
    let h = Harness::new().await;
    let max_age = |reply: &Reply| -> u64 {
        let value = reply.header("cache-control");
        let rest = value
            .strip_prefix("public, no-transform, max-age=")
            .unwrap_or_else(|| panic!("{value:?}"));
        rest.parse().unwrap()
    };
    // Mutable for an hour: the upstream's `max-age=300` and `must-revalidate` give way to what
    // is left of the cache's TTL, on the miss and on the hit; `public` and `no-transform` stay.
    let miss = h.get("/h/cc").await;
    assert!((3590..=3600).contains(&max_age(&miss)), "{miss:?}");
    let hit = h.get("/h/cc").await;
    assert!((3590..=3600).contains(&max_age(&hit)), "{hit:?}");
    // Immutable: a year, and `immutable`.
    for path in ["/i/cc", "/i/cc"] {
        let reply = h.get(path).await;
        assert_eq!(
            reply.header("cache-control"),
            "public, no-transform, max-age=31536000, immutable",
            "{reply:?}"
        );
    }
    assert_eq!(
        h.get("/i/hello").await.header("cache-control"),
        "max-age=31536000, immutable",
        "without the upstream's"
    );
    // Past its TTL, an entry is fresh for no time at all, served stale too.
    h.get("/m/cc").await;
    let again = h.get("/m/cc").await;
    assert_eq!(max_age(&again), 0, "{again:?}");
    // A pass-through answer is the upstream's own.
    let passed = h.get("/p/cc").await;
    assert_eq!(passed.header("cache-control"), "public, max-age=300");
    h.stop().await;
}

#[tokio::test]
async fn if_modified_since_is_answered_with_304() {
    const MODIFIED: &str = "Sat, 01 Jan 2022 00:00:00 GMT";
    let h = Harness::new().await;
    // A stored entry, and a rewritten document, which keeps its upstream's time.
    for (fetched, path) in [(1, "/i/dated"), (2, "/r/dated")] {
        let cold = h.get(path).await;
        assert_eq!(cold.status, 200, "{path}: {cold:?}");
        let stored = h.get(path).await;
        assert_eq!(stored.header("last-modified"), MODIFIED, "{path}");
        for (since, status) in [
            (MODIFIED, 304),
            ("Sun, 01 Jan 2023 00:00:00 GMT", 304),
            // The two obsolete forms a recipient must read (RFC 9110 5.6.7).
            ("Saturday, 01-Jan-22 00:00:00 GMT", 304),
            ("Sat Jan  1 00:00:00 2022", 304),
            ("Fri, 31 Dec 2021 23:59:59 GMT", 200),
            // Ignored: a date in the future, and one that is not a date.
            ("Fri, 01 Jan 2100 00:00:00 GMT", 200),
            ("yesterday", 200),
        ] {
            let reply = h.get_with(path, &[("if-modified-since", since)]).await;
            assert_eq!(reply.status, status, "{path}, since {since:?}: {reply:?}");
            if status == 304 {
                assert_eq!(reply.body.as_deref(), Ok(&[][..]), "{path}");
                assert_eq!(reply.header("last-modified"), MODIFIED, "{path}");
            }
            let head =
                Reply::read(h.send("HEAD", path, &[("if-modified-since", since)]).await).await;
            assert_eq!(head.status, status, "HEAD {path}, since {since:?}");
        }
        // `If-None-Match` takes precedence, either way.
        let other = h
            .get_with(
                path,
                &[
                    ("if-none-match", "\"other\""),
                    ("if-modified-since", MODIFIED),
                ],
            )
            .await;
        assert_eq!(other.status, 200, "{path}: a tag that does not match");
        let etag = stored.header("etag").to_owned();
        let same = h
            .get_with(
                path,
                &[
                    ("if-none-match", &etag),
                    ("if-modified-since", "Fri, 31 Dec 2021 23:59:59 GMT"),
                ],
            )
            .await;
        assert_eq!(same.status, 304, "{path}: a tag that matches");
        assert_eq!(
            h.upstream.count("/dated"),
            fetched,
            "{path}: answered from the cache"
        );
    }
    h.stop().await;
}

#[tokio::test]
async fn ranges_and_head_from_storage() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/hello").await.status, 200);
    let part = h.get_with("/i/hello", &[("range", "bytes=0-4")]).await;
    assert_eq!(part.status, 206);
    assert_eq!(part.text(), "hello");
    assert_eq!(part.header("content-range"), "bytes 0-4/11");
    assert_eq!(part.header("content-length"), "5");
    let suffix = h.get_with("/i/hello", &[("range", "bytes=-5")]).await;
    assert_eq!(suffix.text(), "world");
    let open = h.get_with("/i/hello", &[("range", "bytes=6-")]).await;
    assert_eq!(open.text(), "world");
    let beyond = h.get_with("/i/hello", &[("range", "bytes=11-")]).await;
    assert_eq!(beyond.status, 416);
    assert_eq!(beyond.header("content-range"), "bytes */11");
    let several = h.get_with("/i/hello", &[("range", "bytes=0-1,3-4")]).await;
    assert_eq!(several.status, 200, "several ranges get the whole object");
    let stale_range = h
        .get_with(
            "/i/hello",
            &[("range", "bytes=0-4"), ("if-range", "\"other\"")],
        )
        .await;
    assert_eq!(stale_range.status, 200, "If-Range that does not match");

    let head = Reply::read(h.send("HEAD", "/i/hello", &[]).await).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), "11");
    assert_eq!(head.header("etag"), "\"v1\"");
    assert_eq!(head.body.unwrap(), b"");

    // HEAD on a miss starts the fetch and answers from its head.
    let cold = Reply::read(h.send("HEAD", "/i/data/5000", &[]).await).await;
    assert_eq!(cold.status, 200);
    assert_eq!(cold.header("content-length"), "5000");
    assert_eq!(cold.body.unwrap(), b"");
    h.stop().await;
}

#[tokio::test]
async fn a_range_of_an_entry_still_arriving_follows_the_spool() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/ranged");
    let whole = h.send("GET", &path, &[]).await;
    let early = h.send("GET", &path, &[("range", "bytes=10-19")]).await;
    let tail = h.send("GET", &path, &[("range", "bytes=-10")]).await;
    // The range streams from the spool while the body arrives; its last byte waits for the
    // body to be verified.
    assert_eq!(early.status(), 206);
    assert_eq!(
        early.headers()["content-range"],
        format!("bytes 10-19/{len}")
    );
    let mut early = early.into_body();
    let first = early.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(
        first,
        data(len)[10..19],
        "all but the last byte, before completion"
    );
    h.upstream.gate.add_permits(1);
    let rest = early.collect().await.unwrap().to_bytes();
    assert_eq!(rest, data(len)[19..20]);
    let tail = Reply::read(tail).await;
    assert_eq!(tail.status, 206);
    assert_eq!(
        tail.header("content-range"),
        format!("bytes {}-{}/{len}", len - 10, len - 1)
    );
    assert_eq!(tail.body.unwrap(), data(len)[(1 << 20) - 10..]);
    assert_eq!(Reply::read(whole).await.body.unwrap(), data(len));

    // Without a length, a range waits for the whole body.
    let chunked = h
        .get_with("/i/chunked/300000", &[("range", "bytes=-3")])
        .await;
    assert_eq!(chunked.status, 206);
    assert_eq!(
        chunked.header("content-range"),
        "bytes 299997-299999/300000"
    );
    assert_eq!(chunked.body.unwrap(), data(300_000)[299_997..]);
    h.stop().await;
}

#[tokio::test]
async fn a_cold_body_advertises_ranges_with_or_without_a_length() {
    let h = Harness::new().await;
    // Ranges of either are served, from the spool or once the body is whole (above).
    for path in ["/i/data/300000", "/i/chunked/300000"] {
        let reply = h.get(path).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("accept-ranges"), "bytes", "{path}");
        assert_eq!(reply.body.unwrap(), data(300_000));
    }
    h.stop().await;
}

#[tokio::test]
async fn synthesised_pass_through_and_rewritten_documents() {
    let h = Harness::new().await;
    let made = h.get("/s/config").await;
    assert_eq!(made.text(), "made for http://cache.test");
    assert_eq!(made.header("content-length"), "26");

    assert_eq!(h.get("/p/echo").await.text(), "echoed");
    assert_eq!(h.get("/p/echo").await.text(), "echoed");
    assert_eq!(h.upstream.count("/echo"), 2, "pass-through stores nothing");
    assert_eq!(
        h.get("/p/missing").await.status,
        404,
        "statuses pass through"
    );

    let doc = h.get("/r/doc").await;
    assert_eq!(doc.text(), "see http://cache.test/file");
    assert_eq!(doc.header("content-type"), "text/plain");
    assert_eq!(h.get("/r/doc").await.text(), "see http://cache.test/file");
    assert_eq!(h.upstream.count("/doc"), 1);

    // A 204 is a document with no body when the protocol rewrites it: stored and served as the
    // rewrite returns it, a 200; any other plan still finds it unexpected.
    for _ in 0..2 {
        let empty = h.get("/r/nocontent").await;
        assert_eq!(empty.status, 200);
        assert_eq!(empty.text(), "");
        assert_eq!(empty.header("x-sum-sha1"), "elsewhere");
    }
    assert_eq!(h.upstream.count("/nocontent"), 1);
    assert_eq!(h.get("/i/nocontent").await.status, 502);
    h.stop().await;
}

#[tokio::test]
async fn spellings_of_one_host_share_one_rewritten_entry() {
    let h = Harness::new().await;
    // The five spellings of one Host the Envoy run sent: one fetch, one entry.
    for host in [
        "cache.test",
        "CACHE.TEST",
        "cache.test:80",
        "cache.test.",
        "Cache.Test.:80",
    ] {
        let doc = h.get_with("/r/doc", &[("host", host)]).await;
        assert_eq!(doc.text(), "see http://cache.test/file", "{host}");
    }
    assert_eq!(h.upstream.count("/doc"), 1);
    let entries = || async {
        let mut entries = h
            .metadata
            .entries_by_last_used(CacheName::new("test").unwrap());
        let mut count = 0;
        while let Some(entry) = next(&mut entries).await {
            entry.unwrap();
            count += 1;
        }
        count
    };
    assert_eq!(entries().await, 1);
    // Another port is another endpoint, with its own entry.
    let doc = h.get_with("/r/doc", &[("host", "cache.test:8080")]).await;
    assert_eq!(doc.text(), "see http://cache.test:8080/file");
    assert_eq!(h.upstream.count("/doc"), 2);
    assert_eq!(entries().await, 2);
    h.stop().await;
}

#[tokio::test]
async fn a_cached_post_sends_its_body_upstream_on_a_miss_and_a_revalidation() {
    let h = Harness::new().await;
    // Immutable: fetched once with the body, then a hit.
    let first = h.post("/i/echo-body", "want abc").await;
    assert_eq!(first.status, 200);
    assert_eq!(first.text(), "POST got want abc");
    assert_eq!(
        h.post("/i/echo-body", "want abc").await.text(),
        "POST got want abc"
    );
    assert_eq!(
        h.upstream.count("/echo-body"),
        1,
        "the second POST is a hit"
    );
    // Mutable with no freshness: every request revalidates, each sending its body again.
    assert_eq!(
        h.post("/m/echo-body", "want def").await.text(),
        "POST got want def"
    );
    assert_eq!(
        h.post("/m/echo-body", "want def").await.text(),
        "POST got want def"
    );
    assert_eq!(h.upstream.count("/echo-body"), 3);
    // A GET never sends a body.
    assert_eq!(h.get("/h/echo-body").await.text(), "GET got ");
    h.stop().await;
}

#[tokio::test]
async fn a_redirected_post_keeps_its_method_where_the_protocol_says() {
    let h = Harness::new().await;
    for (status, kept, historical) in [
        (301, "POST got want abc", "GET got "),
        (302, "POST got want abc", "GET got "),
        (303, "GET got ", "GET got "),
        (307, "POST got want abc", "POST got want abc"),
        (308, "POST got want abc", "POST got want abc"),
    ] {
        // `y`: the protocol's client keeps a POST through a 301 or 302 (git's libcurl).
        let reply = h.post(&format!("/y/moved/{status}"), "want abc").await;
        assert_eq!(reply.text(), kept, "{status}, kept");
        // By default, the historical rule: a 301 or 302 of a POST continues as a GET.
        let reply = h.post(&format!("/i/moved/{status}"), "want abc").await;
        assert_eq!(reply.text(), historical, "{status}, by default");
    }
    h.stop().await;
}

#[tokio::test]
async fn touches_are_flushed_on_the_interval_and_at_shutdown() {
    let setup = Setup {
        touch_interval: Duration::from_millis(50),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    h.get("/i/hello").await;
    let key = Harness::key("/i/hello");
    let fetched = h.metadata.get_entry(key.clone()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = SystemTime::now();
    h.get("/i/hello").await;
    let mut last_used = fetched.last_used;
    for _ in 0..100 {
        last_used = h
            .metadata
            .get_entry(key.clone())
            .await
            .unwrap()
            .unwrap()
            .last_used;
        if last_used >= used {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(last_used >= used, "flushed on the interval");
    h.stop().await;

    let h = Harness::new().await;
    h.get("/i/hello").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = SystemTime::now();
    h.get("/i/hello").await;
    assert!(
        h.metadata
            .get_entry(key.clone())
            .await
            .unwrap()
            .unwrap()
            .last_used
            < used
    );
    let metadata = Arc::clone(&h.metadata);
    h.stop().await;
    assert!(
        metadata.get_entry(key).await.unwrap().unwrap().last_used >= used,
        "flushed at shutdown"
    );
}

#[tokio::test]
async fn the_memory_cap_evicts_the_index_not_the_cache() {
    // Room for the redb cache, one fetch's buffers and about a dozen index entries.
    let setup = Setup {
        memory: META_CACHE + FETCH_BUFFER + 4096,
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    for n in 0..40 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
    }
    let (entries, bytes, evicted) = h.fetcher.index_stats();
    assert!(bytes <= 4096, "{bytes} index bytes");
    assert!(entries < 40, "{entries} entries");
    assert!(evicted > 0);
    // Evicted entries fall through to the metadata store: still hits.
    for n in 0..40 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
        assert_eq!(h.upstream.count(&format!("/n/{n}")), 1);
    }
    h.stop().await;
}

/// A large body, streamed through the fetcher, the spool and the blob store, keeps resident
/// memory bounded. Measured in a child process, alone.
#[tokio::test]
async fn a_large_streamed_body_keeps_memory_bounded() {
    cachedaddy_conformance::support::run_in_own_process(concat!(
        module_path!(),
        "::large_body_child"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run by a_large_streamed_body_keeps_memory_bounded in its own process"]
async fn large_body_child() {
    const LEN: u64 = 256 << 20;
    const BOUND: u64 = 32 << 20;
    let h = Harness::new().await;
    let (_, before) = cachedaddy_conformance::support::resident_memory().unwrap_or((0, 0));
    for round in ["miss", "hit"] {
        let response = h.send("GET", &format!("/i/data/{LEN}"), &[]).await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let mut hasher = Sha256::new();
        let mut read = 0u64;
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.unwrap().into_data() {
                read += data.len() as u64;
                hasher.update(&data);
            }
        }
        assert_eq!(read, LEN, "{round}");
        assert_eq!(
            Digest::from_bytes(hasher.finalize().into()),
            data_digest(LEN),
            "{round}"
        );
    }
    let (peak, _) = cachedaddy_conformance::support::resident_memory().unwrap_or((0, 0));
    let grown = peak.saturating_sub(before);
    println!("a {LEN}-byte body, missed and hit, grew peak resident memory by {grown} bytes");
    assert!(grown < BOUND, "peak resident memory grew by {grown} bytes");
    assert_eq!(h.upstream.count(&format!("/data/{LEN}")), 1);
    h.stop().await;
}

#[tokio::test]
async fn an_unreachable_upstream_with_nothing_cached_is_warned_of_once_a_minute() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let h = Harness::new().await;
    for n in 0..3 {
        assert_eq!(h.get(&format!("/z/{n}")).await.status, 502);
    }
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("nothing is cached to serve instead"))
        .collect();
    assert_eq!(warnings.len(), 1, "one per host a minute: {warnings:#?}");
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"test\"",
        "\"host\":\"127.0.0.1\"",
        "\"status\":502",
        "Connection refused",
    ] {
        assert!(
            warnings[0].contains(field),
            "{field} missing from {}",
            warnings[0]
        );
    }
    h.stop().await;
}

#[tokio::test]
async fn a_redirect_refused_for_its_host_is_counted_and_warned_of_once_a_minute() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let h = Harness::new().await;
    for _ in 0..3 {
        assert_eq!(h.get("/i/away").await.status, 502);
    }
    assert_eq!(h.metric("cachedaddy_upstream_redirects_refused_total"), 3);
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("a redirect to a host this cache may not reach was refused"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "one per cache and host a minute: {warnings:#?}"
    );
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"test\"",
        "\"host\":\"elsewhere.invalid\"",
        "fetch.redirect_hosts",
    ] {
        assert!(
            warnings[0].contains(field),
            "{field} missing from {}",
            warnings[0]
        );
    }
    // A redirect the cache follows is neither.
    assert_eq!(h.get("/i/away-allowed").await.status, 200);
    assert_eq!(h.metric("cachedaddy_upstream_redirects_refused_total"), 3);
    h.stop().await;
}

#[tokio::test]
async fn the_access_line_names_the_cache_result_and_the_upstream_time() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    // As in the router's access-line test: a second dispatcher keeps callsite interest from
    // being decided by a parallel test with no subscriber.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let h = Harness::new().await;
    h.get("/i/hello").await;
    h.get("/i/hello").await;
    h.get("/i/missing").await;
    h.get("/i/missing").await;
    let mut lines = Vec::new();
    for _ in 0..50 {
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        lines = text
            .lines()
            .filter(|l| l.contains("\"target\":\"cachedaddy::access\""))
            .map(str::to_owned)
            .collect();
        if lines.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lines.len(), 4, "{lines:#?}");
    let results: Vec<bool> = [
        "\"result\":\"miss\"",
        "\"result\":\"hit\"",
        "\"result\":\"miss\"",
        "\"result\":\"negative\"",
    ]
    .iter()
    .zip(&lines)
    .map(|(want, line)| line.contains(want))
    .collect();
    assert_eq!(results, [true; 4], "{lines:#?}");
    assert!(lines[0].contains("\"upstream_ms\":"), "{}", lines[0]);
    assert!(
        !lines[1].contains("upstream_ms"),
        "a hit asks nobody: {}",
        lines[1]
    );
    h.stop().await;
}

/// A blob store whose puts stop after their first chunk until `gate` gives a permit: a commit
/// in progress.
#[derive(Debug)]
struct SlowPut {
    inner: Arc<dyn BlobStore>,
    gate: Arc<Semaphore>,
}

impl BlobStore for SlowPut {
    fn put(
        &self,
        digest: Digest,
        size: u64,
        body: cachedaddy_api::ByteStream,
    ) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        let gate = Arc::clone(&self.gate);
        let body = unfold((body, gate, 0u32), |(mut body, gate, n)| async move {
            if n == 1 {
                gate.acquire().await.unwrap().forget();
            }
            let chunk = super::stream::next(&mut body).await?;
            Some((chunk, (body, gate, n + 1)))
        });
        self.inner.put(digest, size, body)
    }
    fn get(
        &self,
        digest: Digest,
        range: cachedaddy_api::ByteRange,
    ) -> cachedaddy_api::BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> cachedaddy_api::BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
}

/// A filesystem store that says it keeps `memory` bytes of upload buffers.
#[derive(Debug)]
struct Buffered {
    inner: Arc<dyn BlobStore>,
    memory: u64,
}

impl BlobStore for Buffered {
    fn put(
        &self,
        digest: Digest,
        size: u64,
        body: cachedaddy_api::ByteStream,
    ) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.put(digest, size, body)
    }
    fn get(
        &self,
        digest: Digest,
        range: cachedaddy_api::ByteRange,
    ) -> cachedaddy_api::BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> cachedaddy_api::BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
    fn memory(&self) -> u64 {
        self.memory
    }
}

#[tokio::test]
async fn the_blob_stores_own_memory_is_set_aside_from_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let blob: Arc<dyn BlobStore> = Arc::new(Buffered {
        inner: Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap()),
        memory: 64 << 20,
    });
    let metadata: Arc<dyn MetadataStore> = Arc::new(
        RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(META_CACHE))
            .await
            .unwrap(),
    );
    let metrics = Metrics::new().unwrap();
    let fetcher = |memory: u64| {
        Fetcher::new(
            Arc::clone(&blob),
            Arc::clone(&metadata),
            Arc::new(InProcessCoordinator::new()),
            &metrics,
            Options {
                spool: dir.path().join("spool"),
                memory,
                set_aside: 0,
                touch_interval: Duration::from_secs(60),
                upstream_roots: None,
            },
        )
    };
    let error = fetcher(META_CACHE + (64 << 20)).unwrap_err();
    assert!(error.contains("upload buffers"), "{error}");
    fetcher(META_CACHE + (64 << 20) + 1).expect("one byte above is enough");
}

fn slow_puts(gate: &Arc<Semaphore>) -> Setup {
    let gate = Arc::clone(gate);
    Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(SlowPut { inner: blob, gate });
            (blob, metadata)
        })),
        ..Setup::default()
    }
}

/// Every file under `dir`, recursively, but lock files.
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else if path.extension().is_none_or(|e| e != "lock") {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn a_shutdown_finishes_a_fetch_whose_clients_have_left() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/left");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let upstream = Arc::clone(&h.upstream);
    let shutdown = tokio::spawn(h.shut_down(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !shutdown.is_finished(),
        "the drain waits for the fetch, though no client is left"
    );
    upstream.gate.add_permits(1);
    let (drained, dir) = shutdown.await.unwrap();
    assert_eq!(drained, Drained { cut: 0, stopped: 0 });
    let entry = reopen_metadata(dir.path())
        .await
        .get_entry(Harness::key(&path))
        .await
        .unwrap()
        .expect("committed before the process ended");
    assert_eq!(entry.size, len);
    let blob = FsBlobStore::open(dir.path().join("blobs")).await.unwrap();
    assert_eq!(blob.head(entry.digest).await.unwrap(), Some(len));
}

/// A request that misses a key a fetch is committing, then finds the fetch gone by the time
/// it would join it, takes the fetch's commit: it never fetches the key again.
#[tokio::test]
async fn a_request_that_missed_a_commit_in_progress_is_served_from_it() {
    let put = Arc::new(Semaphore::new(0));
    let gate = Arc::new(crate::evict::tests::Gate::new());
    let h = Harness::with(Setup {
        wrap: Some(Box::new({
            let put = Arc::clone(&put);
            let gate = Arc::clone(&gate);
            move |blob, metadata| {
                let blob: Arc<dyn BlobStore> = Arc::new(SlowPut {
                    inner: blob,
                    gate: put,
                });
                let metadata: Arc<dyn MetadataStore> = Arc::new(crate::evict::tests::Gated {
                    inner: metadata,
                    gate,
                });
                (blob, metadata)
            }
        })),
        ..Setup::default()
    })
    .await;
    let len: u64 = 1 << 20;
    let path = format!("/i/data/{len}");
    // The first client has every byte; the fetch's commit is still running.
    let first = Reply::read(h.send("GET", &path, &[]).await).await;
    assert_eq!(first.body.unwrap(), data(len));
    // The second misses the store, and stops there.
    gate.at_get.store(true, Ordering::SeqCst);
    let arrived = gate.arrived.notified();
    let second = tokio::spawn({
        let address = h.address;
        let path = path.clone();
        async move { Reply::read(send_to(address, &path).await).await }
    });
    arrived.await;
    // Meanwhile the fetch commits and leaves.
    put.add_permits(1);
    h.fetcher.idle().await;
    gate.release.add_permits(1);
    let second = second.await.unwrap();
    assert_eq!(second.status, 200);
    assert_eq!(second.body.unwrap(), data(len));
    assert_eq!(
        h.upstream.count(&format!("/data/{len}")),
        1,
        "the key is fetched once"
    );
    h.stop().await;
}

/// A GET of `path` on the cache at `address`, its body unread.
async fn send_to(address: SocketAddr, path: &str) -> http::Response<Incoming> {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::builder()
        .uri(path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    sender.send_request(request).await.unwrap()
}

#[tokio::test]
async fn a_shutdown_finishes_a_commit_after_the_last_byte_went_out() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/data/{len}");
    // The client has every byte; the blob put is still running.
    let reply = Reply::read(h.send("GET", &path, &[]).await).await;
    assert_eq!(reply.body.unwrap(), data(len));
    let shutdown = tokio::spawn(h.shut_down(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!shutdown.is_finished(), "the drain waits for the commit");
    gate.add_permits(1);
    let (drained, dir) = shutdown.await.unwrap();
    assert_eq!(drained, Drained { cut: 0, stopped: 0 });
    let entry = reopen_metadata(dir.path())
        .await
        .get_entry(Harness::key(&path))
        .await
        .unwrap()
        .expect("committed before the process ended");
    assert_eq!(entry.digest, data_digest(len));
    let blob = FsBlobStore::open(dir.path().join("blobs")).await.unwrap();
    assert_eq!(blob.head(entry.digest).await.unwrap(), Some(len));
}

#[tokio::test]
async fn past_the_grace_period_fetches_stop_and_store_nothing() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    let len: u64 = 1 << 20;
    // One fetch waits on upstream with no client left; one is half way through its blob put.
    let waiting = format!("/i/gated/{len}/forever");
    let mut body = h.send("GET", &waiting, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let committing = format!("/i/data/{len}");
    let reply = Reply::read(h.send("GET", &committing, &[]).await).await;
    assert_eq!(reply.body.unwrap(), data(len));
    let started = tokio::time::Instant::now();
    let (drained, dir) = h.shut_down(Duration::from_millis(300)).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stopped at once"
    );
    assert_eq!(drained, Drained { cut: 0, stopped: 2 });
    // Nothing half done is left: no partial blob, no spool file, no entry.
    assert_eq!(
        files_under(&dir.path().join("blobs")),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        files_under(&dir.path().join("spool")),
        Vec::<PathBuf>::new()
    );
    let metadata = reopen_metadata(dir.path()).await;
    for path in [&waiting, &committing] {
        let entry = metadata.get_entry(Harness::key(path)).await.unwrap();
        assert!(entry.is_none(), "{path}");
    }
}

/// An in-process coordinator that records every fetch's lease it grants, renews and is asked to
/// release (not blobs' leases, which commits take too).
#[derive(Debug)]
struct Recording {
    inner: InProcessCoordinator,
    granted: Mutex<Vec<Lease>>,
    renewed: Mutex<Vec<Lease>>,
    released: Mutex<Vec<Lease>>,
}

impl Recording {
    fn new(lease: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: InProcessCoordinator::with_lease(lease),
            granted: Mutex::default(),
            renewed: Mutex::default(),
            released: Mutex::default(),
        })
    }

    fn list(list: &Mutex<Vec<Lease>>) -> Vec<Lease> {
        list.lock().unwrap().clone()
    }
}

impl Coordinator for Recording {
    fn acquire(&self, key: LeaseKey) -> cachedaddy_api::BoxFuture<'_, Result<Acquired>> {
        Box::pin(async move {
            let acquired = self.inner.acquire(key).await?;
            if let Acquired::Granted(lease) = &acquired
                && matches!(lease.key, LeaseKey::Fetch { .. })
            {
                self.granted.lock().unwrap().push(lease.clone());
            }
            Ok(acquired)
        })
    }

    fn renew(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<Option<Lease>>> {
        Box::pin(async move {
            let renewed = self.inner.renew(lease).await?;
            if let Some(lease) = &renewed
                && matches!(lease.key, LeaseKey::Fetch { .. })
            {
                self.renewed.lock().unwrap().push(lease.clone());
            }
            Ok(renewed)
        })
    }

    fn release(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        if matches!(lease.key, LeaseKey::Fetch { .. }) {
            self.released.lock().unwrap().push(lease.clone());
        }
        self.inner.release(lease)
    }

    fn reading(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<bool>> {
        self.inner.reading(digest)
    }
}

fn recording(coordinator: &Arc<Recording>) -> Setup {
    Setup {
        coordinator: Some(Arc::clone(coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    }
}

/// A fetch that outlives several renewals releases the latest one, not the lease it was granted:
/// a coordinator that names leases by their expiry (as the in-process one once did) would keep a
/// stale release's lease held until it lapsed.
#[tokio::test]
async fn a_fetch_releases_its_latest_renewal() {
    let coordinator = Recording::new(Duration::from_millis(600));
    let h = Harness::with(recording(&coordinator)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/renewed");
    let response = h.send("GET", &path, &[]).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    h.upstream.gate.add_permits(1);
    let reply = Reply::read(response).await;
    assert_eq!(reply.body.unwrap(), data(len));
    h.fetcher.idle().await;
    let renewed = Recording::list(&coordinator.renewed);
    assert!(renewed.len() >= 2, "renewed while fetching: {renewed:?}");
    assert_eq!(
        Recording::list(&coordinator.released),
        [renewed.last().unwrap().clone()],
        "the latest renewal is released, once"
    );
    h.stop().await;
}

/// A fetch stopped at the end of a shutdown's grace period still releases its lease, so another
/// replica does not wait for it to lapse.
#[tokio::test]
async fn a_fetch_stopped_past_the_grace_period_releases_its_lease() {
    let coordinator = Recording::new(Duration::from_secs(30));
    let h = Harness::with(recording(&coordinator)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/forever");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let (drained, _dir) = h.shut_down(Duration::from_millis(200)).await;
    assert_eq!(drained, Drained { cut: 0, stopped: 1 });
    assert_eq!(
        Recording::list(&coordinator.released),
        Recording::list(&coordinator.granted),
        "the stopped fetch's lease is released"
    );
    let key = LeaseKey::fetch(Harness::key(&path));
    assert!(matches!(
        coordinator.acquire(key).await.unwrap(),
        Acquired::Granted(_)
    ));
}

/// A coordinator in front of which another replica holds every fetch's key until `give_up` (with
/// its commit done or not, as the test arranges), as a shared PostgreSQL lease table would say.
#[derive(Debug)]
struct Elsewhere {
    inner: InProcessCoordinator,
    other: Mutex<bool>,
    asked: AtomicUsize,
}

impl Elsewhere {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InProcessCoordinator::new(),
            other: Mutex::new(true),
            asked: AtomicUsize::new(0),
        })
    }

    fn give_up(&self) {
        *self.other.lock().unwrap() = false;
    }
}

impl Coordinator for Elsewhere {
    fn acquire(&self, key: LeaseKey) -> cachedaddy_api::BoxFuture<'_, Result<Acquired>> {
        if !matches!(key, LeaseKey::Fetch { .. }) {
            return self.inner.acquire(key);
        }
        self.asked.fetch_add(1, Ordering::Relaxed);
        if *self.other.lock().unwrap() {
            return Box::pin(async {
                Ok(Acquired::Held {
                    owner: "replica-b.internal:9090".to_owned(),
                })
            });
        }
        self.inner.acquire(key)
    }

    fn renew(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<Option<Lease>>> {
        self.inner.renew(lease)
    }

    fn release(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.release(lease)
    }

    fn reading(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<bool>> {
        self.inner.reading(digest)
    }
}

/// While another replica holds a key's lease, clients of this one wait (rather than getting a
/// 503); once it has committed and released, they are served its entry from the shared stores,
/// and nothing is fetched here.
#[tokio::test]
async fn a_key_another_replica_is_fetching_is_served_from_its_commit() {
    let coordinator = Elsewhere::new();
    let h = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    })
    .await;
    let len: u64 = 200_000;
    let path = format!("/i/data/{len}");
    let other_replica = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let bytes = data(len);
        h.blob
            .put(
                data_digest(len),
                len,
                cachedaddy_conformance::support::body_of(&bytes, 64 << 10),
            )
            .await
            .unwrap();
        let now = SystemTime::now();
        let entry = cachedaddy_api::Entry {
            digest: data_digest(len),
            size: len,
            headers: Headers::new(),
            validators: cachedaddy_api::Validators::default(),
            fetched_at: now,
            last_used: now,
            group: None,
        };
        h.metadata
            .put_entry(Harness::key(&path), entry)
            .await
            .unwrap();
        coordinator.give_up();
    };
    let (replies, ()) = tokio::join!(
        async { tokio::join!(h.get(&path), h.get(&path), h.get(&path)) },
        other_replica
    );
    for reply in [replies.0, replies.1, replies.2] {
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body.unwrap(), data(len));
    }
    assert_eq!(h.upstream.count(&format!("/data/{len}")), 0, "fetched here");
    assert!(
        coordinator.asked.load(Ordering::Relaxed) > 2,
        "asked again while it waited"
    );
    h.stop().await;
}

/// If the other replica gives its lease up without committing (its fetch failed), the waiting
/// replica takes the lease and fetches itself, once.
#[tokio::test]
async fn a_key_another_replica_gave_up_on_is_fetched_here() {
    let coordinator = Elsewhere::new();
    let h = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    })
    .await;
    let len: u64 = 200_000;
    let path = format!("/i/data/{len}");
    let other_replica = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        coordinator.give_up();
    };
    let (replies, ()) = tokio::join!(
        async { tokio::join!(h.get(&path), h.get(&path)) },
        other_replica
    );
    for reply in [replies.0, replies.1] {
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body.unwrap(), data(len));
    }
    assert_eq!(h.upstream.count(&format!("/data/{len}")), 1);
    h.stop().await;
}
