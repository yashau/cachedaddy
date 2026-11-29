//! The DNS-01 provider suite against the fake authoritative server, with TSIG.

use std::future::Future;
use std::sync::Arc;

use cachedaddy_api::{Dns01Provider, HumanDuration, Secret};
use cachedaddy_conformance::dns01::Dns01Harness;

use crate::testing::{FakeDns, Key};
use crate::{Algorithm, Config, Rfc2136};

struct Fake {
    server: FakeDns,
    key: Key,
}

impl Fake {
    fn with_key(&self, key: &Key) -> Arc<dyn Dns01Provider> {
        Arc::new(
            Rfc2136::new(&Config {
                server: self.server.address.to_string(),
                zone: None,
                tsig_key: Some(key.name.clone()),
                tsig_algorithm: key.algorithm,
                tsig_secret: Some(Secret::new(key.base64())),
                unsigned: false,
                ttl: 60,
                timeout: HumanDuration(std::time::Duration::from_secs(2)),
            })
            .unwrap(),
        )
    }
}

impl Dns01Harness for Fake {
    async fn new() -> Self {
        let key = Key {
            name: "cachedaddy-acme.".to_owned(),
            algorithm: Algorithm::HmacSha256,
            secret: (0..32).collect(),
        };
        Self {
            server: FakeDns::start("example.test", Some(key.clone())).await,
            key,
        }
    }

    fn zone(&self) -> String {
        "example.test.".to_owned()
    }

    fn provider(&self) -> Arc<dyn Dns01Provider> {
        self.with_key(&self.key)
    }

    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider> {
        let mut wrong = self.key.clone();
        wrong.secret = vec![7; 32];
        self.with_key(&wrong)
    }

    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send {
        std::future::ready(self.server.txt(name))
    }

    fn go_away(&self) -> impl Future<Output = ()> + Send {
        self.server.halt();
        std::future::ready(())
    }
}

cachedaddy_conformance::dns01_provider_tests!(Fake);
