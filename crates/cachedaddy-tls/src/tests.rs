//! Handshakes between rustls ends in process: which groups each mode agrees, refuses and counts.

use std::sync::Arc;

use hyper_util::client::legacy::connect::HttpConnector;
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{NamedGroup, RootCertStore};
use tokio::net::{TcpListener, TcpStream};

use super::{
    AesGcm, AesGcmFeatures, KeyExchange, Observed, ServerHandshakes, cipher_suites,
    cipher_suites_with, client_builder_with, client_config, client_counts, leads_with_chacha,
    observed_provider, provider, server_builder,
};

/// A certificate for `localhost` and the roots that trust it.
fn certificate() -> (
    Vec<CertificateDer<'static>>,
    PrivateKeyDer<'static>,
    RootCertStore,
) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = certified.cert.der().clone();
    let key = PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    (vec![cert], key, roots)
}

/// A provider with only `groups`: a client or server as old as its groups.
fn only(groups: &[&'static dyn SupportedKxGroup]) -> CryptoProvider {
    let mut provider = provider(KeyExchange::PqFirst);
    provider.kx_groups = groups.to_vec();
    provider
}

/// A server on `config`, counting its handshakes as `listener`'s; what each handshake agreed is
/// sent back on `results`.
async fn server(
    config: rustls::ServerConfig,
    listener: &str,
) -> (
    u16,
    tokio::sync::mpsc::UnboundedReceiver<Result<NamedGroup, bool>>,
) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let counts = ServerHandshakes::for_listener(listener);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = socket.accept().await {
            let result = match acceptor.accept(tcp).await {
                Ok(stream) => {
                    let connection = stream.get_ref().1;
                    counts.completed(connection);
                    Ok(connection.negotiated_key_exchange_group().unwrap().name())
                }
                Err(error) => Err(counts.failed(&error)),
            };
            let _ = tx.send(result);
        }
    });
    (port, rx)
}

/// A classical server: X25519, P-256 and P-384, no ML-KEM.
fn classical_server(
    cert: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> rustls::ServerConfig {
    rustls::ServerConfig::builder_with_provider(Arc::new(only(&[
        kx_group::X25519,
        kx_group::SECP256R1,
        kx_group::SECP384R1,
    ])))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(cert, key)
    .unwrap()
}

/// Connects with `config` to `port`; the group agreed, or the error.
async fn connect(config: rustls::ClientConfig, port: u16) -> Result<NamedGroup, std::io::Error> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await?;
    Ok(stream
        .get_ref()
        .1
        .negotiated_key_exchange_group()
        .unwrap()
        .name())
}

fn classical_client(roots: RootCertStore) -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(Arc::new(only(&[
        kx_group::X25519,
        kx_group::SECP256R1,
    ])))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth()
}

#[tokio::test]
async fn pq_only_refuses_a_classical_client_and_counts_it() {
    let (cert, key, roots) = certificate();
    let config = server_builder(KeyExchange::PqOnly)
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .unwrap();
    let (port, mut results) = server(config, "test-pq-only").await;
    let error = connect(classical_client(roots), port).await.unwrap_err();
    assert!(error.to_string().contains("HandshakeFailure"), "{error}");
    assert_eq!(results.recv().await.unwrap(), Err(true));
    let counts = ServerHandshakes::for_listener("test-pq-only");
    assert_eq!(counts.refused(), 1);
    assert_eq!(counts.with_group("X25519"), 0);
}

#[tokio::test]
async fn pq_first_takes_a_classical_client() {
    let (cert, key, roots) = certificate();
    let config = server_builder(KeyExchange::PqFirst)
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .unwrap();
    let (port, mut results) = server(config, "test-pq-first").await;
    assert_eq!(
        connect(classical_client(roots), port).await.unwrap(),
        NamedGroup::X25519
    );
    assert_eq!(results.recv().await.unwrap(), Ok(NamedGroup::X25519));
    let counts = ServerHandshakes::for_listener("test-pq-first");
    assert_eq!((counts.with_group("X25519"), counts.refused()), (1, 0));
}

#[tokio::test]
async fn a_pq_client_agrees_x25519mlkem768_in_either_mode() {
    for (kx, listener) in [
        (KeyExchange::PqOnly, "test-pq-client-only"),
        (KeyExchange::PqFirst, "test-pq-client-first"),
    ] {
        let (cert, key, roots) = certificate();
        let config = server_builder(kx)
            .with_no_client_auth()
            .with_single_cert(cert, key)
            .unwrap();
        let (port, mut results) = server(config, listener).await;
        let client = client_config(KeyExchange::PqFirst, roots);
        assert_eq!(
            connect(client, port).await.unwrap(),
            NamedGroup::X25519MLKEM768,
            "{kx}"
        );
        assert_eq!(
            results.recv().await.unwrap(),
            Ok(NamedGroup::X25519MLKEM768)
        );
        let counts = ServerHandshakes::for_listener(listener);
        assert_eq!(counts.with_group("X25519MLKEM768"), 1, "{kx}");
    }
}

/// hyper-rustls's connector over `kx`, observed as `client`.
fn observed(
    kx: KeyExchange,
    roots: RootCertStore,
    client: &'static str,
) -> Observed<hyper_rustls::HttpsConnector<HttpConnector>> {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(client_config(kx, roots))
        .https_only()
        .enable_http1()
        .wrap_connector(http);
    Observed::new(https, client, kx)
}

async fn dial(
    connector: &mut Observed<hyper_rustls::HttpsConnector<HttpConnector>>,
    port: u16,
) -> bool {
    use tower_service::Service as _;
    std::future::poll_fn(|cx| connector.poll_ready(cx))
        .await
        .unwrap();
    let uri = format!("https://localhost:{port}/").parse().unwrap();
    connector.call(uri).await.is_ok()
}

#[tokio::test]
async fn an_outbound_connection_to_a_classical_server_falls_back_under_pq_first() {
    let (cert, key, roots) = certificate();
    let (port, _results) = server(classical_server(cert, key), "test-classical-a").await;
    let mut connector = observed(KeyExchange::PqFirst, roots, "test-pq-first-client");
    assert!(dial(&mut connector, port).await);
    assert!(dial(&mut connector, port).await);
    assert_eq!(
        client_counts("test-pq-first-client", "localhost", "X25519"),
        (2, 0)
    );
    assert_eq!(
        client_counts("test-pq-first-client", "localhost", "X25519MLKEM768"),
        (0, 0)
    );
}

#[tokio::test]
async fn an_outbound_connection_to_a_classical_server_is_refused_under_pq_only() {
    let (cert, key, roots) = certificate();
    let (port, _results) = server(classical_server(cert, key), "test-classical-b").await;
    let mut connector = observed(KeyExchange::PqOnly, roots, "test-pq-only-client");
    assert!(!dial(&mut connector, port).await);
    assert_eq!(
        client_counts("test-pq-only-client", "localhost", "X25519"),
        (0, 1)
    );
}

#[tokio::test]
async fn an_outbound_connection_to_a_pq_server_counts_x25519mlkem768() {
    let (cert, key, roots) = certificate();
    let config = server_builder(KeyExchange::PqOnly)
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .unwrap();
    let (port, _results) = server(config, "test-pq-server").await;
    let mut connector = observed(KeyExchange::PqOnly, roots, "test-pq-server-client");
    assert!(dial(&mut connector, port).await);
    assert_eq!(
        client_counts("test-pq-server-client", "localhost", "X25519MLKEM768"),
        (1, 0)
    );
}

/// The counting groups of a configuration built for a client that makes its connections out
/// of sight: the hybrid's own X25519 share completing (a classical server), a retry for P-256 (a
/// server with only that), and X25519MLKEM768.
#[tokio::test]
async fn counting_groups_count_each_completed_key_exchange() {
    let (cert, key, roots) = certificate();
    let config = |groups: &[&'static dyn SupportedKxGroup]| {
        rustls::ServerConfig::builder_with_provider(Arc::new(only(groups)))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert.clone(), key.clone_key())
            .unwrap()
    };
    let client = |host: &str| {
        client_builder_with(
            observed_provider(KeyExchange::PqFirst, "test-counting", host),
            KeyExchange::PqFirst,
        )
        .with_root_certificates(roots.clone())
        .with_no_client_auth()
    };
    for (groups, host, expected) in [
        (vec![kx_group::X25519], "x25519.test", "X25519"),
        (vec![kx_group::SECP256R1], "p256.test", "secp256r1"),
        (vec![kx_group::X25519MLKEM768], "pq.test", "X25519MLKEM768"),
    ] {
        let (port, _results) = server(config(&groups), "test-counting-server").await;
        connect(client(host), port).await.unwrap();
        assert_eq!(
            client_counts("test-counting", host, expected),
            (1, 0),
            "{host}"
        );
    }
}

#[test]
fn each_mode_names_its_groups_and_versions() {
    let names = |kx: KeyExchange| kx.groups().iter().map(|g| g.name()).collect::<Vec<_>>();
    assert_eq!(names(KeyExchange::PqOnly), [NamedGroup::X25519MLKEM768]);
    assert_eq!(
        names(KeyExchange::PqFirst),
        [
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1
        ]
    );
    assert_eq!(KeyExchange::PqOnly.versions(), [&rustls::version::TLS13]);
    assert_eq!(KeyExchange::PqFirst.to_string(), "pq-first");
}

/// Whether two suites are the same library's same suite (one static each).
fn same(a: rustls::SupportedCipherSuite, b: rustls::SupportedCipherSuite) -> bool {
    use rustls::SupportedCipherSuite::{Tls12, Tls13};
    match (a, b) {
        (Tls13(a), Tls13(b)) => std::ptr::eq(a, b),
        (Tls12(a), Tls12(b)) => std::ptr::eq(a, b),
        _ => false,
    }
}

#[test]
fn aes_gcm_is_rings_only_with_vaes_and_avx2_but_not_avx512() {
    let with = |vaes_avx2, avx512| AesGcmFeatures { vaes_avx2, avx512 }.faster();
    assert_eq!(with(true, false), AesGcm::Ring);
    assert_eq!(with(true, true), AesGcm::AwsLc);
    assert_eq!(with(false, false), AesGcm::AwsLc);
    assert_eq!(with(false, true), AesGcm::AwsLc);
}

#[test]
fn cipher_suites_prefer_aes_128_gcm_then_aes_256_gcm_then_chacha20() {
    use rustls::CipherSuite as S;
    for aes in [AesGcm::AwsLc, AesGcm::Ring] {
        let suites = cipher_suites_with(aes);
        assert_eq!(
            suites
                .iter()
                .map(rustls::SupportedCipherSuite::suite)
                .collect::<Vec<_>>(),
            [
                S::TLS13_AES_128_GCM_SHA256,
                S::TLS13_AES_256_GCM_SHA384,
                S::TLS13_CHACHA20_POLY1305_SHA256,
                S::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                S::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
                S::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                S::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
                S::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            ],
            "{aes:?}"
        );
        // AES-GCM is the chosen library's; ChaCha20-Poly1305 is always aws-lc-rs's.
        let want = match aes {
            AesGcm::Ring => rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256,
            AesGcm::AwsLc => rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256,
        };
        assert!(same(suites[0], want), "{aes:?}: {:?}", suites[0]);
        assert!(same(
            suites[2],
            rustls::crypto::aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256
        ));
    }
    // Every configuration starts from them.
    let suites = cipher_suites();
    for kx in [KeyExchange::PqOnly, KeyExchange::PqFirst] {
        let offered = provider(kx).cipher_suites;
        assert_eq!(offered.len(), suites.len());
        assert!(offered.iter().zip(&suites).all(|(a, b)| same(*a, *b)));
    }
}

#[test]
fn a_client_leads_with_chacha_when_its_first_known_suite_is_chacha20() {
    use rustls::CipherSuite as S;
    let grease = S::Unknown(0x0a0a);
    let chacha13 = S::TLS13_CHACHA20_POLY1305_SHA256;
    assert!(leads_with_chacha(&[
        grease,
        chacha13,
        S::TLS13_AES_128_GCM_SHA256
    ]));
    assert!(leads_with_chacha(&[
        S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
    ]));
    assert!(!leads_with_chacha(&[
        grease,
        S::TLS13_AES_256_GCM_SHA384,
        chacha13
    ]));
    assert!(!leads_with_chacha(&[S::TLS13_AES_128_GCM_SHA256]));
    assert!(!leads_with_chacha(&[grease]));
    assert!(!leads_with_chacha(&[]));
}
