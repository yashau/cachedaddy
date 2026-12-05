//! `readers/`: each open store's sign, naming its kernel, and the answer the sweep gets from it
//! (`BlobStore::every_read_outlives_delete`): yes while every process that showed itself lately
//! runs on this kernel, no once one on another kernel has.

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime};

use cachedaddy_api::BlobStore;
use cachedaddy_blob_fs::FsBlobStore;

const SILENT: Duration = Duration::from_mins(1);

/// The names of the files in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// This machine's kernel, as a store names it.
fn kernel() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned()
}

/// A store shows itself while open, named by its kernel, and removes its sign when closed.
/// Stores on one kernel, the old and new process of a handover say, are one machine: a delete
/// cuts no read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stores_on_one_kernel_show_themselves_and_answer_yes() {
    let dir = tempfile::tempdir().unwrap();
    let readers = dir.path().join("readers");
    let first = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let second = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let shown = names(&readers);
    assert_eq!(shown.len(), 2, "{shown:?}");
    for name in &shown {
        assert!(name.starts_with(&format!("{}.", kernel())), "{name}");
    }
    assert!(first.every_read_outlives_delete(SILENT).await.unwrap());
    assert!(second.every_read_outlives_delete(SILENT).await.unwrap());
    drop(second);
    assert_eq!(names(&readers).len(), 1);
    drop(first);
    assert_eq!(names(&readers), Vec::<String>::new());
}

/// A process on another kernel that showed itself within the silence and three heartbeats
/// (30 s) may lose a read's bytes to a delete: no. Silent longer, it is taken to be gone; a day
/// silent, its sign is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_kernel_lately_shown_answers_no_until_it_falls_silent() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let other = dir.path().join("readers/another-kernel.1-2-3");
    let sign = File::create(&other).unwrap();
    assert!(!store.every_read_outlives_delete(SILENT).await.unwrap());

    let ago = |secs| SystemTime::now() - Duration::from_secs(secs);
    sign.set_modified(ago(85)).unwrap();
    assert!(
        !store.every_read_outlives_delete(SILENT).await.unwrap(),
        "within the silence and three heartbeats"
    );
    assert!(
        store
            .every_read_outlives_delete(Duration::from_secs(50))
            .await
            .unwrap(),
        "silent longer than the sweep allows"
    );
    sign.set_modified(ago(95)).unwrap();
    assert!(store.every_read_outlives_delete(SILENT).await.unwrap());
    assert!(other.exists(), "kept until a day old");

    sign.set_modified(ago(25 * 3600)).unwrap();
    assert!(store.every_read_outlives_delete(SILENT).await.unwrap());
    assert!(!other.exists(), "a day old: removed");
}

/// A store keeps its sign while open: removed by someone else, the next heartbeat puts it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_sign_comes_back_with_the_next_heartbeat() {
    let dir = tempfile::tempdir().unwrap();
    let readers = dir.path().join("readers");
    let _store = FsBlobStore::open(dir.path().to_owned()).await.unwrap();
    let [name] = <[String; 1]>::try_from(names(&readers)).unwrap();
    fs::remove_file(readers.join(&name)).unwrap();
    for _ in 0..150 {
        if readers.join(&name).exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not back within 15 s");
}
