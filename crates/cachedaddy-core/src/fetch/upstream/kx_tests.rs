//! Key exchange with upstreams: post-quantum first, a classical upstream's fallback counted, an
//! upstream held to `pq-only` refused when it offers no X25519MLKEM768, and one with P-384 alone
//! refused under `pq-first`.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use bytes::Bytes;
use cachedaddy_api::{
    CacheName, Headers, Method, Plan, Protocol, Request, Result, UpstreamRequest,
};
use rustls::crypto::aws_lc_rs::kx_group;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::{Call, Client};
use crate::Metrics;
use crate::net::PathPrefix;
use crate::route::Route;
use crate::settings::{Fetch, KeyExchange, UpstreamSettings};

#[derive(Debug)]
struct Nothing;

impl Protocol for Nothing {
    fn classify(&self, _: &Request) -> Result<Plan> {
        Err(cachedaddy_api::Error::NotFound)
    }
}

fn route(fetch: Fetch) -> Route {
    Route {
        name: CacheName::new("test").unwrap(),
        ecosystem: "test".to_owned(),
        hosts: Vec::new(),
        path_prefix: PathPrefix::default(),
        listeners: None,
        allow: Vec::new(),
        max_request_body: 0,
        protocol: Arc::new(Nothing),
        auth: Vec::new(),
        anonymous_from: Vec::new(),
        validator: None,
        fetch,
        min_age: None,
        deny: None,
        uploads_cap: None,
        http_version: None,
        labels: crate::route::Labels::default(),
    }
}

/// An HTTPS upstream on the loopback address `ip` (each test its own, so the counts by host are
/// its own) accepting only `groups`, answering every request `200 ok`; the roots that trust it.
async fn upstream(
    ip: [u8; 4],
    groups: &[&'static dyn rustls::crypto::SupportedKxGroup],
) -> (SocketAddr, rustls::RootCertStore) {
    let ip = IpAddr::from(ip);
    let certified = rcgen::generate_simple_self_signed(vec![ip.to_string()]).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = groups.to_vec();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut seen = Vec::new();
                let mut buffer = [0u8; 4096];
                while let Ok(n) = tls.read(&mut buffer).await {
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buffer[..n]);
                    while let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        seen.drain(..end + 4);
                        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                        if tls.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (address, roots)
}

const CLASSICAL: [&dyn rustls::crypto::SupportedKxGroup; 3] =
    [kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];

async fn get(client: &Client, fetch: Fetch, url: &str) -> std::result::Result<u16, String> {
    let route = route(fetch);
    let request = UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    let body = Bytes::new();
    let call = Call {
        route: &route,
        request: &request,
        validators: None,
        body: &body,
        accept_encoding: "identity",
        authorization: None,
        at: None,
        range: None,
        group: None,
    };
    match client.send(call).await {
        Ok(answer) => Ok(answer.status.as_u16()),
        Err(failure) => Err(failure.message().to_owned()),
    }
}

/// The value of the series of `name` whose labels include each of `labels`.
fn series(text: &str, name: &str, labels: &[&str]) -> Option<u64> {
    text.lines()
        .filter(|line| line.starts_with(&format!("{name}{{")))
        .find(|line| labels.iter().all(|label| line.contains(label)))
        .and_then(|line| line.rsplit(' ').next()?.parse().ok())
}

#[tokio::test]
async fn a_classical_upstream_gets_a_counted_fallback_under_pq_first() {
    let (address, roots) = upstream([127, 0, 0, 21], &CLASSICAL).await;
    let metrics = Metrics::new().unwrap();
    let client = Client::new(metrics.cache.clone(), Some(roots));
    let url = format!("https://{address}/x");
    assert_eq!(get(&client, Fetch::default(), &url).await, Ok(200));
    assert_eq!(
        cachedaddy_tls::client_counts("upstream", "127.0.0.21", "X25519"),
        (1, 0)
    );
    let text = metrics.render().unwrap();
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_client_handshakes_total",
            &[
                r#"client="upstream""#,
                r#"host="127.0.0.21""#,
                r#"group="X25519""#
            ]
        ),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn an_upstream_held_to_pq_only_is_refused_when_classical() {
    let (address, roots) = upstream([127, 0, 0, 22], &CLASSICAL).await;
    let metrics = Metrics::new().unwrap();
    let client = Client::new(metrics.cache.clone(), Some(roots));
    let url = format!("https://{address}/x");
    let fetch = Fetch {
        upstreams: BTreeMap::from([(
            format!("https://{address}"),
            UpstreamSettings {
                key_exchange: Some(KeyExchange::PqOnly),
                ..UpstreamSettings::default()
            },
        )]),
        ..Fetch::default()
    };
    let error = get(&client, fetch, &url).await.unwrap_err();
    assert!(error.contains("HandshakeFailure"), "{error}");
    assert_eq!(
        cachedaddy_tls::client_counts("upstream", "127.0.0.22", "X25519"),
        (0, 1)
    );
    let text = metrics.render().unwrap();
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_client_refused_total",
            &[r#"client="upstream""#, r#"host="127.0.0.22""#]
        ),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn a_p384_only_upstream_is_refused_and_counted_under_pq_first() {
    let (address, roots) = upstream([127, 0, 0, 24], &[kx_group::SECP384R1]).await;
    let metrics = Metrics::new().unwrap();
    let client = Client::new(metrics.cache.clone(), Some(roots));
    let url = format!("https://{address}/x");
    let error = get(&client, Fetch::default(), &url).await.unwrap_err();
    assert!(error.contains("HandshakeFailure"), "{error}");
    assert_eq!(
        cachedaddy_tls::client_counts("upstream", "127.0.0.24", "secp384r1"),
        (0, 1)
    );
    let text = metrics.render().unwrap();
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_client_refused_total",
            &[r#"client="upstream""#, r#"host="127.0.0.24""#]
        ),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn a_pq_upstream_agrees_x25519mlkem768() {
    let (address, roots) = upstream([127, 0, 0, 23], &[kx_group::X25519MLKEM768]).await;
    let metrics = Metrics::new().unwrap();
    let client = Client::new(metrics.cache.clone(), Some(roots));
    let url = format!("https://{address}/x");
    assert_eq!(get(&client, Fetch::default(), &url).await, Ok(200));
    assert_eq!(
        cachedaddy_tls::client_counts("upstream", "127.0.0.23", "X25519MLKEM768"),
        (1, 0)
    );
}
