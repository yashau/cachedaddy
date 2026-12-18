//! Huge objects fetched in parts (R20), from a fake upstream that serves ranges: honoured,
//! ignored, of an object that changes mid-fetch, short, stalled, failing, and validated by date
//! alone.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{ByteSize, HumanDuration};
use http::HeaderMap;

use super::{Harness, Setup, UpstreamState, data, data_digest, reply};
use crate::body::Body;
use crate::fetch::stream::unfold;
use crate::settings::Fetch;

/// One mebibyte parts over four connections, for objects of two or more.
pub(crate) fn setup() -> Setup {
    let base = Setup::default();
    Setup {
        fetch: Fetch {
            parts: 4,
            part_size: ByteSize(1 << 20),
            parts_above: ByteSize(2 << 20),
            ..base.fetch
        },
        ..base
    }
}

/// Six parts, the last 123 bytes.
pub(crate) const SIZE: u64 = (5 << 20) + 123;

/// The end of part 0 (one mebibyte parts).
const CROSSING: usize = 1 << 20;

const ETAG: &str = "\"r1\"";
const DATE: &str = "Sun, 29 Nov 2026 10:00:00 GMT";

/// The bytes `first..=last` of `/data/<len>`'s body.
fn slice(len: u64, first: u64, last: u64) -> Bytes {
    let all = data(len);
    Bytes::copy_from_slice(&all[usize::try_from(first).unwrap()..=usize::try_from(last).unwrap()])
}

pub(crate) fn range(headers: &HeaderMap) -> Option<(u64, u64)> {
    let value = headers
        .get("range")?
        .to_str()
        .ok()?
        .strip_prefix("bytes=")?;
    let (first, last) = value.split_once('-')?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// `/ranged/<mode>/<len>`: `/data/<len>`'s body, with its length, `Accept-Ranges: bytes` and
/// the `ETag` `"r1"` (`lastmod`: a `Last-Modified` alone). A `Range` whose `If-Range` matches is
/// answered 206, except as the mode says:
/// - `ok`, `lastmod`: always;
/// - `ignore`: never; the whole object, 200;
/// - `change`: the object changed after the first answer: its `ETag` is `"r2"`, so `If-Range`
///   does not match and the whole new object is answered;
/// - `short`: the first part asked ends halfway (its length not declared), once;
/// - `stall`: the first three parts asked by range send their head, then nothing, ever;
/// - `fail`: every part is answered 503;
/// - `slowfirst`: the first answer (no `Range`) sends 64 KiB, then waits for the upstream's
///   gate before the rest, so the later parts land first and the prefix stays at 64 KiB.
/// - `crossing`: the first answer sends part 0 but its last 4 KiB, then 8 KiB in one write that
///   crosses into part 1, then waits for the gate before the rest: the bytes past part 0's end
///   reach the cache in the frame that completes part 0.
pub(crate) fn ranged(
    state: &Arc<UpstreamState>,
    headers: &HeaderMap,
    mode: &str,
    len: u64,
) -> http::Response<Body> {
    let length = len.to_string();
    let (validator, value) = match mode {
        "lastmod" => ("last-modified", DATE),
        _ => ("etag", ETAG),
    };
    let asked = range(headers);
    let matches = headers
        .get("if-range")
        .is_some_and(|v| v.to_str().ok() == Some(value));
    let whole = |etag: &str| {
        reply(
            200,
            &[
                ("content-length", &length),
                ("accept-ranges", "bytes"),
                (validator, etag),
            ],
            Body::full(data(len)),
        )
    };
    let Some((first, last)) = asked else {
        if mode == "slowfirst" || mode == "crossing" {
            // Where the first write ends, and the second one (`crossing`), then the gate.
            let (one, two) = if mode == "slowfirst" {
                (64 << 10, 64 << 10)
            } else {
                (CROSSING - (4 << 10), CROSSING + (4 << 10))
            };
            let all = Bytes::from(data(len));
            let state = Arc::clone(state);
            let body = Body::stream(unfold(0u8, move |step| {
                let (all, state) = (all.clone(), Arc::clone(&state));
                async move {
                    match step {
                        0 => Some((Ok(all.slice(..one)), 1)),
                        1 if two > one => Some((Ok(all.slice(one..two)), 2)),
                        1 | 2 => {
                            state.gate.acquire().await.unwrap().forget();
                            Some((Ok(all.slice(two..)), 3))
                        }
                        _ => None,
                    }
                }
            }));
            return reply(
                200,
                &[
                    ("content-length", &length),
                    ("accept-ranges", "bytes"),
                    (validator, value),
                ],
                body,
            );
        }
        return whole(value);
    };
    match mode {
        "ignore" => return whole(value),
        "change" => return whole("\"r2\""),
        "fail" => return reply(503, &[], Body::empty()),
        _ => {}
    }
    if !matches {
        return whole(value);
    }
    let content_range = format!("bytes {first}-{last}/{len}");
    let part = slice(len, first, last);
    if mode == "short" && state.calls.fetch_add(1, Ordering::SeqCst) == 0 {
        let half = part.slice(..part.len() / 2);
        return reply(
            206,
            &[("content-range", &content_range), (validator, value)],
            Body::stream(unfold(Some(half), |half| async move {
                half.map(|half| (Ok(half), None))
            })),
        );
    }
    let part_length = part.len().to_string();
    if mode == "stall" && state.calls.fetch_add(1, Ordering::SeqCst) < 3 {
        // Its head, then a body that never sends.
        return reply(
            206,
            &[
                ("content-length", &part_length),
                ("content-range", &content_range),
                (validator, value),
            ],
            Body::stream(unfold((), |()| std::future::pending())),
        );
    }
    reply(
        206,
        &[
            ("content-length", &part_length),
            ("content-range", &content_range),
            (validator, value),
        ],
        Body::full(part),
    )
}

/// The ranges the upstream was asked for `path`.
pub(crate) fn asked(h: &Harness, path: &str) -> Vec<(u64, u64)> {
    h.upstream
        .seen(path)
        .iter()
        .filter_map(|seen| range(&seen.headers))
        .collect()
}

#[tokio::test]
async fn a_huge_object_is_fetched_in_parts_and_stored_whole() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/ok/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-length"), SIZE.to_string());
    assert!(
        reply.body.as_ref().unwrap() == &data(SIZE),
        "the whole body"
    );
    // The first answer is part 0; parts 1 to 5 are asked by range, with the validator.
    let mut ranges = asked(&h, &path);
    ranges.sort_unstable();
    let mib = 1u64 << 20;
    assert_eq!(
        ranges,
        (1..=5)
            .map(|i| (i * mib, ((i + 1) * mib).min(SIZE) - 1))
            .collect::<Vec<_>>()
    );
    for seen in h.upstream.seen(&path).iter().skip(1) {
        assert_eq!(seen.headers.get("if-range").unwrap(), ETAG);
    }
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(entry.digest, data_digest(SIZE));
    assert_eq!(entry.size, SIZE);
    // A hit, from storage.
    let again = h.get(&format!("/i{path}")).await;
    assert!(again.body.as_ref().unwrap() == &data(SIZE));
    assert_eq!(h.upstream.count(&path), 6);
    h.stop().await;
}

#[tokio::test]
async fn every_part_of_a_parts_fetch_counts_as_a_completed_upstream_call() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/ok/{SIZE}");
    assert_eq!(h.get(&format!("/i{path}")).await.status, 200);
    let text = h.metrics.render().unwrap();
    let calls: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("http_client_request_duration_seconds_count"))
        .collect();
    // The first answer (part 0, read to its part's end and dropped) and parts 1 to 5, each
    // read to its length: six calls, none an error.
    assert!(
        calls.iter().all(|line| !line.contains("error_type")),
        "{calls:#?}"
    );
    assert_eq!(h.metric("http_client_request_duration_seconds_count"), 6);
    h.stop().await;
}

#[tokio::test]
async fn bytes_past_the_first_parts_end_are_neither_used_nor_counted() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/crossing/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert_eq!(reply.status, 200);
    assert!(
        reply.body.as_ref().unwrap() == &data(SIZE),
        "the whole body"
    );
    // Part 0 is the first answer, read to its end (1 MiB) and dropped; the 4 KiB that arrived
    // with its last bytes belong to part 1, which is asked by range. What is counted is what the
    // object took from upstream: its size, once.
    assert_eq!(asked(&h, &path).len(), 5);
    assert_eq!(h.metric("cachedaddy_upstream_bytes_bytes_total"), SIZE);
    h.upstream.gate.add_permits(1);
    h.stop().await;
}

#[tokio::test]
async fn a_small_object_or_one_without_ranges_is_fetched_whole() {
    let h = Harness::with(setup()).await;
    // Below `parts_above`.
    let small = format!("/ranged/ok/{}", (2 << 20) - 1);
    assert_eq!(h.get(&format!("/i{small}")).await.status, 200);
    assert_eq!(h.upstream.count(&small), 1);
    // No `Accept-Ranges`.
    let plain = format!("/data/{SIZE}");
    let reply = h.get(&format!("/i{plain}")).await;
    assert!(reply.body.as_ref().unwrap() == &data(SIZE));
    assert_eq!(h.upstream.count(&plain), 1);
    // Mutable: the test protocol keeps the default, immutable objects only.
    let mutable = format!("/ranged/ok/{SIZE}");
    assert!(h.get(&format!("/h{mutable}")).await.body.as_ref().unwrap() == &data(SIZE));
    assert_eq!(h.upstream.count(&mutable), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_part_validated_by_date_alone_is_asked_with_that_date() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/lastmod/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert!(reply.body.as_ref().unwrap() == &data(SIZE));
    assert_eq!(asked(&h, &path).len(), 5);
    for seen in h.upstream.seen(&path).iter().skip(1) {
        assert_eq!(seen.headers.get("if-range").unwrap(), DATE);
    }
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_that_ignores_ranges_carries_on_whole() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/ignore/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert_eq!(reply.status, 200);
    assert!(
        reply.body.as_ref().unwrap() == &data(SIZE),
        "the whole body"
    );
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(entry.digest, data_digest(SIZE));
    h.stop().await;
}

#[tokio::test]
async fn an_object_that_changes_mid_fetch_fails_it_and_stores_nothing() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/change/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert_eq!(reply.status, 200, "the head was already sent");
    assert!(reply.body.is_err(), "an aborted body, never a mixed one");
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap();
    assert!(entry.is_none(), "nothing stored");
    h.stop().await;
}

#[tokio::test]
async fn a_short_part_is_asked_again_for_what_it_lacks() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/short/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert!(
        reply.body.as_ref().unwrap() == &data(SIZE),
        "the whole body"
    );
    let ranges = asked(&h, &path);
    assert_eq!(ranges.len(), 6, "five parts and one resumed: {ranges:?}");
    let mib = 1u64 << 20;
    assert!(
        ranges.iter().any(|(first, _)| first % mib == mib / 2),
        "resumed halfway through a part: {ranges:?}"
    );
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(entry.digest, data_digest(SIZE));
    h.stop().await;
}

#[tokio::test]
async fn a_stalled_part_is_asked_again_beside_it_long_before_its_read_timeout() {
    let base = setup();
    let h = Harness::with(Setup {
        fetch: Fetch {
            part_stall: HumanDuration(Duration::from_millis(200)),
            ..base.fetch
        },
        ..base
    })
    .await;
    let path = format!("/ranged/stall/{SIZE}");
    // Parts 1 to 3 send their head and then nothing: the read timeout (60 s) would end them,
    // and the client would wait that long with part 0 alone.
    let reply = tokio::time::timeout(Duration::from_secs(20), h.get(&format!("/i{path}")))
        .await
        .expect("the stalled parts are asked again, not waited on");
    assert!(
        reply.body.as_ref().unwrap() == &data(SIZE),
        "the whole body"
    );
    let ranges = asked(&h, &path);
    assert_eq!(
        ranges.len(),
        8,
        "five parts and three asked again: {ranges:?}"
    );
    let mib = 1u64 << 20;
    for i in 1..=3 {
        let part = (i * mib, (i + 1) * mib - 1);
        assert_eq!(
            ranges.iter().filter(|r| **r == part).count(),
            2,
            "part {i} asked again whole: {ranges:?}"
        );
    }
    assert_eq!(
        h.metrics.stats.totals("test").upstream_requests,
        h.upstream.count(&path) as u64,
        "each request asked beside a stalled part is an upstream request"
    );
    assert!(h.upstream.count(&path) >= 8);
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(entry.digest, data_digest(SIZE));
    h.stop().await;
}

#[tokio::test]
async fn a_part_that_keeps_failing_fails_the_fetch() {
    let h = Harness::with(setup()).await;
    let path = format!("/ranged/fail/{SIZE}");
    let reply = h.get(&format!("/i{path}")).await;
    assert!(reply.body.is_err(), "an aborted body");
    let entry = h
        .metadata
        .get_entry(Harness::key(&format!("/i{path}")))
        .await
        .unwrap();
    assert!(entry.is_none(), "nothing stored");
    // Each part was asked three times at most.
    let ranges = asked(&h, &path);
    for part in &ranges {
        assert!(ranges.iter().filter(|r| *r == part).count() <= 3);
    }
    h.stop().await;
}
