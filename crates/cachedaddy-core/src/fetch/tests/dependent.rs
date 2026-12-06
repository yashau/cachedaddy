//! Requests planned from another document of their cache (`Class::Dependent`): the test
//! protocol's `x/<path>` is planned from the document at `/<path>`, which names the object.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use cachedaddy_api::Digest;
use sha2::{Digest as _, Sha256};

use super::{Harness, Reply, Setup, data};

#[tokio::test]
async fn a_request_planned_from_another_document_shares_its_entry_and_the_objects() {
    let h = Harness::new().await;
    let reply = h.get("/x/h/pointer/i/hello").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello world");
    assert_eq!(h.upstream.count("/pointer/i/hello"), 1);
    assert_eq!(h.upstream.count("/hello"), 1);
    // Both cached: asked again, nothing goes upstream.
    assert_eq!(h.get("/x/h/pointer/i/hello").await.text(), "hello world");
    // The document and the object are the entries a client's own requests for them find.
    assert_eq!(h.get("/h/pointer/i/hello").await.text(), "/i/hello");
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/pointer/i/hello"), 1);
    assert_eq!(h.upstream.count("/hello"), 1);
    // A HEAD is planned the same way.
    let head = Reply::read(h.send("HEAD", "/x/h/pointer/i/hello", &[]).await).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), "11");
    h.stop().await;
}

#[tokio::test]
async fn a_missing_document_or_object_is_404_and_an_unreadable_one_502() {
    let h = Harness::new().await;
    // The document is not upstream: remembered, like any 404.
    assert_eq!(h.get("/x/h/missing").await.status, 404);
    assert_eq!(h.get("/x/h/missing").await.status, 404);
    assert_eq!(h.upstream.count("/missing"), 1);
    // The document names no such object.
    assert_eq!(h.get("/x/h/n/7").await.status, 404);
    // It names one upstream does not have.
    assert_eq!(h.get("/x/h/pointer/i/missing").await.status, 404);
    // It cannot be read.
    let unreadable = h.get("/x/h/n/unreadable").await;
    assert_eq!(unreadable.status, 502);
    assert!(
        unreadable.text().contains("/h/n/unreadable"),
        "{}",
        unreadable.text()
    );
    // Its upstream is down and nothing is cached.
    assert_eq!(h.get("/x/z/pointer/i/hello").await.status, 502);
    h.stop().await;
}

#[tokio::test]
async fn one_document_may_be_depended_on_never_a_chain() {
    let h = Harness::new().await;
    // The dependency is itself planned from another document.
    assert_eq!(h.get("/x/x/h/pointer/i/hello").await.status, 500);
    // The plan made from the document depends on another.
    assert_eq!(h.get("/x/h/pointer/x/h/n/1").await.status, 500);
    // The dependency is not a cached document.
    assert_eq!(h.get("/x/p/pointer/i/hello").await.status, 500);
    assert_eq!(h.upstream.count("/n/1"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_coded_document_is_read_decoded() {
    let h = Harness::new().await;
    let reply = h.get("/x/g/gzpointer/i/hello").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello world");
    // Stored coded, and read decoded again from storage.
    assert_eq!(h.get("/x/g/gzpointer/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/gzpointer/i/hello"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_stale_document_still_plans_the_request_when_upstream_fails() {
    let h = Harness::new().await;
    // `m`: revalidated on every request; the second answer is a 503.
    assert_eq!(h.get("/x/m/flakypointer").await.text(), "hello world");
    let reply = h.get("/x/m/flakypointer").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello world");
    assert_eq!(h.upstream.count("/flakypointer"), 2);
    assert_eq!(h.upstream.count("/hello"), 1);
    h.stop().await;
}

#[tokio::test]
async fn sixteen_clients_on_one_cold_dependent_request_fetch_each_document_once() {
    let h = Arc::new(Harness::new().await);
    let len = 1 << 20;
    let path = format!("/x/h/pointer/i/delayed/{len}");
    let mut clients = Vec::new();
    for _ in 0..16 {
        let h = Arc::clone(&h);
        let path = path.clone();
        clients.push(tokio::spawn(async move { h.get(&path).await }));
    }
    let expected = data(len);
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(reply.status, 200);
        assert!(
            reply.body.as_ref().unwrap() == &expected,
            "identical bodies"
        );
    }
    assert_eq!(h.upstream.count(&format!("/pointer/i/delayed/{len}")), 1);
    assert_eq!(h.upstream.count(&format!("/delayed/{len}")), 1);
    Arc::into_inner(h).unwrap().stop().await;
}

#[tokio::test]
async fn a_document_out_of_reach_plans_the_protocols_fallback() {
    let h = Harness::new().await;
    // Not found upstream, then remembered: the fallback each time.
    for _ in 0..2 {
        let reply = h.get("/x/h/fallback").await;
        assert_eq!((reply.status, reply.text().as_str()), (200, "hello world"));
    }
    assert_eq!(h.upstream.count("/fallback"), 1);
    // Its upstream is down and nothing is cached.
    let down = h.get("/x/z/fallback").await;
    assert_eq!((down.status, down.text().as_str()), (200, "hello world"));
    // A protocol without a fallback for the request still answers the failure.
    assert_eq!(h.get("/x/z/pointer/i/hello").await.status, 502);
    h.stop().await;
}

#[tokio::test]
async fn a_dependency_lookup_is_counted_apart_from_the_clients_requests() {
    let h = Harness::new().await;
    let lookups = |result: &str| {
        let text = h.metrics.render().unwrap();
        text.lines()
            .filter(|line| {
                line.starts_with("cachedaddy_lookups_total")
                    && line.contains("kind=\"dependency\"")
                    && line.contains(&format!("result=\"{result}\""))
            })
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum::<u64>()
    };
    // Cold: the client's request is one miss; its document's fetch is a dependency lookup.
    assert_eq!(h.get("/x/h/pointer/i/hello").await.status, 200);
    assert_eq!(h.metric("cachedaddy_misses_total"), 1);
    assert_eq!(h.metric("cachedaddy_hits_total"), 0);
    assert_eq!(lookups("miss"), 1);
    // Warm: one hit for one request, the document's lookup apart.
    assert_eq!(h.get("/x/h/pointer/i/hello").await.status, 200);
    assert_eq!(h.metric("cachedaddy_hits_total"), 1);
    assert_eq!(h.metric("cachedaddy_misses_total"), 1);
    assert_eq!(lookups("hit"), 1);
    // A client asking for the document itself is a client's hit.
    assert_eq!(h.get("/h/pointer/i/hello").await.status, 200);
    assert_eq!(h.metric("cachedaddy_hits_total"), 2);
    assert_eq!(lookups("hit"), 1);
    h.stop().await;
}

/// The `cachedaddy_lookups_total` of documents read for requests planned from them.
fn dependency_lookups(h: &Harness) -> u64 {
    let text = h.metrics.render().unwrap();
    text.lines()
        .filter(|line| {
            line.starts_with("cachedaddy_lookups_total") && line.contains("kind=\"dependency\"")
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

#[tokio::test]
async fn sixteen_requests_planned_from_one_large_document_read_it_once_within_the_memory_cap() {
    // Room for one read of the 4 MiB document (three times its size), not for two.
    let setup = Setup {
        memory: 16 << 20,
        ..Setup::default()
    };
    let h = Arc::new(Harness::with(setup).await);
    let len = 4 << 20;
    let path = format!("/x/h/padpointer/{len}/i/hello");
    let mut clients = Vec::new();
    for _ in 0..16 {
        let h = Arc::clone(&h);
        let path = path.clone();
        clients.push(tokio::spawn(async move { h.get(&path).await }));
    }
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(
            (reply.status, reply.text().as_str()),
            (200, "hello world"),
            "{reply:?}"
        );
    }
    assert_eq!(h.upstream.count(&format!("/padpointer/{len}/i/hello")), 1);
    // The requests waiting on the document at once share one read of it.
    assert_eq!(dependency_lookups(&h), 1);
    assert_eq!(h.resolved.load(Ordering::SeqCst), 16);
    Arc::into_inner(h).unwrap().stop().await;
}

#[tokio::test]
async fn requests_planned_from_a_documents_digest_never_read_it() {
    // No room to read the 4 MiB document even once.
    let setup = Setup {
        memory: 8 << 20,
        ..Setup::default()
    };
    let h = Arc::new(Harness::with(setup).await);
    let len = 4 << 20;
    let path = format!("/xs/h/padpointer/{len}/i/hello");
    // Cold, then warm.
    for _ in 0..2 {
        let mut clients = Vec::new();
        for _ in 0..16 {
            let h = Arc::clone(&h);
            let path = path.clone();
            clients.push(tokio::spawn(async move { h.get(&path).await }));
        }
        for client in clients {
            let reply = client.await.unwrap();
            assert_eq!(
                (reply.status, reply.text().as_str()),
                (200, "hello world"),
                "{reply:?}"
            );
        }
    }
    assert_eq!(h.upstream.count(&format!("/padpointer/{len}/i/hello")), 1);
    assert_eq!(h.upstream.count("/hello"), 1);
    // Planned from the digest its entry was stored under: no plan made from its bytes.
    assert_eq!(h.resolved.load(Ordering::SeqCst), 0);
    let digest = h
        .metadata
        .get_entry(Harness::key(&format!("/h/padpointer/{len}/i/hello")))
        .await
        .unwrap()
        .unwrap()
        .digest;
    let signed = Harness::key(&format!("{path}@sha256:{digest}"));
    assert!(h.metadata.get_entry(signed).await.unwrap().is_some());
    Arc::into_inner(h).unwrap().stop().await;
}

#[tokio::test]
async fn a_document_held_in_a_coding_is_read_for_its_digest() {
    let h = Harness::new().await;
    // Stored gzipped: its entry's digest is not that of the bytes a client is served.
    let reply = h.get("/xs/g/gzpointer/i/hello").await;
    assert_eq!(
        (reply.status, reply.text().as_str()),
        (200, "hello world"),
        "{reply:?}"
    );
    assert_eq!(h.resolved.load(Ordering::SeqCst), 1);
    let served = Digest::from_bytes(Sha256::digest(b"/i/hello").into());
    let signed = Harness::key(&format!("/xs/g/gzpointer/i/hello@sha256:{served}"));
    assert!(h.metadata.get_entry(signed).await.unwrap().is_some());
    h.stop().await;
}

#[tokio::test]
async fn a_warm_request_is_planned_without_reading_its_unchanged_document_again() {
    let h = Harness::new().await;
    // Fresh for an hour: planned from the document's bytes once, then from what that gave.
    for _ in 0..3 {
        assert_eq!(h.get("/x/h/pointer/i/hello").await.text(), "hello world");
    }
    assert_eq!(h.resolved.load(Ordering::SeqCst), 1);
    // Another request on the same document is planned on its own.
    assert_eq!(
        h.get("/x/h/pointer/i/hello?q=1").await.text(),
        "hello world"
    );
    assert_eq!(h.resolved.load(Ordering::SeqCst), 2);
    // `m`: revalidated on every request. Unchanged: still planned as before.
    assert_eq!(h.get("/x/m/turningpointer").await.text(), "hello world");
    assert_eq!(h.get("/x/m/turningpointer").await.text(), "hello world");
    assert_eq!(h.resolved.load(Ordering::SeqCst), 3);
    // New bytes: planned from them.
    assert_eq!(h.get("/x/m/turningpointer").await.status, 404);
    assert_eq!(h.resolved.load(Ordering::SeqCst), 4);
    assert_eq!(h.upstream.count("/turningpointer"), 3);
    // Stored gzipped, read decoded: kept once read from its entry (the fetch's decoded bytes
    // are not known to be the entry's), then the same.
    for _ in 0..4 {
        assert_eq!(h.get("/x/g/gzpointer/i/hello").await.text(), "hello world");
    }
    assert_eq!(h.resolved.load(Ordering::SeqCst), 6);
    h.stop().await;
}

#[tokio::test]
async fn a_request_served_as_another_path_shares_that_paths_entry() {
    let h = Harness::new().await;
    // `xp/<path>`: the document at `/<path>` names the path served in the request's place.
    let reply = h.get("/xp/h/pointer/i/hello").await;
    assert_eq!((reply.status, reply.text().as_str()), (200, "hello world"));
    // The entry a client's own request for that path finds, and the other way round.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.get("/xp/h/pointer/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/pointer/i/hello"), 1);
    assert_eq!(h.upstream.count("/hello"), 1);
    let head = Reply::read(h.send("HEAD", "/xp/h/pointer/i/hello", &[]).await).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), "11");
    // A path served as another dependent path is planned from that one's document.
    let planned = h.get("/xp/h/pointer/x/h/pointer/i/hello").await;
    assert_eq!(
        (planned.status, planned.text().as_str()),
        (200, "hello world")
    );
    // A document naming no path, a path that is not served, and one missing upstream: 404.
    assert_eq!(h.get("/xp/h/n/7").await.status, 404);
    assert_eq!(h.get("/xp/h/pointer/nothing/here").await.status, 404);
    assert_eq!(h.get("/xp/h/missing").await.status, 404);
    h.stop().await;
}

#[tokio::test]
async fn a_path_served_as_a_path_served_as_another_is_refused() {
    let h = Harness::new().await;
    let chained = h.get("/xp/h/pointer/xp/h/pointer/i/hello").await;
    assert_eq!(chained.status, 500);
    assert_eq!(h.upstream.count("/hello"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_dependency_not_found_or_naming_nothing_gives_way_to_the_fallback() {
    let h = Harness::new().await;
    // `xf/<path>`: `/h/pointer/i/hello` plans it when the document at `/<path>` does not.
    for path in ["/xf/h/missing", "/xf/h/n/7"] {
        let reply = h.get(path).await;
        assert_eq!(
            (reply.status, reply.text().as_str()),
            (200, "hello world"),
            "{path}"
        );
    }
    assert_eq!(h.upstream.count("/pointer/i/hello"), 1);
    // A first document that plans it: the fallback is not read, and what it plans stands.
    assert_eq!(h.get("/xf/h/pointer/i/missing").await.status, 404);
    // A first document that failed upstream answers the client: no fallback.
    assert_eq!(h.get("/xf/z/pointer/i/hello").await.status, 502);
    assert_eq!(h.upstream.count("/pointer/i/hello"), 1);
    h.stop().await;
}
