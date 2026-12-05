//! Stats history (R38): the counts the core rolls up per cache, per stats group and per named
//! client address prefix, in hourly and daily buckets, and the metadata store calls that keep
//! them ([`crate::MetadataStore::add_stats`], [`crate::MetadataStore::stats`],
//! [`crate::MetadataStore::prune_stats`]).
//!
//! The core counts in memory and flushes about once a minute: a flush adds its counts to the
//! bucket's rows, so replicas sharing a store each add their own and the rows hold the sum.

use std::time::SystemTime;

use serde::Serialize;

use crate::CacheName;

/// The counts of one row: what one cache, group or client did in one bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct StatsCounts {
    /// Requests routed to the cache, whatever their result.
    pub requests: u64,
    /// Served from storage while fresh.
    pub hits: u64,
    /// Fetched upstream: nothing was stored, or the stored copy had gone stale and upstream
    /// answered with a new one (also counted in `refetched`).
    pub misses: u64,
    /// A stale entry upstream confirmed unchanged (a 304, or a `HEAD` with the same digest),
    /// renewed and served from storage.
    pub revalidated: u64,
    /// A stale copy served because upstream failed (R19).
    pub stale: u64,
    /// Joined another request's fetch (R25).
    pub coalesced: u64,
    /// Answered from a remembered upstream 404 or 410.
    pub negative: u64,
    /// Answered with a 5xx status.
    pub errors: u64,
    /// Response body bytes sent to clients.
    pub bytes_served: u64,
    /// Body bytes received from upstreams, counted for the cache and for the group of the
    /// request a fetch is for (a coalesced fetch once, for the request that started it). Client
    /// and type rows have none: a fetch belongs to no client, and a request's type is not carried
    /// down to its upstream calls.
    pub upstream_bytes: u64,
    /// Upstream calls that failed: no connection, no answer in time, a 5xx, a broken body.
    /// Counted as `upstream_bytes` is.
    pub upstream_errors: u64,
    /// Entries evicted. Per cache only.
    pub evictions: u64,
    /// HTTP requests sent upstream (or tried: one that got no connection counts too), whatever
    /// they were for: a miss's fetch, a revalidation (answered 304 or not), each redirect
    /// followed, each ranged part (and each asked again beside a stalled one), a token request,
    /// a call forwarded with the client's credential. One miss can make several, a revalidation makes one without being a miss,
    /// and a coalesced request makes none. Counted as `upstream_bytes` is.
    pub upstream_requests: u64,
    /// Upstream answers of 404 or 410, whether or not the cache then remembers them (a negative
    /// entry) or tries another upstream. Counted as `upstream_bytes` is.
    pub upstream_not_found: u64,
    /// Client writes committed: an Actions cache save that made its entry
    /// (`FinalizeCacheEntryUpload` answered with an id), not one refused or already there.
    /// Counted for the cache and the repository's group.
    pub saves: u64,
    /// The bytes of the entries `saves` committed.
    pub saved_bytes: u64,
    /// The `misses` that replaced a stale copy: a revalidation upstream answered with a new
    /// body, served with a success status. With `revalidated`, every stale entry asked upstream
    /// again and answered.
    pub refetched: u64,
    /// The bytes the cache refers to, as of the bucket's last flush (a level, not a count: a
    /// flush replaces it, and one without it keeps the stored value). Per cache only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
}

impl StatsCounts {
    /// How many counts there are (the storage level aside).
    pub const LEN: usize = 17;

    /// The counts' names, in [`Self::counts`] order: the fields' names, as the API and the
    /// stores name them.
    pub const NAMES: [&'static str; Self::LEN] = [
        "requests",
        "hits",
        "misses",
        "revalidated",
        "stale",
        "coalesced",
        "negative",
        "errors",
        "bytes_served",
        "upstream_bytes",
        "upstream_errors",
        "evictions",
        "upstream_requests",
        "upstream_not_found",
        "saves",
        "saved_bytes",
        "refetched",
    ];

    /// Adds `other`'s counts to these; its storage level, if it has one, replaces this one.
    pub fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.hits += other.hits;
        self.misses += other.misses;
        self.revalidated += other.revalidated;
        self.stale += other.stale;
        self.coalesced += other.coalesced;
        self.negative += other.negative;
        self.errors += other.errors;
        self.bytes_served += other.bytes_served;
        self.upstream_bytes += other.upstream_bytes;
        self.upstream_errors += other.upstream_errors;
        self.evictions += other.evictions;
        self.upstream_requests += other.upstream_requests;
        self.upstream_not_found += other.upstream_not_found;
        self.saves += other.saves;
        self.saved_bytes += other.saved_bytes;
        self.refetched += other.refetched;
        if other.storage_bytes.is_some() {
            self.storage_bytes = other.storage_bytes;
        }
    }

    /// Whether every count is zero (the storage level aside).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counts() == [0; Self::LEN]
    }

    /// The counts, in field order (the storage level aside), as the stores keep them.
    #[must_use]
    pub const fn counts(&self) -> [u64; Self::LEN] {
        [
            self.requests,
            self.hits,
            self.misses,
            self.revalidated,
            self.stale,
            self.coalesced,
            self.negative,
            self.errors,
            self.bytes_served,
            self.upstream_bytes,
            self.upstream_errors,
            self.evictions,
            self.upstream_requests,
            self.upstream_not_found,
            self.saves,
            self.saved_bytes,
            self.refetched,
        ]
    }

    /// The counts from [`Self::counts`]' order, with a storage level.
    #[must_use]
    pub const fn from_counts(counts: [u64; Self::LEN], storage_bytes: Option<u64>) -> Self {
        let [
            requests,
            hits,
            misses,
            revalidated,
            stale,
            coalesced,
            negative,
            errors,
            bytes_served,
            upstream_bytes,
            upstream_errors,
            evictions,
            upstream_requests,
            upstream_not_found,
            saves,
            saved_bytes,
            refetched,
        ] = counts;
        Self {
            requests,
            hits,
            misses,
            revalidated,
            stale,
            coalesced,
            negative,
            errors,
            bytes_served,
            upstream_bytes,
            upstream_errors,
            evictions,
            upstream_requests,
            upstream_not_found,
            saves,
            saved_bytes,
            refetched,
            storage_bytes,
        }
    }
}

/// What a row counts within its cache.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dimension {
    /// The whole cache.
    Cache,
    /// One stats group (a package, image, module, crate), as the protocol names it.
    Group(String),
    /// One named client address prefix (`[stats] clients`).
    Client(String),
    /// One type of request, as the protocol names it (`Plan::stats_type`: an OCI `manifest`
    /// or `blob`): a few per cache, fixed by the protocol's code.
    Type(String),
}

impl Dimension {
    /// The kind as stored and as the API names it: `cache`, `group`, `client` or `type`.
    #[must_use]
    pub const fn kind(&self) -> DimensionKind {
        match self {
            Self::Cache => DimensionKind::Cache,
            Self::Group(_) => DimensionKind::Group,
            Self::Client(_) => DimensionKind::Client,
            Self::Type(_) => DimensionKind::Type,
        }
    }

    /// The group's, client's or type's name; empty for the whole cache.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Cache => "",
            Self::Group(name) | Self::Client(name) | Self::Type(name) => name,
        }
    }

    /// The dimension a store reads back from a kind and a name; `None` for an unknown kind.
    #[must_use]
    pub fn from_stored(kind: &str, name: &str) -> Option<Self> {
        Some(match DimensionKind::parse(kind)? {
            DimensionKind::Cache => Self::Cache,
            DimensionKind::Group => Self::Group(name.to_owned()),
            DimensionKind::Client => Self::Client(name.to_owned()),
            DimensionKind::Type => Self::Type(name.to_owned()),
        })
    }
}

/// The kinds of [`Dimension`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DimensionKind {
    /// [`Dimension::Cache`].
    Cache,
    /// [`Dimension::Group`].
    Group,
    /// [`Dimension::Client`].
    Client,
    /// [`Dimension::Type`].
    Type,
}

impl DimensionKind {
    /// `cache`, `group`, `client` or `type`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::Group => "group",
            Self::Client => "client",
            Self::Type => "type",
        }
    }

    /// The kind [`Self::as_str`] names.
    #[must_use]
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "cache" => Some(Self::Cache),
            "group" => Some(Self::Group),
            "client" => Some(Self::Client),
            "type" => Some(Self::Type),
            _ => None,
        }
    }
}

/// The two bucket sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Period {
    /// Hourly buckets.
    Hour,
    /// Daily buckets (24 hourly ones, from midnight UTC).
    Day,
}

/// One row: a bucket's counts for one cache and dimension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsRow {
    /// The bucket's start.
    pub start: SystemTime,
    /// The cache.
    pub cache: CacheName,
    /// What the row counts within it.
    pub dimension: Dimension,
    /// The counts.
    pub counts: StatsCounts,
}

/// One flush: counts to add to an hourly bucket and to the daily bucket it lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsFlush {
    /// The hourly bucket's start.
    pub hour: SystemTime,
    /// The daily bucket's start.
    pub day: SystemTime,
    /// One row per cache and dimension, each at most once; their `start` is ignored.
    pub rows: Vec<StatsRow>,
}

/// Which rows [`crate::MetadataStore::stats`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsQuery {
    /// Hourly or daily rows.
    pub period: Period,
    /// Rows whose bucket starts at or after this.
    pub from: SystemTime,
    /// Rows whose bucket starts before this.
    pub to: SystemTime,
    /// Only this cache's rows, if given.
    pub cache: Option<CacheName>,
    /// Only rows of this kind, if given.
    pub kind: Option<DimensionKind>,
    /// Only rows with this group, client or type name, if given.
    pub name: Option<String>,
}

impl StatsQuery {
    /// Whether `row`, at its bucket start, is one this query reads.
    #[must_use]
    pub fn matches(&self, row: &StatsRow) -> bool {
        row.start >= self.from
            && row.start < self.to
            && self.cache.as_ref().is_none_or(|cache| *cache == row.cache)
            && self.kind.is_none_or(|kind| kind == row.dimension.kind())
            && self
                .name
                .as_deref()
                .is_none_or(|name| name == row.dimension.name())
    }
}

#[cfg(test)]
mod tests {
    use super::{Dimension, StatsCounts};

    #[test]
    fn counts_add_and_storage_is_a_level() {
        let mut total = StatsCounts {
            requests: 2,
            storage_bytes: Some(10),
            ..StatsCounts::default()
        };
        total.add(&StatsCounts {
            requests: 3,
            bytes_served: 7,
            ..StatsCounts::default()
        });
        assert_eq!((total.requests, total.bytes_served), (5, 7));
        assert_eq!(total.storage_bytes, Some(10));
        total.add(&StatsCounts {
            storage_bytes: Some(4),
            ..StatsCounts::default()
        });
        assert_eq!(total.storage_bytes, Some(4));
        assert_eq!(
            StatsCounts::from_counts(total.counts(), Some(4)),
            total,
            "the stored order round-trips"
        );
    }

    #[test]
    fn dimensions_round_trip_through_their_stored_form() {
        for dimension in [
            Dimension::Cache,
            Dimension::Group("lodash".to_owned()),
            Dimension::Client("apps".to_owned()),
            Dimension::Type("manifest".to_owned()),
        ] {
            let kind = dimension.kind().as_str();
            assert_eq!(
                Dimension::from_stored(kind, dimension.name()),
                Some(dimension)
            );
        }
        assert_eq!(Dimension::from_stored("other", ""), None);
    }
}
