//! `export` and `import`: the portable dump, its exact format, and every way an import refuses a
//! bad dump without leaving a store behind.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{
    ByteSize, Bytes, CacheKey, CacheName, Digest, Dimension, Entry, EntryKey, Error, EvictionView,
    Headers, MetadataStore, Period, StatsCounts, StatsFlush, StatsQuery, StatsRow, Touch,
    Validators, Victims,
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
        group: Some("left-pad".to_owned()),
    }
}

async fn open(path: &Path) -> RedbMetadataStore {
    RedbMetadataStore::open(path.to_owned(), ByteSize(4 << 20))
        .await
        .unwrap()
}

/// The stats one flush adds: the npm cache's row with a storage level, a group's and a client's.
fn flush(hour: u64) -> StatsFlush {
    let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    let npm = CacheName::new("npm").unwrap();
    let counts = |requests| StatsCounts {
        requests,
        hits: requests - 1,
        bytes_served: requests * 100,
        ..StatsCounts::default()
    };
    StatsFlush {
        hour: at(hour),
        day: at(hour - hour % 86_400),
        rows: vec![
            StatsRow {
                start: at(hour),
                cache: npm.clone(),
                dimension: Dimension::Cache,
                counts: StatsCounts {
                    upstream_bytes: 77,
                    evictions: 1,
                    storage_bytes: Some(30),
                    ..counts(5)
                },
            },
            StatsRow {
                start: at(hour),
                cache: npm.clone(),
                dimension: Dimension::Group("left-pad".to_owned()),
                counts: counts(3),
            },
            StatsRow {
                start: at(hour),
                cache: npm,
                dimension: Dimension::Client("apps".to_owned()),
                counts: counts(2),
            },
        ],
    }
}

/// A store with two caches sharing a blob, a renewed entry, touches, an orphan, two state
/// documents (one not UTF-8) and stats rows in two hours of one day.
async fn populated(path: &Path) {
    let store = open(path).await;
    store
        .put_state(
            "acme/certificate/main".to_owned(),
            Bytes::from_static(b"{\"chain\":\"-----BEGIN\"}"),
        )
        .await
        .unwrap();
    store
        .put_state(
            "acme/account/00ff".to_owned(),
            Bytes::from_static(&[0, 0xff, 0xfe]),
        )
        .await
        .unwrap();
    store.add_stats(flush(1_764_403_200)).await.unwrap();
    store.add_stats(flush(1_764_406_800)).await.unwrap();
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
    for key in ["acme/certificate/main", "acme/account/00ff", "acme/none"] {
        seen.push(format!("{:?}", store.state(key.to_owned()).await.unwrap()));
    }
    for period in [Period::Hour, Period::Day] {
        let rows = store
            .stats(StatsQuery {
                period,
                from: UNIX_EPOCH,
                to: UNIX_EPOCH + Duration::from_hours(1_000_000),
                cache: None,
                kind: None,
                name: None,
            })
            .await
            .unwrap();
        seen.push(format!("{rows:?}"));
    }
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
            entries: 3,
            state: 2,
            // Three rows an hour in two hours, and three daily rows (both hours in one day).
            stats: 9,
        }
    );

    // Byte for byte the same dump, and the same view through the trait: state and stats too.
    assert_eq!(dump_of(&copy), dump);
    let original = open(&original).await;
    let copy = open(&copy).await;
    let seen = observe(&copy).await;
    assert_eq!(seen, observe(&original).await);
    assert!(
        seen.iter().any(|s| s.contains(r"\0\xff\xfe")),
        "the binary state document: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|s| s.contains("requests: 10") && s.contains("storage_bytes: Some(30)")),
        "the daily cache row sums both hours and keeps the level: {seen:?}"
    );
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
    store
        .put_state("acme/x".to_owned(), Bytes::from_static(b"{}"))
        .await
        .unwrap();
    let mut one = flush(1_764_403_200);
    one.rows.truncate(1);
    store.add_stats(one).await.unwrap();
    drop(store);
    let counts = concat!(
        "\"requests\":5,\"hits\":4,\"misses\":0,\"revalidated\":0,\"stale\":0,\"coalesced\":0,",
        "\"negative\":0,\"errors\":0,\"bytes_served\":500,\"upstream_bytes\":77,\"upstream_errors\":0,",
        "\"evictions\":1,\"upstream_requests\":0,\"upstream_not_found\":0,\"saves\":0,",
        "\"saved_bytes\":0,\"refetched\":0,\"storage_bytes\":30",
    );
    let expected = format!(
        concat!(
            "{{\"dump\":{{\"version\":2}}}}\n",
            "{{\"blob\":{{\"digest\":\"{d}\",\"size\":10,\"last_used_ns\":100000000005,\"orphaned_at_ns\":null}}}}\n",
            "{{\"entry\":{{\"cache\":\"npm\",\"key\":\"/left-pad\",\"digest\":\"{d}\",\"size\":10,",
            "\"headers\":[[\"content-type\",\"application/json\"],[\"x-note\",\"a \\\"quoted\\\" value, ünïcode\"]],",
            "\"etag\":\"\\\"abc\\\"\",\"last_modified\":null,\"fetched_at_ns\":100000000000,\"last_used_ns\":100000000005,\"group\":\"left-pad\"}}}}\n",
            "{{\"state\":{{\"key\":\"acme/x\",\"value\":\"e30=\"}}}}\n",
            "{{\"stats\":{{\"period\":\"hour\",\"start_s\":1764403200,\"cache\":\"npm\",\"kind\":\"cache\",",
            "\"name\":\"\",\"counts\":{{{c}}}}}}}\n",
            "{{\"stats\":{{\"period\":\"day\",\"start_s\":1764374400,\"cache\":\"npm\",\"kind\":\"cache\",",
            "\"name\":\"\",\"counts\":{{{c}}}}}}}\n",
            "{{\"end\":{{\"blobs\":1,\"entries\":1,\"state\":1,\"stats\":2}}}}\n",
        ),
        d = digest,
        c = counts,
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
    refused(&dump.replace("\"version\":2", "\"version\":1"), "version 1");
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
        .replace("\"entries\":3,", "\"entries\":4,");
    refused(&doubled, "dump line 6: the entry npm/");
    refused(&doubled, "appears twice");
    // A state document or a stats row twice, counted twice by the end record too.
    let doc_line = lines
        .iter()
        .position(|l| l.starts_with("{\"state\""))
        .unwrap();
    let mut doubled = lines.clone();
    doubled.insert(doc_line + 1, lines[doc_line]);
    let doubled = doubled.join("\n").replace("\"state\":2,", "\"state\":3,");
    refused(
        &doubled,
        &format!("dump line {}: the state document", doc_line + 2),
    );
    let row_line = lines
        .iter()
        .position(|l| l.starts_with("{\"stats\""))
        .unwrap();
    let mut doubled = lines.clone();
    doubled.insert(row_line + 1, lines[row_line]);
    let doubled = doubled.join("\n").replace("\"stats\":9}", "\"stats\":10}");
    refused(
        &doubled,
        &format!("dump line {}: the stats row (hour", row_line + 2),
    );
    refused(
        &dump.replace("\"cache\":\"npm\"", "\"cache\":\"Not A Name\""),
        "cache name",
    );
    refused(
        &dump.replace("\"size\":10,", "\"size\":\"ten\","),
        "dump line",
    );
    refused("{\"dump\":{\"version\":2},\"extra\":1}", "dump line 1");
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
        "{{\"dump\":{{\"version\":2}}}}\n{{\"blob\":{{\"digest\":\"{digest}\",\"size\":5,\"last_used_ns\":1,\"orphaned_at_ns\":null}}}}\n{{\"end\":{{\"blobs\":1,\"entries\":0,\"state\":0,\"stats\":0}}}}\n"
    );
    let path = dirs.path("store.redb");
    import(dump.as_bytes(), &path).unwrap();
    let store = open(&path).await;
    let orphans = collect(store.orphans(std::time::SystemTime::now() + Duration::from_secs(1)))
        .await
        .unwrap();
    assert_eq!(
        orphans.iter().map(|o| o.digest).collect::<Vec<_>>(),
        [digest]
    );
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
