//! The plain HTTP/1 path: what clients see on the wire, and what it hands to hyper.

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{BoxFuture, ByteStream, Stream};
use http_body_util::BodyExt as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::super::{Certificates, Conn, Running, Service, Settings};
use super::{Framing, Parsed, declared_length, encode_head, frame, parse, read_after};
use crate::body::{Body, RequestBody};
use crate::handler::Response;
use crate::settings;

/// What the test service saw of each request: method, target, version, its body.
type Seen = Arc<Mutex<Vec<(String, String, String, Vec<u8>)>>>;

/// Answers by path: `/file` the test file whole, `/span` bytes 10..20 of it, `/stream` three
/// chunks without a length, `/broken` a chunk then an error with a length of 100, `/close` with
/// `connection: close`; anything else `ok`. Records every request.
struct Paths {
    file: Arc<std::fs::File>,
    seen: Seen,
}

impl Service for Paths {
    fn call(&self, _: &Conn, request: http::Request<RequestBody>) -> BoxFuture<'static, Response> {
        let file = Arc::clone(&self.file);
        let seen = Arc::clone(&self.seen);
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let body = body
                .collect()
                .await
                .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
            seen.lock().unwrap().push((
                parts.method.to_string(),
                parts.uri.to_string(),
                format!("{:?}", parts.version),
                body.to_vec(),
            ));
            let len = file.metadata().unwrap().len();
            let mut response = match parts.uri.path() {
                "/file" => {
                    let mut response = http::Response::new(Body::file(file, 0, len, Box::new(())));
                    response
                        .headers_mut()
                        .insert(http::header::CONTENT_LENGTH, len.into());
                    response
                }
                "/span" => http::Response::new(Body::file(file, 10, 10, Box::new(()))),
                "/stream" => http::Response::new(Body::stream(chunks(vec![
                    Ok("one"),
                    Ok("two"),
                    Ok("three"),
                ]))),
                "/broken" => {
                    let mut response = http::Response::new(Body::stream(chunks(vec![
                        Ok("partial"),
                        Err("bad digest"),
                    ])));
                    response
                        .headers_mut()
                        .insert(http::header::CONTENT_LENGTH, 100.into());
                    response
                }
                "/close" => {
                    let mut response = http::Response::new(Body::full("bye"));
                    response
                        .headers_mut()
                        .insert(http::header::CONNECTION, "close".parse().unwrap());
                    response
                }
                _ => http::Response::new(Body::full("ok")),
            };
            response
                .headers_mut()
                .insert("x-test", "yes".parse().unwrap());
            response
        })
    }
}

struct Chunks(std::collections::VecDeque<Result<&'static str, &'static str>>);

impl Stream for Chunks {
    type Item = std::io::Result<Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.pop_front().map(|item| {
            item.map(|text| Bytes::from_static(text.as_bytes()))
                .map_err(std::io::Error::other)
        }))
    }
}

fn chunks(items: Vec<Result<&'static str, &'static str>>) -> ByteStream {
    ByteStream::new(Chunks(items.into()))
}

/// The test file's bytes.
fn contents() -> Vec<u8> {
    (0..3_000_000u32).map(|i| (i % 251) as u8).collect()
}

fn start() -> (Running, Seen) {
    start_timed(Duration::from_millis(500), None)
}

/// [`start`], with this header timeout and, if given, idle timeout.
fn start_timed(header: Duration, idle: Option<Duration>) -> (Running, Seen) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&contents()).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let mut config = settings::Listener::new(address);
    config.max_header_size = cachedaddy_api::ByteSize(8 * 1024);
    config.header_timeout = cachedaddy_api::HumanDuration(header);
    if let Some(idle) = idle {
        config.idle_timeout = cachedaddy_api::HumanDuration(idle);
    }
    let settings = Settings::client(
        &config,
        &Certificates::new(),
        &crate::route::RouteTable::default(),
    )
    .unwrap();
    let seen = Seen::default();
    let running = Running::start(
        tokio::net::TcpListener::from_std(listener).unwrap(),
        address,
        16,
        settings,
        Arc::new(Paths {
            file: Arc::new(file),
            seen: Arc::clone(&seen),
        }),
        None,
    )
    .unwrap();
    (running, seen)
}

/// Sends `requests` on one connection and reads until the server closes it or `wait` passes
/// without a byte.
async fn exchange(server: &Running, requests: &[u8], wait: Duration) -> (Vec<u8>, bool) {
    let mut stream = TcpStream::connect(server.local).await.unwrap();
    stream.write_all(requests).await.unwrap();
    let mut got = Vec::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        match tokio::time::timeout(wait, stream.read(&mut chunk)).await {
            Err(_) => return (got, false),
            Ok(Ok(0) | Err(_)) => return (got, true),
            Ok(Ok(read)) => got.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Splits responses: each head (lowercased) and its body, by `content-length` or chunked
/// framing; a final response without either takes the rest.
fn responses(mut bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut all = Vec::new();
    while !bytes.is_empty() {
        let end = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a response head")
            + 4;
        let head = String::from_utf8(bytes[..end].to_vec())
            .unwrap()
            .to_ascii_lowercase();
        bytes = &bytes[end..];
        let field = |name: &str| {
            head.lines()
                .find_map(|line| line.strip_prefix(&format!("{name}: ")).map(str::to_owned))
        };
        let body = if head.starts_with("http/1.1 304") || head.contains("x-head: yes") {
            Vec::new()
        } else if let Some(len) = field("content-length") {
            let len: usize = len.parse().unwrap();
            let len = len.min(bytes.len());
            let body = bytes[..len].to_vec();
            bytes = &bytes[len..];
            body
        } else if field("transfer-encoding").as_deref() == Some("chunked") {
            let mut body = Vec::new();
            loop {
                let line = bytes.windows(2).position(|w| w == b"\r\n").unwrap();
                let size = usize::from_str_radix(std::str::from_utf8(&bytes[..line]).unwrap(), 16)
                    .unwrap();
                bytes = &bytes[line + 2..];
                if size == 0 {
                    bytes = &bytes[2..];
                    break;
                }
                body.extend_from_slice(&bytes[..size]);
                bytes = &bytes[size + 2..];
            }
            body
        } else {
            std::mem::take(&mut bytes).to_vec()
        };
        all.push((head, body));
    }
    all
}

const SHORT: Duration = Duration::from_millis(300);

#[tokio::test]
async fn keep_alive_requests_are_answered_in_order_with_their_bodies() {
    let (server, seen) = start();
    let (got, closed) = exchange(
        &server,
        b"GET /file HTTP/1.1\r\nhost: t\r\n\r\nGET /span HTTP/1.1\r\nhost: t\r\n\r\n\
          GET /stream HTTP/1.1\r\nhost: t\r\n\r\nGET /other?q=1 HTTP/1.1\r\nhost: t\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(!closed, "kept alive");
    let all = responses(&got);
    assert_eq!(all.len(), 4, "{all:?}");
    let file = contents();
    for (head, _) in &all {
        assert!(head.starts_with("http/1.1 200 ok\r\n"), "{head}");
        assert!(head.contains("\r\ndate: "), "{head}");
        assert!(head.contains("\r\nx-test: yes\r\n"), "{head}");
        assert!(!head.contains("connection: close"), "{head}");
    }
    assert!(
        all[0]
            .0
            .contains(&format!("content-length: {}\r\n", file.len()))
    );
    assert_eq!(all[0].1, file, "the file whole");
    assert!(all[1].0.contains("content-length: 10\r\n"), "{}", all[1].0);
    assert_eq!(all[1].1, file[10..20]);
    assert!(all[2].0.contains("transfer-encoding: chunked\r\n"));
    assert_eq!(all[2].1, b"onetwothree");
    assert_eq!(all[3].1, b"ok");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[3].0, "GET");
    assert_eq!(seen[3].1, "/other?q=1");
    assert_eq!(seen[3].2, "HTTP/1.1");
}

#[tokio::test]
async fn head_answers_carry_no_body() {
    let (server, _) = start();
    let (got, closed) = exchange(
        &server,
        b"HEAD /other HTTP/1.1\r\nhost: t\r\n\r\nGET /other HTTP/1.1\r\nhost: t\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(!closed);
    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
    // The HEAD's head, then the GET's whole answer: no body between them.
    let second = text.find("http/1.1 200 ok").and_then(|first| {
        text[first + 1..]
            .find("http/1.1 200 ok")
            .map(|at| at + first + 1)
    });
    let second = second.expect("two answers");
    assert!(text[..second].ends_with("\r\n\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nok"), "{text}");
}

#[tokio::test]
async fn http_1_0_is_answered_in_kind_and_closed() {
    let (server, _) = start();
    let (got, closed) = exchange(&server, b"GET /stream HTTP/1.0\r\n\r\n", SHORT).await;
    assert!(closed, "an HTTP/1.0 client without keep-alive");
    let text = String::from_utf8_lossy(&got);
    assert!(text.starts_with("HTTP/1.0 200 OK\r\n"), "{text}");
    assert!(
        !text.contains("chunked"),
        "HTTP/1.0 knows no chunks: {text}"
    );
    assert!(text.ends_with("\r\n\r\nonetwothree"), "{text}");

    let (got, closed) = exchange(
        &server,
        b"GET /other HTTP/1.0\r\nconnection: keep-alive\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(!closed, "kept alive when asked");
    let text = String::from_utf8_lossy(&got);
    assert!(text.contains("\r\nconnection: keep-alive\r\n"), "{text}");
}

#[tokio::test]
async fn close_from_either_side_ends_the_connection() {
    let (server, _) = start();
    let (got, closed) = exchange(
        &server,
        b"GET /other HTTP/1.1\r\nconnection: close\r\n\r\nGET /other HTTP/1.1\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(closed);
    let all = responses(&got);
    assert_eq!(all.len(), 1, "nothing after a close: {all:?}");
    assert!(all[0].0.contains("\r\nconnection: close\r\n"));

    let (got, closed) = exchange(
        &server,
        b"GET /close HTTP/1.1\r\n\r\nGET /other HTTP/1.1\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(closed);
    assert_eq!(responses(&got).len(), 1);
}

#[tokio::test]
async fn a_body_that_fails_is_cut_short() {
    let (server, _) = start();
    let (got, closed) = exchange(
        &server,
        b"GET /broken HTTP/1.1\r\n\r\nGET /other HTTP/1.1\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(closed, "the connection is dropped");
    let all = responses(&got);
    assert_eq!(all.len(), 1);
    assert!(all[0].0.contains("content-length: 100\r\n"));
    assert_eq!(
        all[0].1, b"partial",
        "the head and what came before the error, no more"
    );
}

#[tokio::test]
async fn requests_with_a_body_go_to_hyper_after_those_served_here() {
    let (server, seen) = start();
    let (got, closed) = exchange(
        &server,
        b"GET /other HTTP/1.1\r\nhost: t\r\n\r\n\
          POST /other HTTP/1.1\r\nhost: t\r\ncontent-length: 5\r\n\r\nhello\
          GET /span HTTP/1.1\r\nhost: t\r\n\r\n",
        SHORT,
    )
    .await;
    assert!(!closed);
    let all = responses(&got);
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(all[2].1, contents()[10..20]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1].0, "POST");
    assert_eq!(seen[1].3, b"hello", "hyper read the body");
}

#[tokio::test]
async fn heads_this_path_refuses_get_hyper_s_answers() {
    let (server, _) = start();
    // Too large for `max_header_size`: hyper's 431.
    let mut big = b"GET /other HTTP/1.1\r\nx-big: ".to_vec();
    big.extend(std::iter::repeat_n(b'a', 10 * 1024));
    big.extend_from_slice(b"\r\n\r\n");
    let (got, _) = exchange(&server, &big, SHORT).await;
    let text = String::from_utf8_lossy(&got);
    assert!(text.starts_with("HTTP/1.1 431 "), "{text}");
    // Malformed: hyper's 400.
    let (got, _) = exchange(&server, b"GET / HTTP/9.9\r\n\r\n", SHORT).await;
    let text = String::from_utf8_lossy(&got);
    assert!(text.starts_with("HTTP/1.1 400 "), "{text}");
}

#[tokio::test]
async fn an_idle_keep_alive_connection_lives_the_header_timeout() {
    let (server, _) = start();
    let started = std::time::Instant::now();
    // Kept alive after its answer, then closed once 500 ms pass without a request.
    let (got, closed) = exchange(
        &server,
        b"GET /other HTTP/1.1\r\n\r\n",
        Duration::from_secs(5),
    )
    .await;
    assert!(closed, "closed by the server");
    assert_eq!(responses(&got).len(), 1);
    let lived = started.elapsed();
    assert!(
        lived >= Duration::from_millis(400) && lived < Duration::from_secs(3),
        "lived {lived:?}"
    );
}

#[test]
fn only_bodiless_get_and_head_are_taken() {
    let taken = |head: &str| matches!(parse(head.as_bytes()), Parsed::Head(..));
    assert!(taken("GET / HTTP/1.1\r\nhost: t\r\n\r\n"));
    assert!(taken("HEAD / HTTP/1.0\r\n\r\n"));
    assert!(taken("GET / HTTP/1.1\r\ncontent-length: 0\r\n\r\n"));
    for refused in [
        "POST / HTTP/1.1\r\n\r\n",
        "PUT / HTTP/1.1\r\n\r\n",
        "GET / HTTP/1.1\r\ncontent-length: 1\r\n\r\n",
        "GET / HTTP/1.1\r\ncontent-length: 0\r\ncontent-length: 0\r\n\r\n",
        "GET / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n",
        "GET / HTTP/1.1\r\nexpect: 100-continue\r\n\r\n",
        "GET / HTTP/1.1\r\nupgrade: h2c\r\n\r\n",
        "GET / HTTP/1.1\r\nbad header\r\n\r\n",
        "GET / HTTP/2.0\r\n\r\n",
    ] {
        assert!(!taken(refused), "{refused:?} is hyper's");
    }
    assert!(matches!(parse(b"GET / HTTP/1.1\r\nhost"), Parsed::Partial));
    let Parsed::Head(head, len) = parse(b"GET /x HTTP/1.1\r\nconnection: Close\r\n\r\nGET") else {
        panic!("a head");
    };
    assert_eq!(len, 38);
    assert!(!head.keep_alive, "close is a token, any case");
}

#[test]
fn a_parsed_head_keeps_its_target_and_fields_exactly() {
    let head = b"GET /a/b?c=d%20e HTTP/1.1\r\nHost: example.org\r\nX-Empty:\r\n\
                 Accept:  text/plain \r\nX-Text: caf\xc3\xa9\r\n\r\nGET /next";
    let Parsed::Head(head, len) = parse(head) else {
        panic!("a head");
    };
    assert_eq!(len, 95);
    assert_eq!(head.parts.uri, "/a/b?c=d%20e");
    let fields: Vec<(&str, &[u8])> = head
        .parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    assert_eq!(
        fields,
        [
            ("host", &b"example.org"[..]),
            ("x-empty", b""),
            ("accept", b"text/plain"),
            ("x-text", "caf\u{e9}".as_bytes()),
        ]
    );
}

#[test]
fn a_response_head_keeps_a_handlers_length_and_ends_with_its_date() {
    let head = |headers: &mut http::HeaderMap, framing, declared| {
        let dated = frame(headers, framing, declared, http::Version::HTTP_11, true);
        let head = encode_head(
            http::Version::HTTP_11,
            http::StatusCode::OK,
            headers,
            !dated,
        );
        String::from_utf8(head).unwrap()
    };
    let mut headers = http::HeaderMap::new();
    headers.insert("x-a", "1".parse().unwrap());
    headers.insert("content-length", "5".parse().unwrap());
    headers.insert("x-b", "2".parse().unwrap());
    let text = head(&mut headers, Framing::Length(5), Some(5));
    let (fields, date) = text.rsplit_once("date: ").expect("a date");
    assert_eq!(
        fields,
        "HTTP/1.1 200 OK\r\nx-a: 1\r\ncontent-length: 5\r\nx-b: 2\r\n"
    );
    let date = date.strip_suffix("\r\n\r\n").unwrap();
    let date = httpdate::parse_http_date(date).unwrap();
    let off = date
        .duration_since(std::time::SystemTime::now())
        .unwrap_or_else(|e| e.duration());
    assert!(off < Duration::from_secs(5), "{text}");

    // A length the body makes is written, and a handler's own date kept, not doubled.
    let mut headers = http::HeaderMap::new();
    headers.insert("date", "Tue, 01 Dec 2026 00:00:00 GMT".parse().unwrap());
    assert_eq!(
        head(&mut headers, Framing::Length(7), None),
        "HTTP/1.1 200 OK\r\ndate: Tue, 01 Dec 2026 00:00:00 GMT\r\ncontent-length: 7\r\n\r\n"
    );

    // Only digits go out as the handler wrote them.
    let declared = |value: &str| declared_length(&value.parse().unwrap());
    assert_eq!(declared("5"), Some(5));
    assert_eq!(declared("05"), Some(5));
    for odd in ["+5", "", " 5", "5 ", "-0", "0x5"] {
        assert_eq!(declared(odd), None, "{odd:?}");
    }
}

/// Sends a request every `gap`, `count` times, on one connection, each answered before the next;
/// the connection, still open.
async fn steady(server: &Running, count: usize, gap: Duration) -> TcpStream {
    let mut stream = TcpStream::connect(server.local).await.unwrap();
    let mut got = Vec::new();
    let mut chunk = vec![0; 1 << 16];
    for n in 1..=count {
        stream
            .write_all(b"GET /other HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        while got.windows(9).filter(|w| *w == b"HTTP/1.1 ").count() < n {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("an answer")
                .unwrap();
            assert!(read > 0, "closed before request {n}");
            got.extend_from_slice(&chunk[..read]);
        }
        tokio::time::sleep(gap).await;
    }
    stream
}

/// Whether the server closes `stream` within `within`.
async fn closes_within(stream: &mut TcpStream, within: Duration) -> bool {
    let mut chunk = [0; 1024];
    matches!(
        tokio::time::timeout(within, stream.read(&mut chunk)).await,
        Ok(Ok(0) | Err(_))
    )
}

#[tokio::test]
async fn requests_that_keep_coming_keep_the_connection_past_a_header_timeout() {
    let (server, _) = start_timed(Duration::from_millis(300), None);
    // Eight requests over 1.2 s: four header timeouts, each request well within its own.
    let mut stream = steady(&server, 8, Duration::from_millis(150)).await;
    assert!(closes_within(&mut stream, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn bytes_that_keep_moving_keep_the_connection_past_an_idle_timeout() {
    let (server, _) = start_timed(Duration::from_secs(10), Some(Duration::from_millis(300)));
    let mut stream = steady(&server, 8, Duration::from_millis(150)).await;
    // Then idle: closed once the idle timeout passes, well before the header timeout.
    assert!(closes_within(&mut stream, Duration::from_secs(3)).await);
}

#[cfg(target_os = "linux")]
#[test]
fn a_small_span_the_page_cache_holds_is_read_onto_the_head() {
    // Beside the crate rather than in the temporary directory, which may be a tmpfs. Unnamed:
    // nothing is left behind.
    let mut file = tempfile::tempfile_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    file.write_all(&contents()[..100]).unwrap();
    let mut buffer = Vec::new();
    // tmpfs, for one, cannot read without waiting: nothing is taken there, and the file is sent
    // as before.
    let nowait = crate::file::cached(&file, &mut [0], 0).is_some();
    let read = read_after(b"head", &file, 10, 20, &mut buffer);
    assert_eq!(read.is_some(), nowait);
    if nowait {
        assert_eq!(read, Some(24));
        assert_eq!(&buffer[..4], b"head");
        assert_eq!(&buffer[4..24], &contents()[10..30]);
        // The buffer again, for a shorter head and span: exactly those, in front of what is left.
        assert_eq!(read_after(b"hd", &file, 50, 5, &mut buffer), Some(7));
        assert_eq!(&buffer[..2], b"hd");
        assert_eq!(&buffer[2..7], &contents()[50..55]);
        assert_eq!(buffer.len(), 24, "kept, not zeroed again");
    }
    // Past the end: a short read, so nothing is taken.
    assert_eq!(read_after(b"head", &file, 90, 20, &mut buffer), None);
}
