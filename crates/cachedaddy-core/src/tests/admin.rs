//! The admin listener's authentication (R43): `[admin] auth` guards `/metrics` and the stats
//! API, never the probes, with the same credentials, challenge and refusal limit as a cache.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{AuthDecision, AuthScheme, BoxFuture, Credential, HumanDuration, Principal};

use super::{PlanStub, Sso, Token, admin, caches, get, local, send, with_headers};
use crate::settings::{Admin, AuthFailures, Listener};
use crate::{Inherited, Metrics, RouteTable, Server, Spec};

/// `tester:pass`, as a `Basic` value.
const TESTER: &str = "Authorization: Basic dGVzdGVyOnBhc3M=\r\n";

/// Allows one token only.
#[derive(Debug)]
struct Only(&'static str);

impl AuthScheme for Only {
    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision> {
        let allowed = matches!(credential, Credential::Token(token) if token == self.0);
        Box::pin(async move {
            if allowed {
                AuthDecision::Allow(Principal::configured("ops"))
            } else {
                AuthDecision::Deny
            }
        })
    }
}

fn start(admin: Admin, admin_auth: Vec<Arc<dyn AuthScheme>>) -> Server {
    Server::start(
        Spec {
            listeners: vec![Listener::new(local())],
            admin,
            admin_auth,
            routes: RouteTable::new(caches()).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn admin_auth_guards_metrics_and_stats_but_not_the_probes() {
    let server = start(admin(), vec![Arc::new(Token)]);
    let address = server.admin_address();
    for path in ["/livez", "/readyz", "/startupz"] {
        let reply = send(address, &get("localhost", path)).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
    }
    for path in ["/metrics", "/stats", "/stats/top", "/nope"] {
        let reply = send(address, &get("localhost", path)).await;
        assert_eq!(reply.status, 401, "{path}: {reply:?}");
        assert!(
            reply.head.contains(
                "\r\nwww-authenticate: basic realm=\"cachedaddy-admin\", charset=\"utf-8\""
            ),
            "{reply:?}"
        );
        assert!(!reply.body.contains("# TYPE"), "{reply:?}");
    }
    // Prometheus's `authorization` (a bearer token) and `basic_auth` both get in.
    for allowed in ["Authorization: Bearer good\r\n", TESTER] {
        let reply = send(address, &with_headers("localhost", "/metrics", allowed)).await;
        assert_eq!(reply.status, 200, "{allowed}: {reply:?}");
        assert!(reply.body.contains("# TYPE"), "{reply:?}");
    }
    // Allowed in, the stats API answers as without auth (no history runs in this test).
    let reply = send(
        address,
        &with_headers("localhost", "/stats", "Authorization: Bearer good\r\n"),
    )
    .await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert!(reply.body.contains("not running"), "{reply:?}");
    let reply = send(
        address,
        &with_headers("localhost", "/metrics", "Authorization: Bearer bad\r\n"),
    )
    .await;
    assert_eq!(reply.status, 401, "{reply:?}");
    assert!(reply.body.contains("refused the credentials"), "{reply:?}");
}

#[tokio::test]
async fn an_unavailable_scheme_gets_503_on_the_admin_listener_and_counts_no_refusal() {
    let server = start(admin(), vec![Arc::new(Sso)]);
    let address = server.admin_address();
    let metrics = |token: &str| {
        with_headers(
            "localhost",
            "/metrics",
            &format!("Authorization: Bearer {token}\r\n"),
        )
    };
    // More than the default ten refusals an address may make: none of these is one.
    for _ in 0..12 {
        let reply = send(address, &metrics("jwt-new")).await;
        assert_eq!(reply.status, 503, "{reply:?}");
        assert!(!reply.head.contains("www-authenticate"), "{reply:?}");
        assert!(
            reply.body.contains("cannot check the credentials"),
            "{reply:?}"
        );
    }
    assert_eq!(send(address, &metrics("jwt-ok")).await.status, 200);
    assert_eq!(send(address, &metrics("nobody")).await.status, 401);
}

#[tokio::test]
async fn without_admin_auth_the_endpoints_follow_allow_alone() {
    let server = start(admin(), Vec::new());
    let address = server.admin_address();
    let reply = send(address, &get("localhost", "/metrics")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    // `allow` still comes first, probes included: the connection is closed unanswered.
    let mut closed = admin();
    closed.allow = super::prefixes(&["192.0.2.0/24"]);
    let server = start(closed, vec![Arc::new(Token)]);
    let address = server.admin_address();
    for path in ["/livez", "/metrics"] {
        let reply = send(
            address,
            &with_headers("localhost", path, "Authorization: Bearer good\r\n"),
        )
        .await;
        assert_eq!(reply.status, 0, "{path}: {reply:?}");
    }
}

#[tokio::test]
async fn refused_admin_credentials_are_limited() {
    let mut limited = admin();
    limited.auth_failures = AuthFailures {
        max: 2,
        per: HumanDuration(Duration::from_hours(1)),
    };
    let server = start(limited, vec![Arc::new(Token)]);
    let address = server.admin_address();
    let wrong = with_headers("localhost", "/metrics", "Authorization: Bearer bad\r\n");
    for _ in 0..2 {
        assert_eq!(send(address, &wrong).await.status, 401);
    }
    // Out of refusals: even the right credential waits, unchecked.
    let right = with_headers("localhost", "/metrics", "Authorization: Bearer good\r\n");
    let reply = send(address, &right).await;
    assert_eq!(reply.status, 429, "{reply:?}");
    assert!(reply.head.contains("\r\nretry-after: 1800"), "{reply:?}");
    // The probes never count or wait.
    assert_eq!(send(address, &get("localhost", "/livez")).await.status, 200);
}

#[tokio::test]
async fn a_reload_swaps_in_the_rebuilt_schemes_while_admin_is_unchanged() {
    let server = start(admin(), vec![Arc::new(Only("first-token"))]);
    let address = server.admin_address();
    let with = |token: &str| {
        with_headers(
            "localhost",
            "/metrics",
            &format!("Authorization: Bearer {token}\r\n"),
        )
    };
    assert_eq!(send(address, &with("first-token")).await.status, 200);
    // The same `[admin]`, its scheme rebuilt with a rotated token.
    let reloaded = server
        .reload(
            vec![Listener::new(local())],
            &admin(),
            vec![Arc::new(Only("second-token"))],
            RouteTable::new(caches()).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert!(reloaded.needs_restart.is_empty(), "{reloaded:?}");
    assert_eq!(send(address, &with("first-token")).await.status, 401);
    assert_eq!(send(address, &with("second-token")).await.status, 200);
    // A changed `[admin]` keeps the old settings and schemes until a restart.
    let mut changed = admin();
    changed.auth_failures.max = 99;
    let reloaded = server
        .reload(
            vec![Listener::new(local())],
            &changed,
            vec![Arc::new(Only("third-token"))],
            RouteTable::new(caches()).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.needs_restart.len(), 1, "{reloaded:?}");
    assert_eq!(send(address, &with("second-token")).await.status, 200);
    assert_eq!(send(address, &with("third-token")).await.status, 401);
}

/// A raw `POST` of `path` to the admin listener, with `headers`.
fn post_admin(path: &str, headers: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[tokio::test]
async fn purge_is_a_post_that_needs_admin_auth_and_names_a_cache_and_prefix() {
    let good = "Authorization: Bearer good\r\n";
    // Without `[admin] auth`, `allow` alone never lets anyone purge.
    let server = start(admin(), Vec::new());
    let reply = send(
        server.admin_address(),
        &post_admin("/purge?cache=npm&prefix=x", ""),
    )
    .await;
    assert_eq!(reply.status, 403, "{reply:?}");
    assert!(reply.body.contains("needs [admin] auth"), "{reply:?}");

    let server = start(admin(), vec![Arc::new(Token)]);
    let address = server.admin_address();
    // A purge is a POST, and nothing else is.
    let reply = send(address, &with_headers("localhost", "/purge", good)).await;
    assert_eq!(reply.status, 405, "{reply:?}");
    assert!(reply.head.contains("\r\nallow: post\r\n"), "{reply:?}");
    let reply = send(address, &post_admin("/metrics", good)).await;
    assert_eq!(reply.status, 405, "{reply:?}");
    assert!(reply.head.contains("\r\nallow: get, head\r\n"), "{reply:?}");
    // Credentials first, as on every endpoint.
    let reply = send(address, &post_admin("/purge?cache=npm&prefix=x", "")).await;
    assert_eq!(reply.status, 401, "{reply:?}");
    let reply = send(
        address,
        &post_admin("/purge?cache=npm&prefix=x", "Authorization: Bearer bad\r\n"),
    )
    .await;
    assert_eq!(reply.status, 401, "{reply:?}");
    // No evictor yet (this server has none): 503.
    let reply = send(address, &post_admin("/purge?cache=npm&prefix=x", good)).await;
    assert_eq!(reply.status, 503, "{reply:?}");
}

#[tokio::test]
async fn log_level_is_a_post_that_needs_admin_auth_and_reverts_when_its_time_is_up() {
    let good = "Authorization: Bearer good\r\n";
    let set = "/log-level?level=debug&for=1s";
    // Without `[admin] auth`, nobody may change it.
    let server = start(admin(), Vec::new());
    let reply = send(server.admin_address(), &post_admin(set, "")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    assert!(reply.body.contains("needs [admin] auth"), "{reply:?}");

    let server = start(admin(), vec![Arc::new(Token)]);
    let address = server.admin_address();
    let reply = send(address, &with_headers("localhost", "/log-level", good)).await;
    assert_eq!(reply.status, 405, "{reply:?}");
    assert_eq!(send(address, &post_admin(set, "")).await.status, 401);
    // Logging not wired to this server: 503.
    assert_eq!(send(address, &post_admin(set, good)).await.status, 503);

    let applied = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&applied);
    let level = crate::log_level::LogLevel::new(
        "info",
        Box::new(move |directives| {
            seen.lock().unwrap().push(directives.to_owned());
            Ok(())
        }),
    );
    server.set_log_level(Arc::clone(&level));
    for (path, why) in [
        ("/log-level?level=debug", "needs level"),
        ("/log-level?level=loud&for=1m", "not a level"),
        ("/log-level?level=debug&for=0s", "longer than 0s"),
        ("/log-level?level=debug&for=25h", "at most 24h"),
        ("/log-level?level=debug&for=1m&x=1", "unknown parameter"),
        // Directives `tracing` would panic on are refused before it parses them.
        (
            "/log-level?level=info,%20a%EF%BB%BF=debug&for=1m",
            "visible ASCII",
        ),
    ] {
        let reply = send(address, &post_admin(path, good)).await;
        assert_eq!(reply.status, 400, "{path}: {reply:?}");
        assert!(reply.body.contains(why), "{path}: {reply:?}");
    }
    assert!(applied.lock().unwrap().is_empty());

    let reply = send(address, &post_admin(set, good)).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let body: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(body["level"], "debug");
    assert_eq!(body["configured"], "info");
    assert!(body["until"].is_string(), "{body}");
    crate::docs::schema::check_named(&body, "LogLevel").unwrap();
    assert_eq!(level.status().level, "debug");
    // Its time up, the configured level is back.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while level.status().level != "info" {
        assert!(tokio::time::Instant::now() < deadline, "never reverted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(level.status().until, None);
    assert_eq!(*applied.lock().unwrap(), ["debug", "info"]);
}
