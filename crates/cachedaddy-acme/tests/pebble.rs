//! The manager against Let's Encrypt's test CA, Pebble, with the RFC 2136 provider updating the
//! fake authoritative server (signed with TSIG) that Pebble validates against: a wildcard
//! certificate issued and served, renewed and swapped in while handshakes run, a refused update
//! keeping the certificate served, and two replicas sharing one store with only one ordering.
//! Also a name and its wildcard issued through `_acme-challenge`'s CNAME into a challenge zone of
//! its own, at the fakes of Cloudflare's and Route 53's APIs, whose credentials see only that
//! zone.
//!
//! Each test starts a Pebble of its own, so these run only where `CACHEDADDY_TEST_PEBBLE` names
//! the `pebble` binary (`mise run test:acme`, in CI); elsewhere they pass without doing anything.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_acme::config::{Acme, Certificate};
use cachedaddy_acme::store::State;
use cachedaddy_acme::{Manager, Setup};
use cachedaddy_api::{
    ByteSize, Coordinator, Dns01Provider, HumanDuration, InstanceName, MetadataStore, Secret,
};
use cachedaddy_core::InProcessCoordinator;
use cachedaddy_dns_rfc2136::testing::{FakeDns, Key};
use cachedaddy_dns_rfc2136::{Algorithm, Config, Rfc2136};
use cachedaddy_meta_redb::RedbMetadataStore;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const CHALLENGE: &str = "_acme-challenge.cache.example.test";

fn pebble_binary() -> Option<PathBuf> {
    std::env::var_os("CACHEDADDY_TEST_PEBBLE").map(PathBuf::from)
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// One Pebble test at a time. Pebble cannot report a port it chose itself, so the harness picks
/// ports for it and Pebble binds them a moment later. While another test ran beside it, that
/// test's own sockets (its servers, its outgoing connections) could take such a port in between,
/// and Pebble failed to start ("address already in use"). Serially, nothing else in this process
/// binds in that moment; the suite takes about a minute instead of 20 s.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Ports handed out so far in this process: none is handed out twice.
static HANDED_OUT: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());

/// `count` distinct ports, none in `handed` (the ports handed out before; the chosen ones are
/// added to it), each from `bind` (which returns a port and what keeps it bound). Every socket is
/// held until all are chosen, so the system cannot hand out one port twice among them; they are
/// released when the caller drops what is returned with them, just before Pebble binds them.
/// Labs pass [`HANDED_OUT`]; the unit test passes a list of its own, since the Labs running
/// beside it put real ports, which may be any it offers, into that one.
fn distinct_ports<H>(
    handed: &mut Vec<u16>,
    count: usize,
    mut bind: impl FnMut() -> (u16, H),
) -> (Vec<u16>, Vec<H>) {
    let (mut ports, mut held) = (Vec::new(), Vec::new());
    let mut tries = 0;
    while ports.len() < count {
        tries += 1;
        assert!(tries < 1000, "no {count} distinct free ports");
        let (port, keep) = bind();
        if ports.contains(&port) || handed.contains(&port) {
            continue;
        }
        ports.push(port);
        held.push(keep);
    }
    handed.extend(&ports);
    (ports, held)
}

/// Binds a loopback port the system chooses, keeping it bound.
fn bind_loopback() -> (u16, std::net::TcpListener) {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    (listener.local_addr().unwrap().port(), listener)
}

#[test]
fn ports_are_never_handed_out_twice() {
    // A system handing out 40001 twice in a row, then 40001 again later.
    let mut handed = Vec::new();
    let mut offered = [40_001_u16, 40_001, 40_002, 40_001, 40_003].into_iter();
    let (ports, held) = distinct_ports(&mut handed, 3, || (offered.next().unwrap(), ()));
    assert_eq!(ports, [40_001, 40_002, 40_003]);
    assert_eq!(held.len(), 3);
    // Nor across calls: those three are taken for good.
    let mut again = [40_002_u16, 40_004].into_iter();
    let (ports, _) = distinct_ports(&mut handed, 1, || (again.next().unwrap(), ()));
    assert_eq!(ports, [40_004]);
}

/// One Pebble validating against one fake DNS server, in a directory of its own.
struct Lab {
    dir: TempDir,
    pebble: Child,
    directory: String,
    management: SocketAddr,
    dns: FakeDns,
    key: Key,
    /// This test's turn (see [`ONE_AT_A_TIME`]); released last, after Pebble is killed.
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.pebble.kill();
        let _ = self.pebble.wait();
    }
}

impl Lab {
    /// Starts Pebble issuing certificates valid for `validity`, or `None` without Pebble.
    async fn start(validity: Duration) -> Option<Self> {
        let binary = pebble_binary()?;
        let turn = ONE_AT_A_TIME.lock().await;
        let _ = tracing_subscriber::fmt()
            .with_env_filter("cachedaddy_acme=debug,info")
            .with_test_writer()
            .try_init();
        let dir = tempfile::tempdir().unwrap();
        let key = Key {
            name: "cachedaddy-acme.".to_owned(),
            algorithm: Algorithm::HmacSha256,
            secret: (0..32).collect(),
        };
        // The certificate's zone, and a challenge zone a CNAME may lead into.
        let dns = FakeDns::start_zones(
            &["example.test", "challenge.example.net"],
            Some(key.clone()),
        )
        .await;
        // Pebble's own HTTPS certificate, which the manager trusts through `ca_file`.
        let tls = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .unwrap();
        std::fs::write(dir.path().join("pebble.pem"), tls.cert.pem()).unwrap();
        std::fs::write(
            dir.path().join("pebble.key"),
            tls.signing_key.serialize_pem(),
        )
        .unwrap();
        // Pebble listens on the first two; the others are where its validation would connect
        // for HTTP-01 and TLS-ALPN-01, which these tests do not use.
        let (ports, held) = distinct_ports(
            &mut HANDED_OUT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            4,
            bind_loopback,
        );
        let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, ports[0]));
        let management = SocketAddr::from((Ipv4Addr::LOCALHOST, ports[1]));
        let config = serde_json::json!({
            "pebble": {
                "listenAddress": listen.to_string(),
                "managementListenAddress": management.to_string(),
                "certificate": dir.path().join("pebble.pem"),
                "privateKey": dir.path().join("pebble.key"),
                "httpPort": ports[2],
                "tlsPort": ports[3],
                "ocspResponderURL": "",
                "externalAccountBindingRequired": false,
                // A second profile, so a test can make the manager order at once by naming it.
                "profiles": {
                    "default": {
                        "description": "the tests' profile",
                        "validityPeriod": validity.as_secs(),
                    },
                    "other": {
                        "description": "another profile",
                        "validityPeriod": validity.as_secs(),
                    }
                }
            }
        });
        std::fs::write(dir.path().join("pebble.json"), config.to_string()).unwrap();
        let log = std::fs::File::create(dir.path().join("pebble.log")).unwrap();
        drop(held);
        let pebble = Command::new(binary)
            .arg("-config")
            .arg(dir.path().join("pebble.json"))
            .arg("-dnsserver")
            .arg(dns.address.to_string())
            // No random sleep before validating; orders reuse valid authorisations as rarely as
            // Pebble allows (see the renewal test); no nonces refused at random.
            .env("PEBBLE_VA_NOSLEEP", "1")
            .env("PEBBLE_AUTHZREUSE", "0")
            .env("PEBBLE_WFE_NONCEREJECT", "0")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let lab = Self {
            directory: format!("https://{listen}/dir"),
            management,
            dir,
            pebble,
            dns,
            key,
            _turn: turn,
        };
        for _ in 0..100 {
            if TcpStream::connect(listen).await.is_ok()
                && TcpStream::connect(management).await.is_ok()
            {
                return Some(lab);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("Pebble did not start: {}", lab.log());
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("pebble.log")).unwrap_or_default()
    }

    fn acme(&self) -> Acme {
        Acme {
            directory: self.directory.clone(),
            accept_terms: true,
            contact: vec!["mailto:ops@example.test".to_owned()],
            ca_file: Some(self.dir.path().join("pebble.pem")),
            resolvers: vec![self.dns.address],
            nameservers: vec![self.dns.address],
            propagation_timeout: HumanDuration(Duration::from_secs(10)),
            follow_cname: true,
        }
    }

    fn rfc2136(&self) -> Arc<dyn Dns01Provider> {
        Arc::new(
            Rfc2136::new(&Config {
                server: self.dns.address.to_string(),
                zone: None,
                tsig_key: Some(self.key.name.clone()),
                tsig_algorithm: self.key.algorithm,
                tsig_secret: Some(Secret::new(self.key.base64())),
                unsigned: false,
                ttl: 60,
                timeout: HumanDuration(Duration::from_secs(5)),
            })
            .unwrap(),
        )
    }

    async fn metadata(&self) -> Arc<dyn MetadataStore> {
        Arc::new(
            RedbMetadataStore::open(self.dir.path().join("metadata.redb"), ByteSize(4 << 20))
                .await
                .unwrap(),
        )
    }

    async fn manager(
        &self,
        metadata: &Arc<dyn MetadataStore>,
        coordinator: &Arc<dyn Coordinator>,
    ) -> Manager {
        self.manager_with(metadata, coordinator, None).await
    }

    /// A manager keeping `main` with `profile`.
    async fn manager_with(
        &self,
        metadata: &Arc<dyn MetadataStore>,
        coordinator: &Arc<dyn Coordinator>,
        profile: Option<&str>,
    ) -> Manager {
        self.manager_of(
            metadata,
            coordinator,
            profile,
            self.acme(),
            self.rfc2136(),
            cachedaddy_acme::PICK_UP,
        )
        .await
    }

    /// A manager keeping `main` with every part given.
    async fn manager_of(
        &self,
        metadata: &Arc<dyn MetadataStore>,
        coordinator: &Arc<dyn Coordinator>,
        profile: Option<&str>,
        acme: Acme,
        provider: Arc<dyn Dns01Provider>,
        pick_up: Duration,
    ) -> Manager {
        let dns = InstanceName::new("dns").unwrap();
        Manager::start(
            Setup {
                acme,
                certificates: vec![Certificate {
                    name: InstanceName::new("main").unwrap(),
                    names: vec![
                        "cache.example.test".to_owned(),
                        "*.cache.example.test".to_owned(),
                    ],
                    dns: dns.clone(),
                    profile: profile.map(str::to_owned),
                }],
                providers: BTreeMap::from([(dns, provider)]),
                metadata: Arc::clone(metadata),
                coordinator: Arc::clone(coordinator),
                pick_up,
            },
            &opentelemetry::global::meter("pebble-tests"),
        )
        .await
        .unwrap()
    }

    /// Pebble's root, which signs what it issues (a new one every start).
    async fn root(&self) -> CertificateDer<'static> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(
            CertificateDer::pem_file_iter(self.dir.path().join("pebble.pem"))
                .unwrap()
                .map(Result::unwrap),
        );
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = TcpStream::connect(self.management).await.unwrap();
        let mut tls = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        tls.write_all(b"GET /roots/0 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = tls.read_to_end(&mut response).await;
        let response = String::from_utf8(response).unwrap();
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        CertificateDer::from_pem_slice(body.as_bytes()).unwrap()
    }
}

/// Waits up to `limit` for `done`, checking every 100 ms.
async fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    done()
}

/// A TLS listener on loopback answering with the certificate `manager` keeps as `main`, as a
/// cachedaddy listener does; each connection is closed after its handshake.
async fn serve(manager: &Manager) -> SocketAddr {
    let resolver = manager.certificates().remove("main").unwrap();
    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                continue;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let _ = tls.shutdown().await;
                }
            });
        }
    });
    address
}

/// Connects to `address` as `name`, verifying the chain up to `root`; the leaf's serial.
async fn handshake(
    address: SocketAddr,
    root: &CertificateDer<'static>,
    name: &str,
) -> Result<String, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|error| error.to_string())?;
    let tls = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(name.to_owned()).unwrap(), tcp)
        .await
        .map_err(|error| error.to_string())?;
    let leaf = tls.get_ref().1.peer_certificates().unwrap()[0].clone();
    let (_, parsed) = x509_parser::parse_x509_certificate(&leaf).unwrap();
    // Hex without separators, as the manager logs and stores it (x509-parser's
    // `raw_serial_as_string` puts colons between the bytes).
    Ok(parsed
        .tbs_certificate
        .raw_serial()
        .iter()
        .fold(String::new(), |mut hex, b| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
            hex
        }))
}

async fn stored_serial(metadata: &Arc<dyn MetadataStore>) -> Option<String> {
    let stored = State::new(Arc::clone(metadata))
        .certificate("main")
        .await
        .unwrap()?;
    Some(cachedaddy_acme::cert::parse(&stored).unwrap().serial)
}

fn coordinator() -> Arc<dyn Coordinator> {
    Arc::new(InProcessCoordinator::new())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wildcard_certificate_is_issued_stored_and_served() {
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    let manager = lab.manager(&metadata, &coordinator()).await;
    assert!(
        wait_for(Duration::from_secs(60), || manager.all_issued()).await,
        "no certificate in 60 s; Pebble's log:\n{}",
        lab.log()
    );
    let address = serve(&manager).await;
    let root = lab.root().await;
    // The name and the wildcard's names verify against Pebble's root.
    let serial = handshake(address, &root, "cache.example.test")
        .await
        .unwrap();
    assert_eq!(
        handshake(address, &root, "pkg.cache.example.test").await,
        Ok(serial.clone())
    );
    assert!(
        handshake(address, &root, "other.example.test")
            .await
            .is_err()
    );
    // Stored, so a restart serves it without ordering.
    assert_eq!(stored_serial(&metadata).await, Some(serial.clone()));
    // Both challenges shared one name, each its own record: two adds, two deletes, none left.
    assert_eq!(lab.dns.lock().updates, 4);
    assert_eq!(lab.dns.lock().bad_signatures, 0);
    assert_eq!(lab.dns.txt(CHALLENGE), Vec::<String>::new());
    manager.shutdown().await;
    drop(manager);

    let restarted = lab.manager(&metadata, &coordinator()).await;
    assert!(
        restarted.all_issued(),
        "the stored certificate is served at start"
    );
    let address = serve(&restarted).await;
    assert_eq!(
        handshake(address, &root, "cache.example.test").await,
        Ok(serial)
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        lab.dns.lock().updates,
        4,
        "nothing ordered after the restart"
    );
    restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_is_swapped_in_without_a_failed_handshake() {
    let Some(lab) = Lab::start(Duration::from_secs(40)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    let manager = lab.manager(&metadata, &coordinator()).await;
    assert!(
        wait_for(Duration::from_secs(60), || manager.all_issued()).await,
        "no certificate in 60 s; Pebble's log:\n{}",
        lab.log()
    );
    let address = serve(&manager).await;
    let root = lab.root().await;
    let first = handshake(address, &root, "cache.example.test")
        .await
        .unwrap();
    // Handshakes back to back until another certificate answers: none may fail on the way.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut handshakes = 0;
    let renewed = loop {
        let serial = handshake(address, &root, "cache.example.test").await;
        handshakes += 1;
        let serial =
            serial.unwrap_or_else(|error| panic!("handshake {handshakes} failed: {error}"));
        if serial != first {
            break serial;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "not renewed in 60 s; Pebble's log:\n{}",
            lab.log()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(stored_serial(&metadata).await, Some(renewed));
    // Shut down first, so an order started since (the next renewal) has deleted its records too.
    manager.shutdown().await;
    // Every record created was deleted: none is left, and every update that added one was
    // matched by one that deleted it. How many there were is not fixed: even with
    // PEBBLE_AUTHZREUSE=0, Pebble reuses an identifier's valid authorisation once in 100 (it
    // makes a new one only when `rand.Intn(100) > 0`), and a renewal answers one challenge, one
    // record, fewer for each identifier reused.
    assert_eq!(
        lab.dns.txt(CHALLENGE),
        Vec::<String>::new(),
        "a challenge record was left behind"
    );
    let updates = lab.dns.lock().updates;
    assert!(
        updates >= 4 && updates.is_multiple_of(2),
        "every record added is deleted, so the updates come in pairs: {updates}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_update_keeps_the_certificate_served() {
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    let manager = lab.manager(&metadata, &coordinator()).await;
    assert!(
        wait_for(Duration::from_secs(60), || manager.all_issued()).await,
        "no certificate in 60 s; Pebble's log:\n{}",
        lab.log()
    );
    let first = stored_serial(&metadata).await.unwrap();
    manager.shutdown().await;
    drop(manager);
    // The DNS server refuses updates; a restart naming the same Pebble by another URL orders at
    // once (the directory changed, so not at a time the CA's renewal window or the lifetime sets)
    // and serves the stored certificate meanwhile. Accounts are stored by directory URL, so the
    // order is a new account's: none of its authorisations is valid yet, and it needs the DNS
    // whatever Pebble reuses (it reuses the first account's at random, even at
    // PEBBLE_AUTHZREUSE=0).
    lab.dns.lock().refuse = true;
    let acme = Acme {
        directory: lab.directory.replacen("127.0.0.1", "localhost", 1),
        ..lab.acme()
    };
    assert_ne!(acme.directory, lab.directory);
    let manager = lab
        .manager_of(
            &metadata,
            &coordinator(),
            None,
            acme,
            lab.rfc2136(),
            cachedaddy_acme::PICK_UP,
        )
        .await;
    let address = serve(&manager).await;
    let root = lab.root().await;
    let state = State::new(Arc::clone(&metadata));
    let mut failures = state.failures("main").await.unwrap();
    for _ in 0..300 {
        if failures.count > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        failures = state.failures("main").await.unwrap();
    }
    assert_eq!(failures.count, 1, "the refused order is recorded");
    assert!(failures.error.contains("REFUSED"), "{}", failures.error);
    assert_eq!(
        lab.dns.lock().updates,
        4,
        "only the first order's updates were applied"
    );
    // The certificate served and stored is still the first.
    assert_eq!(
        handshake(address, &root, "cache.example.test").await,
        Ok(first.clone())
    );
    assert_eq!(stored_serial(&metadata).await, Some(first));
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_replicas_sharing_the_store_only_one_orders() {
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    let coordinator = coordinator();
    let (one, two) = tokio::join!(
        lab.manager(&metadata, &coordinator),
        lab.manager(&metadata, &coordinator)
    );
    // The replica without the lease picks the certificate up from the store within 15 s.
    assert!(
        wait_for(Duration::from_secs(60), || one.all_issued()
            && two.all_issued())
        .await,
        "not served by both in 60 s; Pebble's log:\n{}",
        lab.log()
    );
    let root = lab.root().await;
    let a = handshake(serve(&one).await, &root, "cache.example.test")
        .await
        .unwrap();
    let b = handshake(serve(&two).await, &root, "cache.example.test")
        .await
        .unwrap();
    assert_eq!(a, b, "both replicas serve the one certificate");
    assert_eq!(lab.dns.lock().updates, 4, "one order");
    one.shutdown().await;
    two.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_picks_up_another_s_certificate_within_its_interval() {
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    let coordinator = coordinator();
    let first = lab.manager(&metadata, &coordinator).await;
    assert!(wait_for(Duration::from_secs(60), || first.all_issued()).await);
    let old = stored_serial(&metadata).await.unwrap();
    // A replica that re-reads the store every second, with its own renewal months away.
    let second = lab
        .manager_of(
            &metadata,
            &coordinator,
            None,
            lab.acme(),
            lab.rfc2136(),
            Duration::from_secs(1),
        )
        .await;
    let address = serve(&second).await;
    let root = lab.root().await;
    assert_eq!(
        handshake(address, &root, "cache.example.test").await,
        Ok(old.clone())
    );
    // Another replica stores a new certificate (a changed profile makes it order at once).
    let third = lab
        .manager_with(&metadata, &coordinator, Some("other"))
        .await;
    let mut new = old.clone();
    for _ in 0..300 {
        new = stored_serial(&metadata).await.unwrap();
        if new != old {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_ne!(new, old, "the third replica stored a certificate");
    third.shutdown().await;
    // The second serves it within a few of its one-second looks, not at its renewal time.
    let mut served = old.clone();
    for _ in 0..50 {
        served = handshake(address, &root, "cache.example.test")
            .await
            .unwrap();
        if served != old {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_ne!(
        served, old,
        "the second replica still serves the old certificate"
    );
    first.shutdown().await;
    second.shutdown().await;
}

/// The RFC 2136 provider, declaring that it reports propagation itself.
#[derive(Debug)]
struct Reporting(Arc<dyn Dns01Provider>);

impl Dns01Provider for Reporting {
    fn needs(&self) -> cachedaddy_api::Dns01Needs {
        cachedaddy_api::Dns01Needs::new().reports_propagation()
    }
    fn create(
        &self,
        record: cachedaddy_api::TxtRecord,
    ) -> cachedaddy_api::BoxFuture<'_, cachedaddy_api::Result<cachedaddy_api::RecordId>> {
        self.0.create(record)
    }
    fn delete(
        &self,
        record: cachedaddy_api::TxtRecord,
        id: cachedaddy_api::RecordId,
    ) -> cachedaddy_api::BoxFuture<'_, cachedaddy_api::Result<()>> {
        self.0.delete(record, id)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_reports_propagation_is_not_second_guessed() {
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let metadata = lab.metadata().await;
    // Nameservers that never answer: an order that waited for them would time out.
    let silent = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut acme = lab.acme();
    acme.nameservers = vec![silent.local_addr().unwrap()];
    acme.propagation_timeout = HumanDuration(Duration::from_secs(3));
    let manager = lab
        .manager_of(
            &metadata,
            &coordinator(),
            None,
            acme,
            Arc::new(Reporting(lab.rfc2136())),
            cachedaddy_acme::PICK_UP,
        )
        .await;
    assert!(
        wait_for(Duration::from_secs(30), || manager.all_issued()).await,
        "not issued; failures: {:?}",
        State::new(Arc::clone(&metadata))
            .failures("main")
            .await
            .unwrap()
    );
    manager.shutdown().await;
}

/// Where `_acme-challenge.cache.example.test`'s CNAME leads.
const TARGET: &str = "cache.challenge.example.net.";

/// A hook putting a provider's changes into the lab's DNS server, where Pebble looks.
fn serve_in(dns: &FakeDns) -> impl Fn(&str, Vec<String>) + Send + Sync + 'static {
    let state = Arc::clone(&dns.state);
    move |name, values| {
        let mut name = name.to_ascii_lowercase();
        if !name.ends_with('.') {
            name.push('.');
        }
        let mut zone = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if values.is_empty() {
            zone.txt.remove(&name);
        } else {
            zone.txt.insert(name, values);
        }
    }
}

/// Issues `cache.example.test` and `*.cache.example.test` with `provider`, whose service holds
/// only the challenge zone and serves its changes in the lab's DNS, through the CNAME; checks
/// both names are served, and that nothing is left at the target.
async fn issue_through_the_cname(lab: &Lab, provider: Arc<dyn Dns01Provider>) {
    lab.dns
        .lock()
        .cnames
        .insert(format!("{CHALLENGE}."), TARGET.to_owned());
    let metadata = lab.metadata().await;
    let manager = lab
        .manager_of(
            &metadata,
            &coordinator(),
            None,
            lab.acme(),
            provider,
            cachedaddy_acme::PICK_UP,
        )
        .await;
    assert!(
        wait_for(Duration::from_secs(60), || manager.all_issued()).await,
        "no certificate in 60 s; failures: {:?}; Pebble's log:\n{}",
        State::new(Arc::clone(&metadata))
            .failures("main")
            .await
            .unwrap(),
        lab.log()
    );
    let address = serve(&manager).await;
    let root = lab.root().await;
    let serial = handshake(address, &root, "cache.example.test")
        .await
        .unwrap();
    assert_eq!(
        handshake(address, &root, "pkg.cache.example.test").await,
        Ok(serial)
    );
    manager.shutdown().await;
    // Nothing went to the certificate's own zone, and nothing is left at the target.
    assert_eq!(lab.dns.txt(CHALLENGE), Vec::<String>::new());
    assert_eq!(lab.dns.txt(TARGET), Vec::<String>::new());
    assert_eq!(lab.dns.lock().updates, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_and_its_wildcard_are_issued_through_a_cname_at_cloudflare() {
    use cachedaddy_dns_cloudflare::fake::{FakeCloudflare, TOKEN};
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    // The token sees the challenge zone only.
    let cloudflare = FakeCloudflare::start("challenge.example.net");
    cloudflare.on_change(serve_in(&lab.dns));
    let provider = cachedaddy_dns_cloudflare::Cloudflare::new(cachedaddy_dns_cloudflare::Config {
        api_token: Secret::new(TOKEN.to_owned()),
        zone_id: None,
        ttl: 60,
        timeout: HumanDuration(Duration::from_secs(5)),
        endpoint: cloudflare.endpoint.clone(),
    })
    .unwrap();
    issue_through_the_cname(&lab, Arc::new(provider)).await;
    let calls = cloudflare.calls();
    // Two records added at the target and both deleted; no zone but the challenge zone asked for.
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("POST ")).count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("DELETE ")).count(),
        2,
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .filter(|c| c.starts_with("GET /client/v4/zones?"))
            .all(|c| c == "GET /client/v4/zones?name=challenge.example.net"),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_and_its_wildcard_are_issued_through_a_cname_at_route_53() {
    use cachedaddy_dns_route53::fake::{ACCESS_KEY, FakeRoute53, SECRET};
    let Some(lab) = Lab::start(Duration::from_hours(24 * 90)).await else {
        return;
    };
    let route53 = FakeRoute53::start("challenge.example.net.");
    route53.on_change(serve_in(&lab.dns));
    let provider = cachedaddy_dns_route53::Route53::new(
        toml::from_str(&format!("endpoint = \"{}\"", route53.endpoint)).unwrap(),
        cachedaddy_dns_route53::sigv4::Credentials {
            access_key_id: ACCESS_KEY.to_owned(),
            secret_access_key: SECRET.to_owned(),
            session_token: None,
        },
    )
    .unwrap();
    issue_through_the_cname(&lab, Arc::new(provider)).await;
    let calls = route53.calls();
    assert!(
        calls
            .iter()
            .filter(|c| c.contains("hostedzonesbyname"))
            .all(|c| c.contains("dnsname=challenge.example.net.&")),
        "{calls:?}"
    );
}
