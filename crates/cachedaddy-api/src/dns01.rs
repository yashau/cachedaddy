//! The DNS-01 provider trait, for ACME certificates by DNS challenge (wildcards).
//!
//! A provider is only the calls to one DNS service: put a TXT record, remove it. Everything
//! around them is the core's and the same for every provider: following `_acme-challenge`
//! CNAMEs, finding the zone, waiting for the record to propagate, timeouts, retries with
//! backoff, cleaning up after a failure, metrics and logs. The docs' *Writing a DNS provider* is
//! the guide to writing one; `cachedaddy-conformance`'s `dns01` module is the test kit every provider runs.

use std::fmt::Debug;

use crate::{BoxFuture, Result};

/// Publishes ACME DNS-01 challenge records in one DNS service (Cloudflare, RFC 2136 dynamic
/// update).
///
/// **The core guarantees:** it asks for one TXT record per challenge, at the name the challenge's
/// `_acme-challenge` name leads to once its CNAMEs are followed, in the zone it found holding
/// that name; it checks that every authoritative nameserver of the zone answers with the value
/// before it tells the ACME server to validate; and it deletes the record afterwards, whether
/// validation passed or not. Two challenges may share a name (a domain and its wildcard): each is
/// its own record, created and deleted on its own.
///
/// **A plugin must:** create the record beside any others at that name, never replacing them;
/// delete exactly the record it created; return from [`Dns01Provider::create`] once its
/// service has accepted the record (or, if it declares [`Dns01Needs::reports_propagation`],
/// once the service says every one of its nameservers has it); and map its service's errors:
/// [`crate::Error::Unauthenticated`] for credentials refused or not allowed to change the zone,
/// [`crate::Error::Unavailable`] for a service that did not answer or failed (a retry may
/// succeed), [`crate::Error::Invalid`] for a record the service will never take. Each message
/// names the service's own answer.
pub trait Dns01Provider: Send + Sync + Debug {
    /// What the provider declares about itself, which the core plans around. The default: the
    /// core checks the zone's authoritative nameservers itself.
    fn needs(&self) -> Dns01Needs {
        Dns01Needs::new()
    }

    /// Creates `record`, adding it to any TXT records already at its name, and returns once the
    /// service has accepted it, with what [`Dns01Provider::delete`] needs to remove it.
    ///
    /// # Errors
    ///
    /// The service's error, such as a refused update or a zone the credentials cannot change.
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>>;

    /// Deletes a record this provider created, and no other. Success if it is already gone.
    ///
    /// # Errors
    ///
    /// The service's error.
    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>>;
}

/// One challenge record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxtRecord {
    /// The fully qualified name, with its trailing dot: `_acme-challenge.<domain>.`, or where its
    /// CNAMEs lead.
    pub name: String,
    /// The zone holding `name`, fully qualified with its trailing dot (the owner of its SOA
    /// record), as the core found it.
    pub zone: String,
    /// The TXT value (the key authorisation's digest).
    pub value: String,
}

impl TxtRecord {
    /// The zones a provider that looks its zone up by name tries, in order, each fully
    /// qualified with its trailing dot: [`TxtRecord::zone`] first (what the core found from the
    /// SOA), then every other name `name` is under, longest first, down to two labels.
    ///
    /// The provider takes the first its service holds and its credentials can see. So the zone
    /// is still found where the service's zone differs from the one the resolvers named (a view
    /// of the zone split between inside and outside, a sub-zone kept at the provider as a zone of
    /// its own), and only names `name` is under are asked about: when the challenge name's CNAME
    /// leads into a zone of its own, the provider never asks for the zone the certificate's
    /// names are in, which its credentials need not see.
    #[must_use]
    pub fn zone_candidates(&self) -> Vec<String> {
        let fqdn = |name: &str| {
            let mut name = name.trim_end_matches('.').to_ascii_lowercase();
            name.push('.');
            name
        };
        let zone = fqdn(&self.zone);
        let name = fqdn(&self.name);
        let mut candidates = vec![zone.clone()];
        let mut rest = name.as_str();
        // Down to two labels ("example.org."): a provider holds no top-level domain.
        while rest.matches('.').count() >= 2 {
            if rest != zone {
                candidates.push(rest.to_owned());
            }
            rest = rest.split_once('.').map_or("", |(_, parent)| parent);
        }
        candidates
    }
}

/// The provider's own handle on a record it created, such as Cloudflare's record id. Opaque to
/// the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordId(pub String);

/// What a provider declares about itself. Built from [`Dns01Needs::new`]; more needs may be
/// added, each off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dns01Needs {
    /// The provider's `create` returns only once its service reports the record on every one of
    /// its nameservers (Route 53's `INSYNC`), so the core does not ask the nameservers itself.
    pub reports_propagation: bool,
    /// The service keeps only the last this many values at a name and cannot delete one (acme-dns
    /// keeps two): presenting a value pushes the oldest out, and the provider's `delete` does
    /// nothing. Enough for a name and its wildcard; a certificate needs one name per account.
    pub rolling: Option<u8>,
}

impl Dns01Needs {
    /// Nothing declared: the core checks propagation at the zone's nameservers.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            reports_propagation: false,
            rolling: None,
        }
    }

    /// The provider reports propagation itself (see [`Dns01Needs::reports_propagation`]).
    #[must_use]
    pub const fn reports_propagation(mut self) -> Self {
        self.reports_propagation = true;
        self
    }

    /// The service keeps only the last `values` values at a name (see [`Dns01Needs::rolling`]).
    #[must_use]
    pub const fn rolling(mut self, values: u8) -> Self {
        self.rolling = Some(values);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::TxtRecord;

    fn record(name: &str, zone: &str) -> TxtRecord {
        TxtRecord {
            name: name.to_owned(),
            zone: zone.to_owned(),
            value: String::new(),
        }
    }

    #[test]
    fn zone_candidates_start_with_the_core_s_zone_then_walk_up_the_name() {
        // A challenge name whose CNAME leads into a challenge zone: only names it is under,
        // never the zone of the certificate's names.
        assert_eq!(
            record("cache.challenge.example.net.", "challenge.example.net.").zone_candidates(),
            [
                "challenge.example.net.",
                "cache.challenge.example.net.",
                "example.net."
            ]
        );
        // The resolvers named the parent; the provider may hold the sub-zone.
        assert_eq!(
            record("_acme-challenge.cache.example.org", "Example.ORG").zone_candidates(),
            [
                "example.org.",
                "_acme-challenge.cache.example.org.",
                "cache.example.org."
            ]
        );
    }
}
