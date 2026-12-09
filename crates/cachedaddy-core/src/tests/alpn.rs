//! The HTTP versions a TLS listener offers by ALPN: its `tls.http_version` (`http1` by
//! default), a cache's `http_version` for a client whose SNI names one of its hosts, and both
//! after a reload.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::{PlanStub, admin, local, route, start_with};
use crate::RouteTable;
use crate::settings::{HttpVersion, Listener, Tls};

const H2: &[u8] = b"h2";
const H1: &[u8] = b"http/1.1";

/// A certificate for `localhost` and two names below it, in a directory that lives as long as
/// it does; and the roots that trust it.
struct Certificate {
    dir: tempfile::TempDir,
    roots: rustls::RootCertStore,
}

impl Certificate {
    fn new() -> Self {
        let names = ["localhost", "one.localhost", "two.localhost"];
        let certified =
            rcgen::generate_simple_self_signed(names.map(str::to_owned).to_vec()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cert.pem"), certified.cert.pem()).unwrap();
        std::fs::write(
            dir.path().join("key.pem"),
            certified.signing_key.serialize_pem(),
        )
        .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        Self { dir, roots }
    }

    /// A TLS listener on a free local port with this certificate, offering `http`.
    fn listener(&self, http: HttpVersion) -> Listener {
        let mut listener = self.default_listener();
        listener.tls.as_mut().unwrap().http_version = http;
        listener
    }

    /// A TLS listener on a free local port with this certificate, its `tls` otherwise as a
    /// configuration that names only the files has it.
    fn default_listener(&self) -> Listener {
        let mut listener = Listener::new(local());
        listener.tls = Some(Tls::files(
            self.dir.path().join("cert.pem"),
            self.dir.path().join("key.pem"),
        ));
        listener
    }

    /// The protocol ALPN agrees for a client offering `h2` and `http/1.1` that names `sni` (or
    /// no name at all), with the server at `address`.
    async fn agreed(&self, address: SocketAddr, sni: Option<&str>) -> Option<Vec<u8>> {
        let stream = self.connect(address, sni).await;
        stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec)
    }

    async fn connect(
        &self,
        address: SocketAddr,
        sni: Option<&str>,
    ) -> tokio_rustls::client::TlsStream<TcpStream> {
        self.try_connect(address, sni, &[H2, H1]).await.unwrap()
    }

    /// A handshake offering `alpn` by ALPN.
    async fn try_connect(
        &self,
        address: SocketAddr,
        sni: Option<&str>,
        alpn: &[&[u8]],
    ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(self.roots.clone())
        .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        config.enable_sni = sni.is_some();
        let name =
            rustls::pki_types::ServerName::try_from(sni.unwrap_or("localhost").to_owned()).unwrap();
        let tcp = TcpStream::connect(address).await.unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
    }
}

fn with_version(mut cache: crate::Route, http: HttpVersion) -> crate::Route {
    cache.http_version = Some(http);
    cache
}

#[tokio::test]
async fn a_listener_on_http1_answers_an_h2_client_over_http1() {
    let certificate = Certificate::new();
    let server = start_with(
        certificate.listener(HttpVersion::Http1),
        vec![route("local", &["localhost"], "/")],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    let stream = certificate.connect(address, Some("localhost")).await;
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(H1));
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("/x")
        .header("host", "localhost")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.version(), http::Version::HTTP_11);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("cache: local\n"));
}

#[tokio::test]
async fn by_default_a_client_offering_both_gets_http1_unless_its_cache_asks_for_http2() {
    let certificate = Certificate::new();
    let server = start_with(
        certificate.default_listener(),
        vec![
            route("one", &["one.localhost"], "/"),
            with_version(route("two", &["two.localhost"], "/"), HttpVersion::Http2),
        ],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    // Offering h2 and http/1.1: HTTP/1.1, by name, without one, and on another host.
    for sni in [Some("one.localhost"), None, Some("localhost")] {
        assert_eq!(
            certificate.agreed(address, sni).await.as_deref(),
            Some(H1),
            "{sni:?}"
        );
    }
    // A client offering h2 alone still gets HTTP/2, and is served over it.
    let h2_only = certificate
        .try_connect(address, Some("one.localhost"), &[H2])
        .await
        .expect("an h2-only client is refused under http1");
    assert_eq!(h2_only.get_ref().1.alpn_protocol(), Some(H2));
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        TokioIo::new(h2_only),
    )
    .await
    .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get(format!("https://one.localhost:{}/x", address.port()))
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.version(), http::Version::HTTP_2);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("cache: one\n"));
    // The cache that asks for HTTP/2 gets it on its host, for both clients.
    assert_eq!(
        certificate
            .agreed(address, Some("two.localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
    let h2_only = certificate
        .try_connect(address, Some("two.localhost"), &[H2])
        .await
        .unwrap();
    assert_eq!(h2_only.get_ref().1.alpn_protocol(), Some(H2));
}

#[tokio::test]
async fn a_cache_http_version_applies_to_its_hosts_alone() {
    let certificate = Certificate::new();
    // HTTP/2 by default; the cache on one.localhost asks for HTTP/1.1.
    let server = start_with(
        certificate.listener(HttpVersion::Http2),
        vec![
            with_version(route("one", &["one.localhost"], "/"), HttpVersion::Http1),
            route("two", &["two.localhost"], "/"),
        ],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    assert_eq!(
        certificate
            .agreed(address, Some("one.localhost"))
            .await
            .as_deref(),
        Some(H1)
    );
    assert_eq!(
        certificate
            .agreed(address, Some("two.localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
    // A name no cache has, and no name at all: the listener's.
    assert_eq!(
        certificate
            .agreed(address, Some("localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
    assert_eq!(certificate.agreed(address, None).await.as_deref(), Some(H2));

    // The other way round: HTTP/1.1 by default, HTTP/2 for one cache's host.
    let server = start_with(
        certificate.listener(HttpVersion::Http1),
        vec![
            with_version(route("one", &["one.localhost"], "/"), HttpVersion::Http2),
            route("two", &["two.localhost"], "/"),
        ],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    assert_eq!(
        certificate
            .agreed(address, Some("one.localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
    assert_eq!(
        certificate
            .agreed(address, Some("two.localhost"))
            .await
            .as_deref(),
        Some(H1)
    );
    assert_eq!(certificate.agreed(address, None).await.as_deref(), Some(H1));
}

#[tokio::test]
async fn a_cache_on_another_listener_does_not_change_this_one() {
    let certificate = Certificate::new();
    let mut one = with_version(route("one", &["one.localhost"], "/"), HttpVersion::Http1);
    // Kept to a listener that is not this one.
    one.listeners = Some(vec![SocketAddr::from(([127, 0, 0, 1], 1))]);
    let server = start_with(
        certificate.listener(HttpVersion::Http2),
        vec![one],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    assert_eq!(
        certificate
            .agreed(address, Some("one.localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
}

#[tokio::test]
async fn a_reload_applies_the_http_versions_to_new_connections() {
    let certificate = Certificate::new();
    let server = start_with(
        certificate.listener(HttpVersion::Http2),
        vec![route("one", &["one.localhost"], "/")],
        Arc::new(PlanStub),
    )
    .await;
    let address = server.addresses().await[0];
    let early = certificate.connect(address, Some("one.localhost")).await;
    assert_eq!(early.get_ref().1.alpn_protocol(), Some(H2));

    // The cache asks for HTTP/1.1.
    let routes = RouteTable::new(vec![with_version(
        route("one", &["one.localhost"], "/"),
        HttpVersion::Http1,
    )])
    .unwrap();
    server
        .reload(
            vec![certificate.listener(HttpVersion::Http2)],
            &admin(),
            Vec::new(),
            routes,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(
        certificate
            .agreed(address, Some("one.localhost"))
            .await
            .as_deref(),
        Some(H1)
    );
    assert_eq!(
        certificate
            .agreed(address, Some("two.localhost"))
            .await
            .as_deref(),
        Some(H2)
    );
    // The connection opened before keeps what it agreed.
    assert_eq!(early.get_ref().1.alpn_protocol(), Some(H2));

    // Then the listener itself, with no cache asking for anything.
    server
        .reload(
            vec![certificate.listener(HttpVersion::Http1)],
            &admin(),
            Vec::new(),
            RouteTable::new(vec![route("one", &["one.localhost"], "/")]).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(
        certificate
            .agreed(address, Some("one.localhost"))
            .await
            .as_deref(),
        Some(H1)
    );
    assert_eq!(certificate.agreed(address, None).await.as_deref(), Some(H1));
}
