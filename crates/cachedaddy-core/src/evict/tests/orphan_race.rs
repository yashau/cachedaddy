//! The orphan race, held open with [`Gated`]: an entry read just before its eviction, and a
//! commit between the listing and the forget, or during the delete.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{Digest, MetadataStore};
use cachedaddy_conformance::support::sha256;
use http_body_util::Empty;
use hyper_util::rt::TokioIo;

use super::{Gate, Gated, eventually, harness_evictor, limits, mins, test_cache};
use crate::evict::{Evictor, Pass};
use crate::fetch::tests::{Harness, Reply, Setup};
use crate::hashing::HashedKey;

#[tokio::test]
async fn an_entry_read_just_before_its_eviction_stays_out_of_the_hot_index() {
    let (h, gate) = gated().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let k = Harness::key("/i/hello");
    // Out of the index (squeezed out by the memory cap, say), so the next request reads the
    // store; it stops there with the entry read.
    h.fetcher
        .eviction_parts()
        .memory
        .remove(&HashedKey::new(k.clone()));
    gate.at_get.store(true, Ordering::SeqCst);
    let reading = {
        let h_address = h.address;
        tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(h_address).await.unwrap();
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .unwrap();
            tokio::spawn(connection);
            let request = http::Request::get("/i/hello")
                .header("host", "cache.test")
                .body(Empty::<Bytes>::new())
                .unwrap();
            Reply::read(sender.send_request(request).await.unwrap()).await
        })
    };
    gate.arrived.notified().await;
    // Evicted meanwhile; then the lookup answers.
    let budget = limits(test_cache(None, None), Some(1), 100);
    let evictor = harness_evictor(&h, &budget, mins(10)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    gate.release.add_permits(1);
    let reply = reading.await.unwrap();
    assert_eq!(reply.status, 200, "served from the bytes the grace keeps");
    assert!(
        !h.fetcher.indexed(&HashedKey::new(k.clone())),
        "an evicted entry is not put back in the index"
    );
    assert!(h.metadata.get_entry(k).await.unwrap().is_none());
    h.stop().await;
}

/// A harness whose metadata store is gated.
async fn gated() -> (Harness, Arc<Gate>) {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    };
    (Harness::with(setup).await, gate)
}

/// A gated harness with `/i/hello` committed and then evicted, so its blob is an orphan; and an
/// evictor that deletes orphans at once.
async fn orphaned_hello() -> (Harness, Arc<Gate>, Arc<Evictor>, Digest) {
    let (h, gate) = gated().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let digest = sha256(b"hello world");
    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    let evictor = Arc::new(harness_evictor(&h, &idle, Duration::ZERO).await);
    // Evicted, and orphaned at this pass's time, so this pass's sweep does not list it yet.
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 1,
            deleted: 0
        }
    );
    tokio::time::sleep(Duration::from_millis(2)).await;
    (h, gate, evictor, digest)
}

#[tokio::test]
async fn a_commit_between_the_listing_and_forget_keeps_the_blob() {
    let (h, gate, evictor, digest) = orphaned_hello().await;
    gate.at_listing.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    gate.arrived.notified().await;
    // Listed as an orphan; now fetched again and committed in full before forget_orphan.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(gate.put_entries.load(Ordering::SeqCst), 2);
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 0);
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(11));
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit, from the bytes kept");
    h.stop().await;
}

#[tokio::test]
async fn a_commit_during_the_delete_writes_the_bytes_again() {
    let (h, gate, evictor, digest) = orphaned_hello().await;
    let pins = h.fetcher.eviction_parts().pins;
    gate.at_forget.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    // The sweep has forgotten the blob and is about to delete it; the same bytes are fetched
    // again, and the commit comes to the blob store now.
    gate.arrived.notified().await;
    // Not `get`, which waits for the commit: the commit waits for the delete.
    let reply = Reply::read(h.send("GET", "/i/hello", &[]).await).await;
    assert_eq!(reply.text(), "hello world");
    eventually(async || pins.waiting() > 0 || gate.put_entries.load(Ordering::SeqCst) == 2).await;
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 1);
    h.fetcher.idle().await;
    let entry = h
        .metadata
        .get_entry(Harness::key("/i/hello"))
        .await
        .unwrap();
    assert_eq!(entry.map(|e| e.digest), Some(digest));
    assert_eq!(
        h.blob.head(digest).await.unwrap(),
        Some(11),
        "the entry's bytes are there"
    );
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit");
    h.stop().await;
}
