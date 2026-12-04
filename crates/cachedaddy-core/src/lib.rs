//! The core of cachedaddy: what is the same for every ecosystem. So far: the listeners (HTTP/1.1
//! and HTTP/2 over TCP, TLS from certificate files or a resolver ACME keeps), forwarded headers from trusted proxies,
//! allowlists, the router and its admission steps, the [`Handler`] seam and the [`Fetcher`]
//! behind it (hot index, coalescing, the upstream client, spooling, verification, freshness,
//! negative and stale caching, the memory cap and touches), the in-process coordinator, the
//! [`Evictor`] with the built-in eviction policies, the orphan sweep and startup
//! reconciliation, the admin listener (health probes and `/metrics`), the exporters' telemetry
//! (logs, spans and metrics queued off the request path), reload and graceful shutdown.

mod admin;
mod auth;
mod body;
mod coordinator;
pub mod deny;
pub mod docs;
pub mod evict;
mod fetch;
pub mod forwarded;
mod handler;
mod leases;
mod linger;
mod listener;
pub mod log_level;
mod metrics;
pub mod min_age;
pub mod net;
mod pins;
mod replica;
mod route;
mod router;
mod server;
pub mod settings;
pub mod stats;
pub mod telemetry;

#[cfg(test)]
mod tests;

pub use admin::Health;
pub use body::Body;
pub use coordinator::{InProcessConfig, InProcessCoordinator, InProcessFactory};
pub use evict::Evictor;
pub use fetch::{Endpoint, Fetcher, Options, connection_memory};
pub use handler::{Handler, MinAgeNote, Outcome, Response, Served};
pub use listener::Certificates;
pub use metrics::Metrics;
pub use route::{Authority, Route, RouteTable};
pub use server::{Drained, Inherited, Reloaded, Server, Spec, StartError};
pub use stats::{Clock, Stats, SystemClock};
pub use telemetry::{ExporterSpec, Telemetry};

/// Parsers private to the core, public for the fuzz targets in `fuzz/` alone: not an API.
#[doc(hidden)]
pub mod fuzzing {
    pub use cachedaddy_api::Credential;

    /// What a `Range` value asks of an object of a known size.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Wanted {
        /// The whole object (the value is ignored).
        Full,
        /// Bytes `start` to `end`, inclusive.
        Part {
            /// The first byte.
            start: u64,
            /// The last byte.
            end: u64,
        },
        /// No byte of it: 416.
        Unsatisfiable,
    }

    /// What `Range: value` asks of an object of `size` bytes; `None` when the value is ignored.
    #[must_use]
    pub fn range(value: &str, size: u64) -> Option<Wanted> {
        use crate::fetch::range::{Wanted as W, parse};
        Some(match parse(value)?.resolve(size) {
            W::Full => Wanted::Full,
            W::Part { start, end } => Wanted::Part { start, end },
            W::Unsatisfiable => Wanted::Unsatisfiable,
        })
    }

    /// The credential in an `Authorization` value.
    #[must_use]
    pub fn credential(value: &str) -> Option<Credential> {
        crate::auth::credential(value)
    }
}
