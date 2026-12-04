//! Through the fetcher: what is in use is kept (a fetch in flight, a client streaming), and an
//! evicted entry leaves the hot index.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::TokioIo;

use super::{data_of, eventually, harness_evictor, limits, mins, test_cache};
use crate::evict::Pass;
use crate::fetch::tests::{Harness, read_some};
use crate::hashing::HashedKey;

#[tokio::test]
async fn an_evicted_entry_leaves_the_hot_index() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let k = Harness::key("/i/hello");
    assert!(h.fetcher.indexed(&HashedKey::new(k.clone())));
    let evictor =
        harness_evictor(&h, &limits(test_cache(None, None), Some(1), 100), mins(10)).await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1);
    assert!(
        !h.fetcher.indexed(&HashedKey::new(k.clone())),
        "no index entry outlives its eviction"
    );
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "fetched again");
    h.stop().await;
}

#[tokio::test]
async fn an_entry_whose_fetch_is_in_flight_is_kept() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/m/gated/{len}/inflight");
    h.upstream.gate.add_permits(1);
    assert_eq!(h.get(&path).await.body.unwrap(), data_of(len));
    // Stale at once (a TTL of zero): this request revalidates, and its fetch waits upstream.
    let revalidating = h.send("GET", &path, &[]).await;
    let mut body = revalidating.into_body();
    read_some(&mut body, 1).await;

    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    let evictor = harness_evictor(&h, &idle, Duration::ZERO).await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "its fetch is in flight"
    );
    let k = Harness::key(&path);
    assert!(h.metadata.get_entry(k.clone()).await.unwrap().is_some());

    h.upstream.gate.add_permits(1);
    while let Some(frame) = body.frame().await {
        frame.unwrap();
    }
    h.fetcher.idle().await;
    assert_eq!(evictor.pass().await.unwrap().evicted, 1, "then it goes");
    assert!(h.metadata.get_entry(k).await.unwrap().is_none());
    h.stop().await;
}

#[tokio::test]
async fn a_client_streaming_an_entry_keeps_it_and_its_blob() {
    let h = Harness::new().await;
    let len: u64 = 16 << 20;
    let path = format!("/i/data/{len}");
    assert_eq!(h.get(&path).await.body.unwrap().len() as u64, len);
    let digest = crate::fetch::tests::data_digest(len);

    // A client with a small receive buffer, so most of the body is still to send while it
    // waits.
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
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut received = read_some(&mut body, 1).await;

    let budget = limits(test_cache(None, None), Some(1), 100);
    let evictor = harness_evictor(&h, &budget, Duration::ZERO).await;
    assert_eq!(evictor.pass().await.unwrap(), Pass::default(), "in use");
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(len));

    while let Some(frame) = body.frame().await {
        received += frame.unwrap().into_data().map_or(0, |d| d.len());
    }
    assert_eq!(received as u64, len, "the whole body");
    eventually(async || evictor.pass().await.unwrap().evicted == 1).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert_eq!(h.blob.head(digest).await.unwrap(), None);
    h.stop().await;
}
