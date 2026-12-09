//! An upstream that closes a pooled connection just as the client reuses it: the request was
//! written, so hyper-util does not resend it, and without the client's one resend on a new
//! connection the fetch fails ("connection closed before message completed" over HTTP/1.1, a
//! broken HTTP/2 connection over h2).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use cachedaddy_api::{
    CacheName, Headers, Method, Plan, Protocol, Request, Result, UpstreamRequest,
};
use http_body_util::Full;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::{Call, Client};
use crate::Metrics;
use crate::net::PathPrefix;
use crate::route::Route;

#[derive(Debug)]
struct Nothing;

impl Protocol for Nothing {
    fn classify(&self, _: &Request) -> Result<Plan> {
        Err(cachedaddy_api::Error::NotFound)
    }
}

fn route() -> Route {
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
        fetch: crate::settings::Fetch::default(),
        min_age: None,
        deny: None,
        uploads_cap: None,
        http_version: None,
        labels: crate::route::Labels::default(),
    }
}

fn request(method: Method, url: String) -> UpstreamRequest {
    UpstreamRequest {
        method,
        url,
        headers: Headers::new(),
    }
}

/// How many connections a fake upstream accepted.
type Accepted = Arc<AtomicUsize>;

/// An HTTP/1.1 upstream that answers the first `answered` requests on each connection with
/// `ok`, keeping it alive, and closes the connection when the next one arrives, unanswered.
async fn http1_upstream(answered: usize) -> (SocketAddr, Accepted) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Accepted::default();
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut requests = 0;
                loop {
                    let mut buffer = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buffer[..n]);
                    while let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        seen.drain(..end + 4);
                        requests += 1;
                        if requests > answered {
                            // The request was written; the upstream drops the connection.
                            return;
                        }
                        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                        if stream.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (address, accepted)
}

/// The same over TLS and HTTP/2, for `localhost`, with the roots that trust it.
async fn http2_upstream(answered: usize) -> (SocketAddr, Accepted, rustls::RootCertStore) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certified.cert.der().clone()], key)
    .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Accepted::default();
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let requests = Arc::new(AtomicUsize::new(0));
                let drop_it = Arc::new(tokio::sync::Notify::new());
                let service = {
                    let drop_it = Arc::clone(&drop_it);
                    hyper::service::service_fn(move |_| {
                        let n = requests.fetch_add(1, Ordering::SeqCst) + 1;
                        let drop_it = Arc::clone(&drop_it);
                        async move {
                            if n > answered {
                                drop_it.notify_one();
                                std::future::pending::<()>().await;
                            }
                            Ok::<_, Infallible>(http::Response::new(Full::new(Bytes::from_static(
                                b"ok",
                            ))))
                        }
                    })
                };
                let connection = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service);
                // Dropping the connection closes the socket under the open stream.
                tokio::select! {
                    _ = connection => {}
                    () = drop_it.notified() => {}
                }
            });
        }
    });
    (address, accepted, roots)
}

async fn status(client: &Client, method: Method, url: &str) -> std::result::Result<u16, String> {
    let route = route();
    let request = request(method, url.to_owned());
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

fn client(roots: Option<rustls::RootCertStore>) -> Client {
    Client::new(Metrics::new().unwrap().cache.clone(), roots)
}

#[tokio::test]
async fn a_get_on_a_reused_http1_connection_the_upstream_closed_is_sent_once_more() {
    let (address, accepted) = http1_upstream(1).await;
    let client = client(None);
    let url = format!("http://{address}/x");
    assert_eq!(status(&client, Method::Get, &url).await, Ok(200));
    assert_eq!(status(&client, Method::Get, &url).await, Ok(200));
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        2,
        "the resend used a new connection"
    );
}

#[tokio::test]
async fn a_get_on_a_reused_http2_connection_the_upstream_closed_is_sent_once_more() {
    let (address, accepted, roots) = http2_upstream(1).await;
    let client = client(Some(roots));
    let url = format!("https://localhost:{}/x", address.port());
    assert_eq!(status(&client, Method::Get, &url).await, Ok(200));
    assert_eq!(status(&client, Method::Get, &url).await, Ok(200));
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        2,
        "the resend used a new connection"
    );
}

#[tokio::test]
async fn only_an_idempotent_request_on_a_reused_connection_is_sent_again() {
    // A POST is not sent again.
    let (address, accepted) = http1_upstream(1).await;
    let client = client(None);
    let url = format!("http://{address}/x");
    assert_eq!(status(&client, Method::Get, &url).await, Ok(200));
    let failed = status(&client, Method::Post, &url).await.unwrap_err();
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "{failed}");
    // A new connection that fails is the upstream's failure, not a stale connection's.
    let (address, accepted) = http1_upstream(0).await;
    let url = format!("http://{address}/x");
    let failed = status(&client, Method::Get, &url).await.unwrap_err();
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "{failed}");
    assert!(
        failed.contains("connection closed before message completed"),
        "{failed}"
    );
}

#[tokio::test]
async fn a_failure_names_every_cause() {
    let closed = crate::tests::ClosedPort::new();
    let dead = closed.address;
    let failed = status(&client(None), Method::Get, &format!("http://{dead}/x"))
        .await
        .unwrap_err();
    // hyper-util's error, the dialer's with each address, and the system's within it.
    for cause in [
        "client error (Connect)",
        &format!("cannot connect to 127.0.0.1: {dead} "),
        "Connection refused",
    ] {
        assert!(failed.contains(cause), "{cause} missing from {failed:?}");
    }
}
