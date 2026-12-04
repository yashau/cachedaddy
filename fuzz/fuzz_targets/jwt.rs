//! JSON Web Tokens as the `jwt` and `github` auth schemes read them: a client's bearer token,
//! and the issuer's key set (JWKS) fetched over HTTPS.
//!
//! Structure-aware: `arbitrary` picks a raw token, a key set, or a header and claims that are
//! signed with the target's Ed25519 key. Invariants:
//! - a raw token is never accepted: only the key's signature verifies;
//! - a signed token is accepted exactly when its claims pass the rules (issuer, audience,
//!   expiry, not-before), and then its claims are what was signed;
//! - a token the verifier accepts has the shape [`looks_like_jws`] checks, and its `kid` reads.

#![no_main]

use std::sync::LazyLock;
use std::time::{Duration, UNIX_EPOCH};

use arbitrary::Arbitrary;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cachedaddy_jwt::jws::{self, Algorithm, Key, Rules};
use serde_json::{Map, Value, json};

const ISSUER: &str = "https://issuer.example.org";
const AUDIENCE: &str = "cachedaddy";
/// The verifier's now, in seconds since the epoch.
const NOW: u64 = 1_800_000_000;
const ALGORITHMS: &[Algorithm] = &[Algorithm::EdDsa, Algorithm::Rs256, Algorithm::Es256];

struct Signer {
    pair: Ed25519KeyPair,
    keys: Vec<Key>,
}

static SIGNER: LazyLock<Signer> = LazyLock::new(|| {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).expect("an Ed25519 seed");
    let jwks = json!({"keys": [{
        "kty": "OKP",
        "crv": "Ed25519",
        "kid": "k1",
        "x": URL_SAFE_NO_PAD.encode(pair.public_key().as_ref()),
    }]});
    let keys = jws::parse_jwks(jwks.to_string().as_bytes(), ALGORITHMS).expect("the key set");
    assert_eq!(keys.len(), 1);
    Signer { pair, keys }
});

#[derive(Debug, Arbitrary)]
enum Input {
    Raw(String),
    Jwks(Vec<u8>),
    Signed {
        kid: Option<String>,
        /// Extra header parameters, as JSON text.
        header: String,
        /// The claims, as JSON text; an object or not.
        claims: String,
        audience: bool,
        leeway: u8,
    },
}

libfuzzer_sys::fuzz_target!(|input: Input| {
    let signer = &*SIGNER;
    match input {
        Input::Raw(token) => {
            let _ = jws::key_id(&token, ALGORITHMS);
            let _ = jws::looks_like_jws(&token);
            let verified = jws::verify(&token, &signer.keys, &rules(true, 60));
            assert!(
                verified.is_err(),
                "an unsigned token was accepted: {token:?}"
            );
        }
        Input::Jwks(document) => {
            let _ = jws::parse_jwks(&document, ALGORITHMS);
        }
        Input::Signed {
            kid,
            header,
            claims,
            audience,
            leeway,
        } => {
            let mut fields: Map<String, Value> = serde_json::from_str(&header).unwrap_or_default();
            fields.insert("alg".to_owned(), json!("EdDSA"));
            match kid {
                Some(kid) => fields.insert("kid".to_owned(), json!(kid)),
                None => fields.remove("kid"),
            };
            let header = Value::Object(fields);
            let signing = format!(
                "{}.{}",
                URL_SAFE_NO_PAD.encode(header.to_string()),
                URL_SAFE_NO_PAD.encode(&claims)
            );
            let signature = signer.pair.sign(signing.as_bytes());
            let token = format!("{signing}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()));
            let rules = rules(audience, leeway);
            let verified = jws::verify(&token, &signer.keys, &rules);
            let expected = expected(&header, &claims, &rules);
            assert_eq!(
                verified.is_ok(),
                expected,
                "{header} {claims:?}: verify says {verified:?}"
            );
            if let Ok(verified) = verified {
                assert!(jws::looks_like_jws(&token));
                assert!(jws::key_id(&token, ALGORITHMS).is_ok());
                let signed: Value = serde_json::from_str(&claims).expect("accepted claims parse");
                assert_eq!(Value::Object(verified), signed);
            }
        }
    }
});

fn rules(audience: bool, leeway: u8) -> Rules<'static> {
    Rules {
        algorithms: ALGORITHMS,
        issuer: ISSUER,
        audience: audience.then_some(AUDIENCE),
        leeway: Duration::from_secs(u64::from(leeway)),
        now: UNIX_EPOCH + Duration::from_secs(NOW),
    }
}

/// Whether a token with this header and these claims, signed by the key, should be accepted:
/// the rules written out apart from the verifier.
#[expect(
    clippy::cast_precision_loss,
    reason = "the verifier compares seconds as f64 too"
)]
fn expected(header: &Value, claims: &str, rules: &Rules<'_>) -> bool {
    if header.get("crit").is_some() {
        return false;
    }
    if header.get("kid").is_some_and(|kid| kid != "k1") {
        return false;
    }
    let Ok(Value::Object(claims)) = serde_json::from_str::<Value>(claims) else {
        return false;
    };
    if claims.get("iss").and_then(Value::as_str) != Some(ISSUER) {
        return false;
    }
    if rules.audience.is_some() {
        let holds = match claims.get("aud") {
            Some(Value::String(aud)) => aud == AUDIENCE,
            Some(Value::Array(auds)) => auds.iter().any(|aud| aud.as_str() == Some(AUDIENCE)),
            _ => false,
        };
        if !holds {
            return false;
        }
    }
    let now = NOW as f64;
    let leeway = rules.leeway.as_secs_f64();
    if !claims
        .get("exp")
        .and_then(Value::as_f64)
        .is_some_and(|exp| now <= exp + leeway)
    {
        return false;
    }
    claims
        .get("nbf")
        .is_none_or(|nbf| nbf.as_f64().is_some_and(|nbf| now + leeway >= nbf))
}
