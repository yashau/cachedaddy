//! Kernel TLS on a listener (the docs, *Kernel TLS*): what clients receive, and what is counted,
//! where the kernel takes connections and where it does not.
//!
//! The kernel needs Linux's `tls` module, which CI runners may not have loaded: a test that needs
//! it says so on standard error and returns where it is missing; the tests that hold either way
//! check the fallback there.

use std::io::{Read as _, Write as _};
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;

use super::*;
use crate::body::{Body, RequestBody};
use cachedaddy_tls::kernel::{Close, Counts, Fallback, support};

/// The sizes `/file/<n>` answers with: empty, under and over `h1`'s small body, over a record,
/// and large, odd to end mid-page.
const SIZES: [u64; 5] = [0, 10 << 10, 100 << 10, (1 << 20) + 7, (4 << 20) + 4093];

/// Answers `/file/<n>` with the `n`th of [`SIZES`] (bytes `i % 251`) from a file, `/stream/<n>`
/// with the same bytes streamed in 64 KiB chunks, `/full/<n>` with them held whole, and anything
/// else with `ok`; `/close` with `connection: close`.
struct Files {
    files: Vec<(Arc<std::fs::File>, u64)>,
    _dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files = SIZES
            .iter()
            .enumerate()
            .map(|(i, &len)| {
                let path = dir.path().join(i.to_string());
                std::fs::write(&path, content(len)).unwrap();
                (Arc::new(std::fs::File::open(&path).unwrap()), len)
            })
            .collect();
        Self { files, _dir: dir }
    }
}

fn content(len: u64) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

impl Service for Files {
    fn call(&self, _: &Conn, request: http::Request<RequestBody>) -> BoxFuture<'static, Response> {
        let path = request.uri().path().to_owned();
        let file = path
            .strip_prefix("/file/")
            .and_then(|i| self.files.get(i.parse::<usize>().ok()?))
            .map(|(file, len)| (Arc::clone(file), *len));
        let streamed = path
            .strip_prefix("/stream/")
            .and_then(|i| SIZES.get(i.parse::<usize>().ok()?).copied());
        let full = path
            .strip_prefix("/full/")
            .and_then(|i| SIZES.get(i.parse::<usize>().ok()?).copied());
        Box::pin(async move {
            if let Some(len) = full {
                http::Response::new(Body::full(content(len)))
            } else if let Some(len) = streamed {
                let chunks: std::collections::VecDeque<_> = content(len)
                    .chunks(64 << 10)
                    .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
                    .collect();
                let mut response = http::Response::new(Body::stream(
                    cachedaddy_api::ByteStream::new(Chunks(chunks, 0)),
                ));
                response
                    .headers_mut()
                    .insert(http::header::CONTENT_LENGTH, len.into());
                response
            } else if let Some((file, len)) = file {
                let mut response = http::Response::new(Body::file(file, 0, len, Box::new(())));
                response
                    .headers_mut()
                    .insert(http::header::CONTENT_LENGTH, len.into());
                response
            } else {
                let mut response = http::Response::new(Body::full("ok"));
                if path == "/close" {
                    response
                        .headers_mut()
                        .insert(http::header::CONNECTION, "close".parse().unwrap());
                }
                response
            }
        })
    }
}

/// A streamed body's chunks, in order, each after a wait (as an upstream's arrive), so that the
/// connection is read meanwhile.
struct Chunks(std::collections::VecDeque<io::Result<bytes::Bytes>>, u8);

impl cachedaddy_api::Stream for Chunks {
    type Item = io::Result<bytes::Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        // Not ready the first two times it is asked: once when the frame is first looked for,
        // once while the connection is read beside the wait.
        self.1 += 1;
        if self.1 <= 2 {
            cx.waker().wake_by_ref();
            return std::task::Poll::Pending;
        }
        self.1 = 0;
        std::task::Poll::Ready(self.0.pop_front())
    }
}

/// A certificate for `localhost` in `dir`, and the roots that trust it.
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

/// A TLS listener named `name` serving [`Files`], kernel TLS on or off, key exchange `kx`,
/// offering `h2` and `http/1.1`.
fn start(name: &str, kernel: bool, kx: KeyExchange) -> (Running, rustls::RootCertStore) {
    start_on(name, kernel, kx, Workers::start_n(2).unwrap())
}

/// [`start`], its connections the kernel encrypts served on `workers`.
fn start_on(
    name: &str,
    kernel: bool,
    kx: KeyExchange,
    workers: Arc<Workers>,
) -> (Running, rustls::RootCertStore) {
    start_tuned(name, workers, |tls| {
        tls.kernel = kernel;
        tls.key_exchange = kx;
        // h2 offered too, so a client offering it alone gets HTTP/2, which stays in user space.
        tls.http_version = settings::HttpVersion::Http2;
    })
}

/// A TLS listener named `name` serving [`Files`] on `workers`, its `tls` as `tune` leaves it.
fn start_tuned(
    name: &str,
    workers: Arc<Workers>,
    tune: impl FnOnce(&mut settings::Tls),
) -> (Running, rustls::RootCertStore) {
    let dir = tempfile::tempdir().unwrap();
    let roots = certificate(&dir);
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let address = socket.local_addr().unwrap();
    let mut listener = settings::Listener::new(address);
    listener.name = Some(cachedaddy_api::InstanceName::new(name).unwrap());
    let mut tls = settings::Tls::files(dir.path().join("cert.pem"), dir.path().join("key.pem"));
    tune(&mut tls);
    listener.tls = Some(tls);
    let settings = Settings::client(
        &listener,
        &Certificates::new(),
        &crate::route::RouteTable::default(),
    )
    .unwrap();
    let running = Running::start(
        TcpListener::from_std(socket).unwrap(),
        address,
        16,
        settings,
        Arc::new(Files::new()),
        Some(workers),
    )
    .unwrap();
    (running, roots)
}

/// A client config offering `suites` (all of them if empty) and `alpn`.
fn client(
    roots: rustls::RootCertStore,
    suites: &[rustls::CipherSuite],
    alpn: &[&[u8]],
) -> Arc<rustls::ClientConfig> {
    let mut provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    if !suites.is_empty() {
        provider
            .cipher_suites
            .retain(|suite| suites.contains(&suite.suite()));
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(config)
}

type Client = tokio_rustls::client::TlsStream<TcpStream>;

async fn connect(server: &Running, config: Arc<rustls::ClientConfig>) -> Client {
    let tcp = TcpStream::connect(server.local).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    tokio_rustls::TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .unwrap()
}

/// Sends a GET for `path` and reads its response: the head, and the body by its length.
async fn get(stream: &mut Client, path: &str) -> io::Result<(String, Vec<u8>)> {
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nhost: localhost\r\n\r\n").as_bytes())
        .await?;
    read_response(stream).await
}

async fn read_response(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        if stream.read(&mut byte).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let len: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_owned)
        })
        .map_or(0, |len| len.trim().parse().unwrap());
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok((head, body))
}

/// Whether the kernel takes TLS here; if not, says so for the test `name`.
fn kernel_here(name: &str) -> bool {
    match support().why_unavailable() {
        None => true,
        Some(why) => {
            eprintln!("{name}: skipped, kernel TLS is unavailable here: {why}");
            false
        }
    }
}

/// Waits until `seen` holds: the server counts just after the client's side is done.
async fn eventually(seen: impl Fn() -> bool) {
    for _ in 0..500 {
        if seen() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not counted within 5s");
}

/// The kernel's count of connections it encrypted (`TlsTxSw`) and decrypted (`TlsRxSw`) since
/// boot, from `/proc/net/tls_stat`.
fn tls_stat() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/net/tls_stat").unwrap_or_default();
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
            .unwrap_or(0)
    };
    (field("TlsTxSw"), field("TlsRxSw"))
}

#[tokio::test]
async fn a_tls_connection_is_served_whether_the_kernel_takes_it_or_not() {
    let name = "ktls-either";
    let (server, roots) = start(name, true, KeyExchange::PqOnly);
    let mut stream = connect(&server, client(roots, &[], &[b"http/1.1"])).await;
    for (i, &len) in SIZES.iter().enumerate() {
        let (head, body) = get(&mut stream, &format!("/file/{i}")).await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            body == content(len),
            "/file/{i}: {} bytes, not the file's",
            body.len()
        );
    }
    let counts = Counts::for_listener(name);
    if support().why_unavailable().is_some() {
        eventually(|| counts.fallbacks(Fallback::Unavailable) == 1).await;
        assert_eq!(counts.connections(), 0);
    } else {
        eventually(|| counts.connections() == 1).await;
        assert_eq!(counts.fallbacks(Fallback::Unavailable), 0);
    }
    let text = crate::Metrics::new().unwrap().render().unwrap();
    let moved = u64::from(support().why_unavailable().is_none());
    let listener = format!("listener=\"{name}\"");
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_kernel_connections_total",
            &[&listener]
        ),
        Some(moved),
        "{text}"
    );
    assert_eq!(
        series(
            &text,
            "cachedaddy_tls_kernel_fallbacks_total",
            &[&listener, r#"reason="unavailable""#]
        ),
        Some(1 - moved),
        "{text}"
    );
}

/// The value of the series of `name` whose labels include each of `labels`.
fn series(text: &str, name: &str, labels: &[&str]) -> Option<u64> {
    text.lines()
        .filter(|line| line.starts_with(&format!("{name}{{")))
        .find(|line| labels.iter().all(|label| line.contains(label)))
        .and_then(|line| line.rsplit(' ').next()?.parse().ok())
}

#[tokio::test]
async fn with_kernel_tls_each_cipher_carries_every_size_whole() {
    use rustls::CipherSuite as S;
    if !kernel_here("each cipher") {
        return;
    }
    for (name, suite) in [
        ("ktls-aes128", S::TLS13_AES_128_GCM_SHA256),
        ("ktls-aes256", S::TLS13_AES_256_GCM_SHA384),
        ("ktls-chacha", S::TLS13_CHACHA20_POLY1305_SHA256),
    ] {
        let (tx, rx) = tls_stat();
        let (server, roots) = start(name, true, KeyExchange::PqOnly);
        let mut stream = connect(&server, client(roots, &[suite], &[b"http/1.1"])).await;
        for _ in 0..2 {
            for (i, &len) in SIZES.iter().enumerate() {
                let (_, body) = get(&mut stream, &format!("/file/{i}")).await.unwrap();
                assert!(
                    body == content(len),
                    "{name} /file/{i}: not the file's bytes"
                );
            }
        }
        let counts = Counts::for_listener(name);
        eventually(|| counts.connections() == 1).await;
        let (tx_after, rx_after) = tls_stat();
        assert!(
            tx_after > tx && rx_after > rx,
            "{name}: the kernel took no keys"
        );
    }
}

#[tokio::test]
async fn a_request_read_in_part_when_the_keys_move_is_answered() {
    // The first request, for a file the connection moves into the kernel to send, is written
    // before the handshake ends, so it goes out in the same flight as the client's `Finished`;
    // a second follows in that flight, its record cut short a moment. The record begun when the
    // keys move must reach rustls whole, not be split between rustls and the kernel, and what
    // rustls decrypted of it is the next request.
    let name = "ktls-finished";
    let (server, roots) = start(name, true, KeyExchange::PqOnly);
    let config = client(roots, &[], &[b"http/1.1"]);
    let address = server.local;
    let responses = tokio::task::spawn_blocking(move || {
        let mut tcp = std::net::TcpStream::connect(address).unwrap();
        // A response that never comes fails the test rather than hanging it.
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = rustls::ClientConnection::new(config, name).unwrap();
        tls.writer()
            .write_all(b"GET /file/3 HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        while tls.is_handshaking() {
            while tls.wants_write() {
                tls.write_tls(&mut tcp).unwrap();
            }
            if tls.is_handshaking() {
                tls.read_tls(&mut tcp).unwrap();
                tls.process_new_packets().unwrap();
            }
        }
        tls.writer()
            .write_all(b"GET /file/1 HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        let mut flight = Vec::new();
        while tls.wants_write() {
            tls.write_tls(&mut flight).unwrap();
        }
        let cut = flight.len() - 7;
        tcp.write_all(&flight[..cut]).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        tcp.write_all(&flight[cut..]).unwrap();
        let mut stream = rustls::Stream::new(&mut tls, &mut tcp);
        let mut read = Vec::new();
        let mut chunk = [0u8; 16 << 10];
        loop {
            if let Some(responses) = responses(&read, 2) {
                return responses;
            }
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "closed early");
            read.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    .unwrap();
    for ((head, body), len) in responses.iter().zip([(1 << 20) + 7, 10 << 10]) {
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(*body == content(len), "{len} bytes expected");
    }
    let counts = Counts::for_listener(name);
    let moved = u64::from(support().why_unavailable().is_none());
    eventually(|| counts.connections() == moved).await;
}

/// The first `n` responses in `read`, heads and bodies (by their lengths), once they are in.
fn responses(mut read: &[u8], n: usize) -> Option<Vec<(String, Vec<u8>)>> {
    let mut responses = Vec::new();
    while responses.len() < n {
        let end = read.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        let head = String::from_utf8(read[..end].to_vec()).unwrap();
        let len: usize = head
            .lines()
            .find_map(|line| {
                let line = line.to_ascii_lowercase();
                line.strip_prefix("content-length: ")?.trim().parse().ok()
            })
            .unwrap_or(0);
        let body = read.get(end..end + len)?.to_vec();
        read = &read[end + len..];
        responses.push((head, body));
    }
    Some(responses)
}

#[tokio::test]
async fn past_its_limits_a_kernel_tls_connection_closes_counted() {
    let name = "ktls-limits";
    let counts = Counts::for_listener(name);
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = std::net::TcpStream::connect(socket.local_addr().unwrap()).unwrap();
    let (accepted, _) = socket.accept().unwrap();
    accepted.set_nonblocking(true).unwrap();
    let phases = phase::Phases::new();
    let mut linger = Linger::new(
        TcpStream::from_std(accepted).unwrap(),
        Duration::from_secs(5),
        phases.watch(),
    );
    assert!(!linger.spent(), "a plain connection is never spent");

    let soft = cachedaddy_tls::kernel::SOFT_LIMIT;
    linger.pretend_kernel_tls(Arc::clone(&counts), soft - 1, 0);
    assert!(!linger.spent());
    linger.write_all(b"x").await.unwrap();
    assert!(linger.spent(), "the next response is the last");
    assert!(linger.spent());
    assert_eq!(counts.closes(Close::Limit), 1, "counted once");

    // What the client sends counts too: it updates its keys by what it has sent.
    linger.pretend_kernel_tls(Arc::clone(&counts), 0, soft - 1);
    assert!(!linger.spent());
    client.write_all(b"y").unwrap();
    let mut byte = [0u8; 1];
    linger.read_exact(&mut byte).await.unwrap();
    assert!(linger.spent(), "the next response is the last");
    assert_eq!(counts.closes(Close::Limit), 2);

    linger.pretend_kernel_tls(Arc::clone(&counts), cachedaddy_tls::kernel::HARD_LIMIT, 0);
    let error = linger.write_all(b"x").await.unwrap_err();
    assert!(error.to_string().contains("TLS keys"), "{error}");
    assert_eq!(counts.closes(Close::Limit), 3);
}

#[tokio::test]
async fn the_server_ends_a_connection_with_close_notify() {
    let name = "ktls-close-notify";
    let (server, roots) = start(name, true, KeyExchange::PqOnly);
    // In rustls, and after a file has moved the connection into the kernel.
    for first in [None, Some("/file/2")] {
        let mut stream = connect(&server, client(roots.clone(), &[], &[b"http/1.1"])).await;
        if let Some(path) = first {
            get(&mut stream, path).await.unwrap();
        }
        let (head, body) = get(&mut stream, "/close").await.unwrap();
        assert!(head.contains("connection: close"), "{head}");
        assert_eq!(body, b"ok");
        // rustls reports an end without close_notify as an error (UnexpectedEof).
        let mut rest = Vec::new();
        let read = stream.read_to_end(&mut rest).await;
        assert!(matches!(read, Ok(0)), "{first:?}: {read:?}");
    }
}

#[tokio::test]
async fn a_client_key_update_ends_the_connection_and_is_counted() {
    if !kernel_here("key update") {
        return;
    }
    let name = "ktls-key-update";
    let (server, roots) = start(name, true, KeyExchange::PqOnly);
    let mut stream = connect(&server, client(roots.clone(), &[], &[b"http/1.1"])).await;
    // In rustls, which follows it, a KeyUpdate changes nothing.
    let (_, body) = get(&mut stream, "/file/1").await.unwrap();
    assert!(body == content(10 << 10));
    stream.get_mut().1.refresh_traffic_keys().unwrap();
    let (_, body) = get(&mut stream, "/file/1").await.unwrap();
    assert!(body == content(10 << 10));
    let counts = Counts::for_listener(name);
    assert_eq!(counts.closes(Close::KeyUpdate), 0);
    // In the kernel, which cannot, it ends the connection.
    let (_, body) = get(&mut stream, "/file/2").await.unwrap();
    assert!(body == content(100 << 10));
    stream.get_mut().1.refresh_traffic_keys().unwrap();
    let after = get(&mut stream, "/file/1").await;
    assert!(after.is_err(), "answered after a KeyUpdate: {after:?}");
    eventually(|| counts.closes(Close::KeyUpdate) == 1).await;
    // The client reconnects.
    let mut again = connect(&server, client(roots, &[], &[b"http/1.1"])).await;
    let (_, body) = get(&mut again, "/file/1").await.unwrap();
    assert!(body == content(10 << 10));
}

#[tokio::test]
async fn a_key_update_during_a_response_lets_it_finish_then_ends_the_connection() {
    if !kernel_here("key update during a response") {
        return;
    }
    for (name, path) in [
        ("ktls-key-update-file", "/file/4"),
        ("ktls-key-update-stream", "/stream/4"),
    ] {
        key_update_during(name, path).await;
    }
}

/// A `KeyUpdate` while `path` is being answered by a connection in the kernel: the answer
/// arrives whole, then the connection ends.
async fn key_update_during(name: &str, path: &str) {
    let (server, roots) = start(name, true, KeyExchange::PqOnly);
    // A small receive buffer, and nothing read until the KeyUpdate has gone out but the start of
    // the response: the server meets it with most of the 4 MiB body still to send or unsent in
    // its socket.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 << 10).unwrap();
    let tcp = socket.connect(server.local).await.unwrap();
    let localhost = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(client(roots, &[], &[b"http/1.1"]))
        .connect(localhost, tcp)
        .await
        .unwrap();
    // A file moves the connection into the kernel.
    let (_, body) = get(&mut stream, "/file/2").await.unwrap();
    assert!(body == content(100 << 10));
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nhost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut start = [0u8; 1];
    stream.read_exact(&mut start).await.unwrap();
    stream.get_mut().1.refresh_traffic_keys().unwrap();
    // Records under the new keys follow, which the kernel cannot read: they must not cost the
    // response its tail.
    stream
        .write_all(b"GET /file/1 HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, body) = read_response(&mut tokio::io::AsyncReadExt::chain(&start[..], &mut stream))
        .await
        .unwrap();
    assert!(
        body == content((4 << 20) + 4093),
        "{path}: the response was cut"
    );
    let counts = Counts::for_listener(name);
    eventually(|| counts.closes(Close::KeyUpdate) == 1).await;
    let after = read_response(&mut stream).await;
    assert!(after.is_err(), "answered after a KeyUpdate: {after:?}");
}

#[tokio::test]
async fn http2_and_tls12_stay_in_user_space_counted() {
    if !kernel_here("http2 and tls12") {
        return;
    }
    let name = "ktls-userspace";
    let (server, roots) = start(name, true, KeyExchange::PqFirst);
    let counts = Counts::for_listener(name);
    let _h2 = connect(&server, client(roots.clone(), &[], &[b"h2"])).await;
    eventually(|| counts.fallbacks(Fallback::Http2) == 1).await;
    let provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tls12 = connect(&server, Arc::new(config)).await;
    let (_, body) = get(&mut tls12, "/file/2").await.unwrap();
    assert!(body == content(100 << 10));
    eventually(|| counts.fallbacks(Fallback::Version) == 1).await;
    assert_eq!(counts.connections(), 0);
}

#[tokio::test]
async fn under_http1_a_client_offering_h2_gets_kernel_tls() {
    let name = "ktls-http1";
    let (server, roots) = start_tuned(name, Workers::start_n(2).unwrap(), |tls| {
        tls.http_version = settings::HttpVersion::Http1;
    });
    let counts = Counts::for_listener(name);
    let mut stream = connect(&server, client(roots, &[], &[b"h2", b"http/1.1"])).await;
    let got = get(&mut stream, "/file/2").await;
    // Counted once: moved into the kernel, or kept in user space, by why.
    let counted = || {
        counts.connections()
            + counts.fallbacks(Fallback::Unavailable)
            + counts.fallbacks(Fallback::Http2)
    };
    eventually(|| counted() == 1).await;
    assert_eq!(counts.fallbacks(Fallback::Http2), 0, "kept out as HTTP/2");
    if kernel_here("http1") {
        assert_eq!(counts.connections(), 1);
    } else {
        // Where the kernel cannot take it, it stays in user space for that reason alone.
        assert_eq!(counts.fallbacks(Fallback::Unavailable), 1);
    }
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
    assert!(got.unwrap().1 == content(100 << 10));
}

#[tokio::test]
async fn a_connection_moves_into_the_kernel_and_to_a_worker_at_its_first_large_file() {
    if !kernel_here("workers") {
        return;
    }
    let name = "ktls-workers";
    let workers = Workers::start_n(2).unwrap();
    let (server, roots) = start_on(name, true, KeyExchange::PqOnly, Arc::clone(&workers));
    let counts = Counts::for_listener(name);
    let open = || workers.loads().iter().sum::<usize>();
    // HTTP/2 stays in user space, on the shared runtime, where its work can take any CPU.
    let _h2 = connect(&server, client(roots.clone(), &[], &[b"h2"])).await;
    eventually(|| counts.fallbacks(Fallback::Http2) == 1).await;
    assert_eq!(open(), 0);
    // HTTP/1 stays in rustls, and on the shared runtime, while its files are small.
    let mut h1 = connect(&server, client(roots, &[], &[b"http/1.1"])).await;
    for i in [0, 1, 0] {
        let (_, body) = get(&mut h1, &format!("/file/{i}")).await.unwrap();
        assert!(body == content(SIZES[i]));
    }
    assert_eq!(counts.connections(), 0);
    assert_eq!(open(), 0);
    let (_, body) = get(&mut h1, "/file/2").await.unwrap();
    assert!(body == content(100 << 10));
    assert_eq!(counts.connections(), 1);
    assert_eq!(open(), 1);
    // And stays there.
    let (_, body) = get(&mut h1, "/file/1").await.unwrap();
    assert!(body == content(10 << 10));
    assert_eq!(counts.connections(), 1);
    assert_eq!(open(), 1);
    drop(h1);
    eventually(|| open() == 0).await;
}

#[tokio::test]
async fn with_kernel_tls_off_nothing_moves_or_is_counted() {
    let name = "ktls-off";
    let (server, roots) = start(name, false, KeyExchange::PqOnly);
    let mut stream = connect(&server, client(roots, &[], &[b"http/1.1"])).await;
    let (_, body) = get(&mut stream, "/file/3").await.unwrap();
    assert!(body == content((1 << 20) + 7));
    assert!(
        cachedaddy_tls::kernel::counts()
            .iter()
            .all(|counts| counts.listener() != name),
        "a listener with tls.kernel off has no kernel TLS counters"
    );
}

/// Serves [`Files`] on a listener named `name`, each connection as `setup` serves one the kernel
/// could take, but never moved: the core's own HTTP/1 path over rustls, whether this kernel has
/// TLS or not (no response here is a file). Each accepted socket's send buffer is small, so
/// that writes are cut short as under load.
fn start_in_rustls(name: &'static str) -> (std::net::SocketAddr, rustls::RootCertStore) {
    let dir = tempfile::tempdir().unwrap();
    let roots = certificate(&dir);
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let address = socket.local_addr().unwrap();
    let mut listener = settings::Listener::new(address);
    listener.name = Some(cachedaddy_api::InstanceName::new(name).unwrap());
    listener.tls = Some(settings::Tls::files(
        dir.path().join("cert.pem"),
        dir.path().join("key.pem"),
    ));
    let settings = Arc::new(
        Settings::client(
            &listener,
            &Certificates::new(),
            &crate::route::RouteTable::default(),
        )
        .unwrap(),
    );
    let socket = TcpListener::from_std(socket).unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        let phases = phase::Phases::new();
        let service: Arc<dyn Service> = Arc::new(Files::new());
        while let Ok((stream, peer)) = socket.accept().await {
            socket2::SockRef::from(&stream)
                .set_send_buffer_size(4096)
                .unwrap();
            let (settings, service, phase) =
                (Arc::clone(&settings), Arc::clone(&service), phases.watch());
            tokio::spawn(async move {
                let linger = Linger::new(stream, settings.idle_timeout, phase.clone());
                let io = IdleIo::new(linger, settings.idle_timeout);
                let tls = settings.tls.as_ref().unwrap();
                let stream = tls.acceptor.accept(kernel::Records::new(io)).await.unwrap();
                let mut lazy = kernel::Lazy::new(stream, Counts::for_listener(name));
                let conn = Arc::new(Conn {
                    peer,
                    tls: true,
                    settings: Arc::clone(&settings),
                });
                let _ = h1::serve(&mut lazy, Vec::new(), None, &conn, &service, &phase).await;
            });
        }
    });
    (address, roots)
}

/// GETs `path` on a fresh connection whose receive buffer is small, reading 4 KiB a millisecond:
/// the response's head, and its body by its length.
async fn get_slowly(
    address: std::net::SocketAddr,
    roots: rustls::RootCertStore,
    path: &str,
) -> io::Result<(String, Vec<u8>)> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(4096)?;
    let tcp = socket.connect(address).await?;
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(client(roots, &[], &[b"http/1.1"]))
        .connect(name, tcp)
        .await?;
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nhost: localhost\r\n\r\n").as_bytes())
        .await?;
    let mut got = Vec::new();
    let mut chunk = [0u8; 4096];
    // The head's length and the body's, once the head is in.
    let mut lengths = None;
    loop {
        if lengths.is_none()
            && let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let len = String::from_utf8_lossy(&got[..end])
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .trim()
                        .parse()
                        .ok()
                })
                .unwrap_or(0usize);
            lengths = Some((end + 4, len));
        }
        if let Some((head, len)) = lengths
            && got.len() >= head + len
        {
            let text = String::from_utf8(got[..head].to_vec()).unwrap();
            return Ok((text, got[head..].to_vec()));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&chunk[..n]);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn a_response_rustls_encrypts_reaches_a_slow_reader_whole_before_the_idle_close() {
    // A body streamed or held whole is sent frame by frame and stays in rustls. Under load its
    // last write leaves records sealed in rustls that the socket did not take; they must go out
    // then, not with the close_notify when the idle connection closes (30 s here).
    let (address, roots) = start_in_rustls("rustls-tail");
    for (path, len) in [
        ("/stream/3", SIZES[3]),
        ("/full/3", SIZES[3]),
        ("/stream/4", SIZES[4]),
        ("/full/2", SIZES[2]),
    ] {
        let got = tokio::time::timeout(
            Duration::from_secs(10),
            get_slowly(address, roots.clone(), path),
        )
        .await
        .unwrap_or_else(|_| panic!("{path}: the response's end waited for the idle close"))
        .unwrap();
        assert!(got.1 == content(len), "{path}: the body whole");
    }
}
