//! JWT verification shared by cachedaddy's token checks: the GitHub Actions job-token validator
//! (`cachedaddy-auth-github`) and the `jwt` client auth scheme (`cachedaddy-auth-jwt`).
//!
//! [`jws`] verifies a token against a set of public keys and the standard claims, purely.
//! [`Keys`] keeps an issuer's key set: found by OIDC discovery
//! (`<issuer>/.well-known/openid-configuration`, whose `jwks_uri` must be on the issuer's own
//! origin), or at a configured `jwks_url`, or pinned in a file (`jwks_file`), never fetched.
//! Fetched keys are cached: fetched at start, again every `refresh`, and again for a token naming
//! a key not seen yet (at most once a `cooldown`, one fetch for any number of such tokens),
//! keeping the last good set when a fetch fails; a token never waits on the network unless its
//! key is new.

pub mod jws;

#[cfg(any(test, feature = "test-issuer"))]
pub mod test_issuer;

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use tracing::{info, warn};

pub use crate::jws::{Algorithm, Claims, Key, Refusal};

/// The largest discovery document or key set read.
const MAX_DOCUMENT: usize = 1 << 20;

/// Where an issuer's keys come from and how they are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The issuer, whose discovery document names the key set (unless `jwks_url` or
    /// `jwks_file` is given). A trailing `/` is dropped.
    pub issuer: String,
    /// The key set's URL, instead of the one the discovery document names.
    pub jwks_url: Option<String>,
    /// A key set file to use instead of fetching one: it verifies tokens only until the issuer
    /// rotates its keys.
    pub jwks_file: Option<PathBuf>,
    /// The algorithms tokens may use: keys no allowed algorithm takes are not kept.
    pub algorithms: Vec<Algorithm>,
    /// How often fetched keys are fetched again.
    pub refresh: Duration,
    /// The least time between two fetches for tokens naming unknown keys.
    pub cooldown: Duration,
    /// How long a fetch of the discovery document or the key set may take.
    pub timeout: Duration,
}

/// Why a token was not verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The token is bad: refused.
    Refused(Refusal),
    /// It names a key not known yet and the keys cannot be fetched now (the issuer is down, or a
    /// fetch for an unknown key was made within the cooldown): neither good nor bad yet.
    Unavailable(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Unavailable(reason) => f.write_str(reason),
        }
    }
}

/// Where keys come from, once started.
enum Origin {
    /// A pinned file, read once at start.
    Pinned,
    /// Fetched over HTTP(S).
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

/// An issuer's keys, kept current.
pub struct Keys {
    source: Source,
    origin: Origin,
    known: Mutex<Known>,
    /// Held while fetching, so concurrent tokens naming an unknown key make one fetch.
    fetching: tokio::sync::Mutex<()>,
    refresher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("issuer", &self.source.issuer)
            .finish_non_exhaustive()
    }
}

impl Drop for Keys {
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

impl Keys {
    /// Starts keeping `source`'s keys: reads a pinned key set, or fetches the issuer's and starts
    /// the task that fetches it again every `refresh`. A failed first fetch is not fatal: tokens
    /// fetch again (unavailable until one succeeds).
    ///
    /// # Errors
    ///
    /// No algorithms; a pinned file that cannot be read or holds no key the algorithms take; an
    /// HTTP client that cannot be built.
    pub async fn start(source: Source) -> Result<Arc<Self>, String> {
        let source = Source {
            issuer: source.issuer.trim_end_matches('/').to_owned(),
            ..source
        };
        if source.algorithms.is_empty() {
            return Err("allow at least one algorithm".to_owned());
        }
        if let Some(path) = &source.jwks_file {
            let document = tokio::fs::read(path)
                .await
                .map_err(|error| format!("cannot read the key set {}: {error}", path.display()))?;
            let keys = jws::parse_jwks(&document, &source.algorithms)?;
            if keys.is_empty() {
                return Err(format!(
                    "the key set {} holds no {} signing key",
                    path.display(),
                    jws::key_types(&source.algorithms)
                ));
            }
            info!(keys = keys.len(), file = %path.display(), issuer = %source.issuer, "signing keys pinned");
            return Ok(Arc::new(Self {
                known: Mutex::new(Known {
                    keys: Some(Arc::new(keys)),
                    unknown_fetched: None,
                }),
                source,
                origin: Origin::Pinned,
                fetching: tokio::sync::Mutex::new(()),
                refresher: Mutex::new(None),
            }));
        }
        // A configuration of our own (reqwest is built without a provider): the key exchange
        // `[outbound]` says, its handshakes counted for the issuer's host.
        let host = reqwest::Url::parse(&source.issuer)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        let tls = cachedaddy_tls::system_roots_config(
            cachedaddy_tls::outbound(),
            "jwt",
            &host,
            Vec::new(),
        )
        .map_err(|error| format!("cannot load the system's trusted roots: {error}"))?;
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .timeout(source.timeout)
            // A redirect could lead off the issuer's origin; the documents are fetched where
            // they are named.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("cannot build an HTTP client: {error}"))?;
        let keys = Arc::new(Self {
            origin: Origin::Fetched {
                client,
                jwks_url: tokio::sync::Mutex::new(source.jwks_url.clone()),
            },
            source,
            known: Mutex::new(Known::default()),
            fetching: tokio::sync::Mutex::new(()),
            refresher: Mutex::new(None),
        });
        if let Err(error) = keys.fetch().await {
            warn!(%error, issuer = %keys.source.issuer, "cannot fetch the signing keys yet; tokens will try again");
        }
        let weak = Arc::downgrade(&keys);
        let every = keys.source.refresh;
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(keys) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = keys.fetch().await {
                    warn!(%error, issuer = %keys.source.issuer, "cannot fetch the signing keys again; the last ones stay in use");
                }
            }
        });
        *keys
            .refresher
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        Ok(keys)
    }

    /// The issuer, without a trailing `/`.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.source.issuer
    }

    fn current(&self) -> Option<Arc<Vec<Key>>> {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys
            .clone()
    }

    /// Fetches the key set (finding its URL by discovery the first time) and keeps it.
    async fn fetch(&self) -> Result<(), String> {
        let Origin::Fetched { client, jwks_url } = &self.origin else {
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
        let keys = jws::parse_jwks(&document, &self.source.algorithms)?;
        if keys.is_empty() {
            return Err(format!(
                "the key set at {url} holds no {} signing key",
                jws::key_types(&self.source.algorithms)
            ));
        }
        info!(keys = keys.len(), %url, "signing keys fetched");
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys = Some(Arc::new(keys));
        Ok(())
    }

    /// The key set's URL from the issuer's discovery document, which must name the issuer and
    /// keys on the issuer's own origin.
    async fn discover(&self, client: &reqwest::Client) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: Option<String>,
            jwks_uri: Option<String>,
        }
        let url = format!("{}/.well-known/openid-configuration", self.source.issuer);
        let document = get(client, &url).await?;
        let discovery: Discovery = serde_json::from_slice(&document)
            .map_err(|error| format!("{url} is not a discovery document: {error}"))?;
        if discovery.issuer.as_deref().map(|i| i.trim_end_matches('/'))
            != Some(self.source.issuer.as_str())
        {
            return Err(format!("{url} names another issuer"));
        }
        let jwks_uri = discovery
            .jwks_uri
            .ok_or_else(|| format!("{url} names no jwks_uri"))?;
        // Keys only from the issuer's own origin: a discovery document cannot send the cache
        // to another host for them. A configured `jwks_url` is not held to this.
        if origin(&jwks_uri).is_none() || origin(&jwks_uri) != origin(&self.source.issuer) {
            return Err(format!(
                "{url} names keys at another origin than the issuer's ({jwks_uri})"
            ));
        }
        Ok(jwks_uri)
    }

    /// Fetches the key set again for a token naming `kid`, a key not in it: one fetch for any
    /// number of such tokens, and at most one a cooldown, so tokens naming made-up keys cannot
    /// make the cache hammer the issuer.
    async fn fetch_for_unknown_key(&self, kid: Option<&str>) -> Lookup {
        if matches!(self.origin, Origin::Pinned) {
            return Lookup::Current;
        }
        let _one = self.fetching.lock().await;
        // Another token's fetch may have brought it while this one waited.
        if self.current().is_some_and(|keys| knows(&keys, kid)) {
            return Lookup::Current;
        }
        {
            let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            if known
                .unknown_fetched
                .is_some_and(|at| at.elapsed() < self.source.cooldown)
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

    /// Verifies `token` from this issuer, with `audience` if given and `leeway` on its times,
    /// and returns its claims.
    ///
    /// # Errors
    ///
    /// [`Failure::Refused`] for a bad token; [`Failure::Unavailable`] when its key is not known
    /// and cannot be fetched now.
    pub async fn verify(
        &self,
        token: &str,
        audience: Option<&str>,
        leeway: Duration,
    ) -> Result<Claims, Failure> {
        let kid = jws::key_id(token, &self.source.algorithms).map_err(Failure::Refused)?;
        let mut keys = self.current();
        if keys
            .as_ref()
            .is_none_or(|keys| !knows(keys, kid.as_deref()))
        {
            match self.fetch_for_unknown_key(kid.as_deref()).await {
                Lookup::Current => keys = self.current(),
                // A key not seen may be a new one: unavailable (the client retries), not refused.
                Lookup::Cooling => {
                    return Err(Failure::Unavailable(
                        "the token names a key not known yet; the issuer's keys are fetched again shortly"
                            .to_owned(),
                    ));
                }
                Lookup::Failed(reason) => {
                    return Err(Failure::Unavailable(format!(
                        "the issuer's keys cannot be fetched: {reason}"
                    )));
                }
            }
        }
        let keys = keys.unwrap_or_default();
        let rules = jws::Rules {
            algorithms: &self.source.algorithms,
            issuer: &self.source.issuer,
            audience,
            leeway,
            now: SystemTime::now(),
        };
        jws::verify(token, &keys, &rules).map_err(Failure::Refused)
    }
}

fn knows(keys: &[Key], kid: Option<&str>) -> bool {
    kid.is_none_or(|kid| keys.iter().any(|key| key.id.as_deref() == Some(kid)))
}

/// A URL's scheme, host and port.
fn origin(text: &str) -> Option<(String, Option<String>, Option<u16>)> {
    reqwest::Url::parse(text).ok().map(|u| {
        (
            u.scheme().to_owned(),
            u.host_str().map(str::to_owned),
            u.port_or_known_default(),
        )
    })
}

/// A document of at most [`MAX_DOCUMENT`] bytes, from a 200.
async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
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

#[cfg(test)]
mod tests;
