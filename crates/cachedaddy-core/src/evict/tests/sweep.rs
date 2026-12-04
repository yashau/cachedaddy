//! The sweep and reconciliation: orphans deleted after their grace while unreferenced, stray
//! blobs adopted, and entries whose blob is gone dropped.

use std::time::{Duration, SystemTime};

use cachedaddy_api::Victims;
use cachedaddy_conformance::support::{body_of, data, sha256};

use super::{Store, key, limits, metric, mins};
use crate::evict::Reconciled;

#[tokio::test]
async fn orphans_are_deleted_after_the_grace_only_while_unreferenced() {
    let s = Store::new().await;
    let old = s.put("a", "old", 1, 100, mins(1)).await;
    let recent = s.put("a", "recent", 2, 100, mins(1)).await;
    let back = s.put("a", "back", 3, 100, mins(1)).await;
    let now = SystemTime::now();
    let evict = |k: &str, at: SystemTime| {
        s.metadata.evict(
            Victims {
                entries: vec![key("a", k)],
                blobs: Vec::new(),
            },
            at,
        )
    };
    evict("old", now - mins(120)).await.unwrap();
    evict("recent", now - mins(10)).await.unwrap();
    evict("back", now - mins(120)).await.unwrap();
    s.entry("b", "back", back, 100, mins(0)).await;

    let evictor = s.evictor(&limits(Vec::new(), None, 95), mins(60)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(s.blob.head(old).await.unwrap(), None, "past the grace");
    assert_eq!(s.metadata.known_blobs(vec![old]).await.unwrap(), [false]);
    assert_eq!(s.blob.head(recent).await.unwrap(), Some(100), "within it");
    assert_eq!(
        s.blob.head(back).await.unwrap(),
        Some(100),
        "referred to again"
    );
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 100);
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_deleted_total", &[]),
        1
    );
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_pending_bytes", &[]),
        100
    );
}

#[tokio::test]
async fn reconciliation_adopts_stray_blobs_and_drops_entries_whose_blob_is_gone() {
    let s = Store::new().await;
    let kept = s.put("a", "kept", 1, 100, mins(1)).await;
    // A crash between put and put_entry left this object with no record.
    let bytes = data(300, 2);
    let stray = sha256(&bytes);
    s.blob.put(stray, 300, body_of(&bytes, 1024)).await.unwrap();
    // And this entry's object is gone.
    let missing = sha256(b"gone");
    s.entry("a", "lost", missing, 4, mins(1)).await;
    s.entry("b", "lost", missing, 4, mins(1)).await;

    let evictor = s
        .evictor(&limits(Vec::new(), None, 95), Duration::ZERO)
        .await;
    assert_eq!(
        evictor.reconcile().await.unwrap(),
        Reconciled {
            strays: 1,
            missing: 1
        }
    );
    assert_eq!(s.keys("a").await, ["kept"]);
    assert_eq!(s.keys("b").await, Vec::<String>::new());
    assert_eq!(
        s.metadata.known_blobs(vec![stray, kept]).await.unwrap(),
        [true, true]
    );
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 300 + 4);
    assert_eq!(
        s.evictions("a", "missing-blob") + s.evictions("b", "missing-blob"),
        2
    );
    for result in ["stray-blob", "missing-blob"] {
        assert_eq!(
            metric(
                &s.metrics,
                "cachedaddy_reconciled_total",
                &[("result", result)]
            ),
            1,
            "{result}"
        );
    }
    assert_eq!(
        evictor.reconcile().await.unwrap(),
        Reconciled::default(),
        "nothing more to find"
    );

    // The stray is an orphan now: the sweep deletes it once its grace is over.
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 2);
    assert_eq!(s.blob.head(stray).await.unwrap(), None);
    assert_eq!(s.blob.head(kept).await.unwrap(), Some(100));
}
