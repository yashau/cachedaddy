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
pub mod evict;
mod fetch;
pub mod forwarded;
mod handler;
mod leases;
mod linger;
mod listener;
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
