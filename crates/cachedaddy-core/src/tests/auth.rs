//! Client authentication (R42): the challenge, every way clients send credentials, the limit on
//! refused ones, and the principal in the access line and the metric.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::access::{access_lines, capture};
use super::{get, local, prefixes, send, start, with_headers};
use crate::settings::{AuthFailures, Listener};

/// `tester:pass`, as a `Basic` value.
const TESTER: &str = "Authorization: Basic dGVzdGVyOnBhc3M=\r\n";

/// `tester:wrong`.
const WRONG: &str = "Authorization: Basic dGVzdGVyOndyb25n\r\n";

fn private(headers: &str) -> Vec<u8> {
    with_headers("private.example.org", "/x", headers)
}

#[tokio::test]
async fn credentials_admit_or_get_the_basic_challenge() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("private.example.org", "/x")).await;
    assert_eq!(reply.status, 401, "{reply:?}");
    assert!(
        reply
            .head
            .contains("\r\nwww-authenticate: basic realm=\"private\", charset=\"utf-8\""),
        "{reply:?}"
    );
    assert!(reply.body.contains("needs credentials"), "{reply:?}");
    for allowed in [
        TESTER,
        "Authorization: Bearer good\r\n",
        // cargo's bare token.
        "Authorization: good\r\n",
    ] {
        // The router tests' handler answers 501 to everything admitted.
        assert_eq!(
            send(address, &private(allowed)).await.status,
            501,
            "{allowed}"
        );
    }
    for refused in [
        WRONG,
        "Authorization: Bearer bad\r\n",
        "Authorization: Digest username=\"tester\"\r\n",
        "Authorization: Basic not-base64\r\n",
    ] {
        let reply = send(address, &private(refused)).await;
        assert_eq!(reply.status, 401, "{refused}: {reply:?}");
        assert!(reply.head.contains("www-authenticate: basic"), "{reply:?}");
        assert!(reply.body.contains("refused the credentials"), "{reply:?}");
    }
    // A cache without schemes ignores credentials.
    let anonymous = with_headers("npm.example.org", "/x", WRONG);
    assert_eq!(send(address, &anonymous).await.status, 501);
}

#[tokio::test]
async fn refused_credentials_are_limited_per_address() {
    let mut listener = Listener::new(local());
    listener.auth_failures = AuthFailures {
        max: 2,
        per: HumanDuration(Duration::from_hours(1)),
    };
    let (_server, address) = start(listener).await;
    // Allowed credentials and requests without any never count.
    for _ in 0..3 {
        assert_eq!(send(address, &private(TESTER)).await.status, 501);
        assert_eq!(
            send(address, &get("private.example.org", "/x"))
                .await
                .status,
            401
        );
    }
    for _ in 0..2 {
        assert_eq!(send(address, &private(WRONG)).await.status, 401);
    }
    // Out of refusals: even the right credential waits, unchecked; an hour for two refusals
    // means half an hour for the next.
    for headers in [WRONG, TESTER] {
        let reply = send(address, &private(headers)).await;
        assert_eq!(reply.status, 429, "{reply:?}");
        assert!(reply.head.contains("\r\nretry-after: 1800"), "{reply:?}");
    }
    // Without a credential, the challenge as before.
    assert_eq!(
        send(address, &get("private.example.org", "/x"))
            .await
            .status,
        401
    );
    // Caches without schemes are not affected.
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
}

#[tokio::test]
async fn the_principal_is_logged_and_counted_never_the_credential() {
    let (captured, _logging) = capture();
    let (server, address) = start(Listener::new(local())).await;
    assert_eq!(send(address, &private(TESTER)).await.status, 501);
    assert_eq!(send(address, &private(WRONG)).await.status, 401);
    assert_eq!(
        send(address, &get("private.example.org", "/x"))
            .await
            .status,
        401
    );
    let lines = access_lines(&captured, 3).await;
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert!(
        lines[0].contains("\"principal\":\"tester\""),
        "{}",
        lines[0]
    );
    for line in &lines[1..] {
        assert!(!line.contains("principal"), "{line}");
        assert!(line.contains("\"result\":\"unauthorized\""), "{line}");
    }
    let all = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    for secret in ["dGVzdGVyOnBhc3M", "dGVzdGVyOndyb25n", "wrong"] {
        assert!(!all.contains(secret), "{secret} logged: {all}");
    }
    let admin = server.admin_address();
    let mut text = String::new();
    for _ in 0..50 {
        text = send(admin, &get("localhost", "/metrics")).await.body;
        if text.contains("cachedaddy_auth_total") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let counted: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("cachedaddy_auth_total{"))
        .collect();
    let find = |result: &str| {
        counted
            .iter()
            .find(|line| line.contains(&format!("result=\"{result}\"")))
            .unwrap_or_else(|| panic!("no {result} in {counted:#?}"))
    };
    let allowed = find("allowed");
    for attribute in [
        "cache=\"private\"",
        "ecosystem=\"echo\"",
        "principal=\"tester\"",
    ] {
        assert!(
            allowed.contains(attribute),
            "{attribute} missing from {allowed}"
        );
    }
    assert!(allowed.ends_with(" 1"), "{allowed}");
    for result in ["refused", "missing"] {
        let line = find(result);
        assert!(!line.contains("principal"), "{line}");
        assert!(line.ends_with(" 1"), "{line}");
    }
}

fn lab(headers: &str) -> Vec<u8> {
    with_headers("lab.example.org", "/x", headers)
}

/// The lab cache admits 192.0.2.0/24 without credentials. These requests come through a trusted
/// proxy on loopback, so the client is the one `X-Forwarded-For` names.
const FROM_LAB: &str = "X-Forwarded-For: 192.0.2.7\r\n";
const FROM_ELSEWHERE: &str = "X-Forwarded-For: 198.51.100.7\r\n";

/// The `principal` of an access line, if it has one.
fn principal(line: &str) -> Option<String> {
    line.split("\"principal\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned)
}

#[tokio::test]
async fn anonymous_prefixes_skip_credentials_and_check_any_sent() {
    let (captured, _logging) = capture();
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.1"]);
    let (server, address) = start(listener).await;
    // From the anonymous prefix: in without credentials...
    assert_eq!(send(address, &lab(FROM_LAB)).await.status, 501);
    // ...as the principal its credential proves when it sends one...
    assert_eq!(
        send(address, &lab(&format!("{FROM_LAB}{TESTER}")))
            .await
            .status,
        501
    );
    // ...and refused for a wrong one, never let in as anonymous instead.
    let reply = send(address, &lab(&format!("{FROM_LAB}{WRONG}"))).await;
    assert_eq!(reply.status, 401, "{reply:?}");
    assert!(reply.body.contains("refused the credentials"), "{reply:?}");
    // Elsewhere, credentials are needed as on any cache with auth.
    let reply = send(address, &lab(FROM_ELSEWHERE)).await;
    assert_eq!(reply.status, 401, "{reply:?}");
    assert!(reply.body.contains("needs credentials"), "{reply:?}");
    assert_eq!(
        send(address, &lab(&format!("{FROM_ELSEWHERE}{TESTER}")))
            .await
            .status,
        501
    );
    // The proxy's own address is not in the prefix.
    assert_eq!(send(address, &lab("")).await.status, 401);
    // Another cache's auth knows nothing of the lab's prefixes.
    assert_eq!(send(address, &private(FROM_LAB)).await.status, 401);

    let lines = access_lines(&captured, 7).await;
    assert_eq!(lines.len(), 7, "{lines:#?}");
    let principals: Vec<Option<String>> = lines.iter().map(|line| principal(line)).collect();
    let named = |name: &str| Some(name.to_owned());
    assert_eq!(
        principals,
        [
            named("anonymous"),
            named("tester"),
            None,
            None,
            named("tester"),
            None,
            None,
        ],
        "{lines:#?}"
    );
    assert!(
        lines[0].contains("\"client\":\"192.0.2.7\""),
        "{}",
        lines[0]
    );

    let admin = server.admin_address();
    let mut text = String::new();
    for _ in 0..50 {
        text = send(admin, &get("localhost", "/metrics")).await.body;
        if text.contains("principal=\"anonymous\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let anonymous: Vec<&str> = text
        .lines()
        .filter(|line| {
            line.starts_with("cachedaddy_auth_total{") && line.contains("principal=\"anonymous\"")
        })
        .collect();
    assert_eq!(anonymous.len(), 1, "{text}");
    for attribute in ["cache=\"lab\"", "result=\"allowed\""] {
        assert!(anonymous[0].contains(attribute), "{}", anonymous[0]);
    }
    assert!(anonymous[0].ends_with(" 1"), "{}", anonymous[0]);
}

#[tokio::test]
async fn an_unavailable_scheme_answers_503_and_a_tokens_principal_is_logged_not_counted() {
    let (captured, _logging) = capture();
    let mut listener = Listener::new(local());
    listener.auth_failures = AuthFailures {
        max: 1,
        per: HumanDuration(Duration::from_hours(1)),
    };
    let (server, address) = start(listener).await;
    let sso = |headers: &str| with_headers("sso.example.org", "/x", headers);
    assert_eq!(
        send(address, &sso("Authorization: Bearer jwt-ok\r\n"))
            .await
            .status,
        501
    );
    // A credential the scheme cannot judge now: 503, never 401, and never counted as a refusal,
    // so the one refusal this listener allows is still there afterwards.
    for _ in 0..3 {
        let reply = send(address, &sso("Authorization: Bearer jwt-new\r\n")).await;
        assert_eq!(reply.status, 503, "{reply:?}");
        assert!(!reply.head.contains("www-authenticate"), "{reply:?}");
        assert!(
            reply.body.contains("cannot check the credentials"),
            "{reply:?}"
        );
    }
    // Another scheme of the cache allowing it is enough, even past an unavailable one.
    assert_eq!(send(address, &sso(TESTER)).await.status, 501);
    assert_eq!(
        send(address, &sso("Authorization: Bearer nobody\r\n"))
            .await
            .status,
        401
    );
    assert_eq!(
        send(address, &sso("Authorization: Bearer nobody\r\n"))
            .await
            .status,
        429
    );

    let lines = access_lines(&captured, 7).await;
    assert_eq!(
        principal(&lines[0]).as_deref(),
        Some("alice@sso"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("\"result\":\"unavailable\""),
        "{}",
        lines[1]
    );
    assert_eq!(
        principal(&lines[4]).as_deref(),
        Some("tester"),
        "{}",
        lines[4]
    );

    let admin = server.admin_address();
    let mut text = String::new();
    for _ in 0..50 {
        text = send(admin, &get("localhost", "/metrics")).await.body;
        if text.contains("result=\"unavailable\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let counted: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("cachedaddy_auth_total{") && line.contains("cache=\"sso\""))
        .collect();
    let find = |wanted: &[&str]| {
        counted
            .iter()
            .copied()
            .find(|line| wanted.iter().all(|w| line.contains(w)))
            .unwrap_or_else(|| panic!("no {wanted:?} in {counted:#?}"))
    };
    // A token's principal is counted by its scheme, not by name: names from tokens are many.
    let by_token = find(&["result=\"allowed\"", "scheme=\"sso\""]);
    assert!(!by_token.contains("principal"), "{by_token}");
    assert!(!text.contains("alice@sso"), "{text}");
    let by_config = find(&["result=\"allowed\"", "scheme=\"token\""]);
    assert!(by_config.contains("principal=\"tester\""), "{by_config}");
    let unavailable = find(&["result=\"unavailable\""]);
    assert!(unavailable.ends_with(" 3"), "{unavailable}");
}

#[tokio::test]
async fn forwarded_fields_place_no_one_in_an_anonymous_prefix_unless_trusted() {
    // No trusted proxy: the peer is the client, and its forwarded fields claim nothing.
    let (_server, address) = start(Listener::new(local())).await;
    for spoofed in [
        FROM_LAB,
        "Forwarded: for=192.0.2.7\r\n",
        "X-Real-IP: 192.0.2.7\r\n",
    ] {
        let reply = send(address, &lab(spoofed)).await;
        assert_eq!(reply.status, 401, "{spoofed}: {reply:?}");
    }
    // Behind a trusted proxy that speaks X-Forwarded-For (the default), a client's own
    // `Forwarded` is not read, and an address it put left of the proxy's in X-Forwarded-For is
    // not reached: the walk stops at the first untrusted address, the proxy's view of the client.
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.1"]);
    let (_server, address) = start(listener).await;
    for spoofed in [
        "Forwarded: for=192.0.2.7\r\n",
        "X-Forwarded-For: 192.0.2.7, 198.51.100.7\r\n",
    ] {
        let reply = send(address, &lab(spoofed)).await;
        assert_eq!(reply.status, 401, "{spoofed}: {reply:?}");
    }
    // A proxy speaking `Forwarded`: X-Forwarded-For is not read.
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.1"]);
    listener.forwarded_headers = crate::settings::ForwardedHeaders::Forwarded;
    let (_server, address) = start(listener).await;
    assert_eq!(send(address, &lab(FROM_LAB)).await.status, 401);
    assert_eq!(
        send(address, &lab("Forwarded: for=192.0.2.7\r\n"))
            .await
            .status,
        501
    );
}
