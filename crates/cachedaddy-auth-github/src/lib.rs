//! The GitHub Actions job-token validator (R11, R42): verifies the runtime token
//! (`ACTIONS_RUNTIME_TOKEN`) a job sends to the Actions cache against the keys its issuer
//! publishes, and returns the repository and ref scopes it allows. Configured per cache, as
//! `[cache.job_token]` with `type = "github"`.
//!
//! Keys come from the issuer's OIDC discovery document (`<issuer>/.well-known/openid-configuration`,
//! whose `jwks_uri` names the key set), or from `jwks_url`, or, for a site without internet
//! access, from a pinned file (`jwks_file`), never fetched. Fetched keys are cached: fetched at
//! start, again every `refresh`, and again for a token naming a key not seen yet (at most once a
//! `cooldown`), keeping the last good set when a fetch fails; a request never waits on the
//! network unless its key is new. Tokens are never trusted unverified.

mod jwt;

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use cachedaddy_api::{BoxFuture, Error, HumanDuration, JobScope, JobTokenValidator, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::jwt::{Key, Rules};

/// GitHub's issuer of runtime tokens on github.com (and GHE.com).
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// The largest discovery document or key set read.
const MAX_DOCUMENT: usize = 1 << 20;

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

/// Where keys come from.
enum Source {
    /// A pinned file, read once at start.
    Pinned,
    /// Fetched over HTTPS.
    Fetched {
        client: reqwest::Client,
        /// The key set's URL once known (configured, or from discovery).
        jwks_url: tokio::sync::Mutex<Option<String>>,
    },
}

/// The keys known now, and when a token naming an unknown key last made a fetch.
#[derive(Default)]
struct Known {
    keys: Option<Arc<Vec<Key>>>,
    unknown_fetched: Option<Instant>,
}

/// What a fetch for a token naming an unknown key came to.
enum Lookup {
    /// The keys are as current as they get: verify against them.
    Current,
    /// A fetch for an unknown key was made within the cooldown: not again yet.
    Cooling,
    /// The fetch failed.
    Failed(String),
}

/// The validator.
pub struct GithubValidator {
    config: Config,
    source: Source,
    known: Mutex<Known>,
    /// Held while fetching, so concurrent requests for an unknown key make one fetch.
    fetching: tokio::sync::Mutex<()>,
    refresher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl fmt::Debug for GithubValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubValidator")
            .field("issuer", &self.config.issuer)
            .finish_non_exhaustive()
    }
}

impl Drop for GithubValidator {
    fn drop(&mut self) {
        if let Some(task) = self
            .refresher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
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
        let config = Config {
            issuer: config.issuer.trim_end_matches('/').to_owned(),
            ..config
        };
        if let Some(path) = &config.jwks_file {
            let document = tokio::fs::read(path).await.map_err(|error| {
                Error::Invalid(format!(
                    "cannot read the key set {}: {error}",
                    path.display()
                ))
            })?;
            let keys = jwt::parse_jwks(&document).map_err(Error::Invalid)?;
            if keys.is_empty() {
                return Err(Error::Invalid(format!(
                    "the key set {} holds no RSA signing key",
                    path.display()
                )));
            }
            info!(keys = keys.len(), file = %path.display(), "job-token keys pinned");
            return Ok(Arc::new(Self {
                known: Mutex::new(Known {
                    keys: Some(Arc::new(keys)),
                    unknown_fetched: None,
                }),
                config,
                source: Source::Pinned,
                fetching: tokio::sync::Mutex::new(()),
                refresher: Mutex::new(None),
            }));
        }
        // The process's TLS uses ring; reqwest is built without a provider of its own.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .timeout(config.timeout.0)
            .build()
            .map_err(|error| Error::Invalid(format!("cannot build an HTTP client: {error}")))?;
        let validator = Arc::new(Self {
            source: Source::Fetched {
                client,
                jwks_url: tokio::sync::Mutex::new(config.jwks_url.clone()),
            },
            config,
            known: Mutex::new(Known::default()),
            fetching: tokio::sync::Mutex::new(()),
            refresher: Mutex::new(None),
        });
        if let Err(error) = validator.fetch().await {
            warn!(%error, "cannot fetch the job-token keys yet; requests will try again");
        }
        let weak = Arc::downgrade(&validator);
        let every = validator.config.refresh.0;
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(validator) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = validator.fetch().await {
                    warn!(%error, "cannot fetch the job-token keys again; the last ones stay in use");
                }
            }
        });
        *validator
            .refresher
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        Ok(validator)
    }

    fn keys(&self) -> Option<Arc<Vec<Key>>> {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys
            .clone()
    }

    /// Fetches the key set (finding its URL by discovery the first time) and keeps it.
    async fn fetch(&self) -> std::result::Result<(), String> {
        let Source::Fetched { client, jwks_url } = &self.source else {
            return Ok(());
        };
        let url = {
            let mut known_url = jwks_url.lock().await;
            if let Some(url) = &*known_url {
                url.clone()
            } else {
                let url = self.discover(client).await?;
                *known_url = Some(url.clone());
                url
            }
        };
        let document = get(client, &url).await?;
        let keys = jwt::parse_jwks(&document)?;
        if keys.is_empty() {
            return Err(format!("the key set at {url} holds no RSA signing key"));
        }
        info!(keys = keys.len(), %url, "job-token keys fetched");
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys = Some(Arc::new(keys));
        Ok(())
    }

    /// The key set's URL from the issuer's discovery document, which must name the issuer.
    async fn discover(&self, client: &reqwest::Client) -> std::result::Result<String, String> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: Option<String>,
            jwks_uri: Option<String>,
        }
        let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let document = get(client, &url).await?;
        let discovery: Discovery = serde_json::from_slice(&document)
            .map_err(|error| format!("{url} is not a discovery document: {error}"))?;
        if discovery.issuer.as_deref().map(|i| i.trim_end_matches('/'))
            != Some(self.config.issuer.as_str())
        {
            return Err(format!("{url} names another issuer"));
        }
        let jwks_uri = discovery
            .jwks_uri
            .ok_or_else(|| format!("{url} names no jwks_uri"))?;
        // Keys only from the issuer's own origin: a discovery document cannot send the cache
        // to another host for them. A configured `jwks_url` is not held to this.
        let origin = |text: &str| {
            reqwest::Url::parse(text).ok().map(|u| {
                (
                    u.scheme().to_owned(),
                    u.host_str().map(str::to_owned),
                    u.port_or_known_default(),
                )
            })
        };
        if origin(&jwks_uri).is_none() || origin(&jwks_uri) != origin(&self.config.issuer) {
            return Err(format!(
                "{url} names keys at another origin than the issuer's ({jwks_uri})"
            ));
        }
        Ok(jwks_uri)
    }

    /// Fetches the key set again for a token naming `kid`, a key not in it: one fetch for any
    /// number of such requests, and at most one a cooldown, so tokens naming made-up keys
    /// cannot make the cache hammer the issuer.
    async fn fetch_for_unknown_key(&self, kid: Option<&str>) -> Lookup {
        if matches!(self.source, Source::Pinned) {
            return Lookup::Current;
        }
        let _one = self.fetching.lock().await;
        // Another request's fetch may have brought it while this one waited.
        if self.keys().is_some_and(|keys| Self::knows(&keys, kid)) {
            return Lookup::Current;
        }
        {
            let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            if known
                .unknown_fetched
                .is_some_and(|at| at.elapsed() < self.config.cooldown.0)
            {
                return Lookup::Cooling;
            }
            known.unknown_fetched = Some(Instant::now());
        }
        match self.fetch().await {
            Ok(()) => Lookup::Current,
            Err(reason) => Lookup::Failed(reason),
        }
    }

    fn rules(&self) -> Rules<'_> {
        Rules {
            issuer: &self.config.issuer,
            leeway: self.config.leeway.0,
            now: SystemTime::now(),
        }
    }

    fn knows(keys: &[Key], kid: Option<&str>) -> bool {
        kid.is_none_or(|kid| keys.iter().any(|key| key.id.as_deref() == Some(kid)))
    }

    async fn check(&self, token: &str) -> Result<JobScope> {
        let kid = jwt::key_id(token);
        let mut keys = self.keys();
        if keys
            .as_ref()
            .is_none_or(|keys| !Self::knows(keys, kid.as_deref()))
        {
            match self.fetch_for_unknown_key(kid.as_deref()).await {
                Lookup::Current => keys = self.keys(),
                // A key not seen may be a new one: unavailable (the client retries), not refused.
                Lookup::Cooling => {
                    return Err(Error::Unavailable(
                        "the token names a key not known yet; the issuer's keys are fetched again shortly"
                            .to_owned(),
                    ));
                }
                Lookup::Failed(reason) => {
                    return Err(Error::Unavailable(format!(
                        "the job-token keys cannot be fetched: {reason}"
                    )));
                }
            }
        }
        let keys = keys.unwrap_or_default();
        jwt::verify(token, &keys, &self.rules())
            .map_err(|refusal| Error::Unauthenticated(refusal.to_string()))
    }
}

/// A document of at most [`MAX_DOCUMENT`] bytes, from a 200.
async fn get(client: &reqwest::Client, url: &str) -> std::result::Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("{url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("{url} answered {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("{url}: {error}"))?
    {
        if body.len() + chunk.len() > MAX_DOCUMENT {
            return Err(format!("{url} is larger than {MAX_DOCUMENT} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl JobTokenValidator for GithubValidator {
    fn validate(&self, token: String) -> BoxFuture<'_, Result<JobScope>> {
        Box::pin(async move { self.check(&token).await })
    }
}

#[cfg(test)]
mod tests;
