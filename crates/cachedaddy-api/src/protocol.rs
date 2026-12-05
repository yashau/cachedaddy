//! The protocol trait: one ecosystem's mapping from requests to cached objects.

use std::fmt::Debug;
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use crate::{
    Aged, Algorithm, CacheKey, Checksum, ClientBase, Description, Digest, Error, Headers, Method,
    Released, Releases, Request, Result, Secret, Sourced, WriteAnswer, WriteCall, WriteOutcome,
};

/// One ecosystem (npm, OCI, apt, generic HTTP...): it maps a client request to a cache key, a
/// class and the upstream request that fills it, and rewrites or synthesises the few documents
/// that must name the cache.
///
/// **The core guarantees:** routing, access checks, storage, coalescing, freshness bookkeeping,
/// revalidation, stale-on-failure, ranges, eviction, stats and metrics; every response streamed.
/// It strips client credentials, cookies and forwarding headers before going upstream, follows
/// redirects itself, verifies [`Plan::expected_digest`], calls [`Protocol::rewrite`] on a
/// blocking-task pool with a document that fits the memory cap, fetches the document a
/// [`Class::Dependent`] request is planned from as it would for a client, and never alters an
/// artefact's bytes.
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

    /// How clients use this cache when they reach it at `base`: what it is, each client's
    /// setting with the cache's URL filled in, and the paths it answers. The core assembles the
    /// documents a deployment serves about itself from it (`/llms.txt`, `/openapi.json`). Name an
    /// upstream only where a client's setting is a rewrite of the upstream's own URL, never a
    /// credential or anything else of the configuration clients do not use. The default
    /// describes nothing; every plugin in the tree overrides it.
    fn describe(&self, base: &ClientBase) -> Description {
        let _ = base;
        Description::default()
    }

    /// Rewrites a fetched document that [`Plan::rewrite`] marked, so its links name the cache at
    /// [`Request::base_url`]. Gets the upstream's headers (the core's stored fields and the
    /// protocol's own, [`Protocol::stored_fields`]) and body; returns what is stored and served.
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

    /// Builds the document for a request classified [`Class::Synthesised`], such as Go's
    /// `/sumdb/<name>/supported`.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] or [`Error::Invalid`] as for [`Protocol::classify`]. The default
    /// refuses, for protocols that synthesise nothing.
    fn synthesise(&self, request: &Request) -> Result<Document> {
        let _ = request;
        Err(Error::NotFound)
    }

    /// Whether this request's body is streamed to the core instead of read whole before
    /// [`Protocol::classify`]: decided from the method, path, query and fields alone, since the
    /// body has not been read. Only a [`Class::Write`] upload ([`WriteCall::Upload`]) streams;
    /// `classify` then sees an empty body. The default streams nothing.
    fn streams_body(&self, request: &Request) -> bool {
        let _ = request;
        false
    }

    /// Whether a [`Class::PassThrough`] request's own `Authorization` goes to its upstream, to
    /// that upstream's origin only (never to a redirect elsewhere). Client credentials never go
    /// upstream (R22) but here: the Actions cache forwards the calls it does not implement
    /// (artifacts) to GitHub's results service with the job's runtime token, which is the
    /// credential that service needs. A protocol answering `true` must limit it to GitHub's
    /// results host. The default is `false`.
    fn forwards_authorization(&self, request: &Request, plan: &Plan) -> bool {
        let _ = (request, plan);
        false
    }

    /// Eviction defaults for a cache whose data cannot be refetched (the Actions cache, R46),
    /// applied where its configuration sets none. The default is none: an ordinary cache.
    fn retention(&self) -> Option<Retention> {
        None
    }

    /// What a request classified [`Class::Write`] asks the core to do. Pure, like
    /// [`Protocol::classify`]: it parses the call and checks the signature of a URL the cache
    /// issued, never trusting a scope the client names (the core takes scopes from the verified
    /// job token).
    ///
    /// # Errors
    ///
    /// As for [`Protocol::classify`]; [`Error::Unauthenticated`] for a URL whose signature or
    /// expiry fails. The default refuses, for protocols that take no writes.
    fn write_call(&self, request: &Request) -> Result<WriteCall> {
        let _ = request;
        Err(Error::Unsupported(
            "this protocol takes no writes".to_owned(),
        ))
    }

    /// Words what came of a [`WriteCall`] in the protocol's own format: a twirp response, an
    /// Azure Blob answer, an upload or download URL signed for the client. Not called for
    /// [`WriteCall::Download`] when the entry is served.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the outcome cannot be worded; the client gets 500. The default
    /// refuses.
    fn write_answer(
        &self,
        request: &Request,
        call: &WriteCall,
        outcome: WriteOutcome,
    ) -> Result<WriteAnswer> {
        let _ = (request, call, outcome);
        Err(Error::Invalid("this protocol takes no writes".to_owned()))
    }

    /// The document a request classified [`Class::Dependent`] is planned from, as a path below
    /// the cache's prefix: a Composer package's `/p2/<vendor>/<name>.json`, which names the
    /// origin of the archive a dist mirror request asks for. The core classifies a `GET` of it
    /// (no query, no fields, the request's `base_url`) and serves it to itself as it would to a
    /// client: cached, coalesced, revalidated, stale on upstream failure, the same entry as
    /// clients' own requests for it. That plan must be [`Class::Immutable`] or
    /// [`Class::Mutable`]: one document, never a chain.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] or [`Error::Invalid`] as for [`Protocol::classify`]. The default
    /// refuses, for protocols that plan nothing from another document.
    fn dependency(&self, request: &Request) -> Result<String> {
        let _ = request;
        Err(Error::NotFound)
    }

    /// The plan for a request classified [`Class::Dependent`], made from its
    /// [`Protocol::dependency`]'s document: the fields it is served with and its whole body,
    /// never coded. Any class but [`Class::Dependent`]; the core then serves it as if
    /// [`Protocol::classify`] had returned it. Called on a blocking-task pool with a document
    /// that fits the memory cap.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when the document names no such object: the client gets 404, as it
    /// does when the dependency itself is not found upstream. [`Error::Invalid`] when the
    /// document cannot be read: 502. The default refuses.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let _ = (request, dependency);
        Err(Error::NotFound)
    }

    /// Whether `request`, classified [`Class::Dependent`], is planned from its dependency's
    /// SHA-256 alone ([`Protocol::resolve_digest`]) rather than its bytes: a database's detached
    /// signature, keyed by the database it signs. The core then reads no byte of the document:
    /// it takes the digest its entry was stored under, computed once as it was written, so a
    /// request costs neither a read of the document nor a hash of it. The default, `false`,
    /// reads it ([`Protocol::resolve`]).
    fn resolves_by_digest(&self, request: &Request) -> bool {
        let _ = request;
        false
    }

    /// The plan for a request [`Protocol::resolves_by_digest`] names, made from the SHA-256 of
    /// its dependency's bytes, exactly as a client is served them. Any class but
    /// [`Class::Dependent`]. Called on the async runtime: it must be cheap. When the core holds
    /// the document in a form whose digest is not that of the bytes served (a coding, a
    /// rewrite), it reads the document and calls [`Protocol::resolve`] instead, so both must
    /// make the same plan for the same bytes.
    ///
    /// # Errors
    ///
    /// As for [`Protocol::resolve`]. The default refuses.
    fn resolve_digest(&self, request: &Request, dependency: &Digest) -> Result<Plan> {
        let _ = (request, dependency);
        Err(Error::NotFound)
    }

    /// The plan for a request classified [`Class::Dependent`] when its
    /// [`Protocol::dependency`] cannot be had: not found upstream, refused, or failed with
    /// nothing cached to serve. For a protocol whose request can be served without the document,
    /// only less well: a GitHub release asset is fetched unverified when its release's JSON (which
    /// names its digest) is out of reach, as it would be without the JSON at all. Any class but
    /// [`Class::Dependent`]. The default, `None`, answers the client as the dependency failed
    /// (404 for one not found, else 502).
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        let _ = request;
        None
    }

    /// Whether an upstream's 404 or 410 to `upstream` moves on to the plan's next upstream, as a
    /// 5xx does, rather than standing: a CRAN source package superseded since the index that
    /// names it was fetched has moved to the repository's archive, which the plan names next.
    /// The last upstream's answer stands. The default, `false`, lets a 404 stand.
    fn missing_tries_next(&self, upstream: &UpstreamRequest) -> bool {
        let _ = upstream;
        false
    }

    /// Whether the cache's configured upstream fields (`fetch.headers`, its credentials) go
    /// with `upstream`, to that upstream's own origin. A protocol whose plans reach two services
    /// with one cache may keep a token to the one it belongs to: a GitHub release cache sends its
    /// API token to the API alone, never to the download host. The default, `true`, sends them
    /// with every plan's upstream request.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        let _ = upstream;
        true
    }

    /// How long an upstream 404 or 410 is remembered, so clients probing many repositories (R5)
    /// do not each ask upstream. The cache's `fetch.negative_ttl` overrides it; zero turns
    /// negative caching off. The default is one minute.
    fn negative_ttl(&self) -> Duration {
        Duration::from_secs(60)
    }

    /// Answers an upstream's `401` carrying a `WWW-Authenticate` challenge (an OCI registry's
    /// bearer token flow) to `upstream`, the request it refused: the request that fetches a token
    /// for it, or `None` to give up, which fails the fetch. The core sends it with the same
    /// hygiene as any upstream request, reads at most 64 KiB of its answer, passes that to
    /// [`Protocol::token`] and retries the original request once with `Authorization: Bearer
    /// <token>`. A token is reused for the same token request, and for requests of the same
    /// [`Protocol::token_scope`], until shortly before it expires; requests needing one token at
    /// once share its fetch. For a request with a scope and no token held for it, the core also
    /// asks for a token before sending it, handing this the challenge the upstream's origin last
    /// sent less its `scope` (and `error`): a protocol that names the scope from `upstream`
    /// when the challenge names none saves that request the `401` round trip. The default gives
    /// up.
    fn token_request(
        &self,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
    ) -> Option<TokenRequest> {
        let _ = (upstream, challenge);
        None
    }

    /// The token scope `upstream` needs, named before it is sent, so a cached token is tried
    /// first instead of paying a `401` round trip for its challenge: requests of one scope share
    /// a token. It must name everything the token depends on besides the upstream's origin (for
    /// an OCI registry, the repository, the action and the account). A cached token the upstream
    /// rejects is dropped and the challenge answered as usual. The default names none, so every
    /// request meets its challenge first.
    fn token_scope(&self, upstream: &UpstreamRequest) -> Option<String> {
        let _ = upstream;
        None
    }

    /// Reads the token out of the answer to a [`Protocol::token_request`].
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the answer holds no token. The default refuses.
    fn token(&self, answer: Document) -> Result<Token> {
        let _ = answer;
        Err(Error::Invalid(
            "this protocol answers no token challenges".to_owned(),
        ))
    }

    /// The response field a stale entry of `plan` is revalidated by with a `HEAD` first, for
    /// upstreams that count each `GET` (Docker Hub's pull limit counts manifest `GET`s, not
    /// `HEAD`s). The core sends the plan's upstream requests as `HEAD`, with the entry's
    /// validators: a `304`, or a `200` whose field equals the stored entry's, renews the entry
    /// without a `GET`; any other answer goes on to the usual `GET`. The field must be one the
    /// core stores with an entry (such as `docker-content-digest`). The default, `None`,
    /// revalidates with a conditional `GET` alone.
    fn head_validator(&self, plan: &Plan) -> Option<&'static str> {
        let _ = plan;
        None
    }

    /// Another key an object fetched for `plan` is recorded under too, once committed with
    /// `digest`: an OCI manifest fetched by tag is also the manifest of its digest, so a request
    /// by that digest is a hit without asking upstream again. The core records the same entry
    /// under it, in the same commit. The default, `None`, records none.
    fn digest_key(&self, plan: &Plan, digest: &Digest) -> Option<CacheKey> {
        let _ = (plan, digest);
        None
    }

    /// Upstream response fields stored with an entry and replayed to clients, besides the ones
    /// the core always keeps (`content-type` and the rest), for clients that read an
    /// ecosystem's own metadata from them: a Maven repository's `x-checksum-sha1`, which saves
    /// Maven Resolver and Gradle a request for the `.sha1` file. Names lowercase. A rewritten
    /// document is handed them with its other fields and keeps those its rewrite returns (a
    /// paginated answer's `Link`, pointed at the cache); a pass-through answer gets them as
    /// upstream sent them. The default names none.
    fn stored_fields(&self) -> &'static [&'static str] {
        &[]
    }

    /// Digests the client's request names for the object of `plan`, in any [`Algorithm`](crate::Algorithm)
    /// (pacote's `pacote-integrity`, the SRI of an npm tarball the client already knows from
    /// its packument or lockfile). The body of the fetch the request starts must match each, as
    /// [`Plan::expected_digest`]. A wrong one fails that fetch for every client waiting on it,
    /// so only digests a client could not have reason to forge belong here: the client verifies
    /// the same one itself. The default names none.
    fn request_checksums(&self, request: &Request, plan: &Plan) -> Vec<Checksum> {
        let _ = (request, plan);
        Vec::new()
    }

    /// Digests an upstream's answer names for its own body in its header fields, in any
    /// [`Algorithm`](crate::Algorithm) (a Maven repository's `x-checksum-sha1`, which Maven Central sends with every
    /// file, and `x-checksum-sha256`): the body must match each, exactly as
    /// [`Plan::expected_digest`], or nothing is stored and every client gets an aborted body.
    /// Called with the answer's fields, names lowercase. The default names none.
    fn answer_checksums(&self, plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        let _ = (plan, headers);
        Vec::new()
    }

    /// The algorithms the checksums of `plan`'s object may be in, whichever names them (the
    /// request, the answer, a checksum document): a checksum in any other is dropped, and while
    /// its checksum documents are still being read the body is hashed in each of these (beside
    /// SHA-256, always), since their digests arrive only after it starts. The default is
    /// [`Algorithm::STRONG`]. [`Algorithm::Md5`] is listed only where the ecosystem's own
    /// documents name a file by nothing stronger (a Conan revision's manifest), and only for
    /// the plans they verify: it is a check of integrity, not of authenticity.
    fn checksum_algorithms(&self, plan: &Plan) -> &'static [Algorithm] {
        let _ = plan;
        &Algorithm::STRONG
    }

    /// Documents of the same cache that may name the digest of `plan`'s object, tried in order
    /// beside a fetch that is not a revalidation (its last byte waits for them), when nothing
    /// else names one yet (no
    /// [`Plan::expected_digest`], no [`Protocol::request_checksums`]): a Maven repository's
    /// `.sha512` file beside an artefact, the cached packument holding an npm tarball's
    /// `dist.integrity`. The first one at hand goes to [`Protocol::document_checksums`], and the
    /// digests it reads join the fetch's expected digests. One not at hand is skipped: not
    /// cached, or for a [`ChecksumDocument::fetch`] one, not found upstream (the usual case for
    /// an optional checksum file), failed, or too large for the memory cap. When none is, or
    /// the one read names nothing, the object is not verified by them. Each is classified as a
    /// `GET` of its path with its fields and the request's `base_url`, and must be
    /// [`Class::Immutable`] or [`Class::Mutable`], or [`Class::Dependent`] when its own path is
    /// in another document (a conda package's shard, by the hash its subdir's shard index
    /// gives): that dependency is fetched as any request's is, and a document it cannot plan is
    /// not at hand. The default names none.
    fn checksum_documents(&self, request: &Request, plan: &Plan) -> Vec<ChecksumDocument> {
        let _ = (request, plan);
        Vec::new()
    }

    /// Reads the digests of `request`'s object out of the document `source` names
    /// ([`Protocol::checksum_documents`]): its fields and its whole body, never coded. Called on
    /// a blocking-task pool with a document that fits the memory cap. None, for a document that
    /// names no digest of it (or cannot be read). The default reads none.
    fn document_checksums(
        &self,
        request: &Request,
        source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let _ = (request, source, document);
        Vec::new()
    }

    /// Hosts a redirect from `upstream` may lead to, besides the upstream's own and the cache's
    /// `fetch.redirect_hosts`, written as those are (`cdn.example.com`, or `*.example.com` for
    /// any name below it): the storage hosts a well-known upstream sends its objects to, such as
    /// a registry's blob CDN. The core's other redirect rules still apply, and so does its check,
    /// after the name is resolved, that a redirect reaches no private address. The default is
    /// none.
    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        let _ = upstream;
        &[]
    }

    /// Response fields of the upstream's own answer that redirects `upstream` to another host,
    /// carried onto the answer that host gives when it lacks them, so they are stored, served and
    /// read ([`Protocol::stored_fields`], [`Protocol::answer_checksums`]) as if it had sent them:
    /// the Hugging Face Hub names a file's commit, LFS digest and size on its redirect to its
    /// storage CDN, whose answer names none of them. Taken from the last answer on the
    /// upstream's own origin before the redirect leaves it; an answer from the upstream's own
    /// origin keeps its own fields alone. Names lowercase. The default carries none.
    fn redirect_fields(&self, upstream: &UpstreamRequest) -> &'static [&'static str] {
        let _ = upstream;
        &[]
    }

    /// Whether a `301` or `302` answering a `POST` to `upstream` is followed with the same
    /// method and body, as the ecosystem's client does: git asks libcurl for that
    /// (`CURLOPT_POSTREDIR`, `CURL_REDIR_POST_ALL`), so a fetch from a renamed repository's
    /// old name works. The default, `false`, continues as a `GET` without a body, the
    /// historical rule (RFC 9110 15.4.2) that browsers, fetch and most HTTP clients follow. A
    /// `303` always continues as a `GET`; a `307` or `308` always keeps both.
    fn redirect_keeps_post(&self, upstream: &UpstreamRequest) -> bool {
        let _ = upstream;
        false
    }

    /// How the cache answers an upstream `401` or `403` (`status`) that remains once the token
    /// flow has run for `plan`: refused for an account the cache does not hold, or, as Docker
    /// Hub answers for a repository that does not exist or is private, a name the upstream will
    /// not admit to. `Some` answers the client with the refusal's 4xx status and message (worded
    /// by [`Protocol::error_document`] like any error the core answers) and remembers it for the
    /// negative TTL like a 404, so the next request does not ask upstream again. The core never
    /// passes the upstream's `WWW-Authenticate` on, so a client is never sent into a token flow
    /// against the cache. The default, `None`, answers 502, uncached: the cache, not the
    /// client, lacks what the upstream wants.
    fn upstream_refused(&self, plan: &Plan, status: u16) -> Option<Refusal> {
        let _ = (plan, status);
        None
    }

    /// The request budget an upstream publishes for anonymous clients like the cache, which
    /// `upstream` spends: at most so many requests in a window, or so many at once, per source
    /// address. The core paces its requests to it and, once it is spent, answers as if the
    /// upstream were held (stale copies served, misses answered 503 with `Retry-After`) rather
    /// than send what the upstream would refuse. Only for a published figure that binds the
    /// requests the cache makes, and only while the cache holds no credential for the upstream:
    /// the protocol checks its own (an OCI registry's account), and the core skips this when the
    /// cache's `fetch.headers` go to the upstream; a cache's `fetch.upstreams` budget replaces
    /// it. The default, `None`, paces nothing: the upstream's own rate-limit fields still hold
    /// it once it says its budget is spent.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        let _ = upstream;
        None
    }

    /// The body of an error the core answers for this cache, for clients that read errors in
    /// their ecosystem's own format (an OCI registry's `{"errors":[...]}`): given the request's
    /// path below the cache's prefix, the status and the core's message. Applied to every 4xx
    /// and 5xx the core answers itself once the request is routed to this cache (never to an
    /// upstream's answer passed through); the status and the other fields stay. The default,
    /// `None`, keeps the core's plain text.
    fn error_document(&self, path: &str, status: u16, message: &str) -> Option<Document> {
        let _ = (path, status, message);
        None
    }

    /// The `Cache-Control` a client is served with a cached object of `plan`, given how fresh
    /// the cache holds it and the upstream's own `Cache-Control`, if it sent one. Freshness is
    /// the cache's, never the upstream's (R18): a client's HTTP cache keeps the object no longer
    /// than this cache would. `None` serves none. The default is [`cache_control`].
    fn cache_control(
        &self,
        plan: &Plan,
        freshness: Freshness,
        upstream: Option<&str>,
    ) -> Option<String> {
        let _ = plan;
        Some(cache_control(freshness, upstream))
    }

    /// Whether the object `plan` fetches is a metadata document the core may store and serve
    /// with a content coding (zstd, brotli, gzip): a packument, an index page, a JSON or text
    /// listing. The core then asks upstream for any of them, keeps what upstream sent, derives
    /// the others once, and serves each client the best it accepts, decoding for a client that
    /// accepts none. Its digest is of the bytes stored, as always; a plan with an expected
    /// digest is never coded. Never mark an archive, a package or a blob: a client that decodes
    /// a `Content-Encoding` would unpack the file it asked for (proxpi served `.tar.gz` sdists
    /// as gzip-coded tars, and uv and Poetry decoded them into hash mismatches). The default,
    /// `false`, fetches and serves every object as upstream's identity bytes.
    fn compressible(&self, plan: &Plan) -> bool {
        let _ = plan;
        false
    }

    /// Whether the object `plan` fetches may be fetched from upstream in parts, with `Range`
    /// (R20), when it is large and its upstream offers ranges with a strong validator. Never a
    /// volatile index: some upstream caches answer a range of a changed file wrongly. The
    /// default allows it for an immutable object only.
    fn fetch_in_parts(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Immutable)
    }

    /// Whether the object `plan` fetches is only ever appended to between rewrites (the
    /// `RubyGems` compact index): a stale copy is then revalidated by asking upstream for what
    /// follows it, from its last byte on (`Range: bytes=<size - 1>-`, with its validators). A
    /// `206` that starts with that byte, and whose whole file's SHA-256 (`Repr-Digest`, or the
    /// older `Digest`) is that of the copy with the rest appended, is stored as the new object, the
    /// copy's bytes read back from the blob store; one without such a digest, or with another
    /// (the file was rewritten), and a `416` (it shrank), fetch it whole. A `200` or `304` is taken
    /// as for any revalidation. Never for a rewritten or coded document. The default, `false`,
    /// fetches every change whole.
    fn append_only(&self, plan: &Plan) -> bool {
        let _ = plan;
        false
    }

    /// Upstream response fields kept with each entry of `plan`, besides the ones the core keeps
    /// itself, and served with it: what [`Protocol::older`] compares, such as pypi.org's
    /// `X-PyPI-Last-Serial`. Names in lowercase. The default keeps none.
    fn kept_headers(&self, plan: &Plan) -> &'static [&'static str] {
        let _ = plan;
        &[]
    }

    /// Whether an upstream's fresh answer to a revalidation of `plan` (its fields `fetched`) is
    /// older than the entry it would replace (its kept fields `stored`): a CDN node that lags
    /// behind the one the cache asked before. Then the cache keeps its entry and serves it, as it
    /// would a stale copy (not renewed, so the next request asks again), and the older answer
    /// is dropped, so a lagging upstream cannot roll the cache back. devpi refuses a pypi.org
    /// page whose serial is below the one it holds. The default, `false`, takes every answer.
    fn older(&self, plan: &Plan, stored: &Headers, fetched: &Headers) -> bool {
        let _ = (plan, stored, fetched);
        false
    }

    /// What `request` (classified as `plan`) is to a cache's minimum release age (`min_age`): a
    /// document listing versions, which the core serves without the versions still held, or one
    /// version's artefact, which it refuses while that version is held. Asked only when the
    /// cache has a policy. The default, `None`, leaves every request alone: an ecosystem whose
    /// documents carry no release times, or are signed.
    fn aged(&self, request: &Request, plan: &Plan) -> Option<Aged> {
        let _ = (request, plan);
        None
    }

    /// The release times in a document an [`Aged`] request named: the listing's own document
    /// (`request` is then the request for it), the [`Listing::source`](crate::Listing::source),
    /// or an [`Artefact::listing`](crate::Artefact::listing). `sources` holds the further
    /// documents an earlier call asked for ([`Releases::more`]), in the order asked; `cutoff` is
    /// the policy's (a version released after it is held), for a protocol that asks for further
    /// documents only as far as they can matter. Called on a blocking-task pool with documents
    /// that fit the memory cap.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the document cannot be read: the client gets 502, never the
    /// document unfiltered or the artefact unjudged. The default refuses.
    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[Sourced],
        cutoff: SystemTime,
    ) -> Result<Releases> {
        let _ = (request, document, sources, cutoff);
        Err(Error::Invalid(
            "this protocol reads no release times".to_owned(),
        ))
    }

    /// `document` (the listing's own, or its [`Listing::source`](crate::Listing::source)),
    /// written again without the versions in `held` and in the shape `request` asks for: every
    /// pointer to a held version (npm's `latest`, Go's `@latest`) retargeted to the newest one
    /// left, or dropped. `sources` are those [`Protocol::release_times`] asked for. Called on a
    /// blocking-task pool, also when nothing is held, so a document served in another shape than
    /// its source is still written.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when what the request asks for is itself held (a query naming one
    /// version): the client gets [`Protocol::withheld_status`]. [`Error::Invalid`] if the
    /// document cannot be read: 502. The default refuses.
    fn withhold(
        &self,
        request: &Request,
        document: Document,
        sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        let _ = (request, document, sources, held);
        Err(Error::Invalid(
            "this protocol filters no documents".to_owned(),
        ))
    }

    /// The status a request for a held version is refused with, worded by
    /// [`Protocol::error_document`] like any error the core answers. The default is 404, which
    /// clients read as "no such version"; Go's is 403, since after a 404 the go command moves on
    /// to the next `GOPROXY` entry (`direct`), which would fetch the version anyway.
    fn withheld_status(&self, request: &Request) -> u16 {
        let _ = request;
        404
    }

    /// The `ETag` (quoted, as served) of a document [`Protocol::withhold`] wrote for `plan`,
    /// given its bytes as stored, for clients that check a document against its `ETag`: Bundler
    /// 2.4 and older take the `ETag` of a compact index file for the MD5 of the whole file, and
    /// refuse one whose MD5 differs. The default, `None`, has the core make one of the bytes'
    /// SHA-256 (`"sha256-<hex>"`).
    fn written_etag(&self, plan: &Plan, body: &[u8]) -> Option<String> {
        let _ = (plan, body);
        None
    }

    /// The package a version of a listing of several packages ([`Listing::package`] empty: a
    /// conda subdir's repodata names every file of every package) belongs to, in the form
    /// [`Protocol::package_name`] gives, so each version is judged by its own package's age.
    /// `None` (the default) for one it cannot place, judged by the policy's longest age.
    ///
    /// [`Listing::package`]: crate::Listing::package
    fn version_package(&self, version: &str) -> Option<String> {
        let _ = version;
        None
    }

    /// How an artefact is judged when its listing does not date it: the listing does not name
    /// its version, or upstream has no such listing. The default, [`Released::Unknown`], holds
    /// it, since a policy that cannot tell must not let it through; a protocol whose registry
    /// leaves files undated by design may let them through (conda: some records have no
    /// `timestamp`, and a channel without shards dates no file).
    fn undated(&self) -> Released {
        Released::Unknown
    }

    /// A package name from the policy's configuration (an exemption pattern or a per-package
    /// age) in the form [`Listing::package`](crate::Listing::package) and
    /// [`Artefact::package`](crate::Artefact::package) use: a Python project's normal form, a crate
    /// name in lowercase. The default keeps it as written.
    fn package_name(&self, name: &str) -> String {
        name.to_owned()
    }

    /// A version in the form two spellings of the same version share, so a cache's denylist
    /// (`deny`) matches a version however its entry or the listing spells it: PEP 440's normal
    /// form for a Python project (`1.0` and `1.0.0` alike), Go's with its leading `v`. Applied
    /// to the denylist's versions and to [`Releases::versions`](crate::Releases::versions) and
    /// [`Artefact::version`](crate::Artefact::version), which some protocols fill with a file
    /// name (a wheel's): theirs reads the version out of it. The default drops a leading `v` or
    /// `=`, which semver tools accept and registries do not write.
    fn version_name(&self, version: &str) -> String {
        version.trim().trim_start_matches(['v', '=']).to_owned()
    }

    /// The package and the version of what `request` (classified as `plan`) downloads, for a
    /// cache's denylist (`deny`), which refuses it when it names that version: a `.deb` of a
    /// package, a manifest of an image by tag or digest, a release's file in a Maven
    /// repository, a TUF target by its digest. In the names
    /// [`Protocol::package_name`] and [`Protocol::version_name`] normalise. `None` for
    /// anything that is not one version's download. The default is the
    /// [`Aged::Artefact`](crate::Aged::Artefact) [`Protocol::aged`] names, so a protocol with a
    /// minimum release age needs nothing more; a protocol whose listings are signed or carry no
    /// versions (and are never filtered) names its downloads here alone.
    fn artefact_version(&self, request: &Request, plan: &Plan) -> Option<(String, String)> {
        match self.aged(request, plan)? {
            crate::Aged::Artefact(artefact) => Some((artefact.package, artefact.version)),
            crate::Aged::Listing(_) => None,
        }
    }
}

/// How fresh the cache holds an object it serves, for [`Protocol::cache_control`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// [`Class::Immutable`]: kept until evicted.
    Immutable,
    /// [`Class::Mutable`]: fresh for this much longer; zero when it is served stale or after its
    /// time.
    Remaining(Duration),
}

/// A year, the longest `max-age` worth sending (RFC 9111 5.2.2.1 lets a cache treat anything
/// larger as this much), for immutable objects.
pub const IMMUTABLE_MAX_AGE: Duration = Duration::from_hours(365 * 24);

/// The default `Cache-Control`: the upstream's `public`, `private` and `no-transform`
/// directives, which say who may keep the object and whether it may be transformed, followed by
/// the cache's own freshness: `max-age=<seconds left>` for a mutable object, `max-age=31536000,
/// immutable` for an immutable one. The upstream's own freshness directives (`max-age`,
/// `s-maxage`, `no-cache`, `must-revalidate`, `stale-while-revalidate`...) are dropped, since
/// the cache revalidates on its own schedule.
#[must_use]
pub fn cache_control(freshness: Freshness, upstream: Option<&str>) -> String {
    // Written into one string: it is made for every hit.
    let mut value = String::with_capacity(40);
    let mut last = None;
    for directive in upstream.into_iter().flat_map(|value| value.split(',')) {
        let name = directive.split('=').next().unwrap_or_default().trim();
        let Some(kept) = ["public", "private", "no-transform"]
            .into_iter()
            .find(|kept| name.eq_ignore_ascii_case(kept))
        else {
            continue;
        };
        // A directive repeated in a row is kept once.
        if last != Some(kept) {
            value.push_str(kept);
            value.push_str(", ");
            last = Some(kept);
        }
    }
    value.push_str("max-age=");
    match freshness {
        Freshness::Immutable => {
            push_decimal(&mut value, IMMUTABLE_MAX_AGE.as_secs());
            value.push_str(", immutable");
        }
        Freshness::Remaining(left) => push_decimal(&mut value, left.as_secs()),
    }
    value
}

/// Appends `n` in decimal.
fn push_decimal(out: &mut String, mut n: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + u8::try_from(n % 10).unwrap_or(0);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend(digits[at..].iter().map(|&digit| char::from(digit)));
}

/// A `WWW-Authenticate` challenge from an upstream, parsed: the scheme and its parameters
/// (`realm`, `service` and `scope` in a registry's bearer flow).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Challenge {
    /// The scheme, lowercase, such as `bearer`.
    pub scheme: String,
    /// The parameters in order, names lowercase, values unquoted.
    pub params: Vec<(String, String)>,
}

impl Challenge {
    /// The value of the parameter `name`, compared without case.
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(param, _)| param.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// How to fetch a token for a [`Challenge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRequest {
    /// The request, its URL usually built from the challenge's `realm`.
    pub request: UpstreamRequest,
    /// Whether to send the cache's configured upstream credentials with it (a registry's token
    /// endpoint takes the account's basic credentials); without them the token is anonymous.
    pub credentials: bool,
    /// An `Authorization` value of the protocol's own to send with it, such as one account's
    /// basic credentials when a cache fronts several registries. It goes only to the token
    /// request's URL, never to a redirect; the core strips `authorization` from `headers`.
    pub authorization: Option<Secret>,
}

/// What a client is answered for an upstream's final `401` or `403`
/// ([`Protocol::upstream_refused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// A 4xx status; anything else is answered 502.
    pub status: u16,
    /// The message, worded by [`Protocol::error_document`] when the protocol has one.
    pub message: String,
}

/// A request budget of an upstream ([`Protocol::upstream_budget`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Budget {
    /// What spends it: the requests of every cache whose budget has this scope (and the same
    /// figures) count together, as the upstream counts them from one address
    /// (`docker-hub-pulls`).
    pub scope: std::borrow::Cow<'static, str>,
    /// At most this many requests (at least 1) in any span of this length (at least 1 s).
    pub requests: Option<(u32, Duration)>,
    /// At most this many requests (at least 1) at once, each from its send to its body's end.
    pub concurrent: Option<u32>,
}

impl Budget {
    /// At most `requests` in any span of `window`, for `scope`.
    #[must_use]
    pub const fn per(scope: &'static str, requests: u32, window: Duration) -> Self {
        Self {
            scope: std::borrow::Cow::Borrowed(scope),
            requests: Some((requests, window)),
            concurrent: None,
        }
    }

    /// At most `requests` at once, for `scope`.
    #[must_use]
    pub const fn at_once(scope: &'static str, requests: u32) -> Self {
        Self {
            scope: std::borrow::Cow::Borrowed(scope),
            requests: None,
            concurrent: Some(requests),
        }
    }

    /// Whether `url` is on `origin` (`https://host`, without a trailing `/`), and what of it
    /// follows: its path and query, `""` for the origin itself. A longer host
    /// (`https://host.example`) is not on it.
    #[must_use]
    pub fn path_on<'a>(url: &'a str, origin: &str) -> Option<&'a str> {
        let head = url.get(..origin.len())?;
        let rest = &url[origin.len()..];
        (head.eq_ignore_ascii_case(origin) && (rest.is_empty() || rest.starts_with(['/', '?'])))
            .then_some(rest)
    }
}

/// A token from a token endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The bearer token.
    pub value: Secret,
    /// How long it is valid, if the endpoint said. Without it the token serves this one request.
    pub expires_in: Option<Duration>,
}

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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Freshness, cache_control};

    #[test]
    fn a_directive_repeated_in_a_row_is_kept_once() {
        let left = Freshness::Remaining(Duration::from_secs(12_345_678_901));
        assert_eq!(
            cache_control(left, Some("public, PUBLIC")),
            "public, max-age=12345678901"
        );
        // Not in a row: each kept where it stands.
        assert_eq!(
            cache_control(left, Some("public, private, public")),
            "public, private, public, max-age=12345678901"
        );
        assert_eq!(
            cache_control(Freshness::Remaining(Duration::ZERO), Some("")),
            "max-age=0"
        );
    }

    #[test]
    fn cache_control_keeps_who_may_store_and_replaces_freshness() {
        let left = Freshness::Remaining(Duration::from_millis(90_900));
        assert_eq!(cache_control(left, None), "max-age=90");
        assert_eq!(
            cache_control(
                left,
                Some("Public, max-age=300, s-maxage=600, must-revalidate, no-transform")
            ),
            "public, no-transform, max-age=90"
        );
        assert_eq!(
            cache_control(
                Freshness::Immutable,
                Some("private, no-cache=\"set-cookie\"")
            ),
            "private, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control(Freshness::Remaining(Duration::ZERO), Some("no-store")),
            "max-age=0"
        );
    }
}
