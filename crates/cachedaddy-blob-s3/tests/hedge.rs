//! Hedged reads (`hedge_after`), seen from an S3 endpoint in the test's process whose first
//! request is answered late: a late `GetObject` is sent once more and the early answer is read,
//! answers in time are not hedged, other requests never are, and without `hedge_after` nothing
//! is.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cachedaddy_api::{BlobStore as _, ByteRange, HumanDuration, Secret};
use cachedaddy_blob_s3::{Config, S3BlobStore};
use cachedaddy_conformance::support::{read_all, sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// The body of every `GetObject`.
const BODY_SIZE: usize = 64 * 1024;

/// How late the endpoint answers its first request.
const LATE: Duration = Duration::from_secs(2);

/// An S3 endpoint, on a thread and runtime of its own, that answers its first request `LATE`
/// and every other at once, counting them.
struct Endpoint {
    address: String,
    requests: Arc<AtomicUsize>,
}

impl Endpoint {
    fn start() -> Self {
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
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
                    tokio::spawn(serve(stream, Arc::clone(&counted)));
                }
            });
        });
        Self {
            address: rx.recv().unwrap(),
            requests,
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn store(&self, hedge_after: Option<Duration>) -> S3BlobStore {
        let mut config = Config::new("cache");
        config.endpoint = Some(format!("http://{}", self.address));
        config.region = Some("us-east-1".to_owned());
        config.access_key_id = Some(Secret::new("AKIDEXAMPLE"));
        config.secret_access_key = Some(Secret::new("secret"));
        config.hedge_after = hedge_after.map(HumanDuration);
        S3BlobStore::open(&config).unwrap()
    }
}

async fn serve(mut stream: TcpStream, requests: Arc<AtomicUsize>) {
    let body = vec![b'x'; BODY_SIZE];
    loop {
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        if requests.fetch_add(1, Ordering::SeqCst) == 0 {
            tokio::time::sleep(LATE).await;
        }
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {BODY_SIZE}\r\nETag: \"e\"\r\nLast-Modified: Thu, 03 Dec 2026 10:00:00 GMT\r\n\r\n"
        );
        let body: &[u8] = if head.starts_with(b"HEAD ") {
            &[]
        } else {
            &body
        };
        if stream.write_all(answer.as_bytes()).await.is_err()
            || stream.write_all(body).await.is_err()
        {
            return;
        }
    }
}

async fn get(store: &S3BlobStore) -> usize {
    let body = store
        .get(sha256(b"an object"), ByteRange::FULL)
        .await
        .unwrap();
    read_all(body).await.unwrap().len()
}

#[tokio::test]
async fn a_late_answer_is_hedged_and_the_early_one_read() {
    let endpoint = Endpoint::start();
    let store = endpoint.store(Some(Duration::from_millis(100)));
    let started = Instant::now();
    assert_eq!(get(&store).await, BODY_SIZE);
    assert!(
        started.elapsed() < LATE / 2,
        "the read waited {:?} for the late answer",
        started.elapsed()
    );
    assert_eq!(endpoint.requests(), 2);
}

#[tokio::test]
async fn answers_in_time_are_not_hedged() {
    let endpoint = Endpoint::start();
    let store = endpoint.store(Some(Duration::from_secs(10)));
    for _ in 0..10 {
        assert_eq!(get(&store).await, BODY_SIZE);
    }
    assert_eq!(endpoint.requests(), 10);
}

#[tokio::test]
async fn only_reads_are_hedged() {
    let endpoint = Endpoint::start();
    let store = endpoint.store(Some(Duration::from_millis(100)));
    let started = Instant::now();
    assert_eq!(
        store.head(sha256(b"an object")).await.unwrap(),
        Some(BODY_SIZE as u64)
    );
    assert!(started.elapsed() >= LATE);
    assert_eq!(endpoint.requests(), 1, "a HeadObject is not sent twice");
}

#[tokio::test]
async fn without_hedge_after_a_late_answer_is_waited_for() {
    let endpoint = Endpoint::start();
    let store = endpoint.store(None);
    let started = Instant::now();
    assert_eq!(get(&store).await, BODY_SIZE);
    assert!(started.elapsed() >= LATE);
    assert_eq!(endpoint.requests(), 1);
}
