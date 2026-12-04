//! The PostgreSQL store beyond the conformance suite: exact counts under many concurrent writers
//! on several pools (replicas), the dump moving between redb and PostgreSQL both ways, imports
//! that refuse, and TLS. Skipped, with a message, where no server is configured.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use cachedaddy_api::{
    ByteSize, Bytes, CacheKey, CacheName, Digest, Dimension, Entry, EntryKey, Error, EvictionView,
    Headers, MetadataStore, Period, StatsCounts, StatsFlush, StatsQuery, StatsRow, Touch,
    Validators, Victims,
};
use cachedaddy_conformance::support::{collect, sha256};
use cachedaddy_meta_pg::testing::{Scratch, skip};
use cachedaddy_meta_pg::{PgMetadataStore, check_counts, export_from, import_into, retried};
use cachedaddy_meta_redb::RedbMetadataStore;

macro_rules! skip_without_a_server {
    () => {
        if let Some(reason) = skip() {
            println!("skipped: {reason}");
            return;
        }
    };
}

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
    headers.append("x-note", "repeated");
    Entry {
        digest,
        size,
        headers,
        validators: Validators {
            etag: Some("\"abc\"".to_owned()),
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned()),
        },
        fetched_at: UNIX_EPOCH + Duration::from_secs(secs),
        last_used: UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_nanos(5),
        group: Some("left-pad".to_owned()),
    }
}

/// A store and its schema, dropped together.
struct Store {
    store: PgMetadataStore,
    _scratch: Scratch,
}

async fn fresh() -> Store {
    let scratch = Scratch::new();
    Store {
        store: PgMetadataStore::open(&scratch.connection()).await.unwrap(),
        _scratch: scratch,
    }
}

/// xorshift64*, for reproducible choices.
struct Choices(u64);

impl Choices {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
    }
}

const CACHES: [&str; 2] = ["npm", "pypi"];

fn blob(n: u64) -> Digest {
    sha256(&n.to_be_bytes())
}

fn blob_size(n: u64) -> u64 {
    100 * (n + 1)
}

fn pick(choose: &mut Choices) -> EntryKey {
    let cache = if choose.below(2) == 0 {
        CACHES[0]
    } else {
        CACHES[1]
    };
    key(cache, &format!("k{}", choose.below(24)))
}

/// One random call, of the kind and over the rows `choose` picks.
async fn random_call(
    store: &PgMetadataStore,
    choose: &mut Choices,
    secs: u64,
) -> cachedaddy_api::Result<()> {
    let now = UNIX_EPOCH + Duration::from_secs(secs);
    match choose.below(100) {
        0..40 => {
            let k = pick(choose);
            let n = choose.below(10);
            store.put_entry(k, entry(blob(n), blob_size(n), secs)).await
        }
        40..55 => {
            let touches = (0..5)
                .map(|_| Touch {
                    key: pick(choose),
                    at: now,
                })
                .collect();
            store.touch(touches).await
        }
        55..70 => {
            let entries = (0..=choose.below(3)).map(|_| pick(choose)).collect();
            let victims = Victims {
                entries,
                blobs: Vec::new(),
            };
            store.evict(victims, now).await.map(drop)
        }
        70..80 => {
            let victims = Victims {
                entries: Vec::new(),
                blobs: vec![blob(choose.below(10))],
            };
            store.evict(victims, now).await.map(drop)
        }
        80..90 => store.forget_orphan(blob(choose.below(10))).await.map(drop),
        _ => {
            let (a, b) = (choose.below(10), choose.below(12));
            let blobs = vec![(blob(a), blob_size(a)), (blob(b), blob_size(b))];
            store.adopt_orphans(blobs, now).await.map(drop)
        }
    }
}

/// Four replicas, each its own pool on one schema (opened, and so migrated, at the same moment),
/// with twelve writers each making 150 random calls over a few keys and blobs: puts, renewals and
/// replacements, touches, evictions of entries and of blobs, forgets and adoptions, all racing on
/// the same rows. Afterwards every count the store keeps equals the one recomputed from its rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replicas_keep_counts_exact_under_concurrent_writers() {
    skip_without_a_server!();
    let scratch = Scratch::new();
    let opening: Vec<_> = (0..4)
        .map(|_| {
            let connection = scratch.connection();
            tokio::spawn(async move { PgMetadataStore::open(&connection).await })
        })
        .collect();
    let mut replicas = Vec::new();
    for opened in opening {
        replicas.push(Arc::new(opened.await.unwrap().unwrap()));
    }
    let deadlocks = || async {
        // The database's, so other sessions' count too; for the record, not asserted.
        sqlx::query_scalar::<_, i64>(
            "select deadlocks from pg_stat_database where datname = current_database()",
        )
        .fetch_one(replicas[0].pool())
        .await
        .unwrap()
    };
    let deadlocks_before = deadlocks().await;
    let started = std::time::Instant::now();
    let clock = Arc::new(AtomicU64::new(1_000));
    let mut writers = Vec::new();
    for (r, replica) in (0u64..).zip(&replicas) {
        for w in 0..12u64 {
            let store = Arc::clone(replica);
            let clock = Arc::clone(&clock);
            let mut choose = Choices(0x9e37_79b9_7f4a_7c15 ^ (r << 32 | w) | 1);
            writers.push(tokio::spawn(async move {
                for call in 0..150 {
                    let secs = clock.fetch_add(1, Ordering::Relaxed);
                    random_call(&store, &mut choose, secs)
                        .await
                        .unwrap_or_else(|error| {
                            panic!("replica {r} writer {w} call {call}: {error}")
                        });
                }
            }));
        }
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let store = &replicas[0];
    assert_eq!(
        check_counts(store.pool()).await.unwrap(),
        Vec::<String>::new()
    );
    // The views agree with the rows too.
    let entries: i64 = sqlx::query_scalar("select count(*) from entries")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let mut listed = 0;
    for cache in CACHES {
        listed += collect(store.entries_by_last_used(CacheName::new(cache).unwrap()))
            .await
            .unwrap()
            .len();
    }
    assert_eq!(listed, usize::try_from(entries).unwrap());
    let elapsed = started.elapsed();
    // Statistics reach the shared counters within a second or so.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    println!(
        "7200 calls in {elapsed:?}; left {entries} entries, {} bytes, {} orphaned; deadlocks in \
         the database meanwhile: {}",
        store.total_size().await.unwrap(),
        store.orphaned_size().await.unwrap(),
        deadlocks().await - deadlocks_before
    );
    // The lock order leaves PostgreSQL nothing to abort: no call needed its retry.
    assert_eq!(
        retried(),
        0,
        "transactions PostgreSQL aborted and that were retried"
    );
}

async fn redb(path: &Path) -> RedbMetadataStore {
    RedbMetadataStore::open(path.to_owned(), ByteSize(4 << 20))
        .await
        .unwrap()
}

/// The stats one flush adds in `hour`: a cache row with a storage level, a group's, a client's.
fn flush(hour: u64) -> StatsFlush {
    let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    let npm = CacheName::new("npm").unwrap();
    let row = |dimension, requests| StatsRow {
        start: at(hour),
        cache: npm.clone(),
        dimension,
        counts: StatsCounts {
            requests,
            hits: requests - 1,
            bytes_served: requests * 100,
            ..StatsCounts::default()
        },
    };
    let mut cache = row(Dimension::Cache, 5);
    cache.counts.upstream_bytes = 77;
    cache.counts.storage_bytes = Some(30);
    StatsFlush {
        hour: at(hour),
        day: at(hour - hour % 86_400),
        rows: vec![
            cache,
            row(Dimension::Group("left-pad".to_owned()), 3),
            row(Dimension::Client("office".to_owned()), 2),
        ],
    }
}

/// Two caches sharing a blob, a renewed entry, a touch, an orphan, two state documents (one not
/// UTF-8) and stats rows in two hours of one day.
async fn populate(store: &dyn MetadataStore) {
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
        .put_entry(key("npm", "/b"), entry(b, 20, 350))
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

/// What eviction and the core can see of a store, to compare two stores by.
async fn observe(store: &dyn MetadataStore) -> Vec<String> {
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

/// redb, exported, imported into PostgreSQL and exported again gives the same dump, byte for
/// byte, and a store that answers every query the same; that dump imported into a new redb store
/// does too. So `cachedaddy meta export` and `import` move metadata between the two both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dumps_move_between_redb_and_postgres_both_ways() {
    skip_without_a_server!();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.redb");
    populate(&redb(&source).await).await;
    let from_redb = {
        let mut out = Vec::new();
        cachedaddy_meta_redb::export(&source, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    let pg = fresh().await;
    import_into(pg.store.pool(), from_redb.as_bytes(), "test")
        .await
        .unwrap();
    let mut out = Vec::new();
    export_from(pg.store.pool(), &mut out).await.unwrap();
    let from_pg = String::from_utf8(out).unwrap();
    assert_eq!(from_pg, from_redb, "the same dump from either backend");
    let source_store = redb(&source).await;
    assert_eq!(observe(&pg.store).await, observe(&source_store).await);
    assert_eq!(
        check_counts(pg.store.pool()).await.unwrap(),
        Vec::<String>::new()
    );
    drop(source_store);

    let back = dir.path().join("back.redb");
    cachedaddy_meta_redb::import(from_pg.as_bytes(), &back).unwrap();
    let mut out = Vec::new();
    cachedaddy_meta_redb::export(&back, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), from_redb);
    assert_eq!(observe(&redb(&back).await).await, observe(&pg.store).await);
}

/// The PostgreSQL store, populated through its own calls, exports the dump redb would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_populated_on_postgres_exports_as_redb_would() {
    skip_without_a_server!();
    let pg = fresh().await;
    populate(&pg.store).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twin.redb");
    populate(&redb(&path).await).await;
    let mut ours = Vec::new();
    export_from(pg.store.pool(), &mut ours).await.unwrap();
    let mut theirs = Vec::new();
    cachedaddy_meta_redb::export(&path, &mut theirs).unwrap();
    assert_eq!(
        String::from_utf8(ours).unwrap(),
        String::from_utf8(theirs).unwrap()
    );
}

/// An import refuses a store that holds anything, and changes nothing; a bad dump changes
/// nothing either; a blob the dump calls referenced that no entry refers to is orphaned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_refuse_and_leave_the_store_as_they_found_it() {
    skip_without_a_server!();
    let pg = fresh().await;
    populate(&pg.store).await;
    let mut dump = Vec::new();
    export_from(pg.store.pool(), &mut dump).await.unwrap();
    let before = observe(&pg.store).await;
    match import_into(pg.store.pool(), dump.as_slice(), "test").await {
        Err(Error::Invalid(message)) => assert!(message.contains("exists"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(observe(&pg.store).await, before);

    let empty = fresh().await;
    let text = String::from_utf8(dump).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let truncated = lines[..lines.len() - 1].join("\n");
    let doubled = {
        let mut doubled = lines.clone();
        doubled.insert(5, lines[4]);
        doubled
            .join("\n")
            .replace("\"entries\":3,", "\"entries\":4,")
    };
    // A stats row twice, counted twice by the end record too: only the store can tell.
    let doubled_stats = {
        let at = lines
            .iter()
            .position(|l| l.starts_with("{\"stats\""))
            .unwrap();
        let mut doubled = lines.clone();
        doubled.insert(at + 1, lines[at]);
        doubled.join("\n").replace("\"stats\":9}", "\"stats\":10}")
    };
    for (bad, expected) in [
        (truncated.as_str(), "truncated"),
        (doubled.as_str(), "appears twice"),
        (doubled_stats.as_str(), "appears twice"),
    ] {
        match import_into(empty.store.pool(), bad.as_bytes(), "test").await {
            Err(Error::Invalid(message)) => assert!(message.contains(expected), "{message}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(empty.store.total_size().await.unwrap(), 0);
        assert_eq!(
            empty
                .store
                .state("acme/account/00ff".to_owned())
                .await
                .unwrap(),
            None
        );
        assert!(
            empty
                .store
                .get_entry(key("npm", "/a"))
                .await
                .unwrap()
                .is_none()
        );
    }

    let digest = sha256(b"lonely");
    let unmarked = format!(
        "{{\"dump\":{{\"version\":2}}}}\n{{\"blob\":{{\"digest\":\"{digest}\",\"size\":5,\"last_used_ns\":1,\"orphaned_at_ns\":null}}}}\n{{\"end\":{{\"blobs\":1,\"entries\":0,\"state\":0,\"stats\":0}}}}\n"
    );
    import_into(empty.store.pool(), unmarked.as_bytes(), "test")
        .await
        .unwrap();
    let later = UNIX_EPOCH + Duration::from_hours(24 * 365 * 300);
    let orphans = collect(empty.store.orphans(later)).await.unwrap();
    assert_eq!(
        orphans.iter().map(|o| o.digest).collect::<Vec<_>>(),
        [digest]
    );
    assert_eq!(empty.store.orphaned_size().await.unwrap(), 5);
    assert!(empty.store.forget_orphan(digest).await.unwrap());
    assert_eq!(empty.store.total_size().await.unwrap(), 0);
}

/// Where the server's certificate needs a CA of its own (`CACHEDADDY_TEST_PG_CA_FILE`), opening
/// without it fails on the certificate, and with it succeeds (every other test here connects with
/// it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_ca_is_needed_and_enough() {
    skip_without_a_server!();
    let scratch = Scratch::new();
    let mut connection = scratch.connection();
    if connection.ca_file.is_none() {
        println!("skipped: the server's certificate needs no CA of its own here");
        return;
    }
    PgMetadataStore::open(&connection).await.unwrap();
    connection.ca_file = None;
    let error = PgMetadataStore::open(&connection).await.unwrap_err();
    let message = error.to_string();
    assert!(
        matches!(error, Error::Unavailable(_)) && message.contains("certificate"),
        "{message}"
    );
}
