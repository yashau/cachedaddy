//! The in-process coordinator: leases for one replica.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use cachedaddy_api::{
    self as api, Acquired, BoxFuture, Coordinator, Digest, Lease, LeaseKey, Result,
};
use serde::{Deserialize, Serialize};

/// How long a lease lasts unless renewed.
pub const LEASE: Duration = Duration::from_secs(30);

/// Leases within one process. The fetcher already coalesces in process, so a second live lease on
/// a fetch's key is never asked for; a blob's can be (two commits of the same bytes under
/// different keys, or a commit and the sweep), and is refused, as the trait requires. A lease whose
/// holder stopped renewing lapses and is taken over. Tokens count up from 1 across every key.
#[derive(Debug)]
pub struct InProcessCoordinator {
    lease: Duration,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The lease of each key, live or lapsed and not yet taken over: its token and expiry, on the
    /// monotonic clock, so a wall clock stepped forward does not lapse every lease at once.
    held: HashMap<LeaseKey, (u64, Instant)>,
    /// The last token granted.
    token: u64,
}

impl Default for InProcessCoordinator {
    fn default() -> Self {
        Self::with_lease(LEASE)
    }
}

impl InProcessCoordinator {
    /// No leases held; leases of 30 s.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// No leases held; leases of `lease`.
    #[must_use]
    pub fn with_lease(lease: Duration) -> Self {
        Self {
            lease,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Coordinator for InProcessCoordinator {
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>> {
        let now = now();
        let mut state = self.state();
        let answer = match state.held.get(&key) {
            Some((_, expires)) if *expires > now => Acquired::Held {
                owner: "this process".to_owned(),
            },
            _ => {
                state.token += 1;
                let token = state.token;
                let expires_at = now + self.lease;
                state.held.insert(key.clone(), (token, expires_at));
                Acquired::Granted(Lease {
                    key,
                    token,
                    expires_at,
                })
            }
        };
        Box::pin(async move { Ok(answer) })
    }

    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>> {
        let mut state = self.state();
        let answer = match state.held.get_mut(&lease.key) {
            Some((token, expires)) if *token == lease.token => {
                *expires = now() + self.lease;
                Some(Lease {
                    expires_at: *expires,
                    ..lease
                })
            }
            _ => None,
        };
        Box::pin(async move { Ok(answer) })
    }

    fn release(&self, lease: Lease) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        if state
            .held
            .get(&lease.key)
            .is_some_and(|(token, _)| *token == lease.token)
        {
            state.held.remove(&lease.key);
        }
        Box::pin(async { Ok(()) })
    }

    fn reading(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        let now = now();
        let reading = self.state().held.iter().any(|(key, (_, expires))| {
            matches!(key, LeaseKey::Read { digest: read, .. } if *read == digest) && *expires > now
        });
        Box::pin(async move { Ok(reading) })
    }
}

/// Now on the monotonic clock, as tokio has it (paused and advanced in tests).
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// The configuration of `[coordination] type = "in-process"`: none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InProcessConfig {}

/// The factory of `type = "in-process"`, the coordinator when `[coordination]` is left out.
#[derive(Debug, Clone, Copy, Default)]
pub struct InProcessFactory;

impl api::Factory for InProcessFactory {
    type Plugin = dyn Coordinator;
    type Config = InProcessConfig;
    const TYPE: &'static str = "in-process";

    fn build(&self, _: InProcessConfig) -> BoxFuture<'static, Result<Arc<dyn Coordinator>>> {
        Box::pin(async { Ok(Arc::new(InProcessCoordinator::new()) as Arc<dyn Coordinator>) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    use cachedaddy_api::{Coordinator, Result};
    use cachedaddy_conformance::coordination::CoordinatorHarness;

    use super::InProcessCoordinator;

    /// One coordinator: every "replica" of a case is this process.
    struct InProcess(OnceLock<Arc<InProcessCoordinator>>);

    impl CoordinatorHarness for InProcess {
        fn new() -> impl Future<Output = Self> + Send {
            std::future::ready(Self(OnceLock::new()))
        }

        fn replica(
            &self,
            _: &str,
            lease: Duration,
        ) -> impl Future<Output = Result<Arc<dyn Coordinator>>> + Send {
            let shared = self
                .0
                .get_or_init(|| Arc::new(InProcessCoordinator::with_lease(lease)));
            std::future::ready(Ok(Arc::clone(shared) as Arc<dyn Coordinator>))
        }

        fn owner(&self, _: &str) -> String {
            "this process".to_owned()
        }
    }

    cachedaddy_conformance::coordinator_tests!(InProcess);
}
