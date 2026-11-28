//! The DNS-01 provider trait, for ACME certificates by DNS challenge (wildcards).

use std::fmt::Debug;

use crate::{BoxFuture, Result};

/// Publishes ACME DNS-01 challenge records in one DNS service (Cloudflare, RFC 2136 dynamic
/// update).
///
/// **The core guarantees:** it asks for one TXT record per challenge, tells the ACME server to
/// validate only after [`Dns01Provider::create`] returns, and deletes the record afterwards,
/// whether validation passed or not.
///
/// **A plugin must:** create and delete the record, and say when it is visible by returning from
/// `create` only then.
pub trait Dns01Provider: Send + Sync + Debug {
    /// Creates `record` and returns once it is visible at the zone's authoritative servers, with
    /// what [`Dns01Provider::delete`] needs to remove it.
    ///
    /// # Errors
    ///
    /// The service's error, or [`crate::Error::Unavailable`] if the record did not become
    /// visible in the provider's time limit.
    fn create(&self, record: TxtRecord) -> BoxFuture<'_, Result<RecordId>>;

    /// Deletes a record this provider created. Success if it is already gone.
    ///
    /// # Errors
    ///
    /// The service's error.
    fn delete(&self, record: TxtRecord, id: RecordId) -> BoxFuture<'_, Result<()>>;
}

/// One challenge record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxtRecord {
    /// The fully qualified name, `_acme-challenge.<domain>.`.
    pub name: String,
    /// The TXT value (the key authorisation's digest).
    pub value: String,
}

/// The provider's own handle on a record it created, such as Cloudflare's record id. Opaque to
/// the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordId(pub String);
