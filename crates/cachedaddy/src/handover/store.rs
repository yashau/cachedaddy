//! The metadata store a handover can take away from this process and give back.
//!
//! A store one process holds at a time (redb, which locks its file) is closed the moment a
//! handover starts, so the process taking over can open it; if the handover fails it is opened
//! again here. Meanwhile this process keeps serving without it: a lookup finds nothing (the
//! request is fetched from upstream and streamed to its client, not stored), and every other call
//! fails as unavailable, so a fetch that finishes then is not recorded (the next request fetches
//! it again), and touches, stats and eviction wait for the store.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    BlobSummary, BoxFuture, BoxStream, BudgetGrant, BudgetTake, Bytes, CacheKey, CacheName, Digest,
    Entry, EntryKey, EntrySummary, Error, EvictionView, GroupUsage, MetadataCondition,
    MetadataStore, Orphan, Result, StatsFlush, StatsQuery, StatsRow, Touch, UsageOrder, Victims,
};
use futures_core::Stream;
use tokio::sync::{mpsc, watch};

/// Opens the store (again): from `[metadata]`, see [`super::opener`].
pub type Opener = Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<dyn MetadataStore>>> + Send + Sync>;

/// How often [`Releasable::release`] looks whether the calls still running have ended.
const POLL: Duration = Duration::from_millis(10);

/// A metadata store that [`Releasable::release`] closes and [`Releasable::restore`] puts back.
pub struct Releasable {
    current: RwLock<Option<Arc<dyn MetadataStore>>>,
    /// True while released: streams reading the store stop.
    released: watch::Sender<bool>,
    exclusive: bool,
    memory: u64,
}

impl fmt::Debug for Releasable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Releasable")
            .field("released", &self.is_released())
            .field("exclusive", &self.exclusive)
            .finish_non_exhaustive()
    }
}

/// What a call to a released store fails with.
fn handed_over() -> Error {
    Error::Unavailable(
        "the metadata store is handed over to the process taking over; nothing is recorded here"
            .to_owned(),
    )
}

impl Releasable {
    /// Wraps `store`, open.
    #[must_use]
    pub fn new(store: Arc<dyn MetadataStore>) -> Self {
        Self {
            exclusive: store.exclusive(),
            memory: store.memory(),
            current: RwLock::new(Some(store)),
            released: watch::Sender::new(false),
        }
    }

    /// Whether the store is released.
    #[must_use]
    pub fn is_released(&self) -> bool {
        *self.released.borrow()
    }

    fn store(&self) -> Result<Arc<dyn MetadataStore>> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(handed_over)
    }

    /// Closes the store: calls from now on are answered without it, streams reading it end with
    /// an error, and once the calls still running have ended (waiting up to `wait`) it is dropped,
    /// which closes its file. Returns whether it closed within `wait`; if not, it closes as soon
    /// as the last of them ends. Releasing a released store does nothing (and says true).
    pub async fn release(&self, wait: Duration) -> bool {
        let Some(store) = self
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return true;
        };
        self.released.send_replace(true);
        let deadline = tokio::time::Instant::now() + wait;
        let mut closed = true;
        while Arc::strong_count(&store) > 1 {
            if tokio::time::Instant::now() >= deadline {
                closed = false;
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        // Closing may wait for a writer thread to finish what is queued.
        let _ = tokio::task::spawn_blocking(move || drop(store)).await;
        closed
    }

    /// Puts `store` back (opened again after a failed handover): calls use it from now on.
    pub fn restore(&self, store: Arc<dyn MetadataStore>) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Some(store);
        self.released.send_replace(false);
    }

    /// The store's stream `open` returns, read by a task that owns the store, so it outlives
    /// `self`'s borrow; it ends with an error if the store is released while it runs.
    fn forward<T, F>(&self, open: F) -> BoxStream<'_, Result<T>>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn MetadataStore) -> BoxStream<'a, Result<T>> + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel(1);
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => {
                let _ = sender.try_send(Err(error));
                return Box::pin(Received(receiver));
            }
        };
        let mut released = self.released.subscribe();
        tokio::spawn(async move {
            let stopped = {
                let mut stream = open(&*store);
                let forwarding = async {
                    while let Some(item) =
                        std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
                    {
                        if sender.send(item).await.is_err() {
                            return;
                        }
                    }
                };
                tokio::select! {
                    () = forwarding => false,
                    _ = released.wait_for(|released| *released) => true,
                }
            };
            // The store goes before the reader hears why, so it closes without waiting for one.
            drop(store);
            if stopped {
                let _ = sender.send(Err(handed_over())).await;
            }
        });
        Box::pin(Received(receiver))
    }
}

/// The items a [`Releasable::forward`] task sends.
struct Received<T>(mpsc::Receiver<Result<T>>);

impl<T> Stream for Received<T> {
    type Item = Result<T>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// A call on the current store, or the released store's error.
macro_rules! call {
    ($self:ident.$method:ident($($arg:expr),*)) => {{
        let store = $self.store();
        Box::pin(async move { store?.$method($($arg),*).await })
    }};
}

impl EvictionView for Releasable {
    fn cache_size(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        call!(self.cache_size(cache))
    }

    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        call!(self.total_size())
    }

    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        call!(self.orphaned_size())
    }

    fn entries_by_last_used(&self, cache: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        self.forward(move |store| store.entries_by_last_used(cache))
    }

    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        self.forward(|store| store.blobs_by_last_used())
    }

    fn blob_caches(&self, blob: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        call!(self.blob_caches(blob))
    }
}

impl MetadataStore for Releasable {
    /// Released, nothing is found: the request is fetched and streamed, not served from a store
    /// this process no longer holds.
    fn get_entry(&self, key: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        let store = self.store();
        Box::pin(async move {
            match store {
                Ok(store) => store.get_entry(key).await,
                Err(_) => Ok(None),
            }
        })
    }

    fn put_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<()>> {
        call!(self.put_entry(key, entry))
    }

    fn insert_entry(&self, key: EntryKey, entry: Entry) -> BoxFuture<'_, Result<bool>> {
        call!(self.insert_entry(key, entry))
    }

    fn entries_with_prefix(
        &self,
        cache: CacheName,
        prefix: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        self.forward(move |store| store.entries_with_prefix(cache, prefix))
    }

    fn touch(&self, touches: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        call!(self.touch(touches))
    }

    fn evict(&self, victims: Victims, now: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        call!(self.evict(victims, now))
    }

    fn orphans(&self, before: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        self.forward(move |store| store.orphans(before))
    }

    fn forget_orphan(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        call!(self.forget_orphan(digest))
    }

    fn known_blobs(&self, digests: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        call!(self.known_blobs(digests))
    }

    fn adopt_orphans(
        &self,
        blobs: Vec<(Digest, u64)>,
        now: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        call!(self.adopt_orphans(blobs, now))
    }

    fn state(&self, key: String) -> BoxFuture<'_, Result<Option<Bytes>>> {
        call!(self.state(key))
    }

    fn put_state(&self, key: String, value: Bytes) -> BoxFuture<'_, Result<()>> {
        call!(self.put_state(key, value))
    }

    /// Released, it fails, and the core counts its budgets in this process meanwhile.
    fn take_budget(&self, take: BudgetTake) -> BoxFuture<'_, Result<Option<BudgetGrant>>> {
        call!(self.take_budget(take))
    }

    fn add_stats(&self, flush: StatsFlush) -> BoxFuture<'_, Result<()>> {
        call!(self.add_stats(flush))
    }

    fn stats(&self, query: StatsQuery) -> BoxFuture<'_, Result<Vec<StatsRow>>> {
        call!(self.stats(query))
    }

    fn prune_stats(
        &self,
        hours_before: SystemTime,
        days_before: SystemTime,
    ) -> BoxFuture<'_, Result<u64>> {
        call!(self.prune_stats(hours_before, days_before))
    }

    fn stats_start(
        &self,
        period: cachedaddy_api::Period,
        cache: Option<CacheName>,
    ) -> BoxFuture<'_, Result<Option<SystemTime>>> {
        call!(self.stats_start(period, cache))
    }

    fn cache_objects(&self, cache: CacheName) -> BoxFuture<'_, Result<u64>> {
        call!(self.cache_objects(cache))
    }

    fn top_groups(
        &self,
        cache: Option<CacheName>,
        order: UsageOrder,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        call!(self.top_groups(cache, order, limit))
    }

    fn group_usage(
        &self,
        groups: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<GroupUsage>>> {
        call!(self.group_usage(groups))
    }

    fn memory(&self) -> u64 {
        self.memory
    }

    fn exclusive(&self) -> bool {
        self.exclusive
    }

    /// The store's own; released, the default (readiness is the draining's to drop).
    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        match self.store() {
            Ok(store) => Box::pin(async move { store.probe().await }),
            Err(_) => Box::pin(std::future::ready(Ok(()))),
        }
    }

    /// The store's own; released, the default (readiness is the draining's to drop).
    fn condition(&self) -> MetadataCondition {
        self.store()
            .map_or_else(|_| MetadataCondition::default(), |store| store.condition())
    }
}
