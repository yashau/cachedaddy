//! A full disk, which fails the fetch and runs eviction; a commit past a limit, which wakes the
//! evictor; and a purge whose store is handed over.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cachedaddy_api::{
    BlobStore, BoxFuture, BoxStream, ByteRange, ByteStream, Digest, Error, MetadataStore, Result,
};

use super::{
    Gate, Gated, Ops, aborted, data_of, eventually, harness_evictor, limits, metric, mins,
    post_admin, test_cache,
};
use crate::fetch::tests::{Harness, Reply, Setup};
use crate::hashing::HashedKey;

/// The filesystem store, with every put failing as a full disk does while `full` is set.
#[derive(Debug)]
struct FullDisk {
    inner: Arc<dyn BlobStore>,
    full: Arc<AtomicBool>,
}

impl BlobStore for FullDisk {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        if self.full.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(Error::Io(std::io::Error::from(
                    std::io::ErrorKind::StorageFull,
                )))
            });
        }
        self.inner.put(digest, size, body)
    }
    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
}

#[tokio::test]
async fn a_full_disk_fails_the_fetch_runs_eviction_and_stops_nothing() {
    let full = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&full);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(FullDisk {
                inner: blob,
                full: flag,
            });
            (blob, metadata)
        })),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    for n in 1..=3 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
    }
    // No limits at all: only the full disk evicts.
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 50), mins(10)).await;
    evictor.spawn();

    full.store(true, Ordering::SeqCst);
    let reply = h.get("/i/hello").await;
    assert_eq!(
        reply.text(),
        "hello world",
        "the client had its verified bytes"
    );
    let hello = Harness::key("/i/hello");
    assert!(
        h.metadata.get_entry(hello.clone()).await.unwrap().is_none(),
        "not stored"
    );
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_disk_full_total",
            &[("stage", "blob")]
        ),
        1
    );
    // The evictor ran at once: half of what entries refer to, least recently used first.
    eventually(async || {
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "disk-full")],
        ) == 2
    })
    .await;
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/1"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/3"))
            .await
            .unwrap()
            .is_some()
    );

    full.store(false, Ordering::SeqCst);
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert!(
        h.metadata.get_entry(hello).await.unwrap().is_some(),
        "stored now"
    );

    // A full spool aborts the body for every waiter, and the server goes on.
    h.fetcher
        .fail_spool_writes(Some(std::io::ErrorKind::StorageFull));
    assert!(aborted(&h, "/i/data/100000").await, "aborted, not complete");
    h.fetcher.idle().await;
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_disk_full_total",
            &[("stage", "spool")]
        ),
        1
    );
    h.fetcher.fail_spool_writes(None);
    assert_eq!(h.get("/i/n/3").await.text(), "3");
    assert_eq!(
        Reply::read(h.send("GET", "/i/data/100000", &[]).await)
            .await
            .body
            .unwrap(),
        data_of(100_000)
    );
    evictor.shutdown().await;
    h.stop().await;
}

#[tokio::test]
async fn a_commit_past_a_limit_wakes_the_evictor() {
    let h = Harness::new().await;
    let budget = limits(test_cache(None, None), Some(15), 100);
    let evictor = harness_evictor(&h, &budget, mins(10)).await;
    evictor.spawn();
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.get("/i/n/12345").await.text(), "12345");
    // 16 bytes past 15: the least recently used goes without waiting for the interval.
    let hello = Harness::key("/i/hello");
    eventually(async || h.metadata.get_entry(hello.clone()).await.unwrap().is_none()).await;
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/12345"))
            .await
            .unwrap()
            .is_some()
    );
    eventually(async || {
        metric(
            &h.metrics,
            "cachedaddy_storage_used_bytes",
            &[("cache", "test")],
        ) == 5
    })
    .await;
    evictor.shutdown().await;
    h.stop().await;
}

#[tokio::test]
async fn a_purge_whose_store_is_handed_over_fails_cleanly_and_purging_again_finishes() {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let h = Harness::with(Setup {
        admin_auth: vec![Arc::new(Ops)],
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    })
    .await;
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 95), mins(10)).await;
    h.server().set_purger(evictor.purger());
    for path in ["/i/hello", "/i/echo"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    // Handed over before the purge lists anything: 503, nothing dropped.
    gate.handed_over.store(true, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["purged"], 0, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("purge again"),
        "{body}"
    );
    // Handed over between listing and dropping: 503 again, and still nothing dropped, since a
    // batch is one transaction.
    gate.listings_left.store(1, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(
        (status, &body["purged"]),
        (503, &serde_json::json!(0)),
        "{body}"
    );
    assert!(
        h.fetcher
            .indexed(&HashedKey::new(Harness::key("/i/hello").clone())),
        "the hot index keeps them too"
    );
    for path in ["/i/hello", "/i/echo"] {
        let k = Harness::key(path);
        assert!(
            h.metadata.get_entry(k).await.unwrap().is_some(),
            "{path} kept"
        );
    }
    // The store back (as the process taking over would have it): purging again finishes.
    gate.handed_over.store(false, Ordering::SeqCst);
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(
        (status, &body["purged"]),
        (200, &serde_json::json!(2)),
        "{body}"
    );
    h.stop().await;
}
