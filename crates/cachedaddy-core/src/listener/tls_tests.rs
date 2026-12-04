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
        Settings::client(&listener, &Certificates::new()).unwrap()
    });
    (server, roots)
}

/// A client offering only the classical groups (X25519, P-256, P-384), as a TLS library
/// without ML-KEM does.
fn classical(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    provider
        .kx_groups
        .retain(|group| !cachedaddy_tls::is_post_quantum(group.name()));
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
    let tcp = TcpStream::connect(server.local).await.unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let stream = connector.connect(name, tcp).await?;
    Ok(stream
        .get_ref()
        .1
        .negotiated_key_exchange_group()
        .unwrap()
        .name())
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
    let group = handshake(&server, classical(roots)).await.unwrap();
    assert_eq!(group, rustls::NamedGroup::X25519);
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

/// The cipher suite a client offering `offered`, in that order, agrees with `server`.
async fn suite_agreed(
    server: &Running,
    roots: rustls::RootCertStore,
    offered: &[rustls::SupportedCipherSuite],
) -> rustls::CipherSuite {
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    provider.cipher_suites = offered.to_vec();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(server.local).await.unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let stream = connector.connect(name, tcp).await.unwrap();
    stream
        .get_ref()
        .1
        .negotiated_cipher_suite()
        .unwrap()
        .suite()
}

#[tokio::test]
async fn a_listener_prefers_aes_128_gcm_over_a_clients_aes_256_gcm() {
    use rustls::crypto::aws_lc_rs::cipher_suite as s;
    for (name, kx) in [
        ("tls-suite-default", None),
        ("tls-suite-pq-first", Some(KeyExchange::PqFirst)),
    ] {
        let (server, roots) = start(name, kx);
        // OpenSSL's order, which Python's and curl's clients send.
        let openssl = [
            s::TLS13_AES_256_GCM_SHA384,
            s::TLS13_CHACHA20_POLY1305_SHA256,
            s::TLS13_AES_128_GCM_SHA256,
        ];
        assert_eq!(
            suite_agreed(&server, roots.clone(), &openssl).await,
            rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
            "{name}"
        );
        // A client that offers AES-256-GCM alone still gets it.
        assert_eq!(
            suite_agreed(&server, roots, &[s::TLS13_AES_256_GCM_SHA384]).await,
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_listener_follows_a_client_that_leads_with_chacha20() {
    use rustls::crypto::aws_lc_rs::cipher_suite as s;
    let (server, roots) = start("tls-suite-chacha", None);
    let no_aes = [
        s::TLS13_CHACHA20_POLY1305_SHA256,
        s::TLS13_AES_128_GCM_SHA256,
        s::TLS13_AES_256_GCM_SHA384,
    ];
    assert_eq!(
        suite_agreed(&server, roots, &no_aes).await,
        rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
    );
}

#[tokio::test]
async fn a_tls12_client_gets_aes_128_gcm_too() {
    use rustls::crypto::aws_lc_rs::cipher_suite as s;
    let (server, roots) = start("tls-suite-tls12", Some(KeyExchange::PqFirst));
    let offered = [
        s::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        s::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    ];
    assert_eq!(
        suite_agreed(&server, roots, &offered).await,
        rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
    );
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
