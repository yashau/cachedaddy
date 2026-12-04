//! For tests only (this crate's and the token checks built on it): a local issuer serving a
//! discovery document and a key set, both swappable, and test keys of every type that sign
//! tokens.
//!
//! `testdata/*.pem` are throwaway RSA keys made for these tests only; the EC and Ed25519 keys are
//! made afresh by each test.

#![allow(clippy::missing_panics_doc, clippy::unwrap_used, clippy::expect_used)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{self, EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, RsaKeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// A throwaway RSA key.
pub const CURRENT: &str = include_str!("../testdata/current.pem");
/// Another throwaway RSA key, the issuer's next one.
pub const ROTATED: &str = include_str!("../testdata/rotated.pem");

/// A private key that signs test tokens.
#[derive(Debug)]
pub enum TestKey {
    /// RSA, for `RS*` and `PS*`.
    Rsa(RsaKeyPair),
    /// P-256, for `ES256`.
    P256(EcdsaKeyPair),
    /// P-384, for `ES384`.
    P384(EcdsaKeyPair),
    /// Ed25519, for `EdDSA`.
    Ed25519(Ed25519KeyPair),
}

impl TestKey {
    /// The RSA key in a PKCS#8 PEM file.
    #[must_use]
    pub fn rsa(pem: &str) -> Self {
        let body: String = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        Self::Rsa(RsaKeyPair::from_pkcs8(&STANDARD.decode(body).unwrap()).unwrap())
    }

    /// A new P-256 key.
    #[must_use]
    pub fn p256() -> Self {
        let rng = SystemRandom::new();
        let alg = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        Self::P256(EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref()).unwrap())
    }

    /// A new P-384 key.
    #[must_use]
    pub fn p384() -> Self {
        let rng = SystemRandom::new();
        let alg = &signature::ECDSA_P384_SHA384_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        Self::P384(EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref()).unwrap())
    }

    /// A new Ed25519 key.
    #[must_use]
    pub fn ed25519() -> Self {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Self::Ed25519(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
    }

    /// The algorithm its JWK is published for.
    #[must_use]
    pub const fn alg(&self) -> &'static str {
        match self {
            Self::Rsa(_) => "RS256",
            Self::P256(_) => "ES256",
            Self::P384(_) => "ES384",
            Self::Ed25519(_) => "EdDSA",
        }
    }

    /// The public modulus, for an RSA key (the bytes an HMAC confusion attack would key with).
    #[must_use]
    pub fn modulus(&self) -> Vec<u8> {
        match self {
            Self::Rsa(pair) => {
                let public: aws_lc_rs::rsa::PublicKeyComponents<Vec<u8>> = pair.public_key().into();
                public.n
            }
            _ => Vec::new(),
        }
    }

    /// Its public JWK, published as `kid` for its algorithm.
    #[must_use]
    pub fn jwk(&self, kid: &str) -> Value {
        let mut jwk = match self {
            Self::Rsa(pair) => {
                let public: aws_lc_rs::rsa::PublicKeyComponents<Vec<u8>> = pair.public_key().into();
                json!({
                    "kty": "RSA",
                    "n": URL_SAFE_NO_PAD.encode(&public.n),
                    "e": URL_SAFE_NO_PAD.encode(&public.e),
                })
            }
            Self::P256(pair) | Self::P384(pair) => {
                let point = pair.public_key().as_ref();
                let size = (point.len() - 1) / 2;
                json!({
                    "kty": "EC",
                    "crv": if size == 32 { "P-256" } else { "P-384" },
                    "x": URL_SAFE_NO_PAD.encode(&point[1..=size]),
                    "y": URL_SAFE_NO_PAD.encode(&point[1 + size..]),
                })
            }
            Self::Ed25519(pair) => json!({
                "kty": "OKP",
                "crv": "Ed25519",
                "x": URL_SAFE_NO_PAD.encode(pair.public_key().as_ref()),
            }),
        };
        jwk["kid"] = json!(kid);
        jwk["use"] = json!("sig");
        jwk["alg"] = json!(self.alg());
        jwk
    }

    /// A token from `header` and `claims`, signed with the algorithm `header` names (one this
    /// key can sign with).
    #[must_use]
    pub fn sign(&self, header: &Value, claims: &Value) -> String {
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let rng = SystemRandom::new();
        let alg = header["alg"].as_str().unwrap_or_default();
        let signature = match self {
            Self::Rsa(pair) => {
                let padding: &'static dyn signature::RsaEncoding = match alg {
                    "RS384" => &signature::RSA_PKCS1_SHA384,
                    "RS512" => &signature::RSA_PKCS1_SHA512,
                    "PS256" => &signature::RSA_PSS_SHA256,
                    "PS384" => &signature::RSA_PSS_SHA384,
                    "PS512" => &signature::RSA_PSS_SHA512,
                    _ => &signature::RSA_PKCS1_SHA256,
                };
                let mut out = vec![0; pair.public_modulus_len()];
                pair.sign(padding, &rng, signed.as_bytes(), &mut out)
                    .unwrap();
                out
            }
            Self::P256(pair) | Self::P384(pair) => pair
                .sign(&rng, signed.as_bytes())
                .unwrap()
                .as_ref()
                .to_vec(),
            Self::Ed25519(pair) => pair.sign(signed.as_bytes()).as_ref().to_vec(),
        };
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
    }
}

/// Now, in seconds since the epoch.
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A token with `header` and `claims` and an empty signature: `alg: none`, or an algorithm
/// nothing signs with here.
#[must_use]
pub fn unsigned(header: &Value, claims: &Value) -> String {
    format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

/// A token with `header` and `claims`, its HMAC-SHA256 keyed with `secret`: what an attacker
/// makes from a public key's bytes, hoping the verifier takes them as a shared secret.
#[must_use]
pub fn hmac_signed(header: &Value, claims: &Value, secret: &[u8]) -> String {
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret);
    let tag = aws_lc_rs::hmac::sign(&key, signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
}

/// A local issuer: its discovery document and key set, both swappable, and how often the key
/// set was fetched.
#[derive(Debug)]
pub struct Issuer {
    address: SocketAddr,
    /// The key set it serves.
    pub keys: Arc<Mutex<Value>>,
    /// Whether it answers (else 500 to everything).
    pub up: Arc<AtomicBool>,
    fetches: Arc<AtomicUsize>,
    /// The issuer its discovery document names, if not itself.
    pub discovery_names: Arc<Mutex<Option<String>>>,
    /// Where its discovery document says the keys are, if not here.
    pub keys_at: Arc<Mutex<Option<String>>>,
    /// Where `/redirect-jwks` redirects to, if anywhere.
    pub redirect_to: Arc<Mutex<Option<String>>>,
}

/// The state one connection's service reads.
#[derive(Clone)]
struct State {
    base: String,
    keys: Arc<Mutex<Value>>,
    up: Arc<AtomicBool>,
    fetches: Arc<AtomicUsize>,
    discovery_names: Arc<Mutex<Option<String>>>,
    keys_at: Arc<Mutex<Option<String>>>,
    redirect_to: Arc<Mutex<Option<String>>>,
}

impl State {
    fn answer(&self, path: &str) -> (u16, Option<String>, String) {
        if !self.up.load(Ordering::SeqCst) {
            return (500, None, String::new());
        }
        match path {
            "/.well-known/openid-configuration" => {
                let issuer = self
                    .discovery_names
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| self.base.clone());
                let jwks_uri = self
                    .keys_at
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| format!("{}/.well-known/jwks", self.base));
                (
                    200,
                    None,
                    json!({"issuer": issuer, "jwks_uri": jwks_uri}).to_string(),
                )
            }
            "/.well-known/jwks" => {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                (200, None, self.keys.lock().unwrap().to_string())
            }
            "/redirect-jwks" => (302, self.redirect_to.lock().unwrap().clone(), String::new()),
            _ => (404, None, String::new()),
        }
    }
}

impl Issuer {
    /// Starts an issuer serving `keys` on loopback.
    pub async fn start(keys: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = State {
            base: format!("http://{address}"),
            keys: Arc::new(Mutex::new(keys)),
            up: Arc::new(AtomicBool::new(true)),
            fetches: Arc::new(AtomicUsize::new(0)),
            discovery_names: Arc::new(Mutex::new(None)),
            keys_at: Arc::new(Mutex::new(None)),
            redirect_to: Arc::new(Mutex::new(None)),
        };
        let issuer = Self {
            address,
            keys: Arc::clone(&state.keys),
            up: Arc::clone(&state.up),
            fetches: Arc::clone(&state.fetches),
            discovery_names: Arc::clone(&state.discovery_names),
            keys_at: Arc::clone(&state.keys_at),
            redirect_to: Arc::clone(&state.redirect_to),
        };
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: hyper::Request<Incoming>| {
                        let (status, location, body) = state.answer(request.uri().path());
                        async move {
                            let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
                            *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap();
                            if let Some(location) = location {
                                response
                                    .headers_mut()
                                    .insert(hyper::header::LOCATION, location.parse().unwrap());
                            }
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        issuer
    }

    /// Its URL, the issuer tokens name.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// How often its key set was fetched.
    #[must_use]
    pub fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

/// A URL on loopback nothing answers at: its port is bound without listening, so a connection
/// to it is refused, and held while this lives, so nothing else can take it meanwhile.
#[derive(Debug)]
pub struct ClosedUrl {
    url: String,
    _socket: tokio::net::TcpSocket,
}

impl ClosedUrl {
    /// Binds a port on 127.0.0.1.
    ///
    /// # Panics
    ///
    /// If no port can be bound.
    #[must_use]
    pub fn new() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        Self {
            url,
            _socket: socket,
        }
    }

    /// The URL.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.url
    }
}

impl Default for ClosedUrl {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ClosedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.url)
    }
}
