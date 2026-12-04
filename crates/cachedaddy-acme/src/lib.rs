//! ACME for cachedaddy: certificates ordered by DNS-01 challenge (wildcards too), kept in the
//! metadata store, renewed by the CA's renewal information (RFC 9773) or at two-thirds of their
//! lifetime, and swapped into running listeners without a restart.
//!
//! - [`config`]: `[acme]` (the server and account) and `[[certificate]]` (what to keep).
//! - [`Manager`]: one task per certificate; listeners take its [`Manager::certificates`].
//! - The DNS providers are plugins ([`cachedaddy_api::Dns01Provider`]); this crate finds where
//!   each challenge record goes (following `_acme-challenge` CNAMEs, finding the zone:
//!   [`order::publish`]) and waits until every authoritative nameserver serves it before the CA
//!   is asked to validate.
//! - Several replicas sharing the metadata store order through the coordinator's lease, one at
//!   a time; the others serve what it stored.

pub mod cert;
pub mod config;
pub mod dns;
mod http;
mod manager;
pub mod order;
pub mod store;
pub mod timing;

pub use manager::{Decision, Manager, PICK_UP, Setup, decide};
