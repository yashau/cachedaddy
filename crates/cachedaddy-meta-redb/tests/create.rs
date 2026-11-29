//! Creating a store is safe against interruption: a create cut short at any point leaves no
//! file that a later open refuses, and a file at the store's path that is not a redb database is
//! refused with what to do, and left as it is.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use cachedaddy_api::{ByteSize, Error, EvictionView as _};
use cachedaddy_meta_redb::RedbMetadataStore;

/// The size of the file redb 5's create writes before its header: what a create killed there
/// left behind.
const HALF_CREATED: usize = 73_728;

/// Set for the child of [`a_create_killed_at_any_point_leaves_a_store_that_opens`]: the store to
/// create.
const CHILD_STORE: &str = "CACHEDADDY_TEST_CREATE_STORE";

async fn open(path: &Path) -> Result<RedbMetadataStore, Error> {
    RedbMetadataStore::open(path.to_owned(), ByteSize(1 << 20)).await
}

/// A partial store that a create cut short left beside the path is removed, and the store is
/// created.
#[tokio::test]
async fn a_partial_store_left_by_an_interrupted_create_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let partial = dir.path().join("metadata.redb.creating.4242");
    std::fs::write(&partial, vec![0; HALF_CREATED]).unwrap();
    // Not the store's: another file's name, and a name that only looks like a partial store.
    let other = dir.path().join("other.redb.creating.4242");
    let unlike = dir.path().join("metadata.redb.creating.notapid");
    std::fs::write(&other, b"kept").unwrap();
    std::fs::write(&unlike, b"kept").unwrap();

    let store = open(&path).await.unwrap();
    assert_eq!(store.total_size().await.unwrap(), 0);
    drop(store);
    assert!(!partial.exists(), "the partial store is left");
    assert_eq!(std::fs::read(&other).unwrap(), b"kept");
    assert_eq!(std::fs::read(&unlike).unwrap(), b"kept");
    let mut names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "metadata.redb",
            "metadata.redb.creating.notapid",
            "other.redb.creating.4242"
        ]
    );
    open(&path).await.unwrap();
}

/// A file at the path with no redb header (what redb's own create left when it was killed) is
/// refused, naming the file and what to do, and is left exactly as it was.
#[tokio::test]
async fn a_file_that_is_not_a_redb_database_is_refused_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.redb");
    let mut bytes = vec![0; HALF_CREATED];
    bytes[4096] = 7;
    std::fs::write(&path, &bytes).unwrap();
    for _ in 0..2 {
        match open(&path).await {
            Err(Error::Invalid(message)) => {
                assert!(
                    message.contains(&format!("{} is not a redb database", path.display())),
                    "{message}"
                );
                assert!(message.contains("restore it from a backup"), "{message}");
                assert!(
                    message.contains("move it aside or delete it and start again"),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "the file was changed");
    }
}

/// A create killed (SIGKILL) at moments spread over its whole run, again and again, never leaves
/// a file the next open refuses.
#[test]
fn a_create_killed_at_any_point_leaves_a_store_that_opens() {
    let exe = std::env::current_exe().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut killed = 0;
    for step in 0..120u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.redb");
        let mut child = Command::new(&exe)
            .args([
                "create_a_store_in_a_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD_STORE, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // From at once to 30 ms in, past the child's whole run.
        std::thread::sleep(Duration::from_micros(step * 250));
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
            killed += 1;
        }
        child.wait().unwrap();
        runtime
            .block_on(open(&path))
            .unwrap_or_else(|error| panic!("killed {} µs in: {error}", step * 250));
    }
    assert!(killed > 0, "no child was killed before it finished");
}

/// The child: creates the store [`CHILD_STORE`] names. Run by
/// [`a_create_killed_at_any_point_leaves_a_store_that_opens`] alone.
#[test]
#[ignore = "the child of a_create_killed_at_any_point_leaves_a_store_that_opens"]
fn create_a_store_in_a_child() {
    let path = std::env::var_os(CHILD_STORE).expect("run by its parent");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(open(Path::new(&path))).unwrap();
}
