//! The store's own connections to the bucket's host, seen from an S3 endpoint in the test's
//! process that keeps connections alive, as S3 does (on a thread and runtime of its own, so the
//! test's runtime holds only the store's tasks): requests reuse a connection, a body in flight
//! runs on its request's task with no connection task beside it, and TLS trusts `ca_file`. What
//! the pool does with connections the endpoint closes is in its unit tests (`src/conn/tests.rs`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cachedaddy_api::{BlobStore as _, ByteRange, ByteStream, Secret};
use cachedaddy_blob_s3::{Config, S3BlobStore};
use cachedaddy_conformance::support::sha256;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;

/// The body every `GetObject` answers with.
const BODY_SIZE: usize = 256 * 1024;

/// An S3 endpoint answering every `GetObject` with [`BODY_SIZE`] bytes on connections it keeps,
/// counting the connections it accepted.
struct Endpoint {
    address: String,
    accepted: Arc<AtomicUsize>,
}

impl Endpoint {
    fn start(tls: Option<tokio_rustls::TlsAcceptor>) -> Self {
        let accepted = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let counted = Arc::clone(&accepted);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap().to_string()).unwrap();
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    counted.fetch_add(1, Ordering::SeqCst);
                    match &tls {
                        Some(acceptor) => {
                            let acceptor = acceptor.clone();
                            tokio::spawn(async move {
                                if let Ok(stream) = acceptor.accept(stream).await {
                                    serve(stream).await;
                                }
                            });
                        }
                        None => {
                            tokio::spawn(serve(stream));
                        }
                    }
                }
            });
        });
        Self {
            address: rx.recv().unwrap(),
            accepted,
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn store(&self, scheme: &str, ca_file: Option<std::path::PathBuf>) -> S3BlobStore {
        let mut config = Config::new("cache");
        config.endpoint = Some(format!("{scheme}://{}", self.address));
        config.region = Some("us-east-1".to_owned());
        config.access_key_id = Some(Secret::new("AKIDEXAMPLE"));
        config.secret_access_key = Some(Secret::new("secret"));
        config.ca_file = ca_file;
        S3BlobStore::open(&config).unwrap()
    }
}

async fn serve(mut stream: impl AsyncRead + AsyncWrite + Unpin) {
    let body = vec![b'x'; BODY_SIZE];
    loop {
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {BODY_SIZE}\r\nETag: \"e\"\r\nLast-Modified: Thu, 03 Dec 2026 10:00:00 GMT\r\n\r\n"
        );
        if stream.write_all(answer.as_bytes()).await.is_err()
            || stream.write_all(&body).await.is_err()
        {
            return;
        }
    }
}

async fn read_all(body: ByteStream) -> usize {
    cachedaddy_conformance::support::read_all(body)
        .await
        .unwrap()
        .len()
}

async fn get(store: &S3BlobStore) -> ByteStream {
    store
        .get(sha256(b"an object"), ByteRange::FULL)
        .await
        .unwrap()
}

/// Requests one after another go over one connection, and three bodies in flight at once run
/// on their requests' tasks: no task of a connection beside them, only the pool's one task that
/// closes idle connections.
#[tokio::test]
async fn requests_reuse_a_connection_driven_by_their_own_task() {
    let endpoint = Endpoint::start(None);
    let store = endpoint.store("http", None);
    let metrics = tokio::runtime::Handle::current().metrics();
    let before = metrics.num_alive_tasks();
    for _ in 0..20 {
        assert_eq!(read_all(get(&store).await).await, BODY_SIZE);
    }
    assert_eq!(endpoint.accepted(), 1, "one connection for 20 requests");

    let bodies = [get(&store).await, get(&store).await, get(&store).await];
    assert_eq!(
        endpoint.accepted(),
        3,
        "three connections for three at once"
    );
    assert_eq!(
        metrics.num_alive_tasks(),
        before + 1,
        "a task per connection runs beside the requests"
    );
    for body in bodies {
        assert_eq!(read_all(body).await, BODY_SIZE);
    }
}

/// Over TLS, the endpoint's certificate is trusted through `ca_file`, and the connection is
/// reused like a plain one.
#[tokio::test]
async fn tls_trusts_the_ca_file() {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
    let endpoint = Endpoint::start(Some(tokio_rustls::TlsAcceptor::from(Arc::new(server))));
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, ca.pem()).unwrap();
    let store = endpoint.store("https", Some(ca_file));
    for _ in 0..5 {
        assert_eq!(read_all(get(&store).await).await, BODY_SIZE);
    }
    assert_eq!(endpoint.accepted(), 1);
}
