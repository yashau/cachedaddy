//! The S3 store against a slow server: a fake S3 in the test's own process that trickles a
//! `GetObject` body, or stalls in the middle of one. Tokio's clock is paused, so a minute of
//! trickling takes milliseconds; nothing here needs a real S3 server.
//!
//! A body that keeps arriving must stream through on its one request however long it takes (a
//! bound on the whole request cut every body slower than 30 s and resumed it on a new
//! connection); a body that stops arriving for longer than `read_timeout` is resumed, where it
//! stopped, with a ranged request.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cachedaddy_api::{BlobStore as _, ByteRange, HumanDuration, Secret};
use cachedaddy_blob_s3::{Config, S3BlobStore};
use cachedaddy_conformance::support::{data, read_all, sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// The object's size, sent in [`CHUNKS`] chunks.
const SIZE: usize = 64 * 1024;
const CHUNKS: usize = 64;

/// How the fake server sends a body.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// The pause before each chunk.
    every: Duration,
    /// A pause this long before the chunk at this index, on the first request only.
    stall: Option<(usize, Duration)>,
}

/// A fake S3 endpoint serving one object at any key: `GetObject` with or without a `Range`. Each
/// request is answered on a connection of its own (`Connection: close`) and recorded.
struct FakeS3 {
    endpoint: String,
    /// Each request's line and `Range` header, in arrival order.
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeS3 {
    async fn start(object: Vec<u8>, pace: Pace) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let object = Arc::new(object);
        tokio::spawn({
            let requests = Arc::clone(&requests);
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let first = requests.lock().unwrap().is_empty();
                    let pace = Pace {
                        stall: pace.stall.filter(|_| first),
                        ..pace
                    };
                    tokio::spawn(serve(
                        stream,
                        Arc::clone(&object),
                        pace,
                        Arc::clone(&requests),
                    ));
                }
            }
        });
        Self { endpoint, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn config(&self, read_timeout: Option<Duration>) -> Config {
        let mut config = Config::new("cache");
        config.endpoint = Some(self.endpoint.clone());
        config.region = Some("us-east-1".to_owned());
        config.access_key_id = Some(Secret::new("AKIDEXAMPLE"));
        config.secret_access_key = Some(Secret::new("secret"));
        if let Some(timeout) = read_timeout {
            config.read_timeout = HumanDuration(timeout);
        }
        config
    }
}

async fn serve(
    mut stream: TcpStream,
    object: Arc<Vec<u8>>,
    pace: Pace,
    requests: Arc<Mutex<Vec<String>>>,
) {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let line = head.lines().next().unwrap_or_default().to_owned();
    let range = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("range")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    requests
        .lock()
        .unwrap()
        .push(format!("{line} range={range:?}").trim().to_owned());
    // `bytes=<start>-` or `bytes=<start>-<end>`, the end inclusive.
    let (start, end) = range.strip_prefix("bytes=").map_or((0, object.len()), |r| {
        let (start, end) = r.split_once('-').unwrap();
        let end = if end.is_empty() {
            object.len()
        } else {
            end.parse::<usize>().unwrap() + 1
        };
        (start.parse().unwrap(), end)
    });
    let status = if range.is_empty() {
        "200 OK"
    } else {
        "206 Partial Content"
    };
    let mut answer = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"fixed\"\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\nConnection: close\r\n",
        end - start
    );
    if !range.is_empty() {
        let _ = write!(
            answer,
            "Content-Range: bytes {start}-{}/{}\r\n",
            end - 1,
            object.len()
        );
    }
    answer.push_str("\r\n");
    if stream.write_all(answer.as_bytes()).await.is_err() {
        return;
    }
    let chunk = SIZE / CHUNKS;
    for (index, at) in (start..end).step_by(chunk).enumerate() {
        if let Some((stall_at, pause)) = pace.stall
            && index == stall_at
        {
            tokio::time::sleep(pause).await;
        }
        tokio::time::sleep(pace.every).await;
        let piece = &object[at..(at + chunk).min(end)];
        if stream.write_all(piece).await.is_err() {
            // The client gave up on this body.
            return;
        }
    }
    let _ = stream.shutdown().await;
}

/// A body that takes 64 s (one chunk a second, far longer than any whole-request bound) streams
/// through on its one request.
#[tokio::test(start_paused = true)]
async fn a_slow_body_streams_through_on_one_request() {
    let object = data(SIZE, 1);
    let digest = sha256(&object);
    let server = FakeS3::start(
        object.clone(),
        Pace {
            every: Duration::from_secs(1),
            stall: None,
        },
    )
    .await;
    let store = S3BlobStore::open(&server.config(None)).unwrap();
    let started = tokio::time::Instant::now();
    let body = store.get(digest, ByteRange::FULL).await.unwrap();
    let read = read_all(body).await.unwrap();
    assert!(read == object, "the body came back different");
    assert!(
        started.elapsed() >= Duration::from_secs(64),
        "the body took {:?}, not a chunk a second",
        started.elapsed()
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert!(
        requests[0].starts_with("GET /cache/sha256/"),
        "{requests:#?}"
    );
}

/// A body that stops arriving for longer than `read_timeout` is resumed with a ranged request for
/// the rest, and the bytes come back whole.
#[tokio::test(start_paused = true)]
async fn a_stalled_body_is_resumed_after_the_read_timeout() {
    let object = data(SIZE, 2);
    let digest = sha256(&object);
    let server = FakeS3::start(
        object.clone(),
        Pace {
            every: Duration::from_millis(100),
            stall: Some((CHUNKS / 2, Duration::from_mins(10))),
        },
    )
    .await;
    let store = S3BlobStore::open(&server.config(Some(Duration::from_secs(5)))).unwrap();
    let started = tokio::time::Instant::now();
    let body = store.get(digest, ByteRange::FULL).await.unwrap();
    let read = read_all(body).await.unwrap();
    assert!(read == object, "the body came back different");
    assert!(
        started.elapsed() < Duration::from_mins(1),
        "the stalled body took {:?} to resume",
        started.elapsed()
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "{requests:#?}");
    let half = SIZE / 2;
    assert!(
        requests[1].contains(&format!("range=\"bytes={half}-{}\"", SIZE - 1)),
        "{requests:#?}"
    );
}
