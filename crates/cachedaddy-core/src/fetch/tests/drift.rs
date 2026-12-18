//! A huge object fetched in parts from an upstream whose servers hold two copies of it under
//! different validators (R20): taken when a digest known before the fetch pins the object, and
//! verified as assembled; failed otherwise (R17), and then fetched whole the next time.

use bytes::Bytes;
use http::HeaderMap;

use super::parts::{SIZE, asked, range, setup};
use super::{Harness, data, data_digest, reply};
use crate::body::Body;

const A: &str = "\"r1\"";
const B: &str = "\"r2\"";

/// One mebibyte parts ([`setup`]).
const MIB: u64 = 1 << 20;

/// `/drift/<mode>/<len>`: `/data/<len>`'s body, with its length and `Accept-Ranges: bytes`. The
/// first answer (no `Range`) is copy A, `ETag` `"r1"`; a range starting in an odd mebibyte is
/// answered by a server holding copy B, `"r2"`, the rest by one holding A, which answers a
/// `Range` with a 206 when `If-Range` is absent or matches. Copy B, as the mode says:
/// - `same`: its bytes are A's; it answers every `Range` with a 206, whatever `If-Range` says;
/// - `bytes`: as `same`, but its bytes are not A's;
/// - `strict`: its bytes are A's; it answers a `Range` whose `If-Range` names another validator
///   with the whole object, 200, and any other with a 206;
/// - `whole`: its bytes are A's; it ignores `Range`, the whole object, 200.
/// - `badprefix`: there is one validator, `"r1"`, but the first answer's first byte is wrong;
///   every `Range` is answered with the whole right object, 200.
pub(crate) fn drift(headers: &HeaderMap, mode: &str, len: u64) -> http::Response<Body> {
    let length = len.to_string();
    let right = Bytes::from(data(len));
    let other = Bytes::from(right.iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>());
    let whole = |etag: &str, body: Bytes| {
        reply(
            200,
            &[
                ("content-length", &length),
                ("accept-ranges", "bytes"),
                ("etag", etag),
            ],
            Body::full(body),
        )
    };
    let Some((first, last)) = range(headers) else {
        if mode == "badprefix" {
            let mut wrong = right.to_vec();
            wrong[0] ^= 0xff;
            return whole(A, Bytes::from(wrong));
        }
        return whole(A, right);
    };
    if mode == "badprefix" {
        return whole(A, right);
    }
    let if_range = headers.get("if-range").and_then(|v| v.to_str().ok());
    let (etag, bytes) = if (first / MIB) % 2 == 1 {
        match mode {
            "bytes" => (B, other),
            "whole" => return whole(B, right),
            "strict" if if_range.is_some_and(|v| v != B) => return whole(B, right),
            _ => (B, right),
        }
    } else {
        if if_range.is_some_and(|v| v != A) {
            return whole(A, right);
        }
        (A, right)
    };
    let part =
        bytes.slice(usize::try_from(first).unwrap()..=usize::try_from(last.min(len - 1)).unwrap());
    reply(
        206,
        &[
            ("content-length", &part.len().to_string()),
            ("content-range", &format!("bytes {first}-{last}/{len}")),
            ("etag", etag),
        ],
        Body::full(part),
    )
}

/// The cache's path for `/drift/<mode>/<SIZE>`, pinned by its digest.
fn pinned(mode: &str) -> String {
    format!("/d/{}/drift/{mode}/{SIZE}", data_digest(SIZE))
}

#[tokio::test]
async fn a_pinned_object_under_two_validators_is_fetched_in_parts_and_stored() {
    let h = Harness::with(setup()).await;
    // `same`: copy B answers ranges whatever `If-Range` says; `strict`: it would answer one
    // naming copy A's validator whole; `whole`: it answers every range whole.
    // Parts 1 to 5 asked once each; `whole` asks a few at once, then carries on whole.
    for (mode, ranges) in [("same", 5..=5), ("strict", 5..=5), ("whole", 1..=5)] {
        let path = pinned(mode);
        let upstream = format!("/drift/{mode}/{SIZE}");
        let reply = h.get(&path).await;
        assert_eq!(reply.status, 200, "{mode}");
        assert!(
            reply.body.as_ref().is_ok_and(|body| body == &data(SIZE)),
            "{mode}: the whole body"
        );
        let asked = asked(&h, &upstream).len();
        assert!(
            ranges.contains(&asked),
            "{mode}: in parts, as far as upstream let it: {asked}"
        );
        for seen in h.upstream.seen(&upstream).iter().skip(1) {
            assert!(
                seen.headers.get("if-range").is_none(),
                "{mode}: a pinned object's parts are asked without If-Range"
            );
        }
        let entry = h
            .metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(entry.digest, data_digest(SIZE), "{mode}");
        assert_eq!(entry.size, SIZE, "{mode}");
    }
    h.stop().await;
}

#[tokio::test]
async fn a_pinned_object_assembled_from_copies_that_differ_fails_and_stores_nothing() {
    let h = Harness::with(setup()).await;
    // `bytes`: copy B's parts are other bytes. `badprefix`: one validator, but the whole answer a
    // part got is right where the first answer, already spooled and served, was not: the bytes
    // served are what is verified, not the whole answer alone.
    for mode in ["bytes", "badprefix"] {
        let path = pinned(mode);
        let reply = h.get(&path).await;
        assert_eq!(reply.status, 200, "{mode}: the head was already sent");
        assert!(
            reply.body.is_err(),
            "{mode}: an aborted body, never a mixed one"
        );
        let entry = h.metadata.get_entry(Harness::key(&path)).await.unwrap();
        assert!(entry.is_none(), "{mode}: nothing stored");
    }
    assert!(h.metric("cachedaddy_verification_failures_total") >= 2);
    h.stop().await;
}

#[tokio::test]
async fn an_object_with_no_known_digest_under_another_validator_fails_then_is_fetched_whole() {
    let h = Harness::with(setup()).await;
    // `same`: a 206 under another validator; `strict`: a 200 under another validator.
    for mode in ["same", "strict"] {
        let path = format!("/i/drift/{mode}/{SIZE}");
        let upstream = format!("/drift/{mode}/{SIZE}");
        let reply = h.get(&path).await;
        assert_eq!(reply.status, 200, "{mode}: the head was already sent");
        assert!(reply.body.is_err(), "{mode}: an aborted body (R17)");
        assert!(
            h.metadata
                .get_entry(Harness::key(&path))
                .await
                .unwrap()
                .is_none(),
            "{mode}: nothing stored"
        );
        for seen in h.upstream.seen(&upstream).iter().skip(1) {
            assert_eq!(seen.headers.get("if-range").unwrap(), A, "{mode}");
        }
        // The next request fetches it whole, with one request and no range: one copy.
        let before = h.upstream.count(&upstream);
        let ranges = asked(&h, &upstream).len();
        let again = h.get(&path).await;
        assert!(
            again.body.as_ref().is_ok_and(|body| body == &data(SIZE)),
            "{mode}: the whole body"
        );
        assert_eq!(h.upstream.count(&upstream), before + 1, "{mode}");
        assert_eq!(asked(&h, &upstream).len(), ranges, "{mode}: no range asked");
        let entry = h
            .metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(entry.digest, data_digest(SIZE), "{mode}");
    }
    h.stop().await;
}
