//! An upstream's answers other than a plain 200: its 404s and 410s remembered, redirects
//! followed within the hop limit and the allowlist (and to no private address unless allowed),
//! the protocol's fields carried across them, 405s, final 401s and 403s, and the other 4xx
//! passed on.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{EXPLAINED, Harness, Reply, Setup};

#[tokio::test]
async fn an_upstream_404s_own_body_reaches_the_client_and_is_remembered() {
    let h = Harness::new().await;
    // `j` words the core's errors as JSON: an upstream's own answer is left alone.
    for path in ["/i/explained", "/j/explained", "/g/explained-gzip"] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(reply.text(), EXPLAINED, "{path} {result}");
            assert_eq!(
                reply.header("content-type"),
                "text/plain; charset=UTF-8",
                "{path} {result}"
            );
            assert_eq!(reply.header("content-encoding"), "", "{path} {result}");
        }
    }
    assert_eq!(h.upstream.count("/explained"), 2);
    assert_eq!(h.upstream.count("/explained-gzip"), 1);
    let head = Reply::read(h.send("HEAD", "/i/explained", &[]).await).await;
    assert_eq!((head.status, head.text()), (404, String::new()));
    // A page rather than an explanation, or nothing at all: the core's own words.
    for path in ["/i/explained-at-length", "/i/unexplained"] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(reply.header("content-type"), "text/plain; charset=utf-8");
            assert!(reply.text().starts_with("not found"), "{path} {result}");
        }
    }
    h.stop().await;
}

#[tokio::test]
async fn upstream_404s_and_410s_are_remembered() {
    let h = Harness::new().await;
    for _ in 0..3 {
        assert_eq!(h.get("/i/missing").await.status, 404);
        assert_eq!(h.get("/i/gone").await.status, 410);
    }
    assert_eq!(h.upstream.count("/missing"), 1);
    assert_eq!(h.upstream.count("/gone"), 1);
    assert_eq!(h.metric("cachedaddy_negative_hits_total"), 4);
    let stats = h.metrics.stats.totals("test");
    assert_eq!(
        (stats.upstream_requests, stats.upstream_not_found),
        (2, 2),
        "each answer counted once, the remembered ones not again"
    );
    h.stop().await;

    let mut setup = Setup::default();
    setup.fetch.negative_ttl = Some(HumanDuration(Duration::ZERO));
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(h.get("/i/missing").await.status, 404);
    assert_eq!(
        h.upstream.count("/missing"),
        2,
        "a zero TTL remembers nothing"
    );
    assert_eq!(
        h.metrics.stats.totals("test").upstream_not_found,
        2,
        "counted whether or not remembered"
    );
    h.stop().await;
}

#[tokio::test]
async fn redirects_are_followed_within_the_hop_limit_and_the_allowlist() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/redirect/5").await.text(), "landed");
    assert_eq!(h.upstream.count("/redirect/0"), 1);
    assert_eq!(
        h.metrics.stats.totals("test").upstream_requests,
        6,
        "each hop is an upstream request"
    );
    let too_many = h.get("/i/redirect/6").await;
    assert_eq!(too_many.status, 502);
    assert!(
        too_many.text().contains("more than 5 redirects"),
        "{too_many:?}"
    );
    assert_eq!(
        h.upstream.count("/redirect/0"),
        1,
        "the sixth hop is never taken"
    );

    let away = h.get("/i/away").await;
    assert_eq!(away.status, 502);
    assert!(away.text().contains("elsewhere.invalid"), "{away:?}");

    // An allowed host of another origin: followed, without the cache's credentials.
    let allowed = h.get("/i/away-allowed").await;
    assert_eq!(allowed.text(), "hello world");
    let landed = h.upstream.seen("/hello");
    assert_eq!(landed.len(), 1);
    assert_eq!(
        landed[0].headers["host"],
        format!("localhost:{}", h.upstream_port)
    );
    assert!(!landed[0].headers.contains_key("authorization"));
    // The result is keyed by the client's URL.
    assert_eq!(h.get("/i/away-allowed").await.text(), "hello world");
    assert_eq!(h.upstream.count("/away-allowed"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_protocols_fields_of_a_redirect_to_another_host_are_carried_onto_its_answer() {
    use sha1::Digest as _;
    let h = Harness::new().await;
    let named = sha1::Sha1::digest(b"hello world")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .concat();
    // Carried onto the other host's answer: stored and served with it, and checked.
    for result in ["miss", "hit"] {
        let away = h.get("/i/signed/away/right").await;
        assert_eq!((away.status, away.text().as_str()), (200, "hello world"));
        assert_eq!(away.header("x-sum-sha1"), named, "{result}");
    }
    assert_eq!(h.upstream.count("/signed/away/right"), 1);
    let wrong = h.get("/i/signed/away/wrong").await;
    assert_eq!(wrong.status, 200);
    assert!(
        wrong.body.is_err(),
        "a carried checksum is checked: {wrong:?}"
    );
    // A redirect within the upstream's own origin: the answer keeps its own fields alone.
    let near = h.get("/i/signed/near/wrong").await;
    assert_eq!((near.status, near.text().as_str()), (200, "hello world"));
    assert_eq!(near.header("x-sum-sha1"), "");
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_404_keeps_the_protocols_stored_fields() {
    let h = Harness::new().await;
    for (path, body) in [("/i/reasoned", "Entry not found"), ("/i/reasoned-bare", "")] {
        for result in ["miss", "remembered"] {
            let reply = h.get(path).await;
            assert_eq!(reply.status, 404, "{path} {result}");
            assert_eq!(
                reply.header("x-sum-sha1"),
                "EntryNotFound",
                "{path} {result}"
            );
            assert_eq!(reply.text(), body, "{path} {result}");
        }
        let head = Reply::read(h.send("HEAD", path, &[]).await).await;
        assert_eq!(head.status, 404, "{path}");
        assert_eq!(head.header("x-sum-sha1"), "EntryNotFound", "{path} HEAD");
    }
    assert_eq!(h.upstream.count("/reasoned"), 1);
    assert_eq!(h.upstream.count("/reasoned-bare"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_protocol_may_name_redirect_hosts_for_an_upstream() {
    let mut setup = Setup::default();
    setup.fetch.redirect_hosts.clear();
    let h = Harness::with(setup).await;
    let refused = h.get("/i/away-allowed").await;
    assert_eq!(refused.status, 502, "{refused:?}");
    assert!(
        refused.text().contains("a redirect to localhost"),
        "{refused:?}"
    );
    let followed = h.get("/k/away-allowed").await;
    assert_eq!(followed.status, 200, "{followed:?}");
    assert_eq!(followed.text(), "hello world");
    h.stop().await;
}

#[tokio::test]
async fn a_redirect_to_another_host_reaches_no_private_address_unless_allowed() {
    let mut setup = Setup::default();
    setup.fetch.redirect_private.clear();
    let h = Harness::with(setup).await;
    for _ in 0..2 {
        let refused = h.get("/i/away-allowed").await;
        assert_eq!(refused.status, 502, "{refused:?}");
        let text = refused.text();
        assert!(text.starts_with("bad gateway: "), "{text}");
        assert!(text.contains("cannot connect to localhost: "), "{text}");
        assert!(
            text.contains(
                "not tried: a loopback address, which another host's redirect or token realm reaches \
                 only when fetch.redirect_private allows it"
            ),
            "{text}"
        );
    }
    assert_eq!(h.upstream.count("/hello"), 0, "never sent");
    assert_eq!(
        h.upstream.count("/away-allowed"),
        2,
        "the upstream's own host is not guarded, and a refusal is not remembered"
    );
    // The upstream itself is on loopback, and reached as configured.
    assert_eq!(h.get("/i/redirect/1").await.text(), "landed");
    h.stop().await;
}

#[tokio::test]
async fn a_token_realm_on_another_host_reaches_no_private_address_unless_allowed() {
    let mut setup = Setup::default();
    setup.fetch.redirect_private.clear();
    let h = Harness::with(setup).await;
    let refused = h.get("/i/far-realm/a").await;
    assert_eq!(refused.status, 502, "{refused:?}");
    let text = refused.text();
    assert!(text.contains("the upstream's token flow failed"), "{text}");
    assert!(text.contains("cannot connect to localhost: "), "{text}");
    assert!(
        text.contains(
            "not tried: a loopback address, which another host's redirect or token realm reaches \
             only when fetch.redirect_private allows it"
        ),
        "{text}"
    );
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 0, "never sent");
    // A realm on the upstream's own host is not guarded, as its redirects are not.
    assert_eq!(h.get("/i/protected/a").await.text(), "secret");
    h.stop().await;

    // `fetch.redirect_private` lets it through.
    let h = Harness::new().await;
    let allowed = h.get("/i/far-realm/a").await;
    assert_eq!(allowed.status, 200, "{allowed:?}");
    assert_eq!(allowed.text(), "secret");
    assert_eq!(h.upstream.count("/token?scope=repo:pull"), 1);
    h.stop().await;
}

#[tokio::test]
async fn unsupported_requests_are_405_and_errors_may_be_worded_by_the_protocol() {
    let h = Harness::new().await;
    let refused = h.get("/w/anything").await;
    assert_eq!(refused.status, 405);
    assert_eq!(refused.header("allow"), "GET, HEAD");

    let missing = h.get("/j/unexplained").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.header("content-type"), "application/json");
    assert!(
        missing.text().starts_with("{\"status\":404,"),
        "{missing:?}"
    );
    let delete = Reply::read(h.send("DELETE", "/j/x", &[]).await).await;
    assert_eq!(delete.status, 405);
    assert_eq!(delete.header("allow"), "GET, HEAD, POST, PUT");
    assert!(delete.text().starts_with("{\"status\":405,"), "{delete:?}");
    // Paths the protocol leaves alone keep the core's text.
    assert_eq!(
        h.get("/i/unexplained").await.header("content-type"),
        "text/plain; charset=utf-8"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_final_401_or_403_is_502_unless_the_protocol_answers_it_and_never_a_challenge() {
    let h = Harness::new().await;
    for status in ["401", "403"] {
        let path = format!("/denied/{status}/i");
        for asked in 1..=2 {
            let reply = h.get(&format!("/i{path}")).await;
            assert_eq!(reply.status, 502, "{reply:?}");
            assert_eq!(
                reply.text(),
                format!(
                    "bad gateway: upstream answered {status} {}\n",
                    reason(status)
                )
            );
            assert!(reply.headers.get("www-authenticate").is_none(), "{reply:?}");
            assert_eq!(
                h.upstream.count(&path),
                if status == "401" { 2 * asked } else { asked },
                "a 502 is not remembered; a 401 has its token flow and one retry"
            );
        }
    }
    let tries = h.upstream.seen("/denied/401/i");
    assert_eq!(
        tries[1].headers["authorization"], "Bearer tok123",
        "the token flow ran"
    );

    for status in ["401", "403"] {
        let path = format!("/denied/{status}/q");
        for _ in 0..3 {
            let reply = h.get(&format!("/q{path}")).await;
            assert_eq!(reply.status, 404, "{reply:?}");
            assert!(reply.headers.get("www-authenticate").is_none(), "{reply:?}");
            assert_eq!(reply.header("content-type"), "application/json");
            assert_eq!(
                reply.text(),
                format!(
                    "{{\"status\":404,\"message\":\"name unknown: upstream answered {status}\"}}"
                ),
                "worded by the protocol, and the same once remembered"
            );
        }
        assert_eq!(
            h.upstream.count(&path),
            if status == "401" { 2 } else { 1 },
            "remembered like a 404"
        );
    }
    assert_eq!(h.metric("cachedaddy_negative_hits_total"), 4);
    h.stop().await;
}

#[tokio::test]
async fn an_upstream_4xx_is_passed_on_never_a_502_and_never_remembered() {
    let h = Harness::new().await;
    // A probe of a path upstream does not serve, as a client trying layouts sends: 400.
    for (status, reason) in [
        (400, "Bad Request"),
        (405, "Method Not Allowed"),
        (406, "Not Acceptable"),
        (422, "Unprocessable Entity"),
    ] {
        let path = format!("/rejected/{status}");
        for asked in 1..=2 {
            let reply = h.get(&format!("/i{path}")).await;
            assert_eq!(reply.status, status, "{reply:?}");
            assert_eq!(reply.header("content-type"), "application/problem+json");
            assert_eq!(
                reply.text(),
                format!("{{\"detail\":\"rejected with {status}\"}}"),
                "upstream's own answer, as it came"
            );
            assert_eq!(h.upstream.count(&path), asked, "never remembered");
        }
        // With nothing to say, the core words it.
        let bare = h.get(&format!("/i/rejected-bare/{status}")).await;
        assert_eq!(bare.status, status, "{bare:?}");
        assert_eq!(
            bare.text(),
            format!(
                "{}: upstream answered {status} {reason}\n",
                reason.to_lowercase()
            )
        );
    }
    // Nothing was cached, so nothing counts as a negative hit.
    assert_eq!(h.metric("cachedaddy_negative_hits_total"), 0);
    h.stop().await;
}

fn reason(status: &str) -> &'static str {
    if status == "401" {
        "Unauthorized"
    } else {
        "Forbidden"
    }
}
