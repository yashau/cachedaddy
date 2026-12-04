//! What only the S3 store promises, against a real server (see `common`): its key layout under
//! the prefix, multipart uploads for large objects and their abort when a put fails or is
//! cancelled, and its probe.

mod common;

use std::time::Duration;

use cachedaddy_api::{BlobStore, Bytes, Error, Secret};
use cachedaddy_blob_s3::S3BlobStore;
use cachedaddy_conformance::support::{body_of, channel_body, data, sha256};
use object_store::ObjectStoreExt as _;
use object_store::path::Path;

macro_rules! skip_unless_configured {
    () => {
        if let Some(reason) = common::skip() {
            println!("skipped: {reason}");
            return;
        }
    };
}

/// A multipart object: just over two parts of the tests' 5 MiB.
const LARGE: usize = (11 << 20) + 12_345;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objects_live_at_their_object_key_under_the_prefix() {
    skip_unless_configured!();
    let scratch = common::Scratch::new();
    let store = S3BlobStore::open(&scratch.config()).unwrap();
    let small = data(1000, 1);
    let large = data(LARGE, 2);
    for object in [&small, &large] {
        store
            .put(
                sha256(object),
                object.len() as u64,
                body_of(object, 64 * 1024),
            )
            .await
            .unwrap();
    }
    let mut expected = vec![sha256(&small).object_key(), sha256(&large).object_key()];
    expected.sort();
    // Nothing else: no probe key, no temporary objects.
    store.probe().await.unwrap();
    assert_eq!(scratch.keys().await, expected);
    let raw =
        |object: &[u8]| Path::from(format!("{}{}", scratch.prefix, sha256(object).object_key()));
    assert_eq!(
        scratch
            .raw
            .get(&raw(&small))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
        Bytes::from(small.clone())
    );
    // A multipart object's ETag names its part count (`<md5>-<parts>`); a single put's does not.
    let large_etag = scratch.raw.head(&raw(&large)).await.unwrap().e_tag.unwrap();
    assert!(large_etag.trim_matches('"').ends_with("-3"), "{large_etag}");
    let small_etag = scratch.raw.head(&raw(&small)).await.unwrap().e_tag.unwrap();
    assert!(!small_etag.contains('-'), "{small_etag}");
}

/// Waits until no multipart upload is left under the prefix; the abort of a cancelled put runs
/// on a task of its own.
async fn assert_no_uploads_left(scratch: &common::Scratch, when: &str) {
    for _ in 0..100 {
        if scratch.uploads().await == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("a multipart upload is still in progress {when}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_or_cancelled_multipart_put_aborts_its_upload() {
    skip_unless_configured!();
    let scratch = common::Scratch::new();
    let store = std::sync::Arc::new(S3BlobStore::open(&scratch.config()).unwrap());
    let object = data(LARGE, 3);
    let digest = sha256(&object);
    let size = object.len() as u64;
    // Two parts' worth, so at least one part is sent before the body stops.
    let first = Bytes::copy_from_slice(&object[..6 << 20]);
    let second = Bytes::copy_from_slice(&object[6 << 20..10 << 20]);

    // A body that fails, then one that is cancelled, each after a part is sent.
    for cancel in [false, true] {
        let (sender, body) = channel_body();
        let put = tokio::spawn({
            let store = std::sync::Arc::clone(&store);
            async move { store.put(digest, size, body).await }
        });
        sender.send(Ok(first.clone())).await.unwrap();
        sender.send(Ok(second.clone())).await.unwrap();
        let mut started = false;
        for _ in 0..100 {
            if scratch.uploads().await == 1 {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(started, "no multipart upload began");
        if cancel {
            put.abort();
            assert!(put.await.unwrap_err().is_cancelled());
            assert_no_uploads_left(&scratch, "after a cancelled put").await;
        } else {
            sender
                .send(Err(std::io::Error::other("upstream reset")))
                .await
                .unwrap();
            assert!(put.await.unwrap().is_err());
            assert_no_uploads_left(&scratch, "after a failed body").await;
        }
        assert_eq!(store.head(digest).await.unwrap(), None);
    }

    // A single put whose body hashes to another digest: the server checks the body against the
    // digest the request is signed with, and refuses it. (Nothing hashes a multipart body again:
    // the core verified it.)
    let small = data(1000, 4);
    let other = sha256(b"something else");
    let result = store
        .put(other, small.len() as u64, body_of(&small, 256))
        .await;
    assert!(
        matches!(&result, Err(Error::Invalid(message)) if message.contains("does not hash to its digest")),
        "{result:?}"
    );
    assert_eq!(store.head(other).await.unwrap(), None);
    // A body that ends early.
    let result = store
        .put(digest, size, body_of(&object[..8 << 20], 1 << 20))
        .await;
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    assert_no_uploads_left(&scratch, "after a short body").await;
    assert_eq!(scratch.keys().await, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_needs_the_bucket_and_the_keys() {
    skip_unless_configured!();
    let scratch = common::Scratch::new();
    let config = scratch.config();
    S3BlobStore::open(&config)
        .unwrap()
        .probe()
        .await
        .expect("a reachable bucket answers");

    let mut wrong_key = config.clone();
    wrong_key.access_key_id = Some(Secret::new(std::env::var("AWS_ACCESS_KEY_ID").unwrap()));
    wrong_key.secret_access_key = Some(Secret::new("not-the-secret"));
    let error = S3BlobStore::open(&wrong_key)
        .unwrap()
        .probe()
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Unavailable(_)), "{error:?}");

    let mut no_bucket = config;
    no_bucket.bucket = format!("cachedaddy-missing-{}", std::process::id());
    let error = S3BlobStore::open(&no_bucket)
        .unwrap()
        .probe()
        .await
        .unwrap_err();
    assert!(error.to_string().contains(&no_bucket.bucket), "{error}");
}

/// What a crashed put leaves (an upload begun, a part sent, never completed nor aborted) is
/// aborted by `clean` once older than `abort_uploads_after`, and not before; an upload under the
/// prefix but outside the store's objects is not the store's, and is left alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_aborts_only_the_stores_own_stale_uploads() {
    use object_store::PutPayload;
    use object_store::multipart::MultipartStore as _;

    skip_unless_configured!();
    let scratch = common::Scratch::new();
    let digest = sha256(b"interrupted");
    let ours = Path::from(format!("{}{}", scratch.prefix, digest.object_key()));
    let theirs = Path::from(format!("{}elsewhere/upload", scratch.prefix));
    let ours_id = scratch.raw.create_multipart(&ours).await.unwrap();
    scratch
        .raw
        .put_part(&ours, &ours_id, 0, PutPayload::from(data(1 << 20, 9)))
        .await
        .unwrap();
    let theirs_id = scratch.raw.create_multipart(&theirs).await.unwrap();
    assert_eq!(scratch.uploads().await, 2);

    let patient = S3BlobStore::open(&scratch.config()).unwrap();
    assert_eq!(patient.clean().await.unwrap(), 0, "a day has not passed");
    assert_eq!(scratch.uploads().await, 2);

    // Initiated times are to the second.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut config = scratch.config();
    config.abort_uploads_after = cachedaddy_api::HumanDuration(Duration::ZERO);
    let eager = S3BlobStore::open(&config).unwrap();
    assert_eq!(eager.clean().await.unwrap(), 1);
    assert_eq!(scratch.uploads().await, 1, "the other upload is left");
    assert_eq!(eager.clean().await.unwrap(), 0, "nothing more");
    scratch
        .raw
        .abort_multipart(&theirs, &theirs_id)
        .await
        .unwrap();
    assert_eq!(scratch.uploads().await, 0);
}
