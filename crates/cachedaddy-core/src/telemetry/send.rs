//! Sends an exporter's [`Push`]es: one HTTP client per exporter, with its own trusted roots.
//!
//! Endpoints are the operator's (a collector, Loki, Sentry), often on a private network, so the
//! upstream client's guard against private addresses does not apply here.

use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{Answer, Headers, Push};
use cachedaddy_tls::Observed;
use http::{HeaderName, HeaderValue, Method, Request, header};
use http_body::Body as _;
use http_body_util::{BodyExt as _, Full};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

use crate::fetch::hygiene::USER_AGENT;

/// The most of an answer's body kept, for error messages.
const KEPT: usize = 4096;

/// The most of an answer's body read at all; past it the answer is cut off.
const READ: usize = 1 << 20;

type Pool = Client<Observed<HttpsConnector<HttpConnector>>, Full<Bytes>>;

/// An exporter's HTTP client.
#[derive(Debug, Clone)]
pub(crate) struct Sender {
    /// HTTP/1.1, or HTTP/2 when TLS's ALPN picks it.
    any: Pool,
    /// HTTP/2 only: prior knowledge over plain TCP, ALPN `h2` over TLS.
    h2: Pool,
}

impl Sender {
    /// A client trusting the Mozilla roots built in and the PEM certificates in `ca_file`.
    pub(crate) fn new(ca_file: Option<&Path>) -> Result<Self, String> {
        let mut roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(path) = ca_file {
            let certs = CertificateDer::pem_file_iter(path)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if certs.is_empty() {
                return Err(format!("{} holds no PEM certificate", path.display()));
            }
            for cert in certs {
                roots
                    .add(cert)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        let kx = cachedaddy_tls::outbound();
        let tls = cachedaddy_tls::client_config(kx, roots);
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(10)));
        http.set_nodelay(true);
        let any = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls.clone())
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(http.clone());
        let h2 = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http2()
            .wrap_connector(http);
        let build = |http2_only: bool| {
            Client::builder(TokioExecutor::new())
                .pool_idle_timeout(Duration::from_secs(60))
                .pool_timer(TokioTimer::new())
                .timer(TokioTimer::new())
                .http2_only(http2_only)
                .clone()
        };
        Ok(Self {
            any: build(false).build(Observed::new(any, "exporter", kx)),
            h2: build(true).build(Observed::new(h2, "exporter", kx)),
        })
    }

    /// Posts `push` and reads the answer, all within `timeout`.
    pub(crate) async fn post(&self, push: Push, timeout: Duration) -> Result<Answer, Unsent> {
        let pool = if push.http2 { &self.h2 } else { &self.any };
        let mut request = Request::new(Full::new(push.body));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = push
            .url
            .parse()
            .map_err(|_| Unsent::never(format!("not a URL: {}", push.url)))?;
        let headers = request.headers_mut();
        headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
        for (name, value) in push.headers.iter() {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Unsent::never(format!("not a header name: {name}")))?;
            // Never echoed: header values may be credentials.
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| Unsent::never(format!("bad value for {name}")))?;
            value.set_sensitive(true);
            headers.append(name, value);
        }
        let exchange = async {
            let response = pool
                .request(request)
                .await
                .map_err(|error| crate::fetch::upstream::chain(&error))?;
            let (parts, mut body) = response.into_parts();
            let mut kept = Vec::new();
            let mut read = 0;
            let mut trailers = Headers::new();
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|error| crate::fetch::upstream::chain(&error))?;
                match frame.into_data() {
                    Ok(data) => {
                        read += data.len();
                        let room = KEPT.saturating_sub(kept.len());
                        kept.extend_from_slice(&data[..data.len().min(room)]);
                        if read > READ {
                            break;
                        }
                    }
                    Err(frame) => {
                        if let Ok(map) = frame.into_trailers() {
                            trailers = headers_of(&map);
                        }
                    }
                }
                if body.is_end_stream() {
                    break;
                }
            }
            Ok::<_, String>(Answer {
                status: parts.status.as_u16(),
                headers: headers_of(&parts.headers),
                trailers,
                body: Bytes::from(kept),
            })
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(error)) => Err(Unsent::transient(error)),
            Err(_) => Err(Unsent::transient(format!(
                "no answer within {}s",
                timeout.as_secs_f64()
            ))),
        }
    }
}

/// Why a push got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsent {
    /// For the log line.
    pub(crate) error: String,
    /// Whether sending it again may work: a connection that failed or broke, or no answer in
    /// time; not a push that cannot be made into a request.
    pub(crate) transient: bool,
}

impl Unsent {
    fn never(error: String) -> Self {
        Self {
            error,
            transient: false,
        }
    }

    fn transient(error: String) -> Self {
        Self {
            error,
            transient: true,
        }
    }
}

fn headers_of(map: &http::HeaderMap) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in map {
        if let Ok(value) = value.to_str() {
            headers.append(name.as_str(), value);
        }
    }
    headers
}
