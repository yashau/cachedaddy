//! A JWT itself: a JWS in compact form (RFC 7515, RFC 7519), checked against a set of public keys
//! (RFC 7517) and the standard claims. Pure: no clock but the one passed in, no I/O.
//!
//! Only asymmetric algorithms exist here. A key is used only for the algorithms of its own type
//! (an RSA key for `RS*` and `PS*`, a P-256 key for `ES256`, and so on), never as an HMAC secret,
//! and never for an algorithm its own `alg` does not name, so a token cannot choose how a key is
//! read (the "algorithm confusion" of RFC 8725 section 2.1). Keys come only from the configured
//! key set: a token's `jwk`, `jku`, `x5u` and `x5c` headers are never followed.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The claims of a verified token.
pub type Claims = Map<String, Value>;

/// A signature algorithm a token may use (RFC 7518 section 3, RFC 8037).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Algorithm {
    /// RSASSA-PKCS1-v1_5 with SHA-256.
    Rs256,
    /// RSASSA-PKCS1-v1_5 with SHA-384.
    Rs384,
    /// RSASSA-PKCS1-v1_5 with SHA-512.
    Rs512,
    /// RSASSA-PSS with SHA-256.
    Ps256,
    /// RSASSA-PSS with SHA-384.
    Ps384,
    /// RSASSA-PSS with SHA-512.
    Ps512,
    /// ECDSA on P-256 with SHA-256.
    Es256,
    /// ECDSA on P-384 with SHA-384.
    Es384,
    /// Ed25519.
    EdDsa,
}

impl Algorithm {
    /// Every algorithm, in the order they are listed.
    pub const ALL: [Self; 9] = [
        Self::Rs256,
        Self::Rs384,
        Self::Rs512,
        Self::Ps256,
        Self::Ps384,
        Self::Ps512,
        Self::Es256,
        Self::Es384,
        Self::EdDsa,
    ];

    /// The RSA PKCS#1 algorithms, which GitHub's runtime tokens use.
    pub const RSA_PKCS1: [Self; 3] = [Self::Rs256, Self::Rs384, Self::Rs512];

    /// Its JOSE name (`alg`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Ps256 => "PS256",
            Self::Ps384 => "PS384",
            Self::Ps512 => "PS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
            Self::EdDsa => "EdDSA",
        }
    }

    /// The algorithm a JOSE name names, if it is one of these.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|alg| alg.name() == name)
    }

    /// The type of key it takes.
    const fn key_type(self) -> KeyType {
        match self {
            Self::Rs256 | Self::Rs384 | Self::Rs512 | Self::Ps256 | Self::Ps384 | Self::Ps512 => {
                KeyType::Rsa
            }
            Self::Es256 => KeyType::P256,
            Self::Es384 => KeyType::P384,
            Self::EdDsa => KeyType::Ed25519,
        }
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl From<Algorithm> for String {
    fn from(alg: Algorithm) -> Self {
        alg.name().to_owned()
    }
}

impl TryFrom<String> for Algorithm {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        if let Some(alg) = Self::from_name(&name) {
            return Ok(alg);
        }
        let all = names(&Self::ALL);
        Err(match name.as_str() {
            "HS256" | "HS384" | "HS512" => format!(
                "{name} signs with a shared secret, which a verifier must not hold; one of {all}"
            ),
            "none" => format!("`none` is an unsigned token; one of {all}"),
            _ => format!("unknown algorithm {name:?}; one of {all}"),
        })
    }
}

/// `RS256, RS384, RS512`.
#[must_use]
pub fn names(algorithms: &[Algorithm]) -> String {
    algorithms
        .iter()
        .map(|alg| alg.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The type of a public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyType {
    Rsa,
    P256,
    P384,
    Ed25519,
}

impl KeyType {
    const fn name(self) -> &'static str {
        match self {
            Self::Rsa => "RSA",
            Self::P256 => "P-256",
            Self::P384 => "P-384",
            Self::Ed25519 => "Ed25519",
        }
    }
}

/// The key types `algorithms` take, as words: `RSA`, `RSA or P-256`.
#[must_use]
pub fn key_types(algorithms: &[Algorithm]) -> String {
    let mut types: Vec<&str> = Vec::new();
    for alg in algorithms {
        let name = alg.key_type().name();
        if !types.contains(&name) {
            types.push(name);
        }
    }
    types.join(" or ")
}

/// A public key's material.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Material {
    /// The modulus and exponent, big-endian.
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// An uncompressed point (`04 || x || y`).
    P256(Vec<u8>),
    /// An uncompressed point (`04 || x || y`).
    P384(Vec<u8>),
    /// The 32-byte public key.
    Ed25519(Vec<u8>),
}

impl Material {
    const fn key_type(&self) -> KeyType {
        match self {
            Self::Rsa { .. } => KeyType::Rsa,
            Self::P256(_) => KeyType::P256,
            Self::P384(_) => KeyType::P384,
            Self::Ed25519(_) => KeyType::Ed25519,
        }
    }
}

/// One public signing key of an issuer's set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// Its `kid`, if it has one.
    pub id: Option<String>,
    /// The algorithm it is published for (`alg`), if it names one: a token of another is not
    /// checked against it.
    alg: Option<String>,
    material: Material,
}

impl Key {
    /// Whether a token signed with `alg` may be checked against this key.
    fn takes(&self, alg: Algorithm) -> bool {
        self.material.key_type() == alg.key_type()
            && self.alg.as_deref().is_none_or(|own| own == alg.name())
    }

    /// Whether `signature` over `signed` verifies with this key under `alg`.
    fn verifies(&self, alg: Algorithm, signed: &[u8], signature: &[u8]) -> bool {
        let rsa = |parameters: &'static signature::RsaParameters, n: &[u8], e: &[u8]| {
            RsaPublicKeyComponents { n, e }
                .verify(parameters, signed, signature)
                .is_ok()
        };
        match (&self.material, alg) {
            (Material::Rsa { n, e }, Algorithm::Rs256) => {
                rsa(&signature::RSA_PKCS1_2048_8192_SHA256, n, e)
            }
            (Material::Rsa { n, e }, Algorithm::Rs384) => {
                rsa(&signature::RSA_PKCS1_2048_8192_SHA384, n, e)
            }
            (Material::Rsa { n, e }, Algorithm::Rs512) => {
                rsa(&signature::RSA_PKCS1_2048_8192_SHA512, n, e)
            }
            (Material::Rsa { n, e }, Algorithm::Ps256) => {
                rsa(&signature::RSA_PSS_2048_8192_SHA256, n, e)
            }
            (Material::Rsa { n, e }, Algorithm::Ps384) => {
                rsa(&signature::RSA_PSS_2048_8192_SHA384, n, e)
            }
            (Material::Rsa { n, e }, Algorithm::Ps512) => {
                rsa(&signature::RSA_PSS_2048_8192_SHA512, n, e)
            }
            (Material::P256(point), Algorithm::Es256) => {
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(signed, signature)
                    .is_ok()
            }
            (Material::P384(point), Algorithm::Es384) => {
                UnparsedPublicKey::new(&signature::ECDSA_P384_SHA384_FIXED, point)
                    .verify(signed, signature)
                    .is_ok()
            }
            (Material::Ed25519(public), Algorithm::EdDsa) => {
                UnparsedPublicKey::new(&signature::ED25519, public)
                    .verify(signed, signature)
                    .is_ok()
            }
            _ => false,
        }
    }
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
    key_ops: Option<Vec<String>>,
    alg: Option<String>,
    crv: Option<String>,
    n: Option<String>,
    e: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

fn base64url(text: Option<String>) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text?.trim_end_matches('=')).ok()
}

impl Jwk {
    fn material(self) -> Option<Material> {
        let point = |x: Vec<u8>, y: Vec<u8>, size: usize| {
            (x.len() == size && y.len() == size).then(|| [&[4u8][..], &x, &y].concat())
        };
        match (self.kty.as_str(), self.crv.as_deref()) {
            ("RSA", _) => Some(Material::Rsa {
                n: base64url(self.n)?,
                e: base64url(self.e)?,
            }),
            ("EC", Some("P-256")) => Some(Material::P256(point(
                base64url(self.x)?,
                base64url(self.y)?,
                32,
            )?)),
            ("EC", Some("P-384")) => Some(Material::P384(point(
                base64url(self.x)?,
                base64url(self.y)?,
                48,
            )?)),
            ("OKP", Some("Ed25519")) => {
                let x = base64url(self.x)?;
                (x.len() == 32).then_some(Material::Ed25519(x))
            }
            _ => None,
        }
    }
}

/// The signing keys of a JWK Set document that `algorithms` can use; keys of other types, curves
/// or uses (`use` other than `sig`, `key_ops` without `verify`), and private keys' extra members
/// alike, are skipped.
///
/// # Errors
///
/// If the document is not a JWK Set.
pub fn parse_jwks(document: &[u8], algorithms: &[Algorithm]) -> Result<Vec<Key>, String> {
    let set: Jwks = serde_json::from_slice(document)
        .map_err(|error| format!("the issuer's key set is not a JWK Set: {error}"))?;
    Ok(set
        .keys
        .into_iter()
        .filter(|jwk| jwk.usage.as_deref().is_none_or(|u| u == "sig"))
        .filter(|jwk| {
            jwk.key_ops
                .as_ref()
                .is_none_or(|ops| ops.iter().any(|op| op == "verify"))
        })
        .filter_map(|jwk| {
            let (id, alg) = (jwk.kid.clone(), jwk.alg.clone());
            let key = Key {
                id,
                alg,
                material: jwk.material()?,
            };
            algorithms
                .iter()
                .any(|&algorithm| key.takes(algorithm))
                .then_some(key)
        })
        .collect())
}

/// Why a token is refused. Never holds the token or a claim's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not a compact JWS, or its parts are not base64url JSON.
    Malformed(&'static str),
    /// An algorithm not allowed (`none` and HMAC included); the allowed ones.
    Algorithm(String),
    /// A `crit` header: an extension this verifier does not understand (RFC 7515 4.1.11).
    Critical,
    /// No key of the set has its `kid` for its algorithm.
    UnknownKey,
    /// It names no `kid` and the set has several keys for its algorithm: which one signed it is
    /// not guessed.
    NoKeyId,
    /// A key matched but the signature does not verify.
    Signature,
    /// `iss` is not the configured issuer.
    Issuer,
    /// `aud` does not hold the required audience.
    Audience,
    /// Past `exp` (with the leeway), or no `exp`.
    Expired,
    /// Before `nbf` (with the leeway).
    NotYetValid,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(what) => f.write_str(what),
            Self::Algorithm(allowed) => {
                write!(
                    f,
                    "the token is not signed with an allowed algorithm ({allowed})"
                )
            }
            Self::Critical => f.write_str("the token names critical extensions (crit)"),
            Self::UnknownKey => {
                f.write_str("the token is signed by a key the issuer does not publish")
            }
            Self::NoKeyId => {
                f.write_str("the token names no key (kid) and the issuer publishes several")
            }
            Self::Signature => f.write_str("the token's signature does not verify"),
            Self::Issuer => f.write_str("the token is from another issuer"),
            Self::Audience => f.write_str("the token is for another audience"),
            Self::Expired => f.write_str("the token has expired"),
            Self::NotYetValid => f.write_str("the token is not valid yet"),
        }
    }
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
    crit: Option<Value>,
}

/// The `kid` a token's header names, if it can be read: the key to look for. A token whose
/// header names an algorithm not allowed, or critical extensions, is refused here, before any
/// key is looked up (or fetched) for it.
///
/// # Errors
///
/// [`Refusal::Algorithm`] or [`Refusal::Critical`].
pub fn key_id(token: &str, algorithms: &[Algorithm]) -> Result<Option<String>, Refusal> {
    let Some(header) = token
        .split('.')
        .next()
        .and_then(|header| URL_SAFE_NO_PAD.decode(header.trim_end_matches('=')).ok())
        .and_then(|bytes| serde_json::from_slice::<Header>(&bytes).ok())
    else {
        // Unreadable: [`verify`] says why, without a key.
        return Ok(None);
    };
    if !Algorithm::from_name(&header.alg).is_some_and(|alg| algorithms.contains(&alg)) {
        return Err(Refusal::Algorithm(names(algorithms)));
    }
    if header.crit.is_some() {
        return Err(Refusal::Critical);
    }
    Ok(header.kid)
}

/// Whether `text` has the shape of a compact JWS (three base64url parts, the first one a JSON
/// object): cheap, for a scheme to pass over other credentials without logging them as bad
/// tokens.
#[must_use]
pub fn looks_like_jws(text: &str) -> bool {
    let mut parts = text.split('.');
    let (Some(header), Some(_), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    // `{"` is `ey` in base64url.
    header.starts_with("ey")
}

/// What [`verify`] checks a token against.
#[derive(Debug, Clone)]
pub struct Rules<'a> {
    /// The algorithms allowed.
    pub algorithms: &'a [Algorithm],
    /// The issuer `iss` must equal.
    pub issuer: &'a str,
    /// The audience `aud` must be or hold; `None` does not check `aud`.
    pub audience: Option<&'a str>,
    /// The clock skew allowed on `exp` and `nbf`.
    pub leeway: Duration,
    /// Now.
    pub now: SystemTime,
}

/// Verifies `token`'s signature against `keys` and its standard claims against `rules`, and
/// returns its claims.
///
/// # Errors
///
/// Why it is refused.
pub fn verify(token: &str, keys: &[Key], rules: &Rules<'_>) -> Result<Claims, Refusal> {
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
    let algorithm = Algorithm::from_name(&header.alg)
        .filter(|alg| rules.algorithms.contains(alg))
        .ok_or_else(|| Refusal::Algorithm(names(rules.algorithms)))?;
    if header.crit.is_some() {
        return Err(Refusal::Critical);
    }
    let signature = decode(signature)
        .map_err(|_| Refusal::Malformed("the token's signature cannot be read"))?;
    let signed = &token[..token.rfind('.').unwrap_or(0)];
    let usable = keys.iter().filter(|key| key.takes(algorithm));
    if header.kid.is_none() && usable.clone().count() > 1 {
        return Err(Refusal::NoKeyId);
    }
    let candidates: Vec<&Key> = usable
        .filter(|key| header.kid.is_none() || key.id == header.kid)
        .collect();
    if candidates.is_empty() {
        return Err(Refusal::UnknownKey);
    }
    if !candidates
        .iter()
        .any(|key| key.verifies(algorithm, signed.as_bytes(), &signature))
    {
        return Err(Refusal::Signature);
    }
    let claims: Claims = decode(payload)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(Refusal::Malformed("the token's claims cannot be read"))?;
    check(&claims, rules)?;
    Ok(claims)
}

fn seconds(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64())
}

fn check(claims: &Claims, rules: &Rules<'_>) -> Result<(), Refusal> {
    if claims.get("iss").and_then(Value::as_str) != Some(rules.issuer) {
        return Err(Refusal::Issuer);
    }
    if let Some(audience) = rules.audience {
        let holds = match claims.get("aud") {
            Some(Value::String(aud)) => aud == audience,
            Some(Value::Array(auds)) => auds.iter().any(|aud| aud.as_str() == Some(audience)),
            _ => false,
        };
        if !holds {
            return Err(Refusal::Audience);
        }
    }
    let now = seconds(rules.now);
    let leeway = rules.leeway.as_secs_f64();
    match claims.get("exp").and_then(Value::as_f64) {
        Some(exp) if now <= exp + leeway => {}
        _ => return Err(Refusal::Expired),
    }
    match claims.get("nbf") {
        None => {}
        Some(nbf) => match nbf.as_f64() {
            Some(nbf) if now + leeway >= nbf => {}
            _ => return Err(Refusal::NotYetValid),
        },
    }
    Ok(())
}
