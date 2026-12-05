//! An upstream's rate-limit fields, a 403 that is a rate limit, request budgets and the
//! `User-Agent` suffix. The fake upstream's `rated/<status>/<family>/<remaining>` says what is
//! left of its limit; the test protocol budgets `/budgeted/...` at two requests an hour.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{Budget, HumanDuration, UpstreamRequest};

use super::{Harness, Reply, Setup, UpstreamState, text};
use crate::body::Body;
use crate::settings::{BudgetSettings, UpstreamSettings};

/// The fake upstream's answers that ask the cache to slow down:
/// - `limited/<status>/<retry-after>`, with no `Retry-After` for `-`; served fresh on the first
///   call of a `limited/<status>/<retry-after>/once`;
/// - `rated/<status>/<family>/<remaining>`, saying what is left of its rate limit with GitHub's
///   fields (`gh`, a reset 30 s on), Docker Hub's (`docker`, no reset), the IETF draft's
///   (`ietf`, 30 s), or none but `Retry-After: 30` (`retry`);
/// - `budgeted/...`, a plain 200 the test protocol budgets ([`budget`]); with
///   `budgeted/docker/<remaining>/...`, carrying Docker Hub's fields for a limit of 100 in 6 h
///   of which `<remaining>` are left (an address allowed more than the anonymous figure).
pub(super) fn answer(state: &UpstreamState, segments: &[&str]) -> http::Response<Body> {
    match segments {
        ["limited", status, after, rest @ ..] => {
            if rest == ["once"] && state.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return text(200, &[("etag", "\"l1\"")], "before the limit");
            }
            let mut fields = vec![];
            if *after != "-" {
                fields.push(("retry-after", *after));
            }
            text(status.parse().unwrap(), &fields, "slow down")
        }
        ["rated", status, family, remaining, ..] => {
            let reset = (SystemTime::now() + Duration::from_secs(30))
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .to_string();
            let docker = format!("{remaining};w=21600");
            let ietf = format!("\"resolvers\";r={remaining};t=30");
            let fields: Vec<(&str, &str)> = match *family {
                "gh" => vec![
                    ("x-ratelimit-remaining", remaining),
                    ("x-ratelimit-reset", &reset),
                ],
                "docker" => vec![("ratelimit-remaining", &docker)],
                "ietf" => vec![("ratelimit", &ietf)],
                _ => vec![("retry-after", "30")],
            };
            text(status.parse().unwrap(), &fields, "rated")
        }
        ["budgeted", "docker", remaining, ..] => {
            let remaining = format!("{remaining};w=21600");
            text(
                200,
                &[
                    ("ratelimit-limit", "100;w=21600"),
                    ("ratelimit-remaining", &remaining),
                ],
                "budgeted",
            )
        }
        ["budgeted", ..] => text(200, &[], "budgeted"),
        _ => text(404, &[], "no such path"),
    }
}

/// The test protocol's budget: two requests an hour to the fake upstream's `/budgeted/...`.
pub(super) fn budget(upstream: &UpstreamRequest) -> Option<Budget> {
    upstream
        .url
        .contains("/budgeted/")
        .then(|| Budget::per("test-budget", 2, Duration::from_hours(1)))
}

/// The whole seconds a `Retry-After` says.
fn retry_after(reply: &Reply) -> u64 {
    reply
        .header("retry-after")
        .parse()
        .unwrap_or_else(|_| panic!("a Retry-After in seconds: {reply:?}"))
}

#[tokio::test]
async fn an_answer_with_nothing_left_is_served_and_holds_its_origin_until_the_reset() {
    for family in ["gh", "ietf"] {
        let h = Harness::new().await;
        let path = format!("/i/rated/200/{family}/0");
        let spent = h.get(&path).await;
        assert_eq!(spent.status, 200, "{family}: the answer stands: {spent:?}");
        assert_eq!(spent.text(), "rated");
        // The next request is not sent: the origin is held until the reset, 30 s on.
        let next = h.get("/i/hello").await;
        assert_eq!(next.status, 503, "{family}: {next:?}");
        assert!((1..=30).contains(&retry_after(&next)), "{next:?}");
        assert_eq!(h.upstream.count("/hello"), 0);
        assert_eq!(
            h.metric_with("cachedaddy_upstream_holds_total", "cause=\"headers\""),
            1
        );
        // Shared with replicas, as any hold.
        let key = format!("hold/http://127.0.0.1:{}", h.upstream_port);
        assert!(h.metadata.state(key).await.unwrap().is_some());
        h.stop().await;
    }
}

#[tokio::test]
async fn requests_left_hold_nothing_and_are_measured() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/rated/200/gh/5").await.status, 200);
    assert_eq!(h.get("/i/hello").await.status, 200);
    assert_eq!(
        h.metric_with(
            "cachedaddy_upstream_rate_limit_remaining",
            "source=\"headers\""
        ),
        5
    );
    assert_eq!(h.metric("cachedaddy_upstream_holds_total"), 0);
    h.stop().await;
}

#[tokio::test]
async fn a_spent_window_without_a_reset_holds_for_rate_limit_hold() {
    let mut setup = Setup::default();
    setup.fetch.rate_limit_hold = HumanDuration(Duration::from_millis(600));
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/i/rated/200/docker/0").await.status, 200);
    let held = h.get("/i/hello").await;
    assert_eq!(held.status, 503, "{held:?}");
    assert_eq!(retry_after(&held), 1, "600 ms, rounded up");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(h.get("/i/hello").await.status, 200, "the hold is over");
    h.stop().await;
}

#[tokio::test]
async fn a_403_that_is_a_rate_limit_holds_and_is_never_remembered_as_a_refusal() {
    // `q/`: the protocol answers a final 403 as a 404 and remembers it.
    for (path, family) in [
        ("/q/rated/403/gh/0", "nothing left"),
        ("/q/rated/403/retry/-", "Retry-After"),
    ] {
        let h = Harness::new().await;
        let limited = h.get(path).await;
        assert_eq!(limited.status, 503, "{family}: {limited:?}");
        assert!((1..=30).contains(&retry_after(&limited)), "{limited:?}");
        assert_eq!(
            h.metric_with("cachedaddy_upstream_holds_total", "cause=\"status\""),
            1,
            "{family}"
        );
        assert_eq!(h.get("/i/hello").await.status, 503, "{family}: held");
        h.stop().await;
    }
    // A 403 with requests left is a refusal, remembered as the protocol answers it.
    let h = Harness::new().await;
    assert_eq!(h.get("/q/rated/403/gh/5").await.status, 404);
    assert_eq!(h.get("/q/rated/403/gh/5").await.status, 404);
    assert_eq!(h.upstream.count("/rated/403/gh/5"), 1, "remembered");
    assert_eq!(h.get("/i/hello").await.status, 200, "not held");
    h.stop().await;
}

fn budgeted(budget: BudgetSettings) -> Setup {
    Setup {
        upstream_timeouts: Some(UpstreamSettings {
            budget: Some(budget),
            ..UpstreamSettings::default()
        }),
        ..Setup::default()
    }
}

#[tokio::test]
async fn a_spent_budget_answers_as_held_and_serves_stale_copies() {
    let h = Harness::with(budgeted(BudgetSettings {
        requests: Some(3),
        window: Some(HumanDuration(Duration::from_hours(1))),
        concurrent: None,
    }))
    .await;
    assert_eq!(h.get("/m/limited/429/30/once").await.status, 200);
    assert_eq!(h.get("/i/hello").await.status, 200);
    assert_eq!(h.get("/i/echo").await.status, 200);
    assert_eq!(
        h.metric_with(
            "cachedaddy_upstream_rate_limit_remaining",
            "source=\"budget\""
        ),
        0
    );
    // Spent: a miss is answered at once, and nothing is sent.
    let miss = h.get("/i/rated/200/gh/9").await;
    assert_eq!(miss.status, 503, "{miss:?}");
    assert!((1..=60).contains(&retry_after(&miss)), "{miss:?}");
    assert_eq!(h.upstream.count("/rated/200/gh/9"), 0);
    // A stale copy is served; hits spend nothing.
    let stale = h.get("/m/limited/429/30/once").await;
    assert_eq!(stale.status, 200, "{stale:?}");
    assert!(stale.header("warning").starts_with("110 "), "{stale:?}");
    assert_eq!(h.get("/i/hello").await.status, 200);
    assert_eq!(h.upstream.count("/limited/429/30/once"), 1);
    assert_eq!(h.metric("cachedaddy_upstream_budget_spent_total"), 2);
    // A budget is no hold: nothing shared.
    let key = format!("hold/http://127.0.0.1:{}", h.upstream_port);
    assert!(h.metadata.state(key).await.unwrap().is_none());
    h.stop().await;
}

#[tokio::test]
async fn a_concurrent_budget_waits_briefly_then_answers_as_held() {
    let mut setup = budgeted(BudgetSettings {
        concurrent: Some(1),
        ..BudgetSettings::default()
    });
    setup.fetch.budget_wait = HumanDuration(Duration::from_millis(100));
    let h = Harness::with(setup).await;
    // `/gated` sends its head, then half its body, and waits: the first request holds the one
    // slot until its body is whole, so the second waits 100 ms for it, then gives up.
    let (first, second) = tokio::join!(h.get("/i/gated/262144"), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Not `get`, which waits for every fetch to end, the first one's included.
        let second = Reply::read(h.send("GET", "/i/delayed/101", &[]).await).await;
        h.upstream.gate.add_permits(1);
        second
    });
    assert_eq!(first.status, 200, "{first:?}");
    assert_eq!(second.status, 503, "{second:?}");
    assert_eq!(retry_after(&second), 1);
    assert_eq!(h.upstream.count("/delayed/101"), 0);
    // The slot came back with the first body.
    assert_eq!(h.get("/i/delayed/102").await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn the_protocols_budget_holds_without_credentials_and_a_table_replaces_it() {
    // The protocol's budget: two an hour, unless the cache's credentials go upstream.
    let mut anonymous = Setup::default();
    anonymous.fetch.headers = BTreeMap::new();
    let h = Harness::with(anonymous).await;
    assert_eq!(h.get("/i/budgeted/1").await.status, 200);
    assert_eq!(h.get("/i/budgeted/2").await.status, 200);
    let spent = h.get("/i/budgeted/3").await;
    assert_eq!(spent.status, 503, "{spent:?}");
    // An hour's wait, told as at most a minute.
    assert_eq!(retry_after(&spent), 60, "{spent:?}");
    assert_eq!(h.upstream.count("/budgeted/3"), 0);
    assert_eq!(h.get("/i/hello").await.status, 200, "only its requests");
    h.stop().await;

    let h = Harness::new().await;
    for i in 1..=3 {
        let path = format!("/i/budgeted/{i}");
        assert_eq!(h.get(&path).await.status, 200, "credentialed: {path}");
    }
    h.stop().await;

    // An empty table sets no budget, the protocol's included.
    let mut off = budgeted(BudgetSettings::default());
    off.fetch.headers = BTreeMap::new();
    let h = Harness::with(off).await;
    for i in 1..=3 {
        let path = format!("/i/budgeted/{i}");
        assert_eq!(h.get(&path).await.status, 200, "no budget: {path}");
    }
    h.stop().await;
}

#[tokio::test]
async fn the_user_agent_carries_the_configured_suffix() {
    let mut setup = Setup::default();
    setup.fetch.user_agent_suffix = "(+mailto:ops@example.org)".to_owned();
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/i/echo").await.status, 200);
    let seen = &h.upstream.seen("/echo")[0].headers;
    assert_eq!(
        seen["user-agent"],
        concat!(
            "cachedaddy/",
            env!("CARGO_PKG_VERSION"),
            " (+mailto:ops@example.org)"
        )
    );
    h.stop().await;
}

#[tokio::test]
async fn the_upstreams_fields_decide_in_place_of_the_protocols_budget() {
    let mut anonymous = Setup::default();
    anonymous.fetch.headers = BTreeMap::new();
    anonymous.fetch.rate_limit_hold = HumanDuration(Duration::from_millis(600));
    let h = Harness::with(anonymous).await;
    // The fields say 500 are left: past the budget's two an hour, every miss is fetched.
    for i in 1..=5 {
        let path = format!("/i/budgeted/docker/500/{i}");
        let reply = h.get(&path).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
    }
    assert_eq!(h.metric("cachedaddy_upstream_budget_spent_total"), 0);
    assert_eq!(
        h.metric_with(
            "cachedaddy_upstream_rate_limit_remaining",
            "source=\"headers\""
        ),
        500
    );
    // Fields that say none is left hold: the answer stands, the next miss is not sent.
    assert_eq!(h.get("/i/budgeted/docker/0/6").await.status, 200);
    let held = h.get("/i/budgeted/docker/500/7").await;
    assert_eq!(held.status, 503, "{held:?}");
    assert!((1..=60).contains(&retry_after(&held)), "{held:?}");
    assert_eq!(h.upstream.count("/budgeted/docker/500/7"), 0);
    // After `rate_limit_hold`, one request asks again, and its fields decide.
    tokio::time::sleep(Duration::from_millis(700)).await;
    for i in 8..=10 {
        let path = format!("/i/budgeted/docker/500/{i}");
        assert_eq!(h.get(&path).await.status, 200, "{path}");
    }
    h.stop().await;
}

#[tokio::test]
async fn a_configured_budget_is_a_ceiling_the_upstreams_fields_never_lift() {
    let h = Harness::with(budgeted(BudgetSettings {
        requests: Some(2),
        window: Some(HumanDuration(Duration::from_hours(1))),
        concurrent: None,
    }))
    .await;
    // The fields say 500 are left, but the operator chose two an hour.
    for i in 1..=2 {
        let path = format!("/i/budgeted/docker/500/{i}");
        assert_eq!(h.get(&path).await.status, 200, "{path}");
    }
    let spent = h.get("/i/budgeted/docker/500/3").await;
    assert_eq!(spent.status, 503, "{spent:?}");
    assert!((1..=60).contains(&retry_after(&spent)), "{spent:?}");
    assert_eq!(h.upstream.count("/budgeted/docker/500/3"), 0);
    assert_eq!(h.metric("cachedaddy_upstream_budget_spent_total"), 1);
    h.stop().await;
}
