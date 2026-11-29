//! The metadata store conformance suite against a real PostgreSQL server (in CI and on the test
//! VMs), each case in a schema of its own. Skipped, with a message, where no server is configured
//! (see `cachedaddy_meta_pg::testing`).

use std::sync::Arc;

use cachedaddy_api::{MetadataStore, Result};
use cachedaddy_conformance::metadata::MetadataHarness;
use cachedaddy_meta_pg::PgMetadataStore;
use cachedaddy_meta_pg::testing::{Scratch, skip};

struct Pg {
    scratch: Scratch,
}

impl MetadataHarness for Pg {
    fn skip() -> Option<String> {
        skip()
    }

    fn new() -> impl Future<Output = Self> + Send {
        std::future::ready(Self {
            scratch: Scratch::new(),
        })
    }

    async fn open(&self) -> Result<Arc<dyn MetadataStore>> {
        let store = PgMetadataStore::open(&self.scratch.connection()).await?;
        Ok(Arc::new(store))
    }

    async fn record_newer_version(&self) {
        let store = PgMetadataStore::open(&self.scratch.connection())
            .await
            .unwrap();
        sqlx::query("update meta set value = 999 where name = 'schema'")
            .execute(store.pool())
            .await
            .unwrap();
    }
}

cachedaddy_conformance::metadata_store_tests!(Pg);
