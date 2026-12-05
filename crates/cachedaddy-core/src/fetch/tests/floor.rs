//! A fill the blob store's disk falls below its free-space floor during: its spool stops growing
//! on the disk, and its clients get the rest of the body through memory, whole.

use http_body_util::BodyExt as _;
use hyper::body::Incoming;

use super::{Harness, Reply, data};
use crate::fetch::tail::RELAY;

/// Reads `body` until at least `bytes` more have arrived (all of it if `None`) into `into`.
async fn read_on(body: &mut Incoming, into: &mut Vec<u8>, bytes: Option<usize>) {
    let until = bytes.map(|bytes| into.len() + bytes);
    while until.is_none_or(|until| into.len() < until) {
        let Some(frame) = body.frame().await else {
            return;
        };
        if let Ok(data) = frame.expect("the body is not cut off").into_data() {
            into.extend_from_slice(&data);
        }
    }
}

/// Two clients read a fill's first half from its spool; the disk falls below its floor, and
/// the rest reaches both through memory, whole and right, the fill waiting for the slower
/// beyond what the tail may hold. A client that joins once part of that was passed on and
/// dropped fetches the body uncached. Nothing is stored.
#[tokio::test]
async fn below_the_floor_a_fill_under_way_reaches_every_client_whole() {
    let h = Harness::new().await;
    // Upstream waits at three quarters of the way too, so the fill is still under way when the
    // late client comes, however much the connections' buffers hold.
    let len: u64 = 48 << 20;
    let whole = usize::try_from(len).unwrap();
    let path = format!("/i/gated-twice/{len}");
    let mut first = h.send("GET", &path, &[]).await.into_body();
    let mut second = h.send("GET", &path, &[]).await.into_body();
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let half = whole / 2 - (1 << 20);
    tokio::join!(
        read_on(&mut first, &mut a, Some(half)),
        read_on(&mut second, &mut b, Some(half))
    );
    h.fetcher.eviction_parts().pins.reserved.set_floor(50, true);
    // The fill goes on to three quarters of the way.
    h.upstream.gate.add_permits(1);
    // Both read on past what the tail may hold, so what they passed is dropped.
    let on = whole / 2 + 2 * usize::try_from(RELAY).unwrap() - half;
    tokio::join!(
        read_on(&mut first, &mut a, Some(on)),
        read_on(&mut second, &mut b, Some(on))
    );
    // The late client comes while the fill waits upstream. Then one permit for the fill's last
    // quarter, two for the late client's own fetch, which is read whole while the others wait:
    // it does not wait on the fill.
    let late = h.send("GET", &path, &[]).await;
    h.upstream.gate.add_permits(3);
    let late = Reply::read(late).await;
    assert!(
        late.body.unwrap() == data(len),
        "the late client's, uncached"
    );
    assert_eq!(h.metric("cachedaddy_passed_uncached_total"), 1);
    tokio::join!(
        read_on(&mut first, &mut a, None),
        read_on(&mut second, &mut b, None)
    );
    assert!(a == data(len), "the first client's, whole");
    assert!(b == data(len), "the second client's, whole");
    h.fetcher.idle().await;
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_none(),
        "not stored"
    );
    assert_eq!(h.metric("cachedaddy_writes_abandoned_total"), 1);
    assert_eq!(h.metric("cachedaddy_passed_uncached_total"), 1);
    assert_eq!(
        h.upstream.count(&format!("/gated-twice/{len}")),
        2,
        "the fill, and the late client's own"
    );
    h.stop().await;
}

/// A fill in parts whose disk falls below its floor once its later parts have landed and its
/// first is held at 64 KiB: the parts stop, the rest from the end of the contiguous prefix is
/// asked in one range and relayed to the client in order, whole; nothing is stored.
#[tokio::test]
async fn below_the_floor_a_fill_in_parts_carries_on_in_one_range_through_memory() {
    use super::parts::{SIZE, asked, setup};
    let h = Harness::with(setup()).await;
    let path = format!("/i/ranged/slowfirst/{SIZE}");
    let upstream = format!("/ranged/slowfirst/{SIZE}");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    let mut got = Vec::new();
    read_on(&mut body, &mut got, Some(1)).await;
    for _ in 0..500 {
        if asked(&h, &upstream).len() == 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(asked(&h, &upstream).len(), 5, "the later parts were asked");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    h.fetcher.eviction_parts().pins.reserved.set_floor(50, true);
    // The first part goes on, and finds the disk below its floor.
    h.upstream.gate.add_permits(1);
    read_on(&mut body, &mut got, None).await;
    assert!(got == data(SIZE), "the whole object, in order");
    assert!(
        asked(&h, &upstream).contains(&(64 << 10, SIZE - 1)),
        "the rest in one range: {:?}",
        asked(&h, &upstream)
    );
    h.fetcher.idle().await;
    assert!(
        h.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_none(),
        "not stored"
    );
    assert_eq!(h.metric("cachedaddy_writes_abandoned_total"), 1);
    h.stop().await;
}
