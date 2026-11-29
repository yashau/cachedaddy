//! The suite for any [`Coordinator`]: one live lease per key under contention from several
//! replicas, renewal, expiry and takeover, release, and fencing tokens; blob leases, the sweep's
//! lease, and read leases that live side by side and that [`Coordinator::reading`] reports.
//!
//! Each case makes its replicas from one harness, so they share the backend (one process for the
//! in-process coordinator, one database for PostgreSQL); the names only tell them apart.

#![allow(
    clippy::missing_panics_doc,
    reason = "every case is a test: it panics, naming what failed, when the coordinator breaks the contract"
)]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    Acquired, CacheKey, CacheName, Coordinator, Digest, EntryKey, Lease, LeaseKey, Result,
};

/// A fresh, empty backend for one case, and coordinators on it as replicas see it.
pub trait CoordinatorHarness: Send + Sync + Sized + 'static {
    /// Why the suite cannot run here (no server to run it against), if it cannot; each case then
    /// passes after printing the reason.
    #[must_use]
    fn skip() -> Option<String> {
        None
    }

    /// Makes the place the leases live, empty. Dropping the harness may remove it.
    fn new() -> impl Future<Output = Self> + Send;

    /// A coordinator as the replica `name` sees the shared backend, granting leases of `lease`.
    /// A case gives every replica the same `lease`.
    fn replica(
        &self,
        name: &str,
        lease: Duration,
    ) -> impl Future<Output = Result<Arc<dyn Coordinator>>> + Send;

    /// The owner [`Acquired::Held`] names when the replica `name` holds a lease.
    fn owner(&self, name: &str) -> String;
}

/// The lease of the cases that wait for one to lapse: short, but long against a round trip to a
/// database on another machine.
const SHORT: Duration = Duration::from_millis(600);

/// The lease of the other cases: long enough never to lapse during one.
const LONG: Duration = Duration::from_secs(60);

async fn replica<H: CoordinatorHarness>(
    harness: &H,
    name: &str,
    lease: Duration,
) -> Arc<dyn Coordinator> {
    harness
        .replica(name, lease)
        .await
        .unwrap_or_else(|error| panic!("starting replica {name}: {error}"))
}

fn key(name: &str, part: Option<u64>) -> LeaseKey {
    LeaseKey::Fetch {
        entry: EntryKey {
            cache: CacheName::new("npm").unwrap(),
            key: CacheKey::new(name),
        },
        part,
    }
}

async fn granted(coordinator: &dyn Coordinator, key: &LeaseKey) -> Lease {
    match coordinator.acquire(key.clone()).await.unwrap() {
        Acquired::Granted(lease) => {
            assert_eq!(&lease.key, key, "a lease covers the key asked for");
            lease
        }
        Acquired::Held { owner } => panic!("{key:?} is held by {owner}, not granted"),
    }
}

async fn held(coordinator: &dyn Coordinator, key: &LeaseKey) -> String {
    match coordinator.acquire(key.clone()).await.unwrap() {
        Acquired::Held { owner } => owner,
        Acquired::Granted(lease) => panic!("{key:?} was granted again while held: {lease:?}"),
    }
}

/// Many concurrent acquires of one key from three replicas: exactly one is granted, and every
/// other answer names its owner. Other keys, and other parts of the same entry, are independent.
pub async fn one_lease_per_key_under_contention<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let names = ["a", "b", "c"];
    let mut replicas = Vec::new();
    for name in names {
        replicas.push((name, replica(&harness, name, LONG).await));
    }
    let contended = key("/lodash", None);
    let tasks: Vec<_> = (0..48)
        .map(|i| {
            let (name, coordinator) = &replicas[i % replicas.len()];
            let (name, coordinator, key) = (*name, Arc::clone(coordinator), contended.clone());
            tokio::spawn(async move { (name, coordinator.acquire(key).await) })
        })
        .collect();
    let mut winners = Vec::new();
    let mut owners = Vec::new();
    for task in tasks {
        match task.await.unwrap() {
            (name, Ok(Acquired::Granted(lease))) => winners.push((name, lease)),
            (_, Ok(Acquired::Held { owner })) => owners.push(owner),
            (name, Err(error)) => panic!("replica {name}'s acquire failed: {error}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one acquire wins: {winners:?}");
    let (winner, _) = &winners[0];
    let owner = harness.owner(winner);
    assert_eq!(owners.len(), 47);
    assert!(
        owners.iter().all(|o| *o == owner),
        "every refusal names the owner {owner:?}: {owners:?}"
    );

    let (_, other) = &replicas[0];
    granted(&**other, &key("/react", None)).await;
    let part = granted(&**other, &key("/lodash", Some(0))).await;
    granted(&**other, &key("/lodash", Some(1))).await;
    assert_eq!(
        held(&**other, &key("/lodash", Some(0))).await,
        harness.owner("a")
    );
    other.release(part).await.unwrap();
    granted(&**other, &key("/lodash", Some(0))).await;
}

/// Renewing keeps the key and the token and moves the expiry on; a lease named by a token that
/// was never granted is not renewed, and the real one is still held afterwards.
pub async fn renew_extends_and_keeps_the_token<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", LONG).await;
    let b = replica(&harness, "b", LONG).await;
    let k = key("/lodash", None);
    let lease = granted(&*a, &k).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let renewed = a.renew(lease.clone()).await.unwrap().expect("renewed");
    assert_eq!(renewed.key, lease.key);
    assert_eq!(renewed.token, lease.token, "a renewal keeps the token");
    assert!(
        renewed.expires_at > lease.expires_at,
        "a renewal moves the expiry on: {lease:?} then {renewed:?}"
    );
    let forged = Lease {
        token: lease.token + 1000,
        ..lease.clone()
    };
    assert_eq!(b.renew(forged.clone()).await.unwrap(), None);
    b.release(forged).await.unwrap();
    assert_eq!(held(&*b, &k).await, harness.owner("a"));
    // The renewal returned is as good as the grant: it renews and releases.
    let again = a
        .renew(renewed.clone())
        .await
        .unwrap()
        .expect("renewed again");
    a.release(again).await.unwrap();
    granted(&*b, &k).await;
}

/// A lease whose holder stops renewing lapses and is taken over, with a larger token; the old
/// holder can then neither renew it nor release the new holder's lease (fencing), however it
/// names its own.
pub async fn a_lapsed_lease_is_taken_over<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", SHORT).await;
    let b = replica(&harness, "b", SHORT).await;
    let c = replica(&harness, "c", SHORT).await;
    let k = key("/lodash", None);
    let first = granted(&*a, &k).await;
    assert_eq!(
        held(&*b, &k).await,
        harness.owner("a"),
        "live until it lapses"
    );
    tokio::time::sleep(SHORT + Duration::from_millis(400)).await;

    let second = granted(&*b, &k).await;
    assert!(
        second.token > first.token,
        "a takeover has a larger token: {first:?} then {second:?}"
    );
    assert_eq!(a.renew(first.clone()).await.unwrap(), None, "lost to b");
    a.release(first.clone()).await.unwrap();
    assert_eq!(
        held(&*c, &k).await,
        harness.owner("b"),
        "the old holder's release left the new lease alone"
    );
    // b keeps it by renewing.
    let mut current = second;
    for _ in 0..3 {
        tokio::time::sleep(SHORT / 3).await;
        current = b.renew(current).await.unwrap().expect("b renews in time");
    }
    assert_eq!(
        held(&*c, &k).await,
        harness.owner("b"),
        "kept alive by renewals"
    );
    b.release(current).await.unwrap();
    let third = granted(&*c, &k).await;
    assert!(third.token > first.token);
}

/// A lease that lapsed but that nobody took over is still its holder's: renewing it succeeds,
/// with the same token, and it is live again.
pub async fn a_lapsed_lease_not_taken_over_renews<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", SHORT).await;
    let b = replica(&harness, "b", SHORT).await;
    let k = key("/lodash", None);
    let lease = granted(&*a, &k).await;
    tokio::time::sleep(SHORT + Duration::from_millis(400)).await;
    let renewed = a
        .renew(lease.clone())
        .await
        .unwrap()
        .expect("not taken over");
    assert_eq!(renewed.token, lease.token);
    assert_eq!(held(&*b, &k).await, harness.owner("a"));
    a.release(renewed).await.unwrap();
}

/// Releasing frees the key at once; each later grant has a larger token than every grant before
/// it; releasing twice, or a key never held, succeeds and changes nothing.
pub async fn release_frees_the_key<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", LONG).await;
    let b = replica(&harness, "b", LONG).await;
    let k = key("/lodash", None);
    let mut last = 0;
    for round in 0..5 {
        let holder = if round % 2 == 0 { &a } else { &b };
        let lease = granted(&**holder, &k).await;
        assert!(
            lease.token > last,
            "tokens grow: {last} then {}",
            lease.token
        );
        last = lease.token;
        holder.release(lease.clone()).await.unwrap();
        holder.release(lease).await.unwrap();
    }
    a.release(Lease {
        key: key("/never", None),
        token: last,
        expires_at: std::time::SystemTime::now(),
    })
    .await
    .unwrap();
    granted(&*b, &key("/never", None)).await;
}

fn digest(byte: u8) -> Digest {
    Digest::from_bytes([byte; 32])
}

/// A blob's lease and the sweep's are leases like a fetch's: one holder at a time, across
/// replicas, each blob its own; and none of them is a fetch's lease of any key.
pub async fn blob_and_sweep_leases_are_exclusive<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", LONG).await;
    let b = replica(&harness, "b", LONG).await;
    let blob = LeaseKey::Blob(digest(1));
    let lease = granted(&*a, &blob).await;
    assert_eq!(held(&*b, &blob).await, harness.owner("a"));
    assert_eq!(
        held(&*a, &blob).await,
        harness.owner("a"),
        "even for its holder"
    );
    granted(&*b, &LeaseKey::Blob(digest(2))).await;
    granted(&*b, &key(&digest(1).to_string(), None)).await;
    let sweep = granted(&*b, &LeaseKey::Sweep).await;
    assert_eq!(held(&*a, &LeaseKey::Sweep).await, harness.owner("b"));
    a.release(lease).await.unwrap();
    granted(&*b, &blob).await;
    b.release(sweep).await.unwrap();
    granted(&*a, &LeaseKey::Sweep).await;
}

/// Read leases of one blob live side by side, one per reader, from any replicas; `reading` is
/// true while any of them is live, for that blob only, and false once each is released or has
/// lapsed. A blob's own lease is not a read.
pub async fn read_leases_are_shared_and_reported<H: CoordinatorHarness>() {
    let harness = H::new().await;
    let a = replica(&harness, "a", SHORT).await;
    let b = replica(&harness, "b", SHORT).await;
    let read = |reader| LeaseKey::Read {
        digest: digest(3),
        reader,
    };
    assert!(!a.reading(digest(3)).await.unwrap(), "nothing read yet");
    granted(&*a, &LeaseKey::Blob(digest(3))).await;
    assert!(
        !b.reading(digest(3)).await.unwrap(),
        "a blob lease is no read"
    );
    let first = granted(&*a, &read(1)).await;
    let second = granted(&*b, &read(2)).await;
    assert!(b.reading(digest(3)).await.unwrap());
    assert!(
        !b.reading(digest(4)).await.unwrap(),
        "another blob is not read"
    );
    a.release(first).await.unwrap();
    assert!(
        a.reading(digest(3)).await.unwrap(),
        "the other read is live"
    );
    // The second lapses: never renewed.
    let _ = second;
    tokio::time::sleep(SHORT + Duration::from_millis(200)).await;
    assert!(
        !a.reading(digest(3)).await.unwrap(),
        "a lapsed read is over"
    );
}
