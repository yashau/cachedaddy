//! The handover in process: the redb store released and opened again, and the control protocol
//! between a serving process and one taking over, each side played by a task.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    ByteSize, CacheKey, CacheName, Digest, Entry, EntryKey, Error, EvictionView as _, Headers,
    MetadataStore, Validators,
};
use cachedaddy_meta_redb::RedbMetadataStore;
use tokio::task::JoinHandle;

use super::{
    Control, Drained, HandoverError, Opener, Releasable, Store, migration_warning, take_over,
};

const SECOND: Duration = Duration::from_secs(1);

async fn open_redb(path: &Path) -> cachedaddy_api::Result<Arc<dyn MetadataStore>> {
    Ok(Arc::new(RedbMetadataStore::open(path.to_owned(), ByteSize(1 << 20)).await?) as Arc<_>)
}

fn redb_opener(path: &Path) -> Opener {
    let path = path.to_owned();
    Arc::new(move || {
        let path = path.clone();
        Box::pin(async move { open_redb(&path).await })
    })
}

fn key(name: &str) -> EntryKey {
    EntryKey {
        cache: CacheName::new("files").unwrap(),
        key: CacheKey::new(name),
    }
}

fn entry(n: u8) -> Entry {
    Entry {
        digest: Digest::from_bytes([n; 32]),
        size: u64::from(n),
        headers: Headers::new(),
        validators: Validators {
            etag: None,
            last_modified: None,
        },
        fetched_at: SystemTime::UNIX_EPOCH + Duration::from_secs(u64::from(n)),
        last_used: SystemTime::UNIX_EPOCH + Duration::from_secs(u64::from(n)),
        group: None,
    }
}

/// Whether another process (here: another handle in this one) can open the store: redb locks
/// the file, so only once it is closed.
async fn can_open(path: &Path) -> bool {
    match open_redb(path).await {
        Ok(_) => true,
        Err(Error::Unavailable(_)) => false,
        Err(error) => panic!("opening the store: {error}"),
    }
}

async fn next<T>(stream: &mut cachedaddy_api::BoxStream<'_, T>) -> Option<T> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

/// A serving process's redb store, released and opened by a handover.
struct Old {
    _scratch: tempfile::TempDir,
    db: PathBuf,
    socket: PathBuf,
    store: Store,
    control: Arc<Control>,
}

impl Old {
    async fn start() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("metadata.redb");
        let socket = scratch.path().join("handover.sock");
        let releasable = Arc::new(Releasable::new(open_redb(&db).await.unwrap()));
        releasable.put_entry(key("kept"), entry(1)).await.unwrap();
        let store = Store {
            releasable,
            opener: redb_opener(&db),
        };
        let control = Arc::new(Control::bind(&socket).await.unwrap());
        Self {
            _scratch: scratch,
            db,
            socket,
            store,
            control,
        }
    }

    /// Serves handovers with `timeout`; the task ends when one asks it to drain.
    fn serve(&self, timeout: Duration) -> JoinHandle<()> {
        let control = Arc::clone(&self.control);
        let store = self.store.clone();
        tokio::spawn(async move { control.serve(&store, timeout).await })
    }

    /// Waits up to 5 s for the store to be open again.
    async fn reopened(&self) {
        let deadline = tokio::time::Instant::now() + 5 * SECOND;
        while self.store.releasable.is_released() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the store was never opened again"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[tokio::test]
async fn a_released_store_lets_another_process_open_it_and_is_restored_after() {
    let old = Old::start().await;
    let store = &old.store.releasable;
    assert!(store.exclusive());
    assert!(!can_open(&old.db).await, "redb is held by the open store");

    assert!(store.release(5 * SECOND).await);
    assert!(store.is_released());
    // Without it: nothing is found, so a request is fetched; nothing is recorded.
    assert!(store.get_entry(key("kept")).await.unwrap().is_none());
    let refused = store.put_entry(key("new"), entry(2)).await;
    assert!(matches!(refused, Err(Error::Unavailable(_))), "{refused:?}");
    assert!(matches!(
        store.total_size().await,
        Err(Error::Unavailable(_))
    ));
    // The process taking over opens it, records an entry, and lets it go again.
    let new = open_redb(&old.db).await.unwrap();
    new.put_entry(key("new"), entry(2)).await.unwrap();
    drop(new);

    store.restore(open_redb(&old.db).await.unwrap());
    assert!(!store.is_released());
    assert_eq!(store.get_entry(key("kept")).await.unwrap(), Some(entry(1)));
    assert_eq!(store.get_entry(key("new")).await.unwrap(), Some(entry(2)));
}

#[tokio::test]
async fn a_stream_reading_the_store_does_not_hold_it_past_its_release() {
    let old = Old::start().await;
    let store = &old.store.releasable;
    for n in 2..6 {
        store
            .put_entry(key(&format!("e{n}")), entry(n))
            .await
            .unwrap();
    }
    let mut stream = store.entries_by_last_used(CacheName::new("files").unwrap());
    assert!(next(&mut stream).await.unwrap().is_ok());
    // The reader is still there, mid-stream: the store closes anyway, and the stream says why.
    assert!(store.release(5 * SECOND).await, "the stream held the store");
    assert!(can_open(&old.db).await);
    let mut ended = None;
    while let Some(item) = next(&mut stream).await {
        if let Err(error) = item {
            ended = Some(error);
        }
    }
    assert!(matches!(ended, Some(Error::Unavailable(_))), "{ended:?}");
}

#[tokio::test]
async fn a_new_process_that_fails_to_start_leaves_the_old_one_serving_with_its_store() {
    let old = Old::start().await;
    let serving = old.serve(10 * SECOND);
    let takeover = take_over(&old.socket, 5 * SECOND).await.unwrap();
    assert!(old.store.releasable.is_released());
    // The new process opens the store, then fails (its startup, say) and exits.
    let new = open_redb(&old.db).await.unwrap();
    drop(new);
    drop(takeover);
    old.reopened().await;
    let store = &old.store.releasable;
    assert_eq!(store.get_entry(key("kept")).await.unwrap(), Some(entry(1)));
    store.put_entry(key("after"), entry(3)).await.unwrap();
    assert!(!serving.is_finished(), "the old process stopped serving");
    // And it takes the next handover.
    let takeover = take_over(&old.socket, 5 * SECOND).await.unwrap();
    assert!(old.store.releasable.is_released());
    assert_eq!(takeover.drain(5 * SECOND).await.unwrap(), Drained::Draining);
    tokio::time::timeout(5 * SECOND, serving)
        .await
        .expect("the old process was told to drain")
        .unwrap();
}

#[tokio::test]
async fn a_ready_new_process_tells_the_old_one_to_drain_and_takes_the_socket_path() {
    let old = Old::start().await;
    let serving = old.serve(10 * SECOND);
    let takeover = take_over(&old.socket, 5 * SECOND).await.unwrap();
    let new_store = super::open(&redb_opener(&old.db), 5 * SECOND)
        .await
        .unwrap();
    let mut new_control = Control::bind_beside(&old.socket).unwrap();
    assert_eq!(takeover.drain(5 * SECOND).await.unwrap(), Drained::Draining);
    tokio::time::timeout(5 * SECOND, serving)
        .await
        .expect("the old process was told to drain")
        .unwrap();
    new_control.install().unwrap();
    // The old process leaves the new one's socket at its exit; the store stays the new one's.
    old.control.remove();
    assert!(old.socket.exists());
    assert!(old.store.releasable.is_released());
    assert_eq!(
        new_store.get_entry(key("kept")).await.unwrap(),
        Some(entry(1))
    );
    // A third process finds the new one serving there.
    let refused = Control::bind(&old.socket).await;
    assert!(
        matches!(refused, Err(HandoverError::Busy(_))),
        "{refused:?}"
    );
    new_control.remove();
    assert!(!old.socket.exists());
}

#[tokio::test]
async fn the_old_process_gives_up_on_a_new_one_not_ready_in_time() {
    let old = Old::start().await;
    let _serving = old.serve(Duration::from_millis(300));
    let mut takeover = take_over(&old.socket, 5 * SECOND).await.unwrap();
    // The new process holds the store and never gets ready.
    let new = open_redb(&old.db).await.unwrap();
    tokio::time::timeout(5 * SECOND, takeover.aborted())
        .await
        .expect("the old process never gave up");
    // It cannot open the store until the new process lets it go.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(old.store.releasable.is_released());
    drop(new);
    old.reopened().await;
    assert!(matches!(
        takeover.drain(5 * SECOND).await,
        Err(HandoverError::Aborted)
    ));
}

#[tokio::test]
async fn a_shared_store_stays_open_through_a_handover() {
    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("handover.sock");
    let releasable = Arc::new(Releasable::new(Arc::new(crate::dummy::shared())));
    assert!(!releasable.exclusive());
    // Its budgets are shared through it, not counted in this process alone.
    let take = cachedaddy_api::BudgetTake {
        key: "test".to_owned(),
        limit: 10,
        window: Duration::from_mins(1),
        want: 3,
    };
    let grant = releasable.take_budget(take).await.unwrap();
    assert_eq!(grant.map(|grant| grant.granted), Some(3));
    let store = Store {
        releasable: Arc::clone(&releasable),
        opener: Arc::new(|| Box::pin(async { panic!("a shared store is never opened again") })),
    };
    let control = Control::bind(&socket).await.unwrap();
    let serving = tokio::spawn(async move { control.serve(&store, 5 * SECOND).await });
    let takeover = take_over(&socket, 5 * SECOND).await.unwrap();
    assert!(!releasable.is_released());
    assert_eq!(takeover.drain(5 * SECOND).await.unwrap(), Drained::Draining);
    serving.await.unwrap();
}

#[tokio::test]
async fn a_process_is_refused_a_socket_another_serves_on_but_takes_one_left_behind() {
    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("handover.sock");
    let first = Control::bind(&socket).await.unwrap();
    assert!(matches!(
        Control::bind(&socket).await,
        Err(HandoverError::Busy(_))
    ));
    // Killed: its socket stays behind, with nothing listening.
    drop(first);
    assert!(socket.exists());
    let second = Control::bind(&socket).await.unwrap();
    // Nothing to take over from once it has gone.
    second.remove();
    assert!(matches!(
        take_over(&socket, SECOND).await,
        Err(HandoverError::NoProcess { .. })
    ));
    std::fs::write(&socket, "not a socket").unwrap();
    assert!(matches!(
        Control::bind(&socket).await,
        Err(HandoverError::NotASocket(_))
    ));
}

#[test]
fn queued_connections_are_warned_about_unless_they_migrate() {
    assert_eq!(migration_warning(&Ok("1\n".to_owned())), None);
    let off = migration_warning(&Ok("0\n".to_owned())).unwrap();
    assert!(off.contains("tcp_migrate_req is 0"), "{off}");
    let missing =
        migration_warning(&Err(std::io::Error::from(std::io::ErrorKind::NotFound))).unwrap();
    assert!(missing.contains("Linux 5.14"), "{missing}");
}
