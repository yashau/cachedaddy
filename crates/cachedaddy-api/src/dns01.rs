//! The DNS-01 provider trait, for ACME certificates by DNS challenge (wildcards).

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
/// delete exactly the record it created; and return from [`Dns01Provider::create`] once its
/// service has accepted the record (the core waits for the nameservers).
pub trait Dns01Provider: Send + Sync + Debug {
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

/// The provider's own handle on a record it created, such as Cloudflare's record id. Opaque to
/// the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordId(pub String);
