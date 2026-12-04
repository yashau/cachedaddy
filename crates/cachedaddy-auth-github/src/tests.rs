//! The validator against a local issuer serving a discovery document and a key set, with tokens
//! shaped like GitHub's runtime tokens (decoded from a real run) and signed by test keys.
//!
//! `testdata/*.pem` are throwaway RSA keys made for these tests only.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use cachedaddy_api::{Error, HumanDuration, JobScope, JobTokenValidator, RefScope};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{Config, GithubValidator};

use cachedaddy_jwt::test_issuer::{CURRENT, ROTATED};

fn key_pair(pem: &str) -> RsaKeyPair {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    RsaKeyPair::from_pkcs8(&STANDARD.decode(body).unwrap()).unwrap()
}

fn jwk(pair: &RsaKeyPair, kid: &str) -> Value {
    let public: aws_lc_rs::rsa::PublicKeyComponents<Vec<u8>> = pair.public_key().into();
    json!({
        "kty": "RSA",
        "kid": kid,
        "use": "sig",
        "alg": "RS256",
        "n": URL_SAFE_NO_PAD.encode(&public.n),
        "e": URL_SAFE_NO_PAD.encode(&public.e),
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A token from `header` and `claims`, signed with `pair`.
fn sign(pair: &RsaKeyPair, header: &Value, claims: &Value) -> String {
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let mut signature = vec![0; pair.public_modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// Claims shaped like a real runtime token's (2026-11-29), issued now for a 30 minute job.
fn claims(issuer: &str) -> Value {
    let iat = now();
    json!({
        "IdentityTypeClaim": "System:ServiceIdentity",
        "ac": "[{\"Scope\":\"refs/heads/feature\",\"Permission\":3},{\"Scope\":\"refs/heads/main\",\"Permission\":1}]",
        "acsl": "10",
        "aud": "vso:6ffd4cd6-bd3a-44a6-86cc-bded83adaed8",
        "exp": iat + 2400,
        "iat": iat,
        "iss": issuer,
        "nbf": iat - 300,
        "repository_id": "1475932642",
        "repository_owner_id": "2152657",
        "repository_visibility": "private",
        "runner_type": "self-hosted",
        "scp": "Actions.Results:a:b Actions.GenericRead:00000000-0000-0000-0000-000000000000",
    })
}

fn header(kid: &str) -> Value {
    json!({"alg": "RS256", "kid": kid, "typ": "JWT"})
}

/// A local issuer: its discovery document and key set, both swappable, and how often each was
/// fetched.
struct Issuer {
    address: SocketAddr,
    keys: Arc<Mutex<Value>>,
    up: Arc<AtomicBool>,
    fetches: Arc<AtomicUsize>,
    discovery_names: Arc<Mutex<Option<String>>>,
    /// Where its discovery document says the keys are, if not here.
    keys_at: Arc<Mutex<Option<String>>>,
}

impl Issuer {
    async fn start(keys: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let keys = Arc::new(Mutex::new(keys));
        let up = Arc::new(AtomicBool::new(true));
        let fetches = Arc::new(AtomicUsize::new(0));
        let discovery_names = Arc::new(Mutex::new(None));
        let keys_at: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (k, u, f, d, at) = (
            Arc::clone(&keys),
            Arc::clone(&up),
            Arc::clone(&fetches),
            Arc::clone(&discovery_names),
            Arc::clone(&keys_at),
        );
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (k, u, f, d, at) = (
                    Arc::clone(&k),
                    Arc::clone(&u),
                    Arc::clone(&f),
                    Arc::clone(&d),
                    Arc::clone(&at),
                );
                tokio::spawn(async move {
                    let service = service_fn(move |request: hyper::Request<Incoming>| {
                        let (k, u, f, d, at) = (
                            Arc::clone(&k),
                            Arc::clone(&u),
                            Arc::clone(&f),
                            Arc::clone(&d),
                            Arc::clone(&at),
                        );
                        async move {
                            let base = format!("http://{address}");
                            let (status, body) = if u.load(Ordering::SeqCst) {
                                match request.uri().path() {
                                    "/.well-known/openid-configuration" => {
                                        let issuer = d
                                            .lock()
                                            .unwrap()
                                            .clone()
                                            .unwrap_or_else(|| base.clone());
                                        let jwks_uri =
                                            at.lock().unwrap().clone().unwrap_or_else(|| {
                                                format!("{base}/.well-known/jwks")
                                            });
                                        (
                                            200,
                                            json!({"issuer": issuer, "jwks_uri": jwks_uri})
                                                .to_string(),
                                        )
                                    }
                                    "/.well-known/jwks" => {
                                        f.fetch_add(1, Ordering::SeqCst);
                                        (200, k.lock().unwrap().to_string())
                                    }
                                    _ => (404, String::new()),
                                }
                            } else {
                                (500, String::new())
                            };
                            let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
                            *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap();
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            address,
            keys,
            up,
            fetches,
            discovery_names,
            keys_at,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

fn config(issuer: &str) -> Config {
    Config {
        issuer: issuer.to_owned(),
        // Long enough that nothing in a test races the background refresh.
        refresh: HumanDuration(Duration::from_hours(1)),
        ..Config::default()
    }
}

fn expected() -> JobScope {
    JobScope {
        repository: "1475932642".to_owned(),
        refs: vec![
            RefScope {
                git_ref: "refs/heads/feature".to_owned(),
                read: true,
                write: true,
            },
            RefScope {
                git_ref: "refs/heads/main".to_owned(),
                read: true,
                write: false,
            },
        ],
    }
}

async fn refused(validator: &GithubValidator, token: String) -> String {
    match validator.validate(token).await {
        Err(Error::Unauthenticated(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_github_shaped_token_is_verified_and_its_scopes_returned() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let token = sign(&current, &header("k1"), &claims(&issuer.url()));
    assert_eq!(validator.validate(token).await.unwrap(), expected());
    // A numeric repository id is read too.
    let mut numeric = claims(&issuer.url());
    numeric["repository_id"] = json!(1_475_932_642_u64);
    let token = sign(&current, &header("k1"), &numeric);
    assert_eq!(
        validator.validate(token).await.unwrap().repository,
        "1475932642"
    );
    assert_eq!(issuer.fetches(), 1, "the keys are fetched once, at start");
}

#[tokio::test]
async fn bad_tokens_are_refused() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let url = issuer.url();
    let validator = GithubValidator::start(config(&url)).await.unwrap();
    let good = || claims(&url);
    let with = |change: &dyn Fn(&mut Value)| {
        let mut claims = good();
        change(&mut claims);
        sign(&current, &header("k1"), &claims)
    };

    // Another payload under a good signature.
    let token = sign(&current, &header("k1"), &good());
    let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
    let mut forged = good();
    forged["repository_id"] = json!("1");
    parts[1] = URL_SAFE_NO_PAD.encode(forged.to_string());
    assert!(
        refused(&validator, parts.join("."))
            .await
            .contains("signature")
    );
    // Signed by a key the issuer does not publish, under its kid.
    let impostor = sign(&rotated, &header("k1"), &good());
    assert!(refused(&validator, impostor).await.contains("signature"));
    // No algorithm, or a shared secret's.
    for alg in ["none", "HS256", "ES256"] {
        let header = json!({"alg": alg, "kid": "k1"});
        let token = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(good().to_string())
        );
        assert!(refused(&validator, token).await.contains("RS256"), "{alg}");
    }
    assert!(
        refused(&validator, "not a token".to_owned())
            .await
            .contains("JWS")
    );
    assert!(refused(&validator, String::new()).await.contains("JWS"));
    // Another issuer, with or without a trailing slash.
    let token = with(&|c| c["iss"] = json!("https://token.example"));
    assert!(refused(&validator, token).await.contains("issuer"));
    let token = with(&|c| c["iss"] = json!(format!("{url}/")));
    assert!(refused(&validator, token).await.contains("issuer"));
    // Expired beyond the 60 s leeway, or with no expiry; not valid yet.
    let token = with(&|c| c["exp"] = json!(now() - 61));
    assert!(refused(&validator, token).await.contains("expired"));
    let token = with(&|c| {
        c.as_object_mut().unwrap().remove("exp");
    });
    assert!(refused(&validator, token).await.contains("expired"));
    let token = with(&|c| c["nbf"] = json!(now() + 120));
    assert!(refused(&validator, token).await.contains("not valid yet"));
    // No cache scopes.
    for ac in [
        Value::Null,
        json!("not json"),
        json!("[]"),
        json!("[{\"Scope\":\"refs/heads/main\",\"Permission\":0}]"),
        json!("[{\"Scope\":\"refs/heads/main\",\"Permission\":-1}]"),
        json!("[{\"Scope\":\"\",\"Permission\":3}]"),
    ] {
        let token = with(&|c| c["ac"] = ac.clone());
        assert!(refused(&validator, token).await.contains("scopes"), "{ac}");
    }
    let token = with(&|c| c["repository_id"] = json!(""));
    assert!(refused(&validator, token).await.contains("repository"));
}

#[tokio::test]
async fn the_leeway_covers_clock_skew_and_no_more() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let mut late = claims(&issuer.url());
    late["exp"] = json!(now() - 30);
    assert!(
        validator
            .validate(sign(&current, &header("k1"), &late))
            .await
            .is_ok()
    );
    let mut early = claims(&issuer.url());
    early["nbf"] = json!(now() + 30);
    assert!(
        validator
            .validate(sign(&current, &header("k1"), &early))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_new_key_is_fetched_once_and_unknown_ones_at_most_once_a_cooldown() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    assert_eq!(issuer.fetches(), 1);
    // The issuer rotates: tokens signed by the new key, from many jobs at once.
    *issuer.keys.lock().unwrap() = json!({"keys": [jwk(&current, "k1"), jwk(&rotated, "k2")]});
    let token = sign(&rotated, &header("k2"), &claims(&issuer.url()));
    let checks: Vec<_> = (0..16)
        .map(|_| {
            let (validator, token) = (Arc::clone(&validator), token.clone());
            tokio::spawn(async move { validator.validate(token).await })
        })
        .collect();
    for check in checks {
        assert_eq!(check.await.unwrap().unwrap(), expected());
    }
    assert_eq!(
        issuer.fetches(),
        2,
        "one fetch for every request naming the new key"
    );
    // A key the issuer does not have, within the cooldown of the rotation's fetch: not fetched
    // again yet, so unavailable (the client retries), never accepted.
    let unknown = sign(&rotated, &header("k3"), &claims(&issuer.url()));
    for _ in 0..3 {
        assert!(matches!(
            validator.validate(unknown.clone()).await,
            Err(Error::Unavailable(_))
        ));
    }
    assert_eq!(issuer.fetches(), 2);
}

#[tokio::test]
async fn a_key_the_issuer_does_not_publish_is_refused_once_fetched() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let validator = GithubValidator::start(Config {
        cooldown: HumanDuration(Duration::ZERO),
        ..config(&issuer.url())
    })
    .await
    .unwrap();
    let unknown = sign(&rotated, &header("k3"), &claims(&issuer.url()));
    assert!(
        refused(&validator, unknown)
            .await
            .contains("does not publish")
    );
    assert_eq!(issuer.fetches(), 2, "fetched once more for the unknown key");
    // A token without a kid is tried against every key.
    let bare = sign(&current, &json!({"alg": "RS256"}), &claims(&issuer.url()));
    assert_eq!(validator.validate(bare).await.unwrap(), expected());
}

#[tokio::test]
async fn an_unreachable_issuer_is_unavailable_until_keys_are_known_then_they_stay() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    issuer.up.store(false, Ordering::SeqCst);
    let validator = GithubValidator::start(Config {
        cooldown: HumanDuration(Duration::ZERO),
        ..config(&issuer.url())
    })
    .await
    .unwrap();
    let token = sign(&current, &header("k1"), &claims(&issuer.url()));
    assert!(matches!(
        validator.validate(token.clone()).await,
        Err(Error::Unavailable(_))
    ));
    issuer.up.store(true, Ordering::SeqCst);
    assert_eq!(validator.validate(token.clone()).await.unwrap(), expected());
    // Down again: the keys already known keep verifying.
    issuer.up.store(false, Ordering::SeqCst);
    assert_eq!(validator.validate(token).await.unwrap(), expected());
    // A new key cannot be checked while the issuer is down: unavailable, not refused.
    let rotated = key_pair(ROTATED);
    let new = sign(&rotated, &header("k2"), &claims(&issuer.url()));
    assert!(matches!(
        validator.validate(new).await,
        Err(Error::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_discovery_document_naming_another_issuer_is_not_trusted() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    *issuer.discovery_names.lock().unwrap() = Some("https://token.example".to_owned());
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let token = sign(&current, &header("k1"), &claims(&issuer.url()));
    assert!(matches!(
        validator.validate(token).await,
        Err(Error::Unavailable(_))
    ));
    assert_eq!(issuer.fetches(), 0);
}

#[tokio::test]
async fn pinned_keys_need_no_network() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("jwks.json");
    std::fs::write(&file, json!({"keys": [jwk(&current, "k1")]}).to_string()).unwrap();
    // An issuer nothing answers at: the pinned file is all there is.
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", socket.local_addr().unwrap())
    };
    let validator = GithubValidator::start(Config {
        jwks_file: Some(file),
        ..config(&closed)
    })
    .await
    .unwrap();
    let token = sign(&current, &header("k1"), &claims(&closed));
    assert_eq!(validator.validate(token).await.unwrap(), expected());
    // A key not pinned is refused outright: there is nowhere to fetch it from.
    let new = sign(&rotated, &header("k2"), &claims(&closed));
    assert!(refused(&validator, new).await.contains("does not publish"));

    let empty = dir.path().join("empty.json");
    std::fs::write(&empty, r#"{"keys": []}"#).unwrap();
    let error = GithubValidator::start(Config {
        jwks_file: Some(empty),
        ..config(&closed)
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("no RSA signing key"), "{error}");
}

#[test]
fn the_defaults_are_githubs() {
    let config: Config = toml::from_str("").unwrap();
    assert_eq!(config, Config::default());
    assert_eq!(config.issuer, "https://token.actions.githubusercontent.com");
    assert_eq!(config.leeway.0, Duration::from_secs(60));
    assert!(
        toml::from_str::<Config>("audiences = \"x\"").is_err(),
        "unknown keys are refused"
    );
}

#[tokio::test]
async fn algorithm_confusion_is_refused() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(json!({"alg": "HS256", "kid": "k1"}).to_string()),
        URL_SAFE_NO_PAD.encode(claims(&issuer.url()).to_string())
    );
    // HMAC keyed with the public key's bytes, as published: the modulus, and the whole JWK.
    let public: aws_lc_rs::rsa::PublicKeyComponents<Vec<u8>> = current.public_key().into();
    for secret in [
        public.n.clone(),
        jwk(&current, "k1").to_string().into_bytes(),
    ] {
        let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, &secret);
        let tag = aws_lc_rs::hmac::sign(&key, signed.as_bytes());
        let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()));
        assert!(refused(&validator, token).await.contains("RS256"));
    }
    let none = format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(json!({"alg": "none"}).to_string()),
        URL_SAFE_NO_PAD.encode(claims(&issuer.url()).to_string())
    );
    assert!(refused(&validator, none).await.contains("RS256"));
}

#[tokio::test]
async fn a_token_without_a_kid_is_refused_when_the_issuer_publishes_several_keys() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1"), jwk(&rotated, "k2")]})).await;
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let bare = sign(&current, &json!({"alg": "RS256"}), &claims(&issuer.url()));
    assert!(refused(&validator, bare).await.contains("names no key"));
}

#[tokio::test]
async fn a_key_published_for_another_use_or_algorithm_is_not_used() {
    let current = key_pair(CURRENT);
    let rotated = key_pair(ROTATED);
    let mut encryption = jwk(&current, "k1");
    encryption["use"] = json!("enc");
    let mut other_alg = jwk(&current, "k3");
    other_alg["alg"] = json!("RS512");
    let issuer = Issuer::start(json!({"keys": [encryption, other_alg, jwk(&rotated, "k2")]})).await;
    let validator = GithubValidator::start(Config {
        cooldown: HumanDuration(Duration::ZERO),
        ..config(&issuer.url())
    })
    .await
    .unwrap();
    let as_encryption_key = sign(&current, &header("k1"), &claims(&issuer.url()));
    assert!(
        refused(&validator, as_encryption_key)
            .await
            .contains("does not publish")
    );
    let as_rs512_key = sign(&current, &header("k3"), &claims(&issuer.url()));
    assert!(
        refused(&validator, as_rs512_key)
            .await
            .contains("does not publish")
    );
    let good = sign(&rotated, &header("k2"), &claims(&issuer.url()));
    assert_eq!(validator.validate(good).await.unwrap(), expected());
}

#[tokio::test]
async fn keys_at_another_origin_than_the_issuers_are_not_fetched() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    // Another server, holding keys the attacker controls, named by the discovery document.
    let elsewhere = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    *issuer.keys_at.lock().unwrap() = Some(format!("{}/.well-known/jwks", elsewhere.url()));
    let validator = GithubValidator::start(config(&issuer.url())).await.unwrap();
    let token = sign(&current, &header("k1"), &claims(&issuer.url()));
    match validator.validate(token).await {
        Err(Error::Unavailable(reason)) => assert!(reason.contains("another origin"), "{reason}"),
        other => panic!("expected unavailable, got {other:?}"),
    }
    assert_eq!(
        elsewhere.fetches(),
        0,
        "the other origin's keys are never fetched"
    );
    assert_eq!(issuer.fetches(), 0);
}

/// Claims shaped like the ID token a job with `id-token: write` requests (2026-12-04): the same
/// issuer and keys as runtime tokens, the repository too, but no `scp` and no `ac`.
fn id_token_claims(issuer: &str, aud: &str) -> Value {
    let iat = now();
    json!({
        "aud": aud,
        "exp": iat + 300,
        "iat": iat,
        "iss": issuer,
        "jti": "6b1c6f2e-0000-0000-0000-000000000000",
        "nbf": iat - 300,
        "ref": "refs/heads/main",
        "repository": "example-org/example",
        "repository_id": "1475932642",
        "repository_owner": "example-org",
        "repository_owner_id": "2152657",
        "sub": "repo:example-org/example:ref:refs/heads/main",
    })
}

#[tokio::test]
async fn tokens_of_the_same_issuer_that_are_not_runtime_tokens_are_refused() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let url = issuer.url();
    let validator = GithubValidator::start(config(&url)).await.unwrap();
    // An ID token with its default audience (the owner's URL), or one the job chose.
    for aud in [
        "https://github.com/example-org",
        "https://cache.example.org",
    ] {
        let token = sign(&current, &header("k1"), &id_token_claims(&url, aud));
        assert!(
            refused(&validator, token).await.contains("audience"),
            "{aud}"
        );
    }
    // An ID token asked for with a results-service audience: no results scope.
    let vso = "vso:6ffd4cd6-bd3a-44a6-86cc-bded83adaed8";
    let token = sign(&current, &header("k1"), &id_token_claims(&url, vso));
    assert!(
        refused(&validator, token)
            .await
            .contains("results-service scope")
    );
    // ... even with cache scopes in it: the results scope is still missing.
    let mut with_ac = id_token_claims(&url, vso);
    with_ac["ac"] = claims(&url)["ac"].clone();
    let token = sign(&current, &header("k1"), &with_ac);
    assert!(
        refused(&validator, token)
            .await
            .contains("results-service scope")
    );
    let with = |change: &dyn Fn(&mut Value)| {
        let mut claims = claims(&url);
        change(&mut claims);
        sign(&current, &header("k1"), &claims)
    };
    // A runtime token's other scopes, without the results service's.
    let token = with(&|c| c["scp"] = json!("Actions.Runner:a:b Actions.GenericRead:c"));
    assert!(
        refused(&validator, token)
            .await
            .contains("results-service scope")
    );
    for aud in [
        json!(null),
        json!("vso:"),
        json!(["https://example.org"]),
        json!(7),
    ] {
        let token = with(&|c| c["aud"] = aud.clone());
        assert!(
            refused(&validator, token).await.contains("audience"),
            "{aud}"
        );
    }
    // An audience list holding the results service's is taken.
    let token = with(&|c| c["aud"] = json!(["https://example.org", "vso:1"]));
    assert_eq!(validator.validate(token).await.unwrap(), expected());
}

#[tokio::test]
async fn an_audience_set_must_be_the_tokens_exactly() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let url = issuer.url();
    let validator = GithubValidator::start(Config {
        audience: Some("vso:6ffd4cd6-bd3a-44a6-86cc-bded83adaed8".to_owned()),
        ..config(&url)
    })
    .await
    .unwrap();
    let token = sign(&current, &header("k1"), &claims(&url));
    assert_eq!(validator.validate(token).await.unwrap(), expected());
    let mut other = claims(&url);
    other["aud"] = json!("vso:00000000-0000-0000-0000-000000000000");
    let token = sign(&current, &header("k1"), &other);
    assert!(refused(&validator, token).await.contains("audience"));
}

#[tokio::test]
async fn owners_and_repositories_limit_who_may_use_the_cache() {
    let current = key_pair(CURRENT);
    let issuer = Issuer::start(json!({"keys": [jwk(&current, "k1")]})).await;
    let url = issuer.url();
    let start = |owners: &[&str], repositories: &[&str]| {
        GithubValidator::start(Config {
            repository_owner_ids: owners.iter().map(|&o| o.to_owned()).collect(),
            repository_ids: repositories.iter().map(|&r| r.to_owned()).collect(),
            ..config(&url)
        })
    };
    let token = |change: &dyn Fn(&mut Value)| {
        let mut claims = claims(&url);
        change(&mut claims);
        sign(&current, &header("k1"), &claims)
    };
    let owners = start(&["1", "2152657"], &[]).await.unwrap();
    assert_eq!(owners.validate(token(&|_| {})).await.unwrap(), expected());
    // A numeric owner id is read too.
    let numeric = token(&|c| c["repository_owner_id"] = json!(2_152_657_u64));
    assert_eq!(owners.validate(numeric).await.unwrap(), expected());
    // Another owner's job, or a token naming no owner.
    let other = token(&|c| c["repository_owner_id"] = json!("9"));
    assert!(refused(&owners, other).await.contains("owner"));
    let none = token(&|c| {
        c.as_object_mut().unwrap().remove("repository_owner_id");
    });
    assert!(refused(&owners, none).await.contains("owner"));

    let repositories = start(&["2152657"], &["1475932642"]).await.unwrap();
    assert_eq!(
        repositories.validate(token(&|_| {})).await.unwrap(),
        expected()
    );
    let other = token(&|c| c["repository_id"] = json!("1475932643"));
    assert!(
        refused(&repositories, other)
            .await
            .contains("repository is not")
    );
}

#[test]
fn owner_and_repository_ids_are_numeric() {
    let config: Config =
        toml::from_str("repository_owner_ids = [2152657, \"1\"]\nrepository_ids = [\"42\"]")
            .unwrap();
    assert_eq!(config.repository_owner_ids, ["2152657", "1"]);
    assert_eq!(config.repository_ids, ["42"]);
    for bad in [
        "repository_owner_ids = [\"example-org\"]",
        "repository_ids = [\"\"]",
        "repository_ids = [-1]",
    ] {
        assert!(toml::from_str::<Config>(bad).is_err(), "{bad}");
    }
    // Printed back as they are read.
    let printed = toml::to_string(&config).unwrap();
    assert!(
        printed.contains("repository_owner_ids = [\"2152657\", \"1\"]"),
        "{printed}"
    );
    assert!(
        !toml::to_string(&Config::default())
            .unwrap()
            .contains("repository")
    );
}
