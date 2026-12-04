//! Verification of every algorithm against keys of every type, the protections against forged
//! and confused tokens, and the key cache against a local issuer. GitHub's validator
//! (`cachedaddy-auth-github`) tests the key cache's discovery, rotation and cooldown through its
//! own interface too.

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::jws::{self, Algorithm, Refusal, Rules};
use crate::test_issuer::{
    CURRENT, ClosedUrl, Issuer, ROTATED, TestKey, hmac_signed, now, unsigned,
};
use crate::{Failure, Keys, Source};

const ISSUER: &str = "https://sso.example.org/realms/corp";

fn claims() -> Value {
    json!({
        "iss": ISSUER,
        "aud": ["cachedaddy", "account"],
        "sub": "f1a2",
        "exp": now() + 300,
        "nbf": now() - 10,
        "iat": now() - 10,
    })
}

fn header(alg: &str, kid: &str) -> Value {
    json!({"alg": alg, "kid": kid, "typ": "JWT"})
}

fn rules(algorithms: &[Algorithm]) -> Rules<'_> {
    Rules {
        algorithms,
        issuer: ISSUER,
        audience: Some("cachedaddy"),
        leeway: Duration::from_secs(60),
        now: SystemTime::now(),
    }
}

fn keys(set: &Value) -> Vec<jws::Key> {
    jws::parse_jwks(set.to_string().as_bytes(), &Algorithm::ALL).unwrap()
}

fn refusal(token: &str, set: &[jws::Key], algorithms: &[Algorithm]) -> Refusal {
    jws::verify(token, set, &rules(algorithms)).unwrap_err()
}

#[test]
fn every_algorithm_verifies_with_its_own_key_type() {
    let rsa = TestKey::rsa(CURRENT);
    let (p256, p384, ed) = (TestKey::p256(), TestKey::p384(), TestKey::ed25519());
    let mut rsa_any = rsa.jwk("rsa");
    rsa_any.as_object_mut().unwrap().remove("alg");
    let set = keys(&json!({"keys": [rsa_any, p256.jwk("p256"), p384.jwk("p384"), ed.jwk("ed")]}));
    assert_eq!(set.len(), 4);
    for (key, kid, alg) in [
        (&rsa, "rsa", "RS256"),
        (&rsa, "rsa", "RS384"),
        (&rsa, "rsa", "RS512"),
        (&rsa, "rsa", "PS256"),
        (&rsa, "rsa", "PS384"),
        (&rsa, "rsa", "PS512"),
        (&p256, "p256", "ES256"),
        (&p384, "p384", "ES384"),
        (&ed, "ed", "EdDSA"),
    ] {
        let token = key.sign(&header(alg, kid), &claims());
        let verified = jws::verify(&token, &set, &rules(&Algorithm::ALL));
        assert_eq!(
            verified.map(|claims| claims["sub"].clone()),
            Ok(json!("f1a2")),
            "{alg}"
        );
        // Only when the algorithm is allowed.
        let others: Vec<Algorithm> = Algorithm::ALL
            .into_iter()
            .filter(|other| other.name() != alg)
            .collect();
        assert!(
            matches!(refusal(&token, &set, &others), Refusal::Algorithm(_)),
            "{alg}"
        );
    }
}

#[test]
fn none_and_hmac_are_refused_whatever_the_key() {
    let rsa = TestKey::rsa(CURRENT);
    let set = keys(&json!({"keys": [rsa.jwk("k1")]}));
    for alg in ["none", "None", "HS256", "HS384", "HS512", ""] {
        let token = unsigned(&header(alg, "k1"), &claims());
        assert!(
            matches!(
                refusal(&token, &set, &Algorithm::ALL),
                Refusal::Algorithm(_)
            ),
            "{alg}"
        );
    }
    // HMAC keyed with the public key's bytes, as published: the modulus, and the whole JWK.
    for secret in [rsa.modulus(), rsa.jwk("k1").to_string().into_bytes()] {
        let token = hmac_signed(&header("HS256", "k1"), &claims(), &secret);
        assert!(matches!(
            refusal(&token, &set, &Algorithm::ALL),
            Refusal::Algorithm(_)
        ));
    }
    // HS* and none cannot even be configured.
    for alg in ["HS256", "none", "RS1"] {
        let error = Algorithm::try_from(alg.to_owned()).unwrap_err();
        assert!(error.contains("RS256, RS384"), "{error}");
    }
    assert!(
        Algorithm::try_from("HS256".to_owned())
            .unwrap_err()
            .contains("shared secret")
    );
}

#[test]
fn a_key_is_used_only_for_its_own_type_and_published_algorithm() {
    let rsa = TestKey::rsa(CURRENT);
    let p256 = TestKey::p256();
    let p384 = TestKey::p384();
    // An EC token naming an RSA key's kid, and an RSA token naming an EC key's kid.
    let mut rsa_unpinned = rsa.jwk("shared");
    rsa_unpinned.as_object_mut().unwrap().remove("alg");
    let set = keys(&json!({"keys": [rsa_unpinned, p256.jwk("ec")]}));
    let token = p256.sign(&header("ES256", "shared"), &claims());
    assert_eq!(refusal(&token, &set, &Algorithm::ALL), Refusal::UnknownKey);
    let token = rsa.sign(&header("RS256", "ec"), &claims());
    assert_eq!(refusal(&token, &set, &Algorithm::ALL), Refusal::UnknownKey);
    // A P-384 signature claimed as ES256 against a P-256 key.
    let token = p384.sign(&header("ES256", "ec"), &claims());
    assert_eq!(refusal(&token, &set, &Algorithm::ALL), Refusal::Signature);
    // A key published for RS256 is not used for PS256, though both are RSA.
    let set = keys(&json!({"keys": [rsa.jwk("k1")]}));
    let token = rsa.sign(&header("PS256", "k1"), &claims());
    assert_eq!(refusal(&token, &set, &Algorithm::ALL), Refusal::UnknownKey);
    // Keys for encryption, or whose operations exclude verifying, are not kept.
    let mut encryption = rsa.jwk("enc");
    encryption["use"] = json!("enc");
    let mut sign_only = p256.jwk("ops");
    sign_only["key_ops"] = json!(["sign"]);
    let mut verify = p256.jwk("verify");
    verify["key_ops"] = json!(["verify"]);
    let set = keys(&json!({"keys": [encryption, sign_only, verify]}));
    assert_eq!(
        set.iter()
            .map(|k| k.id.clone().unwrap())
            .collect::<Vec<_>>(),
        ["verify"]
    );
    // Keys no allowed algorithm takes are not kept either.
    let set = jws::parse_jwks(
        json!({"keys": [rsa.jwk("rsa"), p256.jwk("ec")]})
            .to_string()
            .as_bytes(),
        &Algorithm::RSA_PKCS1,
    )
    .unwrap();
    assert_eq!(set.len(), 1);
    assert_eq!(jws::key_types(&Algorithm::RSA_PKCS1), "RSA");
    assert_eq!(
        jws::key_types(&Algorithm::ALL),
        "RSA or P-256 or P-384 or Ed25519"
    );
}

#[test]
fn keys_a_token_carries_or_points_at_are_never_used() {
    let rsa = TestKey::rsa(CURRENT);
    let attacker = TestKey::rsa(ROTATED);
    let set = keys(&json!({"keys": [rsa.jwk("k1")]}));
    // The attacker's own key embedded (`jwk`) or pointed at (`jku`, `x5u`), under the real kid
    // or one of its own.
    for kid in ["k1", "attacker"] {
        let header = json!({
            "alg": "RS256",
            "kid": kid,
            "jwk": attacker.jwk(kid),
            "jku": "https://attacker.example/jwks",
            "x5u": "https://attacker.example/cert",
        });
        let token = attacker.sign(&header, &claims());
        let refused = refusal(&token, &set, &Algorithm::ALL);
        assert!(
            matches!(refused, Refusal::Signature | Refusal::UnknownKey),
            "{kid}: {refused:?}"
        );
    }
}

#[test]
fn signatures_and_payloads_cannot_be_swapped() {
    let rsa = TestKey::rsa(CURRENT);
    let set = keys(&json!({"keys": [rsa.jwk("k1")]}));
    let token = rsa.sign(&header("RS256", "k1"), &claims());
    let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
    let mut forged = claims();
    forged["sub"] = json!("admin");
    parts[1] = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        forged.to_string(),
    );
    assert_eq!(
        refusal(&parts.join("."), &set, &Algorithm::ALL),
        Refusal::Signature
    );
    for malformed in ["", "a.b", "a.b.c.d", "not a token", "e30.e30.@@"] {
        assert!(
            matches!(
                refusal(malformed, &set, &Algorithm::ALL),
                Refusal::Malformed(_)
            ),
            "{malformed}"
        );
    }
    // A critical extension this verifier does not know.
    let mut critical = header("RS256", "k1");
    critical["crit"] = json!(["exp-ext"]);
    let token = rsa.sign(&critical, &claims());
    assert_eq!(refusal(&token, &set, &Algorithm::ALL), Refusal::Critical);
    assert!(jws::looks_like_jws(
        &rsa.sign(&header("RS256", "k1"), &claims())
    ));
    for other in ["", "abc", "ci-0123456789abcdef", "a.b.c", "ey.b"] {
        assert!(!jws::looks_like_jws(other), "{other}");
    }
}

#[test]
fn the_standard_claims_are_checked() {
    let rsa = TestKey::rsa(CURRENT);
    let set = keys(&json!({"keys": [rsa.jwk("k1")]}));
    let with = |change: &dyn Fn(&mut Value)| {
        let mut claims = claims();
        change(&mut claims);
        rsa.sign(&header("RS256", "k1"), &claims)
    };
    let cases: Vec<(String, Refusal)> = vec![
        (
            with(&|c| c["iss"] = json!("https://evil.example")),
            Refusal::Issuer,
        ),
        (
            with(&|c| c["iss"] = json!(format!("{ISSUER}/"))),
            Refusal::Issuer,
        ),
        (
            with(&|c| {
                c.as_object_mut().unwrap().remove("iss");
            }),
            Refusal::Issuer,
        ),
        (with(&|c| c["aud"] = json!("account")), Refusal::Audience),
        (with(&|c| c["aud"] = json!(["account"])), Refusal::Audience),
        (
            with(&|c| {
                c.as_object_mut().unwrap().remove("aud");
            }),
            Refusal::Audience,
        ),
        (with(&|c| c["exp"] = json!(now() - 61)), Refusal::Expired),
        (
            with(&|c| {
                c.as_object_mut().unwrap().remove("exp");
            }),
            Refusal::Expired,
        ),
        (with(&|c| c["exp"] = json!("tomorrow")), Refusal::Expired),
        (
            with(&|c| c["nbf"] = json!(now() + 120)),
            Refusal::NotYetValid,
        ),
        (with(&|c| c["nbf"] = json!("now")), Refusal::NotYetValid),
    ];
    for (token, expected) in cases {
        assert_eq!(refusal(&token, &set, &Algorithm::ALL), expected);
    }
    // The leeway covers clock skew, and a single audience string is enough.
    for token in [
        with(&|c| c["exp"] = json!(now() - 30)),
        with(&|c| c["nbf"] = json!(now() + 30)),
        with(&|c| c["aud"] = json!("cachedaddy")),
    ] {
        assert!(jws::verify(&token, &set, &rules(&Algorithm::ALL)).is_ok());
    }
    // Without an audience to check, `aud` is not read (GitHub's runtime tokens).
    let token = with(&|c| c["aud"] = json!("vso:1"));
    let unchecked = Rules {
        audience: None,
        ..rules(&Algorithm::ALL)
    };
    assert!(jws::verify(&token, &set, &unchecked).is_ok());
}

#[test]
fn a_token_without_a_kid_is_tried_only_when_one_key_could_have_signed_it() {
    let rsa = TestKey::rsa(CURRENT);
    let rotated = TestKey::rsa(ROTATED);
    let p256 = TestKey::p256();
    let bare = rsa.sign(&json!({"alg": "RS256"}), &claims());
    // One RSA key beside an EC key: the RSA key is the only candidate.
    let set = keys(&json!({"keys": [rsa.jwk("k1"), p256.jwk("ec")]}));
    assert!(jws::verify(&bare, &set, &rules(&Algorithm::ALL)).is_ok());
    let set = keys(&json!({"keys": [rsa.jwk("k1"), rotated.jwk("k2")]}));
    assert_eq!(refusal(&bare, &set, &Algorithm::ALL), Refusal::NoKeyId);
}

fn source(issuer: &str) -> Source {
    Source {
        issuer: issuer.to_owned(),
        jwks_url: None,
        jwks_file: None,
        algorithms: vec![Algorithm::Rs256, Algorithm::Es256],
        refresh: Duration::from_hours(1),
        cooldown: Duration::from_secs(30),
        timeout: Duration::from_secs(5),
    }
}

fn issued(issuer: &str) -> Value {
    let mut claims = claims();
    claims["iss"] = json!(issuer);
    claims
}

#[tokio::test]
async fn keys_are_discovered_and_mixed_types_kept() {
    let rsa = TestKey::rsa(CURRENT);
    let p256 = TestKey::p256();
    let ed = TestKey::ed25519();
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r"), p256.jwk("e"), ed.jwk("d")]})).await;
    let keys = Keys::start(source(&format!("{}/", issuer.url())))
        .await
        .unwrap();
    assert_eq!(keys.issuer(), issuer.url());
    for (key, alg, kid) in [(&rsa, "RS256", "r"), (&p256, "ES256", "e")] {
        let token = key.sign(&header(alg, kid), &issued(&issuer.url()));
        let claims = keys
            .verify(&token, Some("cachedaddy"), Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(claims["sub"], "f1a2");
    }
    // EdDSA is not allowed here: refused before its (unknown) kid could make a fetch.
    let token = ed.sign(&header("EdDSA", "d"), &issued(&issuer.url()));
    assert!(matches!(
        keys.verify(&token, Some("cachedaddy"), Duration::from_secs(60))
            .await,
        Err(Failure::Refused(Refusal::Algorithm(_)))
    ));
    assert_eq!(issuer.fetches(), 1);
}

#[tokio::test]
async fn a_jwks_url_is_used_without_discovery_and_redirects_are_not_followed() {
    let rsa = TestKey::rsa(CURRENT);
    let issuer = Issuer::start(json!({"keys": [rsa.jwk("r")]})).await;
    let token = rsa.sign(&header("RS256", "r"), &issued(ISSUER));
    // An explicit key set URL: the issuer named in tokens need not serve discovery.
    let keys = Keys::start(Source {
        jwks_url: Some(format!("{}/.well-known/jwks", issuer.url())),
        ..source(ISSUER)
    })
    .await
    .unwrap();
    assert!(
        keys.verify(&token, Some("cachedaddy"), Duration::from_secs(60))
            .await
            .is_ok()
    );
    // A key set URL that redirects elsewhere is not followed.
    let elsewhere = Issuer::start(json!({"keys": [rsa.jwk("r")]})).await;
    *issuer.redirect_to.lock().unwrap() = Some(format!("{}/.well-known/jwks", elsewhere.url()));
    let keys = Keys::start(Source {
        jwks_url: Some(format!("{}/redirect-jwks", issuer.url())),
        cooldown: Duration::ZERO,
        ..source(ISSUER)
    })
    .await
    .unwrap();
    match keys
        .verify(&token, Some("cachedaddy"), Duration::from_secs(60))
        .await
    {
        Err(Failure::Unavailable(reason)) => assert!(reason.contains("302"), "{reason}"),
        other => panic!("expected unavailable, got {other:?}"),
    }
    assert_eq!(elsewhere.fetches(), 0);
}

#[tokio::test]
async fn a_pinned_file_needs_keys_the_algorithms_take() {
    let p256 = TestKey::p256();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("jwks.json");
    std::fs::write(&file, json!({"keys": [p256.jwk("e")]}).to_string()).unwrap();
    let closed = ClosedUrl::new();
    let keys = Keys::start(Source {
        jwks_file: Some(file.clone()),
        ..source(closed.as_str())
    })
    .await
    .unwrap();
    let token = p256.sign(&header("ES256", "e"), &issued(keys.issuer()));
    assert!(
        keys.verify(&token, Some("cachedaddy"), Duration::from_secs(60))
            .await
            .is_ok()
    );
    let error = Keys::start(Source {
        jwks_file: Some(file),
        algorithms: vec![Algorithm::Rs256],
        ..source(closed.as_str())
    })
    .await
    .unwrap_err();
    assert!(error.contains("holds no RSA signing key"), "{error}");
    let error = Keys::start(Source {
        algorithms: Vec::new(),
        ..source(closed.as_str())
    })
    .await
    .unwrap_err();
    assert!(error.contains("at least one algorithm"), "{error}");
}

#[tokio::test]
async fn a_closed_url_refuses_connections_and_keeps_its_port() {
    let closed = ClosedUrl::new();
    let address = closed.as_str().strip_prefix("http://").unwrap();
    let refused = tokio::net::TcpStream::connect(address).await.unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    let taken = std::net::TcpListener::bind(address).unwrap_err();
    assert_eq!(taken.kind(), std::io::ErrorKind::AddrInUse);
}
