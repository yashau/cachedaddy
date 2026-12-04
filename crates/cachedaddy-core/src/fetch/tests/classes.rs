//! Requests that are not plain cached objects: synthesised, pass-through and rewritten
//! documents (one rewritten entry for every spelling of a host), and cached POSTs.

use cachedaddy_api::CacheName;

use crate::fetch::stream::next;

use super::Harness;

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
