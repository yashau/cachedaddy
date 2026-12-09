//! One fetch per key in flight: its clients share one upstream request and its body, a failure
//! reaches every waiter, the fetch outlives the clients that leave, a request that missed a
//! commit in progress is served from it, a request whose lookup a whole fetch of its key began
//! and ended in looks again, and a conditional one that joins a body still arriving is answered
//! from its head.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cachedaddy_api::{BlobStore, MetadataStore};
use tokio::sync::Semaphore;

use super::{Harness, Reply, Setup, SlowPut, data, read_some, send_to};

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
    // Once the fetch has left: a commit after the clients' answers would land before then.
    h.fetcher.idle().await;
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
    // The fetch leaves the fetcher only after its commit (or without one, if it stopped).
    h.fetcher.idle().await;
    let stored = h.metadata.get_entry(Harness::key(&path)).await.unwrap();
    assert_eq!(stored.expect("committed").size, len);
    assert_eq!(h.get(&path).await.body.unwrap(), data(len));
    assert_eq!(h.upstream.count(&format!("/gated/{len}/alone")), 1);
    h.stop().await;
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

/// A conditional request that joins a fetch whose body is still arriving is answered 304 from
/// the head when its validator matches, without waiting for the body or its commit; one that
/// does not match gets the body.
#[tokio::test]
async fn a_conditional_request_joining_a_body_still_arriving_gets_304() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    // `i`: served as stored; `g`: a compressible document, served in a coding the client takes.
    for (fetches, prefix) in [(1, "i"), (2, "g")] {
        let path = format!("/{prefix}/gated-tagged/{len}");
        let mut first = h.send("GET", &path, &[]).await.into_body();
        // The upstream stops halfway: the head is known, the body is not whole.
        assert!(read_some(&mut first, 1).await > 0);
        for conditional in [
            ("if-none-match", "\"g1\""),
            ("if-none-match", "W/\"g1\", \"other\""),
            ("if-modified-since", "Sat, 01 Jan 2022 00:00:00 GMT"),
        ] {
            for method in ["GET", "HEAD"] {
                let reply = h.send(method, &path, &[conditional]).await;
                assert_eq!(reply.status(), 304, "{prefix} {method} {conditional:?}");
                assert_eq!(reply.headers()["etag"], "\"g1\"");
                assert!(reply.headers().get("content-length").is_none());
                assert_eq!(Reply::read(reply).await.body.unwrap(), b"");
            }
        }
        for conditional in [
            ("if-none-match", "\"other\""),
            ("if-modified-since", "Fri, 31 Dec 2021 00:00:00 GMT"),
        ] {
            let reply = h.send("GET", &path, &[conditional]).await;
            assert_eq!(reply.status(), 200, "{prefix} {conditional:?}");
        }
        h.upstream.gate.add_permits(1);
        let rest = http_body_util::BodyExt::collect(first).await.unwrap();
        assert!(!rest.to_bytes().is_empty());
        h.fetcher.idle().await;
        assert_eq!(
            h.upstream.count(&format!("/gated-tagged/{len}")),
            fetches,
            "{prefix}: every request joined the one fetch"
        );
    }
    h.stop().await;
}

#[tokio::test]
async fn a_fetch_that_starts_and_commits_during_a_lookup_is_not_made_twice() {
    let h = Arc::new(Harness::new().await);
    // The first request finds nothing, then waits after its lookup.
    let (reached, go) = h.fetcher.hold_after_lookup();
    let first = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.get("/i/hello").await })
    };
    reached.await.unwrap();
    // Meanwhile a second request fetches the key and commits it, and the fetch leaves.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 1);
    // The first one goes on: it looks again and is served what was committed.
    go.send(()).unwrap();
    let reply = first.await.unwrap();
    assert_eq!((reply.status, reply.text().as_str()), (200, "hello world"));
    assert_eq!(h.upstream.count("/hello"), 1);
    Arc::into_inner(h).unwrap().stop().await;
}
