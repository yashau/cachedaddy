//! The job token itself: a JWS in compact form, checked against a set of keys. Pure: no clock
//! but the one passed in, no I/O.
//!
//! What GitHub's runtime token is (decoded from a real run, 2026-11-29): `RS256`, with a `kid`
//! naming a key of `https://token.actions.githubusercontent.com/.well-known/jwks`; `iss` that
//! issuer exactly; `nbf` five minutes before `iat`; `exp` the job's timeout plus ten minutes
//! after `iat` (one token for the whole job, never refreshed per step); `aud` a per-run
//! `vso:<guid>`, so it is not checked; `repository_id` as a string; `ac` a JSON *string* holding
//! the cache scopes, `[{"Scope":"refs/heads/main","Permission":3}]`, bit 1 read and bit 2 write.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cachedaddy_api::{JobScope, RefScope};
use ring::signature::{self, RsaPublicKeyComponents};
use serde::Deserialize;

/// Why a token is refused. Never holds the token or a claim's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Not a compact JWS, or its parts are not base64url JSON.
    Malformed(&'static str),
    /// An algorithm other than RS256, RS384 or RS512 (`none` and HMAC included).
    Algorithm,
    /// No key of the set has its `kid` for its algorithm.
    UnknownKey,
    /// It names no `kid` and the set has several keys: which one signed it is not guessed.
    NoKeyId,
    /// A key matched but the signature does not verify.
    Signature,
    /// `iss` is not the configured issuer.
    Issuer,
    /// Past `exp` (with the leeway), or no `exp`.
    Expired,
    /// Before `nbf` (with the leeway).
    NotYetValid,
    /// No `ac` claim, or no scope in it with a permission.
    NoScopes,
    /// No `repository_id` claim.
    NoRepository,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed(what) => what,
            Self::Algorithm => "the token is not signed with RS256, RS384 or RS512",
            Self::UnknownKey => "the token is signed by a key the issuer does not publish",
            Self::NoKeyId => "the token names no key (kid) and the issuer publishes several",
            Self::Signature => "the token's signature does not verify",
            Self::Issuer => "the token is from another issuer",
            Self::Expired => "the token has expired",
            Self::NotYetValid => "the token is not valid yet",
            Self::NoScopes => "the token carries no cache scopes",
            Self::NoRepository => "the token names no repository",
        })
    }
}

/// One RSA public key of the issuer's set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    /// Its `kid`, if it has one.
    pub(crate) id: Option<String>,
    /// The algorithm it is published for (`alg`), if it names one: a token of another is not
    /// checked against it.
    pub(crate) alg: Option<String>,
    /// The modulus, big-endian.
    pub(crate) n: Vec<u8>,
    /// The exponent, big-endian.
    pub(crate) e: Vec<u8>,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    alg: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// The RSA signing keys of a JWK Set document; keys of other types or uses are skipped.
///
/// # Errors
///
/// If the document is not a JWK Set.
pub(crate) fn parse_jwks(document: &[u8]) -> Result<Vec<Key>, String> {
    let set: Jwks = serde_json::from_slice(document)
        .map_err(|error| format!("the issuer's key set is not a JWK Set: {error}"))?;
    Ok(set
        .keys
        .into_iter()
        .filter(|jwk| jwk.kty == "RSA" && jwk.usage.as_deref().is_none_or(|u| u == "sig"))
        .filter_map(|jwk| {
            Some(Key {
                id: jwk.kid,
                alg: jwk.alg,
                n: URL_SAFE_NO_PAD.decode(jwk.n?.trim_end_matches('=')).ok()?,
                e: URL_SAFE_NO_PAD.decode(jwk.e?.trim_end_matches('=')).ok()?,
            })
        })
        .collect())
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    iss: Option<String>,
    exp: Option<f64>,
    nbf: Option<f64>,
    ac: Option<String>,
    repository_id: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Grant {
    #[serde(rename = "Scope")]
    scope: String,
    #[serde(rename = "Permission")]
    permission: i64,
}

/// The `kid` a token's header names, if it can be read: the key to look for.
pub(crate) fn key_id(token: &str) -> Option<String> {
    let header = token.split('.').next()?;
    let header: Header = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
    header.kid
}

/// What [`verify`] checks a token against.
pub(crate) struct Rules<'a> {
    /// The issuer `iss` must equal.
    pub(crate) issuer: &'a str,
    /// The clock skew allowed on `exp` and `nbf`.
    pub(crate) leeway: Duration,
    /// Now.
    pub(crate) now: SystemTime,
}

/// Verifies `token` against `keys` and `rules`, and returns its scope.
///
/// # Errors
///
/// Why it is refused.
pub(crate) fn verify(token: &str, keys: &[Key], rules: &Rules<'_>) -> Result<JobScope, Refusal> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Refusal::Malformed("the token is not a compact JWS"));
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part.trim_end_matches('='));
    let header: Header = decode(header)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(Refusal::Malformed("the token's header cannot be read"))?;
    let algorithm: &'static signature::RsaParameters = match header.alg.as_str() {
        "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
        "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
        "RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
        _ => return Err(Refusal::Algorithm),
    };
    let signature = decode(signature)
        .map_err(|_| Refusal::Malformed("the token's signature cannot be read"))?;
    let signed = &token[..header_and_payload_len(token)];
    if header.kid.is_none() && keys.len() > 1 {
        return Err(Refusal::NoKeyId);
    }
    let candidates: Vec<&Key> = keys
        .iter()
        .filter(|key| header.kid.is_none() || key.id == header.kid)
        .filter(|key| key.alg.as_deref().is_none_or(|alg| alg == header.alg))
        .collect();
    if candidates.is_empty() {
        return Err(Refusal::UnknownKey);
    }
    let verified = candidates.iter().any(|key| {
        RsaPublicKeyComponents {
            n: &key.n,
            e: &key.e,
        }
        .verify(algorithm, signed.as_bytes(), &signature)
        .is_ok()
    });
    if !verified {
        return Err(Refusal::Signature);
    }
    let claims: Claims = decode(payload)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(Refusal::Malformed("the token's claims cannot be read"))?;
    check(&claims, rules)?;
    scope(claims)
}

/// The length of `header.payload`, the signed part.
fn header_and_payload_len(token: &str) -> usize {
    token.rfind('.').unwrap_or(0)
}

fn seconds(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64())
}

fn check(claims: &Claims, rules: &Rules<'_>) -> Result<(), Refusal> {
    if claims.iss.as_deref() != Some(rules.issuer) {
        return Err(Refusal::Issuer);
    }
    let now = seconds(rules.now);
    let leeway = rules.leeway.as_secs_f64();
    match claims.exp {
        Some(exp) if now <= exp + leeway => {}
        _ => return Err(Refusal::Expired),
    }
    if claims.nbf.is_some_and(|nbf| now + leeway < nbf) {
        return Err(Refusal::NotYetValid);
    }
    Ok(())
}

fn scope(claims: Claims) -> Result<JobScope, Refusal> {
    let repository = match claims.repository_id {
        Some(serde_json::Value::String(id)) if !id.is_empty() => id,
        Some(serde_json::Value::Number(id)) => id.to_string(),
        _ => return Err(Refusal::NoRepository),
    };
    let grants: Vec<Grant> = claims
        .ac
        .as_deref()
        .and_then(|ac| serde_json::from_str(ac).ok())
        .ok_or(Refusal::NoScopes)?;
    let refs: Vec<RefScope> = grants
        .into_iter()
        .filter(|grant| !grant.scope.is_empty() && grant.permission > 0)
        .map(|grant| RefScope {
            git_ref: grant.scope,
            read: grant.permission & 1 != 0,
            write: grant.permission & 2 != 0,
        })
        .filter(|scope| scope.read || scope.write)
        .collect();
    if refs.is_empty() {
        return Err(Refusal::NoScopes);
    }
    Ok(JobScope { repository, refs })
}
