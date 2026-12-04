//! Two replicas in one process: each its own fetcher (pins, hot index, spool), server and
//! evictor, sharing one blob store, one metadata store and one coordinator, as replicas share an
//! S3 bucket, PostgreSQL and its lease table. One replica's eviction and orphan sweep must not
//! delete bytes the other is committing, renewing or reading (the docs, *Eviction*, *Across
//! replicas*). The races are held open with gates, not timed with sleeps.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cachedaddy_api::{
    BlobStore, BoxFuture, BoxStream, ByteRange, ByteStream, Coordinator, Digest, Result,
};
use cachedaddy_conformance::support::sha256;
use http_body_util::BodyExt as _;
use tokio::sync::{Notify, Semaphore};

use super::{Pass, eventually, harness_evictor, limits, test_cache};
use crate::InProcessCoordinator;
use crate::fetch::tests::{Harness, Reply, Setup, data, data_digest, read_some};
use crate::hashing::HashedKey;

/// Where the gated blob store stops, once when armed: a put has stored (or found) the bytes and
/// stops before answering, so the commit's `put_entry` has not come yet.
#[derive(Debug)]
struct PutGate {
    armed: AtomicBool,
    arrived: Notify,
    release: Semaphore,
}

impl PutGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(false),
            arrived: Notify::new(),
            release: Semaphore::new(0),
        })
    }
}

#[derive(Debug)]
struct GatedPut {
    inner: Arc<dyn BlobStore>,
    gate: Arc<PutGate>,
}

impl BlobStore for GatedPut {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let put = self.inner.put(digest, size, body).await;
            if self.gate.armed.swap(false, Ordering::SeqCst) {
                self.gate.arrived.notify_one();
                self.gate.release.acquire().await.unwrap().forget();
            }
            put
        })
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

/// Replica A, and replica B on A's stores (B's blob store gated by `gate`, if any), with the
/// coordinator they share.
async fn replicas(gate: Option<Arc<PutGate>>) -> (Harness, Harness, Arc<dyn Coordinator>) {
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new());
    let a = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator)),
        ..Setup::default()
    })
    .await;
    let (blob, metadata) = (Arc::clone(&a.blob), Arc::clone(&a.metadata));
    let b = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator)),
        wrap: Some(Box::new(move |_, _| {
            let blob: Arc<dyn BlobStore> = match gate {
                Some(gate) => Arc::new(GatedPut { inner: blob, gate }),
                None => blob,
            };
            (blob, metadata)
        })),
        ..Setup::default()
    })
    .await;
    (a, b, coordinator)
}

/// An evictor on `h` that evicts every entry and sweeps every orphan at once.
async fn ruthless(h: &Harness) -> super::Evictor {
    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    harness_evictor(h, &idle, Duration::ZERO).await
}

/// Evicts everything on `h`'s replica; its blobs are orphaned at this pass's time, so its sweep
/// lists them from the next pass on.
async fn evict_all(evictor: &super::Evictor, entries: u64) {
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: entries,
            deleted: 0
        }
    );
    tokio::time::sleep(Duration::from_millis(2)).await;
}

/// Replica B commits bytes replica A evicted: its put finds them still stored (a no-op on S3), and
/// before B's `put_entry` refers to them, A's sweep comes for them. B holds the blob's lease from
/// before its put, so A's sweep leaves the bytes alone, and B's entry has its bytes.
#[tokio::test]
async fn a_commit_on_one_replica_keeps_its_blob_from_another_replicas_sweep() {
    let gate = PutGate::new();
    let (a, b, _) = replicas(Some(Arc::clone(&gate))).await;
    assert_eq!(a.get("/i/hello").await.text(), "hello world");
    let digest = sha256(b"hello world");
    let sweeper = ruthless(&a).await;
    evict_all(&sweeper, 1).await;
    gate.armed.store(true, Ordering::SeqCst);
    let committing = async { Reply::read(b.send("GET", "/i/hello", &[]).await).await };
    let (reply, ()) = tokio::join!(committing, async {
        gate.arrived.notified().await;
        // B's put is done, its put_entry not yet: A sweeps now.
        assert_eq!(
            sweeper.pass().await.unwrap().deleted,
            0,
            "a blob another replica is committing is not deleted"
        );
        gate.release.add_permits(1);
    });
    assert_eq!(reply.text(), "hello world");
    b.fetcher.idle().await;
    assert_eq!(
        b.blob.head(digest).await.unwrap(),
        Some(11),
        "B's entry has its bytes"
    );
    let entry = a
        .metadata
        .get_entry(Harness::key("/i/hello"))
        .await
        .unwrap();
    assert_eq!(entry.map(|e| e.digest), Some(digest));
    assert_eq!(a.get("/i/hello").await.text(), "hello world");
    assert_eq!(a.upstream.count("/hello"), 1, "a hit on A, from B's commit");
    b.stop().await;
    a.stop().await;
}

/// A client on replica B reads a large entry slowly; replica A evicts it, and its sweep comes for
/// the bytes while the read goes on. Once the read has lasted half B's orphan grace, B marks it on
/// the coordinator, and A's sweep leaves the bytes alone until the read ends.
#[tokio::test]
async fn a_long_read_on_one_replica_keeps_its_blob_from_another_replicas_sweep() {
    let (a, b, coordinator) = replicas(None).await;
    // More than the loopback socket buffers hold, so the read is still going on B's side.
    let len: u64 = 32 << 20;
    let path = format!("/i/data/{len}");
    let digest = data_digest(len);
    assert_eq!(a.get(&path).await.status, 200);
    // B's grace: its reads are marked after 100 ms.
    let _b = harness_evictor(
        &b,
        &limits(test_cache(None, None), None, 95),
        Duration::from_millis(200),
    )
    .await;
    let mut body = b.send("GET", &path, &[]).await.into_body();
    let mut read = read_some(&mut body, 1).await;
    eventually(async || coordinator.reading(digest).await.unwrap()).await;
    let sweeper = ruthless(&a).await;
    evict_all(&sweeper, 1).await;
    assert_eq!(
        sweeper.pass().await.unwrap().deleted,
        0,
        "a blob another replica is reading is not deleted"
    );
    assert_eq!(a.blob.head(digest).await.unwrap(), Some(len));
    let mut rest = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.unwrap().into_data() {
            rest.extend_from_slice(&data);
        }
    }
    read += rest.len();
    assert_eq!(read as u64, len, "the whole body");
    assert_eq!(&rest[..], &data(len)[read - rest.len()..]);
    drop(body);
    eventually(async || !coordinator.reading(digest).await.unwrap()).await;
    assert_eq!(
        sweeper.pass().await.unwrap().deleted,
        1,
        "deleted once read"
    );
    b.stop().await;
    a.stop().await;
}

/// Replica B's hot index holds an entry replica A then evicts. B reads the metadata store again
/// for an entry it has held longer than a quarter of its orphan grace, so it does not go on
/// serving the evicted entry (whose bytes A's sweep will delete) but fetches it again.
#[tokio::test]
async fn an_entry_another_replica_evicted_is_soon_read_again() {
    let (a, b, _) = replicas(None).await;
    assert_eq!(a.get("/i/hello").await.text(), "hello world");
    // B's grace: its index reads the store again after 100 ms.
    let _b = harness_evictor(
        &b,
        &limits(test_cache(None, None), None, 95),
        Duration::from_millis(400),
    )
    .await;
    assert_eq!(b.get("/i/hello").await.text(), "hello world");
    assert_eq!(b.upstream.count("/hello"), 0, "a hit on B, from A's commit");
    assert!(
        b.fetcher
            .indexed(&HashedKey::new(Harness::key("/i/hello").clone()))
    );
    let evictor = harness_evictor(
        &a,
        &limits(test_cache(None, Some(Duration::ZERO)), None, 95),
        Duration::from_mins(10),
    )
    .await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(b.get("/i/hello").await.text(), "hello world");
    assert_eq!(b.upstream.count("/hello"), 1, "fetched again on B");
    b.stop().await;
    a.stop().await;
}

/// Replica B revalidates a stale entry whose bytes replica A's sweep has deleted (A evicted the
/// entry; B's index still had it). Upstream answers 304, but B finds the bytes gone under the
/// blob's lease, so it fetches the object whole instead of renewing an entry with no bytes.
#[tokio::test]
async fn a_304_for_bytes_another_replica_deleted_fetches_them_whole() {
    let (a, b, _) = replicas(None).await;
    assert_eq!(a.get("/m/revalidate").await.text(), "the same every time");
    assert_eq!(b.get("/m/revalidate").await.text(), "the same every time");
    let digest = sha256(b"the same every time");
    let sweeper = ruthless(&a).await;
    evict_all(&sweeper, 1).await;
    assert_eq!(sweeper.pass().await.unwrap().deleted, 1);
    assert_eq!(a.blob.head(digest).await.unwrap(), None);
    let reply = b.get("/m/revalidate").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "the same every time");
    let seen = b.upstream.seen("/revalidate");
    assert_eq!(seen.len(), 3);
    assert!(seen[1].headers.contains_key("if-none-match"));
    assert!(
        !seen[2].headers.contains_key("if-none-match"),
        "asked again without validators"
    );
    assert_eq!(b.blob.head(digest).await.unwrap(), Some(19), "stored again");
    b.stop().await;
    a.stop().await;
}
