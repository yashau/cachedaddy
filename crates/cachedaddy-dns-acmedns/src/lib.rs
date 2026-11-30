//! The acme-dns DNS-01 provider: `[[dns]] type = "acme-dns"`.
//!
//! [acme-dns](https://github.com/joohoi/acme-dns) is a small authoritative DNS server for
//! challenge records only, with an HTTP API. Each name is registered once (`POST /register`),
//! which answers an account: `username`, `password`, `subdomain` and `fulldomain`
//! (`<subdomain>.<acme-dns domain>`). The name's `_acme-challenge` then gets a CNAME to that
//! `fulldomain`, once, by hand:
//!
//! ```text
//! $ curl -s -X POST https://acme-dns.example.org/register
//! {"username":"eabcdb41-...","password":"pbAXVjlIOE01xbut7YnAbkhMQIkcwoHO0ek2j4Q0",
//!  "fulldomain":"d420c923-bbd7-4056-ab64-c3ca54c9b3cf.acme-dns.example.org",
//!  "subdomain":"d420c923-bbd7-4056-ab64-c3ca54c9b3cf","allowfrom":[]}
//!
//! _acme-challenge.cache.example.org. CNAME d420c923-bbd7-4056-ab64-c3ca54c9b3cf.acme-dns.example.org.
//! ```
//!
//! The core follows that CNAME and asks for the record at the `fulldomain`; this provider picks
//! the account whose `fulldomain` it is and posts the value (`POST /update` with `X-Api-User`
//! and `X-Api-Key`). acme-dns keeps the last two values of an account and cannot delete one, so
//! the provider declares [`Dns01Needs::rolling`] and its `delete` does nothing: one account
//! serves a name and its wildcard (two values at once); each further name of a certificate needs
//! an account of its own.
//!
//! ```toml
//! [[dns]]
//! name = "acme-dns"
//! type = "acme-dns"
//! server = "https://acme-dns.example.org"
//!
//! [[dns.accounts]]
//! fulldomain = "d420c923-bbd7-4056-ab64-c3ca54c9b3cf.acme-dns.example.org"
//! subdomain = "d420c923-bbd7-4056-ab64-c3ca54c9b3cf"
//! username = "eabcdb41-d89f-4580-826f-3e62e9755ef2"
//! password_file = "/run/credentials/cachedaddy.service/acme-dns-cache"
//! ```

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    self as api, BoxFuture, Dns01Needs, Dns01Provider, Error, HumanDuration, RecordId, Result,
    Secret, TxtRecord,
};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The settings of `[[dns]] type = "acme-dns"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The acme-dns server's API, `https://acme-dns.example.org`.
    pub server: String,
    /// The accounts `/register` gave, one per name (and its wildcard).
    pub accounts: Vec<Account>,
    /// How long one API call may take.
    #[serde(default = "default_timeout")]
    pub timeout: HumanDuration,
}

/// One acme-dns account, as `/register` answered it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// `<subdomain>.<acme-dns domain>`, where the name's `_acme-challenge` CNAME points.
    pub fulldomain: String,
    /// The account's subdomain.
    pub subdomain: String,
    /// Its user (`X-Api-User`).
    pub username: String,
    /// Its key (`X-Api-Key`); or `password_file`.
    pub password: Secret,
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

/// A name lowercase, without its trailing dot.
fn bare(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

impl Config {
    fn check(&self) -> Result<()> {
        if !(self.server.starts_with("https://") || self.server.starts_with("http://")) {
            return Err(Error::Invalid(format!(
                "server: {:?} is not an http(s) URL",
                self.server
            )));
        }
        if self.accounts.is_empty() {
            return Err(Error::Invalid(
                "accounts: list at least one, as /register gave it".to_owned(),
            ));
        }
        for (i, account) in self.accounts.iter().enumerate() {
            if self.accounts[..i]
                .iter()
                .any(|other| bare(&other.fulldomain) == bare(&account.fulldomain))
            {
                return Err(Error::Invalid(format!(
                    "accounts: {} is listed twice",
                    account.fulldomain
                )));
            }
        }
        if self.timeout.0.is_zero() {
            return Err(Error::Invalid(
                "timeout: must be longer than 0ms".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The factory of `type = "acme-dns"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Dns01Provider;
    type Config = Config;
    const TYPE: &'static str = "acme-dns";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Dns01Provider>>> {
        Box::pin(async move { Ok(Arc::new(AcmeDns::new(config)?) as Arc<_>) })
    }
}

type Https = hyper_rustls::HttpsConnector<HttpConnector>;

/// The provider.
pub struct AcmeDns {
    config: Config,
    client: Client<Https, Full<Bytes>>,
}

impl std::fmt::Debug for AcmeDns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcmeDns")
            .field("server", &self.config.server)
            .field("accounts", &self.config.accounts.len())
            .finish_non_exhaustive()
    }
}

impl AcmeDns {
    /// The provider for `config`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for settings out of range.
    pub fn new(config: Config) -> Result<Self> {
        config.check()?;
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Other(Box::new(error)))?
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .build();
        Ok(Self {
            config,
            client: Client::builder(TokioExecutor::new()).build(connector),
        })
    }

    /// The account whose `fulldomain` is `name`.
    fn account(&self, name: &str) -> Result<&Account> {
        let name = bare(name);
        self.config
            .accounts
            .iter()
            .find(|account| bare(&account.fulldomain) == name)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "no acme-dns account has the fulldomain {name}: register one and CNAME the \
                     name's _acme-challenge to its fulldomain (with [acme] follow_cname on), or \
                     list the account under accounts"
                ))
            })
    }

    async fn update(&self, account: &Account, value: &str) -> Result<()> {
        let url = format!("{}/update", self.config.server.trim_end_matches('/'));
        let body = json!({"subdomain": account.subdomain, "txt": value}).to_string();
        let request = Request::builder()
            .method(Method::POST)
            .uri(&url)
            .header("X-Api-User", &account.username)
            .header("X-Api-Key", account.password.expose())
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| Error::Invalid(format!("server: {url} is not a URL: {error}")))?;
        let answered = tokio::time::timeout(self.config.timeout.0, async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| chain(&error))?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|error| chain(&error))?
                .to_bytes();
            Ok::<_, String>((status, body))
        })
        .await;
        let (status, body) = match answered {
            Err(_) => {
                return Err(Error::Unavailable(format!(
                    "acme-dns at {url} did not answer in {:?}",
                    self.config.timeout.0
                )));
            }
            Ok(Err(error)) => {
                return Err(Error::Unavailable(format!("acme-dns at {url}: {error}")));
            }
            Ok(Ok(answer)) => answer,
        };
        if status.is_success() {
            return Ok(());
        }
        let reason = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(200)]).into_owned());
        let message = format!(
            "acme-dns refused to update {}: {status} {reason}",
            account.fulldomain
        );
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Error::Unauthenticated(message),
            StatusCode::BAD_REQUEST => Error::Invalid(message),
            _ => Error::Unavailable(message),
        })
    }
}

/// `error` and each of its sources, joined with `: `.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

impl Dns01Provider for AcmeDns {
    fn needs(&self) -> Dns01Needs {
        Dns01Needs::new().rolling(2)
    }

    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>> {
        Box::pin(async move {
            let account = self.account(&record.name)?;
            self.update(account, &record.value).await?;
            Ok(RecordId(account.subdomain.clone()))
        })
    }

    /// acme-dns cannot delete a value; the next ones push it out.
    fn delete(&self, _record: TxtRecord, _id: RecordId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod fake;

#[cfg(test)]
mod conformance;

#[cfg(test)]
mod tests;
