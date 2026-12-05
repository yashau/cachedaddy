//! Misses, hits and freshness: an entry served while fresh, then revalidated (a 304 renews it,
//! a 200 replaces it, a protocol may revalidate with a HEAD), the stale copy served when the
//! upstream fails, failover to the next upstream, `Cache-Control` and `If-Modified-Since`.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use tokio::net::TcpListener;

use super::{Harness, Reply, Setup};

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
    let stats = counted(&h, 2).await;
    assert_eq!(
        (
            stats.misses,
            stats.revalidated,
            stats.refetched,
            stats.upstream_requests
        ),
        (1, 1, 0, 2),
        "the 304 is an upstream request and a revalidation, not a miss"
    );
    h.stop().await;
}

/// The cache's stats totals once they count `requests` (a response is counted as its body
/// ends, which the client may see first), or after a few seconds.
async fn counted(h: &Harness, requests: u64) -> cachedaddy_api::StatsCounts {
    for _ in 0..200 {
        let stats = h.metrics.stats.totals("test");
        if stats.requests >= requests {
            return stats;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    h.metrics.stats.totals("test")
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
    let stats = counted(&h, 3).await;
    assert_eq!(
        (
            stats.misses,
            stats.revalidated,
            stats.refetched,
            stats.upstream_requests
        ),
        (3, 0, 2, 3),
        "two misses replaced their stale copy"
    );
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

#[tokio::test]
async fn a_missing_object_moves_on_to_the_next_upstream_where_the_protocol_says_so() {
    let h = Harness::new().await;
    let reply = h.get("/u/hello").await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(reply.text(), "hello world");
    assert_eq!(h.upstream.count("/missing"), 1);
    let reply = h.get("/un/hello").await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert_eq!(h.upstream.count("/missing"), 2);
    assert_eq!(
        h.upstream.count("/hello"),
        1,
        "only `u` asked the next upstream"
    );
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
