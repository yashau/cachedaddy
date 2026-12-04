//! The Cloudflare DNS-01 provider: `[[dns]] type = "cloudflare"`. The reference example of a
//! provider (docs/dns-providers.md): only the API calls, typed errors, nothing of the core.
//!
//! Challenge records are TXT records made and removed through Cloudflare's API (v4) with an API
//! token: `POST /zones/{zone}/dns_records`, `DELETE /zones/{zone}/dns_records/{id}`. The zone is
//! `zone_id` if given, else looked up by name (`GET /zones?name=`): the zone the core found, then
//! each other name the record is under, longest first, the first the token can see. The token
//! needs `Zone:DNS:Edit` on the zone (and `Zone:Zone:Read` without `zone_id`), and only on the
//! zone the record goes in: when `_acme-challenge` is a CNAME into a challenge zone, a token
//! for that zone alone. Cloudflare's
//! tokens cannot be narrower than a zone, so a token here can change every record of it; a
//! delegated challenge zone (design.md, *Delegating `_acme-challenge`*) keeps that credential off
//! the cache.
//!
//! ```toml
//! [[dns]]
//! name = "cloudflare"
//! type = "cloudflare"
//! api_token_file = "/run/credentials/cachedaddy.service/cloudflare"
//! # zone_id = "023e105f4ecef8ad9ca31a8372d0c353"   # optional; skips the zone lookup
//! ```
//!
//! Errors as the provider contract says: 401 and 403 (and Cloudflare's authentication error codes)
//! are [`Error::Unauthenticated`]; 400 and 422 are [`Error::Invalid`]; anything else, a 5xx or no
//! answer within `timeout`, [`Error::Unavailable`]. Every message names Cloudflare's own errors.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    self as api, BoxFuture, Dns01Provider, Error, HumanDuration, RecordId, Result, Secret,
    TxtRecord,
};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::debug;

/// Cloudflare's API.
pub const API: &str = "https://api.cloudflare.com/client/v4";

/// Cloudflare's error code for a record identical to one that exists.
const IDENTICAL_RECORD: u64 = 81058;

/// Cloudflare's error code for a record that does not exist.
const NO_SUCH_RECORD: u64 = 81044;

/// Cloudflare's error codes for a token that is invalid, expired or lacks a permission.
const AUTH_ERRORS: [u64; 4] = [9109, 10000, 10001, 6003];

/// The settings of `[[dns]] type = "cloudflare"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The API token (`Zone:DNS:Edit`); or `api_token_file`.
    pub api_token: Secret,
    /// The zone's id; looked up by name when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_id: Option<String>,
    /// The records' TTL in seconds: 60 at least, or 1 for Cloudflare's automatic TTL.
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    /// How long one API call may take.
    #[serde(default = "default_timeout")]
    pub timeout: HumanDuration,
    /// The API's base URL; Cloudflare's own by default. For a test double or a proxy.
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
}

const fn default_ttl() -> u32 {
    60
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

fn default_endpoint() -> String {
    API.to_owned()
}

impl Config {
    fn check(&self) -> Result<()> {
        if self.ttl != 1 && self.ttl < 60 {
            return Err(Error::Invalid(
                "ttl: 60 at least, or 1 for Cloudflare's automatic TTL".to_owned(),
            ));
        }
        if self.timeout.0.is_zero() {
            return Err(Error::Invalid(
                "timeout: must be longer than 0ms".to_owned(),
            ));
        }
        if !(self.endpoint.starts_with("https://") || self.endpoint.starts_with("http://")) {
            return Err(Error::Invalid(format!(
                "endpoint: {:?} is not an http(s) URL",
                self.endpoint
            )));
        }
        if self.api_token.expose().trim().is_empty() {
            return Err(Error::Invalid("api_token: empty".to_owned()));
        }
        Ok(())
    }
}

/// The factory of `type = "cloudflare"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Dns01Provider;
    type Config = Config;
    const TYPE: &'static str = "cloudflare";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Dns01Provider>>> {
        Box::pin(async move { Ok(Arc::new(Cloudflare::new(config)?) as Arc<_>) })
    }
}

type Https = hyper_rustls::HttpsConnector<HttpConnector>;

/// The provider.
pub struct Cloudflare {
    config: Config,
    client: Client<Https, Full<Bytes>>,
}

impl std::fmt::Debug for Cloudflare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cloudflare")
            .field("endpoint", &self.config.endpoint)
            .field("zone_id", &self.config.zone_id)
            .finish_non_exhaustive()
    }
}

/// Cloudflare's answer envelope: `success`, `errors`, `result`.
#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    errors: Vec<ApiError>,
    #[serde(default)]
    result: Value,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    code: u64,
    #[serde(default)]
    message: String,
}

/// A failed call: the HTTP status and Cloudflare's error codes, for mapping.
struct Failure {
    status: StatusCode,
    codes: Vec<u64>,
    text: String,
}

impl Failure {
    fn into_error(self, what: &str) -> Error {
        let message = format!("Cloudflare refused to {what}: {}", self.text);
        if self.status == StatusCode::UNAUTHORIZED
            || self.status == StatusCode::FORBIDDEN
            || self.codes.iter().any(|code| AUTH_ERRORS.contains(code))
        {
            Error::Unauthenticated(message)
        } else if self.status == StatusCode::BAD_REQUEST
            || self.status == StatusCode::UNPROCESSABLE_ENTITY
        {
            Error::Invalid(message)
        } else {
            Error::Unavailable(message)
        }
    }
}

/// Cloudflare's TXT content: the value in quotes, as its API asks for TXT records.
fn content(value: &str) -> String {
    format!("\"{value}\"")
}

/// A record's content without the quotes Cloudflare may keep around it.
fn unquoted(content: &str) -> &str {
    content
        .strip_prefix('"')
        .and_then(|c| c.strip_suffix('"'))
        .unwrap_or(content)
}

impl Cloudflare {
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

    /// One API call: `method` on `path` (after the endpoint) with an optional JSON body; the
    /// envelope's `result`, or what failed.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<Value, Failure> {
        let url = format!("{}{path}", self.config.endpoint.trim_end_matches('/'));
        let request = Request::builder()
            .method(method.clone())
            .uri(&url)
            .header(
                http::header::AUTHORIZATION,
                format!("Bearer {}", self.config.api_token.expose()),
            )
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(
                body.map_or_else(Bytes::new, |b| Bytes::from(b.to_string())),
            ))
            .map_err(|error| Failure {
                status: StatusCode::BAD_REQUEST,
                codes: Vec::new(),
                text: format!("{url} is not a URL: {error}"),
            })?;
        let unavailable = |text: String| Failure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            codes: Vec::new(),
            text,
        };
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
                return Err(unavailable(format!(
                    "{method} {path} did not answer in {:?}",
                    self.config.timeout.0
                )));
            }
            Ok(Err(error)) => {
                return Err(unavailable(format!("{method} {path}: {error}")));
            }
            Ok(Ok(answer)) => answer,
        };
        let envelope: Envelope = serde_json::from_slice(&body).map_err(|_| Failure {
            status,
            codes: Vec::new(),
            text: format!(
                "{method} {path} answered {status} with {}",
                String::from_utf8_lossy(&body[..body.len().min(200)])
            ),
        })?;
        if status.is_success() && envelope.success {
            return Ok(envelope.result);
        }
        let errors: Vec<String> = envelope
            .errors
            .iter()
            .map(|e| format!("{} {}", e.code, e.message))
            .collect();
        Err(Failure {
            status,
            codes: envelope.errors.iter().map(|e| e.code).collect(),
            text: format!("{status}: {}", errors.join("; ")),
        })
    }

    /// The zone's id: `zone_id`, or looked up by name (`GET /zones?name=`): the zone the core
    /// found, then each other name the record is under, longest first
    /// ([`TxtRecord::zone_candidates`]); the first the token can see. Only names the record is
    /// under are asked about, so a token that sees nothing but a challenge zone is enough.
    async fn zone(&self, record: &TxtRecord) -> Result<String> {
        if let Some(id) = &self.config.zone_id {
            return Ok(id.clone());
        }
        let candidates = record.zone_candidates();
        for candidate in &candidates {
            let name = candidate.trim_end_matches('.');
            let result = self
                .call(Method::GET, &format!("/zones?name={name}"), None)
                .await
                .map_err(|failure| failure.into_error(&format!("look up the zone {name}")))?;
            // A zone the token cannot see is not listed: Cloudflare answers an empty list.
            if let Some(id) = result
                .as_array()
                .and_then(|zones| zones.first())
                .and_then(|zone| zone["id"].as_str())
            {
                debug!(record = %record.name, zone = %name, "found the Cloudflare zone");
                return Ok(id.to_owned());
            }
        }
        Err(Error::Invalid(format!(
            "Cloudflare has no zone holding {} that the token can see (looked for {}); set \
             zone_id or check the token's Zone:Zone:Read permission",
            record.name.trim_end_matches('.'),
            candidates
                .iter()
                .map(|zone| zone.trim_end_matches('.'))
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }

    /// The id of the TXT record with `value` at `name`, if Cloudflare has one.
    async fn find(&self, zone: &str, name: &str, value: &str) -> Result<Option<String>> {
        let result = self
            .call(
                Method::GET,
                &format!("/zones/{zone}/dns_records?type=TXT&name={name}&per_page=100"),
                None,
            )
            .await
            .map_err(|failure| failure.into_error(&format!("list the TXT records at {name}")))?;
        Ok(result.as_array().and_then(|records| {
            records
                .iter()
                .find(|r| r["content"].as_str().map(unquoted) == Some(value))
                .and_then(|r| r["id"].as_str())
                .map(str::to_owned)
        }))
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

impl Dns01Provider for Cloudflare {
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>> {
        Box::pin(async move {
            let zone = self.zone(&record).await?;
            let name = record.name.trim_end_matches('.');
            let body = json!({
                "type": "TXT",
                "name": name,
                "content": content(&record.value),
                "ttl": self.config.ttl,
            });
            match self
                .call(
                    Method::POST,
                    &format!("/zones/{zone}/dns_records"),
                    Some(&body),
                )
                .await
            {
                Ok(result) => result["id"]
                    .as_str()
                    .map(|id| RecordId(format!("{zone}/{id}")))
                    .ok_or_else(|| {
                        Error::Unavailable(format!(
                            "Cloudflare made the TXT record at {name} without an id"
                        ))
                    }),
                // Presenting twice: the record is there; its id is what delete needs.
                Err(failure) if failure.codes.contains(&IDENTICAL_RECORD) => {
                    debug!(%name, "the TXT record already exists");
                    let id = self.find(&zone, name, &record.value).await?.ok_or_else(|| {
                        Error::Unavailable(format!(
                            "Cloudflare says the TXT record at {name} exists, but does not list it"
                        ))
                    })?;
                    Ok(RecordId(format!("{zone}/{id}")))
                }
                Err(failure) => Err(failure.into_error(&format!("add a TXT record at {name}"))),
            }
        })
    }

    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let Some((zone, id)) = id.0.split_once('/') else {
                return Err(Error::Invalid(format!(
                    "{:?} is not a Cloudflare record id",
                    id.0
                )));
            };
            match self
                .call(
                    Method::DELETE,
                    &format!("/zones/{zone}/dns_records/{id}"),
                    None,
                )
                .await
            {
                Ok(_) => Ok(()),
                // Already gone.
                Err(failure)
                    if failure.status == StatusCode::NOT_FOUND
                        || failure.codes.contains(&NO_SUCH_RECORD) =>
                {
                    Ok(())
                }
                Err(failure) => Err(failure.into_error(&format!(
                    "delete the TXT record at {}",
                    record.name.trim_end_matches('.')
                ))),
            }
        })
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod fake;

#[cfg(test)]
mod conformance;

#[cfg(test)]
mod tests;
