//! Timeouts per upstream (`fetch.upstreams`): an upstream's own replace the cache's for its
//! requests, and the rest are inherited.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{Harness, Setup};
use crate::settings::UpstreamTimeouts;

fn ms(n: u64) -> HumanDuration {
    HumanDuration(Duration::from_millis(n))
}

#[tokio::test]
async fn an_upstream_answering_later_than_its_own_response_timeout_is_a_504() {
    // `/delayed` answers after 300 ms: within the cache's 5 s, past the upstream's 100 ms.
    let h = Harness::with(Setup {
        upstream_timeouts: Some(UpstreamTimeouts {
            response_timeout: Some(ms(100)),
            ..UpstreamTimeouts::default()
        }),
        ..Setup::default()
    })
    .await;
    let reply = h.get("/i/delayed/1000").await;
    assert_eq!(reply.status, 504, "{:?}", reply.text());
    assert!(
        reply.text().contains("no response within 100ms"),
        "{}",
        reply.text()
    );
    h.stop().await;

    // Without it, the cache's own.
    let h = Harness::new().await;
    assert_eq!(h.get("/i/delayed/1000").await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_failing_its_own_timeout_fails_over_to_the_next() {
    // `a`: a dead upstream, then the live one. The live one's 100 ms makes it time out, and the
    // dead one's (the cache's) is untouched: the answer is the last upstream's 504.
    let h = Harness::with(Setup {
        upstream_timeouts: Some(UpstreamTimeouts {
            response_timeout: Some(ms(100)),
            ..UpstreamTimeouts::default()
        }),
        ..Setup::default()
    })
    .await;
    assert_eq!(h.get("/a/delayed/1000").await.status, 504);
    assert_eq!(
        h.get("/a/hello").await.status,
        200,
        "a quick answer still is one"
    );
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_body_silent_past_its_own_read_timeout_is_cut() {
    // `/gated` stops halfway until the test lets it go, which it never does here: the
    // upstream's 200 ms cuts it, long before the cache's 60 s.
    let h = Harness::with(Setup {
        upstream_timeouts: Some(UpstreamTimeouts {
            read_timeout: Some(ms(200)),
            ..UpstreamTimeouts::default()
        }),
        ..Setup::default()
    })
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), h.get("/i/gated/1048576"))
        .await
        .expect("cut within the upstream's read timeout, not the cache's");
    assert!(reply.body.is_err(), "an aborted body");
    // Its response timeout was left out: the cache's 5 s, so a 300 ms answer is fine.
    assert_eq!(h.get("/i/delayed/1000").await.status, 200);
    h.stop().await;
}
