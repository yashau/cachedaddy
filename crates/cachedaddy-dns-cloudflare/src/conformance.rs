//! The DNS-01 provider suite against the fake of Cloudflare's API.

use std::future::Future;
use std::sync::Arc;

use cachedaddy_api::{Dns01Provider, HumanDuration, Secret};
use cachedaddy_conformance::dns01::Dns01Harness;

use crate::fake::{FakeCloudflare, TOKEN};
use crate::{Cloudflare, Config};

struct Fake(FakeCloudflare);

impl Fake {
    fn with_token(&self, token: &str) -> Arc<dyn Dns01Provider> {
        Arc::new(
            Cloudflare::new(Config {
                api_token: Secret::new(token.to_owned()),
                zone_id: None,
                ttl: 60,
                timeout: HumanDuration(std::time::Duration::from_secs(2)),
                endpoint: self.0.endpoint.clone(),
            })
            .unwrap(),
        )
    }
}

impl Dns01Harness for Fake {
    fn new() -> impl Future<Output = Self> + Send {
        std::future::ready(Self(FakeCloudflare::start("example.test")))
    }

    fn zone(&self) -> String {
        format!("{}.", self.0.zone())
    }

    fn provider(&self) -> Arc<dyn Dns01Provider> {
        self.with_token(TOKEN)
    }

    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider> {
        self.with_token("not-the-token")
    }

    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send {
        std::future::ready(self.0.values(name))
    }

    fn go_away(&self) -> impl Future<Output = ()> + Send {
        self.0.go_away()
    }
}

cachedaddy_conformance::dns01_provider_tests!(Fake);
