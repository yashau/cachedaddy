//! `capacity` as an input to admission: a store that reports no room (S3 with a quota) has its
//! room within the capacity watched as a disk's is. Short of its mark with nothing the sweep may
//! free, admission closes: misses go uncached and no new blob is stored, and the refusal runs
//! the full-disk round, after which admission reopens by itself.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BlobStore, BoxFuture, BoxStream, ByteRange, ByteSize, ByteStream, Digest, HumanDuration,
    Result, Space,
};
use cachedaddy_conformance::support::sha256;

use super::{eventually, evictor_with, limits, metric, mins};
use crate::fetch::tests::{Harness, Setup};
use crate::settings::{self, SpaceMark};

/// A blob store that reports no room, as an object store does, and otherwise is `inner`.
#[derive(Debug)]
struct Unmeasured {
    inner: Arc<dyn BlobStore>,
}

impl BlobStore for Unmeasured {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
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
    fn space(&self) -> BoxFuture<'_, Result<Option<Space>>> {
        Box::pin(async { Ok(None) })
    }
    fn open_reads_outlive_delete(&self) -> bool {
        self.inner.open_reads_outlive_delete()
    }
}

#[tokio::test]
async fn a_store_past_its_capacity_closes_admission_until_there_is_room_again() {
    let h = Harness::with(Setup {
        wrap: Some(Box::new(|blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(Unmeasured { inner: blob });
            (blob, metadata)
        })),
        ..Setup::default()
    })
    .await;
    // 100 bytes, a mark of 20 and so a floor of 10.
    let settings = settings::Eviction {
        orphan_grace: HumanDuration(mins(10)),
        orphan_grace_min: HumanDuration(mins(1)),
        free_space_low: SpaceMark::Bytes(ByteSize(20)),
        capacity: Some(ByteSize(100)),
        ..settings::Eviction::default()
    };
    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&h.fetcher, &h.metrics, &none, settings).await;
    evictor.pass().await.unwrap();
    evictor.spawn();
    let reserved = Arc::clone(&h.fetcher.eviction_parts().pins.reserved);

    // 85 live bytes leave 15, below the mark, and no orphan to free: the sweep cannot hold it.
    assert_eq!(h.get("/i/data/85").await.body.unwrap().len(), 85);
    h.fetcher.idle().await;
    eventually(async || reserved.closed()).await;
    assert!(reserved.capacity_short());
    assert_eq!(metric(&h.metrics, "cachedaddy_admission_closed", &[]), 1);

    // A miss goes to its client uncached.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 1);
    // A document the cache rewrites is not passed through, but its blob is not stored either.
    let doc = h.get("/r/doc").await;
    assert_eq!(doc.status, 200, "{}", doc.text());
    assert_eq!(doc.text(), "see http://cache.test/file");
    h.fetcher.idle().await;
    let refused = [("stage", "blob")];
    assert_eq!(metric(&h.metrics, "cachedaddy_writes_refused", &refused), 1);
    for body in [&b"hello world"[..], b"see http://cache.test/file"] {
        assert_eq!(h.blob.head(sha256(body)).await.unwrap(), None, "not stored");
    }

    // The refusal runs the full-disk round, which evicts the least recently used blob; the sweep
    // frees it, and admission reopens by itself: two passes a second apart, and at least 2 s
    // closed, so allow more than one `eventually`.
    for _ in 0..300 {
        if !reserved.closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!reserved.closed(), "reopened within 15 s");
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "disk-full")]
        ),
        1
    );
    assert!(!reserved.capacity_short());
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(sha256(b"hello world")).await.unwrap(), Some(11));
    evictor.shutdown().await;
    h.stop().await;
}
