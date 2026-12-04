//! What a put sends, seen by a fake S3 in the test's own process (plain HTTP on a local socket;
//! no real S3 needed). The core hashed the body before the put, so the store must not hash it
//! again: a single `PutObject` is signed with the blob's digest as its payload hash, and the fake
//! checks the body against that hash as S3 does. A multipart upload over plain HTTP signs each
//! part by its own hash, which is what keeps it from being changed on the way. A single put is
//! conditional (`If-None-Match: *`) and asks nothing first; a service that does not take the
//! condition gets `HeadObject` then an unconditional `PutObject`. A multipart put sends up to
//! `upload_parts` parts at once while `upload_memory` has room for them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    /// `If-None-Match`, if sent.
    if_none_match: Option<String>,
}

/// The fake's state: what it received and the objects its `PutObject`s created (target to size).
#[derive(Default)]
struct State {
    seen: Vec<Seen>,
    objects: HashMap<String, usize>,
    /// Whether `PutObject` takes `If-None-Match` (else it answers 501, as a service without
    /// conditional writes does).
    conditional: bool,
    /// How long an `UploadPart` takes to answer once its body is in.
    part_delay: Duration,
    /// `UploadPart`s being answered now, and the most at once.
    parts_in_flight: usize,
    most_parts_in_flight: usize,
}

/// A fake S3 endpoint: `HeadObject` answers with the size of an object a `PutObject` created,
/// else 404; `PutObject` with `If-None-Match: *` answers 412 when its key is taken (or 501 when
/// the fake does not take the condition); `PutObject` and `UploadPart` check their body against
/// `x-amz-content-sha256` (unless `UNSIGNED-PAYLOAD`) and answer 400 `XAmzContentSHA256Mismatch`
/// when it differs, as S3 does; `CreateMultipartUpload` and `CompleteMultipartUpload` answer what
/// `object_store` reads. Each request on a connection of its own (`Connection: close`).
struct FakeS3 {
    endpoint: String,
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    async fn start() -> Self {
        Self::with_conditional(true).await
    }

    async fn with_conditional(conditional: bool) -> Self {
        Self::with_state(State {
            conditional,
            ..State::default()
        })
        .await
    }

    async fn with_part_delay(part_delay: Duration) -> Self {
        Self::with_state(State {
            conditional: true,
            part_delay,
            ..State::default()
        })
        .await
    }

    async fn with_state(state: State) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(state));
        tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(serve(stream, Arc::clone(&state)));
                }
            }
        });
        Self { endpoint, state }
    }

    fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }

    /// Each request since the last call as `METHOD` plus ` if-none-match` when it carried one.
    fn take(&self) -> Vec<String> {
        let seen = std::mem::take(&mut self.state.lock().unwrap().seen);
        seen.into_iter()
            .map(|seen| match seen.if_none_match {
                Some(value) => format!("{} if-none-match {value}", seen.method),
                None => seen.method,
            })
            .collect()
    }

    /// The most `UploadPart`s answered at once since the last call.
    fn most_parts_in_flight(&self) -> usize {
        std::mem::take(&mut self.state.lock().unwrap().most_parts_in_flight)
    }

    fn store(&self) -> S3BlobStore {
        self.store_with(|_| {})
    }

    /// A store with parts of 5 MiB, and what `change` makes of the rest of its configuration.
    fn store_with(&self, change: impl FnOnce(&mut Config)) -> S3BlobStore {
        let mut config = Config::new("cache");
        config.endpoint = Some(self.endpoint.clone());
        config.region = Some("us-east-1".to_owned());
        config.access_key_id = Some(Secret::new("AKIDEXAMPLE"));
        config.secret_access_key = Some(Secret::new("secret"));
        config.part_size = ByteSize(MIN_PART_SIZE);
        change(&mut config);
        S3BlobStore::open(&config).unwrap()
    }
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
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
    let if_none_match = headers.get("if-none-match").cloned();
    let delay = state.lock().unwrap().part_delay;
    if method == "PUT" && target.contains("partNumber=") && !delay.is_zero() {
        {
            let mut state = state.lock().unwrap();
            state.parts_in_flight += 1;
            state.most_parts_in_flight = state.most_parts_in_flight.max(state.parts_in_flight);
        }
        tokio::time::sleep(delay).await;
        state.lock().unwrap().parts_in_flight -= 1;
    }
    let response = answer(
        &mut state.lock().unwrap(),
        Seen {
            method,
            target,
            payload_hash,
            body_hash,
            if_none_match,
        },
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The fake's answer to `seen`, a request with a body of `length` bytes, recorded in `state`.
fn answer(state: &mut State, seen: Seen, length: usize) -> String {
    let stored = state.objects.get(&seen.target).copied();
    let (status, answer) = match seen.method.as_str() {
        "HEAD" => match stored {
            Some(size) => {
                state.seen.push(seen);
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: \"e\"\r\nLast-Modified: Thu, 03 Dec 2026 10:00:00 GMT\r\nConnection: close\r\n\r\n"
                );
            }
            None => ("404 Not Found", String::new()),
        },
        "PUT" if seen.if_none_match.is_some() && !state.conditional => (
            "501 Not Implemented",
            "<Error><Code>NotImplemented</Code><Message>A header you provided implies functionality that is not implemented</Message></Error>".to_owned(),
        ),
        "PUT" if seen.if_none_match.as_deref() == Some("*") && stored.is_some() => (
            "412 Precondition Failed",
            "<Error><Code>PreconditionFailed</Code><Message>At least one of the pre-conditions you specified did not hold</Message></Error>".to_owned(),
        ),
        "PUT" if seen.payload_hash != "UNSIGNED-PAYLOAD" && seen.payload_hash != seen.body_hash => (
            "400 Bad Request",
            "<Error><Code>XAmzContentSHA256Mismatch</Code><Message>The provided 'x-amz-content-sha256' header does not match what was computed.</Message></Error>".to_owned(),
        ),
        "PUT" => {
            if !seen.target.contains('?') {
                state.objects.insert(seen.target.clone(), length);
            }
            ("200 OK", String::new())
        }
        "POST" if seen.target.contains("uploads") => (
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
    state.seen.push(seen);
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"e\"\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    )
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
    // `object_store` completes an upload unconditionally, so a multipart put asks first.
    assert_eq!(server.seen()[0].method, "HEAD");
}

/// A single put is one conditional `PutObject`, with no `HeadObject` before it; a put whose key
/// is taken (412) asks the size of what is there: the same is a no-op, another is refused.
#[tokio::test]
async fn a_single_put_is_conditional_and_asks_nothing_first() {
    let server = FakeS3::start().await;
    let store = server.store();
    let object = data(100_000, 3);
    let digest = sha256(&object);
    let size = object.len() as u64;

    store
        .put(digest, size, body_of(&object, 16 * 1024))
        .await
        .unwrap();
    assert_eq!(server.take(), ["PUT if-none-match *"]);

    store
        .put(digest, size, body_of(&object, 16 * 1024))
        .await
        .unwrap();
    assert_eq!(server.take(), ["PUT if-none-match *", "HEAD"]);

    let shorter = &object[..1000];
    let refused = store.put(digest, 1000, body_of(shorter, 512)).await;
    assert!(
        matches!(&refused, Err(Error::Invalid(message)) if message.contains("is stored with 100000 bytes, not 1000")),
        "{refused:?}"
    );
}

/// A service that does not take `If-None-Match` (501 `NotImplemented`) gets the put again without
/// it, after a `HeadObject`; every later put asks first and goes unconditional.
#[tokio::test]
async fn a_service_without_conditional_puts_gets_head_then_put() {
    let server = FakeS3::with_conditional(false).await;
    let store = server.store();
    let first = data(50_000, 4);
    let second = data(60_000, 5);

    store
        .put(
            sha256(&first),
            first.len() as u64,
            body_of(&first, 16 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(server.take(), ["PUT if-none-match *", "HEAD", "PUT"]);

    store
        .put(
            sha256(&second),
            second.len() as u64,
            body_of(&second, 16 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(server.take(), ["HEAD", "PUT"]);

    store
        .put(
            sha256(&first),
            first.len() as u64,
            body_of(&first, 16 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(server.take(), ["HEAD"]);
}

/// A multipart put sends up to `upload_parts` parts at once (4 by default) while `upload_memory`
/// has room for them, and one at a time when it has room for two parts only. (Whole parts here:
/// an object's last, shorter part goes as the upload finishes, in the memory of the part that was
/// filling, one more in flight.)
#[tokio::test]
async fn a_multipart_put_sends_parts_at_once_while_the_memory_has_room() {
    let server = FakeS3::with_part_delay(Duration::from_millis(300)).await;
    let part = usize::try_from(MIN_PART_SIZE).unwrap();
    let object = data(6 * part, 6);
    server
        .store()
        .put(
            sha256(&object),
            object.len() as u64,
            body_of(&object, 64 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(server.most_parts_in_flight(), 4);

    let other = data(3 * part, 7);
    server
        .store_with(|config| config.upload_memory = ByteSize(2 * MIN_PART_SIZE))
        .put(
            sha256(&other),
            other.len() as u64,
            body_of(&other, 64 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(server.most_parts_in_flight(), 1);
}
