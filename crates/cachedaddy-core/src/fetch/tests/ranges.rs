//! Ranges and HEAD answered from storage, and from an entry still arriving through the spool.

use http_body_util::BodyExt as _;

use super::{Harness, Reply, data};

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
