//! What the store keeps besides entries: state documents, and the schema version it checks on
//! open.

use std::sync::Arc;

use cachedaddy_api::MetadataStore;

use super::{MetadataHarness, blob, blobs, cache_size, entry, get, key, open, put};

/// State documents: absent until put, read back byte for byte (empty and binary values too),
/// replaced whole, independent of each other and of entries, kept across a close and an open,
/// and concurrent puts of one key leave one of the values whole.
pub async fn state_documents<H: MetadataHarness>() {
    use cachedaddy_api::Bytes;

    let harness = H::new().await;
    let store = open(&harness).await;
    let read = |store: Arc<dyn MetadataStore>, key: &str| {
        let key = key.to_owned();
        async move { store.state(key).await.unwrap() }
    };
    assert_eq!(read(Arc::clone(&store), "acme/account").await, None);
    let binary = Bytes::from((0..=255_u8).collect::<Vec<_>>());
    store
        .put_state("acme/account".to_owned(), binary.clone())
        .await
        .unwrap();
    store
        .put_state("acme/empty".to_owned(), Bytes::new())
        .await
        .unwrap();
    assert_eq!(read(Arc::clone(&store), "acme/account").await, Some(binary));
    assert_eq!(
        read(Arc::clone(&store), "acme/empty").await,
        Some(Bytes::new())
    );
    assert_eq!(read(Arc::clone(&store), "acme/accoun").await, None);
    store
        .put_state("acme/account".to_owned(), Bytes::from_static(b"second"))
        .await
        .unwrap();
    assert_eq!(
        read(Arc::clone(&store), "acme/account").await,
        Some(Bytes::from_static(b"second"))
    );
    // State is not an entry: no cache sees it, and it costs no storage.
    assert_eq!(store.total_size().await.unwrap(), 0);
    assert_eq!(blobs(&*store).await, []);

    let values: Vec<Bytes> = (0..16_u8).map(|i| Bytes::from(vec![i; 4096])).collect();
    let mut puts = Vec::new();
    for value in &values {
        let (store, value) = (Arc::clone(&store), value.clone());
        puts.push(tokio::spawn(async move {
            store.put_state("acme/raced".to_owned(), value).await
        }));
    }
    for put in puts {
        put.await.unwrap().unwrap();
    }
    let raced = read(Arc::clone(&store), "acme/raced").await.unwrap();
    assert!(values.contains(&raced), "a raced value came back mixed");
    drop(store);

    let store = open(&harness).await;
    assert_eq!(
        read(Arc::clone(&store), "acme/account").await,
        Some(Bytes::from_static(b"second"))
    );
}

/// The store keeps its data across a close and an open, records its schema version, and refuses
/// to open a store whose recorded version is newer than this build's, saying so (R49).
pub async fn schema_version_checked_on_open<H: MetadataHarness>() {
    let harness = H::new().await;
    let k = key("npm", "k");
    let kept = entry(blob(1), 100, 1);
    let store = open(&harness).await;
    put(&*store, &k, kept.clone()).await;
    drop(store);

    let store = open(&harness).await;
    assert_eq!(get(&*store, &k).await, Some(kept));
    assert_eq!(cache_size(&*store, "npm").await, 100);
    drop(store);

    harness.record_newer_version().await;
    match harness.open().await {
        Ok(store) => panic!("a store of a newer schema version opened: {store:?}"),
        Err(error) => assert!(
            error.to_string().contains("version"),
            "the refusal does not name the version: {error}"
        ),
    }
}
