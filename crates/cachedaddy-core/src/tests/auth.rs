//! Client authentication (R42): the challenge, every way clients send credentials, the limit on
//! refused ones, and the principal in the access line and the metric.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::access::{access_lines, capture};
use super::{get, local, send, start, with_headers};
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
