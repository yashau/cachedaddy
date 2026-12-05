//! Credentials: a client's authorization forwarded only where a protocol says (and the
//! forwarded call's 429s and failures), the cache's own credentials, and the bearer token flow.

use std::sync::Arc;

use super::{Harness, Setup};

#[tokio::test]
async fn a_protocol_may_forward_the_clients_authorization_to_its_own_origin_only() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    assert_eq!(h.get_with("/f/echo", &job).await.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[0].headers["authorization"],
        "Bearer job-token",
        "the client's own, in place of the cache's"
    );
    // Not to another origin it is redirected to.
    assert_eq!(
        h.get_with("/f/away-allowed", &job).await.text(),
        "hello world"
    );
    let landed = h.upstream.seen("/hello");
    assert!(!landed[0].headers.contains_key("authorization"));
    // And never for a protocol that does not ask.
    assert_eq!(h.get_with("/p/echo", &job).await.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[1].headers["authorization"],
        "Basic dXNlcjpwYXNz"
    );
    h.stop().await;
}

/// Allows every credential, as `client`.
#[derive(Debug)]
struct AnyCredential;

impl cachedaddy_api::AuthScheme for AnyCredential {
    fn authenticate<'a>(
        &'a self,
        _: &'a cachedaddy_api::Credential,
    ) -> cachedaddy_api::BoxFuture<'a, cachedaddy_api::AuthDecision> {
        Box::pin(async {
            cachedaddy_api::AuthDecision::Allow(cachedaddy_api::Principal::configured("client"))
        })
    }
}

#[tokio::test]
async fn a_forwarded_429_is_passed_back_and_holds_no_one() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    // A 429 answered to one job's credential is that job's: passed back as it is, with its
    // `Retry-After`, and the next forwarded call is sent again.
    for n in 1..=2 {
        let limited = h.get_with("/f/limited/429/30", &job).await;
        assert_eq!(limited.status, 429, "{limited:?}");
        assert_eq!(limited.header("retry-after"), "30");
        assert_eq!(limited.text(), "slow down", "the upstream's own answer");
        assert_eq!(h.upstream.count("/limited/429/30"), n);
    }
    assert_eq!(h.metric("cachedaddy_upstream_holds_total"), 0);
    // A hold another request started on the origin does not stop a forwarded call either.
    assert_eq!(h.get("/i/limited/429/60").await.status, 503);
    assert_eq!(h.get("/i/echo").await.status, 503, "the origin is held");
    let forwarded = h.get_with("/f/echo", &job).await;
    assert_eq!(forwarded.status, 200, "{forwarded:?}");
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"answered\""),
        3
    );
    h.stop().await;
}

#[tokio::test]
async fn a_forwarded_call_to_an_unreachable_upstream_fails_fast_and_says_why() {
    let h = Harness::new().await;
    let job = [("authorization", "Bearer job-token")];
    // The first call waits on the upstream, and is told why in the protocol's own words.
    let first = h.get_with("/f/dead/twirp/x", &job).await;
    assert_eq!(first.status, 502, "{first:?}");
    assert_eq!(first.header("content-type"), "application/json");
    assert!(first.text().contains("bad gateway"), "{}", first.text());
    // The next ones, within the cache's connect timeout, are answered at once: 503, with when to
    // come back.
    for _ in 0..3 {
        let fast = h.get_with("/f/dead/twirp/y", &job).await;
        assert_eq!(fast.status, 503, "{fast:?}");
        assert_eq!(fast.header("content-type"), "application/json");
        assert!(
            fast.text().contains("could not be reached a moment ago"),
            "{}",
            fast.text()
        );
        let after: u64 = fast.header("retry-after").parse().unwrap();
        assert!((1..=2).contains(&after), "{after}");
    }
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"unreachable\""),
        1
    );
    assert_eq!(
        h.metric_with("cachedaddy_forwarded_total", "result=\"failed_fast\""),
        3
    );
    // Other origins are not affected, and a request that forwards nothing is not either.
    assert_eq!(h.get_with("/f/echo", &job).await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn a_cache_with_auth_never_forwards_the_clients_authorization() {
    let h = Harness::with(Setup {
        auth: vec![("any".to_owned(), Arc::new(AnyCredential))],
        ..Setup::default()
    })
    .await;
    // On a cache with auth schemes, `Authorization` is this cache's credential: even a protocol
    // that forwards it (the Actions cache's artifact calls) sends the cache's own instead.
    let reply = h
        .get_with("/f/echo", &[("authorization", "Bearer cache-credential")])
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        h.upstream.seen("/echo")[0].headers["authorization"],
        "Basic dXNlcjpwYXNz"
    );
    h.stop().await;
}

#[tokio::test]
async fn the_cache_credentials_go_only_where_the_protocol_says() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/echo").await.status, 200);
    assert_eq!(h.get("/i/uncredited/echo").await.status, 200);
    let credited = &h.upstream.seen("/echo")[0].headers;
    assert_eq!(credited["authorization"], "Basic dXNlcjpwYXNz");
    let uncredited = &h.upstream.seen("/uncredited/echo")[0].headers;
    assert!(
        !uncredited.contains_key("authorization"),
        "the cache's credentials went to an upstream they do not belong to"
    );
    h.stop().await;
}

#[tokio::test]
async fn client_credentials_cookies_and_forwarding_never_go_upstream() {
    let h = Harness::new().await;
    let reply = h
        .get_with(
            "/i/echo",
            &[
                ("authorization", "Bearer client-secret"),
                ("cookie", "session=client-cookie"),
                ("proxy-authorization", "Basic client-proxy"),
                ("x-forwarded-for", "198.51.100.7"),
                ("x-forwarded-host", "client.example"),
                ("forwarded", "for=198.51.100.7"),
                ("via", "1.1 client-proxy"),
                ("x-real-ip", "198.51.100.7"),
                ("user-agent", "client-agent"),
                ("accept-encoding", "gzip"),
                ("range", "bytes=0-1"),
                ("accept", "text/plain"),
            ],
        )
        .await;
    assert_eq!(
        reply.status, 206,
        "the client's range is served from the cache"
    );
    let seen = &h.upstream.seen("/echo")[0].headers;
    let all = format!("{seen:?}");
    for leaked in [
        "client-secret",
        "client-cookie",
        "client-proxy",
        "198.51.100.7",
        "client.example",
        "client-agent",
    ] {
        assert!(!all.contains(leaked), "{leaked} went upstream: {all}");
    }
    for name in [
        "cookie",
        "forwarded",
        "via",
        "x-forwarded-for",
        "x-real-ip",
        "range",
    ] {
        assert!(!seen.contains_key(name), "{name} went upstream");
    }
    assert_eq!(
        seen["authorization"], "Basic dXNlcjpwYXNz",
        "the cache's own credentials"
    );
    assert!(
        seen["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("cachedaddy/")
    );
    assert_eq!(seen["accept-encoding"], "identity");
    assert_eq!(seen["accept"], "text/plain", "other fields pass");
    h.stop().await;
}

#[tokio::test]
async fn a_bearer_challenge_is_answered_with_the_protocols_token_flow() {
    let h = Harness::new().await;
    let reply = h.get("/i/protected/a").await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(reply.text(), "secret");
    let token = h.upstream.seen("/token?scope=repo:pull");
    assert_eq!(token.len(), 1);
    assert_eq!(token[0].headers["authorization"], "Basic dXNlcjpwYXNz");
    let tries = h.upstream.seen("/protected/a");
    assert_eq!(tries.len(), 2);
    assert_eq!(tries[1].headers["authorization"], "Bearer tok123");
    // Another object under the same challenge reuses the token.
    assert_eq!(h.get("/i/protected/b").await.text(), "secret");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_token_held_for_a_scope_is_tried_before_any_challenge() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/scoped/a").await.text(), "secret");
    assert_eq!(
        h.upstream.count("/scoped/a"),
        2,
        "the first meets the challenge"
    );
    assert_eq!(h.get("/i/scoped/b").await.text(), "secret");
    let tries = h.upstream.seen("/scoped/b");
    assert_eq!(
        tries.len(),
        1,
        "no 401 round trip: the held token goes first"
    );
    assert_eq!(tries[0].headers["authorization"], "Bearer tok123");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);

    // Refused (revoked), the held token is dropped and the challenge answered afresh.
    h.upstream
        .revoked
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(h.get("/i/scoped/c").await.text(), "secret");
    let tries = h.upstream.seen("/scoped/c");
    assert_eq!(tries.len(), 2, "the held token's 401 is the challenge");
    assert_eq!(tries[0].headers["authorization"], "Bearer tok123");
    assert_eq!(tries[1].headers["authorization"], "Bearer tok999");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 2);
    // The new one is held in its place.
    assert_eq!(h.get("/i/scoped/d").await.text(), "secret");
    assert_eq!(h.upstream.count("/scoped/d"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_token_request_carries_the_protocols_own_credentials() {
    let mut setup = Setup::default();
    // No cache-wide credentials: only the protocol's reach the token endpoint.
    setup.fetch.headers.clear();
    let h = Harness::with(setup).await;
    let reply = h.get("/i/own/a").await;
    assert_eq!(reply.text(), "secret", "{reply:?}");
    let token = h.upstream.seen("/token-own?scope=repo:pull");
    assert_eq!(token.len(), 1);
    assert_eq!(token[0].headers["authorization"], "Basic dXNlcjpwYXNz");
    let tries = h.upstream.seen("/own/a");
    assert!(
        tries[0].headers.get("authorization").is_none(),
        "the token's credentials go to the token endpoint only"
    );
    h.stop().await;
}

/// Requests needing one token share one fetch of it, and once an origin's challenge is known a
/// new repository's first requests fetch their token before they are sent, with no `401` round
/// trip: one token request per repository, one upstream request per object.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_share_one_token_fetch_and_skip_a_known_challenge() {
    let h = Arc::new(Harness::new().await);
    let together = |paths: Vec<String>| {
        let h = Arc::clone(&h);
        async move {
            let clients: Vec<_> = paths
                .into_iter()
                .map(|path| {
                    let h = Arc::clone(&h);
                    tokio::spawn(async move { h.get(&path).await })
                })
                .collect();
            for client in clients {
                let reply = client.await.unwrap();
                assert_eq!(reply.status, 200, "{reply:?}");
            }
        }
    };
    // A cold origin: every object meets the challenge, and they share one token fetch.
    together((0..16).map(|i| format!("/i/repo/a/{i}")).collect()).await;
    assert_eq!(h.upstream.count("/token-repo?scope=repo:a:pull"), 1);
    for i in 0..16 {
        assert_eq!(
            h.upstream.count(&format!("/repo/a/{i}")),
            2,
            "a 401, then the object"
        );
    }
    // The origin's challenge is known: eight new repositories, four objects each, at once.
    let names = ["b", "c", "d", "e", "f", "g", "h", "k"];
    together(
        names
            .iter()
            .flat_map(|name| (0..4).map(move |i| format!("/i/repo/{name}/{i}")))
            .collect(),
    )
    .await;
    for name in names {
        assert_eq!(
            h.upstream
                .count(&format!("/token-repo?scope=repo:{name}:pull")),
            1,
            "{name}: one token fetch"
        );
        for i in 0..4 {
            let tries = h.upstream.seen(&format!("/repo/{name}/{i}"));
            assert_eq!(tries.len(), 1, "{name}/{i}: no 401 round trip");
            assert_eq!(
                tries[0].headers["authorization"],
                format!("Bearer tok-{name}").as_str()
            );
        }
    }
    Arc::into_inner(h).unwrap().stop().await;
}
