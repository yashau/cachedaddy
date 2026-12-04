//! The pool against an HTTP/1.1 endpoint in the test's process, on a thread and runtime of its
//! own: what happens to a connection the endpoint closes, while idle or as the next request
//! arrives, and to one whose body was dropped part way. Here, unlike through the store, no retry
//! of `object_store`'s hides a request that failed. The store's use of the pool, and TLS, are in
//! `tests/conn.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use object_store::client::{HttpRequestBody, HttpResponseBody};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::{Body as _, Pool, split};

/// The body of every answer.
const BODY_SIZE: usize = 256 * 1024;

/// What the endpoint does with a connection once it answered on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// Keeps it for the next request.
    Keeping,
    /// Closes it 100 ms later, without saying so in the answer.
    Closing,
    /// Takes in the next request's head, then closes it without an answer.
    ClosingOnTheNext,
}

/// The endpoint's address, and how many connections it accepted.
struct Endpoint {
    host: String,
    accepted: Arc<AtomicUsize>,
}

impl Endpoint {
    fn start(after: After) -> Self {
        let accepted = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&accepted);
        let (tx, rx) = std::sync::mpsc::channel();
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
                    tokio::spawn(serve(stream, after));
                }
            });
        });
        Self {
            host: rx.recv().unwrap(),
            accepted,
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn pool(&self) -> Arc<Pool> {
        Arc::new(
            Pool::new(
                &self.host,
                None,
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .unwrap(),
        )
    }

    /// Sends a `GetObject` on `pool` and returns the response's body.
    async fn get(&self, pool: &Arc<Pool>) -> HttpResponseBody {
        let request = http::Request::get(format!("http://{}/cache/an-object", self.host))
            .body(HttpRequestBody::empty())
            .unwrap();
        let response = pool.send(request).await.unwrap();
        assert_eq!(response.status(), 200);
        response.into_body()
    }
}

/// Reads the head of a request; false once the connection is closed.
async fn head(stream: &mut TcpStream) -> bool {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            return false;
        }
        head.push(byte[0]);
    }
    true
}

async fn serve(mut stream: TcpStream, after: After) {
    let body = vec![b'x'; BODY_SIZE];
    while head(&mut stream).await {
        let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY_SIZE}\r\n\r\n");
        if stream.write_all(answer.as_bytes()).await.is_err()
            || stream.write_all(&body).await.is_err()
        {
            return;
        }
        match after {
            After::Keeping => {}
            After::Closing => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                return;
            }
            After::ClosingOnTheNext => {
                head(&mut stream).await;
                return;
            }
        }
    }
}

async fn read_all(body: HttpResponseBody) -> usize {
    body.bytes().await.unwrap().len()
}

/// A connection the endpoint closed while it sat idle is not sent on: the next request goes on a
/// new one.
#[tokio::test]
async fn a_connection_closed_while_idle_is_not_sent_on() {
    let endpoint = Endpoint::start(After::Closing);
    let pool = endpoint.pool();
    for round in 1..=3 {
        assert_eq!(read_all(endpoint.get(&pool).await).await, BODY_SIZE);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(endpoint.accepted(), round);
    }
}

/// A request on a pooled connection that the endpoint closes as the request arrives is sent once
/// more, on a new connection.
#[tokio::test]
async fn a_request_on_a_connection_closed_as_it_arrives_is_sent_again() {
    let endpoint = Endpoint::start(After::ClosingOnTheNext);
    let pool = endpoint.pool();
    for round in 1..=3 {
        assert_eq!(read_all(endpoint.get(&pool).await).await, BODY_SIZE);
        assert_eq!(endpoint.accepted(), round);
    }
}

/// A body dropped before its end closes its connection, which still holds the rest; one read to
/// its end leaves its connection for the next request.
#[tokio::test]
async fn a_body_dropped_part_way_closes_its_connection() {
    let endpoint = Endpoint::start(After::Keeping);
    let pool = endpoint.pool();
    let mut body = endpoint.get(&pool).await;
    let first: Bytes = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx))
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(first.len() < BODY_SIZE);
    drop(body);
    for _ in 0..3 {
        assert_eq!(read_all(endpoint.get(&pool).await).await, BODY_SIZE);
        assert_eq!(endpoint.accepted(), 2);
    }
}

#[test]
fn hosts_split_into_a_name_and_a_port() {
    assert_eq!(split("s3.example.org", 443), Some(("s3.example.org", 443)));
    assert_eq!(
        split("s3.example.org:9000", 443),
        Some(("s3.example.org", 9000))
    );
    assert_eq!(split("127.0.0.1:9000", 80), Some(("127.0.0.1", 9000)));
    assert_eq!(
        split("[2001:db8::1]:9000", 80),
        Some(("[2001:db8::1]", 9000))
    );
    assert_eq!(split("[2001:db8::1]", 443), Some(("[2001:db8::1]", 443)));
    assert_eq!(split("s3.example.org:x", 443), None);
}
