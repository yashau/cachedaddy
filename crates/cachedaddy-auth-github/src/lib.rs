//! The GitHub Actions job-token validator (R11, R42): verifies the runtime token
//! (`ACTIONS_RUNTIME_TOKEN`) a job sends to the Actions cache against the keys its issuer
//! publishes, and returns the repository and ref scopes it allows. Configured per cache, as
//! `[cache.job_token]` with `type = "github"`.
//!
//! Keys come from the issuer's OIDC discovery document (`<issuer>/.well-known/openid-configuration`,
//! whose `jwks_uri` names the key set), or from `jwks_url`, or, for a site without internet
//! access, from a pinned file (`jwks_file`), never fetched. They are kept by `cachedaddy-jwt`'s
//! [`Keys`]: fetched at start, again every `refresh`, and again for a token naming a key not seen
//! yet (at most once a `cooldown`), keeping the last good set when a fetch fails; a request never
//! waits on the network unless its key is new. Tokens are never trusted unverified.

mod jwt;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{BoxFuture, Error, HumanDuration, JobScope, JobTokenValidator, Result};
use cachedaddy_jwt::{Algorithm, Failure, Keys, Source};
use serde::{Deserialize, Serialize};

/// GitHub's issuer of runtime tokens on github.com (and GHE.com).
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// `[cache.job_token]` with `type = "github"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The issuer a token's `iss` must equal. GitHub's runtime tokens carry this one on
    /// github.com, also for enterprises with a custom OIDC issuer.
    #[serde(default = "default_issuer")]
    pub issuer: String,
    /// The key set's URL, instead of the one the issuer's discovery document names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_url: Option<String>,
    /// A key set file to use instead of fetching one: for a site without internet access. It
    /// verifies tokens only until the issuer rotates its keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_file: Option<PathBuf>,
    /// The clock skew allowed on a token's `exp` and `nbf`.
    #[serde(default = "default_leeway")]
    pub leeway: HumanDuration,
    /// How often fetched keys are fetched again.
    #[serde(default = "default_refresh")]
    pub refresh: HumanDuration,
    /// The least time between two fetches for tokens naming unknown keys.
    #[serde(default = "default_cooldown")]
    pub cooldown: HumanDuration,
    /// How long a fetch of the discovery document or the key set may take.
    #[serde(default = "default_timeout")]
    pub timeout: HumanDuration,
    /// The audience a token's `aud` must be. Unset, it must be a results-service audience
    /// (`vso:<guid>`), which every runtime token carries and the ID tokens a job requests by
    /// default do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// The repository owners (`repository_owner_id`, GitHub's numeric id of the user or
    /// organisation) whose jobs may use the cache. Empty: any. GitHub's issuer signs runtime
    /// tokens for every repository on github.com, so a cache reachable from the internet names
    /// its owners here.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "ids")]
    pub repository_owner_ids: Vec<String>,
    /// The repositories (`repository_id`, numeric) whose jobs may use the cache. Empty: any of
    /// the owners'.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "ids")]
    pub repository_ids: Vec<String>,
}

/// Numeric GitHub ids, written as numbers or strings, kept as strings (as tokens carry them).
mod ids {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(u64),
        Text(String),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<String>, D::Error> {
        let ids = Vec::<Id>::deserialize(deserializer)?;
        ids.into_iter()
            .map(|id| match id {
                Id::Number(n) => Ok(n.to_string()),
                Id::Text(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
                    Ok(text)
                }
                Id::Text(text) => Err(serde::de::Error::custom(format!(
                    "{text:?} is not a numeric GitHub id"
                ))),
            })
            .collect()
    }

    pub fn serialize<S: Serializer>(ids: &[String], serializer: S) -> Result<S::Ok, S::Error> {
        ids.serialize(serializer)
    }
}

fn default_issuer() -> String {
    GITHUB_ISSUER.to_owned()
}

const fn default_leeway() -> HumanDuration {
    HumanDuration(Duration::from_secs(60))
}

const fn default_refresh() -> HumanDuration {
    HumanDuration(Duration::from_hours(1))
}

const fn default_cooldown() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            issuer: default_issuer(),
            jwks_url: None,
            jwks_file: None,
            leeway: default_leeway(),
            refresh: default_refresh(),
            cooldown: default_cooldown(),
            timeout: default_timeout(),
            audience: None,
            repository_owner_ids: Vec::new(),
            repository_ids: Vec::new(),
        }
    }
}

/// Registers the validator under `github`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn JobTokenValidator;
    type Config = Config;
    const TYPE: &'static str = "github";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(GithubValidator::start(config).await? as Arc<Self::Plugin>) })
    }
}

/// The validator.
pub struct GithubValidator {
    keys: Arc<Keys>,
    leeway: Duration,
    expect: jwt::Expect,
}

impl fmt::Debug for GithubValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubValidator")
            .field("issuer", &self.keys.issuer())
            .finish_non_exhaustive()
    }
}

impl GithubValidator {
    /// Starts the validator: reads a pinned key set, or fetches the issuer's and starts the
    /// task that fetches it again every `refresh`. A failed first fetch is not fatal: requests
    /// fetch again (answered "unavailable" until one succeeds).
    ///
    /// # Errors
    ///
    /// A pinned file that cannot be read or holds no RSA key; an HTTP client that cannot be
    /// built.
    pub async fn start(config: Config) -> Result<Arc<Self>> {
        let keys = Keys::start(Source {
            issuer: config.issuer,
            jwks_url: config.jwks_url,
            jwks_file: config.jwks_file,
            // GitHub signs runtime tokens with RS256; nothing else is taken.
            algorithms: Algorithm::RSA_PKCS1.to_vec(),
            refresh: config.refresh.0,
            cooldown: config.cooldown.0,
            timeout: config.timeout.0,
        })
        .await
        .map_err(Error::Invalid)?;
        Ok(Arc::new(Self {
            keys,
            leeway: config.leeway.0,
            expect: jwt::Expect {
                audience: config.audience,
                owners: config.repository_owner_ids,
                repositories: config.repository_ids,
            },
        }))
    }

    async fn check(&self, token: &str) -> Result<JobScope> {
        // The audience, and what else tells a runtime token from an ID token of the same issuer,
        // is checked by `jwt::scope`.
        match self.keys.verify(token, None, self.leeway).await {
            Ok(claims) => jwt::scope(&claims, &self.expect)
                .map_err(|refusal| Error::Unauthenticated(refusal.to_owned())),
            Err(Failure::Refused(refusal)) => Err(Error::Unauthenticated(refusal.to_string())),
            // A key not seen may be a new one: unavailable (the client retries), not refused.
            Err(Failure::Unavailable(reason)) => Err(Error::Unavailable(format!(
                "the job-token keys cannot be checked: {reason}"
            ))),
        }
    }
}

impl JobTokenValidator for GithubValidator {
    fn validate(&self, token: String) -> BoxFuture<'_, Result<JobScope>> {
        Box::pin(async move { self.check(&token).await })
    }
}

#[cfg(test)]
mod tests;
