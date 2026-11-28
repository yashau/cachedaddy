//! The core of cachedaddy: what is the same for every ecosystem. So far: the listeners (HTTP/1.1
//! and HTTP/2 over TCP, TLS from certificate files), forwarded headers from trusted proxies,
//! allowlists, the router and its admission steps, the [`Handler`] seam the request pipeline
//! plugs into, the admin listener (health probes and `/metrics`), reload and graceful shutdown.

mod admin;
mod body;
pub mod forwarded;
mod handler;
mod listener;
mod metrics;
pub mod net;
mod route;
mod router;
mod server;
pub mod settings;

#[cfg(test)]
mod tests;

pub use admin::Health;
pub use body::Body;
pub use handler::{Handler, PlanStub, Response};
pub use metrics::Metrics;
pub use route::{Route, RouteTable, host_name};
pub use server::{Drained, Inherited, Reloaded, Server, Spec, StartError};
