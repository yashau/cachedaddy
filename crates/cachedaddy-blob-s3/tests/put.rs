//! What a put sends, seen by a fake S3 in the test's own process (plain HTTP on a local socket;
//! no real S3 needed). The core hashed the body before the put, so the store must not hash it
//! again: a single `PutObject` is signed with the blob's digest as its payload hash, and the fake
//! checks the body against that hash as S3 does. A multipart upload over plain HTTP signs each
//! part by its own hash, which is what keeps it from being changed on the way.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cachedaddy_api::{BlobStore as _, ByteSize, Error, Secret};
use cachedaddy_blob_s3::{Config, MIN_PART_SIZE, S3BlobStore};
use cachedaddy_conformance::support::{body_of, data, sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// One request as the fake received it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    /// `x-amz-content-sha256`.
    payload_hash: String,
    /// The SHA-256 of the body, in hex.
    body_hash: String,
}

/// A fake S3 endpoint: `HeadObject` answers 404; `PutObject` and `UploadPart` check their body
/// against `x-amz-content-sha256` (unless `UNSIGNED-PAYLOAD`) and answer 400
/// `XAmzContentSHA256Mismatch` when it differs, as S3 does; `CreateMultipartUpload` and
/// `CompleteMultipartUpload` answer what `object_store` reads. Each request on a connection of its
/// own (`Connection: close`).
struct FakeS3 {
    endpoint: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeS3 {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let seen = Arc::clone(&seen);
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(serve(stream, Arc::clone(&seen)));
                }
            }
        });
        Self { endpoint, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn store(&self) -> S3BlobStore {
        let mut config = Config::new("cache");
        config.endpoint = Some(self.endpoint.clone());
        config.region = Some("us-east-1".to_owned());
        config.access_key_id = Some(Secret::new("AKIDEXAMPLE"));
        config.secret_access_key = Some(Secret::new("secret"));
        config.part_size = ByteSize(MIN_PART_SIZE);
        S3BlobStore::open(&config).unwrap()
    }
}

async fn serve(mut stream: TcpStream, seen: Arc<Mutex<Vec<Seen>>>) {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let mut lines = head.lines();
    let mut request = lines.next().unwrap_or_default().split(' ');
    let method = request.next().unwrap_or_default().to_owned();
    let target = request.next().unwrap_or_default().to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    let length: usize = headers
        .get("content-length")
        .map_or(0, |value| value.parse().unwrap());
    let mut body = vec![0; length];
    if stream.read_exact(&mut body).await.is_err() {
        return;
    }
    let payload_hash = headers
        .get("x-amz-content-sha256")
        .cloned()
        .unwrap_or_default();
    let body_hash = sha256(&body).to_string();
    seen.lock().unwrap().push(Seen {
        method: method.clone(),
        target: target.clone(),
        payload_hash: payload_hash.clone(),
        body_hash: body_hash.clone(),
    });
    let (status, answer) = match method.as_str() {
        "HEAD" => ("404 Not Found", String::new()),
        "PUT" if payload_hash != "UNSIGNED-PAYLOAD" && payload_hash != body_hash => (
            "400 Bad Request",
            "<Error><Code>XAmzContentSHA256Mismatch</Code><Message>The provided 'x-amz-content-sha256' header does not match what was computed.</Message></Error>".to_owned(),
        ),
        "PUT" => ("200 OK", String::new()),
        "POST" if target.contains("uploads") => (
            "200 OK",
            "<InitiateMultipartUploadResult><Bucket>cache</Bucket><Key>k</Key><UploadId>u1</UploadId></InitiateMultipartUploadResult>".to_owned(),
        ),
        "POST" => (
            "200 OK",
            "<CompleteMultipartUploadResult><ETag>\"whole-2\"</ETag></CompleteMultipartUploadResult>"
                .to_owned(),
        ),
        _ => ("204 No Content", String::new()),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"e\"\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// A single put is signed with the digest it was given, not with a hash of its body: a body
/// that does not hash to its digest goes out as it is, and S3 (the fake) refuses it, which the
/// store reports as `Invalid`. A matching body is stored on one `PutObject`.
#[tokio::test]
async fn a_single_put_is_signed_with_its_digest_and_checked_by_the_store() {
    let server = FakeS3::start().await;
    let store = server.store();
    let object = data(100_000, 1);
    let size = object.len() as u64;
    let claimed = sha256(b"another body");

    let refused = store.put(claimed, size, body_of(&object, 16 * 1024)).await;
    assert!(
        matches!(&refused, Err(Error::Invalid(message)) if message.contains("does not hash to its digest")),
        "{refused:?}"
    );
    let puts: Vec<Seen> = server
        .seen()
        .into_iter()
        .filter(|seen| seen.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 1, "one PutObject, not retried: {puts:#?}");
    assert_eq!(
        puts[0].payload_hash,
        claimed.to_string(),
        "signed with the digest given, not a hash of the body"
    );
    assert_eq!(puts[0].body_hash, sha256(&object).to_string());

    let digest = sha256(&object);
    store
        .put(digest, size, body_of(&object, 16 * 1024))
        .await
        .unwrap();
    let last = server.seen().pop().unwrap();
    assert_eq!(last.method, "PUT");
    assert!(
        last.target.ends_with(&digest.object_key()),
        "{}",
        last.target
    );
    assert_eq!(last.payload_hash, digest.to_string());
}

/// Over plain HTTP, every part of a multipart upload is signed by its own hash, so a part
/// changed on the way is refused; nothing is sent unsigned.
#[tokio::test]
async fn multipart_parts_over_plain_http_are_signed_by_their_hash() {
    let server = FakeS3::start().await;
    let store = server.store();
    let object = data((11 << 20) + 12_345, 2);
    let digest = sha256(&object);
    store
        .put(digest, object.len() as u64, body_of(&object, 64 * 1024))
        .await
        .unwrap();
    let parts: Vec<Seen> = server
        .seen()
        .into_iter()
        .filter(|seen| seen.method == "PUT")
        .collect();
    assert_eq!(parts.len(), 3, "{parts:#?}");
    for part in &parts {
        assert!(part.target.contains("partNumber="), "{part:?}");
        assert_eq!(part.payload_hash, part.body_hash, "{part:?}");
    }
}
