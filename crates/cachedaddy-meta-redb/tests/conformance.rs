//! The metadata store conformance suite against the redb store, in a temporary directory.

use std::path::PathBuf;
use std::sync::Arc;

use cachedaddy_api::{ByteSize, MetadataStore, Result};
use cachedaddy_conformance::metadata::MetadataHarness;
use cachedaddy_meta_redb::RedbMetadataStore;
use redb::{Database, TableDefinition};
use tempfile::TempDir;

struct Redb {
    dir: TempDir,
}

impl Redb {
    fn path(&self) -> PathBuf {
        self.dir.path().join("metadata.redb")
    }
}

impl MetadataHarness for Redb {
    fn new() -> impl Future<Output = Self> + Send {
        std::future::ready(Self {
            dir: tempfile::tempdir().unwrap(),
        })
    }

    async fn open(&self) -> Result<Arc<dyn MetadataStore>> {
        let store = RedbMetadataStore::open(self.path(), ByteSize(4 << 20)).await?;
        Ok(Arc::new(store))
    }

    async fn record_newer_version(&self) {
        let path = self.path();
        tokio::task::spawn_blocking(move || {
            // The `meta` table, as every schema version lays it out.
            let meta: TableDefinition<&str, u64> = TableDefinition::new("meta");
            let db = Database::open(path).unwrap();
            let txn = db.begin_write().unwrap();
            txn.open_table(meta).unwrap().insert("schema", 999).unwrap();
            txn.commit().unwrap();
        })
        .await
        .unwrap();
    }
}

cachedaddy_conformance::metadata_store_tests!(Redb);
