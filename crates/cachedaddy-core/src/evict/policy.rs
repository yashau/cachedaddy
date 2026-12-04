//! The built-in eviction policies (R31), each registered through a [`Factory`] like any plugin:
//! a cache's idle age, a cache's maximum size, a writing cache's maximum size per repository
//! (the Actions cache, R11), and the global budget.
//!
//! Each sees only the [`EvictionView`] and returns [`Victims`]. The two size limits have
//! hysteresis: once usage passes the limit they choose victims until it is down to the low-water
//! mark (a percentage of the limit), and keep doing so on later calls until it is, so a cache
//! hovering at its limit is not evicted a little on every commit.
//!
//! None of them takes a client upload in progress (a cache that takes uploads, the Actions
//! cache: its reservations and parts, see [`InProgress`]): its bytes count toward the sizes,
//! and the limits are met from the other entries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    BoxFuture, ByteSize, CacheName, Digest, EntryKey, EntrySummary, EvictionPolicy, EvictionView,
    Factory, HumanDuration, Result, Victims,
};
use serde::{Deserialize, Serialize};

use super::next;
use crate::fetch::write::{UploadKey, live, repository_of, upload_of};

/// A policy with the name it is counted under (`cachedaddy.evictions`' `reason`): its factory's
/// type.
#[derive(Debug, Clone)]
pub struct NamedPolicy {
    /// The reason its evictions are counted under.
    pub reason: &'static str,
    /// The policy.
    pub policy: Arc<dyn EvictionPolicy>,
}

/// The limits the built-in policies enforce.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    /// Each cache's own limits, in configuration order.
    pub caches: Vec<CacheLimits>,
    /// `[limits] max_size`: the global budget, if set.
    pub max_size: Option<u64>,
    /// `[eviction] low_water`, a percentage of each size limit.
    pub low_water: u8,
}

impl Limits {
    /// The caches inside the global budget that take uploads.
    fn uploads_in_budget(&self) -> Vec<CacheName> {
        self.caches
            .iter()
            .filter(|cache| cache.uploads && !cache.outside_budget)
            .map(|cache| cache.name.clone())
            .collect()
    }

    /// The caches kept outside the global budget.
    fn outside_budget(&self) -> Vec<CacheName> {
        self.caches
            .iter()
            .filter(|cache| cache.outside_budget)
            .map(|cache| cache.name.clone())
            .collect()
    }
}

/// One cache's limits.
#[derive(Debug, Clone)]
pub struct CacheLimits {
    /// The cache.
    pub name: CacheName,
    /// Its protocol's type, for metric attributes.
    pub ecosystem: String,
    /// `max_size`, if set.
    pub max_size: Option<u64>,
    /// `max_idle`, if set.
    pub max_idle: Option<Duration>,
    /// The most each repository's entries may hold, if set: a writing cache's (the Actions
    /// cache's keys name their repository, `fetch::write`).
    pub max_size_per_repository: Option<u64>,
    /// Whether the global budget leaves the cache alone: its data cannot be refetched (R46), so
    /// only its own limits evict it.
    pub outside_budget: bool,
    /// Whether clients upload to it (the Actions cache): its uploads in progress are left alone.
    pub uploads: bool,
}

/// The built-in policies for `limits`, each built through its factory: every cache's idle age
/// first (it frees space without regard to size), then every cache's maximum size, then each
/// writing cache's size per repository, then the global budget, so each sees what the ones
/// before it freed. An unset limit has no policy.
///
/// # Errors
///
/// A factory's error (the built-in ones have none).
pub async fn built_in(limits: &Limits) -> Result<Vec<NamedPolicy>> {
    let mut policies = Vec::new();
    for cache in &limits.caches {
        if let Some(max_idle) = cache.max_idle {
            let config = IdleAgeConfig {
                cache: cache.name.clone(),
                max_idle: HumanDuration(max_idle),
                uploads: cache.uploads,
            };
            policies.push(named(&IdleAgeFactory, config).await?);
        }
    }
    for cache in &limits.caches {
        if let Some(max_size) = cache.max_size {
            let config = MaxSizeConfig {
                cache: cache.name.clone(),
                max_size: ByteSize(max_size),
                low_water: limits.low_water,
                uploads: cache.uploads,
            };
            policies.push(named(&MaxSizeFactory, config).await?);
        }
    }
    for cache in &limits.caches {
        if let Some(max_size) = cache.max_size_per_repository {
            let config = RepositorySizeConfig {
                cache: cache.name.clone(),
                max_size: ByteSize(max_size),
                low_water: limits.low_water,
            };
            policies.push(named(&RepositorySizeFactory, config).await?);
        }
    }
    if let Some(max_size) = limits.max_size {
        let config = BudgetConfig {
            max_size: ByteSize(max_size),
            low_water: limits.low_water,
            outside: limits.outside_budget(),
            uploads: limits.uploads_in_budget(),
        };
        policies.push(named(&BudgetFactory, config).await?);
    }
    Ok(policies)
}

async fn named<F: Factory<Plugin = dyn EvictionPolicy>>(
    factory: &F,
    config: F::Config,
) -> Result<NamedPolicy> {
    Ok(NamedPolicy {
        reason: F::TYPE,
        policy: factory.build(config).await?,
    })
}

/// `limit` times `percent` per cent.
fn low_water(limit: u64, percent: u8) -> u64 {
    u64::try_from(u128::from(limit) * u128::from(percent.min(100)) / 100).unwrap_or(limit)
}

/// The hysteresis of a size limit: how many bytes to free now, or `None` while usage is within
/// it. Draining starts once `used` passes `limit` and lasts until it is down to `target`.
fn over(draining: &Mutex<bool>, used: u64, limit: u64, target: u64) -> Option<u64> {
    let mut draining = draining.lock().unwrap_or_else(PoisonError::into_inner);
    *draining = used > limit || (*draining && used > target);
    draining.then(|| used - target)
}

// ---------------------------------------------------------------------------------------------
// Idle age.

/// A cache's maximum idle age: its entries unused for longer than `max_idle` go.
#[derive(Debug)]
pub struct IdleAge {
    cache: CacheName,
    max_idle: Duration,
    uploads: bool,
}

impl EvictionPolicy for IdleAge {
    fn choose<'a>(
        &'a self,
        view: &'a dyn EvictionView,
        now: SystemTime,
    ) -> BoxFuture<'a, Result<Victims>> {
        Box::pin(async move {
            let mut victims = Victims::default();
            let Some(cutoff) = now.checked_sub(self.max_idle) else {
                return Ok(victims);
            };
            let mut held = Uploads::new(view, &self.cache, self.uploads, now);
            let mut entries = view.entries_by_last_used(self.cache.clone());
            while let Some(entry) = next(&mut entries).await {
                let entry = entry?;
                if entry.last_used >= cutoff || victims.entries.len() == Victims::MAX {
                    break;
                }
                if held.holds(&entry).await? {
                    continue;
                }
                victims.entries.push(entry.key);
            }
            Ok(victims)
        })
    }
}

/// The settings of an [`IdleAge`] policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleAgeConfig {
    /// The cache.
    pub cache: CacheName,
    /// Entries unused for longer go.
    pub max_idle: HumanDuration,
    /// Whether clients upload to the cache: its uploads in progress are left alone.
    #[serde(default)]
    pub uploads: bool,
}

/// The factory of [`IdleAge`], type `idle-age`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdleAgeFactory;

impl Factory for IdleAgeFactory {
    type Plugin = dyn EvictionPolicy;
    type Config = IdleAgeConfig;
    const TYPE: &'static str = "idle-age";

    fn build(&self, config: IdleAgeConfig) -> BoxFuture<'static, Result<Arc<dyn EvictionPolicy>>> {
        Box::pin(async move {
            Ok(Arc::new(IdleAge {
                cache: config.cache,
                max_idle: config.max_idle.0,
                uploads: config.uploads,
            }) as Arc<dyn EvictionPolicy>)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// A cache's maximum size.

/// A cache's maximum size: past it, its least recently used entries go until it is down to the
/// low-water mark. A blob it shares with another cache counts in full here (R31), so dropping
/// its entries frees it from this cache's size, and the blob itself stays while the other cache
/// refers to it.
#[derive(Debug)]
pub struct MaxSize {
    cache: CacheName,
    limit: u64,
    target: u64,
    draining: Mutex<bool>,
    uploads: bool,
}

impl EvictionPolicy for MaxSize {
    fn choose<'a>(
        &'a self,
        view: &'a dyn EvictionView,
        now: SystemTime,
    ) -> BoxFuture<'a, Result<Victims>> {
        Box::pin(async move {
            let mut victims = Victims::default();
            let used = view.cache_size(self.cache.clone()).await?;
            let Some(over) = over(&self.draining, used, self.limit, self.target) else {
                return Ok(victims);
            };
            // The cache counts each blob once, however many of its entries refer to it, so a
            // blob frees its size with the first of its entries chosen.
            let mut seen = HashSet::new();
            let mut freed = 0u64;
            let mut held = Uploads::new(view, &self.cache, self.uploads, now);
            let mut entries = view.entries_by_last_used(self.cache.clone());
            while freed < over && victims.entries.len() < Victims::MAX {
                let Some(entry) = next(&mut entries).await else {
                    break;
                };
                let entry = entry?;
                if held.holds(&entry).await? {
                    continue;
                }
                if seen.insert(entry.digest) {
                    freed = freed.saturating_add(entry.size);
                }
                victims.entries.push(entry.key);
            }
            Ok(victims)
        })
    }
}

/// The settings of a [`MaxSize`] policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaxSizeConfig {
    /// The cache.
    pub cache: CacheName,
    /// Its limit.
    pub max_size: ByteSize,
    /// What it is brought down to once passed, a percentage of `max_size`.
    pub low_water: u8,
    /// Whether clients upload to the cache: its uploads in progress are left alone.
    #[serde(default)]
    pub uploads: bool,
}

/// The factory of [`MaxSize`], type `max-size`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MaxSizeFactory;

impl Factory for MaxSizeFactory {
    type Plugin = dyn EvictionPolicy;
    type Config = MaxSizeConfig;
    const TYPE: &'static str = "max-size";

    fn build(&self, config: MaxSizeConfig) -> BoxFuture<'static, Result<Arc<dyn EvictionPolicy>>> {
        Box::pin(async move {
            Ok(Arc::new(MaxSize {
                cache: config.cache,
                limit: config.max_size.0,
                target: low_water(config.max_size.0, config.low_water),
                draining: Mutex::new(false),
                uploads: config.uploads,
            }) as Arc<dyn EvictionPolicy>)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// A writing cache's maximum size per repository.

/// A writing cache's maximum size per repository (GitHub's 10 GB a repository for the Actions
/// cache): a repository past it loses its least recently used entries until it is down to the
/// low-water mark, and other repositories keep theirs. Each blob counts once per repository.
#[derive(Debug)]
pub struct RepositorySize {
    cache: CacheName,
    limit: u64,
    target: u64,
}

impl EvictionPolicy for RepositorySize {
    fn choose<'a>(
        &'a self,
        view: &'a dyn EvictionView,
        now: SystemTime,
    ) -> BoxFuture<'a, Result<Victims>> {
        Box::pin(async move {
            // One listing to size each repository, another to choose from those over.
            let mut sizes: BTreeMap<String, (u64, HashSet<cachedaddy_api::Digest>)> =
                BTreeMap::new();
            let mut entries = view.entries_by_last_used(self.cache.clone());
            while let Some(entry) = next(&mut entries).await {
                let entry = entry?;
                let Some(repository) = repository_of(entry.key.key.as_str()) else {
                    continue;
                };
                let (size, seen) = sizes.entry(repository.to_owned()).or_default();
                if seen.insert(entry.digest) {
                    *size = size.saturating_add(entry.size);
                }
            }
            drop(entries);
            let mut over: BTreeMap<String, (u64, HashSet<cachedaddy_api::Digest>)> = sizes
                .into_iter()
                .filter(|(_, (size, _))| *size > self.limit)
                .map(|(repository, (size, _))| (repository, (size - self.target, HashSet::new())))
                .collect();
            let mut victims = Victims::default();
            if over.is_empty() {
                return Ok(victims);
            }
            let mut held = Uploads::new(view, &self.cache, true, now);
            let mut entries = view.entries_by_last_used(self.cache.clone());
            while victims.entries.len() < Victims::MAX && !over.is_empty() {
                let Some(entry) = next(&mut entries).await else {
                    break;
                };
                let entry = entry?;
                let Some(repository) = repository_of(entry.key.key.as_str()) else {
                    continue;
                };
                if !over.contains_key(repository) || held.holds(&entry).await? {
                    continue;
                }
                let Some((left, freed)) = over.get_mut(repository) else {
                    continue;
                };
                let repository = repository.to_owned();
                if freed.insert(entry.digest) {
                    *left = left.saturating_sub(entry.size);
                }
                victims.entries.push(entry.key);
                if *left == 0 {
                    over.remove(&repository);
                }
            }
            Ok(victims)
        })
    }
}

/// The settings of a [`RepositorySize`] policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositorySizeConfig {
    /// The cache.
    pub cache: CacheName,
    /// Each repository's limit.
    pub max_size: ByteSize,
    /// What a repository past it is brought down to, a percentage of `max_size`.
    pub low_water: u8,
}

/// The factory of [`RepositorySize`], type `repository-size`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RepositorySizeFactory;

impl Factory for RepositorySizeFactory {
    type Plugin = dyn EvictionPolicy;
    type Config = RepositorySizeConfig;
    const TYPE: &'static str = "repository-size";

    fn build(
        &self,
        config: RepositorySizeConfig,
    ) -> BoxFuture<'static, Result<Arc<dyn EvictionPolicy>>> {
        Box::pin(async move {
            Ok(Arc::new(RepositorySize {
                cache: config.cache,
                limit: config.max_size.0,
                target: low_water(config.max_size.0, config.low_water),
            }) as Arc<dyn EvictionPolicy>)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The global budget.

/// The global budget, `[limits] max_size`: past it, the least recently used blobs go, each with
/// every entry referring to it, until the bytes referred to are down to the low-water mark.
///
/// It counts what entries refer to (`total_size` less `orphaned_size`): orphans waiting out
/// their grace are already on their way out, and counting them would evict live blobs for
/// bytes the sweep frees anyway. So the disk can hold more than the budget by what was orphaned
/// within the last grace period.
#[derive(Debug)]
pub struct Budget {
    limit: u64,
    target: u64,
    draining: Mutex<bool>,
    /// Caches it leaves alone: their bytes are not counted and their blobs never chosen.
    outside: Vec<CacheName>,
    /// Caches inside it that take uploads: the blobs of their uploads in progress are never
    /// chosen.
    uploads: Vec<CacheName>,
}

impl EvictionPolicy for Budget {
    fn choose<'a>(
        &'a self,
        view: &'a dyn EvictionView,
        now: SystemTime,
    ) -> BoxFuture<'a, Result<Victims>> {
        Box::pin(async move {
            let mut used = referenced(view).await?;
            for cache in &self.outside {
                used = used.saturating_sub(view.cache_size(cache.clone()).await?);
            }
            match over(&self.draining, used, self.limit, self.target) {
                Some(over) => {
                    let mut held = HashSet::new();
                    for cache in &self.uploads {
                        held.extend(InProgress::of(view, cache, now).await?.blobs);
                    }
                    Ok(lru_blobs_outside(view, over, &self.outside, &held).await?.0)
                }
                None => Ok(Victims::default()),
            }
        })
    }
}

/// The bytes entries refer to: the total less the orphans.
pub(crate) async fn referenced(view: &dyn EvictionView) -> Result<u64> {
    let total = view.total_size().await?;
    let orphaned = view.orphaned_size().await?;
    Ok(total.saturating_sub(orphaned))
}

/// The least recently used blobs that free `over` bytes, at most [`Victims::MAX`] of them, and
/// the bytes they free.
pub(crate) async fn lru_blobs(view: &dyn EvictionView, over: u64) -> Result<(Victims, u64)> {
    lru_blobs_outside(view, over, &[], &HashSet::new()).await
}

/// As [`lru_blobs`], skipping every blob an entry of a cache in `outside` refers to, and every
/// blob in `held`.
async fn lru_blobs_outside(
    view: &dyn EvictionView,
    over: u64,
    outside: &[CacheName],
    held: &HashSet<Digest>,
) -> Result<(Victims, u64)> {
    let mut victims = Victims::default();
    let mut freed = 0u64;
    let mut blobs = view.blobs_by_last_used();
    while freed < over && victims.blobs.len() < Victims::MAX {
        let Some(blob) = next(&mut blobs).await else {
            break;
        };
        let blob = blob?;
        if held.contains(&blob.digest) {
            continue;
        }
        if !outside.is_empty()
            && view
                .blob_caches(blob.digest)
                .await?
                .iter()
                .any(|cache| outside.contains(cache))
        {
            continue;
        }
        freed = freed.saturating_add(blob.size);
        victims.blobs.push(blob.digest);
    }
    Ok((victims, freed))
}

/// The settings of a [`Budget`] policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    /// The budget.
    pub max_size: ByteSize,
    /// What it is brought down to once passed, a percentage of `max_size`.
    pub low_water: u8,
    /// Caches it leaves alone.
    #[serde(default)]
    pub outside: Vec<CacheName>,
    /// Caches inside it that take uploads: their uploads in progress are left alone.
    #[serde(default)]
    pub uploads: Vec<CacheName>,
}

/// The factory of [`Budget`], type `budget`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BudgetFactory;

impl Factory for BudgetFactory {
    type Plugin = dyn EvictionPolicy;
    type Config = BudgetConfig;
    const TYPE: &'static str = "budget";

    fn build(&self, config: BudgetConfig) -> BoxFuture<'static, Result<Arc<dyn EvictionPolicy>>> {
        Box::pin(async move {
            Ok(Arc::new(Budget {
                limit: config.max_size.0,
                target: low_water(config.max_size.0, config.low_water),
                draining: Mutex::new(false),
                outside: config.outside,
                uploads: config.uploads,
            }) as Arc<dyn EvictionPolicy>)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Uploads in progress.

/// A writing cache's uploads in progress (`fetch::write`): each live reservation, and every part
/// of an upload whose newest part is live. Live means used within the upload's time to live
/// (`fetch::write::UPLOAD_TTL`): each request of an upload renews its reservation and the part
/// it stored, and the core refuses a request to one unused for longer, so an upload past it never
/// comes back. Every policy leaves these alone; they still count toward the sizes, since they
/// hold the bytes.
#[derive(Debug, Default)]
struct InProgress {
    entries: HashSet<EntryKey>,
    blobs: HashSet<Digest>,
}

impl InProgress {
    /// Lists `cache` once.
    async fn of(view: &dyn EvictionView, cache: &CacheName, now: SystemTime) -> Result<Self> {
        let mut found = Self::default();
        // Each upload's parts and the newest time any of them was used.
        let mut uploads: HashMap<String, (SystemTime, Vec<(EntryKey, Digest)>)> = HashMap::new();
        let mut entries = view.entries_by_last_used(cache.clone());
        while let Some(entry) = next(&mut entries).await {
            let entry = entry?;
            match upload_of(entry.key.key.as_str()) {
                Some(UploadKey::Reservation) => {
                    if live(entry.last_used, now) {
                        found.blobs.insert(entry.digest);
                        found.entries.insert(entry.key);
                    }
                }
                Some(UploadKey::Part(upload)) => {
                    let (newest, parts) = uploads
                        .entry(upload.to_owned())
                        .or_insert((SystemTime::UNIX_EPOCH, Vec::new()));
                    *newest = (*newest).max(entry.last_used);
                    parts.push((entry.key, entry.digest));
                }
                None => {}
            }
        }
        for (newest, parts) in uploads.into_values() {
            if live(newest, now) {
                for (key, digest) in parts {
                    found.blobs.insert(digest);
                    found.entries.insert(key);
                }
            }
        }
        Ok(found)
    }
}

/// [`InProgress`] of one cache, listed the first time a policy meets an upload's entry, so a
/// pass that meets none lists nothing more.
struct Uploads<'a> {
    view: &'a dyn EvictionView,
    cache: Option<&'a CacheName>,
    now: SystemTime,
    found: Option<InProgress>,
}

impl<'a> Uploads<'a> {
    /// For `cache`, if it takes client uploads (`uploads`), else nothing is held.
    fn new(
        view: &'a dyn EvictionView,
        cache: &'a CacheName,
        uploads: bool,
        now: SystemTime,
    ) -> Self {
        Self {
            view,
            cache: uploads.then_some(cache),
            now,
            found: None,
        }
    }

    /// Whether `entry` belongs to an upload in progress.
    async fn holds(&mut self, entry: &EntrySummary) -> Result<bool> {
        let Some(cache) = self.cache else {
            return Ok(false);
        };
        if upload_of(entry.key.key.as_str()).is_none() {
            return Ok(false);
        }
        if self.found.is_none() {
            self.found = Some(InProgress::of(self.view, cache, self.now).await?);
        }
        Ok(self
            .found
            .as_ref()
            .is_some_and(|found| found.entries.contains(&entry.key)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::{low_water, over};

    #[test]
    fn hysteresis_drains_from_past_the_limit_down_to_the_low_water_mark() {
        let draining = Mutex::new(false);
        assert_eq!(low_water(1000, 95), 950);
        assert_eq!(low_water(u64::MAX, 100), u64::MAX);
        assert_eq!(over(&draining, 1000, 1000, 950), None, "at the limit");
        assert_eq!(over(&draining, 1001, 1000, 950), Some(51), "past it");
        assert_eq!(over(&draining, 980, 1000, 950), Some(30), "still draining");
        assert_eq!(over(&draining, 950, 1000, 950), None, "down to the mark");
        assert_eq!(
            over(&draining, 980, 1000, 950),
            None,
            "within the limit again"
        );
    }
}
