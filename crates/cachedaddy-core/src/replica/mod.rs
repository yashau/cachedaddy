//! Streaming between replicas (the docs, *Coalescing*, *Streaming between replicas*): a replica
//! whose fetch finds another replica holding the key's lease asks that replica's internal
//! listener for the fetch in flight, and streams its spool as it lands, instead of waiting for
//! the commit.
//!
//! **The exchange.** `GET /internal/v1/flights/<cache>/<hex of the key>` to the address the
//! lease names as its owner (`http://host:port`, or `https://` with `[internal.tls]`), signed
//! ([`sign`]). The holder answers `404` when it has no body in flight for the key (none, or it
//! settled without one: a 304, a failure, a rewritten document), and `200` with the head the
//! waiting side needs and then the spool from byte 0: the stored fields of upstream's answer
//! (never its other fields, so no cookie or credential), the length upstream declared
//! (`x-cachedaddy-length`), the digests the holder verifies the body against
//! (`x-cachedaddy-checksums`, hex), then the body followed by the 32-byte SHA-256 of the body.
//! The holder sends the end of the body only once its own verification passed (the spool's
//! readers hold back the last byte until then), so a body it refuses reaches the waiting side as
//! a cut stream. The waiting side checks the length, every digest and the SHA-256 suffix as its
//! own fetch would; it never commits (the holder does). Nothing of the client's request (its
//! credentials, its headers) is sent; nothing of upstream's request either.

pub(crate) mod sign;

use std::path::Path;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{CacheKey, CacheName, Checksum};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

use self::sign::{Keys, NONCE, SIGNATURE, Signed, TIME, hex, nonce, seconds, unhex};
use crate::settings::{self, KeyExchange};

/// Every internal path starts so.
pub(crate) const PREFIX: &str = "/internal/v1/flights/";
/// The length upstream declared for the body, if it did.
pub(crate) const LENGTH: &str = "x-cachedaddy-length";
/// The digests the holder verifies the body against, in hex, comma-separated.
pub(crate) const CHECKSUMS: &str = "x-cachedaddy-checksums";
/// The length of the SHA-256 that follows the body.
pub(crate) const SUFFIX: usize = 32;

/// How long the waiting side waits for a TCP connection (and TLS handshake) to the holder.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// The path of `cache`'s `key`.
pub(crate) fn path(cache: &str, key: &str) -> String {
    format!("{PREFIX}{cache}/{}", hex(key.as_bytes()))
}

/// The cache and key a path names; `None` if it names none.
pub(crate) fn parse(path: &str) -> Option<(CacheName, CacheKey)> {
    let (cache, key) = path.strip_prefix(PREFIX)?.split_once('/')?;
    let key = String::from_utf8(unhex(key)?).ok()?;
    Some((CacheName::new(cache).ok()?, CacheKey::new(key)))
}

/// The digests of a [`CHECKSUMS`] value; one that is not a digest is left out.
pub(crate) fn checksums(value: &str) -> Vec<Checksum> {
    value
        .split(',')
        .filter_map(|hex| Checksum::from_hex(hex.trim()))
        .collect()
}

/// The [`CHECKSUMS`] value for `checksums`.
pub(crate) fn checksums_value(checksums: &[Checksum]) -> String {
    checksums
        .iter()
        .map(|c| hex(&c.value))
        .collect::<Vec<_>>()
        .join(",")
}

/// The waiting side: signs and sends requests to the holders other replicas' leases name.
pub(crate) struct Peer {
    keys: Keys,
    tls: bool,
    client: Client<cachedaddy_tls::Observed<HttpsConnector<HttpConnector>>, Empty<Bytes>>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer")
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

/// Why the waiting side did not stream from the holder, and waits for its commit instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fallback {
    /// The lease names no internal endpoint: the holder runs none, or another scheme.
    NoEndpoint,
    /// The holder could not be reached, or its answer broke off before its head.
    Unreachable(String),
    /// The holder refused the request (its status): a signature it would not accept.
    Refused(StatusCode),
    /// The holder has no body in flight for the key.
    NotInFlight,
    /// The holder's lease ended (committed, failed or lapsed) before it answered.
    LeaseEnded,
}

impl Fallback {
    /// The metric's `reason`.
    pub(crate) const fn reason(&self) -> &'static str {
        match self {
            Self::NoEndpoint => "no_endpoint",
            Self::Unreachable(_) => "unreachable",
            Self::Refused(_) => "refused",
            Self::NotInFlight => "not_in_flight",
            Self::LeaseEnded => "lease_ended",
        }
    }
}

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEndpoint => f.write_str("the lease names no internal endpoint"),
            Self::Unreachable(error) => write!(f, "cannot reach the holder: {error}"),
            Self::Refused(status) => write!(f, "the holder refused: {status}"),
            Self::NotInFlight => f.write_str("the holder has no body in flight"),
            Self::LeaseEnded => f.write_str("the holder's lease ended before it answered"),
        }
    }
}

/// A holder's answer: the head the waiting side needs, and the body still arriving.
#[derive(Debug)]
pub(crate) struct Remote {
    /// The stored fields of upstream's answer.
    pub(crate) headers: HeaderMap,
    /// The length upstream declared.
    pub(crate) length: Option<u64>,
    /// The digests the holder verifies the body against.
    pub(crate) checksums: Vec<Checksum>,
    /// The body, then its SHA-256.
    pub(crate) body: Incoming,
}

impl Peer {
    /// A client signing with `internal`'s secret, over TLS when it has `tls`.
    ///
    /// # Errors
    ///
    /// If its CA file cannot be read.
    pub(crate) fn new(internal: &settings::Internal) -> Result<Self, String> {
        let keys = Keys::new(&internal.secret, internal.rotating_secret.as_ref());
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(CONNECT_TIMEOUT));
        http.set_nodelay(true);
        let builder = hyper_rustls::HttpsConnectorBuilder::new();
        let connector = match &internal.tls {
            Some(tls) => {
                let builder = builder.with_tls_config(client_tls(tls.ca_file.as_deref())?);
                let builder = builder.https_only();
                let builder = match &tls.server_name {
                    Some(name) => {
                        let name = rustls::pki_types::ServerName::try_from(name.clone()).map_err(
                            |_| format!("[internal.tls] server_name {name:?} is not a name"),
                        )?;
                        builder.with_server_name_resolver(
                            hyper_rustls::FixedServerNameResolver::new(name),
                        )
                    }
                    None => builder,
                };
                builder.enable_http1().wrap_connector(http)
            }
            None => builder
                .with_tls_config(client_tls(None)?)
                .https_or_http()
                .enable_http1()
                .wrap_connector(http),
        };
        // No idle connection is kept: a pooled one to a holder that has since gone silent (its
        // host dropping packets) would hold the request until its timeout, where a new one
        // fails within the connect bound. A stream is one request per object fetched, so a
        // handshake each costs little.
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .pool_timer(TokioTimer::new())
            .timer(TokioTimer::new())
            .build(cachedaddy_tls::Observed::new(
                connector,
                "replica",
                KeyExchange::PqOnly,
            ));
        Ok(Self {
            keys,
            tls: internal.tls.is_some(),
            client,
        })
    }

    /// Asks `owner` for `cache`'s `key` in flight, waiting at most `timeout` for the head.
    pub(crate) async fn open(
        &self,
        owner: &str,
        cache: &CacheName,
        key: &CacheKey,
        timeout: Duration,
    ) -> Result<Remote, Fallback> {
        let scheme = if self.tls { "https://" } else { "http://" };
        let authority = owner
            .strip_prefix(scheme)
            .filter(|rest| {
                rest.parse::<http::uri::Authority>()
                    .is_ok_and(|a| a.as_str() == *rest && a.port_u16().is_some())
            })
            .ok_or(Fallback::NoEndpoint)?;
        let path = path(cache.as_str(), key.as_str());
        let time = seconds(SystemTime::now());
        let nonce = nonce();
        let signature = self.keys.sign(&Signed {
            method: "GET",
            path: &path,
            authority,
            cache: cache.as_str(),
            key: key.as_str(),
            time,
            nonce: &nonce,
        });
        let uri: http::Uri = format!("{scheme}{authority}{path}")
            .parse()
            .map_err(|_| Fallback::NoEndpoint)?;
        let mut request = http::Request::new(Empty::new());
        *request.method_mut() = Method::GET;
        *request.uri_mut() = uri;
        let headers = request.headers_mut();
        headers.insert(TIME, HeaderValue::from(time));
        headers.insert(
            NONCE,
            HeaderValue::from_str(&nonce).map_err(|_| Fallback::NoEndpoint)?,
        );
        headers.insert(
            SIGNATURE,
            HeaderValue::from_str(&signature).map_err(|_| Fallback::NoEndpoint)?,
        );
        let response = tokio::time::timeout(timeout, self.client.request(request))
            .await
            .map_err(|_| Fallback::Unreachable(format!("no answer within {timeout:?}")))?
            .map_err(|error| Fallback::Unreachable(crate::fetch::upstream::chain(&error)))?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(Fallback::NotInFlight),
            status => return Err(Fallback::Refused(status)),
        }
        let (parts, body) = response.into_parts();
        let text = |name| parts.headers.get(name).and_then(|v| v.to_str().ok());
        let length = text(LENGTH).and_then(|v| v.parse().ok());
        let checksums = text(CHECKSUMS).map_or_else(Vec::new, checksums);
        let mut headers = parts.headers.clone();
        for name in [LENGTH, CHECKSUMS] {
            headers.remove(name);
        }
        for name in [
            http::header::CONTENT_LENGTH,
            http::header::TRANSFER_ENCODING,
            http::header::DATE,
            http::header::CONNECTION,
        ] {
            headers.remove(name);
        }
        Ok(Remote {
            headers,
            length,
            checksums,
            body,
        })
    }
}

/// Client TLS trusting the PEM certificates in `ca_file`, or the Mozilla roots without one;
/// post-quantum only, as the internal listener is (both ends are cachedaddy).
fn client_tls(ca_file: Option<&Path>) -> Result<rustls::ClientConfig, String> {
    let roots = match ca_file {
        Some(path) => {
            let certs = CertificateDer::pem_file_iter(path)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if certs.is_empty() {
                return Err(format!("{} holds no PEM certificate", path.display()));
            }
            let mut roots = rustls::RootCertStore::empty();
            for cert in certs {
                roots
                    .add(cert)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
            roots
        }
        None => rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    };
    Ok(cachedaddy_tls::client_config(KeyExchange::PqOnly, roots))
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::Checksum;

    use super::{checksums, checksums_value, parse, path};

    #[test]
    fn a_path_names_its_cache_and_key() {
        let path = path("pypi", "files/a b/ü?x=1#y");
        assert!(path.starts_with("/internal/v1/flights/pypi/"));
        let (cache, key) = parse(&path).unwrap();
        assert_eq!(cache.as_str(), "pypi");
        assert_eq!(key.as_str(), "files/a b/ü?x=1#y");
        assert!(parse("/internal/v1/flights/pypi").is_none());
        assert!(parse("/internal/v1/flights/pypi/zz").is_none());
        assert!(parse("/elsewhere/pypi/00").is_none());
    }

    #[test]
    fn checksums_round_trip() {
        let sha1 = Checksum::from_hex(&"ab".repeat(20)).unwrap();
        let sha256 = Checksum::from_hex(&"cd".repeat(32)).unwrap();
        let value = checksums_value(&[sha1.clone(), sha256.clone()]);
        assert_eq!(checksums(&value), vec![sha1, sha256]);
        assert_eq!(checksums("nope,"), Vec::new());
    }

    /// A holder that answers one request on a kept-alive connection and then goes silent on it,
    /// while new connections are refused (its listener gone): a host whose internal port
    /// started dropping packets, as a waiting replica holding a pooled connection sees it.
    async fn silent_after_one() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            drop(listener);
            let mut buf = vec![0u8; 8192];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "the first request ended early");
                seen.extend_from_slice(&buf[..n]);
            }
            let body = [b"ok".as_slice(), &[0u8; super::SUFFIX]].concat();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n{}: 2\r\n\r\n",
                body.len(),
                super::LENGTH
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            // Silent from here: whatever comes next is read and never answered.
            loop {
                if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        address
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "sockets and aws-lc's HMAC")]
    async fn a_silent_holder_falls_back_within_the_connect_bound_whatever_was_pooled() {
        use http_body_util::BodyExt as _;
        let internal = crate::settings::Internal {
            address: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            advertise: None,
            secret: cachedaddy_api::Secret::new("0123456789abcdef0123456789abcdef"),
            rotating_secret: None,
            window: cachedaddy_api::HumanDuration(std::time::Duration::from_secs(30)),
            allow: Vec::new(),
            tls: None,
        };
        let peer = super::Peer::new(&internal).unwrap();
        let holder = silent_after_one().await;
        let owner = format!("http://{holder}");
        let cache = cachedaddy_api::CacheName::new("files").unwrap();
        let key = cachedaddy_api::CacheKey::new("a");
        let wait = std::time::Duration::from_secs(20);
        let first = peer.open(&owner, &cache, &key, wait).await.unwrap();
        first.body.collect().await.unwrap();
        // Time for a pool to take the connection back, had it one.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        let second = peer.open(&owner, &cache, &key, wait).await;
        assert!(
            matches!(second, Err(super::Fallback::Unreachable(_))),
            "{second:?}"
        );
        assert!(
            started.elapsed() < super::CONNECT_TIMEOUT + std::time::Duration::from_secs(1),
            "fell back after {:?}, not within the connect bound",
            started.elapsed()
        );
    }
}
