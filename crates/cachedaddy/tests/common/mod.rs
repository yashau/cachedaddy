//! What the in-process tests share.

use cachedaddy_api::{CacheName, MetadataStore};
use cachedaddy_core::{Fetcher, Handler as _};

/// The keys of the entries `cache` holds once every fetch has finished: committed, refused or
/// failed. A client has its answer before the fetch records its entry, and the codings derived
/// from a document and the alias under its digest are written after that; a fetch leaves the
/// fetcher only once all of it is done. So this waits for that work itself, not for a quiet
/// spell or a timer a loaded runner can outlast, and what it counts stays until the next
/// request: an entry missing here was never stored.
pub async fn settled_keys(
    fetcher: &Fetcher,
    metadata: &dyn MetadataStore,
    cache: &str,
) -> Vec<String> {
    fetcher.idle().await;
    let mut listing = metadata.entries_by_last_used(CacheName::new(cache).unwrap());
    let mut keys = Vec::new();
    while let Some(entry) = std::future::poll_fn(|cx| listing.as_mut().poll_next(cx)).await {
        keys.push(entry.unwrap().key.key.as_str().to_owned());
    }
    keys
}
