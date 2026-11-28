//! The blob store conformance suite against the filesystem store, in a temporary directory.

use std::sync::Arc;

use cachedaddy_api::BlobStore;
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_conformance::blob::BlobHarness;
use tempfile::TempDir;

struct Fs {
    store: Arc<dyn BlobStore>,
    // Dropped after the store: fields drop in declaration order.
    _dir: TempDir,
}

impl BlobHarness for Fs {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::open(dir.path().join("blobs")).await.unwrap();
        Self {
            store: Arc::new(store),
            _dir: dir,
        }
    }

    fn store(&self) -> Arc<dyn BlobStore> {
        Arc::clone(&self.store)
    }
}

cachedaddy_conformance::blob_store_tests!(Fs);
