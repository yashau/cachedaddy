//! Memory: touches flushed on their interval and at shutdown, the memory cap evicting the index
//! rather than the cache (less what the blob store keeps), and a large body streamed in bounded
//! memory.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{BlobStore, ByteSize, Digest, MetadataStore, Result};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_meta_redb::RedbMetadataStore;
use http_body_util::BodyExt as _;
use sha2::{Digest as _, Sha256};

use crate::fetch::{FETCH_BUFFER, Fetcher, Options};
use crate::{InProcessCoordinator, Metrics};

use super::{Harness, META_CACHE, Setup, data_digest};

#[tokio::test]
async fn touches_are_flushed_on_the_interval_and_at_shutdown() {
    let setup = Setup {
        touch_interval: Duration::from_millis(50),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    h.get("/i/hello").await;
    let key = Harness::key("/i/hello");
    let fetched = h.metadata.get_entry(key.clone()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = SystemTime::now();
    h.get("/i/hello").await;
    let mut last_used = fetched.last_used;
    for _ in 0..100 {
        last_used = h
            .metadata
            .get_entry(key.clone())
            .await
            .unwrap()
            .unwrap()
            .last_used;
        if last_used >= used {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(last_used >= used, "flushed on the interval");
    h.stop().await;

    let h = Harness::new().await;
    h.get("/i/hello").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = SystemTime::now();
    h.get("/i/hello").await;
    assert!(
        h.metadata
            .get_entry(key.clone())
            .await
            .unwrap()
            .unwrap()
            .last_used
            < used
    );
    let metadata = Arc::clone(&h.metadata);
    h.stop().await;
    assert!(
        metadata.get_entry(key).await.unwrap().unwrap().last_used >= used,
        "flushed at shutdown"
    );
}

#[tokio::test]
async fn the_memory_cap_evicts_the_index_not_the_cache() {
    // Room for the redb cache, one fetch's buffers and about a dozen index entries.
    let setup = Setup {
        memory: META_CACHE + FETCH_BUFFER + 4096,
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    for n in 0..40 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
    }
    let (entries, bytes, evicted) = h.fetcher.index_stats();
    assert!(bytes <= 4096, "{bytes} index bytes");
    assert!(entries < 40, "{entries} entries");
    assert!(evicted > 0);
    // Evicted entries fall through to the metadata store: still hits.
    for n in 0..40 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
        assert_eq!(h.upstream.count(&format!("/n/{n}")), 1);
    }
    h.stop().await;
}

/// A large body, streamed through the fetcher, the spool and the blob store, keeps resident
/// memory bounded. Measured in a child process, alone.
#[tokio::test]
async fn a_large_streamed_body_keeps_memory_bounded() {
    cachedaddy_conformance::support::run_in_own_process(concat!(
        module_path!(),
        "::large_body_child"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run by a_large_streamed_body_keeps_memory_bounded in its own process"]
async fn large_body_child() {
    const LEN: u64 = 256 << 20;
    const BOUND: u64 = 32 << 20;
    let h = Harness::new().await;
    let (_, before) = cachedaddy_conformance::support::resident_memory().unwrap_or((0, 0));
    for round in ["miss", "hit"] {
        let response = h.send("GET", &format!("/i/data/{LEN}"), &[]).await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let mut hasher = Sha256::new();
        let mut read = 0u64;
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.unwrap().into_data() {
                read += data.len() as u64;
                hasher.update(&data);
            }
        }
        assert_eq!(read, LEN, "{round}");
        assert_eq!(
            Digest::from_bytes(hasher.finalize().into()),
            data_digest(LEN),
            "{round}"
        );
    }
    let (peak, _) = cachedaddy_conformance::support::resident_memory().unwrap_or((0, 0));
    let grown = peak.saturating_sub(before);
    println!("a {LEN}-byte body, missed and hit, grew peak resident memory by {grown} bytes");
    assert!(grown < BOUND, "peak resident memory grew by {grown} bytes");
    assert_eq!(h.upstream.count(&format!("/data/{LEN}")), 1);
    h.stop().await;
}

/// A filesystem store that says it keeps `memory` bytes of upload buffers.
#[derive(Debug)]
struct Buffered {
    inner: Arc<dyn BlobStore>,
    memory: u64,
}

impl BlobStore for Buffered {
    fn put(
        &self,
        digest: Digest,
        size: u64,
        body: cachedaddy_api::ByteStream,
    ) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.put(digest, size, body)
    }
    fn get(
        &self,
        digest: Digest,
        range: cachedaddy_api::ByteRange,
    ) -> cachedaddy_api::BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> cachedaddy_api::BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
    fn memory(&self) -> u64 {
        self.memory
    }
}

#[tokio::test]
async fn the_blob_stores_own_memory_is_set_aside_from_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let blob: Arc<dyn BlobStore> = Arc::new(Buffered {
        inner: Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap()),
        memory: 64 << 20,
    });
    let metadata: Arc<dyn MetadataStore> = Arc::new(
        RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(META_CACHE))
            .await
            .unwrap(),
    );
    let metrics = Metrics::new().unwrap();
    let fetcher = |memory: u64| {
        Fetcher::new(
            Arc::clone(&blob),
            Arc::clone(&metadata),
            Arc::new(InProcessCoordinator::new()),
            &metrics,
            Options {
                spool: dir.path().join("spool"),
                memory,
                set_aside: 0,
                touch_interval: Duration::from_secs(60),
                upstream_roots: None,
            },
        )
    };
    let error = fetcher(META_CACHE + (64 << 20)).unwrap_err();
    assert!(error.contains("upload buffers"), "{error}");
    fetcher(META_CACHE + (64 << 20) + 1).expect("one byte above is enough");
}
