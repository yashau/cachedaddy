//! `export` and `import`: the portable dump, its exact format, and every way an import refuses a
//! bad dump without leaving a store behind.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{
    ByteSize, CacheKey, CacheName, Digest, Entry, EntryKey, Error, EvictionView, Headers,
    MetadataStore, Touch, Validators, Victims,
};
use cachedaddy_conformance::support::{collect, sha256};
use cachedaddy_meta_redb::{Counts, RedbMetadataStore, export, import};
use redb::{Database, TableDefinition};

fn key(cache: &str, key: &str) -> EntryKey {
    EntryKey {
        cache: CacheName::new(cache).unwrap(),
        key: CacheKey::new(key),
    }
}

fn entry(digest: Digest, size: u64, secs: u64) -> Entry {
    let mut headers = Headers::new();
    headers.append("Content-Type", "application/json");
    headers.append("X-Note", "a \"quoted\" value, ünïcode");
    Entry {
        digest,
        size,
        headers,
        validators: Validators {
            etag: Some("\"abc\"".to_owned()),
            last_modified: None,
        },
        fetched_at: UNIX_EPOCH + Duration::from_secs(secs),
        last_used: UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_nanos(5),
    }
}

async fn open(path: &Path) -> RedbMetadataStore {
    RedbMetadataStore::open(path.to_owned(), ByteSize(4 << 20))
        .await
        .unwrap()
}

/// A store with two caches sharing a blob, a renewed entry, touches and an orphan.
async fn populated(path: &Path) {
    let store = open(path).await;
    let (a, b, c) = (sha256(b"a"), sha256(b"b"), sha256(b"c"));
    store
        .put_entry(key("npm", "/a"), entry(a, 10, 100))
        .await
        .unwrap();
    store
        .put_entry(key("pypi", "/a"), entry(a, 10, 200))
        .await
        .unwrap();
    store
        .put_entry(key("npm", "/b"), entry(b, 20, 300))
        .await
        .unwrap();
    store
        .put_entry(key("npm", "/c"), entry(c, 30, 400))
        .await
        .unwrap();
    store
        .touch(vec![Touch {
            key: key("npm", "/b"),
            at: UNIX_EPOCH + Duration::from_mins(15),
        }])
        .await
        .unwrap();
    store
        .evict(
            Victims {
                entries: vec![key("npm", "/c")],
                blobs: Vec::new(),
            },
            UNIX_EPOCH + Duration::from_secs(500),
        )
        .await
        .unwrap();
}

fn dump_of(path: &Path) -> String {
    let mut out = Vec::new();
    export(path, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

/// What eviction and the core can see of a store, to compare two stores by.
async fn observe(store: &RedbMetadataStore) -> Vec<String> {
    let mut seen = Vec::new();
    for (cache, k) in [("npm", "/a"), ("pypi", "/a"), ("npm", "/b"), ("npm", "/c")] {
        seen.push(format!(
            "{:?}",
            store.get_entry(key(cache, k)).await.unwrap()
        ));
    }
    for cache in ["npm", "pypi"] {
        let name = CacheName::new(cache).unwrap();
        let size = store.cache_size(name.clone()).await.unwrap();
        let entries = collect(store.entries_by_last_used(name)).await.unwrap();
        seen.push(format!("{cache} {size} {entries:?}"));
    }
    seen.push(format!(
        "total {} orphaned {}",
        store.total_size().await.unwrap(),
        store.orphaned_size().await.unwrap()
    ));
    seen.push(format!(
        "{:?}",
        collect(store.blobs_by_last_used()).await.unwrap()
    ));
    let later = UNIX_EPOCH + Duration::from_hours(3);
    seen.push(format!(
        "{:?}",
        collect(store.orphans(later)).await.unwrap()
    ));
    seen
}

struct Dirs {
    dir: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_survives_export_and_import_unchanged() {
    let dirs = Dirs::new();
    let (original, copy) = (dirs.path("original.redb"), dirs.path("copy.redb"));
    populated(&original).await;
    let dump = dump_of(&original);
    let counts = import(dump.as_bytes(), &copy).unwrap();
    assert_eq!(
        counts,
        Counts {
            blobs: 3,
            entries: 3
        }
    );

    // Byte for byte the same dump, and the same view through the trait.
    assert_eq!(dump_of(&copy), dump);
    let original = open(&original).await;
    let copy = open(&copy).await;
    assert_eq!(observe(&copy).await, observe(&original).await);
    assert!(!dirs.path("copy.redb.importing").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_dump_format_is_exactly_as_documented() {
    let dirs = Dirs::new();
    let path = dirs.path("store.redb");
    let store = open(&path).await;
    let digest = sha256(b"a");
    store
        .put_entry(key("npm", "/left-pad"), entry(digest, 10, 100))
        .await
        .unwrap();
    drop(store);
    let expected = format!(
        concat!(
            "{{\"dump\":{{\"version\":1}}}}\n",
            "{{\"blob\":{{\"digest\":\"{d}\",\"size\":10,\"last_used_ns\":100000000005,\"orphaned_at_ns\":null}}}}\n",
            "{{\"entry\":{{\"cache\":\"npm\",\"key\":\"/left-pad\",\"digest\":\"{d}\",\"size\":10,",
            "\"headers\":[[\"content-type\",\"application/json\"],[\"x-note\",\"a \\\"quoted\\\" value, ünïcode\"]],",
            "\"etag\":\"\\\"abc\\\"\",\"last_modified\":null,\"fetched_at_ns\":100000000000,\"last_used_ns\":100000000005}}}}\n",
            "{{\"end\":{{\"blobs\":1,\"entries\":1}}}}\n",
        ),
        d = digest
    );
    assert_eq!(dump_of(&path), expected);
}

/// Imports `dump` into a new store and expects an `Invalid` naming `expected`, with nothing left
/// at the path or beside it.
fn refused(dump: &str, expected: &str) {
    let dirs = Dirs::new();
    let path = dirs.path("store.redb");
    match import(dump.as_bytes(), &path) {
        Err(Error::Invalid(message)) => {
            assert!(message.contains(expected), "{message:?} lacks {expected:?}");
        }
        other => panic!("importing {dump:?} gave {other:?}"),
    }
    assert!(!path.exists(), "a refused import left a store");
    assert!(!dirs.path("store.redb.importing").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_dump_is_refused_and_leaves_nothing() {
    let dirs = Dirs::new();
    let path = dirs.path("source.redb");
    populated(&path).await;
    let dump = dump_of(&path);
    let lines: Vec<&str> = dump.lines().collect();
    let without = |skip: usize| {
        let mut kept = lines.clone();
        kept.remove(skip);
        kept.join("\n")
    };

    refused(&lines[..lines.len() - 1].join("\n"), "truncated");
    refused(&without(1), "holds Counts");
    refused(&without(0), "starts with its header");
    refused(&dump.replace("\"version\":1", "\"version\":2"), "version 2");
    refused(&format!("{dump}{}\n", lines[1]), "after the end");
    // An entry before a blob: the blobs come first.
    let mut swapped = lines.clone();
    swapped.swap(1, 4);
    refused(&swapped.join("\n"), "out of order");
    // The same entry twice.
    // The same entry twice, with an end record that counts it twice too, so only the store can
    // tell.
    let mut doubled = lines.clone();
    doubled.insert(5, lines[4]);
    let doubled = doubled
        .join("\n")
        .replace("\"entries\":3}}", "\"entries\":4}}");
    refused(&doubled, "dump line 6: the entry npm/");
    refused(&doubled, "appears twice");
    refused(
        &dump.replace("\"cache\":\"npm\"", "\"cache\":\"Not A Name\""),
        "cache name",
    );
    refused(
        &dump.replace("\"size\":10,", "\"size\":\"ten\","),
        "dump line",
    );
    refused("{\"dump\":{\"version\":1},\"extra\":1}", "dump line 1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_never_overwrites_a_store() {
    let dirs = Dirs::new();
    let path = dirs.path("store.redb");
    populated(&path).await;
    let before = dump_of(&path);
    let result = import(before.as_bytes(), &path);
    assert!(matches!(result, Err(Error::Invalid(m)) if m.contains("exists")));
    assert_eq!(dump_of(&path), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_orphan_without_its_mark_is_orphaned_by_the_import() {
    let dirs = Dirs::new();
    let digest = sha256(b"x");
    let dump = format!(
        "{{\"dump\":{{\"version\":1}}}}\n{{\"blob\":{{\"digest\":\"{digest}\",\"size\":5,\"last_used_ns\":1,\"orphaned_at_ns\":null}}}}\n{{\"end\":{{\"blobs\":1,\"entries\":0}}}}\n"
    );
    let path = dirs.path("store.redb");
    import(dump.as_bytes(), &path).unwrap();
    let store = open(&path).await;
    let orphans = collect(store.orphans(std::time::SystemTime::now() + Duration::from_secs(1)))
        .await
        .unwrap();
    assert_eq!(orphans, [digest]);
    assert_eq!(store.orphaned_size().await.unwrap(), 5);
    assert!(store.forget_orphan(digest).await.unwrap());
    assert_eq!(store.orphaned_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_and_open_refuse_another_format_version() {
    let dirs = Dirs::new();
    let path = dirs.path("store.redb");
    drop(open(&path).await);
    {
        let meta: TableDefinition<&str, u64> = TableDefinition::new("meta");
        let db = Database::open(&path).unwrap();
        let txn = db.begin_write().unwrap();
        txn.open_table(meta).unwrap().insert("format", 4).unwrap();
        txn.commit().unwrap();
    }
    let mut out = Vec::new();
    let exported = export(&path, &mut out);
    assert!(
        matches!(&exported, Err(Error::Invalid(m)) if m.contains("redb format version 4")),
        "{exported:?}"
    );
    let opened = RedbMetadataStore::open(path, ByteSize(4 << 20)).await;
    assert!(
        matches!(&opened, Err(Error::Invalid(m)) if m.contains("cachedaddy meta export")),
        "{opened:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_open_elsewhere_is_unavailable() {
    let dirs = Dirs::new();
    let path = dirs.path("store.redb");
    let first = open(&path).await;
    let second = RedbMetadataStore::open(path.clone(), ByteSize(4 << 20)).await;
    assert!(matches!(second, Err(Error::Unavailable(_))), "{second:?}");
    let mut out = Vec::new();
    assert!(matches!(
        export(&path, &mut out),
        Err(Error::Unavailable(_))
    ));
    drop(first);
    open(&path).await;
}
