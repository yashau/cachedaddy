//! The metadata store's disk full: it refuses to record a fetch, which is served and not stored,
//! counted, and does not wake the evictor (the store may have a disk of its own). A pass whose
//! touches the store cannot write keeps them for the next.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use cachedaddy_api::MetadataStore;

use super::{Gate, Gated, harness_evictor, limits, metric, mins, test_cache};
use crate::fetch::tests::{Harness, Setup};

#[tokio::test]
async fn a_fetch_the_metadata_store_has_no_room_for_is_served_not_stored_and_evicts_nothing() {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let h = Harness::with(Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    })
    .await;
    for n in 1..=3 {
        assert_eq!(h.get(&format!("/i/n/{n}")).await.text(), n.to_string());
    }
    // No limits at all: only a full disk would evict.
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 50), mins(10)).await;
    evictor.spawn();

    gate.metadata_full.store(true, Ordering::SeqCst);
    let reply = h.get("/i/hello").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello world", "the client had its bytes");
    let hello = Harness::key("/i/hello");
    assert!(
        h.metadata.get_entry(hello.clone()).await.unwrap().is_none(),
        "not stored"
    );
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_disk_full_total",
            &[("stage", "metadata")]
        ),
        1
    );
    // A woken evictor evicts within about a second here.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "disk-full")]
        ),
        0,
        "the evictor was woken"
    );
    assert_eq!(h.get("/i/n/1").await.text(), "1", "hits go on");

    gate.metadata_full.store(false, Ordering::SeqCst);
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert!(
        h.metadata.get_entry(hello).await.unwrap().is_some(),
        "stored now"
    );
    evictor.shutdown().await;
    h.stop().await;
}

/// A `304` whose renewal the store could not record is served, and not called `stored`.
#[tokio::test]
async fn a_renewal_the_metadata_store_has_no_room_for_is_not_called_stored() {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let h = Harness::with(Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    })
    .await;
    h.get("/m/refreshed").await;
    gate.metadata_full.store(true, Ordering::SeqCst);
    let unrecorded = h.get("/m/refreshed").await;
    assert_eq!(unrecorded.text(), "the same every time");
    assert_eq!(
        unrecorded.header("cache-status"),
        "cachedaddy; fwd=stale; fwd-status=304"
    );
    gate.metadata_full.store(false, Ordering::SeqCst);
    assert_eq!(
        h.get("/m/refreshed").await.header("cache-status"),
        "cachedaddy; fwd=stale; fwd-status=304; stored"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_pass_that_cannot_write_its_touches_keeps_them_for_the_next() {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let h = Harness::with(Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    })
    .await;
    h.get("/i/hello").await;
    let key = Harness::key("/i/hello");
    tokio::time::sleep(Duration::from_millis(5)).await;
    let used = SystemTime::now();
    // A hit: its touch waits in memory (the harness flushes touches only at shutdown).
    h.get("/i/hello").await;
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 50), mins(10)).await;

    gate.touch_fails.store(true, Ordering::SeqCst);
    assert!(
        evictor.pass().await.is_err(),
        "the pass stops at its touches"
    );
    gate.touch_fails.store(false, Ordering::SeqCst);
    evictor.pass().await.unwrap();
    assert!(
        h.metadata.get_entry(key).await.unwrap().unwrap().last_used >= used,
        "the touch was kept and written by the next pass"
    );
    h.stop().await;
}
