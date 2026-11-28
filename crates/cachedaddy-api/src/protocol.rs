//! The protocol trait: one ecosystem's mapping from requests to cached objects.

use std::fmt::Debug;
use std::time::Duration;

use bytes::Bytes;

use crate::{CacheKey, Digest, Error, Headers, Method, Request, Result};

/// One ecosystem (npm, OCI, apt, generic HTTP...): it maps a client request to a cache key, a
/// class and the upstream request that fills it, and rewrites or synthesises the few documents
/// that must name the cache.
///
/// **The core guarantees:** routing, access checks, storage, coalescing, freshness bookkeeping,
/// revalidation, stale-on-failure, ranges, eviction, stats and metrics; every response streamed.
/// It strips client credentials, cookies and forwarding headers before going upstream, follows
/// redirects itself, verifies [`Plan::expected_digest`], calls [`Protocol::rewrite`] on a
/// blocking-task pool with a document that fits the memory cap, and never alters an artefact's
/// bytes.
///
/// **A plugin must:** be pure. It never touches storage or the network; every method is a
/// function of its configuration and its arguments. Keys are stable across releases (R15).
/// Rewrites change only the URLs that must name the cache, never an artefact.
pub trait Protocol: Send + Sync + Debug {
    /// Classifies one request.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for a path no rule allows (the client gets 404, R13);
    /// [`Error::Invalid`] for a malformed request.
    fn classify(&self, request: &Request) -> Result<Plan>;

    /// Rewrites a fetched document that [`Plan::rewrite`] marked, so its links name the cache at
    /// [`Request::base_url`]. Gets the upstream's headers and body; returns what is stored and
    /// served.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the document cannot be parsed. The default refuses, for protocols
    /// that never rewrite.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let _ = (request, document);
        Err(Error::Invalid(
            "this protocol rewrites no documents".to_owned(),
        ))
    }

    /// Builds the document for a request classified [`Class::Synthesised`], such as crates'
    /// `config.json`.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] or [`Error::Invalid`] as for [`Protocol::classify`]. The default
    /// refuses, for protocols that synthesise nothing.
    fn synthesise(&self, request: &Request) -> Result<Document> {
        let _ = request;
        Err(Error::NotFound)
    }
}

/// What the core does with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The object's key within this cache. Unused for [`Class::PassThrough`].
    pub key: CacheKey,
    /// How the object is cached.
    pub class: Class,
    /// The upstream requests that fetch it, tried in order on an upstream error (apt's ordered
    /// mirrors, R2); usually one. Empty for [`Class::Synthesised`] and [`Class::Write`].
    pub upstreams: Vec<UpstreamRequest>,
    /// The object's digest when the request already names it (an OCI digest, a `#sha256=`
    /// fragment, a checksum file). The core refuses to store or serve a mismatch (R21).
    pub expected_digest: Option<Digest>,
    /// Whether the fetched body is a document to pass through [`Protocol::rewrite`].
    pub rewrite: bool,
    /// The stats group the request counts under (a package, image, module or crate), if any.
    pub group: Option<String>,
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
    /// A client upload the core stores (the Actions cache); it cannot be refetched.
    Write,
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

/// A small document held whole: a rewritten index page or a synthesised file. The core bounds
/// its size by the memory cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    /// Header fields to serve with it, such as `Content-Type`. The core sets the length.
    pub headers: Headers,
    /// The bytes.
    pub body: Bytes,
}
