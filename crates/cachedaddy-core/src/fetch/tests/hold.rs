//! Holds on upstream origins that ask the cache to slow down (429, or 503 with `Retry-After`),
//! and `revalidate_timeout`. The fake upstream's `limited/<status>/<retry-after>` answers that
//! status, and `sluggish` takes 300 ms from its second call on.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cachedaddy_api::HumanDuration;

use super::{Harness, Reply, Setup};

/// The state key of the test upstream's hold.
fn hold_key(h: &Harness) -> String {
    format!("hold/http://127.0.0.1:{}", h.upstream_port)
}

/// The whole seconds a `Retry-After` says.
fn retry_after(reply: &Reply) -> u64 {
    reply
        .header("retry-after")
        .parse()
        .unwrap_or_else(|_| panic!("a Retry-After in seconds: {reply:?}"))
}

#[tokio::test]
async fn a_429_holds_its_origin_and_misses_are_answered_503_with_retry_after() {
    let h = Harness::new().await;
    let limited = h.get("/i/limited/429/30").await;
    assert_eq!(limited.status, 503, "{limited:?}");
    assert!((1..=30).contains(&retry_after(&limited)), "{limited:?}");
    assert_eq!(h.upstream.count("/limited/429/30"), 1);
    // Anything else of that origin is answered at once, without asking it.
    let other = h.get("/i/hello").await;
    assert_eq!(other.status, 503, "{other:?}");
    assert!((1..=30).contains(&retry_after(&other)));
    assert_eq!(h.upstream.count("/hello"), 0);
    assert_eq!(h.get("/i/limited/429/30").await.status, 503);
    assert_eq!(h.upstream.count("/limited/429/30"), 1);
    // Pass-through requests are held too.
    let passed = h.get("/p/echo").await;
    assert_eq!(passed.status, 503, "{passed:?}");
    assert!(passed.header("retry-after").parse::<u64>().is_ok());
    assert_eq!(h.upstream.count("/echo"), 0);
    // So is a request planned from a document of that origin.
    let dependent = h.get("/x/h/pointer/i/hello").await;
    assert_eq!(dependent.status, 503, "{dependent:?}");
    assert!((1..=30).contains(&retry_after(&dependent)));
    assert_eq!(h.upstream.count("/pointer/i/hello"), 0);
    assert_eq!(h.metric("cachedaddy_upstream_holds_total"), 1);
    assert_eq!(h.metric("cachedaddy_held_total"), 5);
    // Shared with replicas through the metadata store.
    let shared = h.metadata.state(hold_key(&h)).await.unwrap();
    assert!(shared.is_some(), "the hold is in the metadata store");
    h.stop().await;
}

#[tokio::test]
async fn a_429_without_retry_after_holds_for_rate_limit_hold_and_a_hold_ends() {
    let mut setup = Setup::default();
    setup.fetch.rate_limit_hold = HumanDuration(Duration::from_millis(600));
    let h = Harness::with(setup).await;
    let limited = h.get("/i/limited/429/-").await;
    assert_eq!(limited.status, 503, "{limited:?}");
    assert_eq!(retry_after(&limited), 1, "600 ms, rounded up");
    assert_eq!(h.get("/i/hello").await.status, 503);
    assert_eq!(h.upstream.count("/hello"), 0);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let after = h.get("/i/hello").await;
    assert_eq!(after.status, 200, "the hold is over: {after:?}");
    assert_eq!(h.upstream.count("/hello"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_held_origin_leaves_stale_copies_served() {
    let h = Harness::new().await;
    assert_eq!(
        h.get("/m/limited/429/30/once").await.text(),
        "before the limit"
    );
    for _ in 0..3 {
        let stale = h.get("/m/limited/429/30/once").await;
        assert_eq!(stale.status, 200, "{stale:?}");
        assert_eq!(stale.text(), "before the limit");
        assert!(stale.header("warning").starts_with("110 "), "{stale:?}");
    }
    // One 429, then nothing more sent while the hold lasts.
    assert_eq!(h.upstream.count("/limited/429/30/once"), 2);
    assert_eq!(h.metric("cachedaddy_stale_total"), 3);
    assert_eq!(h.metric("cachedaddy_held_total"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_503_holds_only_with_retry_after() {
    let h = Harness::new().await;
    // A plain 503 is an ordinary failure.
    assert_eq!(h.get("/i/limited/503/-").await.status, 502);
    assert_eq!(h.get("/i/hello").await.status, 200);
    let busy = h.get("/i/limited/503/2").await;
    assert_eq!(busy.status, 503, "{busy:?}");
    assert!((1..=2).contains(&retry_after(&busy)), "{busy:?}");
    assert_eq!(h.get("/i/echo").await.status, 503);
    assert_eq!(h.upstream.count("/echo"), 0);
    h.stop().await;
}

#[tokio::test]
async fn max_hold_caps_retry_after_and_zero_turns_holds_off() {
    let mut setup = Setup::default();
    setup.fetch.max_hold = HumanDuration(Duration::from_secs(5));
    let h = Harness::with(setup).await;
    let limited = h.get("/i/limited/429/86400").await;
    assert_eq!(limited.status, 503);
    assert!(retry_after(&limited) <= 5, "{limited:?}");
    h.stop().await;

    // A long hold: the cache holds for all of it, clients are told a minute at most.
    let h = Harness::new().await;
    let limited = h.get("/i/limited/429/3600").await;
    assert_eq!(limited.status, 503);
    assert_eq!(retry_after(&limited), 60, "{limited:?}");
    let shared = h.metadata.state(hold_key(&h)).await.unwrap().unwrap();
    let until: u128 = std::str::from_utf8(&shared).unwrap().parse().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    assert!(
        until - now > 3500 * 1_000_000_000,
        "the hold itself is the hour"
    );
    assert_eq!(retry_after(&h.get("/i/hello").await), 60);
    assert_eq!(h.upstream.count("/hello"), 0);
    h.stop().await;

    let mut setup = Setup::default();
    setup.fetch.max_hold = HumanDuration(Duration::ZERO);
    let h = Harness::with(setup).await;
    let limited = h.get("/i/limited/429/30").await;
    assert_eq!(
        limited.status, 502,
        "an upstream's 429 is a failure: {limited:?}"
    );
    assert_eq!(h.get("/i/hello").await.status, 200);
    assert_eq!(h.metric("cachedaddy_upstream_holds_total"), 0);
    assert!(h.metadata.state(hold_key(&h)).await.unwrap().is_none());
    h.stop().await;
}

#[tokio::test]
async fn a_hold_another_replica_shared_is_honoured() {
    let h = Harness::new().await;
    let until = SystemTime::now() + Duration::from_secs(20);
    let nanos = until.duration_since(UNIX_EPOCH).unwrap().as_nanos();
    h.metadata
        .put_state(hold_key(&h), Bytes::from(nanos.to_string()))
        .await
        .unwrap();
    let held = h.get("/i/hello").await;
    assert_eq!(held.status, 503, "{held:?}");
    assert!((1..=20).contains(&retry_after(&held)));
    assert_eq!(h.upstream.count("/hello"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_slow_revalidation_serves_the_stale_copy_and_finishes_behind_it() {
    let mut setup = Setup::default();
    setup.fetch.revalidate_timeout = Some(HumanDuration(Duration::from_millis(100)));
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/m/sluggish").await.text(), "version 1");
    let started = Instant::now();
    let stale = Reply::read(h.send("GET", "/m/sluggish", &[]).await).await;
    let took = started.elapsed();
    assert_eq!(stale.status, 200, "{stale:?}");
    assert_eq!(stale.text(), "version 1");
    assert_eq!(
        stale.header("warning"),
        "110 cachedaddy \"Response is Stale\""
    );
    assert!(
        took < Duration::from_millis(280),
        "served before upstream answered: {took:?}"
    );
    // The revalidation goes on and replaces the entry for the next request.
    h.fetcher.idle().await;
    assert_eq!(h.upstream.count("/sluggish"), 2);
    let next = h.get("/m/sluggish").await;
    assert_eq!(next.text(), "version 2", "{next:?}");
    assert_eq!(h.metric("cachedaddy_revalidate_timeouts_total"), 2);
    h.stop().await;

    // Without it, a request waits for its revalidation.
    let h = Harness::new().await;
    assert_eq!(h.get("/m/sluggish").await.text(), "version 1");
    assert_eq!(h.get("/m/sluggish").await.text(), "version 2");
    assert_eq!(h.metric("cachedaddy_revalidate_timeouts_total"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_slow_revalidation_waits_once_the_stale_copy_is_too_old() {
    let mut setup = Setup::default();
    setup.fetch.revalidate_timeout = Some(HumanDuration(Duration::from_millis(100)));
    setup.fetch.stale_if_error = HumanDuration(Duration::ZERO);
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/m/sluggish").await.text(), "version 1");
    assert_eq!(h.get("/m/sluggish").await.text(), "version 2");
    assert_eq!(h.metric("cachedaddy_revalidate_timeouts_total"), 0);
    h.stop().await;
}
