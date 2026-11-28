//! Startup reconciliation: the blob store and the metadata store made to agree again after a
//! crash, in the background while the cache serves (R39: no scan before serving).
//!
//! - **Records whose object is gone.** Every referenced blob, least recently used first, is
//!   looked up with `BlobStore::head`; the missing ones are evicted with every entry referring
//!   to them (reason `missing-blob`), so they are fetched again rather than failing.
//! - **Objects no record names**, left by a crash between `BlobStore::put` and `put_entry`: each
//!   of the 256 two-hex-digit prefixes is listed with `BlobStore::list`, checked against
//!   `known_blobs` and the unknown ones recorded as orphans (`adopt_orphans`), so the sweep
//!   deletes them after the grace period like any other orphan; a commit that refers to one in
//!   the meantime keeps it.
//!
//! The cost is bounded: blobs are looked at in pages of [`PAGE`], with a pause of [`PAUSE`]
//! after each page, and one prefix's listing (about 1/256 of the store) is the most held in
//! memory at once.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{Digest, Result, Victims};
use opentelemetry::KeyValue;

use super::{Inner, next};

/// Blobs looked at between pauses.
const PAGE: usize = 256;

/// The pause after each page, so reconciliation never competes with serving for long.
const PAUSE: Duration = Duration::from_millis(10);

/// What startup reconciliation found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Objects no record named, now recorded as orphans.
    pub strays: u64,
    /// Records whose object was gone, now evicted with their entries.
    pub missing: u64,
}

impl Inner {
    pub(super) async fn reconcile(&self) -> Result<Reconciled> {
        let missing = self.drop_missing().await?;
        let strays = self.adopt_strays().await?;
        Ok(Reconciled { strays, missing })
    }

    /// Evicts every referenced blob whose object is gone.
    async fn drop_missing(&self) -> Result<u64> {
        let mut found = 0;
        let mut page = Vec::with_capacity(PAGE);
        let mut blobs = self.metadata.blobs_by_last_used();
        loop {
            let blob = next(&mut blobs).await.transpose()?;
            let end = blob.is_none();
            if let Some(blob) = blob {
                page.push(blob.digest);
            }
            if page.len() < PAGE && !end {
                continue;
            }
            let mut missing = Vec::new();
            for digest in page.drain(..) {
                if self.blob.head(digest).await?.is_none() {
                    missing.push(digest);
                }
            }
            if !missing.is_empty() {
                found += missing.len() as u64;
                self.evict_missing(missing).await?;
            }
            if end {
                break;
            }
            tokio::time::sleep(PAUSE).await;
        }
        if found > 0 {
            self.metrics
                .reconciled
                .add(found, &[KeyValue::new("result", "missing-blob")]);
        }
        Ok(found)
    }

    async fn evict_missing(&self, missing: Vec<Digest>) -> Result<()> {
        let config = self.config();
        for chunk in missing.chunks(Victims::MAX) {
            let victims = Victims {
                entries: Vec::new(),
                blobs: chunk.to_vec(),
            };
            self.evict(&config, victims, SystemTime::now(), "missing-blob")
                .await?;
        }
        Ok(())
    }

    /// Records as orphans the stored objects no record names.
    async fn adopt_strays(&self) -> Result<u64> {
        let mut adopted = 0;
        let mut since_pause = 0;
        for prefix in 0..=u8::MAX {
            let mut listed = Vec::new();
            {
                let mut list = self.blob.list(format!("{prefix:02x}"));
                while let Some(digest) = next(&mut list).await {
                    listed.push(digest?);
                }
            }
            for chunk in listed.chunks(PAGE) {
                let known = self.metadata.known_blobs(chunk.to_vec()).await?;
                let mut strays = Vec::new();
                for (digest, known) in chunk.iter().zip(known) {
                    if known {
                        continue;
                    }
                    // Gone since it was listed (the sweep deleted it): nothing to adopt.
                    if let Some(size) = self.blob.head(*digest).await? {
                        strays.push((*digest, size));
                    }
                }
                if !strays.is_empty() {
                    adopted += self
                        .metadata
                        .adopt_orphans(strays, SystemTime::now())
                        .await?;
                }
                since_pause += chunk.len();
                if since_pause >= PAGE {
                    since_pause = 0;
                    tokio::time::sleep(PAUSE).await;
                }
            }
        }
        if adopted > 0 {
            self.metrics
                .reconciled
                .add(adopted, &[KeyValue::new("result", "stray-blob")]);
        }
        Ok(adopted)
    }
}
