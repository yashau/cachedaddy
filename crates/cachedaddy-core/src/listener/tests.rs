//! Draining: a connection's last bytes reach its client before the drain ends.

use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpSocket;

use super::*;
use crate::body::{Body, RequestBody};

/// Answers every request with `0` bytes of `x`.
#[derive(Debug)]
struct Fixed(usize);

impl Service for Fixed {
    fn call(
        &self,
        _conn: &Conn,
        _request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response> {
        let body = Body::full(vec![b'x'; self.0]);
        Box::pin(async move { http::Response::new(body) })
    }
}

fn start(body: usize) -> Running {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let settings = Settings::client(
        &settings::Listener::new(address),
        &Certificates::new(),
        &crate::route::RouteTable::default(),
    )
    .unwrap();
    Running::start(
        TcpListener::from_std(listener).unwrap(),
        address,
        16,
        settings,
        Arc::new(Fixed(body)),
        None,
    )
    .unwrap()
}

/// A client whose receive buffer is as small as the kernel allows, so the server's last bytes
/// wait in its own send queue until the client reads; it has sent one keep-alive request.
async fn client(server: &Running) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(1).unwrap();
    let mut stream = socket.connect(server.local).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    stream
}

/// What the kernel holds unacknowledged on the server's side of the connection from `client`
/// (the socket, or what is left of it once closed), from `/proc/net/tcp` and `tcp6`.
fn unacknowledged(server: &Running, client: &TcpStream) -> u64 {
    let ports = (server.local.port(), client.local_addr().unwrap().port());
    let port = |field: &str| {
        let (_, port) = field.split_once(':')?;
        u16::from_str_radix(port, 16).ok()
    };
    ["/proc/self/net/tcp", "/proc/self/net/tcp6"]
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>()
        .iter()
        .flat_map(|table| table.lines().skip(1))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if (port(fields[1])?, port(fields[2])?) != ports {
                return None;
            }
            let (tx, _) = fields[4].split_once(':')?;
            u64::from_str_radix(tx, 16).ok()
        })
        .sum()
}

/// The body of a whole HTTP/1.1 response.
fn body(response: &[u8]) -> &[u8] {
    let head = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no response head");
    &response[head + 4..]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/net/tcp")]
async fn a_drain_ends_once_the_client_has_every_byte() {
    const BODY: usize = 1 << 20;
    let server = start(BODY);
    let mut stream = client(&server).await;
    let mut response = vec![0; 4096];
    let first = stream.read(&mut response).await.unwrap();
    response.truncate(first);
    // The response is under way; the drain lets it finish.
    server.drain();
    let (mut reader, writer) = stream.into_split();
    let slow = tokio::spawn(async move {
        let mut chunk = [0; 4096];
        loop {
            let read = reader.read(&mut chunk).await.unwrap();
            if read == 0 {
                return response;
            }
            response.extend_from_slice(&chunk[..read]);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(30), server.idle())
        .await
        .expect("the drain did not end");
    // The server's connection has ended: everything it sent must have reached the client, since
    // the process could exit now and take the network with it (a container's namespace).
    let stream = writer.as_ref();
    assert_eq!(
        unacknowledged(&server, stream),
        0,
        "the drain ended with bytes still on their way to the client"
    );
    let response = slow.await.unwrap();
    assert_eq!(body(&response).len(), BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_does_not_wait_on_idle_keep_alive_connections() {
    let server = start(100);
    let mut stream = client(&server).await;
    let mut response = Vec::new();
    loop {
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk).await.unwrap();
        assert_ne!(read, 0, "closed before the whole response");
        response.extend_from_slice(&chunk[..read]);
        if response.windows(4).any(|w| w == b"\r\n\r\n") && body(&response).len() == 100 {
            break;
        }
    }
    // Time for the client's acknowledgements to arrive: nothing is in flight now, and the client
    // keeps the connection open without reading.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    server.drain();
    tokio::time::timeout(Duration::from_secs(5), server.idle())
        .await
        .expect("the drain waited on an idle connection");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the drain took {:?} for an idle connection",
        started.elapsed()
    );
    drop(stream);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(target_os = "linux"), ignore = "waits only on Linux")]
async fn the_grace_period_cuts_a_client_that_stops_reading_the_last_bytes() {
    // Small enough for the server to write it all into its send queue, so its side of the
    // response is done and only the client's acknowledgements are missing.
    let server = start(8 << 10);
    let stream = client(&server).await;
    // Time for the response to be written; the client never reads it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        unacknowledged(&server, &stream) > 0,
        "the client took it all"
    );
    let started = Instant::now();
    let cut = server.stop(Duration::from_millis(300)).await;
    assert_eq!(cut, 1, "the drain did not wait for the client");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the grace period did not hold: {:?}",
        started.elapsed()
    );
    drop(stream);
}
