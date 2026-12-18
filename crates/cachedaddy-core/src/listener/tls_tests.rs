//! Key exchange on the listeners: what each mode accepts and refuses, and what is counted.

use std::time::Duration;

use super::*;
use crate::body::{Body, RequestBody};

/// Answers every request with one byte.
#[derive(Debug)]
struct One;

impl Service for One {
    fn call(
        &self,
        _conn: &Conn,
        _request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response> {
        Box::pin(async move { http::Response::new(Body::full(b"x".to_vec())) })
    }
}

/// A certificate for `localhost` in `dir` (`cert.pem`, `key.pem`), and the roots that trust it.
fn certificate(dir: &tempfile::TempDir) -> rustls::RootCertStore {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    std::fs::write(dir.path().join("cert.pem"), certified.cert.pem()).unwrap();
    std::fs::write(
        dir.path().join("key.pem"),
        certified.signing_key.serialize_pem(),
    )
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    roots
}

fn serve(settings: impl FnOnce(SocketAddr) -> Settings) -> Running {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let address = socket.local_addr().unwrap();
    Running::start(
        TcpListener::from_std(socket).unwrap(),
        address,
        16,
        settings(address),
        Arc::new(One),
        None,
    )
    .unwrap()
}

/// A client listener named `name` with TLS from certificate files, its key exchange `kx`
/// (absent: left out of the configuration); the roots that trust it.
fn start(name: &str, kx: Option<KeyExchange>) -> (Running, rustls::RootCertStore) {
    let dir = tempfile::tempdir().unwrap();
    let roots = certificate(&dir);
    let server = serve(|address| {
        let mut listener = settings::Listener::new(address);
        listener.name = Some(cachedaddy_api::InstanceName::new(name).unwrap());
        let mut tls = settings::Tls::files(dir.path().join("cert.pem"), dir.path().join("key.pem"));
        if let Some(kx) = kx {
            tls.key_exchange = kx;
        }
        listener.tls = Some(tls);
        Settings::client(
            &listener,
            &Certificates::new(),
            &crate::route::RouteTable::default(),
        )
        .unwrap()
    });
    (server, roots)
}

/// A client offering only the classical groups (X25519, P-256, P-384), as a TLS library
/// without ML-KEM does.
fn classical(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    use rustls::crypto::aws_lc_rs::kx_group;
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    provider.kx_groups = vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];
    rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// A handshake with `config` to `server`: the group the client's session agreed, or the error.
async fn handshake(
    server: &Running,
    config: rustls::ClientConfig,
) -> io::Result<rustls::NamedGroup> {
    Ok(handshake_kind(server, config).await?.0)
}

/// A handshake with `config` to `server`: the group the client's session agreed and the kind of
/// handshake (whether the server asked for another key share first), or the error.
async fn handshake_kind(
    server: &Running,
    config: rustls::ClientConfig,
) -> io::Result<(rustls::NamedGroup, rustls::HandshakeKind)> {
    let tcp = TcpStream::connect(server.local).await.unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let stream = connector.connect(name, tcp).await?;
    let session = stream.get_ref().1;
    Ok((
        session.negotiated_key_exchange_group().unwrap().name(),
        session.handshake_kind().unwrap(),
    ))
}

/// The value of the series of `name` whose labels include each of `labels`.
fn series(text: &str, name: &str, labels: &[&str]) -> Option<u64> {
    text.lines()
        .filter(|line| line.starts_with(&format!("{name}{{")))
        .find(|line| labels.iter().all(|label| line.contains(label)))
        .and_then(|line| line.rsplit(' ').next()?.parse().ok())
}

/// Waits until `seen` holds: the server's side of a handshake ends just after the client's.
async fn eventually(seen: impl Fn() -> bool) {
    for _ in 0..500 {
        if seen() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not counted within 5s");
}

#[tokio::test]
async fn a_default_listener_refuses_a_classical_client() {
    let (server, roots) = start("tls-default", None);
    let error = handshake(&server, classical(roots)).await.unwrap_err();
    assert!(error.to_string().contains("HandshakeFailure"), "{error}");
    let counts = cachedaddy_tls::ServerHandshakes::for_listener("tls-default");
    eventually(|| counts.refused() == 1).await;
    assert_eq!(counts.with_group("X25519"), 0);
    let text = crate::Metrics::new().unwrap().render().unwrap();
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_refused_total",
            &[r#"listener="tls-default""#]
        ),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn a_default_listener_refuses_and_counts_a_tls12_only_client() {
    let (server, roots) = start("tls-default-tls12", None);
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    provider
        .kx_groups
        .retain(|group| !cachedaddy_tls::is_post_quantum(group.name()));
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let error = handshake(&server, config).await.unwrap_err();
    assert!(error.to_string().contains("ProtocolVersion"), "{error}");
    let counts = cachedaddy_tls::ServerHandshakes::for_listener("tls-default-tls12");
    eventually(|| counts.refused() == 1).await;
}

#[tokio::test]
async fn a_pq_first_listener_takes_a_classical_client() {
    let (server, roots) = start("tls-pq-first", Some(KeyExchange::PqFirst));
    // The client's X25519 key share is taken as sent: no HelloRetryRequest for another group.
    assert_eq!(
        handshake_kind(&server, classical(roots)).await.unwrap(),
        (rustls::NamedGroup::X25519, rustls::HandshakeKind::Full)
    );
    let counts = cachedaddy_tls::ServerHandshakes::for_listener("tls-pq-first");
    eventually(|| counts.with_group("X25519") == 1).await;
    assert_eq!(counts.refused(), 0);
    let text = crate::Metrics::new().unwrap().render().unwrap();
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_handshakes_total",
            &[r#"listener="tls-pq-first""#, r#"group="X25519""#]
        ),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn a_pq_first_listener_refuses_and_counts_a_p384_only_client() {
    let (server, roots) = start("tls-pq-first-p384", Some(KeyExchange::PqFirst));
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::SECP384R1];
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let error = handshake(&server, config).await.unwrap_err();
    assert!(error.to_string().contains("HandshakeFailure"), "{error}");
    let counts = cachedaddy_tls::ServerHandshakes::for_listener("tls-pq-first-p384");
    eventually(|| counts.refused() == 1).await;
}

#[tokio::test]
async fn a_pq_client_agrees_x25519mlkem768_with_either_listener() {
    for (name, kx) in [
        ("tls-pq-client-default", None),
        ("tls-pq-client-first", Some(KeyExchange::PqFirst)),
    ] {
        let (server, roots) = start(name, kx);
        let client = cachedaddy_tls::client_config(KeyExchange::PqFirst, roots);
        let group = handshake(&server, client).await.unwrap();
        assert_eq!(group, rustls::NamedGroup::X25519MLKEM768, "{name}");
        let counts = cachedaddy_tls::ServerHandshakes::for_listener(name);
        eventually(|| counts.with_group("X25519MLKEM768") == 1).await;
    }
}

#[tokio::test]
async fn the_internal_listener_is_post_quantum_only() {
    let dir = tempfile::tempdir().unwrap();
    let roots = certificate(&dir);
    let server = serve(|address| {
        let internal = settings::Internal {
            address,
            advertise: None,
            secret: cachedaddy_api::Secret::new("0123456789abcdef0123456789abcdef"),
            rotating_secret: None,
            window: cachedaddy_api::HumanDuration(Duration::from_secs(30)),
            allow: Vec::new(),
            tls: Some(settings::InternalTls {
                cert: dir.path().join("cert.pem"),
                key: dir.path().join("key.pem"),
                ca_file: None,
                server_name: None,
                kernel: true,
            }),
        };
        Settings::internal(&internal).unwrap()
    });
    let counts = cachedaddy_tls::ServerHandshakes::for_listener("internal");
    let refused = counts.refused();
    let error = handshake(&server, classical(roots.clone()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("HandshakeFailure"), "{error}");
    eventually(|| counts.refused() > refused).await;
    let client = cachedaddy_tls::client_config(KeyExchange::PqFirst, roots);
    let group = handshake(&server, client).await.unwrap();
    assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
}
