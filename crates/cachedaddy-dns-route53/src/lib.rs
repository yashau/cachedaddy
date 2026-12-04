//! The Amazon Route 53 DNS-01 provider: `[[dns]] type = "route53"`.
//!
//! A challenge record joins the TXT record set at its name with `ChangeResourceRecordSets`
//! (`UPSERT` of the set with the value added, so records beside it stay), and the provider waits
//! for `GetChange` to report `INSYNC`: Route 53 then serves it from every one of its
//! nameservers, so the provider declares [`Dns01Needs::reports_propagation`] and the core skips
//! its own check. Removing it `UPSERT`s the set without the value, or `DELETE`s the set when the
//! value was its last. The hosted zone is `hosted_zone_id`, or found with
//! `ListHostedZonesByName`: the zone the core found, then each other name the record is under,
//! longest first. Requests are signed with Signature
//! Version 4 ([`sigv4`], tested against AWS's published suite) rather than through the AWS
//! SDK, which would bring its own HTTP and TLS stacks and dozens of crates for four API calls.
//!
//! Credentials, the first found: `access_key_id` and `secret_access_key` (and `session_token`)
//! in the settings, each secret also as `<key>_file`; the `AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` environment variables; the shared credentials
//! file (`AWS_SHARED_CREDENTIALS_FILE`, else `~/.aws/credentials`), profile `profile`, else
//! `AWS_PROFILE`, else `default`. Instance roles (`IMDSv2`) and IRSA web identity are not yet
//! supported.
//!
//! ```toml
//! [[dns]]
//! name = "route53"
//! type = "route53"
//! # hosted_zone_id = "Z0123456789ABCDEFGHIJ"   # optional; skips the lookup
//! # profile = "acme"                            # from ~/.aws/credentials
//! ```
//!
//! The IAM policy it needs: `route53:ChangeResourceRecordSets` and
//! `route53:ListResourceRecordSets` on the hosted zone, `route53:GetChange` on `change/*`, and
//! `route53:ListHostedZonesByName` without `hosted_zone_id`.

pub mod sigv4;
mod xml;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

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
use tokio::sync::Mutex;
use tracing::debug;

use crate::sigv4::{Credentials, Unsigned};

/// Route 53's API (global, signed for `us-east-1`).
pub const API: &str = "https://route53.amazonaws.com";

const VERSION: &str = "2013-04-01";

/// How often `GetChange` is asked while a change propagates.
const POLL: Duration = Duration::from_secs(2);

/// The settings of `[[dns]] type = "route53"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The hosted zone's id (`Z...`); found by the zone's name when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_zone_id: Option<String>,
    /// An access key id, with `secret_access_key`; else the environment, else the shared file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    /// The secret access key (or `secret_access_key_file`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<Secret>,
    /// The session token of temporary credentials (or `session_token_file`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<Secret>,
    /// The profile of the shared credentials file; `AWS_PROFILE`, else `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The records' TTL in seconds.
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    /// How long one API call may take.
    #[serde(default = "default_timeout")]
    pub timeout: HumanDuration,
    /// How long a change may take to reach `INSYNC`.
    #[serde(default = "default_propagation_timeout")]
    pub propagation_timeout: HumanDuration,
    /// The region requests are signed for: `us-east-1` (`cn-northwest-1` in China).
    #[serde(default = "default_region")]
    pub region: String,
    /// The API's base URL; Route 53's own by default. For a test double or another partition.
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
}

const fn default_ttl() -> u32 {
    60
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

const fn default_propagation_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(120))
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

fn default_endpoint() -> String {
    API.to_owned()
}

/// Reads an environment variable.
pub type Var = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where credentials come from besides the settings: the process's environment and home.
pub struct Environment {
    /// Reads a variable.
    pub var: Var,
    /// The home directory, for `~/.aws/credentials`.
    pub home: Option<PathBuf>,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl Environment {
    /// The process's own.
    #[must_use]
    pub fn process() -> Self {
        Self {
            var: Box::new(|name| std::env::var(name).ok().filter(|v| !v.is_empty())),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
}

/// The credentials for `config`: its keys, else the environment's, else the shared file's.
///
/// # Errors
///
/// [`Error::Invalid`] naming what was looked at, if none are found, or a key without its secret.
pub fn credentials(config: &Config, environment: &Environment) -> Result<Credentials> {
    match (&config.access_key_id, &config.secret_access_key) {
        (Some(id), Some(secret)) => {
            return Ok(Credentials {
                access_key_id: id.clone(),
                secret_access_key: secret.expose().to_owned(),
                session_token: config.session_token.as_ref().map(|t| t.expose().to_owned()),
            });
        }
        (None, None) => {}
        _ => {
            return Err(Error::Invalid(
                "access_key_id and secret_access_key go together".to_owned(),
            ));
        }
    }
    let var = &environment.var;
    if let (Some(id), Some(secret)) = (var("AWS_ACCESS_KEY_ID"), var("AWS_SECRET_ACCESS_KEY")) {
        return Ok(Credentials {
            access_key_id: id,
            secret_access_key: secret,
            session_token: var("AWS_SESSION_TOKEN"),
        });
    }
    let path = var("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .or_else(|| {
            environment
                .home
                .as_ref()
                .map(|h| h.join(".aws/credentials"))
        });
    let profile = config
        .profile
        .clone()
        .or_else(|| var("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_owned());
    if let Some(path) = &path
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let section = shared_profile(&text, &profile);
        if let (Some(id), Some(secret)) = (
            section.get("aws_access_key_id"),
            section.get("aws_secret_access_key"),
        ) {
            return Ok(Credentials {
                access_key_id: id.clone(),
                secret_access_key: secret.clone(),
                session_token: section.get("aws_session_token").cloned(),
            });
        }
    }
    Err(Error::Invalid(format!(
        "no AWS credentials: set access_key_id and secret_access_key, the AWS_ACCESS_KEY_ID and \
         AWS_SECRET_ACCESS_KEY variables, or profile {profile:?} in {}",
        path.map_or_else(
            || "~/.aws/credentials".to_owned(),
            |p| p.display().to_string()
        )
    )))
}

/// The keys of `[profile]` in a shared credentials file.
fn shared_profile(text: &str, profile: &str) -> BTreeMap<String, String> {
    let mut keys = BTreeMap::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') || line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim() == profile;
        } else if inside && let Some((key, value)) = line.split_once('=') {
            keys.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    keys
}

impl Config {
    fn check(&self) -> Result<()> {
        if self.timeout.0.is_zero() || self.propagation_timeout.0.is_zero() {
            return Err(Error::Invalid(
                "timeout and propagation_timeout must be longer than 0ms".to_owned(),
            ));
        }
        if !(self.endpoint.starts_with("https://") || self.endpoint.starts_with("http://")) {
            return Err(Error::Invalid(format!(
                "endpoint: {:?} is not an http(s) URL",
                self.endpoint
            )));
        }
        Ok(())
    }
}

/// The factory of `type = "route53"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Dns01Provider;
    type Config = Config;
    const TYPE: &'static str = "route53";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Dns01Provider>>> {
        Box::pin(async move {
            let credentials = credentials(&config, &Environment::process())?;
            Ok(Arc::new(Route53::new(config, credentials)?) as Arc<_>)
        })
    }
}

type Https = hyper_rustls::HttpsConnector<HttpConnector>;

/// The provider.
pub struct Route53 {
    config: Config,
    credentials: Credentials,
    host: String,
    client: Client<Https, Full<Bytes>>,
    /// Changes to one record set are read-modify-write: one at a time.
    changes: Mutex<()>,
}

impl std::fmt::Debug for Route53 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route53")
            .field("endpoint", &self.config.endpoint)
            .field("hosted_zone_id", &self.config.hosted_zone_id)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

/// A failed call, for mapping: its status and Route 53's error code.
struct Failure {
    status: StatusCode,
    code: String,
    text: String,
}

impl Failure {
    fn into_error(self, what: &str) -> Error {
        let message = format!("Route 53 refused to {what}: {}", self.text);
        match (self.status, self.code.as_str()) {
            (StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED, _)
            | (
                _,
                "AccessDenied"
                | "InvalidClientTokenId"
                | "SignatureDoesNotMatch"
                | "ExpiredToken"
                | "UnrecognizedClientException",
            ) => Error::Unauthenticated(message),
            (_, "Throttling" | "PriorRequestNotComplete" | "ServiceUnavailable") => {
                Error::Unavailable(message)
            }
            (StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND, _) => Error::Invalid(message),
            _ => Error::Unavailable(message),
        }
    }
}

/// A TXT record set as Route 53 has it.
struct RecordSet {
    ttl: u32,
    /// The values, unquoted.
    values: Vec<String>,
}

fn quoted(value: &str) -> String {
    format!("\"{value}\"")
}

fn unquoted(value: &str) -> String {
    value.trim().trim_matches('"').to_owned()
}

impl Route53 {
    /// The provider for `config`, signing with `credentials`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for settings out of range.
    pub fn new(config: Config, credentials: Credentials) -> Result<Self> {
        config.check()?;
        let host = config
            .endpoint
            .parse::<http::Uri>()
            .ok()
            .and_then(|uri| uri.authority().map(ToString::to_string))
            .ok_or_else(|| {
                Error::Invalid(format!("endpoint: {:?} has no host", config.endpoint))
            })?;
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
            .build();
        Ok(Self {
            config,
            credentials,
            host,
            client: Client::builder(TokioExecutor::new()).build(connector),
            changes: Mutex::new(()),
        })
    }

    /// One signed call: `method` on `/2013-04-01/{path}` with `query` and `body`; the answer's
    /// XML, or what failed.
    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<String>,
    ) -> std::result::Result<String, Failure> {
        let path = format!("/{VERSION}/{path}");
        let query_text = query
            .iter()
            .map(|(k, v)| format!("{}={}", sigv4::encode(k), sigv4::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!(
            "{}{path}{}{query_text}",
            self.config.endpoint.trim_end_matches('/'),
            if query.is_empty() { "" } else { "?" }
        );
        let body = body.unwrap_or_default();
        let mut headers = vec![("host".to_owned(), self.host.clone())];
        if !body.is_empty() {
            headers.push(("content-type".to_owned(), "application/xml".to_owned()));
        }
        let signed = sigv4::sign(
            &self.credentials,
            &self.config.region,
            "route53",
            &Unsigned {
                method: method.as_str(),
                path: &path,
                query,
                headers: &headers,
                body: body.as_bytes(),
            },
            false,
            SystemTime::now(),
        );
        let mut request = Request::builder().method(method.clone()).uri(&url);
        for (name, value) in headers.iter().chain(&signed) {
            request = request.header(name.as_str(), value.as_str());
        }
        let unavailable = |text: String| Failure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: String::new(),
            text,
        };
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| unavailable(format!("{url} is not a URL: {error}")))?;
        let answered = tokio::time::timeout(self.config.timeout.0, async {
            let response = self.client.request(request).await.map_err(|e| chain(&e))?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|e| chain(&e))?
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
            Ok(Err(error)) => return Err(unavailable(format!("{method} {path}: {error}"))),
            Ok(Ok(answer)) => answer,
        };
        let text = String::from_utf8_lossy(&body).into_owned();
        if status.is_success() {
            return Ok(text);
        }
        let code = xml::text(&text, "Code").unwrap_or_default();
        let message = xml::text(&text, "Message").unwrap_or_default();
        Err(Failure {
            status,
            text: format!("{status}: {code} {message}"),
            code,
        })
    }

    /// The hosted zone's id: `hosted_zone_id`, or found by name (`ListHostedZonesByName`): the
    /// zone the core found, then each other name the record is under, longest first
    /// ([`TxtRecord::zone_candidates`]); the first Route 53 has.
    async fn zone(&self, record: &TxtRecord) -> Result<String> {
        if let Some(id) = &self.config.hosted_zone_id {
            return Ok(id.trim_start_matches("/hostedzone/").to_owned());
        }
        let candidates = record.zone_candidates();
        for name in &candidates {
            let answer = self
                .call(
                    Method::GET,
                    "hostedzonesbyname",
                    &[
                        ("dnsname".to_owned(), name.clone()),
                        ("maxitems".to_owned(), "1".to_owned()),
                    ],
                    None,
                )
                .await
                .map_err(|failure| {
                    failure.into_error(&format!("look up the hosted zone {name}"))
                })?;
            // Route 53 lists the zones from `dnsname` on: the first is another zone when it has
            // none of that name.
            if let Some(id) = xml::elements(&answer, "HostedZone")
                .into_iter()
                .find(|z| xml::text(z, "Name").is_some_and(|n| n.eq_ignore_ascii_case(name)))
                .and_then(|z| xml::text(z, "Id"))
            {
                debug!(record = %record.name, zone = %name, "found the hosted zone");
                return Ok(id.trim_start_matches("/hostedzone/").to_owned());
            }
        }
        Err(Error::Invalid(format!(
            "Route 53 has no hosted zone holding {} that these credentials can see (looked for \
             {}); set hosted_zone_id or allow route53:ListHostedZonesByName",
            fqdn(&record.name),
            candidates.join(", ")
        )))
    }

    /// The TXT record set at `name`, if any.
    async fn record_set(&self, zone: &str, name: &str) -> Result<Option<RecordSet>> {
        let answer = self
            .call(
                Method::GET,
                &format!("hostedzone/{zone}/rrset"),
                &[
                    ("name".to_owned(), name.to_owned()),
                    ("type".to_owned(), "TXT".to_owned()),
                    ("maxitems".to_owned(), "1".to_owned()),
                ],
                None,
            )
            .await
            .map_err(|failure| failure.into_error(&format!("list the TXT records at {name}")))?;
        Ok(xml::elements(&answer, "ResourceRecordSet")
            .into_iter()
            .find(|set| {
                xml::text(set, "Name").is_some_and(|n| n.eq_ignore_ascii_case(name))
                    && xml::text(set, "Type").as_deref() == Some("TXT")
            })
            .map(|set| RecordSet {
                ttl: xml::text(set, "TTL")
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(self.config.ttl),
                values: xml::texts(set, "Value")
                    .iter()
                    .map(|v| unquoted(v))
                    .collect(),
            }))
    }

    /// Sends one change to the TXT set at `name`; the change's id.
    async fn change(
        &self,
        zone: &str,
        action: &str,
        name: &str,
        ttl: u32,
        values: &[String],
    ) -> Result<String> {
        let records = values.iter().fold(String::new(), |mut text, v| {
            text.push_str("<ResourceRecord><Value>");
            text.push_str(&xml::escape(&quoted(v)));
            text.push_str("</Value></ResourceRecord>");
            text
        });
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ChangeResourceRecordSetsRequest xmlns=\"https://route53.amazonaws.com/doc/{VERSION}/\">\
             <ChangeBatch><Comment>cachedaddy ACME challenge</Comment><Changes><Change>\
             <Action>{action}</Action><ResourceRecordSet><Name>{}</Name><Type>TXT</Type>\
             <TTL>{ttl}</TTL><ResourceRecords>{records}</ResourceRecords></ResourceRecordSet>\
             </Change></Changes></ChangeBatch></ChangeResourceRecordSetsRequest>",
            xml::escape(name)
        );
        let answer = self
            .call(
                Method::POST,
                &format!("hostedzone/{zone}/rrset"),
                &[],
                Some(body),
            )
            .await
            .map_err(|failure| failure.into_error(&format!("change the TXT records at {name}")))?;
        xml::text(&answer, "Id")
            .map(|id| id.trim_start_matches("/change/").to_owned())
            .ok_or_else(|| {
                Error::Unavailable(format!(
                    "Route 53 answered a change at {name} without its id"
                ))
            })
    }

    /// Waits until change `id` is `INSYNC`.
    async fn wait(&self, id: &str, name: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.config.propagation_timeout.0;
        loop {
            let answer = self
                .call(Method::GET, &format!("change/{id}"), &[], None)
                .await
                .map_err(|failure| {
                    failure.into_error(&format!("tell whether change {id} is in sync"))
                })?;
            let status = xml::text(&answer, "Status").unwrap_or_default();
            if status == "INSYNC" {
                return Ok(());
            }
            if tokio::time::Instant::now() + POLL > deadline {
                return Err(Error::Unavailable(format!(
                    "the TXT record at {name} was not INSYNC in {:?} (change {id} is {status})",
                    self.config.propagation_timeout.0
                )));
            }
            debug!(%id, %status, "waiting for the change to be INSYNC");
            tokio::time::sleep(POLL).await;
        }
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

/// A name as Route 53 writes it: lowercase, with its trailing dot.
fn fqdn(name: &str) -> String {
    let mut name = name.to_ascii_lowercase();
    if !name.ends_with('.') {
        name.push('.');
    }
    name
}

impl Dns01Provider for Route53 {
    fn needs(&self) -> Dns01Needs {
        Dns01Needs::new().reports_propagation()
    }

    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>> {
        Box::pin(async move {
            let zone = self.zone(&record).await?;
            let name = fqdn(&record.name);
            let change = {
                let _one = self.changes.lock().await;
                let current = self.record_set(&zone, &name).await?;
                let (ttl, mut values) =
                    current.map_or((self.config.ttl, Vec::new()), |set| (set.ttl, set.values));
                if values.contains(&record.value) {
                    debug!(%name, "the TXT value is already there");
                    return Ok(RecordId(zone));
                }
                values.push(record.value.clone());
                self.change(&zone, "UPSERT", &name, ttl, &values).await?
            };
            self.wait(&change, &name).await?;
            Ok(RecordId(zone))
        })
    }

    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let zone = id.0;
            let name = fqdn(&record.name);
            let _one = self.changes.lock().await;
            let Some(set) = self.record_set(&zone, &name).await? else {
                return Ok(());
            };
            if !set.values.contains(&record.value) {
                return Ok(());
            }
            let remaining: Vec<String> = set
                .values
                .iter()
                .filter(|v| **v != record.value)
                .cloned()
                .collect();
            if remaining.is_empty() {
                self.change(&zone, "DELETE", &name, set.ttl, &set.values)
                    .await?;
            } else {
                self.change(&zone, "UPSERT", &name, set.ttl, &remaining)
                    .await?;
            }
            Ok(())
        })
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod fake;

#[cfg(test)]
mod conformance;

#[cfg(test)]
mod tests;
