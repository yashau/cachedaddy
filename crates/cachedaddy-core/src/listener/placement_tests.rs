//! Where a connection runs: HTTP/1 on a connection worker, HTTP/2 and requests hyper serves on
//! the shared runtime.

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::AsyncWriteExt as _;

use super::*;
use crate::body::{Body, RequestBody};

/// Answers every request with the name of the thread that served it.
#[derive(Debug)]
struct Thread;

impl Service for Thread {
    fn call(&self, _: &Conn, _: http::Request<RequestBody>) -> BoxFuture<'static, Response> {
        let name = std::thread::current().name().unwrap_or_default().to_owned();
        Box::pin(async move { http::Response::new(Body::full(name.into_bytes())) })
    }
}

fn start() -> (Running, Arc<Workers>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let settings = Settings::client(
        &settings::Listener::new(address),
        &Certificates::new(),
        &crate::route::RouteTable::default(),
    )
    .unwrap();
    let workers = Workers::start_n(2).unwrap();
    let running = Running::start(
        TcpListener::from_std(listener).unwrap(),
        address,
        16,
        settings,
        Arc::new(Thread),
        Some(Arc::clone(&workers)),
    )
    .unwrap();
    (running, workers)
}

/// Sends `request` and reads one response's body, by its length.
async fn ask(stream: &mut TcpStream, request: &[u8]) -> String {
    stream.write_all(request).await.unwrap();
    let mut read = Vec::new();
    loop {
        let mut buffer = [0u8; 1024];
        let n = stream.read(&mut buffer).await.unwrap();
        assert!(n > 0, "closed early: {read:?}");
        read.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&read).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap();
            if body.len() >= length {
                return body[..length].to_owned();
            }
        }
    }
}

#[tokio::test]
async fn http1_runs_on_a_worker_until_a_request_hyper_serves() {
    let (server, workers) = start();
    let mut stream = TcpStream::connect(server.local).await.unwrap();
    let get = b"GET / HTTP/1.1\r\nhost: test\r\n\r\n";
    assert!(ask(&mut stream, get).await.starts_with("conn-"));
    assert_eq!(workers.loads().iter().sum::<usize>(), 1);
    // A request with a body goes to hyper, back on the shared runtime, and stays there.
    let post = b"POST / HTTP/1.1\r\nhost: test\r\ncontent-length: 2\r\n\r\nhi";
    assert!(!ask(&mut stream, post).await.starts_with("conn-"));
    assert!(!ask(&mut stream, get).await.starts_with("conn-"));
    // The worker's task ends, and its count drops, just after it hands the connection over.
    settled(&workers, 0).await;
}

/// Waits until the workers' connection counts add up to `want`, as a worker's count drops when its
/// task ends, which can be after the shared runtime has already answered.
async fn settled(workers: &Workers, want: usize) {
    for _ in 0..500 {
        if workers.loads().iter().sum::<usize>() == want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(workers.loads().iter().sum::<usize>(), want);
}

#[tokio::test]
async fn http2_stays_on_the_shared_runtime() {
    let (server, workers) = start();
    let stream = TcpStream::connect(server.local).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("http://test/")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let body = sender.send_request(request).await.unwrap().into_body();
    let name = body.collect().await.unwrap().to_bytes();
    assert!(!name.starts_with(b"conn-"), "{name:?}");
    assert_eq!(workers.loads(), vec![0, 0]);
}
