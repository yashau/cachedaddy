//! The suite for any [`BlobStore`].
//!
//! Every case starts from a fresh, empty store from the harness. Together they pin the trait's
//! contract: the five operations, ranges at their edges, idempotent and concurrent puts, refusal
//! of a body that does not match its digest or size, bounded memory for a large streamed put, and
//! that no partial object is ever visible, during a put, after it fails, or after it is cancelled.

#![allow(
    clippy::missing_panics_doc,
    reason = "every case is a test: it panics, naming what failed, when the store breaks the contract"
)]

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::sync::Arc;

use bytes::Bytes;
use cachedaddy_api::{BlobStore, ByteRange, Digest, Error};
use sha2::{Digest as _, Sha256};

use crate::support::{
    body, body_of, channel_body, collect, data, next, read_all, resident_memory, sha256,
};

/// A fresh, empty blob store for one case.
pub trait BlobHarness: Send + Sync + Sized + 'static {
    /// Makes the store, with whatever it lives in (a temporary directory, a bucket). Dropping
    /// the harness may remove it.
    fn new() -> impl Future<Output = Self> + Send;

    /// The store.
    fn store(&self) -> Arc<dyn BlobStore>;

    /// Why the suite cannot run here, or `None` (the default) if it can: a backend whose server
    /// is only on CI and the test machines says so, and each case then passes after printing
    /// the reason.
    #[must_use]
    fn skip() -> Option<String> {
        None
    }
}

/// Puts `data` in chunks of 16 KiB, panicking on failure, and returns its digest.
async fn put(store: &dyn BlobStore, data: &[u8]) -> Digest {
    let digest = sha256(data);
    store
        .put(digest, len(data), body_of(data, 16 * 1024))
        .await
        .unwrap_or_else(|error| panic!("put of {} bytes: {error}", data.len()));
    digest
}

fn len(data: &[u8]) -> u64 {
    u64::try_from(data.len()).expect("a test object fits in u64")
}

async fn get(store: &dyn BlobStore, digest: Digest, range: ByteRange) -> Vec<u8> {
    let body = store
        .get(digest, range)
        .await
        .unwrap_or_else(|error| panic!("get {digest:?} {range:?}: {error}"));
    read_all(body)
        .await
        .unwrap_or_else(|error| panic!("reading {digest:?} {range:?}: {error}"))
}

async fn listed(store: &dyn BlobStore, prefix: &str) -> BTreeSet<Digest> {
    collect(store.list(prefix.to_owned()))
        .await
        .unwrap_or_else(|error| panic!("list {prefix:?}: {error}"))
        .into_iter()
        .collect()
}

/// Asserts that nothing at all is stored under `digest`: not by `head`, `get` or `list`.
async fn assert_absent(store: &dyn BlobStore, digest: Digest, when: &str) {
    assert_eq!(
        store.head(digest).await.unwrap(),
        None,
        "head {when} sees an object"
    );
    assert!(
        matches!(
            store.get(digest, ByteRange::FULL).await,
            Err(Error::NotFound)
        ),
        "get {when} is not NotFound"
    );
    assert!(
        !listed(store, "").await.contains(&digest),
        "list {when} shows the object"
    );
}

fn range(start: u64, end: Option<u64>) -> ByteRange {
    ByteRange { start, end }
}

/// `put` stores an object that `head` sizes and `get` returns whole; `delete` removes it, and
/// deleting it again succeeds. An empty object is an object.
pub async fn put_get_head_delete<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object = data(100_000, 1);
    let digest = put(&*store, &object).await;
    assert_eq!(store.head(digest).await.unwrap(), Some(len(&object)));
    assert_eq!(get(&*store, digest, ByteRange::FULL).await, object);

    let empty = put(&*store, &[]).await;
    assert_eq!(store.head(empty).await.unwrap(), Some(0));
    assert_eq!(get(&*store, empty, ByteRange::FULL).await, Vec::<u8>::new());
    assert_eq!(listed(&*store, "").await, BTreeSet::from([digest, empty]));

    store.delete(digest).await.unwrap();
    assert_absent(&*store, digest, "after delete").await;
    store
        .delete(digest)
        .await
        .expect("deleting an absent object succeeds");
    assert_eq!(listed(&*store, "").await, BTreeSet::from([empty]));
}

/// [`BlobStore::open_local`], for a store that keeps local files: the file is the whole
/// object with its size, read again from the same store; an object never stored, or deleted
/// (even one opened just before), is `NotFound`, never a file. A store without local files
/// answers `None` throughout.
pub async fn local_files<H: BlobHarness>() {
    use std::os::unix::fs::FileExt as _;
    let harness = H::new().await;
    let store = harness.store();
    let object = data(300_000, 3);
    let digest = put(&*store, &object).await;
    let Some(first) = store.open_local(digest).await.unwrap() else {
        assert!(
            matches!(store.open_local(sha256(b"never stored")).await, Ok(None)),
            "a store without local files has none for any object"
        );
        return;
    };
    assert_eq!(first.size, len(&object));
    let mut read = vec![0; object.len()];
    first.file.read_exact_at(&mut read, 0).unwrap();
    assert_eq!(read, object, "the file is the object");
    let again = store
        .open_local(digest)
        .await
        .unwrap()
        .expect("still stored");
    let mut read = vec![0; 1000];
    again.file.read_exact_at(&mut read, 5000).unwrap();
    assert_eq!(read, object[5000..6000]);

    assert!(matches!(
        store.open_local(sha256(b"never stored")).await,
        Err(Error::NotFound)
    ));
    store.delete(digest).await.unwrap();
    assert!(
        matches!(store.open_local(digest).await, Err(Error::NotFound)),
        "a deleted object has no file, even one opened before"
    );
    // A file opened before the delete still reads the object: it is never truncated.
    let mut read = vec![0; object.len()];
    first.file.read_exact_at(&mut read, 0).unwrap();
    assert_eq!(read, object);
}

/// An object never stored: `head` is `None`, `get` is `NotFound`, `delete` succeeds, `list` is
/// empty.
pub async fn absent_objects<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let digest = sha256(b"never stored");
    assert_absent(&*store, digest, "of an empty store").await;
    store.delete(digest).await.unwrap();
    assert_eq!(listed(&*store, "").await, BTreeSet::new());
}

/// `list` returns every digest whose hex starts with the prefix, for every prefix length from
/// none to the whole digest, including two digests that differ only from the fifth digit.
pub async fn list_by_prefix<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    // Two objects whose digests share their first four hex digits and differ in the fifth, so a
    // store that fans out by the first four (as `object_key` does) must still filter past them.
    let mut by_prefix = std::collections::HashMap::new();
    let (first, second) = (0u64..)
        .find_map(|seed| {
            let hex = sha256(&data(100, seed)).to_string();
            match by_prefix.insert(hex[..4].to_owned(), (seed, hex.clone())) {
                Some((other, other_hex)) if other_hex.as_bytes()[4] != hex.as_bytes()[4] => {
                    Some((other, seed))
                }
                _ => None,
            }
        })
        .unwrap();
    let mut all = BTreeSet::new();
    for seed in (0..24).chain([first, second]) {
        all.insert(put(&*store, &data(100, seed)).await);
    }
    assert_eq!(listed(&*store, "").await, all);
    let first = sha256(&data(100, first)).to_string();
    for length in 1..=64 {
        let prefix = &first[..length];
        let expected: BTreeSet<Digest> = all
            .iter()
            .copied()
            .filter(|digest| digest.to_string().starts_with(prefix))
            .collect();
        assert_eq!(listed(&*store, prefix).await, expected, "prefix {prefix:?}");
    }
    // Every digest starts with some hex digit, so the 16 one-digit prefixes cover everything.
    let mut union = BTreeSet::new();
    for digit in "0123456789abcdef".chars() {
        union.extend(listed(&*store, &digit.to_string()).await);
    }
    assert_eq!(union, all);
}

/// Ranges at every edge: the whole object, the first and last byte, a range across the store's
/// likely chunk boundaries, an end past the object (clamped), an empty range, a start at the end
/// (empty), and a start past the end or an end before the start (`Invalid`).
pub async fn ranges_at_the_edges<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object = data(200_000, 2);
    let size = len(&object);
    let digest = put(&*store, &object).await;
    let bytes = |start: u64, end: u64| {
        object[usize::try_from(start).unwrap()..usize::try_from(end).unwrap()].to_vec()
    };
    let cases = [
        (range(0, None), bytes(0, size)),
        (range(0, Some(1)), bytes(0, 1)),
        (range(size - 1, None), bytes(size - 1, size)),
        (range(size - 1, Some(size)), bytes(size - 1, size)),
        (range(65_535, Some(65_537)), bytes(65_535, 65_537)),
        (range(8_191, Some(131_073)), bytes(8_191, 131_073)),
        (range(100, Some(size + 1_000)), bytes(100, size)),
        (range(10, Some(10)), Vec::new()),
        (range(size, None), Vec::new()),
        (range(size, Some(size + 5)), Vec::new()),
    ];
    for (range, expected) in cases {
        assert_eq!(get(&*store, digest, range).await, expected, "{range:?}");
    }
    for bad in [range(size + 1, None), range(20, Some(10))] {
        assert!(
            matches!(store.get(digest, bad).await, Err(Error::Invalid(_))),
            "{bad:?} is not Invalid"
        );
    }

    let empty = put(&*store, &[]).await;
    assert_eq!(get(&*store, empty, range(0, None)).await, Vec::<u8>::new());
    assert!(matches!(
        store.get(empty, range(1, None)).await,
        Err(Error::Invalid(_))
    ));
    let absent = sha256(b"absent");
    assert!(matches!(
        store.get(absent, range(0, Some(1))).await,
        Err(Error::NotFound)
    ));
}

/// Putting an object that is already stored succeeds and changes nothing.
pub async fn put_is_idempotent<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object = data(70_000, 3);
    let digest = put(&*store, &object).await;
    let again = put(&*store, &object).await;
    assert_eq!(again, digest);
    assert_eq!(store.head(digest).await.unwrap(), Some(len(&object)));
    assert_eq!(get(&*store, digest, ByteRange::FULL).await, object);
    assert_eq!(listed(&*store, "").await, BTreeSet::from([digest]));
}

/// A body that does not hash to its digest, or is shorter or longer than its size, is refused
/// with `Invalid`, and nothing is stored under either digest.
pub async fn mismatches_are_rejected<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object = data(50_000, 4);
    let actual = sha256(&object);
    let claimed = sha256(b"something else");
    let size = len(&object);
    let cases = [
        (claimed, size, "a body with another digest"),
        (actual, size + 1, "a body shorter than its size"),
        (actual, size - 1, "a body longer than its size"),
    ];
    for (digest, size, what) in cases {
        let result = store.put(digest, size, body_of(&object, 8 * 1024)).await;
        assert!(
            matches!(result, Err(Error::Invalid(_))),
            "{what} gave {result:?}, not Invalid"
        );
        assert_absent(&*store, claimed, &format!("after {what}")).await;
        assert_absent(&*store, actual, &format!("after {what}")).await;
    }
    // The refusals left nothing in the way of a correct put.
    assert_eq!(put(&*store, &object).await, actual);
}

/// Eight concurrent puts of one object all succeed and leave one intact object.
pub async fn concurrent_puts_of_one_digest<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object: Bytes = data(256 * 1024, 5).into();
    let digest = sha256(&object);
    let puts: Vec<_> = (0..8)
        .map(|_| {
            let store = Arc::clone(&store);
            let object = object.clone();
            tokio::spawn(async move {
                let chunks: Vec<Bytes> = (0..object.len())
                    .step_by(4096)
                    .map(|at| object.slice(at..(at + 4096).min(object.len())))
                    .collect();
                store.put(digest, len(&object), body(chunks)).await
            })
        })
        .collect();
    for put in puts {
        put.await.unwrap().expect("a concurrent put succeeds");
    }
    assert_eq!(get(&*store, digest, ByteRange::FULL).await, object);
    assert_eq!(listed(&*store, "").await, BTreeSet::from([digest]));
}

/// No partial object is ever visible: not while a put is reading its body, not after its body
/// fails, and not after the put is cancelled (dropped mid-body, the in-process image of a crash).
/// A complete put afterwards works.
pub async fn no_partial_object_is_visible<H: BlobHarness>() {
    let harness = H::new().await;
    let store = harness.store();
    let object = data(300_000, 6);
    let digest = sha256(&object);
    let size = len(&object);
    let part = |n: usize| Bytes::copy_from_slice(&object[n * 100_000..(n + 1) * 100_000]);

    // A put whose body then fails.
    let (sender, body) = channel_body();
    let failing = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.put(digest, size, body).await }
    });
    sender.send(Ok(part(0))).await.unwrap();
    // Returns once the store has taken the first part.
    sender.send(Ok(part(1))).await.unwrap();
    assert_absent(&*store, digest, "during a put").await;
    sender
        .send(Err(io::Error::other("upstream reset")))
        .await
        .unwrap();
    let result = failing.await.unwrap();
    assert!(result.is_err(), "a put whose body failed gave {result:?}");
    assert_absent(&*store, digest, "after a failed body").await;

    // A put cancelled mid-body.
    let (sender, body) = channel_body();
    let cancelled = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.put(digest, size, body).await }
    });
    sender.send(Ok(part(0))).await.unwrap();
    sender.send(Ok(part(1))).await.unwrap();
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    drop(sender);
    assert_absent(&*store, digest, "after a cancelled put").await;

    // A body that ends early is refused, and leaves nothing.
    let (sender, body) = channel_body();
    let short = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.put(digest, size, body).await }
    });
    sender.send(Ok(part(0))).await.unwrap();
    drop(sender);
    let result = short.await.unwrap();
    assert!(
        matches!(result, Err(Error::Invalid(_))),
        "a short body gave {result:?}"
    );
    assert_absent(&*store, digest, "after a short body").await;

    assert_eq!(put(&*store, &object).await, digest);
    assert_eq!(get(&*store, digest, ByteRange::FULL).await, object);
}

/// The size of the large streamed put.
const LARGE: u64 = 64 << 20;

/// How much a store may hold in memory for it: a quarter of the object. A store that buffers
/// the body whole needs all of it.
const LARGE_ALLOWANCE: u64 = LARGE / 4;

/// A 64 MiB streamed put, then a streamed read of it, grow the process's resident memory by
/// less than a quarter of the object. Run in a process of its own (see
/// [`crate::blob_store_tests`]); where the platform reports no resident memory, only the bytes
/// are checked.
///
/// # Panics
///
/// If the put or the read fails, the bytes differ, or memory grew too much.
pub async fn large_streamed_put<H: BlobHarness>() {
    const CHUNK: usize = 64 * 1024;
    let harness = H::new().await;
    let store = harness.store();
    let chunk = data(CHUNK, 7);
    let count = usize::try_from(LARGE).unwrap() / CHUNK;
    let mut hasher = Sha256::new();
    for _ in 0..count {
        hasher.update(&chunk);
    }
    let digest = Digest::from_bytes(hasher.finalize().into());
    let before = resident_memory();

    // Each chunk is a buffer of its own, made as the store asks for it, as a body read from
    // the network or a spool is: a store that kept the chunks it was given would hold the whole
    // object, where clones of one buffer would cost it nothing.
    let chunks = std::iter::repeat_n(chunk, count).map(Bytes::from);
    store
        .put(digest, LARGE, body(chunks))
        .await
        .expect("the large put");
    let mut read = store.get(digest, ByteRange::FULL).await.unwrap();
    let (mut hasher, mut total) = (Sha256::new(), 0);
    while let Some(chunk) = next(&mut read).await {
        let chunk = chunk.unwrap();
        total += len(&chunk);
        hasher.update(&chunk);
    }
    assert_eq!(total, LARGE);
    assert_eq!(Digest::from_bytes(hasher.finalize().into()), digest);

    match (before, resident_memory()) {
        (Some((_, rss_before)), Some((peak_after, _))) => {
            let growth = peak_after.saturating_sub(rss_before);
            println!(
                "a {} MiB put and read grew resident memory by {} KiB",
                LARGE >> 20,
                growth >> 10
            );
            assert!(
                growth < LARGE_ALLOWANCE,
                "resident memory grew by {growth} bytes for a {LARGE}-byte put; the allowance is {LARGE_ALLOWANCE}"
            );
        }
        _ => println!("this platform reports no resident memory; only the bytes were checked"),
    }
}
