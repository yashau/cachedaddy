//! The `jwt` auth scheme (R42): admits clients that send a JWT from a configured issuer, for this
//! cache's audience, signed by one of the issuer's keys with an allowed (asymmetric) algorithm,
//! current (`exp`, `nbf`, with a leeway), and carrying every required claim value. The principal
//! is a claim of the token (`principal_claim`, `sub` by default).
//!
//! Clients send the token as `Authorization: Bearer <jwt>` (npm's `_authToken`, Composer's
//! `bearer`, curl), as cargo's bare registry token, or as the password of `Basic` with any user
//! name (pip, uv, Maven, Gradle, apt, Go, OCI clients, npm's `_auth`), or as the user name with
//! no password (`https://<jwt>@host/`). A credential that is not shaped like a JWT is denied
//! without a word, so this scheme shares a cache with others.
//!
//! Keys are kept by `cachedaddy-jwt`'s [`Keys`]: by OIDC discovery from the issuer (keys only from
//! the issuer's own origin), from `jwks_url`, or pinned in `jwks_file`; cached, refreshed, and
//! fetched again for a token naming a new key at most once a `cooldown`. Verifying costs one
//! signature check and no network, unless the token names a key not seen yet.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    AuthDecision, AuthScheme, BoxFuture, Credential, Error, HumanDuration, Principal, Result,
};
use cachedaddy_jwt::jws::looks_like_jws;
use cachedaddy_jwt::{Algorithm, Claims, Failure, Keys, Source};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

/// The longest principal name taken from a token.
const MAX_PRINCIPAL: usize = 256;

/// `[[auth]]` with `type = "jwt"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The issuer a token's `iss` must equal (a trailing `/` is ignored here, not in tokens),
    /// and, unless `jwks_url` or `jwks_file` is given, where its discovery document is
    /// (`<issuer>/.well-known/openid-configuration`).
    pub issuer: String,
    /// The audience a token's `aud` must be or hold: what the issuer mints tokens for this cache
    /// with (a client id, or a name such as `cachedaddy`).
    pub audience: String,
    /// The key set's URL, instead of the one the discovery document names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_url: Option<String>,
    /// A key set file instead of fetching one; it verifies tokens only until the issuer rotates
    /// its keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_file: Option<PathBuf>,
    /// The algorithms tokens may use: asymmetric ones only (`RS256`, `RS384`, `RS512`, `PS256`,
    /// `PS384`, `PS512`, `ES256`, `ES384`, `EdDSA`).
    #[serde(default = "default_algorithms")]
    pub algorithms: Vec<Algorithm>,
    /// The claim that names the principal, in logs; a string. A name with dots that is no
    /// claim of its own is a path into nested objects (`realm_access.name`).
    #[serde(default = "default_principal_claim")]
    pub principal_claim: String,
    /// Claims a token must carry to be admitted, each with the value it must have: a string,
    /// number or boolean the claim equals or (for an array claim) holds, or a list of such values
    /// any one of which will do. Every listed claim must match.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub require: BTreeMap<String, Required>,
    /// The clock skew allowed on `exp` and `nbf`.
    #[serde(default = "default_leeway")]
    pub leeway: HumanDuration,
    /// How often fetched keys are fetched again.
    #[serde(default = "default_refresh")]
    pub refresh: HumanDuration,
    /// The least time between two fetches for tokens naming unknown keys: one fetch at a time
    /// for any number of such tokens, and at most one per cooldown, so at most six a minute at
    /// the default.
    #[serde(default = "default_cooldown")]
    pub cooldown: HumanDuration,
    /// How long a fetch of the discovery document or the key set may take.
    #[serde(default = "default_timeout")]
    pub timeout: HumanDuration,
}

fn default_algorithms() -> Vec<Algorithm> {
    vec![Algorithm::Rs256]
}

fn default_principal_claim() -> String {
    "sub".to_owned()
}

const fn default_leeway() -> HumanDuration {
    HumanDuration(Duration::from_secs(60))
}

const fn default_refresh() -> HumanDuration {
    HumanDuration(Duration::from_hours(1))
}

const fn default_cooldown() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

/// The value a required claim must have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Required {
    /// This value.
    One(Scalar),
    /// Any one of these.
    Any(Vec<Scalar>),
}

/// A claim value to match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    /// `true` or `false`.
    Bool(bool),
    /// An integer.
    Integer(i64),
    /// A string.
    Text(String),
}

impl Scalar {
    fn json(&self) -> Value {
        match self {
            Self::Bool(value) => Value::Bool(*value),
            Self::Integer(value) => Value::from(*value),
            Self::Text(value) => Value::String(value.clone()),
        }
    }

    /// Whether `claim` is this value, or an array holding it.
    fn matches(&self, claim: &Value) -> bool {
        let wanted = self.json();
        match claim {
            Value::Array(items) => items.contains(&wanted),
            other => *other == wanted,
        }
    }
}

impl Required {
    fn matches(&self, claim: &Value) -> bool {
        match self {
            Self::One(value) => value.matches(claim),
            Self::Any(values) => values.iter().any(|value| value.matches(claim)),
        }
    }
}

/// Registers the scheme under `jwt`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn AuthScheme;
    type Config = Config;
    const TYPE: &'static str = "jwt";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Jwt::start(config).await? as Arc<Self::Plugin>) })
    }
}

/// The scheme.
pub struct Jwt {
    keys: Arc<Keys>,
    audience: String,
    principal_claim: String,
    require: BTreeMap<String, Required>,
    leeway: Duration,
}

impl fmt::Debug for Jwt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jwt")
            .field("issuer", &self.keys.issuer())
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

/// The problems of `config` a key set cannot show: each as the message for the scheme.
fn problems(config: &Config) -> Option<String> {
    let issuer = config.issuer.trim_end_matches('/');
    if !(issuer.starts_with("https://") || issuer.starts_with("http://"))
        || issuer.len() <= "https://".len()
    {
        return Some(format!("issuer {:?} is not an http(s) URL", config.issuer));
    }
    if config.audience.is_empty() {
        return Some(
            "audience is empty; name what the issuer mints this cache's tokens for".to_owned(),
        );
    }
    if config.jwks_url.is_some() && config.jwks_file.is_some() {
        return Some("give jwks_url or jwks_file, not both".to_owned());
    }
    if config.principal_claim.is_empty() {
        return Some("principal_claim is empty".to_owned());
    }
    for (claim, required) in &config.require {
        if claim.is_empty() {
            return Some("require names an empty claim".to_owned());
        }
        if matches!(required, Required::Any(values) if values.is_empty()) {
            return Some(format!(
                "require.{claim} lists no values; a token could never match"
            ));
        }
    }
    None
}

/// The claim `name` of `claims`: the claim of that exact name, or else, for a name with dots,
/// the value at that path through nested objects.
fn claim<'a>(claims: &'a Claims, name: &str) -> Option<&'a Value> {
    if let Some(value) = claims.get(name) {
        return Some(value);
    }
    let mut parts = name.split('.');
    let mut value = claims.get(parts.next()?)?;
    for part in parts {
        value = value.as_object()?.get(part)?;
    }
    Some(value)
}

impl Jwt {
    /// Starts the scheme: checks its settings, then reads a pinned key set or fetches the
    /// issuer's (a failed first fetch is not fatal: tokens fetch again, answered unavailable
    /// until one succeeds).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for settings that cannot work, or a pinned file that cannot be read or
    /// holds no key the algorithms take.
    pub async fn start(config: Config) -> Result<Arc<Self>> {
        if let Some(problem) = problems(&config) {
            return Err(Error::Invalid(problem));
        }
        if config.issuer.starts_with("http://") && config.jwks_file.is_none() {
            warn!(issuer = %config.issuer, "the jwt scheme fetches its keys over plain HTTP; anyone on the path can forge tokens: use https");
        }
        let keys = Keys::start(Source {
            issuer: config.issuer,
            jwks_url: config.jwks_url,
            jwks_file: config.jwks_file,
            algorithms: config.algorithms,
            refresh: config.refresh.0,
            cooldown: config.cooldown.0,
            timeout: config.timeout.0,
        })
        .await
        .map_err(Error::Invalid)?;
        Ok(Arc::new(Self {
            keys,
            audience: config.audience,
            principal_claim: config.principal_claim,
            require: config.require,
            leeway: config.leeway.0,
        }))
    }

    /// Who a verified token's claims name, if they are admitted; why not otherwise. The reason
    /// names claims, never their values.
    fn admit(&self, claims: &Claims) -> std::result::Result<Principal, String> {
        for (name, required) in &self.require {
            if !claim(claims, name).is_some_and(|value| required.matches(value)) {
                return Err(format!(
                    "the token's {name} claim does not have a required value"
                ));
            }
        }
        let name = claim(claims, &self.principal_claim)
            .and_then(Value::as_str)
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= MAX_PRINCIPAL
                    && !name.chars().any(char::is_control)
                    && *name != Principal::ANONYMOUS
            })
            .ok_or_else(|| {
                format!(
                    "the token's {} claim is missing or is no usable name",
                    self.principal_claim
                )
            })?;
        Ok(Principal::claimed(name))
    }

    async fn check(&self, token: &str) -> AuthDecision {
        match self
            .keys
            .verify(token, Some(&self.audience), self.leeway)
            .await
        {
            Ok(claims) => match self.admit(&claims) {
                Ok(principal) => AuthDecision::Allow(principal),
                Err(reason) => {
                    info!(issuer = %self.keys.issuer(), %reason, "jwt refused");
                    AuthDecision::Deny
                }
            },
            Err(Failure::Refused(refusal)) => {
                info!(issuer = %self.keys.issuer(), reason = %refusal, "jwt refused");
                AuthDecision::Deny
            }
            Err(Failure::Unavailable(reason)) => {
                warn!(issuer = %self.keys.issuer(), %reason, "jwt not checked");
                AuthDecision::Unavailable(reason)
            }
        }
    }
}

impl AuthScheme for Jwt {
    fn describe(&self) -> &'static str {
        "a JWT from the deployment's identity provider (OIDC)"
    }

    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision> {
        let token = match credential {
            Credential::Token(token) => token.as_str(),
            // pip, uv and the other `Basic` clients: the token as the password under any user
            // name, or as the user name with no password.
            Credential::Password { user, password } if password.is_empty() => user.as_str(),
            Credential::Password { password, .. } => password.as_str(),
        };
        Box::pin(async move {
            if !looks_like_jws(token) {
                return AuthDecision::Deny;
            }
            self.check(token).await
        })
    }
}

#[cfg(test)]
mod tests;
