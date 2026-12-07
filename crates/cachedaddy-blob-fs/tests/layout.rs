//! What only the filesystem store promises: its on-disk layout, its temporary files, and the
//! sweep of what crashed processes left.

use std::fs;
use std::path::Path;

use cachedaddy_api::{BlobStore, ByteRange, Factory as _};
use cachedaddy_blob_fs::{Config, Factory, FsBlobStore};
use cachedaddy_conformance::support::{body_of, channel_body, data, read_all, sha256};

/// Every file under `dir`, relative to it, sorted.
fn files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objects_live_at_their_object_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let object = data(1000, 1);
    let digest = sha256(&object);
    store
        .put(digest, 1000, body_of(&object, 300))
        .await
        .unwrap();
    let path = dir.path().join(digest.object_key());
    assert_eq!(fs::read(&path).unwrap(), object);
    let hex = digest.to_string();
    assert_eq!(
        digest.object_key(),
        format!("sha256/{}/{}/{hex}", &hex[..2], &hex[2..4])
    );
    // Nothing but the object, this store's lock and its sign in `readers/`: the temporary file
    // is gone.
    let left: Vec<String> = files(dir.path())
        .into_iter()
        .filter(|file| Path::new(file).extension().is_none_or(|ext| ext != "lock"))
        .filter(|file| !file.starts_with("readers/"))
        .collect();
    assert_eq!(left, [digest.object_key()]);
}

/// A read already open when its object is deleted keeps reading the whole object: the file is
/// open, and on Linux an open file outlives its unlink. (The core keeps the orphan sweep away
/// from objects being read anyway; this is what makes a read from another process safe too.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_open_when_its_object_is_deleted_reads_it_whole() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let object = data(1 << 20, 7);
    let digest = sha256(&object);
    store
        .put(digest, 1 << 20, body_of(&object, 64 << 10))
        .await
        .unwrap();
    let reading = store.get(digest, ByteRange::FULL).await.unwrap();
    store.delete(digest).await.unwrap();
    assert_eq!(store.head(digest).await.unwrap(), None, "deleted");
    assert_eq!(read_all(reading).await.unwrap(), object);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_in_progress_writes_only_under_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let object = data(200_000, 2);
    let digest = sha256(&object);
    let (sender, body) = channel_body();
    let put = store.put(digest, 200_000, body);
    let feed = async {
        sender
            .send(Ok(object[..100_000].to_vec().into()))
            .await
            .unwrap();
        sender
            .send(Ok(object[100_000..].to_vec().into()))
            .await
            .unwrap();
        // The first half has been taken: it is in a temporary file, not under sha256/.
        let in_progress = files(dir.path());
        assert!(
            in_progress
                .iter()
                .any(|file| file.starts_with("tmp/") && file.contains(&digest.to_string())),
            "{in_progress:?}"
        );
        assert!(!in_progress.iter().any(|file| file.starts_with("sha256/")));
        drop(sender);
    };
    let (result, ()) = tokio::join!(put, feed);
    result.unwrap();
    assert!(dir.path().join(digest.object_key()).is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_sweeps_what_dead_stores_left_but_not_live_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let live = FsBlobStore::open(root.clone()).await.unwrap();
    let tmp = root.join("tmp");
    let live_lock = files(&tmp);
    assert_eq!(live_lock.len(), 1, "{live_lock:?}");
    // A put of the live store, in progress.
    let (sender, body) = channel_body();
    let object = data(100, 3);
    let in_progress = tokio::spawn({
        let digest = sha256(&object);
        async move {
            let result = live.put(digest, 100, body).await;
            (live, result)
        }
    });
    sender.send(Ok(object[..50].to_vec().into())).await.unwrap();
    sender.send(Ok(object[50..].to_vec().into())).await.unwrap();
    // What crashed processes leave: an unlocked lock file and its directory with a partial
    // object; and a directory whose lock file a crashed sweep already removed.
    fs::write(tmp.join("dead.lock"), "").unwrap();
    fs::create_dir(tmp.join("dead")).unwrap();
    fs::write(tmp.join("dead").join("partial.0"), data(10, 4)).unwrap();
    fs::create_dir(tmp.join("half-swept")).unwrap();
    fs::write(tmp.join("half-swept").join("partial.1"), data(10, 5)).unwrap();
    let live_files: Vec<String> = files(&tmp)
        .into_iter()
        .filter(|file| !file.contains("dead") && !file.contains("half-swept"))
        .collect();
    assert_eq!(
        live_files.len(),
        2,
        "the lock and the put's file: {live_files:?}"
    );

    let second = FsBlobStore::open(root.clone()).await.unwrap();
    let after = files(&tmp);
    assert!(
        !after
            .iter()
            .any(|file| file.contains("dead") || file.contains("half-swept")),
        "{after:?}"
    );
    for file in &live_files {
        assert!(after.contains(file), "{file} was swept from a live store");
    }
    // The live store's put completes despite the sweep, and both stores work.
    drop(sender);
    let (live, result) = in_progress.await.unwrap();
    result.expect("the live store's put survives another store's open");
    for (store, seed) in [(&live, 5), (&second, 6)] {
        let object = data(5000, seed);
        let digest = sha256(&object);
        store
            .put(digest, 5000, body_of(&object, 1000))
            .await
            .unwrap();
        let read = read_all(store.get(digest, ByteRange::FULL).await.unwrap()).await;
        assert_eq!(read.unwrap(), object);
    }

    // Closing a store removes its own temporary directory and lock.
    drop(live);
    drop(second);
    assert_eq!(files(&tmp), Vec::<String>::new());
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_factory_creates_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new").join("blobs");
    let store = Factory.build(Config { path: path.clone() }).await.unwrap();
    assert!(path.join("sha256").is_dir());
    assert_eq!(store.head(sha256(b"x")).await.unwrap(), None);
    assert_eq!(<Factory as cachedaddy_api::Factory>::TYPE, "fs");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_needs_the_objects_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    store
        .probe()
        .await
        .expect("a fresh store answers its probe");
    fs::rename(dir.path().join("sha256"), dir.path().join("moved")).unwrap();
    assert!(
        store.probe().await.is_err(),
        "the objects directory is gone"
    );
    fs::write(dir.path().join("sha256"), b"not a directory").unwrap();
    assert!(store.probe().await.is_err(), "the objects path is a file");
}

/// An open that fails says what it tried and where, keeping the cause and its kind. A file in a
/// directory's place fails as root too, where a directory's mode would not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_that_fails_names_the_path_and_what_it_tried() {
    for (name, contents) in [("tmp", "tmp/"), ("readers", "readers/")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        fs::create_dir_all(root.join("sha256")).unwrap();
        fs::write(root.join(name), contents).unwrap();
        let error = FsBlobStore::open(root.clone()).await.unwrap_err();
        let shown = error.to_string();
        let expected = format!("blob store: cannot create {}: ", root.join(name).display());
        assert!(shown.starts_with(&expected), "{name}: {shown}");
        let cachedaddy_api::Error::Io(io) = &error else {
            panic!("{name}: not an I/O error: {error:?}");
        };
        let cause = std::error::Error::source(io).expect("the cause is kept");
        assert!(shown.ends_with(&cause.to_string()), "{name}: {shown}");
        assert_eq!(
            io.kind(),
            cause
                .downcast_ref::<std::io::Error>()
                .expect("an I/O error")
                .kind(),
            "{name}: the kind is the cause's"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hot_object_is_opened_once_and_forgotten_when_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let object = data(10_000, 5);
    let digest = sha256(&object);
    let size = u64::try_from(object.len()).unwrap();
    store
        .put(digest, size, body_of(&object, 4096))
        .await
        .unwrap();
    let first = store.open_local(digest).await.unwrap().unwrap();
    let again = store.open_local(digest).await.unwrap().unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&first.file, &again.file),
        "the second read reuses the open file"
    );
    store.delete(digest).await.unwrap();
    assert!(matches!(
        store.open_local(digest).await,
        Err(cachedaddy_api::Error::NotFound)
    ));
    // Stored again: a new file, not the deleted one.
    store
        .put(digest, size, body_of(&object, 4096))
        .await
        .unwrap();
    let renewed = store.open_local(digest).await.unwrap().unwrap();
    assert!(!std::sync::Arc::ptr_eq(&first.file, &renewed.file));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_room_is_the_filesystems() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let space = store
        .space()
        .await
        .unwrap()
        .expect("a filesystem store knows its room");
    assert!(space.total > 0, "{space:?}");
    assert!(
        space.available > 0 && space.available <= space.total,
        "{space:?}"
    );
    fs::rename(dir.path().join("sha256"), dir.path().join("moved")).unwrap();
    assert!(
        store.space().await.is_err(),
        "the objects directory is gone"
    );
}

/// A put takes the digest it is given: the core verified it as the bytes arrived, and a second
/// pass over every cold fill would only repeat that. The body is stored under the digest as
/// given, unhashed; only its size is checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_does_not_hash_its_body_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let object = data(1000, 2);
    let given = sha256(b"what the core verified");
    store
        .put(given, 1000, body_of(&object, 300))
        .await
        .expect("the store takes the core's digest");
    assert_eq!(
        fs::read(dir.path().join(given.object_key())).unwrap(),
        object
    );
    assert_eq!(store.head(sha256(&object)).await.unwrap(), None);
}
