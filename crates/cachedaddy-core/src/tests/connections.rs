//! What a connection may send and for how long: request bodies up to the cache's limit,
//! the head size, slow and idle clients, the connection cap, and bodies that stream.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{ByteSize, HumanDuration};
use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::{
    Streams, caches, closed_within, get, local, parse, post, send, start, start_with, with_headers,
};
use crate::settings::Listener;

#[tokio::test]
async fn request_bodies_are_read_up_to_the_cache_limit() {
    let (_server, address) = start(Listener::new(local())).await;
    for chunked in [false, true] {
        let reply = send(address, &post("npm.example.org", &[b'x'; 1024], chunked)).await;
        assert_eq!(reply.status, 501, "chunked {chunked}: {reply:?}");
        assert!(reply.body.contains("body: 1024 bytes\n"), "{reply:?}");
        let reply = send(address, &post("npm.example.org", &[b'x'; 1025], chunked)).await;
        assert_eq!(reply.status, 413, "chunked {chunked}: {reply:?}");
    }
}

#[tokio::test]
async fn a_slow_body_times_out() {
    let mut listener = Listener::new(local());
    listener.body_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"POST /x HTTP/1.1\r\nHost: npm.example.org\r\nContent-Length: 10\r\n\r\nabc")
        .await
        .unwrap();
    let mut read = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut read))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parse(&read).status, 408);
}

#[tokio::test]
async fn heads_too_large_get_431() {
    let mut listener = Listener::new(local());
    listener.max_header_size = ByteSize(1024);
    let (_server, address) = start(listener).await;
    let big = format!("X-Big: {}\r\n", "y".repeat(2048));
    let reply = send(address, &with_headers("npm.example.org", "/x", &big)).await;
    assert_eq!(reply.status, 431, "{reply:?}");
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
}

#[tokio::test]
async fn slow_or_silent_clients_are_cut_off() {
    let mut listener = Listener::new(local());
    listener.header_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    // Never sends a byte.
    let mut silent = TcpStream::connect(address).await.unwrap();
    // Sends half a head, then stalls.
    let mut slow = TcpStream::connect(address).await.unwrap();
    slow.write_all(b"GET /x HTTP/1.1\r\nHost: npm.example.org\r\n")
        .await
        .unwrap();
    // Sends a prefix of HTTP/2's preface, then stalls.
    let mut preface = TcpStream::connect(address).await.unwrap();
    preface.write_all(b"PRI * HTTP/2.0\r\n").await.unwrap();
    for stream in [&mut silent, &mut slow, &mut preface] {
        let read = closed_within(stream, Duration::from_secs(3)).await;
        let status = parse(&read).status;
        assert!(status == 0 || status == 408, "{read:?}");
    }
}

#[tokio::test]
async fn an_idle_connection_is_closed() {
    let mut listener = Listener::new(local());
    listener.idle_timeout = HumanDuration(Duration::from_millis(200));
    let (_server, address) = start(listener).await;
    let stream = TcpStream::connect(address).await.unwrap();
    let (_sender, connection) = hyper::client::conn::http2::handshake::<_, _, Empty<Bytes>>(
        TokioExecutor::new(),
        TokioIo::new(stream),
    )
    .await
    .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(3), connection).await;
    assert!(ended.is_ok(), "an idle HTTP/2 connection was kept open");
}

#[tokio::test]
async fn connections_past_the_cap_wait() {
    let mut listener = Listener::new(local());
    listener.max_connections = 1;
    let (_server, address) = start(listener).await;
    let mut first = TcpStream::connect(address).await.unwrap();
    first
        .write_all(b"GET /x HTTP/1.1\r\nHost: npm.example.org\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0; 12];
    first.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 501");
    // The first connection is kept alive, so the second waits in the backlog.
    let second = tokio::spawn(send(address, get("npm.example.org", "/x")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !second.is_finished(),
        "a second connection was served past the cap"
    );
    drop(first);
    assert_eq!(second.await.unwrap().status, 501);
}

#[tokio::test]
async fn streamed_bodies_pass_through() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(Streams)).await;
    let address = server.addresses().await[0];
    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(
        reply.head.contains("transfer-encoding: chunked"),
        "{reply:?}"
    );
    assert_eq!(reply.body, "4\r\none,\r\n3\r\ntwo\r\n0\r\n\r\n");
}
