//! Purges through the admin API: a prefix, its variants and remembered 404s go, and nothing
//! else; an entry a client is streaming is waited for.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::TokioIo;

use super::{Ops, harness_evictor, limits, metric, mins, name, post_admin, test_cache};
use crate::evict::Evictor;
use crate::fetch::tests::{Harness, Setup, read_some};
use crate::hashing::HashedKey;

/// A harness whose admin listener takes `ops-token`, and an evictor whose purger it has.
async fn purging() -> (Harness, Evictor) {
    let h = Harness::with(Setup {
        admin_auth: vec![Arc::new(Ops)],
        ..Setup::default()
    })
    .await;
    let evictor = harness_evictor(&h, &limits(test_cache(None, None), None, 95), mins(10)).await;
    h.server().set_purger(evictor.purger());
    (h, evictor)
}

#[tokio::test]
async fn a_purge_drops_a_prefix_its_variants_and_remembered_404s_and_nothing_else() {
    let (h, _evictor) = purging().await;
    for path in ["/i/hello", "/i/echo", "/h/changing"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.upstream.count("/missing"), 1, "remembered");
    assert!(
        h.fetcher
            .indexed(&HashedKey::new(Harness::key("/i/hello").clone()))
    );

    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=i/").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"cache": "test", "prefix": "i/", "purged": 2, "in_use": 0})
    );
    for path in ["/i/hello", "/i/echo"] {
        let k = Harness::key(path);
        assert!(
            h.metadata.get_entry(k.clone()).await.unwrap().is_none(),
            "{path}"
        );
        assert!(
            !h.fetcher.indexed(&HashedKey::new(k.clone())),
            "{path} left the hot index"
        );
    }
    assert!(
        h.metadata
            .get_entry(Harness::key("/h/changing"))
            .await
            .unwrap()
            .is_some(),
        "another prefix is kept"
    );
    assert_eq!(
        metric(
            &h.metrics,
            "cachedaddy_evictions_total",
            &[("reason", "purge")]
        ),
        2
    );
    // The next requests go upstream again: the objects, and the 404.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.upstream.count("/missing"), 2);
    assert_eq!(
        h.get("/h/changing").await.text(),
        "version 1",
        "still cached"
    );

    // An empty prefix is the whole cache; an unknown cache is 404.
    let (status, body) = post_admin(&h, "/purge?cache=test&prefix=").await;
    assert_eq!(
        (status, &body["purged"]),
        (200, &serde_json::json!(2)),
        "{body}"
    );
    let (status, body) = post_admin(&h, "/purge?cache=nope&prefix=").await;
    assert_eq!(status, 404, "{body}");
    h.stop().await;
}

#[tokio::test]
async fn a_purge_waits_for_an_entry_a_client_is_streaming() {
    let (h, evictor) = purging().await;
    let len: u64 = 16 << 20;
    let path = format!("/i/data/{len}");
    assert_eq!(h.get(&path).await.body.unwrap().len() as u64, len);
    // A slow reader: most of the body is still to send while the purge waits.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 << 10).unwrap();
    let stream = socket.connect(h.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(&path)
        .header("host", "cache.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let mut body = sender.send_request(request).await.unwrap().into_body();
    let mut received = read_some(&mut body, 1).await;

    let purge = tokio::spawn({
        let purger = evictor.purger();
        async move { purger.purge(&name("test"), "i/data/").await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!purge.is_finished(), "it waits while the entry streams");
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_some(),
        "kept while in use"
    );
    while let Some(frame) = body.frame().await {
        received += frame.unwrap().into_data().map_or(0, |d| d.len());
    }
    assert_eq!(received as u64, len, "the whole body");
    let done = purge.await.unwrap();
    assert_eq!((done.purged, done.in_use), (1, 0));
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_none()
    );
    h.stop().await;
}
