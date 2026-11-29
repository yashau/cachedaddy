//! The blob store conformance suite against a real S3-compatible server (`RustFS` in CI and on
//! the test VMs), each case under a key prefix of its own. Skipped, with a message, where no
//! server is configured (see `common`).

mod common;

use std::sync::Arc;

use cachedaddy_api::BlobStore;
use cachedaddy_blob_s3::S3BlobStore;
use cachedaddy_conformance::blob::BlobHarness;

struct S3 {
    store: Arc<dyn BlobStore>,
    // Dropped after the store: fields drop in declaration order.
    _scratch: common::Scratch,
}

impl BlobHarness for S3 {
    fn new() -> impl Future<Output = Self> + Send {
        let scratch = common::Scratch::new();
        let store = S3BlobStore::open(&scratch.config()).unwrap();
        std::future::ready(Self {
            store: Arc::new(store),
            _scratch: scratch,
        })
    }

    fn store(&self) -> Arc<dyn BlobStore> {
        Arc::clone(&self.store)
    }

    fn skip() -> Option<String> {
        common::skip()
    }
}

cachedaddy_conformance::blob_store_tests!(S3);
