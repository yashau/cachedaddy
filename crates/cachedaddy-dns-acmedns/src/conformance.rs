//! The DNS-01 provider suite against the fake acme-dns, an account for each name the suite uses.

use std::future::Future;
use std::sync::Arc;

use cachedaddy_api::{Dns01Provider, HumanDuration, Secret};
use cachedaddy_conformance::dns01::Dns01Harness;

use crate::fake::FakeAcmeDns;
use crate::{Account, AcmeDns, Config};

struct Fake {
    fake: FakeAcmeDns,
    accounts: Vec<Account>,
}

fn provider(server: &str, accounts: Vec<Account>) -> Arc<dyn Dns01Provider> {
    Arc::new(
        AcmeDns::new(Config {
            server: server.to_owned(),
            accounts,
            timeout: HumanDuration(std::time::Duration::from_secs(2)),
        })
        .unwrap(),
    )
}

impl Dns01Harness for Fake {
    fn new() -> impl Future<Output = Self> + Send {
        let fake = FakeAcmeDns::start();
        // The names the suite presents at, each CNAMEd (in the zone's terms) to its account.
        let accounts = std::iter::once("cache".to_owned())
            .chain((0..8).map(|i| format!("host{i}")))
            .map(|label| fake.register(&format!("_acme-challenge.{label}.acme.example.test")))
            .collect();
        std::future::ready(Self { fake, accounts })
    }

    fn zone(&self) -> String {
        "acme.example.test.".to_owned()
    }

    fn provider(&self) -> Arc<dyn Dns01Provider> {
        provider(&self.fake.server, self.accounts.clone())
    }

    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider> {
        let wrong = self
            .accounts
            .iter()
            .cloned()
            .map(|mut account| {
                account.password = Secret::new("not-the-key".to_owned());
                account
            })
            .collect();
        provider(&self.fake.server, wrong)
    }

    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send {
        std::future::ready(self.fake.values(name))
    }

    fn go_away(&self) -> impl Future<Output = ()> + Send {
        self.fake.go_away()
    }
}

cachedaddy_conformance::dns01_provider_tests!(Fake);
