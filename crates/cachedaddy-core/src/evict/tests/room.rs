//! The sweep short of room: below `free_space_low`, or after a write found the disk full, the
//! oldest orphans go before their grace is out, down to `orphan_grace_min` and no further, and
//! only as many as free the shortfall; with room, none does. The blob store is wrapped to report
//! whatever room a test sets, so nothing here depends on the disk the tests run on. The wrapper
//! hides that a filesystem's open reads outlive a delete, so the stores here stand for ones other
//! processes may read, and keep `orphan_grace_min`; [`single`] stores show a single node's
//! sweep, which has no such floor, and [`one_machine`] stores processes sharing a filesystem on
//! one machine, which the blob store tells the sweep has none either.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Acquired, BlobStore, BoxFuture, BoxStream, ByteRange, ByteSize, ByteStream, Digest,
    HumanDuration, LeaseKey, MetadataStore, Result, Space, Victims,
};
use cachedaddy_conformance::support::sha256;

use super::{
    Gate, Gated, Pass, Store, eventually, evictor_with, key, limits, metric, mins, test_cache,
};
use crate::fetch::tests::{Harness, Reply, Setup};
use crate::settings::{self, SpaceMark};

/// The room a [`Roomy`] store reports; the spool's disk's too when `spool_disk`.
#[derive(Debug)]
struct Room {
    total: u64,
    available: AtomicU64,
    spool_disk: bool,
    /// The silences the sweep asked [`BlobStore::every_read_outlives_delete`] with.
    asked: Mutex<Vec<Duration>>,
}

impl Room {
    fn new(total: u64, available: u64) -> Arc<Self> {
        Arc::new(Self {
            total,
            available: AtomicU64::new(available),
            spool_disk: false,
            asked: Mutex::default(),
        })
    }

    /// Room the spool shares: the store reports its real disk's device.
    fn with_spool(total: u64, available: u64) -> Arc<Self> {
        Arc::new(Self {
            total,
            available: AtomicU64::new(available),
            spool_disk: true,
            asked: Mutex::default(),
        })
    }
}

/// A blob store that reports the room `room` says, and otherwise is `inner`; its open reads
/// outlive a delete if `outlive` says so, and it answers whether a delete cuts no read anywhere
/// as `inner` does if `every` says so (else no).
#[derive(Debug)]
struct Roomy {
    inner: Arc<dyn BlobStore>,
    room: Arc<Room>,
    outlive: bool,
    every: bool,
}

impl BlobStore for Roomy {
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
            let device = if self.room.spool_disk {
                self.inner.space().await?.and_then(|space| space.device)
            } else {
                None
            };
            Ok(Some(Space {
                total: self.room.total,
                available: self.room.available.load(Ordering::SeqCst),
                device,
            }))
        })
    }
    fn open_reads_outlive_delete(&self) -> bool {
        self.outlive && self.inner.open_reads_outlive_delete()
    }
    fn every_read_outlives_delete(&self, silent: Duration) -> BoxFuture<'_, Result<bool>> {
        self.room.asked.lock().unwrap().push(silent);
        if self.every {
            self.inner.every_read_outlives_delete(silent)
        } else {
            Box::pin(std::future::ready(Ok(false)))
        }
    }
}

/// Grace 10 minutes, at least 1 minute short of room, which is below 10%.
fn short_of_room() -> settings::Eviction {
    settings::Eviction {
        orphan_grace: HumanDuration(mins(10)),
        orphan_grace_min: HumanDuration(mins(1)),
        free_space_low: SpaceMark::Percent(10),
        ..settings::Eviction::default()
    }
}

/// A store whose blob store reports `room`, standing for one other processes may read.
async fn roomy(room: &Arc<Room>) -> Store {
    let room = Arc::clone(room);
    Store::with(move |inner| {
        Arc::new(Roomy {
            inner,
            room,
            outlive: false,
            every: false,
        })
    })
    .await
}

/// A single node's store whose blob store reports `room`: redb, which one process holds, over
/// a filesystem, whose open reads outlive a delete.
async fn single(room: &Arc<Room>) -> Store {
    let room = Arc::clone(room);
    Store::with(move |inner| {
        Arc::new(Roomy {
            inner,
            room,
            outlive: true,
            every: false,
        })
    })
    .await
}

/// A store whose blob store reports `room`, standing for processes on one machine sharing its
/// filesystem (replicas or a handover with PostgreSQL metadata): the filesystem store answers
/// whether a delete cuts no read anywhere from its `readers/`.
async fn one_machine(room: &Arc<Room>) -> Store {
    let room = Arc::clone(room);
    Store::with(move |inner| {
        Arc::new(Roomy {
            inner,
            room,
            outlive: false,
            every: true,
        })
    })
    .await
}

/// Stores `size` bytes from `seed` for an entry `k` of cache `a`, then evicts it as of `ago`, so
/// its blob is an orphan orphaned then.
async fn orphan(s: &Store, k: &str, seed: u64, size: u64, ago: Duration) -> Digest {
    let digest = s.put("a", k, seed, size, ago).await;
    s.metadata
        .evict(
            Victims {
                entries: vec![key("a", k)],
                blobs: Vec::new(),
            },
            SystemTime::now() - ago,
        )
        .await
        .unwrap();
    digest
}

async fn stored(s: &Store, digest: Digest) -> bool {
    s.blob.head(digest).await.unwrap().is_some()
}

/// `cachedaddy.orphans.grace`, in seconds.
fn grace_in_effect(metrics: &crate::Metrics) -> f64 {
    metrics
        .render()
        .unwrap()
        .lines()
        .find(|line| line.starts_with("cachedaddy_orphans_grace_seconds"))
        .and_then(|line| line.rsplit(' ').next()?.parse().ok())
        .expect("the grace in effect is recorded")
}

#[tokio::test]
async fn short_of_room_the_oldest_orphans_go_early_until_the_shortfall_is_freed() {
    // 50 bytes left of 1000: 50 short of the 10% mark.
    let room = Room::new(1000, 50);
    let s = roomy(&room).await;
    let past = orphan(&s, "past", 1, 10, mins(20)).await;
    let oldest = orphan(&s, "oldest", 2, 30, mins(9)).await;
    let older = orphan(&s, "older", 3, 30, mins(8)).await;
    let old = orphan(&s, "old", 4, 30, mins(7)).await;
    let young = orphan(&s, "young", 5, 30, Duration::from_secs(10)).await;
    let live = s.put("a", "live", 6, 30, mins(0)).await;

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 3);
    // Past its grace, then the oldest within it until 50 bytes are freed (10 + 30 + 30).
    assert!(!stored(&s, past).await);
    assert!(!stored(&s, oldest).await, "the oldest went early");
    assert!(!stored(&s, older).await, "the next oldest went early");
    assert!(stored(&s, old).await, "the shortfall was freed before it");
    assert!(stored(&s, young).await);
    assert!(stored(&s, live).await, "a live blob is not an orphan");
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 60);

    assert_eq!(
        metric(
            &s.metrics,
            "cachedaddy_orphans_early_sweeps_total",
            &[("trigger", "free-space")]
        ),
        1
    );
    assert_eq!(
        metric(
            &s.metrics,
            "cachedaddy_orphans_deleted_early_bytes_total",
            &[]
        ),
        60
    );
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_deleted_total", &[]),
        3
    );
    let grace = grace_in_effect(&s.metrics);
    assert!(
        (480.0..490.0).contains(&grace),
        "the youngest deleted was 8 minutes old: {grace}"
    );
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_pending_bytes", &[]),
        60
    );
}

#[tokio::test]
async fn the_grace_never_shortens_below_the_minimum() {
    // No room at all: as short as can be.
    let room = Room::new(1000, 0);
    let s = roomy(&room).await;
    let past_min = orphan(&s, "past-min", 1, 30, mins(2)).await;
    let within_min = orphan(&s, "within-min", 2, 30, Duration::from_secs(30)).await;

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, past_min).await);
    assert!(
        stored(&s, within_min).await,
        "younger than orphan_grace_min"
    );
    assert!(grace_in_effect(&s.metrics) >= 60.0);

    // Nothing else may go yet: the grace in effect is the minimum.
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, within_min).await);
    assert!((grace_in_effect(&s.metrics) - 60.0).abs() < f64::EPSILON);

    // A full disk shortens it no further.
    s.fetcher.eviction_parts().pins.disk_full();
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, within_min).await, "not even for a full disk");
}

/// On a single node nothing outside the process can be reading an orphan, so short of room the
/// oldest go whatever their age, down to one orphaned just now, and only what a read here uses
/// stays, until the read ends. What orphans hold on the disk is then what was orphaned since the
/// last pass, not `orphan_grace_min` of churn.
#[tokio::test]
async fn on_a_single_node_short_of_room_orphans_go_whatever_their_age() {
    let room = Room::new(1000, 0);
    let s = single(&room).await;
    let past_min = orphan(&s, "past-min", 1, 30, mins(2)).await;
    let within_min = orphan(&s, "within-min", 2, 30, Duration::from_secs(30)).await;
    let read = orphan(&s, "read", 3, 30, Duration::from_secs(5)).await;
    let just = orphan(&s, "just", 4, 30, Duration::ZERO).await;
    let pins = s.fetcher.eviction_parts().pins;
    let (reading, _) = pins.pin(None, Some(read)).await;

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 3);
    assert!(!stored(&s, past_min).await);
    assert!(
        !stored(&s, within_min).await,
        "younger than orphan_grace_min, and gone"
    );
    assert!(!stored(&s, just).await, "orphaned just now, and gone");
    assert!(stored(&s, read).await, "in use here: kept");
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 30);
    assert!(
        grace_in_effect(&s.metrics) < 60.0,
        "the grace in effect went below orphan_grace_min"
    );

    // The read ends: a full disk takes it too.
    drop(reading);
    pins.disk_full();
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, read).await);
    assert_eq!(s.metadata.orphaned_size().await.unwrap(), 0);
}

/// Processes sharing a filesystem on one machine: an open file outlives its unlink whichever of
/// them unlinks it, and a read not yet open finds the blob gone and fetches it again, so the
/// blob store says a delete cuts no read anywhere. Short of room the oldest orphans then go
/// whatever their age, as on a single node, and only what a read here uses stays. The store is
/// asked once the orphans are listed, a process silent for `orphan_grace_min` taken to be gone.
#[tokio::test]
async fn on_one_machine_short_of_room_orphans_go_whatever_their_age() {
    let room = Room::new(1000, 0);
    let s = one_machine(&room).await;
    let past_min = orphan(&s, "past-min", 1, 30, mins(2)).await;
    let within_min = orphan(&s, "within-min", 2, 30, Duration::from_secs(30)).await;
    let read = orphan(&s, "read", 3, 30, Duration::from_secs(5)).await;
    let just = orphan(&s, "just", 4, 30, Duration::ZERO).await;
    let (reading, _) = s.fetcher.eviction_parts().pins.pin(None, Some(read)).await;

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 3);
    assert!(!stored(&s, past_min).await);
    assert!(
        !stored(&s, within_min).await,
        "younger than orphan_grace_min, and gone"
    );
    assert!(!stored(&s, just).await, "orphaned just now, and gone");
    assert!(stored(&s, read).await, "in use here: kept");
    assert!(
        grace_in_effect(&s.metrics) < 60.0,
        "the grace in effect went below orphan_grace_min"
    );
    assert_eq!(*room.asked.lock().unwrap(), [mins(1)]);
    drop(reading);
}

/// A process on another kernel showed itself in the store's `readers/` (a replica on another
/// machine over a network filesystem): a delete could cut its read, so orphans younger than
/// `orphan_grace_min` stay, short of room or with a full disk. Once it has been silent past the
/// floor and three heartbeats, they go.
#[tokio::test]
async fn another_kernel_reading_keeps_the_floor_until_it_falls_silent() {
    let room = Room::new(1000, 0);
    let s = one_machine(&room).await;
    let past_min = orphan(&s, "past-min", 1, 30, mins(2)).await;
    let within_min = orphan(&s, "within-min", 2, 30, Duration::from_secs(30)).await;
    let other = s.dir.path().join("blobs/readers/another-kernel.1-2-3");
    let marker = std::fs::File::create(&other).unwrap();

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, past_min).await);
    assert!(
        stored(&s, within_min).await,
        "another kernel may read it: kept"
    );
    s.fetcher.eviction_parts().pins.disk_full();
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, within_min).await, "not even for a full disk");

    // Silent for the floor and three heartbeats: taken to be gone.
    marker
        .set_modified(SystemTime::now() - mins(1) - Duration::from_secs(31))
        .unwrap();
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, within_min).await);
}

#[tokio::test]
async fn with_room_no_orphan_goes_early() {
    // 100 bytes left of 1000: at the 10% mark, which is not below it.
    let room = Room::new(1000, 100);
    let s = roomy(&room).await;
    let old = orphan(&s, "old", 1, 30, mins(9)).await;

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, old).await, "within its grace, with room");
    assert!((grace_in_effect(&s.metrics) - 600.0).abs() < f64::EPSILON);
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_early_sweeps_total", &[]),
        0
    );

    // One byte under the mark: now it goes.
    room.available.store(99, Ordering::SeqCst);
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, old).await);
}

#[tokio::test]
async fn capacity_stands_in_for_a_store_that_cannot_tell_its_room() {
    // The plain filesystem store reports the test machine's disk; a mark of 0 bytes there would
    // never be short, so the capacity decides: 100 bytes, 90 stored, 10 left of a 20-byte mark.
    let s = Store::new().await;
    let old = orphan(&s, "old", 1, 30, mins(9)).await;
    let _live = s.put("a", "live", 2, 60, mins(0)).await;
    let settings = settings::Eviction {
        free_space_low: SpaceMark::Bytes(ByteSize(20)),
        capacity: Some(ByteSize(100)),
        ..short_of_room()
    };
    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, settings).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, old).await);
}

#[tokio::test]
async fn another_replicas_sweep_lease_keeps_this_one_from_sweeping_early() {
    let room = Room::new(1000, 0);
    let s = roomy(&room).await;
    let old = orphan(&s, "old", 1, 30, mins(9)).await;
    let coordinator = s.fetcher.eviction_parts().coordinator;
    let Acquired::Granted(sweeping) = coordinator.acquire(LeaseKey::Sweep).await.unwrap() else {
        panic!("the sweep's lease is free");
    };

    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, old).await, "another replica is sweeping");
    s.fetcher.eviction_parts().pins.disk_full();
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, old).await, "even for a full disk");
    assert_eq!(
        metric(&s.metrics, "cachedaddy_orphans_early_sweeps_total", &[]),
        0
    );

    coordinator.release(sweeping).await.unwrap();
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, old).await);
}

#[tokio::test]
async fn a_full_disk_counts_the_orphans_it_deletes_toward_its_emergency() {
    // Three live blobs of 100 bytes and the emergency's mark at 50%: 150 bytes to free. An
    // orphan of 100 within its grace goes first, so one live blob goes, not two.
    let s = Store::new().await;
    let orphaned = orphan(&s, "orphaned", 1, 100, mins(5)).await;
    for (n, k) in ["one", "two", "three"].into_iter().enumerate() {
        let n = n as u64;
        s.put("a", k, 10 + n, 100, mins(30 - n)).await;
    }
    let settings = settings::Eviction {
        low_water: 50,
        free_space_low: SpaceMark::Percent(0),
        ..short_of_room()
    };
    let none = limits(Vec::new(), None, 50);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, settings).await;
    s.fetcher.eviction_parts().pins.disk_full();
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 1,
            deleted: 1
        }
    );
    assert!(!stored(&s, orphaned).await);
    assert_eq!(
        s.keys("a").await,
        ["two", "three"],
        "the least recently used went"
    );
    assert_eq!(
        metric(
            &s.metrics,
            "cachedaddy_orphans_early_sweeps_total",
            &[("trigger", "disk-full")]
        ),
        1
    );

    // Orphans enough for the whole emergency: no entry goes.
    let s = Store::new().await;
    for (n, k) in ["x", "y"].into_iter().enumerate() {
        orphan(&s, k, 20 + n as u64, 100, mins(5)).await;
    }
    for (n, k) in ["one", "two", "three"].into_iter().enumerate() {
        s.put("a", k, 10 + n as u64, 100, mins(30)).await;
    }
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, settings).await;
    s.fetcher.eviction_parts().pins.disk_full();
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 0,
            deleted: 2
        }
    );
    assert_eq!(s.keys("a").await.len(), 3);
}

// ---------------------------------------------------------------------------------------------
// The orphan race, swept early: the same two races as at the full grace (`super`), with the
// grace far off and the blob store out of room, so only the early sweep can reach the blob.

/// The harness, gate, evictor and orphan of [`orphaned_hello_short_of_room`], and the room its
/// blob store reports.
type Orphaned = (Harness, Arc<Gate>, Arc<super::Evictor>, Digest, Arc<Room>);

/// A gated harness out of room with `/i/hello` committed and then evicted, so its blob is an
/// orphan well within its 10-minute grace; and an evictor that sweeps it early.
async fn orphaned_hello_short_of_room() -> Orphaned {
    let gate = Arc::new(Gate::new());
    let shared = Arc::clone(&gate);
    let room = Room::new(1000, 0);
    let reported = Arc::clone(&room);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(Roomy {
                inner: blob,
                room: reported,
                outlive: false,
                every: false,
            });
            let gated: Arc<dyn MetadataStore> = Arc::new(Gated {
                inner: metadata,
                gate: shared,
            });
            (blob, gated)
        })),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    let digest = sha256(b"hello world");
    let idle = limits(test_cache(None, Some(Duration::ZERO)), None, 95);
    let settings = settings::Eviction {
        orphan_grace_min: HumanDuration(Duration::from_millis(1)),
        ..short_of_room()
    };
    let evictor = Arc::new(evictor_with(&h.fetcher, &h.metrics, &idle, settings).await);
    assert_eq!(
        evictor.pass().await.unwrap(),
        Pass {
            evicted: 1,
            deleted: 0
        }
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    (h, gate, evictor, digest, room)
}

#[tokio::test]
async fn a_commit_between_an_early_listing_and_forget_keeps_the_blob() {
    let (h, gate, evictor, digest, room) = orphaned_hello_short_of_room().await;
    gate.at_listing.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    gate.arrived.notified().await;
    // The sweep has measured the room and is short; the commit has room to go ahead.
    room.available.store(1000, Ordering::SeqCst);
    // Listed for an early sweep; now fetched again and committed in full before forget_orphan.
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(gate.put_entries.load(Ordering::SeqCst), 2);
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 0);
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(11));
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit, from the bytes kept");
    h.stop().await;
}

#[tokio::test]
async fn a_commit_during_an_early_delete_writes_the_bytes_again() {
    let (h, gate, evictor, digest, room) = orphaned_hello_short_of_room().await;
    let pins = h.fetcher.eviction_parts().pins;
    gate.at_forget.store(true, Ordering::SeqCst);
    let sweeping = tokio::spawn({
        let evictor = Arc::clone(&evictor);
        async move { evictor.pass().await.unwrap() }
    });
    // The early sweep has forgotten the blob and is about to delete it; the same bytes are
    // fetched again, and the commit comes to the blob store now.
    gate.arrived.notified().await;
    // The sweep has measured the room and is short; the commit has room to go ahead.
    room.available.store(1000, Ordering::SeqCst);
    let reply = Reply::read(h.send("GET", "/i/hello", &[]).await).await;
    assert_eq!(reply.text(), "hello world");
    eventually(async || pins.waiting() > 0 || gate.put_entries.load(Ordering::SeqCst) == 2).await;
    gate.release.add_permits(1);
    assert_eq!(sweeping.await.unwrap().deleted, 1, "it was deleted early");
    h.fetcher.idle().await;
    let entry = h
        .metadata
        .get_entry(Harness::key("/i/hello"))
        .await
        .unwrap();
    assert_eq!(entry.map(|e| e.digest), Some(digest));
    assert_eq!(
        h.blob.head(digest).await.unwrap(),
        Some(11),
        "the entry's bytes are there"
    );
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    assert_eq!(h.upstream.count("/hello"), 2, "a hit");
    h.stop().await;
}

/// A write under way counts as used: with room on the disk, but not for what writes have
/// reserved, the oldest orphans go before the bytes land, not after they fill the disk.
#[tokio::test]
async fn reserved_writes_count_as_used_so_room_is_made_before_they_land() {
    let room = Room::new(1000, 150);
    let s = single(&room).await;
    let old = orphan(&s, "old", 1, 40, mins(5)).await;
    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&s.fetcher, &s.metrics, &none, short_of_room()).await;
    // 15% free, above the 10% mark: an orphan within its grace stays.
    assert_eq!(evictor.pass().await.unwrap().deleted, 0);
    assert!(stored(&s, old).await);
    // 100 bytes about to be written would leave 5%.
    let reserved = Arc::clone(&s.fetcher.eviction_parts().pins.reserved);
    let write = reserved.reserve(crate::reserve::Disk::Blob, 100);
    assert_eq!(evictor.pass().await.unwrap().deleted, 1);
    assert!(!stored(&s, old).await, "freed for the write still to come");
    assert_eq!(reserved.mark(), 100, "the mark the writers keep free");
    drop(write);
    assert_eq!(reserved.blob(), 0);
}

/// A harness whose blob store reports `room`, and an evictor over it whose first pass has set
/// the free-space mark (100 of 1000), running in the background as a server's does.
async fn reporting(room: &Arc<Room>) -> (Harness, super::Evictor) {
    let room = Arc::clone(room);
    let setup = Setup {
        wrap: Some(Box::new(move |blob, metadata| {
            let blob: Arc<dyn BlobStore> = Arc::new(Roomy {
                inner: blob,
                room,
                outlive: true,
                every: false,
            });
            (blob, metadata)
        })),
        ..Setup::default()
    };
    let h = Harness::with(setup).await;
    let none = limits(Vec::new(), None, 95);
    let evictor = evictor_with(&h.fetcher, &h.metrics, &none, short_of_room()).await;
    evictor.pass().await.unwrap();
    evictor.spawn();
    (h, evictor)
}

/// A blob that would leave less than the mark free, with no orphan to free for it, is refused
/// before a byte is written: the client still gets the body (from the spool), nothing is
/// stored, and the refusal is counted; once there is room, the next fill stores it.
#[tokio::test]
async fn a_blob_without_room_above_the_mark_is_refused_before_it_is_written() {
    let room = Room::new(1000, 105);
    let (h, _evictor) = reporting(&room).await;
    let digest = sha256(b"hello world");
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(digest).await.unwrap(), None, "nothing written");
    let refused = [("stage", "blob")];
    assert_eq!(metric(&h.metrics, "cachedaddy_writes_refused", &refused), 1);
    assert_eq!(
        metric(&h.metrics, "cachedaddy_disk_full", &[]),
        0,
        "it never found the disk full"
    );
    // The refusal closed admission; with room again, the watch reopens it.
    let reserved = Arc::clone(&h.fetcher.eviction_parts().pins.reserved);
    assert!(reserved.closed());
    room.available.store(500, Ordering::SeqCst);
    eventually(async || !reserved.closed()).await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(11));
    h.stop().await;
}

/// A body of declared length that the spool's disk (here the blob store's) has no room for
/// above the mark is refused before it is spooled, and its client gets it all the same, straight
/// from upstream and stored nowhere. The refusal closes admission: the next miss goes uncached
/// at once, without a write tried. Once there is room again the watch reopens admission by
/// itself, and the next miss is stored.
#[tokio::test]
async fn a_body_without_room_to_spool_is_served_uncached_until_room_returns() {
    let room = Room::with_spool(1000, 105);
    let (h, _evictor) = reporting(&room).await;
    let reserved = Arc::clone(&h.fetcher.eviction_parts().pins.reserved);
    let digest = sha256(b"hello world");
    let served = h.get("/i/hello").await;
    assert_eq!(served.status, 200, "{}", served.text());
    assert_eq!(served.text(), "hello world");
    let spool = [("stage", "spool")];
    assert_eq!(metric(&h.metrics, "cachedaddy_writes_refused", &spool), 1);
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 1);
    assert!(reserved.closed(), "a refusal closes admission");
    // Closed: served uncached without a write tried, so without a refusal.
    let other = h.get("/i/data/5").await;
    assert_eq!(
        (other.status, other.body.map(|b| b.len()).ok()),
        (200, Some(5))
    );
    assert_eq!(metric(&h.metrics, "cachedaddy_writes_refused", &spool), 1);
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 2);
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(digest).await.unwrap(), None, "nothing stored");
    eventually(async || metric(&h.metrics, "cachedaddy_admission_closed", &[]) == 1).await;
    room.available.store(500, Ordering::SeqCst);
    eventually(async || !reserved.closed()).await;
    assert_eq!(h.get("/i/hello").await.text(), "hello world");
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(digest).await.unwrap(), Some(11), "stored again");
    h.stop().await;
}

/// While admission is closed, a body the cache checks against a checksum document goes to its
/// client uncached all the same, the document read beside it (uncached too): the right body
/// whole, a wrong one aborted, neither stored.
#[tokio::test]
async fn a_body_checked_against_a_document_is_served_uncached_and_checked_without_room() {
    let room = Room::with_spool(1000, 105);
    let (h, _evictor) = reporting(&room).await;
    h.fetcher.eviction_parts().pins.reserved.close();
    let right = h.get("/c/checked").await;
    assert_eq!(right.status, 200, "{}", right.text());
    assert_eq!(right.text(), "checked body");
    assert_eq!(h.upstream.count("/checked.sha256"), 1, "its document read");
    let wrong = h.get("/c/wrongsum").await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "a mismatch is an aborted body");
    // Each object and its document.
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 4);
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(sha256(b"checked body")).await.unwrap(), None);
    h.stop().await;
}

/// Without room, a document the cache rewrites is kept in memory rather than spooled, and the
/// rewritten document, which cannot be stored, is served from memory; each request fetches it
/// again until there is room.
#[tokio::test]
async fn a_rewritten_document_without_room_is_served_from_memory() {
    let room = Room::with_spool(1000, 40);
    let (h, _evictor) = reporting(&room).await;
    let reserved = Arc::clone(&h.fetcher.eviction_parts().pins.reserved);
    eventually(async || reserved.breached() && reserved.closed()).await;
    for _ in 0..2 {
        let doc = h.get("/r/doc").await;
        assert_eq!(doc.status, 200, "{}", doc.text());
        assert_eq!(doc.text(), "see http://cache.test/file");
    }
    assert_eq!(h.upstream.count("/doc"), 2, "stored nowhere");
    h.fetcher.idle().await;
    assert_eq!(
        h.blob
            .head(sha256(b"see http://cache.test/file"))
            .await
            .unwrap(),
        None
    );
    h.stop().await;
}

/// While admission is closed, a miss that names its digest is checked on its way through as a
/// stored one would be: the right body whole, a wrong one aborted.
#[tokio::test]
async fn an_uncached_body_is_checked_against_its_digest() {
    let room = Room::new(1000, 500);
    let (h, _evictor) = reporting(&room).await;
    h.fetcher.eviction_parts().pins.reserved.close();
    let right = sha256(b"hello world");
    assert_eq!(
        h.get(&format!("/d/{right}/hello")).await.text(),
        "hello world"
    );
    let wrong = sha256(b"another body");
    let reply = h.get(&format!("/d/{wrong}/hello")).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.is_err(), "a mismatch is an aborted body");
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 2);
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(right).await.unwrap(), None, "nothing stored");
    h.stop().await;
}

/// Below the floor (`free_space_min`, at most half the mark) the watch closes admission and
/// stops writes under way; back at the mark it lifts both.
#[tokio::test]
async fn below_the_floor_writes_stop_and_admission_closes_until_the_mark_is_back() {
    let room = Room::new(1000, 500);
    let (h, _evictor) = reporting(&room).await;
    let reserved = Arc::clone(&h.fetcher.eviction_parts().pins.reserved);
    room.available.store(40, Ordering::SeqCst);
    eventually(async || reserved.breached() && reserved.closed()).await;
    assert_eq!(
        reserved.floor(),
        50,
        "half the 10% mark, under the 1GiB default"
    );
    // Above the floor but below the mark: still closed, no longer stopping writes.
    room.available.store(80, Ordering::SeqCst);
    eventually(async || !reserved.breached()).await;
    assert!(reserved.closed());
    room.available.store(100, Ordering::SeqCst);
    eventually(async || !reserved.closed()).await;
    h.stop().await;
}

/// Below the floor a miss is refused its spool before a byte is written, even with admission
/// still open: its body reaches its client whole, uncached, and nothing is stored.
#[tokio::test]
async fn a_miss_below_the_floor_reaches_its_client_whole_and_is_not_stored() {
    // No watch here to measure the room again: the floor stays breached, admission open.
    let h = Harness::new().await;
    h.fetcher.eviction_parts().pins.reserved.set_floor(50, true);
    let reply = h.get("/i/hello").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello world");
    h.fetcher.idle().await;
    assert_eq!(h.blob.head(sha256(b"hello world")).await.unwrap(), None);
    let spool = [("stage", "spool")];
    assert_eq!(metric(&h.metrics, "cachedaddy_writes_refused", &spool), 1);
    assert_eq!(metric(&h.metrics, "cachedaddy_passed_uncached", &[]), 1);
    assert_eq!(metric(&h.metrics, "cachedaddy_disk_full", &[]), 0);
    h.stop().await;
}
