//! The fake upstream's answer to each request, recorded in its `UpstreamState` first: the path
//! picks it (a body of a given length, documents, redirects, challenges, ranges, failures).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::body::Incoming;

use crate::body::Body;
use crate::fetch::coding::Coding;
use crate::fetch::stream::unfold;

use super::{
    EXPLAINED, Seen, UpstreamState, coded_answer, data_body, drift, encoded, gated_body, hex,
    min_age, parts, ratelimit, reply, text,
};

#[expect(clippy::too_many_lines, reason = "one arm per fake upstream path")]
pub(super) async fn upstream_answer(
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
        // An upstream that asks the cache to slow down (tests/ratelimit.rs).
        ["limited" | "rated" | "budgeted", ..] => ratelimit::answer(&state, &segments),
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
        // `/rejected/<status>`: a request upstream rejects with that status, explained as a
        // registry's problem details; `/rejected-bare/<status>` with nothing to say.
        ["rejected", status] => text(
            status.parse().unwrap(),
            &[("content-type", "application/problem+json")],
            &format!("{{\"detail\":\"rejected with {status}\"}}"),
        ),
        ["rejected-bare", status] => text(status.parse().unwrap(), &[], ""),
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
        // One repository's objects, each taking its own token: `tok-<name>`.
        ["repo", name, _] => {
            if headers
                .get("authorization")
                .is_some_and(|v| v.to_str().unwrap() == format!("Bearer tok-{name}"))
            {
                text(200, &[], &format!("{name} object"))
            } else {
                let challenge = format!(
                    "Bearer realm=\"http://127.0.0.1:{port}/token-repo\",service=\"test\",scope=\"repo:{name}:pull\""
                );
                reply(401, &[("www-authenticate", &challenge)], Body::empty())
            }
        }
        // A slow token endpoint, so that requests needing one token overlap on its fetch.
        [token] if token.starts_with("token-repo?scope=repo:") => {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let scope = token.trim_start_matches("token-repo?scope=repo:");
            let name = scope.trim_end_matches(":pull");
            text(200, &[], &format!("tok-{name} 300"))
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
        // `/gated` waiting at three quarters of the way too.
        ["gated-twice", len] => reply(
            200,
            &[("content-length", len)],
            gated_body(len.parse().unwrap(), Some(Arc::clone(&state)), &[2, 3]),
        ),
        // `/gated` with validators, for a conditional request that joins it mid-body.
        ["gated-tagged", len] => {
            let len: u64 = len.parse().unwrap();
            let length = len.to_string();
            reply(
                200,
                &[
                    ("content-length", &length),
                    ("etag", "\"g1\""),
                    ("last-modified", "Sat, 01 Jan 2022 00:00:00 GMT"),
                ],
                data_body(len, Some(Arc::clone(&state))),
            )
        }
        // `/gated` without a length: only the stream's end says whether the body is whole.
        ["gated-chunked", len] => {
            let len: u64 = len.parse().unwrap();
            reply(200, &[], data_body(len, Some(Arc::clone(&state))))
        }
        ["ranged", mode, len] => parts::ranged(&state, headers, mode, len.parse().unwrap()),
        ["drift", mode, len] => drift::drift(headers, mode, len.parse().unwrap()),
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
        // MD5s, as `md5:<hex>`: right for `checked`, wrong for the others.
        [name @ ("checked.md5" | "wrongsum.md5" | "md5only.sha256")] => {
            use md5::Digest as _;
            let body: &[u8] = if *name == "checked.md5" {
                b"checked body"
            } else {
                b"another body"
            };
            let mut named = String::from("md5:");
            for byte in md5::Md5::digest(body) {
                std::fmt::Write::write_fmt(&mut named, format_args!("{byte:02x}")).unwrap();
            }
            text(200, &[], &named)
        }
        ["md5only"] => text(200, &[], "md5 only body"),
        ["nosum"] => text(200, &[], "unsummed body"),
        ["stored" | "storedwrong"] => text(200, &[], "stored body"),
        ["stored.sum"] => text(200, &[], &hex(b"stored body")),
        ["unstored"] => text(200, &[], "unstored body"),
        // Documents naming the path of another object, for requests planned from them.
        ["pointer", rest @ ..] => text(200, &[], &format!("/{}", rest.join("/"))),
        // `/pointer`'s document padded with spaces to `len` bytes, after a pause: a large
        // document many requests wait on at once.
        ["padpointer", len, rest @ ..] => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let len: usize = len.parse().unwrap();
            let mut document = format!("/{}", rest.join("/"));
            document.extend(std::iter::repeat_n(' ', len.saturating_sub(document.len())));
            text(200, &[], &document)
        }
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
        // `/i/hello`, unchanged (304) when asked again, then `/i/missing`.
        ["turningpointer"] => match state.calls.fetch_add(1, Ordering::SeqCst) {
            0 => text(200, &[("etag", "\"t1\"")], "/i/hello"),
            1 if headers.get("if-none-match").is_some_and(|v| v == "\"t1\"") => {
                reply(304, &[("etag", "\"t1\"")], Body::empty())
            }
            _ => text(200, &[("etag", "\"t2\"")], "/i/missing"),
        },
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
