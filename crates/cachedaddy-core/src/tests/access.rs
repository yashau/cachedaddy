//! The access line and the request metric: one of each per request, however it ends.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{BoxFuture, Plan, Request, Result};
use http::{HeaderValue, header};
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::{Captured, caches, gate, get, local, post, send, start, start_with, with_headers};
use crate::settings::Listener;
use crate::{Body, Handler, Response, Route};

/// Logs JSON into memory for as long as the guard lives. The tests run on a current-thread
/// runtime, so the server's tasks log under it.
pub(crate) fn capture() -> (Captured, impl Sized) {
    let captured = Captured::default();
    let writer = captured.clone();
    // See `every_request_gets_one_access_line`: a second dispatcher keeps callsite interest from
    // being decided by a parallel test with no subscriber.
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    (captured, (second, logging))
}

/// The access lines so far, waiting up to a second for `count` of them.
pub(crate) async fn access_lines(captured: &Captured, count: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for _ in 0..50 {
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        lines = text
            .lines()
            .filter(|l| l.contains("\"target\":\"cachedaddy::access\""))
            .map(str::to_owned)
            .collect();
        if lines.len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    lines
}

/// The `result` of an access line.
fn result(line: &str) -> &str {
    line.split("\"result\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("<none>")
}

#[tokio::test]
async fn every_access_line_names_its_result() {
    let (captured, _logging) = capture();
    let (_server, address) = start(Listener::new(local())).await;
    let cases: [(Vec<u8>, u16, &str); 9] = [
        (get("unknown.example.org", "/x"), 404, "no_route"),
        // A path no rule of the cache allows (R13).
        (get("npm.example.org", "/missing"), 404, "not_allowed"),
        (get("npm.example.org", "/bad"), 400, "rejected"),
        (
            b"DELETE /x HTTP/1.1\r\nHost: npm.example.org\r\nConnection: close\r\n\r\n".to_vec(),
            405,
            "rejected",
        ),
        (b"GET / HTTP/1.0\r\n\r\n".to_vec(), 400, "rejected"),
        (get("members.example.org", "/x"), 403, "forbidden"),
        (get("private.example.org", "/x"), 401, "unauthorized"),
        (
            post("npm.example.org", &[b'x'; 1025], false),
            413,
            "rejected",
        ),
        // The router tests' handler says nothing of what it did.
        (get("npm.example.org", "/x"), 501, "unknown"),
    ];
    for (raw, status, _) in &cases {
        assert_eq!(send(address, raw).await.status, *status);
    }
    let lines = access_lines(&captured, cases.len()).await;
    assert_eq!(lines.len(), cases.len(), "{lines:#?}");
    let results: Vec<&str> = lines.iter().map(|line| result(line)).collect();
    let wanted: Vec<&str> = cases.iter().map(|(_, _, result)| *result).collect();
    assert_eq!(results, wanted, "{lines:#?}");
}

#[tokio::test]
async fn a_client_leaving_before_the_head_still_gets_a_line_and_a_point() {
    let (captured, _logging) = capture();
    let (gate, mut waiting, _open) = gate();
    let server = start_with(Listener::new(local()), caches(), gate).await;
    let address = server.addresses().await[0];
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(&get("npm.example.org", "/left"))
        .await
        .unwrap();
    waiting.recv().await.unwrap();
    drop(stream);
    let lines = access_lines(&captured, 1).await;
    assert_eq!(lines.len(), 1, "{lines:#?}");
    let line = &lines[0];
    for field in [
        "\"path\":\"/left\"",
        "\"result\":\"client_gone\"",
        "\"complete\":false",
        "\"bytes\":0",
        "\"cache\":\"npm\"",
    ] {
        assert!(line.contains(field), "{field} missing from {line}");
    }
    assert!(!line.contains("\"status\""), "no status was sent: {line}");
    assert!(
        !line.contains("ttfb_ms"),
        "no response head was ready: {line}"
    );
    let metrics = send(server.admin_address(), &get("localhost", "/metrics")).await;
    let point = metrics
        .body
        .lines()
        .find(|l| {
            l.starts_with("http_server_request_duration_seconds_count")
                && l.contains("error_type=\"client_gone\"")
        })
        .unwrap_or_else(|| panic!("no point for the request: {}", metrics.body));
    assert!(point.ends_with(" 1"), "{point}");
}

/// Streams `one,two` with its `Content-Length`; `/stall` sends `one,` and then nothing more.
#[derive(Debug)]
struct OneTwoHandler;

/// `one,`, then `two` unless it stalls.
struct OneTwo {
    sent: usize,
    stall: bool,
}

impl cachedaddy_api::Stream for OneTwo {
    type Item = std::io::Result<Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.sent += 1;
        match (self.sent, self.stall) {
            (1, _) => std::task::Poll::Ready(Some(Ok(Bytes::from_static(b"one,")))),
            (_, true) => std::task::Poll::Pending,
            (2, false) => std::task::Poll::Ready(Some(Ok(Bytes::from_static(b"two")))),
            _ => std::task::Poll::Ready(None),
        }
    }
}

impl Handler for OneTwoHandler {
    fn serve(
        &self,
        _: Arc<Route>,
        request: Request,
        _: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        let stall = request.path == "/stall";
        Box::pin(async move {
            let body = cachedaddy_api::ByteStream::new(OneTwo { sent: 0, stall });
            let mut response = Response::new(Body::stream(body));
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(7u64));
            Ok(response)
        })
    }
}

#[tokio::test]
async fn a_streamed_body_sent_whole_is_complete_on_http1_and_http2() {
    let (captured, _logging) = capture();
    let server = start_with(Listener::new(local()), caches(), Arc::new(OneTwoHandler)).await;
    let address = server.addresses().await[0];

    // HTTP/1.1, keep-alive: the connection stays open after the body.
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("/whole")
        .header("host", "npm.example.org")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let body = sender.send_request(request).await.unwrap().into_body();
    assert_eq!(&body.collect().await.unwrap().to_bytes()[..], b"one,two");
    assert_eq!(access_lines(&captured, 1).await.len(), 1);

    // HTTP/2.
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("http://npm.example.org/whole")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let body = sender.send_request(request).await.unwrap().into_body();
    assert_eq!(&body.collect().await.unwrap().to_bytes()[..], b"one,two");
    assert_eq!(access_lines(&captured, 2).await.len(), 2);

    // A client leaving part way through the body.
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(&get("npm.example.org", "/stall"))
        .await
        .unwrap();
    let mut read = Vec::new();
    while !read.ends_with(b"one,") {
        let mut buffer = [0u8; 1024];
        let n = stream.read(&mut buffer).await.unwrap();
        assert!(n > 0, "closed early: {read:?}");
        read.extend_from_slice(&buffer[..n]);
    }
    drop(stream);

    let lines = access_lines(&captured, 3).await;
    assert_eq!(lines.len(), 3, "{lines:#?}");
    for (line, (complete, bytes)) in lines.iter().zip([(true, 7), (true, 7), (false, 4)]) {
        assert!(
            line.contains(&format!("\"complete\":{complete}"))
                && line.contains(&format!("\"bytes\":{bytes}")),
            "{line}"
        );
    }
}

/// Sends `one,` at once and `two` after [`SLOW_GAP`].
#[derive(Debug)]
struct SlowTail;

/// How long [`SlowTail`]'s body waits between its two chunks.
const SLOW_GAP: Duration = Duration::from_millis(200);

impl Handler for SlowTail {
    fn serve(&self, _: Arc<Route>, _: Request, _: Plan) -> BoxFuture<'static, Result<Response>> {
        Box::pin(async move {
            let body = crate::fetch::stream::unfold(0_u8, |sent| async move {
                match sent {
                    0 => Some((Ok(Bytes::from_static(b"one,")), 1)),
                    1 => {
                        tokio::time::sleep(SLOW_GAP).await;
                        Some((Ok(Bytes::from_static(b"two")), 2))
                    }
                    _ => None,
                }
            });
            let mut response = Response::new(Body::stream(body));
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(7u64));
            Ok(response)
        })
    }
}

/// A number field of an access line.
fn number(line: &str, name: &str) -> Option<f64> {
    let line: serde_json::Value = serde_json::from_str(line).unwrap();
    line["fields"][name].as_f64()
}

#[tokio::test]
async fn the_access_line_times_the_response_head_apart_from_the_body() {
    let (captured, _logging) = capture();
    let server = start_with(Listener::new(local()), caches(), Arc::new(SlowTail)).await;
    let address = server.addresses().await[0];
    let reply = send(address, &get("npm.example.org", "/slow")).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, "one,two");
    let lines = access_lines(&captured, 1).await;
    assert_eq!(lines.len(), 1, "{lines:#?}");
    let line = &lines[0];
    let ttfb = number(line, "ttfb_ms").unwrap_or_else(|| panic!("no ttfb_ms in {line}"));
    let duration = number(line, "duration_ms").unwrap();
    assert!(ttfb >= 0.0 && ttfb <= duration, "{line}");
    // The head was ready before the body's slow tail, which only the duration includes.
    let gap = SLOW_GAP.as_secs_f64() * 1000.0;
    assert!(duration - ttfb >= gap * 0.9, "{line}");
    assert!(ttfb < gap, "{line}");
}

#[tokio::test]
async fn every_request_gets_one_access_line() {
    let captured = Captured::default();
    let writer = captured.clone();
    // With exactly one dispatcher registered, tracing-core computes a new callsite's interest
    // from the default of whichever thread reaches it first, and caches it for every thread: a
    // parallel test reaching the access line first, with no subscriber, would disable it here
    // too. A second dispatcher, kept alive for the test, makes it ask every dispatcher instead.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    // A current-thread runtime: the server's tasks run on this thread, under this subscriber.
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let (_server, address) = start(Listener::new(local())).await;
    let request = with_headers(
        "npm.example.org",
        "/lodash?token=secret",
        "traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\r\n",
    );
    let reply = send(address, &request).await;
    assert_eq!(reply.status, 501);
    let mut line = String::new();
    for _ in 0..50 {
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        if let Some(found) = text
            .lines()
            .find(|l| l.contains("\"target\":\"cachedaddy::access\""))
        {
            line = found.to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for field in [
        "\"method\":\"GET\"",
        "\"host\":\"npm.example.org\"",
        "\"path\":\"/lodash\"",
        "\"status\":501",
        &format!("\"bytes\":{}", reply.body.len()),
        "\"complete\":true",
        "\"duration_ms\":",
        "\"ttfb_ms\":",
        "\"cache\":\"npm\"",
        "\"client\":\"127.0.0.1\"",
        "\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\"",
    ] {
        assert!(line.contains(field), "{field} missing from {line:?}");
    }
    assert!(
        !line.contains("secret"),
        "the query string was logged: {line}"
    );
}
