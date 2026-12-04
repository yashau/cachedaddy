//! What uploads may take: the cap on what uploads in progress hold, room on the disk for a
//! body before it is spooled, and a gone upload's body read before its 404.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    BlobStore, BoxFuture, BoxStream, ByteRange, ByteSize, ByteStream, Digest, Result, Space,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_meta_redb::RedbMetadataStore;
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::{LIMIT, Write, bytes, record_query};
use crate::fetch::tests::Reply;
use crate::{InProcessCoordinator, UploadsCap};

impl Write {
    /// One whose uploads in progress may hold `cap`.
    async fn capped(cap: UploadsCap) -> Self {
        Self::built(true, Some(cap)).await
    }

    /// `cachedaddy.actions.reservations_refused` for `reason`.
    fn refused(&self, reason: &str) -> u64 {
        let label = format!("reason=\"{reason}\"");
        self.metrics
            .render()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("cachedaddy_actions_reservations_refused_total"))
            .filter(|line| line.contains(&label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }
}

#[tokio::test]
async fn a_reservation_is_refused_while_uploads_in_progress_hold_their_cap() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let w = Write::capped(UploadsCap {
        cache: Some(150),
        repository: Some(100),
    })
    .await;
    // Repository 1's upload in progress holds its cap: its next save is refused, with a 200
    // and the reason (the Actions protocol's `ok: false`), never a retryable status.
    let first = w.reserve("main", "first").await;
    assert_eq!(
        w.upload(&first, Some("AA"), &bytes(1, 100)).await.text(),
        "Stored"
    );
    let refused = w.call("main", "/reserve?version=v1&key=second").await;
    assert_eq!(refused.status, 200);
    assert!(
        refused.text().starts_with(
            "Refused(\"this repository's uploads in progress hold 100 bytes, at their cap of 100"
        ),
        "{}",
        refused.text()
    );
    // Another repository is under its own cap, until the cache's is reached.
    let other = w.reserve("other", "third").await;
    assert_eq!(w.upload(&other, None, &bytes(2, 60)).await.text(), "Stored");
    let over = w.call("other", "/reserve?version=v1&key=fourth").await;
    assert!(
        over.text().starts_with(
            "Refused(\"this cache's uploads in progress hold 160 bytes, at their cap of 150"
        ),
        "{}",
        over.text()
    );
    assert_eq!((w.refused("repository"), w.refused("cache")), (1, 1));
    // A finished upload holds nothing, and an abandoned one nothing once it expires.
    assert_eq!(w.assemble(&first, "AA").await.text(), "Stored");
    assert_eq!(w.finalize("main", "first", 100).await.status, 200);
    w.age(&format!("p/2/{}/whole", other.id), Duration::from_mins(61))
        .await;
    w.reserve("main", "second").await;
    w.reserve("other", "fourth").await;

    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("an Actions cache reservation is refused"))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"actions\"",
        "\"repository\":\"1\"",
        "\"key\":\"second\"",
        "\"over\":\"repository\"",
        "\"held\":100",
        "\"limit\":100",
    ] {
        assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
    }
    assert!(
        warnings[1].contains("\"over\":\"cache\""),
        "{}",
        warnings[1]
    );
    w.stop().await;
}

#[tokio::test]
async fn a_block_to_a_gone_upload_is_read_whole_before_its_404_on_a_connection_kept() {
    let w = Write::new().await;
    let upload = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    w.age("r/1/v1/refs%2Fheads%2Fmain/late", Duration::from_mins(61))
        .await;
    // One connection: a block as large as the limit allows, in many frames, to an upload that
    // expired; then another request on the same connection.
    let stream = TcpStream::connect(w.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let path = format!(
        "/upload?{}&id={}&block=Ag",
        record_query(&upload.record),
        upload.id
    );
    let block = bytes(3, usize::try_from(LIMIT).unwrap());
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&sent);
    let chunks: Vec<Bytes> = block.chunks(16 << 10).map(Bytes::copy_from_slice).collect();
    let frames = chunks.into_iter().inspect(move |chunk| {
        counted.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
    });
    let response = sender
        .send_request(
            http::Request::builder()
                .method("PUT")
                .uri(&path)
                .header("host", "cache.test")
                .body(StreamBody::new(Counted(Box::new(frames))))
                .unwrap(),
        )
        .await
        .expect("the 404, not a connection closed while the block was sent");
    let reply = Reply::read(response).await;
    assert_eq!(
        (reply.status, reply.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(
        sent.load(std::sync::atomic::Ordering::Relaxed),
        block.len(),
        "the whole block was taken before the answer"
    );
    sender.ready().await.expect("the connection is kept");
    let again = sender
        .send_request(
            http::Request::builder()
                .method("PUT")
                .uri(&path)
                .header("host", "cache.test")
                .body(StreamBody::new(Counted(Box::new(std::iter::once(
                    Bytes::from_static(b"x"),
                )))))
                .unwrap(),
        )
        .await
        .expect("a second request on the connection");
    assert_eq!(Reply::read(again).await.status, 404);
    w.stop().await;
}

/// Chunks from an iterator as body frames, each from its own poll.
struct Counted(Box<dyn Iterator<Item = Bytes> + Send>);

impl cachedaddy_api::Stream for Counted {
    type Item = std::result::Result<Frame<Bytes>, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.next().map(|chunk| Ok(Frame::data(chunk))))
    }
}

/// A filesystem store that reports `available` of 10 MiB free, on its real device (where the
/// spool is too), so a 10% mark is 1 MiB.
#[derive(Debug)]
struct Short {
    inner: FsBlobStore,
    available: Arc<AtomicU64>,
}

impl BlobStore for Short {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        self.inner.put(digest, size, body)
    }
    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        self.inner.get(digest, range)
    }
    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        self.inner.head(digest)
    }
    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>> {
        self.inner.delete(digest)
    }
    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>> {
        self.inner.list(prefix)
    }
    fn space(&self) -> BoxFuture<'_, Result<Option<Space>>> {
        Box::pin(async move {
            let device = self.inner.space().await?.and_then(|space| space.device);
            Ok(Some(Space {
                total: 10 << 20,
                available: self.available.load(Ordering::SeqCst),
                device,
            }))
        })
    }
}

/// A block whose declared length the disk has no room for above the mark is refused before it
/// is spooled, with a 503 to try again (the Azure SDK retries `ServerBusy`), and stored once
/// there is room.
#[tokio::test]
async fn a_block_without_room_to_spool_is_refused_with_a_503_before_it_is_spooled() {
    let dir = tempfile::tempdir().unwrap();
    let available = Arc::new(AtomicU64::new(5 << 19));
    let blob: Arc<dyn BlobStore> = Arc::new(Short {
        inner: FsBlobStore::open(dir.path().join("blobs")).await.unwrap(),
        available: Arc::clone(&available),
    });
    let metadata: Arc<dyn cachedaddy_api::MetadataStore> = Arc::new(
        RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(1 << 20))
            .await
            .unwrap(),
    );
    let coordinator = Arc::new(InProcessCoordinator::new());
    let w = Write::on(dir, blob, metadata, coordinator, true, None).await;
    let evictor = w.evictor(None, None).await;
    evictor.spawn();
    let upload = w.reserve("main", "big").await;
    // 2 MiB, declared, would leave 0.5 MiB of 2.5 MiB free, below the 1 MiB mark.
    let block = bytes(4, 2 << 20);
    let length = block.len().to_string();
    let path = format!(
        "/upload?{}&id={}&block=AA",
        record_query(&upload.record),
        upload.id
    );
    let chunks = || block.chunks(64 << 10).map(Bytes::copy_from_slice).collect();
    let headers = [("content-length", length.as_str())];
    let refused = w.send("PUT", &path, &headers, chunks()).await;
    assert_eq!(refused.status, 503, "{}", refused.text());
    assert!(
        refused.text().contains("no room on the disk"),
        "{}",
        refused.text()
    );
    let refusals = |stage: &str| {
        let label = format!("stage=\"{stage}\"");
        w.metrics
            .render()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("cachedaddy_writes_refused_total"))
            .filter(|line| line.contains(&label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum::<u64>()
    };
    assert_eq!(
        (refusals("spool"), refusals("blob")),
        (1, 0),
        "refused before it was spooled"
    );
    available.store(100 << 20, Ordering::SeqCst);
    let stored = w.send("PUT", &path, &headers, chunks()).await;
    assert_eq!(stored.text(), "Stored");
    w.stop().await;
}
