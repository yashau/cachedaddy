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
mod file;
pub mod forwarded;
mod handler;
mod hashing;
mod leases;
mod linger;
mod listener;
pub mod log_level;
mod metrics;
pub mod min_age;
pub mod net;
mod pins;
mod replica;
mod reserve;
mod route;
mod router;
mod server;
pub mod settings;
pub mod stats;
mod stripes;
pub mod telemetry;

#[cfg(test)]
mod tests;

pub use admin::Health;
pub use body::Body;
pub use coordinator::{InProcessConfig, InProcessCoordinator, InProcessFactory};
pub use evict::Evictor;
pub use fetch::{Endpoint, Fetcher, Options, connection_memory};
pub use handler::{Handler, MinAgeNote, Note, Outcome, Response, Served};
pub use listener::Certificates;
pub use metrics::Metrics;
pub use route::{Authority, Labels, Route, RouteTable, UploadsCap};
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

    /// What the plain HTTP/1 path makes of the request head at the start of `bytes`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[expect(
        clippy::large_enum_variant,
        reason = "for the fuzz target alone, one value per input"
    )]
    pub enum H1 {
        /// A request it serves: its method, target, fields and keep-alive, and the length of
        /// its head.
        Head {
            /// `GET` or `HEAD`.
            method: http::Method,
            /// The request target.
            uri: http::Uri,
            /// The fields, in order.
            headers: http::HeaderMap,
            /// Whether the client keeps the connection.
            keep_alive: bool,
            /// The head's length in bytes.
            len: usize,
        },
        /// The head is not complete yet.
        Partial,
        /// Anything else: hyper's.
        HandOff,
    }

    /// Parses a request head as the plain HTTP/1 path does.
    #[must_use]
    pub fn h1(bytes: &[u8]) -> H1 {
        use crate::listener::h1::{Parsed, parse};
        match parse(bytes) {
            Parsed::Head(head, len) => H1::Head {
                method: head.parts.method,
                uri: head.parts.uri,
                headers: head.parts.headers,
                keep_alive: head.keep_alive,
                len,
            },
            Parsed::Partial => H1::Partial,
            Parsed::HandOff => H1::HandOff,
        }
    }

    /// What an upstream answer's rate-limit fields say.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct RateLimit {
        /// Requests left.
        pub remaining: u64,
        /// The window's quota, if said.
        pub limit: Option<u64>,
        /// How long until the reset, if said.
        pub reset: Option<std::time::Duration>,
        /// The window's length, if said.
        pub window: Option<std::time::Duration>,
    }

    /// What `headers` say of the upstream's rate limit at `now`.
    #[must_use]
    pub fn rate_limit(headers: &http::HeaderMap, now: std::time::SystemTime) -> Option<RateLimit> {
        crate::fetch::upstream::ratelimit::read(headers, now).map(|signal| RateLimit {
            remaining: signal.remaining,
            limit: signal.limit,
            reset: signal.reset,
            window: signal.window,
        })
    }

    /// How long an answer of `status` with `headers` holds its origin under the default
    /// settings (`max_hold` 1 h), and whether because of its status (`true`) or because its
    /// fields said nothing was left (`false`).
    #[must_use]
    pub fn rate_hold(
        status: http::StatusCode,
        headers: &http::HeaderMap,
        now: std::time::SystemTime,
    ) -> Option<(std::time::Duration, bool)> {
        use crate::fetch::upstream::ratelimit::{Cause, hold, read};
        let retry_after = headers
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        let signal = read(headers, now);
        hold(
            status,
            retry_after,
            signal.as_ref(),
            now,
            &crate::settings::Fetch::default(),
        )
        .map(|(hold, cause)| (hold, cause == Cause::Status))
    }
}

// Timing only, not for merge.
