//! TLS on a listener: HTTP/1.1 and HTTP/2 chosen by ALPN, from a certificate on disk.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;

use super::{PlanStub, local, route, start_with};
use crate::settings::{HttpVersion, Listener, Tls};

/// A temporary directory, removed (by exact paths) when dropped.
struct Scratch(PathBuf, Vec<PathBuf>);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cachedaddy-core-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir, Vec::new())
    }

    fn write(&mut self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        self.1.push(path.clone());
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for file in &self.1 {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[tokio::test]
async fn tls_serves_both_protocols_by_alpn() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mut scratch = Scratch::new();
    let mut listener = Listener::new(local());
    let mut tls = Tls::files(
        scratch.write("cert.pem", &certified.cert.pem()),
        scratch.write("key.pem", &certified.signing_key.serialize_pem()),
    );
    // h2 first (the default prefers http/1.1, which a client offering both would get).
    tls.http_version = HttpVersion::Http2;
    listener.tls = Some(tls);
    let server = start_with(
        listener,
        vec![route("local", &["localhost"], "/")],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    for alpn in [&b"h2"[..], b"http/1.1"] {
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
        config.alpn_protocols = vec![alpn.to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let tcp = TcpStream::connect(address).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tls = TokioIo::new(connector.connect(name, tcp).await.unwrap());
        let uri = format!("https://localhost:{}/x", address.port());
        let response = if alpn == b"h2" {
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), tls)
                    .await
                    .unwrap();
            tokio::spawn(connection);
            let request = http::Request::get(&uri)
                .body(Empty::<Bytes>::new())
                .unwrap();
            sender.send_request(request).await.unwrap()
        } else {
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(tls).await.unwrap();
            tokio::spawn(connection);
            let request = http::Request::get("/x")
                .header("host", format!("localhost:{}", address.port()))
                .body(Empty::<Bytes>::new())
                .unwrap();
            sender.send_request(request).await.unwrap()
        };
        let version = response.version();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("cache: local\n"), "{body}");
        assert!(
            body.contains(&format!("base_url: https://localhost:{}\n", address.port())),
            "{body}"
        );
        let expected = if alpn == b"h2" {
            http::Version::HTTP_2
        } else {
            http::Version::HTTP_11
        };
        assert_eq!(version, expected);
    }
}
