//! A protocol that names a fetch's own object as its checksum document, directly or through
//! another fetch: the core refuses it rather than wait on itself forever.

use std::time::Duration;

use super::{Harness, Reply};

/// How long a request may take before it is taken to wait forever.
const PATIENCE: Duration = Duration::from_secs(10);

async fn get(h: &Harness, path: &str) -> Reply {
    tokio::time::timeout(PATIENCE, h.get(path))
        .await
        .unwrap_or_else(|_| panic!("{path} waited on itself"))
}

#[tokio::test]
async fn an_object_that_is_its_own_checksum_document_is_refused_not_waited_on() {
    let h = Harness::new().await;
    // Named itself; or named a document planned from itself.
    for path in ["/cs/hello", "/cx/hello"] {
        let reply = get(&h, path).await;
        assert_eq!(reply.status, 500, "{path}: {reply:?}");
        // Refused before it was fetched; asked again, refused again.
        assert_eq!(get(&h, path).await.status, 500, "{path}");
    }
    assert_eq!(h.upstream.count("/hello"), 0);
    h.stop().await;
}

#[tokio::test]
async fn two_objects_that_check_each_other_never_wait_on_each_other() {
    let h = Harness::new().await;
    // `ca`'s fetch reads `cb`, whose fetch would read `ca`: the second wait is refused, and
    // `ca` is served without `cb`'s digests.
    let reply = get(&h, "/ca/hello").await;
    assert_eq!(
        (reply.status, reply.text().as_str()),
        (200, "hello world"),
        "{reply:?}"
    );
    // `ca` is stored now, so `cb` reads it as any stored document.
    let reply = get(&h, "/cb/hello").await;
    assert_eq!(
        (reply.status, reply.text().as_str()),
        (200, "hello world"),
        "{reply:?}"
    );
    h.stop().await;
}

/// While admission is closed, misses are served uncached and their checksum documents read
/// uncached beside them: the same objects are refused, or served, as when they are fetched.
#[tokio::test]
async fn served_uncached_an_object_never_waits_on_itself_either() {
    let h = Harness::new().await;
    h.fetcher.eviction_parts().pins.reserved.close();
    for path in ["/cs/hello", "/cx/hello"] {
        let reply = get(&h, path).await;
        assert_eq!(reply.status, 500, "{path}: {reply:?}");
    }
    assert_eq!(
        h.upstream.count("/hello"),
        0,
        "refused before it was fetched"
    );
    // `ca` reads `cb` beside it, uncached, whose read of `ca` is refused: `ca` is served.
    let reply = get(&h, "/ca/hello").await;
    assert_eq!(
        (reply.status, reply.text().as_str()),
        (200, "hello world"),
        "{reply:?}"
    );
    assert_eq!(
        h.metric("cachedaddy_passed_uncached_total"),
        2,
        "`ca`, `cb`"
    );
    h.stop().await;
}
