//! The `static` auth scheme (R42): a list of principals, each with a token, a password hash or
//! both, from the configuration (or files and the environment, as every secret).
//!
//! - **Tokens** are machine secrets of at least 16 characters, given as the token or as its
//!   SHA-256 (`token_sha256`, hex). A fast hash is enough for a secret with that much entropy,
//!   and keeps the check cheap on every request. A token is taken as `Bearer`, bare (cargo), or
//!   as the password of `Basic` (any user name that is no principal's, or that principal's own).
//! - **Passwords** are given only as a hash: Argon2 (`$argon2id$...`, from `cachedaddy
//!   hash-password`) or bcrypt (`$2y$...`, from `htpasswd -B`). A password is taken as `Basic`
//!   with the principal's name as the user name. A hash is slow by design, so each principal's
//!   last verified password is remembered as a keyed digest, and a request with the same
//!   password costs one SHA-256; only a new or wrong password runs the hash, on the blocking
//!   pool, at most [`HASHING`] at a time (the core limits refused credentials per address).
//!
//! Every comparison of a secret is in constant time; no secret is logged or printed.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use argon2::password_hash::PasswordVerifier as _;
use argon2::password_hash::phc::PasswordHash;
use cachedaddy_api::{
    AuthDecision, AuthScheme, BoxFuture, Credential, Error, Principal, Result, Secret,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::sync::Semaphore;

#[cfg(test)]
mod tests;

/// The most password hashes computed at once, each on the blocking pool. Argon2's default
/// parameters take 19 MiB each, so this bounds their memory too.
pub const HASHING: usize = 2;

/// The shortest token taken: 16 characters, so a fast hash of it cannot be guessed back.
const MIN_TOKEN: usize = 16;

/// The most memory an Argon2 hash may ask for, in KiB (64 MiB; the default is 19 MiB).
const MAX_ARGON2_MEMORY: u32 = 64 << 10;

/// The highest bcrypt cost taken (each step doubles the time; `htpasswd -B` uses 5).
const MAX_BCRYPT_COST: u32 = 14;

/// The scheme's factory, type `static`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn AuthScheme;
    type Config = Config;
    const TYPE: &'static str = "static";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn AuthScheme>>> {
        Box::pin(async move { Static::new(&config).map(|s| Arc::new(s) as Arc<dyn AuthScheme>) })
    }
}

/// The scheme's settings: its principals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, try_from = "Raw")]
pub struct Config {
    /// At least one.
    pub principals: Vec<PrincipalConfig>,
}

/// One principal: a name and the secrets it proves itself with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalConfig {
    /// What logs and metrics call it, and its user name for `Basic`: 1 to 64 of ASCII letters,
    /// digits, `.`, `_`, `-` and `@`.
    pub name: String,
    /// Its token (at least 16 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Secret>,
    /// Its token's SHA-256, 64 hex digits, instead of `token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_sha256: Option<Secret>,
    /// Its password's Argon2 or bcrypt hash, as a PHC string (`$argon2id$...`, `$2y$...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<Secret>,
}

/// [`Config`] as written, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    principals: Vec<PrincipalConfig>,
}

impl TryFrom<Raw> for Config {
    type Error = String;

    fn try_from(raw: Raw) -> std::result::Result<Self, String> {
        let config = Self {
            principals: raw.principals,
        };
        Static::new(&config).map_err(|error| match error {
            Error::Invalid(message) => message,
            other => other.to_string(),
        })?;
        Ok(config)
    }
}

/// The built scheme.
pub struct Static {
    principals: Vec<Entry>,
    /// Keys the digests of verified passwords, fresh for each instance, so what is kept in
    /// memory cannot be checked against guesses without it.
    key: [u8; 32],
    hashing: Semaphore,
    /// Password hashes computed, for tests and nothing else.
    hashed: AtomicUsize,
}

impl fmt::Debug for Static {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Static")
            .field(
                "principals",
                &self.principals.iter().map(|p| &p.name).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

struct Entry {
    name: String,
    token: Option<[u8; 32]>,
    password: Option<Hash>,
    /// The keyed digest of the last password the hash verified.
    verified: Mutex<Option<[u8; 32]>>,
    /// Held while its password is hashed, so concurrent requests with one new password hash it
    /// once.
    hashing: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
enum Hash {
    Argon2(String),
    Bcrypt(String),
}

impl Hash {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        if text.starts_with("$argon2") {
            let parsed = PasswordHash::new(text)
                .map_err(|error| format!("not an Argon2 PHC string: {error}"))?;
            let params = argon2::Params::try_from(&parsed)
                .map_err(|error| format!("unusable Argon2 parameters: {error}"))?;
            if params.m_cost() > MAX_ARGON2_MEMORY {
                return Err(format!(
                    "the Argon2 hash asks for {} KiB of memory; at most {MAX_ARGON2_MEMORY} KiB",
                    params.m_cost()
                ));
            }
            Ok(Self::Argon2(text.to_owned()))
        } else if let Some(rest) = ["$2a$", "$2b$", "$2y$"]
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix))
        {
            let cost = rest
                .split_once('$')
                .and_then(|(cost, hash)| (hash.len() == 53).then_some(cost))
                .and_then(|cost| cost.parse::<u32>().ok())
                .ok_or("not a bcrypt hash")?;
            if !(4..=MAX_BCRYPT_COST).contains(&cost) {
                return Err(format!(
                    "the bcrypt cost {cost} is outside 4 to {MAX_BCRYPT_COST}"
                ));
            }
            Ok(Self::Bcrypt(text.to_owned()))
        } else {
            Err(
                "not a password hash: give an Argon2 PHC string (`cachedaddy hash-password`) or a bcrypt hash (`htpasswd -nB`)"
                    .to_owned(),
            )
        }
    }

    /// Whether `password` matches: slow, by design.
    fn verify(&self, password: &str) -> bool {
        match self {
            Self::Argon2(text) => PasswordHash::new(text).is_ok_and(|hash| {
                argon2::Argon2::default()
                    .verify_password(password.as_bytes(), &hash)
                    .is_ok()
            }),
            Self::Bcrypt(text) => bcrypt::verify(password, text).unwrap_or(false),
        }
    }
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'))
}

fn hex32(text: &str) -> Option<[u8; 32]> {
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(text.chunks(2)) {
        let digit = |c: u8| (c as char).to_digit(16);
        *byte = u8::try_from(digit(pair[0])? << 4 | digit(pair[1])?).ok()?;
    }
    Some(out)
}

impl Static {
    /// Checks and builds the scheme.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the principal and what is wrong.
    pub fn new(config: &Config) -> Result<Self> {
        let invalid = |message: String| Error::Invalid(message);
        if config.principals.is_empty() {
            return Err(invalid("list at least one principal".to_owned()));
        }
        let mut principals: Vec<Entry> = Vec::new();
        for (i, principal) in config.principals.iter().enumerate() {
            let name = &principal.name;
            let at = |message: String| invalid(format!("principals[{i}] ({name:?}): {message}"));
            if !valid_name(name) {
                return Err(at(
                    "a name is 1 to 64 of ASCII letters, digits, `.`, `_`, `-` and `@`".to_owned(),
                ));
            }
            if name == Principal::ANONYMOUS {
                return Err(at(format!(
                    "{:?} is reserved for requests admitted without credentials",
                    Principal::ANONYMOUS
                )));
            }
            if principals.iter().any(|p| p.name == *name) {
                return Err(at("another principal has this name".to_owned()));
            }
            let token = match (&principal.token, &principal.token_sha256) {
                (Some(_), Some(_)) => {
                    return Err(at("give `token` or `token_sha256`, not both".to_owned()));
                }
                (Some(token), None) => {
                    let token = token.expose();
                    if token.chars().count() < MIN_TOKEN || token.contains(char::is_whitespace) {
                        return Err(at(format!(
                            "a token has at least {MIN_TOKEN} characters and no spaces"
                        )));
                    }
                    Some(sha256(&[token.as_bytes()]))
                }
                (None, Some(hash)) => Some(
                    hex32(hash.expose())
                        .ok_or_else(|| at("`token_sha256` is 64 hex digits".to_owned()))?,
                ),
                (None, None) => None,
            };
            if let Some(token) = token
                && let Some(other) = principals.iter().find(|p| p.token == Some(token))
            {
                return Err(at(format!("principal {:?} has the same token", other.name)));
            }
            let password = principal
                .password_hash
                .as_ref()
                .map(|hash| Hash::parse(hash.expose()).map_err(&at))
                .transpose()?;
            if token.is_none() && password.is_none() {
                return Err(at(
                    "give it a `token`, a `token_sha256` or a `password_hash`".to_owned(),
                ));
            }
            principals.push(Entry {
                name: name.clone(),
                token,
                password,
                verified: Mutex::new(None),
                hashing: tokio::sync::Mutex::new(()),
            });
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key)
            .map_err(|error| Error::Other(format!("no random key: {error}").into()))?;
        Ok(Self {
            principals,
            key,
            hashing: Semaphore::new(HASHING),
            hashed: AtomicUsize::new(0),
        })
    }

    /// The principal whose token is `token`, comparing against every token in constant time.
    fn by_token(&self, token: &str) -> Option<&Entry> {
        let digest = sha256(&[token.as_bytes()]);
        let mut found = None;
        for entry in &self.principals {
            if let Some(known) = &entry.token
                && bool::from(known.ct_eq(&digest))
            {
                found = Some(entry);
            }
        }
        found
    }

    /// Whether `password` is `entry`'s: its token, or its password.
    async fn password(&self, entry: &Entry, password: &str) -> bool {
        if let Some(known) = &entry.token
            && bool::from(known.ct_eq(&sha256(&[password.as_bytes()])))
        {
            return true;
        }
        let Some(hash) = &entry.password else {
            return false;
        };
        let digest = sha256(&[&self.key, entry.name.as_bytes(), &[0], password.as_bytes()]);
        let remembered = || {
            entry
                .verified
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some_and(|known| bool::from(known.ct_eq(&digest)))
        };
        if remembered() {
            return true;
        }
        let _one = entry.hashing.lock().await;
        // Another request may have verified it while this one waited.
        if remembered() {
            return true;
        }
        let Ok(_permit) = self.hashing.acquire().await else {
            return false;
        };
        self.hashed.fetch_add(1, Ordering::Relaxed);
        let (hash, password) = (hash.clone(), password.to_owned());
        let matches = tokio::task::spawn_blocking(move || hash.verify(&password))
            .await
            .unwrap_or(false);
        if matches {
            *entry
                .verified
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(digest);
        }
        matches
    }
}

impl AuthScheme for Static {
    fn describe(&self) -> &'static str {
        "a token, or a user name and password"
    }

    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision> {
        Box::pin(async move {
            let allowed = match credential {
                Credential::Token(token) => self.by_token(token),
                Credential::Password { user, password } => {
                    match self.principals.iter().find(|entry| entry.name == *user) {
                        Some(entry) => self.password(entry, password).await.then_some(entry),
                        // No such principal: the password is a token (`__token__:<token>`),
                        // or, with none, the user name is (`https://<token>@host/`).
                        None if password.is_empty() => self.by_token(user),
                        None => self.by_token(password),
                    }
                }
            };
            match allowed {
                Some(entry) => AuthDecision::Allow(Principal::configured(entry.name.clone())),
                None => AuthDecision::Deny,
            }
        })
    }
}

/// Hashes `password` for a principal's `password_hash`: Argon2id with the crate's default
/// parameters (19 MiB, 2 passes, 1 lane) and a random salt, as a PHC string.
///
/// # Errors
///
/// If the system's random source fails.
pub fn hash_password(password: &str) -> std::result::Result<String, String> {
    use argon2::password_hash::PasswordHasher as _;
    argon2::Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| error.to_string())
}

/// A new random token (32 bytes as 64 hex digits) and its SHA-256, for `token_sha256`.
///
/// # Errors
///
/// If the system's random source fails.
pub fn new_token() -> std::result::Result<(String, String), String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    let token = hex(&bytes);
    let digest = hex(&sha256(&[token.as_bytes()]));
    Ok((token, digest))
}

/// The SHA-256 of `token` in hex, for `token_sha256`.
#[must_use]
pub fn token_sha256(token: &str) -> String {
    hex(&sha256(&[token.as_bytes()]))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
