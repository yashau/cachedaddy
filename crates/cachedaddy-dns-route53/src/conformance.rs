//! The DNS-01 provider suite against the fake of Route 53's API.

use std::future::Future;
use std::sync::Arc;

use cachedaddy_api::{Dns01Provider, HumanDuration};
use cachedaddy_conformance::dns01::Dns01Harness;

use crate::fake::{ACCESS_KEY, FakeRoute53, SECRET};
use crate::sigv4::Credentials;
use crate::{Config, Route53};

struct Fake(FakeRoute53);

/// Settings pointed at `fake`, with no keys of their own.
pub fn config(fake: &FakeRoute53) -> Config {
    Config {
        hosted_zone_id: None,
        access_key_id: None,
        secret_access_key: None,
        session_token: None,
        profile: None,
        ttl: 60,
        timeout: HumanDuration(std::time::Duration::from_secs(2)),
        propagation_timeout: HumanDuration(std::time::Duration::from_secs(20)),
        region: "us-east-1".to_owned(),
        endpoint: fake.endpoint.clone(),
    }
}

/// Credentials signing with `secret`.
pub fn keys(secret: &str) -> Credentials {
    Credentials {
        access_key_id: ACCESS_KEY.to_owned(),
        secret_access_key: secret.to_owned(),
        session_token: None,
    }
}

impl Dns01Harness for Fake {
    fn new() -> impl Future<Output = Self> + Send {
        std::future::ready(Self(FakeRoute53::start("example.test.")))
    }

    fn zone(&self) -> String {
        self.0.zone().to_owned()
    }

    fn provider(&self) -> Arc<dyn Dns01Provider> {
        Arc::new(Route53::new(config(&self.0), keys(SECRET)).unwrap())
    }

    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider> {
        Arc::new(Route53::new(config(&self.0), keys("not-the-secret")).unwrap())
    }

    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send {
        std::future::ready(self.0.values(name))
    }

    fn go_away(&self) -> impl Future<Output = ()> + Send {
        self.0.go_away()
    }
}

cachedaddy_conformance::dns01_provider_tests!(Fake);
