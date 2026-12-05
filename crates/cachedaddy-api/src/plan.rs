//! What a protocol hands the core for one request: its [`Plan`] (the key, the [`Class`] and the
//! [`UpstreamRequest`]s), the documents a request is verified from, and a writing cache's
//! [`Retention`].

use std::time::Duration;

use bytes::Bytes;

#[cfg(doc)]
use crate::Protocol;
use crate::{CacheKey, Digest, Headers, Method};

/// A writing cache's eviction defaults ([`Protocol::retention`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Entries unused for longer go, unless the cache's `max_idle` says otherwise.
    pub max_idle: Option<Duration>,
    /// The most each repository's entries may hold, least recently used going first.
    pub max_size_per_repository: Option<u64>,
    /// Whether the global budget may evict it too; otherwise only its own limits do.
    pub in_global_budget: bool,
    /// For a cache that takes uploads: the share, in per cent, of its `max_size` and of
    /// `max_size_per_repository` that uploads in progress may hold before a new one is refused.
    pub uploads_share: Option<u8>,
}

/// What the core does with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The object's key within this cache. Unused for [`Class::PassThrough`] and
    /// [`Class::Dependent`].
    pub key: CacheKey,
    /// How the object is cached.
    pub class: Class,
    /// The upstream requests that fetch it, tried in order on an upstream error (apt's ordered
    /// mirrors, R2); usually one. Empty for [`Class::Synthesised`], [`Class::Write`] and
    /// [`Class::Dependent`].
    pub upstreams: Vec<UpstreamRequest>,
    /// The object's digest when the request already names it (an OCI digest, a `#sha256=`
    /// fragment, a checksum file). The core refuses to store or serve a mismatch (R21).
    pub expected_digest: Option<Digest>,
    /// Whether the fetched body is a document to pass through [`Protocol::rewrite`]. An upstream
    /// `204 No Content` is then a document with an empty body (a module registry's download
    /// step answers in its `X-Terraform-Get` field), served as the `200` the rewrite makes it;
    /// for any other plan a `204` is an unexpected answer (502).
    pub rewrite: bool,
    /// The stats group the request counts under (a package, image, module or crate), if any.
    pub group: Option<String>,
    /// Keys of entries in the same cache that a [`Class::Mutable`] entry must be no older than
    /// to be fresh: an apt index file is fresh only while it was fetched at or after its
    /// suite's `InRelease`, so revalidating the `InRelease` revalidates the index files, and a
    /// client never gets an index older than the signed list of hashes it was served (apt's
    /// "Hash Sum mismatch"). Empty for no such bond. When none of them is cached, the entry is
    /// revalidated whatever its TTL. Other classes ignore it.
    pub fresh_after: Vec<CacheKey>,
    /// The type of request the stats history counts it under beside its group (an OCI
    /// `manifest` or `blob`), if the protocol names one. A few names fixed in the protocol's
    /// code, never derived from the request, so their number stays small.
    pub stats_type: Option<&'static str>,
}

/// How an object is cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Never changes: kept until evicted.
    Immutable,
    /// Fresh for `ttl`, then revalidated with its validators.
    Mutable {
        /// How long a fetched copy is served without asking upstream.
        ttl: Duration,
    },
    /// Built by [`Protocol::synthesise`]; never fetched.
    Synthesised,
    /// Forwarded upstream and streamed back, never stored (`npm audit`, Actions artifacts).
    PassThrough,
    /// A client write the core does ([`Protocol::write_call`]; the Actions cache): stored, not
    /// fetched, and it cannot be refetched.
    Write,
    /// Planned from another document of the same cache, which names what the request fetches
    /// (a Composer dist mirror's archive is found in its package's metadata). The core fetches
    /// [`Protocol::dependency`]'s document and serves the plan [`Protocol::resolve`] makes from
    /// it. The plan's other fields are unused.
    Dependent,
}

/// One request to an upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRequest {
    /// The method; usually [`Method::Get`].
    pub method: Method,
    /// The absolute URL.
    pub url: String,
    /// Fields to send, such as `Accept`. The core adds the upstream's configured credentials,
    /// validators and trace context; it never forwards the client's credentials.
    pub headers: Headers,
}

/// A document of a cache that may name the digest of an object of the same cache
/// ([`Protocol::checksum_documents`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecksumDocument {
    /// Its path below the cache's prefix.
    pub path: String,
    /// The fields it is classified with, such as npm's `Accept` for the abbreviated packument.
    pub headers: Headers,
    /// Whether it is fetched when it is not cached: served to the core as to a client (looked
    /// up, coalesced with clients' requests for it, revalidated past its TTL, a 404
    /// remembered), so it becomes the entry clients read. Otherwise only a copy already stored
    /// is read, fresh or stale, or the one a fetch already under way for a client is bringing
    /// in (joined, as another client would join it), and upstream is never asked for it: for a
    /// document that only sometimes is at hand and whose digests never change (a packument's
    /// for a published version).
    pub fetch: bool,
}

/// A small document held whole: a rewritten index page or a synthesised file. The core bounds
/// its size by the memory cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    /// Header fields to serve with it, such as `Content-Type`. The core sets the length.
    pub headers: Headers,
    /// The bytes.
    pub body: Bytes,
}
