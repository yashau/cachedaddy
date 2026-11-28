//! The in-process coordinator: leases for one replica.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{Acquired, BoxFuture, Coordinator, Lease, LeaseKey, Result};

/// How long a lease lasts unless renewed.
const LEASE: Duration = Duration::from_secs(30);

/// Leases within one process. The fetcher already coalesces in process, so a second live lease on
/// a key is never asked for; it is still refused, as the trait requires, and a lease whose holder
/// stopped renewing lapses and is taken over.
#[derive(Debug, Default)]
pub struct InProcessCoordinator {
    held: Mutex<HashMap<LeaseKey, SystemTime>>,
}

impl InProcessCoordinator {
    /// No leases held.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Coordinator for InProcessCoordinator {
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>> {
        let now = SystemTime::now();
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let answer = match held.get(&key) {
            Some(expires) if *expires > now => Acquired::Held {
                owner: "this process".to_owned(),
            },
            _ => {
                let expires_at = now + LEASE;
                held.insert(key.clone(), expires_at);
                Acquired::Granted(Lease { key, expires_at })
            }
        };
        Box::pin(async move { Ok(answer) })
    }

    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let answer = match held.get_mut(&lease.key) {
            Some(expires) if *expires == lease.expires_at => {
                *expires = SystemTime::now() + LEASE;
                Some(Lease {
                    key: lease.key,
                    expires_at: *expires,
                })
            }
            _ => None,
        };
        Box::pin(async move { Ok(answer) })
    }

    fn release(&self, lease: Lease) -> BoxFuture<'_, Result<()>> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held.get(&lease.key) == Some(&lease.expires_at) {
            held.remove(&lease.key);
        }
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Acquired, CacheKey, CacheName, Coordinator, EntryKey, LeaseKey};

    use super::InProcessCoordinator;

    fn key() -> LeaseKey {
        LeaseKey {
            entry: EntryKey {
                cache: CacheName::new("npm").unwrap(),
                key: CacheKey::new("lodash"),
            },
            part: None,
        }
    }

    #[tokio::test]
    async fn one_live_lease_per_key() {
        let coordinator = InProcessCoordinator::new();
        let Acquired::Granted(lease) = coordinator.acquire(key()).await.unwrap() else {
            panic!("the first acquire is granted");
        };
        assert!(matches!(
            coordinator.acquire(key()).await.unwrap(),
            Acquired::Held { .. }
        ));
        let renewed = coordinator.renew(lease.clone()).await.unwrap().unwrap();
        assert!(coordinator.renew(lease).await.unwrap().is_none());
        coordinator.release(renewed).await.unwrap();
        assert!(matches!(
            coordinator.acquire(key()).await.unwrap(),
            Acquired::Granted(_)
        ));
    }
}
