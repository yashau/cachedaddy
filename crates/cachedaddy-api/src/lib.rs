//! The plugin traits of cachedaddy and the owned types they exchange.
//!
//! Every major part of cachedaddy is a plugin behind one of the traits here: [`Protocol`],
//! [`BlobStore`], [`MetadataStore`], [`Coordinator`], [`AuthScheme`], [`JobTokenValidator`],
//! [`Dns01Provider`], [`Exporter`] and [`EvictionPolicy`]. The core depends only on these traits,
//! and a plugin depends only on this crate.
//!
//! Rules every trait here follows, so that an out-of-tree loader stays possible later:
//!
//! - **Object-safe.** The core holds every plugin as a trait object (`Arc<dyn Protocol>`).
//! - **Owned types from this crate.** Arguments and results are types defined here (or
//!   re-exported here: [`Bytes`], [`Stream`]), never the core's types.
//! - **Async where I/O happens.** Those methods return a [`BoxFuture`]; pure methods (a protocol's
//!   classification, an auth check) are plain functions.
//! - **Streams, never whole files.** Bodies travel as a [`ByteStream`]. The only whole buffers are
//!   the small documents a protocol rewrites or synthesises ([`Document`]), which the core bounds
//!   by its memory cap.
//!
//! A plugin crate exports one [`Factory`] per plugin it provides; the binary registers each by its
//! configuration `type` name.

mod auth;
mod blob;
pub mod clock;
mod config;
mod coordination;
mod describe;
mod digest;
mod dns01;
pub mod dump;
mod error;
mod eviction;
mod export;
mod factory;
mod http_version;
pub mod links;
mod metadata;
mod min_age;
mod names;
mod plan;
mod protocol;
mod request;
mod stats;
mod stream;
mod write;

use std::future::Future;
use std::pin::Pin;

pub use bytes::Bytes;
pub use futures_core::Stream;

pub use auth::{
    AuthDecision, AuthScheme, Credential, JobScope, JobTokenValidator, Principal, RefScope,
};
pub use blob::{BlobStore, ByteRange, LocalBlob, Space};
pub use config::{ByteSize, HumanDuration, Secret};
pub use coordination::{Acquired, Coordinator, Lease, LeaseKey};
pub use describe::{ApiPath, ClientBase, ClientSetting, Description};
pub use digest::{Algorithm, ByDigest, Checksum, Digest, DigestHasher, DigestMap, DigestSet};
pub use dns01::{Dns01Needs, Dns01Provider, RecordId, TxtRecord};
pub use error::{Error, Result};
pub use eviction::{EvictionPolicy, Victims};
pub use export::{
    Answer, Attributes, Batch, Exporter, HistogramPoint, Level, LogRecord, Metric, MetricData,
    Number, NumberPoint, Push, Sampler, SpanId, SpanKind, SpanRecord, SpanStatus, Takes, TraceId,
    Value,
};
pub use factory::Factory;
pub use http_version::HttpVersion;
pub use metadata::{
    BUDGET_SLOTS, BlobSummary, BudgetGrant, BudgetTake, Entry, EntryKey, EntrySummary,
    EvictionView, GroupUsage, MetadataCondition, MetadataStore, Orphan, Touch, UsageOrder,
    Validators, rank_groups,
};
pub use min_age::{Aged, Artefact, Listing, Released, Releases, SemVer, Source, Sourced, rfc3339};
pub use names::{CacheKey, CacheName, InstanceName, InvalidName};
pub use plan::{ChecksumDocument, Class, Document, Plan, Retention, UpstreamRequest};
pub use protocol::{
    Budget, Challenge, Freshness, IMMUTABLE_MAX_AGE, Protocol, Refusal, Token, TokenRequest,
    cache_control,
};
pub use request::{Headers, Method, Request};
pub use stats::{Dimension, DimensionKind, Period, StatsCounts, StatsFlush, StatsQuery, StatsRow};
pub use stream::ByteStream;
pub use write::{Gone, JobToken, Record, Upload, WriteAnswer, WriteCall, WriteOutcome};

/// A boxed, sendable future: what every async trait method returns, so the traits stay
/// object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A boxed, sendable stream of items, for results too many to collect (listings, scans).
pub type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;
