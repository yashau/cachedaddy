# Writing a DNS provider

ACME orders certificates by DNS-01: for each name, a TXT record at `_acme-challenge.<name>`. A
DNS provider is the plugin that puts that record in one DNS service and takes it away again.
It is only those API calls. Everything around them belongs to the core and is the same for
every provider:

- following `_acme-challenge` CNAMEs (delegation) and finding the zone from its SOA;
- waiting until every authoritative nameserver serves the record, unless the provider reports
  propagation itself;
- timeouts, retries with backoff, and the lease that lets only one replica order;
- deleting every record afterwards, whether the order passed, failed or was abandoned;
- metrics and logs.

A provider never sees ACME, the certificate, the configuration of other sections or the
metadata store.

## The trait

In `cachedaddy-api` (`dns01.rs`), next to the other plugin traits. A provider depends on that
crate alone.

```rust
pub trait Dns01Provider: Send + Sync + Debug {
    /// What the provider declares; by default the core checks the nameservers itself.
    fn needs(&self) -> Dns01Needs { Dns01Needs::new() }
    /// Adds `record` beside any TXT records at its name; returns its handle for `delete`.
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>>;
    /// Deletes that record and no other; success if it is already gone.
    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>>;
}

pub struct TxtRecord {
    pub name: String,  // fully qualified, trailing dot; where the CNAMEs led
    pub zone: String,  // the zone holding it, as the core found it (a hint; use it or look up)
    pub value: String, // the TXT value
}
pub struct RecordId(pub String); // the provider's own handle (a record id), opaque to the core
```

The contract:

- **Beside, never instead.** A name and its wildcard share one challenge name, so two records
  can live there at once. Someone else's records may be there too. Add your record; never
  replace the set.
- **The record's zone, not the certificate's.** With a delegated challenge name, `name` and
  `zone` are where the CNAMEs led, often a zone kept for challenges alone and unrelated to the
  certificate's names (design.md, "Delegating `_acme-challenge`"). Work from `name` and `zone`
  only, and expect a credential scoped to that zone alone: never look up or touch the zone of the
  certificate's own names.
- **Idempotent.** Creating a record that already exists succeeds. Deleting one that is gone
  succeeds.
- **When `create` returns.** Return once the service has accepted the record. If the service
  can say when every one of its nameservers has it (Route 53's `GetChange` reaching `INSYNC`),
  wait for that and declare `Dns01Needs::new().reports_propagation()`. The core then skips its
  own check.
- **Finding the zone.** A service that keeps its zones by name tries
  `record.zone_candidates()` in turn and takes the first its credentials can see: the zone the
  core found, then each other name the record is under, longest first. Only those names are
  asked about, so when `_acme-challenge` is a CNAME into a challenge zone of its own,
  credentials for that zone alone are enough (Cloudflare and Route 53 do this).
- **Values** are ACME's: 43 characters of base64url. The kit's are the same (`dns01::value`),
  since some services, acme-dns among them, take nothing else.
- **Typed errors** (`cachedaddy_api::Error`), each message naming the service's own answer:
  - `Unauthenticated`: credentials refused, or not allowed to change this zone.
  - `Unavailable`: the service did not answer in time, or failed in a way a retry may fix.
  - `Invalid`: a record the service will never take as sent.
- **A service that cannot delete** (acme-dns keeps the last two values of an account) declares
  `Dns01Needs::new().rolling(2)`, and its `delete` does nothing. The conformance suite then
  does not expect records to leave, and presents at most that many at one name.
- **Bounded.** Every call has its own timeout (a `timeout` setting, 10 s by default), so a
  service that hangs fails as `Unavailable`.

## A minimal provider

A crate `cachedaddy-dns-<name>` that depends on `cachedaddy-api` and nothing of the core:

```rust
use std::sync::Arc;

use cachedaddy_api::{self as api, BoxFuture, Dns01Provider, Error, RecordId, Result, Secret, TxtRecord};
use serde::{Deserialize, Serialize};

/// `[[dns]] type = "example"`: its settings, parsed by the provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub endpoint: String,
    /// A secret: printed redacted, and `token_file = "/path"` reads it from a file.
    pub token: Secret,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Dns01Provider;
    type Config = Config;
    const TYPE: &'static str = "example";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Dns01Provider>>> {
        Box::pin(async move { Ok(Arc::new(Example { config }) as Arc<_>) })
    }
}

#[derive(Debug)]
struct Example {
    config: Config,
}

impl Dns01Provider for Example {
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>> {
        Box::pin(async move {
            // POST the record; 401/403 -> Error::Unauthenticated, 5xx or no answer ->
            // Error::Unavailable, 400 -> Error::Invalid; "already exists" -> look up its id.
            let id = todo!("call the service");
            Ok(RecordId(id))
        })
    }

    fn delete(&self, _record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            // DELETE by id; 404 is success.
            let _ = (id, Error::NotFound);
            todo!("call the service")
        })
    }
}
```

## Registering it

- One feature in `crates/cachedaddy/Cargo.toml`, `dns-<name> = ["dep:cachedaddy-dns-<name>"]`,
  in the default set.
- One line in `crates/cachedaddy/src/registry.rs`:

  ```rust
  #[cfg(feature = "dns-<name>")]
  registry.dns.add(cachedaddy_dns_<name>::Factory);
  ```

- The feature in `mise.toml`'s `lint:features` list, and the crate in design.md's crate table.

The configuration then takes it with no core change:

```toml
[[dns]]
name = "primary"
type = "<name>"
# ... the provider's own keys, parsed by its Config; secrets also as <key>_file

[[certificate]]
name = "main"
names = ["cache.example.org", "*.cache.example.org"]
dns = "primary"
```

## Testing with the conformance kit

`cachedaddy-conformance`'s `dns01` module is the suite every provider passes. It already holds
the store and coordinator suites, so a provider takes it as one dev-dependency. Implement
`Dns01Harness` over a fake of your service's API, in process: a small hyper server that keeps
records in a map, or the in-process authoritative server behind `cachedaddy-dns-rfc2136`'s
`testing` feature. Then declare the cases:

```rust
impl cachedaddy_conformance::dns01::Dns01Harness for Fake {
    async fn new() -> Self { /* start the fake with one zone */ }
    fn zone(&self) -> String { "example.test.".to_owned() }
    fn provider(&self) -> Arc<dyn Dns01Provider> { /* pointed at the fake */ }
    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider> { /* a wrong token */ }
    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send { /* what it holds */ }
    fn go_away(&self) -> impl Future<Output = ()> + Send { /* stop answering */ }
}

cachedaddy_conformance::dns01_provider_tests!(Fake);
```

The cases:

- a record presented and cleaned up;
- presenting twice;
- cleaning up what is gone;
- two records at one name, beside someone else's;
- eight names at once;
- refused credentials as `Unauthenticated`;
- a service that went away as `Unavailable`, within a minute.

Add your own tests for what is particular to the service: its pagination, rate limits and
error bodies.

**The reference example is `cachedaddy-dns-cloudflare`**: an HTTP API provider in one file
(`src/lib.rs`), a fake of the API (`src/fake.rs`, a hyper server keeping records in memory),
the harness (`src/conformance.rs`, under 60 lines) and its own tests (`src/tests.rs`). Copy
its shape. `cachedaddy-dns-rfc2136` shows a provider whose fake is a DNS server rather than an
HTTP API.

As everywhere in this repository, see each test fail first: break the behaviour, watch the case
fail, put it back.

## Against the real service

Unit tests never call a real API. To check a provider against the real thing, run cachedaddy on
a test VM (never the development machine) with a throwaway zone and a credential scoped to it.
Point `[acme]` at Pebble, or at Let's Encrypt's staging directory, and watch one order go
through: the record created in the zone, the wait, the issuance and the clean-up. Report the
logs as evidence in the pull request. The RFC 2136 provider was checked this way against BIND 9
(design.md, *ACME*).
