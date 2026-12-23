//! The fetch leases a coordinator grants: the latest renewal released, released too when a
//! shutdown stops the fetch, and a key another replica holds served from its commit, or
//! fetched here once it gives up.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{Acquired, Coordinator, Digest, Headers, Lease, LeaseKey, Result};

use crate::{Drained, InProcessCoordinator};

use super::{Harness, Reply, Setup, data, data_digest, read_some};

/// An in-process coordinator that records every fetch's lease it grants, renews and is asked to
/// release (not blobs' leases, which commits take too).
#[derive(Debug)]
struct Recording {
    inner: InProcessCoordinator,
    granted: Mutex<Vec<Lease>>,
    renewed: Mutex<Vec<Lease>>,
    released: Mutex<Vec<Lease>>,
}

impl Recording {
    fn new(lease: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: InProcessCoordinator::with_lease(lease),
            granted: Mutex::default(),
            renewed: Mutex::default(),
            released: Mutex::default(),
        })
    }

    fn list(list: &Mutex<Vec<Lease>>) -> Vec<Lease> {
        list.lock().unwrap().clone()
    }
}

impl Coordinator for Recording {
    fn acquire(&self, key: LeaseKey) -> cachedaddy_api::BoxFuture<'_, Result<Acquired>> {
        Box::pin(async move {
            let acquired = self.inner.acquire(key).await?;
            if let Acquired::Granted(lease) = &acquired
                && matches!(lease.key, LeaseKey::Fetch { .. })
            {
                self.granted.lock().unwrap().push(lease.clone());
            }
            Ok(acquired)
        })
    }

    fn renew(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<Option<Lease>>> {
        Box::pin(async move {
            let renewed = self.inner.renew(lease).await?;
            if let Some(lease) = &renewed
                && matches!(lease.key, LeaseKey::Fetch { .. })
            {
                self.renewed.lock().unwrap().push(lease.clone());
            }
            Ok(renewed)
        })
    }

    fn release(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        if matches!(lease.key, LeaseKey::Fetch { .. }) {
            self.released.lock().unwrap().push(lease.clone());
        }
        self.inner.release(lease)
    }

    fn reading(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<bool>> {
        self.inner.reading(digest)
    }
}

fn recording(coordinator: &Arc<Recording>) -> Setup {
    Setup {
        coordinator: Some(Arc::clone(coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    }
}

/// A fetch that outlives several renewals releases the latest one, not the lease it was granted:
/// a coordinator that names leases by their expiry (as the in-process one once did) would keep a
/// stale release's lease held until it lapsed.
#[tokio::test]
async fn a_fetch_releases_its_latest_renewal() {
    let coordinator = Recording::new(Duration::from_millis(600));
    let h = Harness::with(recording(&coordinator)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/renewed");
    let response = h.send("GET", &path, &[]).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    h.upstream.gate.add_permits(1);
    let reply = Reply::read(response).await;
    assert_eq!(reply.body.unwrap(), data(len));
    h.fetcher.idle().await;
    let renewed = Recording::list(&coordinator.renewed);
    assert!(renewed.len() >= 2, "renewed while fetching: {renewed:?}");
    assert_eq!(
        Recording::list(&coordinator.released),
        [renewed.last().unwrap().clone()],
        "the latest renewal is released, once"
    );
    h.stop().await;
}

/// A fetch stopped at the end of a shutdown's grace period still releases its lease, so another
/// replica does not wait for it to lapse.
#[tokio::test]
async fn a_fetch_stopped_past_the_grace_period_releases_its_lease() {
    let coordinator = Recording::new(Duration::from_secs(30));
    let h = Harness::with(recording(&coordinator)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/forever");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let (drained, _dir) = h.shut_down(Duration::from_millis(200)).await;
    assert_eq!(drained, Drained { cut: 0, stopped: 1 });
    assert_eq!(
        Recording::list(&coordinator.released),
        Recording::list(&coordinator.granted),
        "the stopped fetch's lease is released"
    );
    let key = LeaseKey::fetch(Harness::key(&path));
    assert!(matches!(
        coordinator.acquire(key).await.unwrap(),
        Acquired::Granted(_)
    ));
}

/// A coordinator in front of which another replica holds every fetch's key until `give_up` (with
/// its commit done or not, as the test arranges), as a shared PostgreSQL lease table would say.
#[derive(Debug)]
struct Elsewhere {
    inner: InProcessCoordinator,
    other: Mutex<bool>,
    asked: AtomicUsize,
}

impl Elsewhere {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InProcessCoordinator::new(),
            other: Mutex::new(true),
            asked: AtomicUsize::new(0),
        })
    }

    fn give_up(&self) {
        *self.other.lock().unwrap() = false;
    }
}

impl Coordinator for Elsewhere {
    fn acquire(&self, key: LeaseKey) -> cachedaddy_api::BoxFuture<'_, Result<Acquired>> {
        if !matches!(key, LeaseKey::Fetch { .. }) {
            return self.inner.acquire(key);
        }
        self.asked.fetch_add(1, Ordering::Relaxed);
        if *self.other.lock().unwrap() {
            return Box::pin(async {
                Ok(Acquired::Held {
                    owner: "replica-b.internal:9090".to_owned(),
                })
            });
        }
        self.inner.acquire(key)
    }

    fn renew(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<Option<Lease>>> {
        self.inner.renew(lease)
    }

    fn release(&self, lease: Lease) -> cachedaddy_api::BoxFuture<'_, Result<()>> {
        self.inner.release(lease)
    }

    fn reading(&self, digest: Digest) -> cachedaddy_api::BoxFuture<'_, Result<bool>> {
        self.inner.reading(digest)
    }
}

/// While another replica holds a key's lease, clients of this one wait (rather than getting a
/// 503); once it has committed and released, they are served its entry from the shared stores,
/// and nothing is fetched here.
#[tokio::test]
async fn a_key_another_replica_is_fetching_is_served_from_its_commit() {
    let coordinator = Elsewhere::new();
    let h = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    })
    .await;
    let len: u64 = 200_000;
    let path = format!("/i/data/{len}");
    let other_replica = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let bytes = data(len);
        h.blob
            .put(
                data_digest(len),
                len,
                cachedaddy_conformance::support::body_of(&bytes, 64 << 10),
            )
            .await
            .unwrap();
        let now = SystemTime::now();
        let entry = cachedaddy_api::Entry {
            digest: data_digest(len),
            size: len,
            headers: Headers::new(),
            validators: cachedaddy_api::Validators::default(),
            fetched_at: now,
            last_used: now,
            group: None,
        };
        h.metadata
            .put_entry(Harness::key(&path), entry)
            .await
            .unwrap();
        coordinator.give_up();
    };
    let (replies, ()) = tokio::join!(
        async { tokio::join!(h.get(&path), h.get(&path), h.get(&path)) },
        other_replica
    );
    for reply in [replies.0, replies.1, replies.2] {
        assert_eq!(reply.status, 200);
        // It waited for the commit, so its head knows of it.
        assert_eq!(
            reply.header("cache-status"),
            "cachedaddy; fwd=uri-miss; stored; collapsed"
        );
        assert_eq!(reply.body.unwrap(), data(len));
    }
    assert_eq!(h.upstream.count(&format!("/data/{len}")), 0, "fetched here");
    assert!(
        coordinator.asked.load(Ordering::Relaxed) > 2,
        "asked again while it waited"
    );
    h.stop().await;
}

/// If the other replica gives its lease up without committing (its fetch failed), the waiting
/// replica takes the lease and fetches itself, once.
#[tokio::test]
async fn a_key_another_replica_gave_up_on_is_fetched_here() {
    let coordinator = Elsewhere::new();
    let h = Harness::with(Setup {
        coordinator: Some(Arc::clone(&coordinator) as Arc<dyn Coordinator>),
        ..Setup::default()
    })
    .await;
    let len: u64 = 200_000;
    let path = format!("/i/data/{len}");
    let other_replica = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        coordinator.give_up();
    };
    let (replies, ()) = tokio::join!(
        async { tokio::join!(h.get(&path), h.get(&path)) },
        other_replica
    );
    for reply in [replies.0, replies.1] {
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body.unwrap(), data(len));
    }
    assert_eq!(h.upstream.count(&format!("/data/{len}")), 1);
    h.stop().await;
}
