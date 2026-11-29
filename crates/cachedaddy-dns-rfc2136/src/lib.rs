//! The RFC 2136 DNS-01 provider: `[[dns]] type = "rfc2136"`.
//!
//! Challenge records are added and removed by DNS UPDATE (RFC 2136) sent to the zone's primary
//! server over TCP, signed with TSIG (RFC 8945) by hickory-proto's signer: HMAC-SHA256 by default,
//! or HMAC-SHA384 or -SHA512. Each record is added beside any others at its name (a name and its
//! wildcard share `_acme-challenge.<name>`) and deleted by its value alone, so concurrent orders
//! never remove each other's records. A NOERROR answer must carry a valid TSIG signature from the
//! same key; unsigned updates only with `unsigned = true`, for a server that accepts them by
//! address.
//!
//! ```toml
//! [[dns]]
//! name = "primary"
//! type = "rfc2136"
//! server = "192.0.2.53:53"
//! tsig_key = "cachedaddy-acme"
//! tsig_algorithm = "hmac-sha256"
//! tsig_secret_file = "/run/credentials/cachedaddy.service/tsig"
//! ```

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    self as api, BoxFuture, Dns01Provider, Error, HumanDuration, RecordId, Result, Secret,
    TxtRecord,
};
use hickory_proto::op::{Message, ResponseCode, update_message};
use hickory_proto::rr::rdata::TXT;
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
use hickory_proto::rr::{Name, RData, RecordSet, RecordType, TSigner};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tracing::debug;

/// How far a TSIG signature's time may be from the server's clock, in seconds: RFC 8945's
/// recommended 300.
const FUDGE: u16 = 300;

/// A TSIG algorithm hickory-proto can sign with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Algorithm {
    /// HMAC-SHA256, the default (RFC 8945's mandatory one).
    #[default]
    #[serde(rename = "hmac-sha256")]
    HmacSha256,
    /// HMAC-SHA384.
    #[serde(rename = "hmac-sha384")]
    HmacSha384,
    /// HMAC-SHA512.
    #[serde(rename = "hmac-sha512")]
    HmacSha512,
}

impl Algorithm {
    fn tsig(self) -> TsigAlgorithm {
        match self {
            Self::HmacSha256 => TsigAlgorithm::HmacSha256,
            Self::HmacSha384 => TsigAlgorithm::HmacSha384,
            Self::HmacSha512 => TsigAlgorithm::HmacSha512,
        }
    }
}

/// The settings of `[[dns]] type = "rfc2136"`, as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tsig_key: Option<String>,
    #[serde(default)]
    tsig_algorithm: Algorithm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tsig_secret: Option<Secret>,
    #[serde(default)]
    unsigned: bool,
    #[serde(default = "default_ttl")]
    ttl: u32,
    #[serde(default = "default_timeout")]
    timeout: HumanDuration,
}

const fn default_ttl() -> u32 {
    60
}

const fn default_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}

/// The settings of `[[dns]] type = "rfc2136"`, checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw", into = "Raw")]
pub struct Config {
    /// The zone's primary server, `host:port`, which takes the updates.
    pub server: String,
    /// The zone to update, overriding the one found from the record's name (where the SOA is).
    pub zone: Option<String>,
    /// The TSIG key's name, as the server knows it.
    pub tsig_key: Option<String>,
    /// The TSIG algorithm.
    pub tsig_algorithm: Algorithm,
    /// The TSIG secret, base64, as in BIND's and Knot's key files; or `tsig_secret_file`.
    pub tsig_secret: Option<Secret>,
    /// Send updates unsigned: only for a server that allows them by address.
    pub unsigned: bool,
    /// The records' TTL, in seconds.
    pub ttl: u32,
    /// How long one update may take, connection included.
    pub timeout: HumanDuration,
}

impl TryFrom<Raw> for Config {
    type Error = String;

    fn try_from(raw: Raw) -> std::result::Result<Self, String> {
        if !raw.server.contains(':') {
            return Err(format!(
                "server: {:?} needs a port, as {}:53",
                raw.server, raw.server
            ));
        }
        match (&raw.tsig_key, &raw.tsig_secret, raw.unsigned) {
            (Some(_), Some(secret), false) => {
                data_encoding::BASE64
                    .decode(secret.expose().as_bytes())
                    .map_err(|error| format!("tsig_secret is not base64: {error}"))?;
            }
            (None, None, true) => {}
            (Some(_), None, false) => return Err("tsig_key needs tsig_secret".to_owned()),
            (None, Some(_), false) => return Err("tsig_secret needs tsig_key".to_owned()),
            (None, None, false) => {
                return Err(
                    "give tsig_key and tsig_secret, or unsigned = true for a server that \
                     accepts unsigned updates"
                        .to_owned(),
                );
            }
            (_, _, true) => return Err("unsigned = true takes no TSIG key".to_owned()),
        }
        if let Some(key) = &raw.tsig_key {
            Name::from_ascii(key).map_err(|error| format!("tsig_key: {error}"))?;
        }
        if let Some(zone) = &raw.zone {
            Name::from_ascii(zone).map_err(|error| format!("zone: {error}"))?;
        }
        if raw.timeout.0.is_zero() {
            return Err("timeout must be longer than 0ms".to_owned());
        }
        Ok(Self {
            server: raw.server,
            zone: raw.zone,
            tsig_key: raw.tsig_key,
            tsig_algorithm: raw.tsig_algorithm,
            tsig_secret: raw.tsig_secret,
            unsigned: raw.unsigned,
            ttl: raw.ttl,
            timeout: raw.timeout,
        })
    }
}

impl From<Config> for Raw {
    fn from(config: Config) -> Self {
        Self {
            server: config.server,
            zone: config.zone,
            tsig_key: config.tsig_key,
            tsig_algorithm: config.tsig_algorithm,
            tsig_secret: config.tsig_secret,
            unsigned: config.unsigned,
            ttl: config.ttl,
            timeout: config.timeout,
        }
    }
}

/// The factory of `type = "rfc2136"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Dns01Provider;
    type Config = Config;
    const TYPE: &'static str = "rfc2136";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Dns01Provider>>> {
        Box::pin(async move { Ok(Arc::new(Rfc2136::new(&config)?) as Arc<_>) })
    }
}

/// Publishes challenge records by DNS UPDATE.
pub struct Rfc2136 {
    server: String,
    zone: Option<Name>,
    signer: Option<TSigner>,
    ttl: u32,
    timeout: Duration,
}

impl fmt::Debug for Rfc2136 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rfc2136")
            .field("server", &self.server)
            .field("zone", &self.zone)
            .field(
                "key",
                &self.signer.as_ref().map(|s| s.signer_name().to_string()),
            )
            .finish_non_exhaustive()
    }
}

impl Rfc2136 {
    /// The provider for `config`.
    ///
    /// # Errors
    ///
    /// A key the signer refuses.
    pub fn new(config: &Config) -> Result<Self> {
        let signer = match (&config.tsig_key, &config.tsig_secret) {
            (Some(key), Some(secret)) => {
                let secret = data_encoding::BASE64
                    .decode(secret.expose().as_bytes())
                    .map_err(|error| Error::Invalid(format!("tsig_secret: {error}")))?;
                let name = Name::from_ascii(key)
                    .map_err(|error| Error::Invalid(format!("tsig_key: {error}")))?;
                Some(
                    TSigner::new(secret, config.tsig_algorithm.tsig(), name, FUDGE)
                        .map_err(|error| Error::Invalid(format!("TSIG: {error}")))?,
                )
            }
            _ => None,
        };
        let zone = config.zone.as_deref().map(fqdn).transpose()?;
        Ok(Self {
            server: config.server.clone(),
            zone,
            signer,
            ttl: config.ttl,
            timeout: config.timeout.0,
        })
    }

    fn rrset(&self, record: &TxtRecord) -> Result<(RecordSet, Name)> {
        let name = fqdn(&record.name)?;
        let zone = match &self.zone {
            Some(zone) => zone.clone(),
            None => fqdn(&record.zone)?,
        };
        if !zone.zone_of(&name) {
            return Err(Error::Invalid(format!("{name} is not in the zone {zone}")));
        }
        let txt = TXT::try_new(std::iter::once(record.value.as_bytes().to_vec()))
            .map_err(|error| Error::Invalid(format!("the TXT value: {error}")))?;
        let mut rrset = RecordSet::with_ttl(name, RecordType::TXT, self.ttl);
        rrset.add_rdata(RData::TXT(txt));
        Ok((rrset, zone))
    }

    /// Signs and sends `message`, and checks the answer: NOERROR, signed by the same key.
    async fn send(&self, mut message: Message, what: &str) -> Result<()> {
        let mut verifier = match &self.signer {
            Some(signer) => message
                .finalize(signer, now())
                .map_err(|error| Error::Other(Box::new(error)))?,
            None => None,
        };
        let request = message
            .to_vec()
            .map_err(|error| Error::Other(Box::new(error)))?;
        let server = self.server_address().await?;
        let answer = exchange(server, &request, self.timeout).await?;
        let parsed = Message::from_vec(&answer).map_err(|error| {
            Error::Unavailable(format!("{server} answered with a bad message: {error}"))
        })?;
        if parsed.metadata.id != message.metadata.id {
            return Err(Error::Unavailable(format!(
                "{server} answered another message"
            )));
        }
        let code = parsed.metadata.response_code;
        if code != ResponseCode::NoError {
            let tsig = parsed
                .signature
                .as_ref()
                .and_then(|sig| sig.data.error.as_ref())
                .map_or_else(String::new, |error| format!(" (TSIG {error:?})"));
            let message = format!(
                "{server} refused to {what}: {} ({code}){tsig}",
                mnemonic(code)
            );
            return Err(match code {
                // The key is wrong, unknown or out of time (NOTAUTH with a TSIG error), or not
                // allowed to change the zone (REFUSED: the server's update policy).
                ResponseCode::NotAuth | ResponseCode::Refused => Error::Unauthenticated(message),
                // An update the server will never take as sent.
                ResponseCode::FormErr | ResponseCode::NotZone | ResponseCode::NotImp => {
                    Error::Invalid(message)
                }
                _ => Error::Unavailable(message),
            });
        }
        if let Some(verifier) = verifier.as_mut() {
            verifier.verify(&answer).map_err(|error| {
                Error::Unavailable(format!(
                    "{server}'s answer to the update is not signed by the key: {error}"
                ))
            })?;
        }
        Ok(())
    }

    async fn server_address(&self) -> Result<SocketAddr> {
        tokio::net::lookup_host(&self.server)
            .await
            .map_err(|error| {
                Error::Unavailable(format!("cannot resolve {}: {error}", self.server))
            })?
            .next()
            .ok_or_else(|| Error::Unavailable(format!("{} has no address", self.server)))
    }
}

/// A name with its trailing dot.
fn fqdn(name: &str) -> Result<Name> {
    let mut name =
        Name::from_ascii(name).map_err(|error| Error::Invalid(format!("{name:?}: {error}")))?;
    name.set_fqdn(true);
    Ok(name)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Sends one DNS message over TCP and returns the answer's bytes.
/// The rcode as `dig` and the servers' logs name it (NOTAUTH, REFUSED), which hickory's
/// `Display` does not.
fn mnemonic(code: ResponseCode) -> String {
    match u16::from(code) {
        0 => "NOERROR".to_owned(),
        1 => "FORMERR".to_owned(),
        2 => "SERVFAIL".to_owned(),
        3 => "NXDOMAIN".to_owned(),
        4 => "NOTIMP".to_owned(),
        5 => "REFUSED".to_owned(),
        6 => "YXDOMAIN".to_owned(),
        7 => "YXRRSET".to_owned(),
        8 => "NXRRSET".to_owned(),
        9 => "NOTAUTH".to_owned(),
        10 => "NOTZONE".to_owned(),
        other => format!("RCODE{other}"),
    }
}

async fn exchange(server: SocketAddr, request: &[u8], timeout: Duration) -> Result<Vec<u8>> {
    let length = u16::try_from(request.len())
        .map_err(|_| Error::Invalid("the update is too long".to_owned()))?;
    let exchange = async {
        let mut stream = TcpStream::connect(server).await?;
        let mut framed = Vec::with_capacity(request.len() + 2);
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(request);
        stream.write_all(&framed).await?;
        let length = stream.read_u16().await?;
        let mut answer = vec![0; usize::from(length)];
        stream.read_exact(&mut answer).await?;
        Ok::<_, std::io::Error>(answer)
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error)) => Err(Error::Unavailable(format!("{server}: {error}"))),
        Err(_) => Err(Error::Unavailable(format!(
            "{server} did not answer in {timeout:?}"
        ))),
    }
}

impl Dns01Provider for Rfc2136 {
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>> {
        Box::pin(async move {
            let (rrset, zone) = self.rrset(&record)?;
            // Added to the name's TXT records, never replacing them, with no prerequisite.
            let message = update_message::append(rrset, zone.clone(), false, false);
            self.send(
                message,
                &format!("add a TXT record at {} in {zone}", record.name),
            )
            .await?;
            debug!(name = %record.name, %zone, server = %self.server, "challenge record added");
            Ok(RecordId(zone.to_string()))
        })
    }

    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (rrset, _) = self.rrset(&record)?;
            let zone = fqdn(&id.0)?;
            // The one record with this value; deleting one that is gone is no error (RFC 2136
            // section 3.4.2.4 ignores it).
            let message = update_message::delete_by_rdata(rrset, zone.clone(), false);
            self.send(
                message,
                &format!("delete the TXT record at {} in {zone}", record.name),
            )
            .await
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod conformance;
