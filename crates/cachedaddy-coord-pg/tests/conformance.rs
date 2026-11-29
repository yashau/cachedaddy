//! The coordinator conformance suite against a real PostgreSQL server (in CI and on the test
//! VMs): each case's replicas are coordinators with pools of their own on one schema. Skipped,
//! with a message, where no server is configured (see `cachedaddy_meta_pg::testing`).

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{Coordinator, HumanDuration, Result};
use cachedaddy_conformance::coordination::CoordinatorHarness;
use cachedaddy_coord_pg::{Config, PgCoordinator};
use cachedaddy_meta_pg::testing::{Scratch, skip};

struct Pg {
    scratch: Scratch,
}

impl CoordinatorHarness for Pg {
    fn skip() -> Option<String> {
        skip()
    }

    fn new() -> impl Future<Output = Self> + Send {
        std::future::ready(Self {
            scratch: Scratch::new(),
        })
    }

    async fn replica(&self, name: &str, lease: Duration) -> Result<Arc<dyn Coordinator>> {
        let config = Config {
            lease: HumanDuration(lease),
            owner: Some(self.owner(name)),
            connection: self.scratch.connection(),
        };
        Ok(Arc::new(PgCoordinator::open(&config).await?))
    }

    fn owner(&self, name: &str) -> String {
        format!("replica-{name}.internal:9090")
    }
}

cachedaddy_conformance::coordinator_tests!(Pg);
