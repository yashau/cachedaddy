//! The scheme against a local OIDC issuer, with tokens shaped like Keycloak's and GitHub
//! Actions' ID tokens, carried every way clients send them.

use std::time::Duration;

use cachedaddy_api::{AuthDecision, AuthScheme as _, Credential, HumanDuration, Principal};
use cachedaddy_jwt::test_issuer::{CURRENT, Issuer, ROTATED, TestKey, hmac_signed, now, unsigned};
use serde_json::{Value, json};

use super::{Config, Jwt};

fn config(text: &str) -> Result<Config, String> {
    toml::from_str::<Config>(text).map_err(|error| error.message().to_owned())
}

/// The scheme for `issuer`, audience `cachedaddy`, admitting the `ci` group.
fn settings(issuer: &str) -> Config {
    config(&format!(
        r#"
        issuer = "{issuer}"
        audience = "cachedaddy"
        algorithms = ["RS256", "ES256"]
        principal_claim = "preferred_username"
        refresh = "1h"

        [require]
        groups = "ci"
        email_verified = true
        "#
    ))
    .unwrap()
}

/// Claims shaped like a Keycloak access token's.
fn claims(issuer: &str) -> Value {
    json!({
        "iss": issuer,
        "aud": ["cachedaddy", "account"],
        "sub": "0b5c3d2e-6c1f-4f7e-9a51-2f8e1d0c7b11",
        "typ": "Bearer",
        "azp": "cachedaddy",
        "preferred_username": "ci-runner",
        "email_verified": true,
        "groups": ["ci", "developers"],
        "realm_access": {"roles": ["offline_access", "cache-reader"]},
        "exp": now() + 300,
        "iat": now(),
        "nbf": now() - 5,
    })
}

fn header(alg: &str, kid: &str) -> Value {
    json!({"alg": alg, "kid": kid, "typ": "JWT"})
}

fn bearer(token: &str) -> Credential {
    Credential::Token(token.to_owned())
}

fn basic(user: &str, password: &str) -> Credential {
    Credential::Password {
        user: user.to_owned(),
        password: password.to_owned(),
    }
}

async fn who(scheme: &Jwt, credential: &Credential) -> Option<String> {
    match scheme.authenticate(credential).await {
        AuthDecision::Allow(principal) => {
            assert!(
                !principal.configured,
                "a token's principal is not configured"
            );
            Some(principal.name)
        }
        AuthDecision::Deny => None,
        AuthDecision::Unavailable(reason) => panic!("unavailable: {reason}"),
    }
}

/// A scheme over a local issuer publishing an RSA and a P-256 key.
async fn scheme() -> (Issuer, TestKey, TestKey, Jwt) {
    let rsa = TestKey::rsa(CURRENT);
    let ec = TestKey::p256();
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r1"), ec.jwk("e1")]})).await;
    let scheme = Jwt::start(settings(&issuer.url())).await.unwrap();
    let scheme = std::sync::Arc::into_inner(scheme).unwrap();
    (issuer, rsa, ec, scheme)
}

#[tokio::test]
async fn a_good_token_is_admitted_however_the_client_carries_it() {
    let (issuer, rsa, ec, scheme) = scheme().await;
    let token = rsa.sign(&header("RS256", "r1"), &claims(&issuer.url()));
    for credential in [
        // npm's `_authToken`, Composer's `bearer`, curl; and cargo's bare token.
        bearer(&token),
        // pip and uv (`https://__token__:<jwt>@host/`, `.netrc`, keyring), Maven, Gradle, apt,
        // Go, OCI clients, npm's `_auth`: any user name.
        basic("__token__", &token),
        basic("oauth2accesstoken", &token),
        basic("ci-runner", &token),
        // `https://<jwt>@host/`: the user name, no password.
        basic(&token, ""),
    ] {
        assert_eq!(
            who(&scheme, &credential).await.as_deref(),
            Some("ci-runner")
        );
    }
    let token = ec.sign(&header("ES256", "e1"), &claims(&issuer.url()));
    assert_eq!(
        who(&scheme, &bearer(&token)).await.as_deref(),
        Some("ci-runner")
    );
    assert_eq!(
        issuer.fetches(),
        1,
        "verified with the keys fetched at start"
    );
}

#[tokio::test]
async fn bad_tokens_are_denied() {
    let (issuer, rsa, ec, scheme) = scheme().await;
    let url = issuer.url();
    let with = |change: &dyn Fn(&mut Value)| {
        let mut claims = claims(&url);
        change(&mut claims);
        rsa.sign(&header("RS256", "r1"), &claims)
    };
    let attacker = TestKey::rsa(ROTATED);
    let denied = [
        // Another audience, issuer; expired, not valid yet.
        with(&|c| c["aud"] = json!("account")),
        with(&|c| c["iss"] = json!("https://sso.example.org")),
        with(&|c| c["exp"] = json!(now() - 120)),
        with(&|c| c["nbf"] = json!(now() + 120)),
        // Missing a required claim value.
        with(&|c| c["groups"] = json!(["developers"])),
        with(&|c| {
            c.as_object_mut().unwrap().remove("groups");
        }),
        with(&|c| c["email_verified"] = json!(false)),
        with(&|c| c["email_verified"] = json!("true")),
        // No usable principal.
        with(&|c| {
            c.as_object_mut().unwrap().remove("preferred_username");
        }),
        with(&|c| c["preferred_username"] = json!("")),
        with(&|c| c["preferred_username"] = json!(42)),
        with(&|c| c["preferred_username"] = json!("anonymous")),
        with(&|c| c["preferred_username"] = json!("a\nb")),
        with(&|c| c["preferred_username"] = json!("x".repeat(257))),
        // Signed by another key under the issuer's kid.
        attacker.sign(&header("RS256", "r1"), &claims(&url)),
        // An algorithm not allowed though the key could: PS256 with the RSA key (published for
        // RS256 anyway), and ES256 claimed for the RSA key's kid.
        rsa.sign(&header("PS256", "r1"), &claims(&url)),
        ec.sign(&header("ES256", "r1"), &claims(&url)),
        // No algorithm, a shared secret's keyed with the public modulus.
        unsigned(&json!({"alg": "none", "kid": "r1"}), &claims(&url)),
        hmac_signed(&header("HS256", "r1"), &claims(&url), &rsa.modulus()),
    ];
    for (i, token) in denied.iter().enumerate() {
        assert_eq!(who(&scheme, &bearer(token)).await, None, "case {i}");
        assert_eq!(
            who(&scheme, &basic("__token__", token)).await,
            None,
            "case {i}"
        );
    }
    // Credentials of other schemes, not JWTs at all: denied without a fetch.
    for other in ["ci-0123456789abcdef", "", "a.b.c"] {
        assert_eq!(who(&scheme, &bearer(other)).await, None);
        assert_eq!(who(&scheme, &basic("alice", other)).await, None);
    }
    assert_eq!(issuer.fetches(), 1);
}

#[tokio::test]
async fn required_claims_match_values_lists_and_nested_paths() {
    let rsa = TestKey::rsa(CURRENT);
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r1")]})).await;
    let mut settings = config(&format!(
        r#"
        issuer = "{}"
        audience = "cachedaddy"

        [require]
        "realm_access.roles" = ["cache-reader", "cache-admin"]
        repository_owner = "yashau"
        run_attempt = 1
        "#,
        issuer.url()
    ))
    .unwrap();
    settings.refresh = HumanDuration(Duration::from_hours(1));
    let scheme = Jwt::start(settings).await.unwrap();
    let mut good = claims(&issuer.url());
    good["repository_owner"] = json!("yashau");
    good["run_attempt"] = json!(1);
    let sign = |claims: &Value| rsa.sign(&header("RS256", "r1"), claims);
    // The principal is `sub` by default.
    assert_eq!(
        who(&scheme, &bearer(&sign(&good))).await.as_deref(),
        Some("0b5c3d2e-6c1f-4f7e-9a51-2f8e1d0c7b11")
    );
    for change in [
        json!({"realm_access": {"roles": ["offline_access"]}}),
        json!({"realm_access": "cache-reader"}),
        json!({"repository_owner": "someone-else"}),
        json!({"repository_owner": ["yashau"], "run_attempt": 2}),
    ] {
        let mut claims = good.clone();
        for (key, value) in change.as_object().unwrap() {
            claims[key] = value.clone();
        }
        assert_eq!(
            who(&scheme, &bearer(&sign(&claims))).await,
            None,
            "{change}"
        );
    }
    // A claim whose own name has dots is read as itself first.
    let mut dotted = good.clone();
    dotted["realm_access.roles"] = json!("cache-admin");
    dotted["realm_access"] = json!({});
    assert!(who(&scheme, &bearer(&sign(&dotted))).await.is_some());
}

#[tokio::test]
async fn a_rotated_key_is_fetched_and_an_unreachable_issuer_is_unavailable_not_refused() {
    let rsa = TestKey::rsa(CURRENT);
    let rotated = TestKey::rsa(ROTATED);
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r1")]})).await;
    let mut settings = settings(&issuer.url());
    settings.cooldown = HumanDuration(Duration::ZERO);
    let scheme = Jwt::start(settings).await.unwrap();
    *issuer.keys.lock().unwrap() = json!({"keys": [rsa.jwk("r1"), rotated.jwk("r2")]});
    let token = rotated.sign(&header("RS256", "r2"), &claims(&issuer.url()));
    assert_eq!(
        who(&scheme, &bearer(&token)).await.as_deref(),
        Some("ci-runner")
    );
    assert_eq!(issuer.fetches(), 2);
    // The issuer goes down: known keys keep verifying; a new key cannot be checked.
    issuer.up.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(who(&scheme, &bearer(&token)).await.is_some());
    let unknown = rotated.sign(&header("RS256", "r3"), &claims(&issuer.url()));
    assert!(matches!(
        scheme.authenticate(&bearer(&unknown)).await,
        AuthDecision::Unavailable(_)
    ));
}

#[tokio::test]
async fn pinned_keys_and_a_jwks_url_need_no_discovery() {
    let ec = TestKey::p256();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("jwks.json");
    std::fs::write(&file, json!({"keys": [ec.jwk("e1")]}).to_string()).unwrap();
    let issuer = "https://sso.example.org/realms/corp";
    let mut pinned = settings(issuer);
    pinned.jwks_file = Some(file);
    let scheme = Jwt::start(pinned).await.unwrap();
    let token = ec.sign(&header("ES256", "e1"), &claims(issuer));
    assert_eq!(
        who(&scheme, &bearer(&token)).await.as_deref(),
        Some("ci-runner")
    );

    let served = Issuer::start(json!({"keys": [ec.jwk("e1")]})).await;
    let mut by_url = settings(issuer);
    by_url.jwks_url = Some(format!("{}/.well-known/jwks", served.url()));
    let scheme = Jwt::start(by_url).await.unwrap();
    assert!(who(&scheme, &bearer(&token)).await.is_some());
}

#[tokio::test]
async fn keys_from_another_origin_named_by_discovery_are_not_fetched() {
    let rsa = TestKey::rsa(CURRENT);
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r1")]})).await;
    let elsewhere = Issuer::start(json!({"keys": [rsa.jwk("r1")]})).await;
    *issuer.keys_at.lock().unwrap() = Some(format!("{}/.well-known/jwks", elsewhere.url()));
    let scheme = Jwt::start(settings(&issuer.url())).await.unwrap();
    let token = rsa.sign(&header("RS256", "r1"), &claims(&issuer.url()));
    match scheme.authenticate(&bearer(&token)).await {
        AuthDecision::Unavailable(reason) => assert!(reason.contains("another origin"), "{reason}"),
        other => panic!("expected unavailable, got {other:?}"),
    }
    assert_eq!(elsewhere.fetches(), 0);
}

#[tokio::test]
async fn settings_are_checked_when_the_configuration_loads() {
    let base = "issuer = \"https://sso.example.org\"\naudience = \"cachedaddy\"\n";
    for (extra, message) in [
        ("algorithms = [\"HS256\"]", "shared secret"),
        ("algorithms = [\"none\"]", "unsigned"),
        ("algorithms = [\"RS1\"]", "unknown algorithm"),
        ("audiences = [\"x\"]", "unknown field"),
    ] {
        let error = config(&format!("{base}{extra}")).unwrap_err();
        assert!(error.contains(message), "{extra}: {error}");
    }
    assert!(
        config("issuer = \"https://sso.example.org\"")
            .unwrap_err()
            .contains("audience")
    );
    let closed = cachedaddy_jwt::test_issuer::ClosedUrl::new();
    for (text, message) in [
        (
            "issuer = \"sso.example.org\"\naudience = \"x\"".to_owned(),
            "not an http(s) URL",
        ),
        (
            format!("issuer = \"{closed}\"\naudience = \"\""),
            "audience is empty",
        ),
        (
            format!("{base}jwks_url = \"{closed}/k\"\njwks_file = \"/k.json\""),
            "not both",
        ),
        (
            format!("{base}principal_claim = \"\""),
            "principal_claim is empty",
        ),
        (format!("{base}algorithms = []"), "at least one algorithm"),
        (format!("{base}[require]\ngroups = []"), "lists no values"),
        (
            format!("{base}jwks_file = \"/nonexistent/jwks.json\""),
            "cannot read the key set",
        ),
    ] {
        let error = Jwt::start(config(&text).unwrap()).await.unwrap_err();
        assert!(error.to_string().contains(message), "{text}: {error}");
    }
    let defaults = config(base).unwrap();
    assert_eq!(defaults.principal_claim, "sub");
    assert_eq!(defaults.algorithms, [cachedaddy_jwt::Algorithm::Rs256]);
    assert_eq!(defaults.leeway.0, Duration::from_secs(60));
    assert_eq!(defaults.cooldown.0, Duration::from_secs(10));
    assert_eq!(Principal::ANONYMOUS, "anonymous");
}
