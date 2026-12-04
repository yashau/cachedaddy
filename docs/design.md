# Design

How cachedaddy meets [requirements.md](requirements.md) (cited as `R<n>`). The choices behind it
are in [decisions.md](decisions.md); what is still open is in
[open-questions.md](open-questions.md). Read this before changing the architecture.

## Shape

One binary. A shared core does everything that is the same for every ecosystem: listening, TLS,
routing, access, coalescing, storage, freshness, eviction, metrics. Every other part is a plugin
behind a trait (see *Plugins*): each ecosystem is a protocol plugin that maps its requests to
cache keys and upstream fetches and rewrites the few documents that must name the cache; storage,
coordination, auth, DNS providers, exporters and eviction policies are plugins too.

```
client ─► listener (TCP, rustls) ─► router (Host, path prefix) ─► access check
        ─► protocol module ─► core: hot index ─► metadata store
                                   │ miss/stale
                                   ▼
                     coalescer (in-process; PostgreSQL lease when replicated)
                                   ▼
                     fetcher ─► upstream
                        │ tee: SHA-256 hasher, local spool, waiting clients
                        ▼
                     blob store (filesystem or S3) + metadata commit
```

## Plugins

Pluggable throughout (R48). Every major part is a trait in `cachedaddy-api`; the core depends only
on those traits.

**Registry.** Each plugin crate exports a factory (`cachedaddy_api::Factory`): a type name
(`TYPE`, the `type` in configuration), a configuration struct (`Config`) it deserialises from its
section's own keys, and an async constructor (`build`) returning the trait object. The binary's
registry has a slot per plugin kind and lists every compiled-in factory, one line each. Loading
the configuration looks up each section's `type` and deserialises its settings, so validation
covers every plugin without starting one; `serve` then builds as many instances as are
configured: two `npm` caches with different upstreams, several `http` caches, one blob store
shared by all. The slots so far are the kinds the configuration instantiates (protocols, blob and
metadata stores, coordinators, exporters); the others join with the sections that name them.

**Two levels.**
- *Compile time:* every plugin crate sits behind a Cargo feature of the binary, and its registry
  line behind the same feature. The default build enables all of them; a build can drop any
  ecosystem or backend it doesn't need. A configuration naming a type not compiled in fails at
  startup with the list of available types.
- *Run time:* configuration enables, configures and instantiates any number of instances.

**Adding an ecosystem** is a new crate implementing the protocol trait, one feature and one
registry line. Nothing in the core changes.

| Trait | Plugins | The core guarantees | A plugin must |
|---|---|---|---|
| Protocol | oci, apt, rpm, apk, npm, pypi, maven, go, crates, composer, conda, pub, rubygems, swift, http, git, actions, tuf, helm, nuget, terraform, huggingface | routing, access, storage, coalescing, freshness bookkeeping, revalidation, stale-on-failure, ranges, eviction, stats, metrics; every response streamed | map a request to a cache key, a class (immutable, mutable with TTL, synthesised, pass-through, write) and an upstream request; give expected digests where known; rewrite or synthesise documents (pure, bounded by the memory cap); plan a request from another cached document (`Class::Dependent`: `dependency`, `resolve`, and `unresolved` for a plan without it); parse a client write and word what came of it (`Class::Write`: `write_call`, `write_answer`, `streams_body`); name its stats group; optionally set its negative TTL, name an upstream's redirect hosts (`redirect_hosts`), carry fields of its redirect to another host onto that host's answer (`redirect_fields`), keep a POST through a 301 or 302 (`redirect_keeps_post`), answer an upstream's token challenge (`token_request`, `token`, `token_scope`), revalidate by `HEAD` (`head_validator`), record an object under its digest too (`digest_key`), answer an upstream's final 401 or 403 (`upstream_refused`), keep upstream fields of its own with an entry (`stored_fields`), keep the cache's upstream fields from an upstream they do not belong to (`upstream_credentials`), name the digests (SHA-256, SHA-1, SHA-512) a request, an answer or another document of the cache gives (`request_checksums`, `answer_checksums`, `checksum_documents`, `document_checksums`), word the core's errors (`error_document`), the `Cache-Control` clients get (`cache_control`), which documents may travel coded (`compressible`) and which upstream fields mark an older answer (`kept_headers`, `older`); for a minimum release age, say what a request is (`aged`), read release times (`release_times`), write a listing without held versions (`withhold`), the status a held version is refused with (`withheld_status`), the `ETag` of a listing it wrote, for clients that check one (`written_etag`), package names' normal form (`package_name`), the package of each version of a listing of several packages (`version_package`) and how an artefact its listing does not date is judged (`undated`); describe how clients use it, for the documents a deployment serves about itself (`describe`, see *Self-description*); never touch storage or the network directly |
| Blob store | fs, s3 | calls `put` only with a verified hash and the exact bytes; never reads an object it has not committed | the five operations in *Blob store*; idempotent `put`; check each body against its digest and size; never show a partial object; ranged reads; durable once `put` returns |
| Metadata store | redb, postgres | reference-changing writes go through one call each; touches arrive in batches | atomic transactions over entries, blobs and counts; the eviction queries and `evict` returning what it dropped; reconciliation's `known_blobs` and `adopt_orphans`; per cache its entries and per stats group its bytes and entries, kept with the entries (stats, Actions, ACME and export queries join with those features); safe for concurrent callers; report the memory it keeps (`memory`), counted in the cap; a shared store counts the request budgets of the replicas (`take_budget`) |
| Coordination | in-process, postgres | asks for a lease before an upstream fetch, renews it while fetching and releases the latest renewal when the fetch ends (also when it is stopped at shutdown) | grant at most one live lease per key; expire leases of a dead owner, by one clock for every replica; give every grant a fencing token larger than any before it for the key, and renew or release only by key and token; report the owner's address |
| Auth scheme | static (bearer, basic), jwt (an OIDC issuer's tokens) | runs it after the address allowlist, before the protocol; logs no secret | turn request credentials into allow or deny (and a principal) without upstream calls on the hot path; say in a few words what a client brings (`describe`), never a secret |
| Job-token validator | GitHub Actions | runs it on every Actions cache call that carries a token; a cache without one refuses every token | verify the token's signature against cached published keys and its expiry, and return its repository id and its refs, each readable, writable or both |
| DNS-01 provider | cloudflare, rfc2136 | asks for one TXT record per challenge and removes it after | create the record, returning once it is visible; delete it |
| Exporter | otlp, loki, sentry (Prometheus `/metrics` is not one: it is pulled from the core on each scrape, with no queue to bound, see *Observability*) | collects the logs, spans and metric collections it `takes` into a bounded queue per signal, off the request path; batches them; sends each `Push` it encodes with its timeout and TLS settings; drops and counts (`cachedaddy.exporter.dropped`) on a full queue or a failed push, never retrying; sends what is queued at shutdown within the grace period | encode a batch into the HTTP requests that ship it, without I/O (`encode`); say which signals it takes (`takes`) and whether an answer means accepted (`accepted`); keep secrets out of errors |
| Eviction policy | global budget (`budget`), per-cache max size (`max-size`), per-cache idle age (`idle-age`) | runs every configured policy in order, applying each one's choice before the next reads the view; calls it again until it chooses nothing; leaves out what is in use; applies reference counts and the orphan grace | choose at most `Victims::MAX` entries or blobs a call from the metadata store's view (`EvictionView`); delete nothing itself |

The in-process coordinator and the three eviction policies are built into the core, since every
build needs them; they still register like any plugin.

The doc comments in `cachedaddy-api` are each trait's full contract. Methods that do I/O return a
boxed future (`BoxFuture`), since an `async fn` in a trait is not object-safe; pure ones
(classifying, rewriting, an auth check) are plain functions. Bodies are a `ByteStream` of `Bytes`
chunks; the only whole buffers are the small rewritten or synthesised documents.

**Conformance.** Each trait ships a shared test suite in `cachedaddy-conformance`; every plugin
must pass it. Blob and metadata suites run against real servers (see *Testing*); the protocol
suite runs each protocol plugin against a recorded upstream in process (keys stable, classes
correct, rewrites leave artefact bytes alone, no direct I/O).

A suite is a set of async cases generic over a *harness*, the one backend-specific part: it makes
a fresh, empty instance (a temporary directory, a bucket, a database schema) and, for metadata,
reopens it and records a newer schema version. A backend's tests implement the harness and invoke
the suite's macro (`blob_store_tests!`, `metadata_store_tests!`, `coordinator_tests!`), which
declares one test per case, so the S3 and PostgreSQL backends run the same cases against RustFS and
PostgreSQL, and the in-process and PostgreSQL coordinators the same coordinator cases. A harness
with no server to run against skips (`skip`), and each case passes after printing why.

| Suite | Cases |
|---|---|
| Blob store | put, get, head, delete; absent objects; list by every prefix length; ranges at every edge (first and last byte, across chunk boundaries, end clamped, empty, start at the end; start past the end or end before start refused); put idempotent; a body of another digest, or shorter or longer than its size, refused with nothing stored; eight concurrent puts of one digest; no partial object visible during a put, after its body fails, after it is cancelled, or after a short body; a 64 MiB streamed put and read growing resident memory by under a quarter of the object, measured in a child process so no other test disturbs it |
| Metadata store | entries put, get and replace (exact to the nanosecond, headers in order); renewal keeps one reference; touches in one batch (latest wins in any order, never lowered, missing keys skipped, a blob's last use the latest of its entries'); the eviction views (cache size counts each blob once and in full, total, both LRU orders); listings longer than a page after a burst of concurrent puts and a large touch batch, and one dropped early; evicting entries and blobs (every referring entry, in any cache), idempotently, returning each entry dropped once; the orphaned size through evictions, re-references, replacements and forgets; reconciliation (`known_blobs` per digest, `adopt_orphans` recording only blobs with no record, as orphans counted in both sizes, a commit before or after keeping its reference); a shared blob kept while any cache refers to it; the orphan two-step (`orphans` strictly before a time, then `forget_orphan` only if still unreferenced; a blob referred to again in between is kept); 64 concurrent writers keeping counts; `insert_entry` never replacing, and of 32 concurrent inserts of one key exactly one inserting, its blob alone counted; `entries_with_prefix` listing exactly a cache's keys with the prefix, in byte order, across pages; `blob_caches` naming each cache that refers to a blob once, through replacements and evictions; data kept across a reopen, and a newer schema version refused, naming the version; a store that shares request budgets (`take_budget` not `None`) granting at most the limit in its window, as much as is left, with when it has room again, and exactly the limit between two handles taking at once |
| Coordinator | 48 concurrent acquires of one key from three replicas grant exactly one, every other answer naming its owner; other keys, and other parts of one entry, are independent; a renewal keeps the key and token and moves the expiry on; a token never granted is neither renewed nor released; a lease that lapses is taken over with a larger token, after which its old holder can neither renew it nor release the new holder's; a lapsed lease nobody took over still renews; a release frees the key at once, every later grant's token is larger, and releasing twice or a key never held succeeds |

**In-tree only.** Plugins are Rust crates compiled in, chosen by Cargo features and
configuration; there is no dynamic or WASM loading. To keep a later out-of-tree loader (for
example WASM components) possible without breaking anything: the traits are object-safe and used as trait objects, take and return owned types
defined in `cachedaddy-api` (no core types), and factories are registered by name at run time, so
a loader would add factories without changing a trait.

## A request, end to end

1. **Accept.** A listener accepts TCP, with TLS if configured, up to its connection cap. A peer
   outside the listener's allowlist that is not a trusted proxy is closed at once. The client
   address and scheme are the socket's, or the forwarded headers' when the peer is a configured
   trusted proxy (R44, see *TLS and access*). Plain HTTP/1 requests without a body are parsed by
   the core itself and the rest by hyper (see *TLS and access*, *Listeners*).
2. **Route.** Methods other than GET, HEAD, POST and PUT get 405. The router picks one cache by
   Host (HTTP/2's authority, or a trusted proxy's forwarded host) and the longest matching path
   prefix, matched by whole segments (`/pypi` matches `/pypi/x`, not `/pypix`). Unknown names and
   paths get 404 naming the host and path. Aliases are extra names on the same cache (R16); the
   request's `base_url` is the scheme, the authority and the prefix, so rewritten documents
   follow the alias the client used. The authority is normalised once, here, for both the route
   and `base_url`, so that one name spelled several ways is one entry: the host lowercase,
   without one trailing dot, an IPv6 address in its canonical form, and the port dropped when it
   is the scheme's default (80 for `http`, 443 for `https`; behind a trusted proxy, the forwarded
   scheme's). Another port stays, since it can be another public endpoint. A port that is not a
   number up to 65535 is 400. Non-ASCII names never route: hyper refuses one in an HTTP/2
   authority and a `Host` that is not visible ASCII counts as none (400), so an IDN is
   configured and sent in its `xn--` form. `hosts` are stored normalised (an IP address in its
   canonical form; a trailing dot or a port refused), and two that normalise alike are refused
   at load, in one cache or two. Every error the core answers
   for a request routed to a cache (a 405 for its method included) may be worded by its protocol
   (`Protocol::error_document`, an OCI registry's `{"errors":[...]}`); the status and the other
   fields stay, and an upstream's answer passed through is left alone.
3. **Admit.** The listener's allowlist, then the cache's (both against the resolved client
   address; 403), then the cache's auth schemes if it has any: any scheme allowing is enough,
   otherwise 503 if a scheme could not judge the credential (its issuer's keys out of reach), else
   401 with every scheme's challenge (R42); a request without a credential from one of
   the cache's `anonymous_from` prefixes needs none. Only then is the request body read whole,
   up to the cache's `max_request_body` (413 past it, 408 if it is slower than `body_timeout`):
   git's `upload-pack` negotiation and the Actions cache API classify by it. An upload whose
   protocol streams it (`Protocol::streams_body`, see *Client writes*) is not read here: its
   body goes to the handler as it arrives. Response bodies are never collected.
4. **Classify.** The protocol module turns the request into a cache key and a class (or refuses
   it: `Error::NotFound` 404, `Error::Invalid` 400, `Error::Unsupported` 405 with
   `Allow: GET, HEAD` for a write to a read-only cache):
   *immutable* (kept until evicted), *mutable* (fresh for a TTL, then revalidated), *synthesised*
   (built by the module, e.g. Go's `/sumdb/<name>/supported`), *pass-through* (forwarded uncached, e.g.
   `npm audit`, Actions artifacts), *write* (Actions cache uploads) or *dependent* (planned from
   another document of the cache, e.g. a Composer dist mirror's archive from its package's
   metadata; see *The fetcher*). A path no rule allows is 404
   (R13). The admitted request and its plan then go to the core's `Handler`
   (`cachedaddy_core::Handler::serve(route, request, plan)`), which does steps 5 to 9: the
   `Fetcher` (see *The fetcher*).
5. **Look up.** The hot index maps the key to an entry: blob hash, size, headers to replay,
   validators (ETag, Last-Modified), fetched-at. A fresh entry is served from the blob store,
   honouring `Range` (R20), from the object's own file where the store keeps one (see *The
   fetcher*, *Serving a hit*). The entry's last-used time is marked in memory (see *Touches*).
6. **Miss or stale.** The coalescer finds or starts the one fetch for this key (R25). Every
   waiter streams from that fetch's spool as bytes arrive.
7. **Fetch.** The fetcher strips client credentials, cookies and forwarding headers, verifies
   upstream TLS, applies per-upstream timeouts, follows redirects itself and keys the result by
   the client's URL (R13, R22). A stale entry is revalidated with its validators; a 304 just
   renews the entry. Upstream failure with a stale copy present serves the copy, marked stale
   (R19). Huge objects are fetched in parts (default 16 MiB, four connections), within the
   one coalesced fetch of the object (R20; see *The fetcher*, *Parts*).
8. **Tee.** The body goes, chunk by chunk, to a SHA-256 hasher, a local spool file and every
   waiter. Nothing is buffered whole (R24). Rewritten documents (npm, PyPI pages, Composer) are
   parsed and rewritten on a blocking-task pool, never on the request's async thread (R23).
9. **Commit.** If an expected digest is known (OCI digest, `#sha256=`, Maven checksum file), the
   hash must match or the object is discarded and the client gets an error (R21). The blob is
   written under its hash, a no-op if it already exists, then one metadata transaction records
   the entry and the reference.
10. **Record.** When the response body ends (or the client leaves), the access log line and the
    request's metric point are written, and the stats accumulator gets its counts (atomics; see
    *Stats history*); trace spans are updated off the request path (R35-R38).

## The fetcher

`cachedaddy_core::Fetcher` is the `Handler` behind the router (`crates/cachedaddy-core/src/fetch`).
What it settles:

**By class.** *Immutable* is fresh until evicted; an entry whose digest differs from the plan's
expected digest is fetched again. *Mutable { ttl }* is fresh while `now < fetched_at + ttl`, then
revalidated; a plan's `fresh_after` keys (apt's index files name their suite's `InRelease`) add
that the entry is no older than each of those entries that is cached, that none of them is being
fetched (a new copy reaches the index only at its commit, after its clients have it), and that at
least one is cached, else it is revalidated too. *Synthesised* is `Protocol::synthesise`, served whole with its length. *Pass-through*
is forwarded with the client's (already bounded) body and streamed back with upstream's status,
never stored or coalesced. *Write* is a client write the core does itself: see *Client writes*. A cached class
requested by `POST` (git's `upload-pack`, keyed by its body) sends the body of the request that
leads the fetch, on a miss and on every revalidation; the key names the body, so every request
the fetch serves asked the same. Any other cached fetch sends none.

**Client writes.** The Actions cache (R11) is the one cache clients write to, and its data cannot
be refetched (R46). Its protocol parses each request into a `WriteCall`
(`Protocol::write_call`, pure: twirp calls, Azure Blob uploads, signed URLs) and words the
`WriteOutcome` (`Protocol::write_answer`); the core does the call
(`crates/cachedaddy-core/src/fetch/write.rs`). An upload's body is streamed: the protocol says so
from the request's head (`Protocol::streams_body`), the router hands the body to
`Handler::upload` unread, any size, each chunk within the listener's `body_timeout`, and the core
spools and hashes it, then stores it as a blob, as a fetch's commit does. Everything is an
ordinary entry of the cache, so reference counts, eviction, reconciliation and export need
nothing new; the fields of a key are percent-encoded where they could hold a `/`, the client's
key last so restore keys match by prefix:

| Key | What |
|---|---|
| `e/<repository>/<version>/<scope>/<key>` | a committed entry, inserted only where absent (`insert_entry`): immutable, a second save is `Exists` |
| `r/<repository>/<version>/<scope>/<key>` | its reservation while it uploads: an empty entry naming a random upload id, inserted only where absent; one unused for the upload's time to live (an upload abandoned by a cancelled job) is taken over |
| `p/<repository>/<upload>/whole`, `p/<repository>/<upload>/block/<id>` | the upload's bytes, whole or one block, each its own blob, so blocks may reach any replica |

Scopes come only from the job token the route's validator verified (`JobScope`: the repository
id and its refs, each readable, writable or both); a route without a validator refuses every
token, never trusting one unverified. A save goes to the token's first writable ref. Joining
blocks (`Assemble`) checks each listed block exists, reads them in list order once to hash them
and once more to store the result under its digest (one blob per entry, every invariant kept; a
single block is the whole upload as it is), then drops the blocks. A finalize checks the
uploaded size, inserts the committed entry and drops the reservation and upload. A lookup tries,
for each readable ref in the token's order and each key in order, the exact key and then the
newest entry the key prefixes (GitHub's matching); an entry whose blob is gone is dropped and the
search goes on, since a download URL promises bytes. A download is served from the blob store
like any hit, with the range the protocol chose (Azure clients send `x-ms-range`).

**An upload in progress is never evicted.** It lives until it is finalized, or until it goes
unused for its time to live, **one hour**, which each of its requests renews: every stored block,
whole body and block list touches the reservation and the part it stored, at the same time. So
the hour bounds the gap between two requests of one upload (one block's transfer, or the last
one and the finalize), never the upload's whole length, which only the upload URL's own
`upload_url_ttl` bounds; under load a 64 MiB block takes seconds to minutes, far within it. Every
eviction policy leaves alone a reservation used within the hour and every part of an upload
whose newest part was (`max-size`, `idle-age` and `repository-size` skip the entries, `budget`
their blobs); their bytes still count toward each limit, which is met from the other entries.
Past the hour the upload has expired: its requests are refused even while its entries are
still there, so an upload a policy saw as expired never comes back, and the policies take its
entries like any others. Only a full disk's emergency round and an admin purge may remove an
upload in progress. Recency alone would not do: a reservation is an empty entry, and unrenewed
it would be its repository's least recently used entry while its upload runs, the first to go
when the repository passes its limit.

**A request to an upload that is not there is never a silent 404.** It is answered with the
reason (`WriteOutcome::Gone`), logged at WARN with the cache, repository, scope, version, key,
upload id, call (`block`, `blob`, `block list`, `finalize`) and reason, and counted in
`cachedaddy.actions.uploads_gone` by `reason`:

| Reason | When |
|---|---|
| `committed` | the record was already finalized |
| `replaced` | the upload expired unused and a later save of the same key and version took the record |
| `expired` | no upload holds the record: it expired unused, was removed (a purge, a full disk), or was never reserved |
| `incomplete` | a finalize of a live reservation that holds nothing: the upload's last step never succeeded |

The Actions protocol answers each as its clients understand a missing upload: Azure's
`BlobNotFound` (404) for an upload request and twirp `not_found` (404) for a finalize, the
message saying why. Neither client retries a 404: the toolkit's save logs `Failed to save:` with
the message as a warning and the job goes on without the cache, as with any failed save. An
upload request's body is read (and dropped) before the 404, up to the call's limit: answered
while the client still sends a 64 MiB block, the client would see its connection reset (`EPIPE`)
instead of the reason.

**What uploads in progress hold is capped**, since no eviction policy may touch them: without a
cap a burst of large saves can pin more than the cache's size and evict every committed entry to
make room, and then each other's reservations as the hour passes. A reservation
(`CreateCacheEntry`) is refused while the parts of live uploads already hold `uploads_share`
(default 50%) of the repository's `max_size_per_repository`, or of the cache's `max_size` (or,
with `in_global_budget`, of `[limits] max_size`). The refusal is twirp `ok: false` with the
reason as its `message`, never a 429: the toolkit warns `Cache reservation failed:` with it,
saves nothing and does not retry, and the job goes on, as with a key another job is saving. A
429 would be retried with backoff and hold the job. Each refusal is logged at WARN (cache,
repository, scope, version, key, which cap, bytes held, the cap) and counted in
`cachedaddy.actions.reservations_refused` by `reason` (`repository` or `cache`). The cap is on
what new uploads may start: uploads reserved before it was reached still finish, so the bytes
held can pass it by what they send afterwards (at most their remaining sizes, each up to
`max_entry_size`). An upload counts while it is live: a finished one's parts are gone, and a
cancelled job's count until its hour unused passes. Keep the share well under 100% so committed
entries keep the rest.

*Dependent* is a request whose upstream is named by another document of the same cache: a
Composer dist mirror request carries only a package, version, reference and type, and the
archive's origin is the `dist.url` in the package's metadata. Protocols do no I/O, so the core
does the lookup in two pure steps around it (`crates/cachedaddy-core/src/fetch/dependent.rs`):
1. `Protocol::dependency(request)` names the document, as a path below the cache's prefix. The
   core classifies a `GET` of that path (no query, no client fields, the request's `base_url`)
   and serves it to itself exactly as to a client: looked up, coalesced with clients' own
   requests for it, revalidated past its TTL, served stale when upstream fails, a 404
   remembered. So the dependency is the same entry clients read, and a request costs it nothing
   when it is fresh. Its plan must be immutable or mutable: anything else, a dependency that is
   itself dependent included, is a protocol bug, answered 500.
2. The document's whole body (decoded: the request names no coding), read within the memory cap
   as a rewrite's is, and its fields go to `Protocol::resolve(request, document)` on the
   blocking pool. The plan it returns is served as if `classify` had returned it; a dependent
   one is refused (500): one level, never a chain.

A dependency upstream does not have (404, 410) and a document that names no such object
(`Error::NotFound`) answer 404; a dependency upstream fails with nothing cached, or that cannot be
read (`Error::Invalid`), 502; one too large for the memory cap, 503. A protocol whose request can
be served without its document, only less well, names the plan for that
(`Protocol::unresolved`): whenever the dependency is not answered 200 (not found, refused,
failed, too large), that plan is served instead (a GitHub release asset unverified, as without
its release's JSON, see *Generic HTTP*). The dependent request itself
is never stored: its access line is the final plan's.

**Look up.** The hot index, then `MetadataStore::get_entry` (the entry then joins the index,
unless an eviction ran meanwhile). A fresh entry whose blob is gone from the blob store is
fetched again. A hit is touched in memory, and pinned while it streams, as a fetch pins its key
and a commit its digest, so eviction leaves them alone (see *Eviction*).

**Serving a hit.** Nothing is hashed or checked again: an object was verified once, before its
commit, and the store keeps it under that digest. A store whose objects are local files hands
the core the file itself (`BlobStore::open_local`; the filesystem store, which keeps a hot
object's file open), and the body is a span of that file (`Body::file`), held with the entry's
pin and read lease until it ends:
- *Plain HTTP/1* (the core's own HTTP/1 path, see *Listeners*): the head is written, then the span
  goes straight from the page cache to the socket with `sendfile`, in windows of 2 MiB. A window
  whose first and last pages the page cache does not hold (checked with a one-byte `preadv2`
  with `RWF_NOWAIT`) is read on the blocking pool and written instead, so a cold object never
  stalls a runtime thread on the disk, and the read brings its pages in for the windows after.
  No user-space copy, buffer or frame per chunk. A whole body under 16 KiB that the page cache
  holds is read after a copy of the head with one `preadv2` (`RWF_NOWAIT`) and goes out with it
  in one `write`: one system call fewer per small hit, and one segment. The buffer is the
  thread's own, kept from response to response at its length, so a small hit neither allocates
  nor zeroes one (zeroing 10 KiB before each read was a sixth of a small hit's count under
  Cachegrind, below).
- *TLS and HTTP/2*: read 64 KiB at a time on the request's own thread, with `preadv2` and
  `RWF_NOWAIT`, which copies what the page cache holds and never waits for the disk; only bytes
  not cached go to the blocking pool. A 64 KiB step is one of the two chunks a connection's
  memory allows for its body (*Memory cap*); 256 KiB steps served TLS at the same rate per
  CPU-second.
- Another store (S3) streams through `BlobStore::get`, as before.
The access line and the request's metric point are written once, when the body ends (step 10 of
*A request, end to end*); nothing is counted, logged or allocated per chunk.

Measured with [tests/load/serve.sh](../tests/load/serve.sh) on the test VMs (4 vCPUs, the host's
CPU model with AES-NI, VAES and carry-less multiply; a 1 GB object, warm), against nginx 1.28 with
`sendfile on` serving the same file with the same certificate on the same VM; MB per CPU-second
of the server process, 32 streams at once (one stream in brackets):

| | before (853043d) | now | nginx |
|---|---|---|---|
| plain HTTP | 1,350 (1,395) | 19,900-22,100 (21,400-25,000) | 19,500-26,900 (20,000-25,000) |
| TLS, AES-256-GCM | 1,009 (984) | 1,546-1,746 (1,540-1,960) | 1,520-1,752 (1,630-1,830) |
| TLS, ChaCha20-Poly1305 | 743 (763) | 900-1,060 (1,040-1,130) | 1,150-1,270 (1,180-1,240) |
| TLS by default, HTTP/2 | 802 | 1,190-1,320 | 1,474-1,720 |
| 10 KiB files, plain (requests) | 9,357 | 20,000-22,200 | 42,700-52,500 |
| 10 KiB files, TLS (requests) | 8,602 | 15,900-17,700 | 30,200-37,600 |

Before, a hit was read through `tokio::fs` 64 KiB at a time, each read a hand-off to a blocking
pool thread and back (a third of a busy server's time in futex wake-ups and the pool's lock),
copied twice in user space and written through hyper: 1.35 GB per CPU-second on plain HTTP. Plain
HTTP now matches nginx. TLS with AES-GCM matches it too: what is left is the cipher and the
kernel's copies (a TLS record must be encrypted in memory). With ChaCha20, *ring*'s AVX2 code is
about half as fast as OpenSSL's AVX-512 code on this CPU, and that is the whole gap: the cost per
byte outside the cipher is nginx's. On a CPU without carry-less multiply (QEMU's plain x86-64-v3
model hides it), AES-GCM falls back to portable code in *ring* (143 MB per CPU-second) and OpenSSL
(333); there ChaCha20-Poly1305 served 880 MB per CPU-second, against nginx's 772. These figures
were taken with *ring*; the provider is now aws-lc-rs (see *Post-quantum key exchange*), whose
AES-256-GCM sealed 490 MB per CPU-second on such a CPU against *ring*'s 174. AES-GCM itself
comes from whichever of the two is faster on the CPU (*Cipher suites*, under *Post-quantum key
exchange*). Small files are
the open gap: the request's own work (routing, the lookup, the access line's JSON, the metric
point) costs about as much again as the kernel's, the access line alone a fifth of it.

The latest comparison (at 3bbb353, [tests/load/ab.sh](../tests/load/ab.sh)): cachedaddy and nginx
each pinned to the same 4 CPUs of one host, five alternating rounds, medians; per CPU-second of
the server, plain HTTP. The README's chart shows the last column, rounded down:

| Warm hits, plain HTTP | cachedaddy | nginx | cachedaddy / nginx |
|---|---|---|---|
| 1000 MB file, 1 stream | 19,207 MB | 23,350 MB | 82.3% |
| 1000 MB file, 32 streams | 17,945 MB | 19,366 MB | 92.7% |
| a mix of sizes shaped like CI traffic (`mix-plain-N`), 32 clients | 12,552 MB | 14,666 MB | 85.6% |
| 10 KiB file, 1 client | 25,619 requests | 36,062 requests | 71.0% |
| 10 KiB file, 32 clients | 25,109 requests | 36,264 requests | 69.2% |

Large files and the mix meet the 80% target; small files do not yet. TLS was left out of this
comparison: on that CPU model nginx's OpenSSL takes a slow AES-GCM path, so a lead there says more
about the CPU than about either server.

[tests/load/pinned.sh](../tests/load/pinned.sh) measures small hits on one host, nginx and
cachedaddy each a unit pinned to the same 4 CPUs and the curl clients on others, rounds
alternating, with the instructions and cycles per request from `perf stat`. On a 32-CPU build VM
(Xeon Gold 6426Y), 32 clients × 1,000 kept-alive 10 KiB hits, access lines on, medians of five
rounds:

| | requests per CPU-second | cycles per request (user + kernel) | instructions per request (user + kernel) |
|---|---|---|---|
| nginx | 53,600-56,100 | 9,200-10,400 + 36,400-41,800 | 13,600 + 36,200 |
| cachedaddy at b2a9c1b | 23,500 (44%) | 80,000 + 48,000 | 97,800 + 39,900 |
| cachedaddy at c06c909 | 30,800 (57%) | 63,100 + 36,500 | 63,300 + 21,400 |
| cachedaddy at fc76827 | 31,400 (56%) | 61,700 + 36,800 | 57,000 + 21,300 |
| cachedaddy at 1814db8 | 33,400-35,000 | 42,700-53,700 + 32,800-39,500 | 51,700 + 22,400 |
| cachedaddy at 8805796 | 32,300-36,100 | 39,900-53,800 + 35,200-45,600 | 43,800 + 22,700 |
| cachedaddy at 895c485 | 32,200-38,800 | 40,900-54,500 + 33,800-40,300 | 43,800 + 21,900 |
| cachedaddy now | 32,200-41,700 | 40,400-54,800 + 29,900-39,300 | 40,500 + 21,900 |

What changed: the access line's JSON is written by a formatter of the core's own into a
thread-local buffer, byte for byte `tracing-subscriber`'s format, and reaches stdout through a
writer thread that gathers lines (see *The JSON lines*); a small body goes out with its head (above); a read's
lease is a slot in a table rather than a task (*Eviction*); a connection's timers note the time
when bytes move and are reset only when they fire early, and its wait for a drain or a cut is an
atomic load and a waker kept per connection, not a lock per poll; the per-request metric
attributes share interned strings rather than reference counts every core writes to. Since
c06c909, the hit path's own work is leaner: a request path is normalised into one string and
matched against patterns without a vector, the `Cache-Control`, `ETag` and base URL are written
without `format!`, and the lookup shares its entry and skips the reordering of a hot one (above,
*Hot index*); a tenth fewer instructions per request, within the rounds' spread in requests per
CPU-second. Since 1814db8 (per-thread metric counts, *Metrics on the hot path*, came before it),
a hit's response fields are made once per entry rather than per request (*Hot index*), the
plain HTTP/1 path writes its `date` field last from a string made once a second per thread
and keeps a handler's own `Content-Length` rather than inserting another, and a request head is
copied once, its target and field values views of that copy rather than an allocation each:
15% fewer instructions per request. On that build VM the cycles per request and nginx's own
requests per CPU-second (34,500 to 52,700 within an hour) varied too much from round to round
to show the change; by instructions per request (user + kernel), nginx's 51,000 are now 77% of
cachedaddy's 66,500, against 68% before. Since 895c485, the access line costs two fifths fewer
instructions (8,000 to 4,600 per warm 10 KiB hit under Cachegrind, `mise run bench:insn`): its
strings are escaped a word at a time rather than through `serde_json` a byte at a time, a
callsite's keys and target are written once per thread and copied after, the line goes straight
into the writer's buffer, and its method, path, trace id and client are recorded as text rather
than formatted (*The JSON lines*). 7% fewer user-space instructions per request on the build VM
(rounds at about 3 CPUs; cycles within the same spread), and by instructions per request nginx's
49,900 are 80% of cachedaddy's 62,500. The pins and read marks then lost their per-hit work: a
pin's count stays in its map at zero when its last pin goes (swept once such counts outnumber
the pinned ones and a floor), so a hot entry's pin looks its key up once and shares the map's
copy rather than copying and freeing it; and the read-mark watcher lingers rather than starting
anew for each hit; and the hot index's newest entry keeps its place in an index of any size.
4,900 fewer instructions per warm 10 KiB hit under Cachegrind (65,700 to 60,800); on the build
VM, 1.5% fewer user-space instructions per request and about 4% fewer cycles (medians of rounds
at about 3 CPUs). Striping the pins and read marks by thread then took the lock contention out:
their share of the server's cycles under `pinned.sh` fell from 5.6% and 5.0% to 1.5% and 1.1%,
for about 5% fewer cycles per request. The kernel's
share is now below nginx's (one `recvfrom`, one `preadv2` and one `sendto` per hit, where nginx
also opens and `sendfile`s); the gap is user space, about 60,000 cycles to nginx's 9,000: the hit
path's lookups, pins and read marks (about a fifth of it), the access line (about a tenth of the
user-space instructions: its fields gathered through `tracing`, then the JSON), the router,
the clone of the entry's response fields and the request's `HeaderMap`, allocation and the
runtime's scheduling. A small
request's latency while 32 large downloads ran on the same server was as nginx's (TLS p99 3.9 to
7.6 ms against 5.2 to 6.9; plain 7.9 to 8.3 against 7.5 to 8.0, both at the link's limit).

**Coalescing and cancellation.** One fetch per (cache, key) at a time, in a map of in-flight
fetches. The first request starts it on its own task; it asks the `Coordinator` for a lease first
(`[coordination]`, see *Coalescing*: 30 s leases, renewed every third of what is left, at least
every 250 ms apart, and the latest renewal released when the fetch ends, or, for a fetch stopped
at the end of a shutdown's grace, from a task of its own that the shutdown waits for up to 5 s).
A lease another replica holds is waited for, not answered with a 503: see *Coalescing*. Every later request joins until the entry is committed and the
fetch leaves the map, and reads the spool from byte 0; a request whose lookup missed while the
key's fetch was still in the map, and that finds it gone, looks up again, so it is served the
commit rather than fetching the key twice. No client leaving cancels the fetch, and
when the last one leaves it still runs to completion and commits, so a retry hits and a shutdown
drain finishes it. A failure reaches every waiter: before the response head as a status (502,
504 for a timeout), after it as an aborted body. Waiters are not retried for them: the failure is
the client's (R17), and the next request starts a fresh fetch.

**Spool, verification, commit.** Each fetch spools to a file in `[spool] path`, created and
unlinked at once (`tempfile::tempfile_in`), so it lives as long as someone has it open and a
crash leaves nothing. Chunks are written with `pwrite` and hashed as they land; readers `pread`
by offset, following a watermark on a watch channel, 64 KiB at a time. **A reader never sends
the last byte of what it serves (the body or a range) until the body is verified**, and without
an upstream length it never ends the body before then: a body that fails reaches every client
as an aborted stream (HTTP/1 closes without the last byte or the final chunk), never as a
complete one, and always after its head: hyper flushes what it has buffered only once a body is
pending, so a streamed body's error is held for one turn (`Body::stream`), and a small body that
failed before its first read is not a connection closed with no answer (which it was about one
time in four, by timing). Verified means: as long as upstream's `Content-Length`, and matching every expected
digest, in SHA-256, SHA-1 or SHA-512 (`Checksum`; the fetcher hashes the body with every
algorithm one of them uses while it streams, and the content address stays the SHA-256): the
plan's, the ones the client's request names (`Protocol::request_checksums`: npm's
`pacote-integrity`), the ones the protocol reads from the answer's fields
(`Protocol::answer_checksums`, a Maven repository's `x-checksum-sha1` and `-sha256`), and, for a
fetch that is not a revalidation and that neither the plan nor the request names one for, those
another document of the same cache names (see *Checksum documents*). A wrong digest a client
names fails the fetch it started for every client waiting on it, as a wrong upstream digest does;
only a digest the client verifies itself belongs there. A mismatch commits nothing, is logged, and counts in
`cachedaddy.verification_failures`. Then the blob is put from the spool, then `put_entry`, then
the index; clients do not wait for the commit, and a commit that fails is logged (they already
have verified bytes; the next request fetches again).

**Parts (R20).** A large object is fetched over several connections at once, each asking a
part with `Range` (`crates/cachedaddy-core/src/fetch/parts.rs`). When: the object's first answer
is a `200` for a plan its protocol allows (`Protocol::fetch_in_parts`: by default immutable
objects only; the generic cache also mutable ones that are not served coded, as a large file there
is often mutable by path; never a volatile index, which some upstream caches answer by range
wrongly), not coded, of a `GET`; its `Content-Length` is at least `fetch.parts_above` (default
`64MiB`) and longer than one `fetch.part_size` (default `16MiB`, at least `1MiB`); it says
`Accept-Ranges: bytes`; and it names a strong `ETag` (a weak one cannot be sent in `If-Range`) or
else a `Last-Modified`. `fetch.parts` (default 4, at most 16; `1` turns parts off) is how many
connections, each reserving a fetch's 512 KiB from the memory cap; extra connections the cap has
no room for at that moment are not used, and with none the object is fetched whole. How:
- *The first answer is part 0.* Its body is read up to the first part's end, then dropped (its
  connection closes). The chunk that completes the part may run past its end (the HTTP client
  hands over what one read brought, up to its read buffer of a few hundred KiB): that tail is
  cut off and not counted in `cachedaddy.upstream_bytes`, which counts the bytes the object took
  from upstream, its size once (a 621 MB fetch on the test VMs counted 336 KiB more before).
  What upstream sent past the part's end until the close (that tail, and whatever is in flight
  and in the socket's buffers) is spent either way: reading less would not save it, only a
  first request asking a range would, which would cost a second round trip for every object
  that turns out not to be large. Parts 1 onwards are asked from the URL that answered, after
  its redirects (the plan's upstream still decides what credentials go where), with
  `Range: bytes=a-b` and `If-Range` naming the first answer's validator, as many at once as the
  connections allow, the next part starting as one finishes.
- *Consistency.* A part must be a `206` whose `Content-Range` is exactly what was asked, of the
  first answer's length, and whose validator is the first answer's. A `200` means the upstream
  ignored the range or `If-Range` did not match: if its validator and length are the first
  answer's, it is the same object, and the fetch carries on with it whole from byte 0, rewriting
  the same bytes; otherwise, or for a `206` of another validator or range, a `412` or `416`, the
  object changed upstream mid-fetch and the fetch fails: its clients already have bytes of the
  old object, so their bodies are aborted (the last byte is held back until verification, as
  always), nothing is stored, and the next request fetches the new object (R17).
- *Retries.* A part that fails before its answer (unreachable, a timeout, a 5xx) or whose body
  breaks or ends short is asked again for what it lacks (`Range` from the first missing byte), up
  to three times in all; then the fetch fails. A resumed part is validated like any other, so a
  client cannot tell it from a first try.
- *Streaming.* Every part is written to the one spool at its offset; the watermark waiting
  clients follow is the contiguous prefix from byte 0, which grows as part 0 streams and jumps as
  the parts after it, already complete, join up. So clients are served in order, never past a
  hole. The design's *Spool* rules are unchanged: a range of the object is served as its bytes
  land, and the last byte of what is served waits for verification.
- *Verification.* The hashes (SHA-256 and whatever the expected digests use) cannot follow
  bytes that arrive out of order, so a task follows the prefix and hashes the spool in order
  behind it, reading it back on the blocking pool (from the page cache, normally); once every
  part has landed it finishes, and the assembled object is checked against its length and every
  expected digest exactly as a whole one is, before it is committed.
- *Coalescing.* Parts live inside the object's one fetch: requests for the object, whole or by
  range, join that fetch as they always did, and every part is asked once per fetch. A lease
  across replicas is still one per object (*Coalescing*), and streaming from another replica's
  fetch streams its spool's prefix, whatever filled it. Fetching only the parts a range request
  needs (a sparse fetch) is not done: every fetch fills the whole object.
- *Storage.* The commit puts the blob from the verified spool as before, so the S3 store's
  multipart upload is unchanged; uploading each part as it lands would need the digest, which is
  known only at the end, to name the object.

Measured on the test VMs (2026-11-30): a cold 3.3 GB Ubuntu ISO from releases.ubuntu.com, the
same window, every copy matching Ubuntu's SHA-256: whole 94.1 s (35.1 MB/s); in parts with the
defaults (16 MiB, 4 connections) 58.5 s (56.4 MB/s); 64 MiB parts 41.4 s (79.8 MB/s); 16 MiB parts
over 8 connections 43.1 s (76.7 MB/s). That upstream gave one connection about 33 MB/s, so most
of the gain is more connections; the rest of the gap is each part's own request, a round trip
before its first byte (about half a second there), which longer parts or more of them hide.
Three clients and a range request for the last mebibyte, all cold at once, made one fetch and got
identical bytes.

What others do: aria2 splits a download into pieces fetched over `-x` connections (default one
per server) and checks each segment's `Content-Range` length; it resumes a failed segment from
where it stopped. curl fetches one URL over one connection (`--parallel` runs several URLs, not
parts of one). apt-cacher-ng and Zot fetch whole and stream to clients from their file as it
grows; neither splits an upstream fetch. Envoy, nginx and Varnish ask upstream for exactly the
client's range, or the whole object, and slice by a fixed size only with a module
(`ngx_http_slice_module`, 1 MiB slices each cached on its own, with `If-Range`-like checks that the
ETag stays the same). Here the parts are a speed-up of one whole-object fetch, not separately
cached slices, so the object stays one entry under one digest.

**Checksum documents.** Some digests are in another document of the cache, not in the request:
a Maven repository's `.sha512` file beside an artefact, the packument holding an npm tarball's
`dist.integrity` (`crates/cachedaddy-core/src/fetch/checksums.rs`).
`Protocol::checksum_documents(request, plan)` names them in order, each a path below the cache's
prefix with the fields it is classified with (npm's `Accept` for the abbreviated packument), and
whether it is *fetched* or only *read when stored*. The core takes the first one at hand:
- *Fetched* (Maven): served to the core as to a client, as a dependency is (looked up,
  coalesced with clients' own requests for it, revalidated past its TTL, a 404 remembered for the
  negative TTL), so the file is the entry a client asking for it next gets, and a repository
  without it costs one 404 per artefact miss, remembered.
- *Read when stored* (npm): only an entry already stored, fresh or stale, is read, or the one a
  fetch already under way for a client is bringing in (joined, as another client would join
  it); upstream is never asked for it. For a document that is at hand when it matters and whose
  digests never change.
A document not at hand (not cached, not found upstream, failed, held in a coding, or larger than
the memory cap leaves room for: it is reserved as it is read, its size, since the protocol reads
it without a copy of its own) is skipped. The one found goes whole to
`Protocol::document_checksums(request, source, document)` on the blocking pool, and its digests
join the fetch's expected ones; none at hand, or one naming nothing, leaves the object unverified
by them. This runs only on a miss, once per fetch, beside the object's own request: while it
runs the body is hashed in every algorithm, and only its last byte waits for the digests (on the
test VMs, a cold Maven resolve of 865 files took 38.5 s with the `.sha512` fetched first and 22.8
s without; fetched beside, 21.8 s against 18.7 s, see *Maven*). A hit never reads them. Why not `Class::Dependent`, which also plans from another document: that runs for
every request, hits included (a warm tarball would parse its packument each time), always fetches
its document, and plans one object from one document; a digest is wanted only when the object
is fetched, and only if the document is to hand.

**Rewritten documents.** Spooled and verified, then read whole within the memory cap (three
times the document's size is reserved as it is read, decoded if it is a compressible document
upstream sent coded; room the cap has but others hold is waited for, and only a document the
whole cap cannot hold answers 503), rewritten and hashed on the blocking pool (see *Heavy
work*), stored under the result's digest and served from the blob store. The rewrite names the cache as the
client reached it, so the entry's key is the plan's key plus `#base=` and the request's
`base_url`: each alias (and each non-default port) has its own entry, while spellings of one
name (case, a trailing dot, the default port) share one, since the authority is normalised (see
*A request, end to end*). Before that, five spellings of one Host gave five upstream fetches
and five entries for one npm document (the Envoy run). An upstream `204 No Content` to a plan that
rewrites is a document with an empty body, served as the `200` the rewrite makes it: a module
registry's download step answers so, its location in a field (see *Terraform and OpenTofu*). To
any other plan a 204 is an unexpected answer (502).

**Heavy work.** Work proportional to a whole document happens once per fetch, never on a hit
(hits stream stored bytes: a rewritten document is stored plain with its codings, a filtered
listing as an entry of its own), and never on the runtime's workers, which serve every other
request: a rewrite, a minimum release age's filter, a checksum document's scan, a dependency's
resolution, decoding what upstream sent coded, the digest of a document made in memory and the
codings derived from it all run on the blocking pool. Work on a document of at least 1 MiB
first takes one of a few slots (half the CPUs, at least one), queued in order, so a burst of big
cold documents (a dozen 20-40 MB packuments of a popular release) cannot take every CPU nor hold
each one's memory at once; smaller documents take milliseconds and never queue behind a big
one. Memory for a big document is reserved whole or waited for whole, with nothing held while
waiting, so two readers each holding part of the cap never wait on each other. What the work
made is handed to the blob store in chunks of 256 KiB, a poll each: a store's file write can be
done by the time it is polled again, and a store that hashes as it writes would otherwise hash
on in one poll until the runtime's budget ran out (32 MiB, about 25 ms of a worker). A big
buffer is also freed on the blocking pool, since handing tens of megabytes back to the kernel
takes milliseconds. Why: a server that parses a 20-40 MB packument per request spends a
core-second or so on each, and under CI traffic stops answering anything for tens of seconds;
here, with 20 clients pulling eight such documents beside 300 small requests a second on four
CPUs, the small requests' p99 inside the server stayed within 3 ms, cold, warm and while the
big documents changed every 20 s (`tests/load/npm-bigdocs.sh`).

**Compression.** Metadata documents are most of what a cold install moves: on the test VMs a
cold npm install of about 350 packages took 430 MB from the registry, of which 52 MB were
tarballs, and typescript's abbreviated packument is 8.8 MB plain, 1.7 MB gzipped. So a protocol
marks the documents that may travel coded (`Protocol::compressible`, default none: npm's JSON
documents, PyPI's pages, the generic cache's mutable JSON and text by extension), and for those:

- *Upstream.* Asked with `Accept-Encoding: zstd, br, gzip`; what upstream sends is stored as it
  came (its digest is of those bytes, as for every entry), and served at once from the spool:
  as sent to a client that accepts that coding, decoded as it streams to one that does not.
  Every other object is asked with `identity`, and an upstream `Content-Encoding` on it is
  neither stored nor served: the bytes are the object (a static server labelling `.tar.gz` as
  gzip-coded made proxpi serve sdists that uv and Poetry unpacked into hash mismatches). A plan
  with an expected digest is never coded, since the digest pins the bytes.
- *Variants.* Once committed, a document of at least 1 KiB (below it the coded answer saves no
  round trip) has the other two codings derived, on the blocking pool, at most half the CPUs at
  once (a document of at least 1 MiB in a heavy slot instead, so small ones never queue behind
  it), each within 32 MiB of the memory cap (skipped when there is no room), streamed through
  a spool. Each is an entry of its own under `<key>#coding=<token>`, content-addressed by its
  own digest, naming the digest of the entry it came from (`cachedaddy-variant-of`, never
  served); one naming another digest is stale and ignored, and the next fetch replaces it. A
  variant no smaller than the plain document is not kept. A rewritten document is stored plain
  (its digest names what the rewrite made) and all three codings are derived before its waiters
  are served, so a cold client gets a coding too. So metadata stores, eviction and export need
  nothing new; an evicted variant is served by decoding until the next fetch derives it again.
- *Clients.* Each gets the best coding its `Accept-Encoding` accepts, by quality and on a tie
  zstd, then brotli, then gzip (`*` stands for those it does not name; `q=0` refuses), with
  `Content-Encoding`, `Content-Length` and `Vary: Accept-Encoding`; a client that accepts none,
  or sends no `Accept-Encoding` (apt), gets the document decoded as it streams, from the gzip
  variant when there is one (32 KiB of window, against zstd's 8 MiB and brotli's 16 MiB, each
  reserved from the memory cap while it decodes), without a length. A decoded body ends only when
  its source does, so a body that fails verification still reaches the client as an aborted
  stream. Each representation has its own `ETag`: a variant's is the entry's with `-<coding>`
  inside its quotes, a decoded one's the stored one made weak (as nginx's coding filters do), and
  `If-None-Match` is checked against the one served.
- *Ranges.* A compressible document is always served whole, with no `Accept-Ranges`: a range of
  one coding is not a range of another (RFC 9110 14.2 lets a server ignore `Range`), and the
  clients do not ask documents by range (apt resumes a partial index with `Range` and `If-Range`
  and takes a whole answer instead).
- *Levels*, from measurements of real documents on the test server (typescript's 8.8 MB
  abbreviated packument; boto3's 2.3 MB PyPI JSON page; requests' 83 KB HTML page): gzip 6 (1.71
  MB, 175 ms; level 9 saves 0.1 % for 57 % more time), zstd 3 (1.66 MB, 18 ms; 19 saves 3 % for
  1.3 s), brotli 4 (1.65 MB, 75 ms; 11 saves 4 % for 6.5 s, and on boto3 levels 5 to 9 came out
  larger than 4). Documents change with every publish, and each version is coded once.

What the clients send, from their source: npm (minipass-fetch) `gzip,deflate` and decodes `br`
only when it asked for it; pnpm 12 (reqwest with its gzip and zstd features) gzip and zstd, and uv
(gzip, deflate and zstd) those three; pip (requests over its vendored urllib3 2.8) `gzip, deflate`, plus `zstd` on Python
3.14; apt none (and it decodes nothing); containerd `zstd;q=1.0, gzip;q=0.8, deflate;q=0.5` for
layers, which are never coded here. pip asks files with `identity` and reads them undecoded; uv
and Poetry decode whatever `Content-Encoding` says, hence the rule above. Verdaccio compresses
every JSON answer on the fly per request (and had to stop re-gzipping tarballs, which mime-db
called compressible); nginx's `gzip_static` serves a stored `.gz` and its `gunzip` filter decodes
for clients without gzip, clearing `Content-Length` and `Accept-Ranges` and weakening the
`ETag`; squid keeps one object per `Vary` value; Zot never codes blobs or manifests. This
design stores each coding once, like `gzip_static`, decodes like `gunzip`, and keeps one entry
per key with its variants beside it rather than one object per `Accept-Encoding` value.

**Upstream client.** hyper-util's pooled client over hyper-rustls (`aws-lc-rs`, X25519MLKEM768
first, see *Post-quantum key exchange*; Mozilla's roots built
in through webpki-roots, so a minimal image needs no CA bundle), HTTP/1.1 and HTTP/2 by ALPN; a
pool per distinct connect timeout; idle connections closed after 15 s, sooner than upstreams close
theirs (nginx 75 s, load balancers often 60 s, some fronts less). The race left, a connection the
upstream closes (an idle timeout, a GOAWAY) just as the pool hands it out, fails a request that
was already written, which hyper-util does not resend: so a GET or HEAD that fails on a
connection made before it was sent, before any of a response arrived, is sent once more on a
new connection (R17). Each connection carries when it was made, in its `Connected` extras, to
tell the two apart. TCP connections are the core's own dialer's, not hyper-util's
`HttpConnector`: that tries well (the first address's family first, its addresses in turn with
an equal share of `connect_timeout`, the other family started 300 ms in, `set_happy_eyeballs_timeout`,
or as soon as the first gives up) but keeps one error, so a host whose IPv4 path was blocked and
that has no IPv6 route was reported as "Network unreachable", the IPv6 attempt's (e2e round 2,
N1). The dialer tries the same way and fails with every address and what became of it (`cannot
connect to <host>: <address> <error>; ...`), each attempt also logged at DEBUG. Before trying, it
asks the routing table about each address (a UDP socket's `connect`, which sends nothing) and
leaves out those with no route, noting them as `not tried, no route`: a host with no global IPv6
route never waits on an AAAA record, in the spirit of RFC 8305. A failure is logged and answered with its whole chain of causes, not only
hyper's first ("http2 error"). When it leaves a client with a 502 or 504 and nothing cached to
serve, it is a WARN with the cache, upstream host and error, at most once per cache and host a
minute (with the count left out). Per cache, `fetch`:
`connect_timeout` (10 s), `response_timeout` (30 s, to the response head), `read_timeout` (60 s
without a body byte). **Per upstream**, `fetch.upstreams` sets any of the three for the upstreams
whose URL a key prefixes, for a cache that lists several upstreams or mirrors (a far mirror given
longer, a near one shorter):

```toml
[cache.fetch.upstreams."https://far-mirror.example.org"]
connect_timeout = "20s"
response_timeout = "2m"      # read_timeout left out: the cache's
```

A key is an `http://` or `https://` URL, an origin or with a path, without a query; it prefixes
an upstream's URL at a boundary (the whole URL, or followed by `/`, `?`, or for an origin without
a port, `:` and one), case aside in the scheme and host, and the longest key that does wins. What
it leaves out is the cache's `fetch` table's, not a shorter key's. The upstream's timeouts hold
for its request's redirects and token requests too; a token request to another origin takes its
own URL's. Configuration loading refuses a key that is not such a URL, an entry setting none of
the three, and a zero. Keyed by URL in the core rather than by each protocol's upstream list, so
every protocol has it without a change, and an upstream list keeps its plain strings. The
plan's upstreams are tried in order on a connect error, a timeout or a
5xx; the last answer stands. Redirects (301, 302, 303, 307, 308) are followed up to
`max_redirects` (5; one more is 502), each hop to the upstream's own host, one of
`redirect_hosts` (exact names, or `*.example.com` for names below it) or one of the protocol's
for that upstream (`Protocol::redirect_hosts`: OCI names each well-known registry's storage
hosts), never from HTTPS to plain HTTP; a 303, and a 301 or 302 of a POST, continue as GET without a
body (RFC 9110's historical rule, which browsers, fetch, Go's and Python's clients follow), unless
the protocol's client keeps a POST through them (`Protocol::redirect_keeps_post`: git). The
result is keyed by the client's URL. A protocol may name fields of the upstream's own answer that
redirects to another host (`Protocol::redirect_fields`): taken from the last answer on the
upstream's origin before the redirect leaves it, they are added to the other host's answer where
it lacks them, then stored, served and read for checksums as if that host had sent them (the
Hugging Face Hub names a file's commit, SHA-256 and size on its redirect to its CDN, whose answer
names none of them). An answer from the upstream's own origin keeps its own fields alone. A redirect refused for its host is the client's 502 (its
body names the host), counted in `cachedaddy.upstream.redirects_refused`, and warned of at most
once a minute per cache and host (the host, the upstream host that redirected, how many were left
out, and that `fetch.redirect_hosts` would allow it): clients rarely show a 502's body (zypper
says only that the repository is "temporarily unaccessible"), so the server's log is where an
operator finds it.

**No redirect reaches a private address (SSRF).** An allowlist of names is not enough: a name on
it (or any name, through a wildcard) can resolve to the cache's own network, and an upstream
that is compromised, or simply trusted too far, could aim the cache at a metadata service or an
internal API, and a blob's digest check does not help, since the request has already gone. So
a hop to a host other than the plan's upstream's goes through a pool whose dialer checks every
address after resolution, on the very addresses it then connects to, so neither a name that
resolves privately nor one rebound between two lookups gets past it; an address literal in the
`Location` is checked the same way. It refuses, unless `fetch.redirect_private` lists a prefix
holding it: this network (`0.0.0.0/8`), loopback, RFC 1918 private, shared (`100.64.0.0/10`,
carrier NAT and some clouds' metadata), link-local (`169.254.0.0/16`, most clouds' metadata),
`192.0.0.0/24`, benchmarking (`198.18.0.0/15`), multicast, reserved and broadcast (`240.0.0.0/4`);
in IPv6 unspecified, loopback, unique local (`fc00::/7`, AWS's `fd00:ec2::254`), link-local,
site-local and multicast, and an IPv4 address mapped (`::ffff:0:0/96`) or translated
(`64:ff9b::/96`, or a prefix in `fetch.nat64_prefixes`) as that address; the local-use NAT64
prefix `64:ff9b:1::/48` is refused unless the prefix used inside it is listed. Of a name's addresses only the allowed are tried; when none is,
the fetch fails as refused (502, not failed over to the next upstream, not served stale), the
error naming each address and why. The plan's own upstreams are not checked, since the
configuration names them (an internal registry on `10.0.0.5` is fine), and neither are
redirects that stay on the upstream's own host. A token request (see *Bearer tokens*) is guarded
the same way: its URL is built from the challenge's `realm`, which the upstream chooses, so a
realm on a host other than the upstream's goes through the same dialer, with the same
`fetch.redirect_private` escape hatch for an internal registry whose token server sits on another
private host; refused, the fetch fails as refused, before anything is sent to the realm. A realm on the upstream's own host is not checked. hyper-util's connector has no hook between
resolution and connecting (a custom resolver sees names, not literals, and its `HttpInfo` comes
after the connection), which is one reason the core dials itself (see *Upstream client*).

**Hygiene (R22).** From a protocol's fields, whatever it copied, the core strips `authorization`,
`proxy-authorization`, `cookie`, `forwarded`, `via`, `x-forwarded-*`, `x-real-ip`,
`true-client-ip`, `x-client-ip`, `cf-connecting-ip`, hop-by-hop and framing fields, and the
fields it sets itself: `user-agent` (`cachedaddy/<version>`, then `fetch.user_agent_suffix`), `accept-encoding` (`identity`, so
the stored bytes are upstream's bytes; `zstd, br, gzip` for a compressible document, see *Compression*), `range` (a client's never sent: only the core's own, for a part, with `If-Range`; R20) and the conditionals. The
cache's `fetch.headers` (secrets, printed redacted) and the validators go only to the origin
(scheme, host, port) of the plan's upstream URL, never to a redirect's other origin; and
`fetch.headers` only to an upstream the protocol says they belong to
(`Protocol::upstream_credentials`, default every one: a GitHub release cache's token goes to the
API alone, see *Generic HTTP*).

**Bearer tokens.** A `401` with a `WWW-Authenticate` challenge from the upstream's own origin is
parsed (`Challenge`: scheme and parameters) and handed to `Protocol::token_request`; if the
protocol answers, the core sends that request (with the cache's credentials when the protocol
asks), reads at most 64 KiB of the answer, gets the token from `Protocol::token`, and retries the
request once with `Authorization: Bearer`. A token with an `expires_in` is reused for the same
challenge until a tenth of its life (at most a minute) before it lapses. A protocol that can name
a request's scope before sending it (`Protocol::token_scope`: for OCI, the repository, the action
and the account) has the token held for that scope too, per cache and upstream origin, and tried
first, so only the first request of a scope pays the 401 round trip; a held token the upstream
refuses is dropped and the challenge answered afresh, and a token whose retry is still refused
is not held. A protocol may give the token request credentials of its own
(`TokenRequest::authorization`, for a cache fronting several registries with an account each);
they go to the token URL only, never to a redirect.

**A final 401 or 403.** An upstream that still answers 401 or 403 once the token flow has run
(or with no challenge the protocol answers) is answered 502 by default, uncached: the cache, not
the client, lacks what the upstream wants. A protocol may answer it otherwise
(`Protocol::upstream_refused`, a 4xx status and a message): OCI answers 404 `NAME_UNKNOWN`,
since that is Docker Hub's answer for a repository that does not exist or is private. That
answer is remembered for the negative TTL like a 404, message and all, so a missing repository
does not go upstream on every pull. The upstream's `WWW-Authenticate` never reaches the client
(no upstream field does, on an answer the core makes), so no client starts a login against the
cache.

**Revalidation by HEAD.** For an upstream that counts `GET`s (Docker Hub's pull limit counts
manifest `GET`s, not `HEAD`s), a protocol may name a stored field a stale entry is revalidated by
(`Protocol::head_validator`, OCI's `docker-content-digest`): the plan's upstreams are asked with
`HEAD` and the entry's validators, and a 304, or a 200 whose field equals the stored one, renews
the entry without a `GET`. An unreachable upstream or a 5xx fails the revalidation as a `GET`
would (the stale copy is served); any other answer (a changed field, a 404) goes on to the usual
conditional `GET`.

**Recorded under its digest too.** A protocol may name a second key for an object it fetched
(`Protocol::digest_key`, given the body's digest): an OCI manifest fetched by tag is also the
manifest of its digest, so the commit records the same entry under both keys, and the request by
digest that follows (containerd resolves a tag with `HEAD`, then fetches by digest) is a hit.

**Negative and stale caching.** An upstream 404 or 410 (or a final 401 or 403 a protocol answers
with a 4xx) is remembered in the hot index for the
cache's `fetch.negative_ttl`, else `Protocol::negative_ttl()` (default 1 min; `0ms` turns it off),
and answered with the same status. Memory only: a restart forgets them. A 404 or 410 is answered
with upstream's own body and `Content-Type`, remembered with it, when the body (decoded, if it
came coded in a coding the cache decodes, within the memory cap) is at most 4 KiB and not blank:
that is the upstream's explanation in its ecosystem's own format, and the clients show it (Go
prints a `text/plain` answer's first lines, so proxy.golang.org's `unknown revision v9.9.9`
reaches the user; npm and cargo a JSON error's message; OCI clients `{"errors":[...]}`), so it
holds for every protocol rather than by a flag, and the protocol's error wording
(`error_document`) leaves it alone. The protocol's stored fields (`Protocol::stored_fields`) the
404 or 410 carried are kept and served with it too, also when its body is empty: the Hugging Face
Hub names the reason in `X-Error-Code` (`EntryNotFound`, `RevisionNotFound`), which its clients
read to tell a missing file from a missing revision. Larger bodies (an HTML error page) and empty
ones without such fields get the core's words. It costs a read of at most 4 KiB on the answer already in hand, and that much
memory per remembered key, counted in the cap. A mutable entry whose
revalidation fails (every upstream unreachable, timed out or 5xx) is served stale, with `Warning:
110 cachedaddy "Response is Stale", 111 cachedaddy "Revalidation Failed"`, while `now <=
fetched_at + ttl + fetch.stale_if_error` (default `1d`; `0ms` never serves stale). A 404 on
revalidation is not a failure: it is answered and remembered. Immutable entries are never stale.

**An older answer.** A protocol may keep upstream fields with each entry (`Protocol::kept_headers`,
stored and served beside the core's own) and compare them when a revalidation is answered 200
(`Protocol::older`): an answer older than the entry it would replace, from an upstream node that
lags behind the one asked before, is dropped unread, and the entry is served as a stale copy
(the `Warning` above, counted as stale) whatever `stale_if_error` says, since it is the newer of
the two, and is not renewed, so the next request asks again. A lagging CDN so cannot roll the
cache back. PyPI compares pypi.org's `X-PyPI-Last-Serial` (see *PyPI*).

**Upstreams that ask the cache to slow down** (`crates/cachedaddy-core/src/fetch/hold.rs`,
`upstream/ratelimit.rs`). An upstream that answers 429 Too Many Requests, or 503 Service Unavailable with a
`Retry-After` (RFC 9110 15.5.20, 15.6.4, 10.2.3: delay-seconds or an HTTP-date), puts its origin
(scheme, host and port) on hold: for the `Retry-After`, or for a 429 without one the reset its
rate-limit fields give (below), else `fetch.rate_limit_hold` (default `1m`), at most
`fetch.max_hold` (default `1h`; `0ms` turns holds off, and a 429 is then an ordinary 502). A 503
without `Retry-After` is an ordinary failure. A 403 Forbidden is a rate limit, and holds the same
way, when it carries a `Retry-After` or fields that say no request is left (GitHub's API answers
an anonymous client over its limit with 403 and `x-ratelimit-remaining: 0`); it is then never
remembered as a 404 or refusal, as the protocol's `upstream_refused` would have it. Any other 403
is the protocol's to answer. While an origin is held nothing
is sent to it, from any cache: the plan's next upstream is tried, a stale copy is served (within
`stale_if_error`, marked as above), and otherwise the client gets 503 with a `Retry-After` of the
whole seconds left, at most 60 (worded by the protocol's `error_document`): the hold itself runs
its whole length, but a client that honours `Retry-After` (pip sleeps it before each retry) is
not kept waiting longer than a minute, and is answered at once if the hold still lasts; a pass-through request too, and a
dependent request whose document is held. The answer that started the hold is dropped unread.
A hold is logged once, at WARN, with the origin, status and `Retry-After`; counted in
`cachedaddy.upstream.holds` (`cache`, `origin`, `status`, and `cause`: `status` for a 429, 503 or
403 that held, `headers` for an answer held for its fields alone); every 503 it causes in
`cachedaddy.held`.
A request forwarded with the client's own credential (the Actions cache's artifact calls) is the
exception: its 429 or 503 speaks for that client's credential alone, so it is passed back as it
is, `Retry-After` included, and starts no hold; nor do holds others started stop it. Instead an
origin such a request could not reach (no connection, no answer within the timeouts) fails the
forwarded requests after it at once for the cache's `connect_timeout`: 503 with a `Retry-After`
of the seconds left, rather than each waiting out the same timeouts. In this process only.

*Across replicas* holds go through the metadata store, not the coordinator: a hold is the state
document `hold/<origin>` (its end, in nanoseconds since the epoch), written when it starts, and a
replica reads an origin's document before sending to the origin, at most every 5 s, and holds
what it finds. So a 429 seen by one replica stops the others within 5 s, a single node keeps
honouring a `Retry-After` across a restart, and neither needs a trait or table of its own: the
metadata store is what every replica shares (the coordinator is in-process unless configured),
and state documents are already shared, dumped and restored. The cost is one small read per
origin every 5 s on a replica that is fetching from it, none on hits. The end is the writing
replica's clock; skew between replicas moves it by the skew, small beside any `Retry-After`. A
store that cannot be read or written leaves the hold in the process alone. A hold is per origin,
not per credential: two caches reaching one registry with different accounts share it.

*Rate-limit fields* (`fetch/upstream/ratelimit.rs`). Every answer from a plan's upstream's own origin
(not a redirect's CDN) is read for what it says of the origin's limit: three families, all
optional.
- `X-RateLimit-Remaining`, `-Reset`, `-Limit`: GitHub's REST API and Hex, the reset a time in
  seconds since the epoch
  ([GitHub](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)).
- `RateLimit-Remaining`, `-Reset`, `-Limit`: GitLab
  ([rate limits](https://docs.gitlab.com/user/gitlab_com/rate_limits/)) and early drafts of the
  IETF fields, the reset a delay; and Docker Hub's `ratelimit-remaining: 76;w=21600`, which names
  its window and no reset ([usage](https://docs.docker.com/docker-hub/usage/pulls/)).
- The IETF draft's structured `RateLimit` and `RateLimit-Policy`
  ([draft-ietf-httpapi-ratelimit-headers](https://datatracker.ietf.org/doc/draft-ietf-httpapi-ratelimit-headers/)):
  `"resolvers";r=0;t=120` (`r` left, `t` seconds to the reset) and
  `"fixed window";"resolvers";q=3000;w=300`, as the Hugging Face Hub sends them
  ([rate limits](https://huggingface.co/docs/hub/rate-limits)), or the older
  `remaining=0, reset=120`.

A reset of at least 10^9 is a time since the epoch, a smaller one a delay (no window lasts 31
years); where several limits are given, the one with the fewest requests left speaks. The parser
is pure and bounded (values over 1 KiB and list members past 16 are ignored, numbers saturate),
runs under Miri and has a fuzz target. The requests left go to the gauge
`cachedaddy.upstream.rate_limit.remaining` (`cache`, `origin`, `source="headers"`). An answer
that says none are left is served as usual, and holds its origin pre-emptively, so the next
request is not the one the upstream refuses: until the reset, at most `max_hold`, shared with
replicas as any hold, logged once at WARN ("the upstream says its rate limit is spent"),
counted with `cause="headers"`. Docker Hub gives no reset: its window is rolling (a pull counts
for six hours, so the first slot comes back when the oldest pull ages out, which the cache cannot
know), so a spent Docker Hub limit holds for `rate_limit_hold` (`1m`), and the first manifest
request after it asks again (a 429, which holds again, or room). Holding the window (six hours,
capped at `max_hold`) would keep the origin closed long after slots came back. Requests forwarded
with a client's own credential (the Actions cache) are not read: their limit is that client's.

*Request budgets* (`fetch/upstream/budget.rs`). Some upstreams publish a per-IP limit they enforce before
saying anything in fields, or say nothing at all, and a cache is one IP for all of its clients. A
budget paces the requests the cache sends to them: `requests` in any `window` (a sliding window,
counted in 32 slots of the window: never more than `requests` in any span of the window, a slot
coming back at most a 32nd of the window late), and at most `concurrent` at once (a request holds
its slot until its body is read or dropped). Only requests sent upstream spend it (304s
included), never hits: the hit path takes no lock and counts nothing more. A request that would
wait for room waits at most `fetch.budget_wait` (default `2s`: a once-a-second budget's slot comes
back within it), then is answered as if the origin were held: the next upstream, a stale copy,
or 503 with a `Retry-After` of the wait left (at most 60). Nothing queues unboundedly. Counted in
`cachedaddy.upstream.budget_spent` (`cache`, `origin`), logged at WARN at most once a minute per cache and
origin, and the requests left go to the same gauge with `source="budget"` (the fleet's, on a
shared store). A budget is not a hold: it is not a state document.

A budget comes from the protocol, where the upstream publishes an anonymous per-IP number that
binds a cache (`Protocol::upstream_budget`), or from configuration:
`fetch.upstreams.<prefix>.budget = { requests = 100, window = "6h", concurrent = 4 }`, which
replaces the protocol's for the upstream URLs under the prefix (an empty table turns it off). The
protocol's applies only while the cache sends no credentials of its own to the upstream (no
`fetch.headers`, or `Protocol::upstream_credentials` says they do not go there; OCI: no
registry credentials): an authenticated cache has the account's limit, which the fields above
report, and a deployment that wants to pace that too configures it.

| Protocol | Upstream | Budget, anonymous | Source |
|---|---|---|---|
| OCI | Docker Hub (`registry-1.docker.io`), manifest `GET`s (a pull; a `HEAD` is free) | 100 per 6 h | [Docker Hub usage and limits](https://docs.docker.com/docker-hub/usage/), [pulls](https://docs.docker.com/docker-hub/usage/pulls/) |
| OCI | `public.ecr.aws`, manifest `GET`s | 1 per 1 s | [Amazon ECR Public quotas](https://docs.aws.amazon.com/AmazonECR/latest/public/public-service-quotas.html) |
| Generic HTTP | `api.github.com` | 60 per hour | [GitHub REST API rate limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api) |
| Hugging Face | `huggingface.co`, `/resolve/` (file downloads) | 3000 per 5 min | [Hub rate limits](https://huggingface.co/docs/hub/rate-limits) |
| Hugging Face | `huggingface.co`, `/api/` | 500 per 5 min | [Hub rate limits](https://huggingface.co/docs/hub/rate-limits) |
| Composer | `repo.packagist.org` and `packagist.org`, together | 10 at once | [Packagist API](https://packagist.org/apidoc) |
| Swift | `tuist.dev` | 1000 per minute | [Tuist registry](https://tuist.dev/en/docs/guides/features/registry) |

No default where no official number binds: quay.io publishes "a few requests per second" without
a figure ([429](https://docs.quay.io/issues/429.html)); RubyGems' 10 per second is the API and
site's, not the CDN-served paths the cache fetches
([rate limits](https://guides.rubygems.org/rubygems-org-rate-limits/)); GitLab's are reported in
its fields; crates.io's once a second is its API's, and the cache reads the sparse index and
static.crates.io ([RFC 3463](https://rust-lang.github.io/rfcs/3463-crates-io-policy-update.html)). Most other
registries publish none.

*Budgets across replicas* (`fetch/upstream/budget/shared.rs`). Replicas sharing a metadata store
count a budget's `requests` per `window` together, so N replicas behind one egress address send
the upstream's figure between them, not N times it; each budget is configured as the upstream
publishes it. The store keeps the count (`MetadataStore::take_budget`; PostgreSQL: the
`budget_slots` table and the `budget_take` function, one statement under an advisory lock of the
budget's own, slots by the database server's clock, so the replicas' clocks need not agree), in
the same 32 slots a replica counts in. A replica does not ask it per request: it takes a lease of
up to 16 requests at once (at most a 64th of the limit; twice what it sent of its last lease once
that ran out, one to start, so a quiet replica takes one), counted in the store's current slot,
and sends them before that slot ends. One store round trip per lease, not per request; the
budget's lease in a replica is asked for by one request at a time, and the others wait for it.

The bound: the fleet never sends more than the limit in any span of the window, as one process
would not, since each leased request is counted in the slot it is sent in. What batching costs is
the other way: requests a replica leased and did not send before the slot ended were counted and
not sent, at most 15 per replica per slot, so a fleet at the edge of its budget may send up to
R × 15 fewer in a slot than the limit (R replicas), and less when a quiet replica takes small
leases. Each replica also counts its own requests in its own window as before, which is all a
single node does: redb (`exclusive`) does not share budgets (`take_budget` answers `None`, the
default for a store), and they cost no store call.

A store that fails, or does not answer within 1 s, is not asked again for 5 s, and meanwhile each
replica counts in its own process alone (fail open, warned at most once a minute): a fleet may
then send up to R times a budget. Holding instead would stop every miss of a budgeted upstream
because of the store, while the upstream may have room; and a store that does not answer stops
little else (entries are not recorded either), so the fleet is short-lived there. What the
upstream itself says stays shared as long as the store answers: its fields and 429s start holds,
which go through the metadata store as above, and a replica's own hold stops it at once
regardless. `concurrent` is counted in each replica alone (a request holds its slot for as long
as its body takes; a shared count would need a release per request and a lease that expires with
a lost replica): with R replicas, up to R × `concurrent` at once, so set it to the upstream's
figure divided by R where that matters (Packagist's 10 at once is the one default).

*An identifying `User-Agent`.* Packagist asks for one with contact details
([API](https://packagist.org/apidoc)). `fetch.user_agent_suffix` (default
empty, at most 256 characters) is appended to `cachedaddy/<version>` after a space, for example
`(+https://example.org/cache; mailto=ops@example.org)`.

What clients do with the 503 (from their source): npm (make-fetch-happen) retries 408, 420, 429
and every 5xx, twice by default, waiting 10 s then 60 s (`fetch-retries`, `fetch-retry-mintimeout`,
`fetch-retry-maxtimeout`), and ignores `Retry-After`; pip retries 500, 502, 503, 520 and 527 up to
5 times through urllib3, which sleeps for the `Retry-After` of a 413, 429 or 503; cargo retries 429
and 5xx 3 times (`net.retry`) and waits the `Retry-After` of a 429 or 503, at most 10 s; the go
command does not retry, and after a 503 does not move on to the next `GOPROXY` entry unless the
entries are separated by `|` (a `,` moves on only after 404 or 410), so a held miss fails the
build; dockerd retries a failed layer download 5 times, 5 s more each time, and ignores
`Retry-After`. On the test VMs (2026-11-30, `tests/e2e/policy.sh`, a proxy answering 429 with
`Retry-After: 30` in front of the caches), every warm install succeeded from stale copies, and
each origin was asked again only once its 30 s had passed (ten 429s, ten holds); a miss during
the hold failed in npm 9.2 after 70 s (three requests), pip 25.1 after 95 s (four requests 30 s
apart: its pooled connection had been closed meanwhile, since an idle HTTP/1 connection lives
`header_timeout`, 30 s, so urllib3 spent retries on the reconnects), cargo 1.100 after 30 s (four
requests, 10 s apart), go 1.27 at once (one request) and podman 5.7 after 3 s (four requests, 1 s
apart); each installed once the hold was over.

**Slow revalidations.** With `fetch.revalidate_timeout` set, a request whose stale entry is
being revalidated (it led the revalidation or joined it) waits at most that long for the
revalidation's response head; then it is served the stale copy, with `Warning: 110 cachedaddy
"Response is Stale"`, counted in `cachedaddy.stale` and `cachedaddy.revalidate_timeouts`, while the
revalidation goes on in the background and renews or replaces the entry for later requests. Only
within `stale_if_error`: a copy too old to serve on a failure is not served for slowness either.
Unset (the default), requests wait for their revalidation; `5s` is a good value where an upstream
is sometimes slow, well above a healthy revalidation and below the clients' own timeouts.

**Responses.** Stored with an entry and replayed: `cache-control` (reworded, below), `content-type`, `content-encoding`,
`content-language`, `content-disposition`, `docker-content-digest`,
`docker-distribution-api-version`, and the fields the protocol names (`Protocol::stored_fields`:
a Maven repository's `x-checksum-*`); a rewritten document is handed them and keeps those its rewrite returns (the `github-api` preset's `Link`, pointed at the cache). Served: `Content-Length`, `ETag` (upstream's for bytes stored
unchanged; `"sha256-<hex>"` when upstream gave none or the document was rewritten),
`Last-Modified`, `Accept-Ranges: bytes` (also on a cold answer streamed without upstream's
length, since a range of it is served too, once the body is whole). A client's `If-None-Match` matching the ETag gets 304. Without `If-None-Match` (which takes precedence, RFC 9110 13.2.2), a GET or HEAD whose `If-Modified-Since` is at or after the entry's `Last-Modified` gets 304 too (13.1.3): apt sends only that, so a warm `apt-get update` downloads no unchanged `InRelease`. A rewritten document keeps the `Last-Modified` of the upstream document it came from. A date that is not an HTTP-date (IMF-fixdate, or the obsolete RFC 850 and asctime forms), or is later than now, is ignored, as is an entry with no `Last-Modified`.
One `bytes=` range gets 206 with `Content-Range`, or 416 with `bytes */<size>` (a compressible
document excepted: always whole, see *Compression*); several ranges,
another unit, bad syntax or an `If-Range` that does not match get the whole object (RFC 9110
allows it). **A range of an object still arriving:** with upstream's length known, it is served
from the spool as the bytes land (its last byte after verification); without one, it waits for
the whole body. HEAD answers the same head without a body; a HEAD that misses starts (or joins)
the full fetch and answers at its head, so it fills the cache.

**Cache-Control.** A cached object is served with a `Cache-Control` that is the cache's own view
of its freshness (R18), worded by `Protocol::cache_control` from the class, the time left and
the upstream's stored `Cache-Control`. The default keeps the upstream's `public`, `private` and
`no-transform` (who may keep it, whether it may be transformed) and drops its freshness
directives (`max-age`, `s-maxage`, `no-cache`, `must-revalidate`, `stale-while-revalidate`...),
then adds `max-age=<seconds left of the TTL>` for a mutable object (`0` once it is past its TTL or
served stale) or `max-age=31536000, immutable` for an immutable one. A client's own HTTP cache so
never keeps an object longer than this cache would, and needs no heuristic from `Last-Modified`.
`public` is never added, so a shared cache in front still stores nothing asked with
`Authorization` (RFC 9111 3.5). A pass-through answer keeps the upstream's `Cache-Control` as
sent; a synthesised or negative answer has none. What the clients do with it: npm's
make-fetch-happen serves a packument from its own cache while `max-age` lasts (the registry sends
`public, max-age=300`; the cache's `metadata_ttl` is 30 minutes, so npm may keep one up to what
is left of that, never longer than the cache itself would) and keeps immutable tarballs by
integrity anyway; uv honours `max-age` and `immutable` (RFC 8246) in its HTTP cache; pip sends
`Cache-Control: max-age=0` for index pages, so it revalidates every time, with the ETag; apt,
Maven and the OCI clients keep no HTTP cache of these responses.

**Memory cap.** Set aside first: the metadata store's own cache (`MetadataStore::memory`, redb's
`cache_size`), per listener, `max_connections` times (`max_header_size` + 128 KiB) for
connection buffers, and the stats accumulator's bound (`caches × (1 + max_groups + clients) ×
2 KiB`, see *Stats history*); the server refuses to start if that is not below `[limits]
memory`. A fetch
reserves 512 KiB while its body arrives (waiting while none is free, so the cap is
backpressure, never an allocation past it); a rewrite reserves three times its document; pending
touches count too. The hot index (entries and remembered 404s, about 200 bytes plus key and
fields each) gets the rest, least recently used out first, and is evicted whenever a
reservation or a touch needs the room.

**Touches.** Kept in memory, the latest per entry; written with `MetadataStore::touch` every
`[touches] interval` (default `60s`), early when they pass an eighth of the budget, and once more
at shutdown after the drain.

A fetch in flight on another replica is streamed from it (*Streaming between replicas*), and W3C
trace context goes upstream (`fetch.trace_context`, #52).

## Blob store

Content-addressed: every object is stored once under its SHA-256, whichever caches reference it
(R30). Keys are `sha256/<2 hex>/<2 hex>/<64 hex>`.

| Operation | Contract |
|---|---|
| `put(hash, size, stream)` | Writes the object under its hash. Idempotent: same hash, same bytes, so concurrent puts are safe without conditional writes. |
| `get(hash, range)` | Streams the object or a byte range; a range starting at the end is empty, one starting past it or ending before its start is invalid. |
| `head(hash)` | Size, or absent. |
| `open_local(hash)` | The object as a local file opened for reading, with its size, for a store that keeps its objects as files on this machine; absent (the default) otherwise. The file is the whole object and never changes while open. |
| `delete(hash)` | Removes it; absent is success. |
| `list(prefix)` | Digests starting with a prefix of lowercase hex; for startup reconciliation only. |
| `probe()` | A cheap request that changes nothing and needs the store reachable and its credentials accepted, for `/readyz` (default: answers at once). |
| `memory()` | The bytes the store keeps for itself (upload buffers), set aside from the memory cap (default none). |
| `space()` | Its room: the size of what holds it and what it can still write, for the sweep short of room (*Eviction*). Default: unknown (S3; `[eviction] capacity` stands in). |

A store checks every body against its size, and an object appears whole or not at all: never
during a put, nor after one fails or is cancelled. It does not hash the body: the core verified
the digest once, as the bytes arrived, and calls `put` only with verified bytes (*Verify once*,
below). A backend that checks the digest for free may refuse a mismatch (S3 checks a single put
against the payload hash it is signed with, below).

**Verify once.** A cold fill hashes each byte once, in the core while it downloads. The stores
used to hash again (the filesystem's put, the S3 store's put) and S3's request signing a third
time (`object_store` signs a body by its SHA-256): SHA-256 was over a third of a cold fill's CPU on
S3. Now the filesystem store only counts; the S3 store signs a single `PutObject` with the digest
itself and sends multipart parts over TLS unsigned (*S3*, *Puts*). Measured with
[tests/load/s3-fill.sh](../tests/load/s3-fill.sh) (one host, RustFS 1.0.6, four 1 GiB cold fills
in parts of 16 MiB, three runs each): the process's CPU per GB fell from 4.9 to 5.5 s to 3.6 to
3.8 s over TLS, where SHA-256 went from 39% of the samples (26% `sha2`, the core's pass and the
store's; 13% AWS-LC, the signing) to 18% (the core's pass alone), and from 4.7 to 4.9 s to 4.0 s
over plain HTTP, where the parts are still signed by their hash.

The hash is known only at the end of a download, so every fetch spools to local disk first (the
spool is also what waiting clients read). Then:

- **Filesystem** (first, `cachedaddy-blob-fs`): objects at `<path>/sha256/ab/cd/<hex>`. A put
  streams into a file in the store's own temporary directory, `<path>/tmp/<id>/`; checks its
  size; fsyncs the file; renames it into place, atomic on one filesystem; and fsyncs the
  directories whose entries changed. A failed, short or long or cancelled put removes its
  temporary file. Each open store holds an exclusive lock on
  `<path>/tmp/<id>.lock`; opening a store removes every temporary directory whose lock no process
  holds, so a crash leaves nothing for long, while a running process's puts (the old process
  during a binary upgrade) are left alone. `get` seeks to the range's start and streams 64 KiB
  chunks; `open_local` opens and measures a file in one trip to the blocking pool and keeps the
  last 1024 opened for 30 s, so a hot object's hit costs no `open` or `fstat` (a sixth of a busy
  server's time on small files before); `delete` forgets an object's file at once, so its space
  is freed as soon as the readers that have it are done.
  Its probe checks that the objects directory is there; its room is the filesystem's
  (`statvfs`: its size, and what an unprivileged process can still write), so the spool and the
  metadata store on the same disk count too.
- **S3-compatible** (`cachedaddy-blob-s3`, `type = "s3"`): below.

### S3

A thin adapter from the trait to the `object_store` crate's S3 client (`AmazonS3`), which does
the S3 work: the AWS credential chain, SigV4 signing of multipart uploads, path-style or virtual-hosted requests, retries with backoff (its
defaults: up to 10 retries within 3 minutes, of 5xx, 429 and 408 answers and of connection
errors; each part of a multipart upload is retried on its own), multipart uploads and their
abort, ranged reads and listing pagination. The crate adds only what the trait's contract
needs:

- **Keys.** `<prefix>sha256/<2 hex>/<2 hex>/<64 hex>` in one bucket, so a bucket can be shared
  under a prefix.
- **Signing.** `object_store` signs each request from scratch: it derives the SigV4 signing key
  (four HMACs of the date, region, service and `aws4_request` under the secret) and builds the
  canonical request in several strings, an eighth of a small hit's CPU. Every request but a
  multipart upload's goes out unsigned (`skip_signature`) through the store's own signer, an
  `HttpService` in front of `object_store`'s client: it keeps the derived key until the UTC day
  or the credential changes (the credential still comes from `object_store`'s provider, so
  refreshed and session credentials work) and builds the canonical request in one buffer, so a
  request costs one SHA-256 of the canonical request and one HMAC. It signs only requests to the
  bucket's host, as `object_store` would (every header but `authorization`, `content-length` and
  `user-agent`, the path as sent, the query canonicalized), and checks itself against the SigV4
  documentation's examples. A body is signed by the hash the request carries (a blob's digest),
  the empty body's, a small in-memory body's hash, or `UNSIGNED-PAYLOAD` over TLS; it refuses a
  streamed body over plain HTTP. Multipart uploads stay with `object_store`'s signer, a request
  per part.
- **Connections.** The signer sends the requests to the bucket's host on the store's own pool
  of HTTP/1.1 connections (hyper's client connection, rustls on `aws-lc-rs` with the system's
  roots plus `ca_file`, each handshake counted), not through `object_store`'s reqwest client.
  reqwest runs every connection as a task of its own, so each read of a body woke two tasks,
  often on two threads, and handed the chunk across a channel. Here the request's own task polls
  its connection: while it waits for the head, then before each poll of the body, so a chunk is
  read and handed over in one poll, and no task runs beside a request. A body read to its end
  returns its connection; one dropped part way closes it, since the rest is still on it. It
  keeps the client's settings: `connect_timeout` for the TCP and TLS handshakes, `read_timeout`
  until the head and between reads of the body, idle connections closed after 15 s, new
  connections spread over the host's addresses in turn. A connection the service closed while
  idle is noticed before it is used (a poll that does not wait); a request on one closed as the
  request arrives is sent once more on a new connection (before any answer, as reqwest's pool
  does). With a proxy in the environment (`HTTPS_PROXY` and the like), and for any other host
  (credential endpoints), reqwest still carries the request. Against an RGW (`s3.sh` small hits
  at 32 clients, four each), the CPU per small hit fell from 0.20 to 0.17 ms and futex calls
  from 6 to 10% of the profile to 5 to 7%; the hits per second stay the RGW's (12k to 16k), and
  large hits and fills are unchanged.
- **Hedged reads** (`hedge_after`, off by default). A slow first byte from S3 is usually one
  slow server behind the endpoint (a cold disk, a busy gateway), not a slow store. With
  `hedge_after` set, a `GetObject` whose answer has not begun within that long is sent once
  more, on another connection, and whichever answer begins first is read; the other request is
  dropped and its connection closed. A failure of one waits for the other (both failing give the
  first's error). Only the wait for the head is hedged, never a body, and only `GET`s to the
  bucket's host: `HeadObject`, puts and multipart requests are never sent twice. Each hedge is a
  second request, so the threshold belongs above the store's usual time to first byte (its p95
  or p99); unset, a read costs one branch more, and set, one timer per `GetObject`, nothing per
  chunk. Against a healthy RGW (`s3.sh` hits, two runs each, off against `10ms` and `2ms`) it
  changed nothing measurable: 0.16 to 0.21 ms of CPU per small hit and a small hit's p99 of 1.5
  to 4.7 ms either way. That RGW has no slow server to hedge around; the tests show the case it
  is for, an answer 2 s late replaced by another after `hedge_after`.
- **Puts.** The core calls `put` once the body is in the spool and verified, with a stream that
  reads it back. An object already there with the same size makes a put a no-op (another size
  is refused). A body up to `part_size` is read into memory, checked against its size, and sent
  in one `PutObject` with `If-None-Match: *`, so it asks nothing first: S3 creates the object
  only if the key is free and answers 412 otherwise (AWS since 2024; RGW 20 and RustFS answer
  so too, checked), and only then does the store ask the size of what is there with `HeadObject`. S3
  answers 409 to a conditional write racing another to the same key, which is retried. A
  service that does not take the condition (501, or `NotImplemented`) gets the put again after
  a `HeadObject`, and from then on every put asks first (one warning in the log); one that
  ignores it overwrites the object with the same bytes, which is harmless. Against an RGW
  ([tests/load/s3.sh](../tests/load/README.md) `fills`, 2000 cold fills of 10 KiB from 32
  clients, four runs each), the dropped `HeadObject` took the CPU per fill from 0.84 to 0.68 ms
  and the fills per second from 2.1k to 2.3k. The `PutObject` is
  signed with the blob's digest as its payload hash (`x-amz-content-sha256`), built
  by the store and signed by its signer, since `object_store` hashes every body it signs and
  takes no digest: nothing hashes it here, and S3 refuses a body that does not hash to
  it (`XAmzContentSHA256Mismatch`, which RustFS and RGW enforce too), over plain HTTP as well. It
  is retried as `object_store` retries a put. A larger one asks `HeadObject` first
  (`object_store` completes an upload unconditionally, and the question costs nothing beside
  the body), and is a multipart upload
  (`WriteMultipart`) in parts of `part_size`, up to `upload_parts` sending while the next fills
  (see *Memory*); it is
  completed only once the whole body has the right size, and aborted otherwise. A part needs its
  own payload hash to be signed, which no hash of the whole blob gives: over TLS the parts go as
  `UNSIGNED-PAYLOAD` (S3 allows it; TLS keeps them from being changed on the way, and the core
  verified the bytes), and over plain HTTP each part is signed by its SHA-256, a second pass over
  the bytes that is what protects them there. (Per-part hashes taken during the download would be
  a second pass too, and streaming `aws-chunked` signatures hash every chunk.) A body longer than
  its size is refused at the chunk that makes it so. An object above 10,000 parts' worth gets
  parts of `size / 10000`, rounded up to a MiB. S3 shows an object only once `PutObject` or
  `CompleteMultipartUpload` succeeds, so no partial object is ever visible. A put dropped part
  way (cancelled, or stopped at the end of a shutdown's grace) aborts its upload from a task of
  its own, once the parts in flight have stopped. A process that dies leaves the upload and the
  parts it sent; the store aborts them later (*Interrupted uploads*, below).
- **Memory.** Every put's buffers come out of one budget, `upload_memory`: a single put holds
  its object, a multipart put two parts (one filling, one sending), waited for, and one more
  for each further part sent at once, up to `upload_parts` (default 4), taken only if the
  budget has it free as the put starts: a lone large put sends three parts at once under the
  defaults (64 MiB, parts of 16 MiB), and puts at once share the budget instead of waiting for
  each other's. The last, shorter part goes as the upload finishes, in the memory of the part
  that was filling. A put waits for its share, so commits queue rather than grow memory.
  Against an RGW (tests/load/s3.sh `fill`, two runs each), three parts at once took a 1 GiB
  write from 219-233 MB/s to 529-639 MB/s and a 100 MiB one from 137-175 to 244-251 MB/s, past
  the 263 MB/s of one `PutObject` by curl; eight parts in 256 MiB went no faster (484 MB/s),
  the RGW's limit for that host. `BlobStore::memory` reports the budget, and the core sets it aside from
  `[limits] memory`.
- **Reads** are one `GetObject`, with a `Range` for a byte range. `object_store` resumes a body
  that fails part way with a ranged `GetObject` of the rest, only while the `ETag` is unchanged.
  The trait's edges that S3 lacks are settled with a `HeadObject`: an empty range, and a start at
  or past the end (S3 answers 416, the empty object's included). A ranged body that ends cleanly
  but short is an error, not a short object (`object_store` passes it on as complete).
- **Timeouts.** No bound on a whole request: `object_store`'s default (30 s) cut every body that
  took longer (a large object read by many clients at once) and resumed it with a ranged
  `GetObject` on a new connection, one more request and TLS handshake every 30 s, and a body
  slower than about 30 s times its retries failed outright. Instead a request may go
  `read_timeout` (default `30s`) without receiving a byte: from its start until its answer
  begins, then between reads of its body. A body that keeps arriving streams on its one request however long it takes; a
  stalled one is resumed as above. Opening a connection, TCP and TLS, has `connect_timeout`
  (default `10s`). The other requests (`HeadObject`, listing, `DeleteObject`, the multipart
  calls) are bounded the same way, and a timeout is retried as `object_store` retries one: an
  idempotent request (each the store sends but `DeleteObject`, which the next sweep sends again)
  up to 10 times within 3 minutes. For a `PutObject` or a part, the answer begins only once
  its body is sent, so the whole part must go up within `read_timeout`: 16 MiB in 30 s is
  0.56 MB/s per part in flight, ample on a LAN; raise it (or lower `part_size`) for a slow link to
  the store.
- **Deletes** are single `DeleteObject`s: `object_store`'s bulk `DeleteObjects` is turned off,
  since the core deletes one blob at a time and not every S3-compatible store has the bulk call.
- **Listing** is `ListObjectsV2` under the whole key segments the hex prefix allows
  (`object_store` lists by segment), filtered to the exact hex; keys that are not an object's are
  skipped.
- **The probe** is one `ListObjectsV2` page at the prefix. It fails for a missing bucket and for
  refused credentials; a `HeadObject` of a missing key would answer 404 for a missing bucket too.

- **Interrupted uploads.** `BlobStore::clean`, which the evictor calls hourly from the replica
  holding the sweep's lease (*Eviction*), lists the multipart uploads under
  `<prefix>sha256/` (`ListMultipartUploads`, signed with `object_store`'s signer, since
  `object_store` has no call for it) and aborts every one started more than
  `abort_uploads_after` ago (default `1d`): what a killed process left. A running put is never
  that old; one that were would fail at `CompleteMultipartUpload` and be fetched again, never
  stored wrong. Uploads elsewhere in the bucket are not the store's and are left alone. A
  bucket lifecycle rule (`AbortIncompleteMultipartUpload`) does the same job and may be set as
  well, but is not needed: not every S3-compatible store has one, its smallest age is a day,
  RGW applies it only in a daily window, and whoever runs cachedaddy under a prefix of a shared
  bucket may not own the bucket's lifecycle.

The credentials need `s3:ListBucket` and `s3:ListBucketMultipartUploads` on the bucket and
`s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on its objects
(without the listing permission the hourly cleanup logs a warning and nothing else changes).

Not built: streaming the upload beside the download when the digest is known in advance (OCI,
PyPI, Maven). The core puts from the spool after verification, so a cold object reaches S3 after
its last byte reaches the clients (they do not wait for it).

**Eviction on S3.** A deleted object fails a read in progress if the read is resumed: the
ranged `GetObject` answers 404. A `GetObject` already streaming is another matter, and S3 does not
say: tested on 2026-11-29 with a 200 MiB object read at 8 MB/s and deleted 3 s in, RustFS 1.0.6 and
Ceph RGW 20 both sent the whole body (RGW deletes an object's tail data later, in its garbage
collection, by default no sooner than two hours after), while a fresh or ranged `GetObject` after
the delete answered 404 on both; AWS documents nothing. So nothing like the filesystem's open-file
grace is relied on. On a single node the pins cover it: a client streaming from the blob store
pins the entry and its blob until its body ends or it leaves, the sweep leaves pinned blobs alone,
and a commit pins its digest from before its put until the entry is in the index, so a put
that found the object (a no-op) cannot lose it to the sweep before `put_entry` (see *Eviction*).
Tested on the test VMs: a client reading one blob at 20 MB/s while a commit pushed the store past
its budget got the whole object, the budget evicted the next least recently used blob instead,
and the sweep deleted that blob's object. Replicas sharing the bucket do not see each other's pins;
what keeps their commits and reads whole is in *Eviction*, *Across replicas*.

A lost object costs a refetch, never wrong bytes: its next read answers not found, and the entry
is fetched again.

#### Configuration

| Key | Default | Meaning |
|---|---|---|
| `endpoint` | AWS's endpoint for the region | the store's URL, `https://host[:port]` (`http://` sends in the clear), no path |
| `region` | `AWS_REGION`, else `us-east-1` | the region requests are signed for |
| `bucket` | required | an existing bucket: letters, digits, `-`, `.`, `_` |
| `prefix` | `""` | a key prefix of path segments, stored with one trailing `/` |
| `access_key_id`, `secret_access_key` | the AWS environment and credential chain | both or neither; secrets |
| `session_token` | none | for temporary keys; a secret |
| `url_style` | `path` | `path` (`https://host/bucket/key`, what RustFS, Ceph RGW and most self-hosted stores expect) or `virtual-hosted` (`https://bucket.host/key`; the bucket goes in front of the endpoint's host) |
| `ca_file` | none | a PEM file of CA certificates trusted besides the system's, for a private endpoint |
| `part_size` | `16MiB` | the single-put limit and the multipart part size, 5 MiB to 5 GiB |
| `upload_memory` | `64MiB`, at least twice `part_size` | the memory every put's buffers share, counted in `[limits] memory` |
| `upload_parts` | `4`, 1 to 16 | the most parts of one multipart put sent at once, while `upload_memory` has room for them |
| `abort_uploads_after` | `1d`, at least `1m` | incomplete multipart uploads under the prefix older than this are aborted (*Interrupted uploads*); keep it far above the longest put |
| `connect_timeout` | `10s`, at least `1s` | how long opening a connection, TCP and TLS, may take |
| `hedge_after` | none (off), at least `1ms`, below `read_timeout` | a `GetObject` with no answer this long is sent once more on another connection, and the first answer to begin is read (*Hedged reads*, above) |
| `read_timeout` | `30s`, at least `1s` | how long a request may go without receiving a byte: until its answer begins (a put's whole body or part goes up in that time), then between reads of its body; a stalled read resumes where it stopped (*Timeouts*, above) |

With no keys, `object_store`'s chain reads `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and
`AWS_SESSION_TOKEN`, then web identity (`AWS_WEB_IDENTITY_TOKEN_FILE` with `AWS_ROLE_ARN`), the
ECS and EKS container endpoints, then the instance metadata service; it does not read
`~/.aws/credentials` or profiles. Keys left out of the table are also taken from the `AWS_*`
variables (`AWS_REGION`, `AWS_ENDPOINT`), and cachedaddy's own overrides work as for any key
(`CACHEDADDY_BLOB__SECRET_ACCESS_KEY`), as do files (`secret_access_key_file`, see
*Configuration*).

```toml
[blob]
type = "s3"
endpoint = "https://s3.example.org"
region = "us-east-1"
bucket = "cachedaddy"
prefix = "cache/"
# Or leave both keys out for the AWS environment and credential chain; or set the secret with
# CACHEDADDY_BLOB__SECRET_ACCESS_KEY, or read it from a file with secret_access_key_file.
access_key_id = "AKIA..."
secret_access_key = "..."
# url_style = "virtual-hosted"
# ca_file = "/etc/cachedaddy/s3-ca.pem"
```

Measured on the test VMs (a 4-core server, RustFS 1.0.6 on a 2-core VM on the same host, a
1 GiB object over plain HTTP, four runs on S3 and two on the filesystem): a warm single download 0.9 to 1.7 GB/s from S3
against 2.1 GB/s from the filesystem; 32 parallel warm downloads 1.1 to 3.3 GB/s from S3, with
RustFS's two cores at 100%, against 3.0 to 3.2 GB/s from the filesystem; a cold download about
240 MB/s on both (the test's origin is the limit).

#### Ceph RGW

Tested on 2026-11-29 against Ceph Object Gateway "tentacle" (Ceph 20; RGW names only the
release in its `Server` header), through an HTTPS reverse proxy with a public certificate, from
a test VM: a bucket of its own, owned by a user with one key and a 100 GB quota. Nothing in
cachedaddy needed changing. The settings:

- `url_style = "path"` (the default): virtual-hosted requests need a wildcard DNS name for the
  buckets, which an RGW behind one name does not have.
- `region`: RGW checks the signature but not the region in it (requests signed for `default`,
  `us-east-1` and a made-up region were all accepted, and the bucket's location answers
  `us-east-1`), so any value works; use the zonegroup's name for clarity.
- `ca_file` only when talking to RGW directly with a private CA; through a proxy with a public
  certificate the system's roots are enough.
- `part_size` as the default, 16 MiB: RGW enforces S3's 5 MiB minimum for every part but the
  last (`EntityTooSmall` at `CompleteMultipartUpload`, which leaves the upload in place, as on
  AWS), and `MIN_PART_SIZE` already keeps the configuration above it.
- No lifecycle rule is needed for crashed uploads: the store aborts its own (*Interrupted
  uploads*); the cleanup needs `s3:ListBucketMultipartUploads`, which RGW grants a bucket's
  owner.

**The S3 suite** (`test:s3`'s tests, the blob store conformance cases and the S3 crate's own:
12 tests) passed on four runs, under a prefix of their own, each in under 2 s. **Behaviour
probed by hand** beside it, and how it compares with what the store relies on: a single put's
`ETag` is the body's MD5 and a multipart one's `<md5>-<parts>` (RGW adds
`x-amz-mp-parts-count`); `If-None-Match: *` on an existing key and `If-Match` with another ETag
answer 412 `PreconditionFailed`; `DeleteObject` of a missing key answers 204, and bulk
`DeleteObjects` and `CopyObject` work (the store uses neither); a range starting at the end, and
any range of an empty object, answer 416 `InvalidRange`, and a range past the end is clipped
(206), which the store's edge handling expects; a wrong `Content-MD5` is refused (`BadDigest`)
and so is a wrong `x-amz-content-sha256` (`XAmzContentSHA256Mismatch`), while
`UNSIGNED-PAYLOAD` is accepted; a new object is listed at once. The one difference from AWS:
the flexible checksum headers (`x-amz-checksum-crc32`, `-crc64nvme`, `-sha256`,
`x-amz-checksum-algorithm` on `CreateMultipartUpload`) are neither checked nor stored (a wrong
CRC32 is accepted, `GetObjectAttributes` returns an empty `Checksum`) on this endpoint; whether
the proxy or RGW drops them was not settled (user metadata headers do pass through it).
`object_store` 0.14 sends none of them; the core's SHA-256 is what verifies a body, and a single
put's payload hash (the digest) lets the server check it again.

**End to end** ([tests/e2e/s3-rgw.sh](../tests/e2e/README.md), redb metadata, the single-node
default): `npm install` of the e2e project (365 packages) cold in 183 to 191 s with 612
upstream requests, the registry's packument sizes being the limit, leaving 1,581 objects
(598 MB) in the bucket, and `npm ci` warm from an empty npm cache in 3.9 to 4.1 s with none;
`crane pull` of nginx and python:3.13-slim cold in 4 to 6 s and warm in 0.24 to 0.33 s, with
the registry's digests; 16 parallel cold pulls of python:3.13-slim in 5.6 to 6.1 s, one upstream
fetch per blob (5 blobs, 14 upstream requests in all with tokens and redirects, the other 105
blob requests coalesced); a 1 GiB file cold at 244 to 262 MB/s (the test's origin) and warm at
204 to 1,033 MB/s, stored as a 64-part upload; a restart, after which all of it came warm with
nothing upstream and the same 1,600 objects in the bucket; a budget below what was stored,
whose sweep deleted exactly as many objects as it counted orphans (1,600 of 1,601, and 19 of
20 on a smaller run). No warning or error was logged.

**A crash during an upload** (the server killed with SIGKILL as a 1 GiB object's multipart
upload began) leaves that upload and the parts it sent (one 16 MiB part here), listed by
`ListMultipartUploads` and still there after the restart; startup reconciliation does not
touch uploads, the object is absent, and the entry is fetched again on its next request. The
bucket's owner can set a lifecycle configuration: RGW accepted, returned and deleted a rule
`AbortIncompleteMultipartUpload` with `DaysAfterInitiation` 1 under a prefix. Its effect was
not watched: a day is the smallest age, and RGW runs lifecycle in a daily window
(`rgw_lifecycle_work_time`, by default 00:00 to 06:00).

**Speed against RGW** ([tests/load/s3.sh](../tests/load/README.md), 2026-12-04: a 4-vCPU
server with SHA and carry-less multiply instructions on a host with a 100 Gb/s link, an RGW of
four gateways behind one name, reached two ways: direct to the RGW over HTTP/1.1, and through an HTTP proxy of two layers that
offers HTTP/2). A warm hit from S3 costs what the RGW costs and little more: its time to first
byte is the RGW's own within 0 to 1 ms, and its throughput the RGW's (one 1 GiB download at 394
MB/s direct and 217 MB/s through the proxy, against 403 and 218 MB/s from curl straight to the
RGW; 32 at once about 350 MB/s, the RGW's aggregate). It is the RGW's pace, not the filesystem's:
3.2 GB/s for the same download from the filesystem store, and 10.8k (direct) and 8.3k (proxy)
small hits/s at 32 clients against 28.9k. The CPU is higher: 0.27 ms per small hit against 0.05
on the filesystem, and 1.2 (direct) to 1.7 (proxy) s per GB against 0.07. A small hit's goes to
`object_store`'s request (SigV4 signing alone 13%, the signing key derived again per request,
until the store's own signer kept the key for the day: signing fell to 2% of a small hit, and a
small hit at 32 clients from 0.25 to 0.20 ms of CPU, 12.0k to 13.7k hits/s, four runs each),
malloc and its arena lock (about 30%, under `MALLOC_ARENA_MAX=2`) and waking the client's
connection task (until the store drove its own connections, see *Connections*); a large hit's to decrypting TLS (ChaCha20 through the proxy, which prefers it;
AES-GCM direct), the socket reads and a user-space copy to the client (no `sendfile`). A cold
fill streams in as fast as from the filesystem store; its write reaches the RGW at 134 to 164
MB/s direct and 115 to 130 MB/s through the proxy, against 233 to 260 MB/s for one
`PutObject` by curl over HTTP/1.1: SHA-256 runs three times over the body (the fetch's check,
the store's check, SigV4's payload hash; a third of the fill's cycles) and two parts are in
flight (one sending: now up to `upload_parts`, which took a 1 GiB write to 529-639 MB/s, see
*Memory*). HTTP/2 through that proxy uploaded at 61 MB/s (it buffers the whole body), which the
store's HTTP/1.1-only client avoids. A proxy of one layer, or the RGW itself, costs less than
the two-layer one measured here. A short CI-shaped load on S3 through the proxy (ci-load.sh, 4 and
8 jobs, the apt, download and npm jobs) slowed its jobs as much as on the filesystem store
(x1.1 at 4), at 2.5 to 3 times the server's CPU (12% of four against 4%) and a small-response
p99 of 51 ms against 31.

Other backends (Azure Blob, GCS, WebDAV) fit the same trait later.

## Metadata store

One trait, two backends: **redb** for a single node, **PostgreSQL** for replicas. It holds:

| Data | Notes |
|---|---|
| Entries | cache id + key -> blob hash, headers, validators, fetched-at, last-used, stats group; put (replacing) or inserted only where absent (`insert_entry`), listed by key prefix in byte order (`entries_with_prefix`) |
| Blobs | hash -> size, reference count, last-used, orphaned-at |
| Leases | key -> fencing token, owner replica (its internal address), holder, expires-at on the database's clock (PostgreSQL only) |
| Stats roll-ups | hourly and daily buckets (see *Stats history*) |
| Actions cache | cache records, scopes, upload state |
| ACME state | small JSON documents by key (`state`, `put_state`): the account, each certificate with its key, its failed orders; so replicas share one certificate (see *TLS and access*) |

Each write that changes references (add an entry, replace it, evict it) is one transaction that
adjusts reference counts, so a count cannot drift. A cache's size counts each blob it refers to
once, however many of its entries share it; the total counts orphans until they are forgotten,
and the orphaned size is that part of it. The same transactions keep, per cache, its entries
(`cache_objects`) and, per stats group (R38: the protocol's `Plan::group` of the request that
stored the entry, kept on the entry), its entries and the bytes of the distinct blobs they refer
to (`top_groups`, `group_usage`), by a count per (cache, group, blob) as a cache's size is kept by
a count per (cache, blob).

**redb** (`cachedaddy-meta-redb`), one file:

| Table | Key | Value |
|---|---|---|
| `meta` | name | `schema` (4), `format` (the redb major that wrote the file), `total_size`, `orphaned_size` |
| `entries` | (cache, key) | digest, size, fetched-at, last-used, ETag, Last-Modified, headers, stats group |
| `entries_by_last_used` | (cache, last-used, key) | none: each cache's LRU order |
| `blobs` | digest | size, reference count, last-used, orphaned-at |
| `blobs_by_last_used` | (last-used, digest) | none: referenced blobs in LRU order |
| `blob_entries` | (digest, cache, key) | none: who refers to a blob, to evict it whole |
| `cache_blobs` | (cache, digest) | how many of the cache's entries refer to the blob |
| `cache_sizes` | cache | bytes of the distinct blobs the cache refers to |
| `cache_objects` | cache | how many entries the cache has |
| `group_blobs` | (cache, group, digest) | how many of the group's entries refer to the blob |
| `group_sizes` | (cache, group) | bytes of the distinct blobs the group refers to, its entries |
| `orphans` | (orphaned-at, digest) | none: unreferenced blobs, oldest first |
| `stats_hourly`, `stats_daily` | (bucket start in seconds, cache, kind, name) | the twelve counts, the storage level (see *Stats history*) |

Times are nanoseconds since the Unix epoch. Every index changes in the transaction that changes
its rows. Listings read 256 rows a page, each page its own snapshot, so a policy that stops early
reads no further. Every write goes to one writer thread, which commits the calls queued behind a
commit together, in one transaction and one fsync: a durable commit costs about 5 ms on an
ordinary disk, so a transaction per call would cap a node at about 200 metadata writes a second
however many requests miss at once (700 concurrent puts take 0.28 s instead of 3.5 s). Each call
keeps its own result: when one call in a group fails, the group's transaction is abandoned and
each call runs again alone. A commit the disk refuses takes the store out of service until it
has opened the file again (*A full disk under the redb metadata store*). Readers run beside the
writer on their own snapshots. redb's page
cache is set by `cache_size` (default 64 MiB), since redb's own default is 1 GiB, the whole
memory cap.

*Creating the file.* redb's own create sizes the file before it writes the header and its magic
number, so a create cut short in between (a kill during startup did it) leaves a file every
later open refuses ("not a redb database"). So a new store is built beside its path, at
`<path>.creating.<pid>`: created, given its versions and tables in one committed (fsynced)
transaction, hard-linked into place, which fails rather than replace a store another process
linked first (that one is then opened), and the directory fsynced. An interruption at any point
leaves nothing at the path or the whole store: tested by killing a create at moments spread over
its run, 120 times. A partial store left beside the path never holds data (it is never written
once linked, and a linked store keeps its data under the path), so each open that may create
removes them. A file at the path that is not a redb database is never removed or rewritten: the
open is refused, naming the file and what to do (restore it, or move it aside for a new store).

**PostgreSQL** (`cachedaddy-meta-pg`, `type = "postgres"`), on sqlx: one schema of one database
(`schema`, default `cachedaddy`, created if absent), so several stores can share a database.
Shared by every replica.

| Table | Key | Columns |
|---|---|---|
| `meta` | name | `schema` (4): the version the store was last migrated to |
| `entries` | (cache, key) | digest, size, fetched-at, last-used, ETag, Last-Modified, header names and values (two arrays, in order), stats group (`grp`) |
| `blobs` | digest | size, reference count, last-used, orphaned-at (set exactly while the count is zero) |
| `cache_blobs` | (cache, digest) | how many of the cache's entries refer to the blob |
| `cache_sizes` | (cache, shard) | bytes of the distinct blobs the cache refers to and its entries, in 16 shards |
| `group_blobs` | (cache, grp, digest) | how many of the group's entries refer to the blob |
| `group_sizes` | (cache, grp, shard) | bytes of the distinct blobs the group refers to and its entries, in 16 shards |
| `sizes` | shard | bytes of every blob with a record and of the orphaned ones, in 16 shards |
| `leases` | (cache, key, part) | the coordinator's: fencing token, owner, holder, expires-at (see *Coalescing*) |
| `stats_hourly`, `stats_daily` | (start, cache, kind, name) | the twelve counts and `storage_bytes` (see *Stats history*) |

Indexes: `entries (cache, last_used, key)` for each cache's LRU order, `entries (digest)` to evict a
blob with every entry referring to it, and two partial indexes on `blobs`: `(last_used, digest)
where refs > 0` for the referenced blobs' LRU order and `(orphaned_at, digest) where orphaned_at
is not null` for the orphans. Text keys use the `"C"` collation and digests are `bytea`, so every
order is by bytes, as redb's is. Times are nanoseconds since the Unix epoch in `bigint` (the years
1970 to 2262). Check constraints hold what the code relies on (counts and sizes never below zero,
the orphan mark set exactly while unreferenced, a shard's orphaned bytes within its total), so a
bug fails its transaction instead of corrupting a count. Listings read 256 rows a page, keyset
paginated, each page its own query; touches and evictions are one batched statement per step
(`unnest` of arrays), puts a handful of single-row statements.

*Isolation and locking.* Every call is one transaction at READ COMMITTED, set for every session
whatever the server's default. Each statement then reads the latest committed rows, and a row a
statement locks (`for update`, `update`, `delete`) is read again once the lock is granted. Every
read that a write depends on is made under a row lock held to commit: an entry's row before it is
replaced or dropped, a blob's row before its count, orphan mark or last use change, and a cache's
count of a blob only while that blob's row is held. The sizes only ever move by a delta (`size =
size + $1`), never read and written back. So two transactions on the same rows, from any
replicas, run as if one after the other, and no count can drift. What READ COMMITTED does not
give, a snapshot across statements, no call needs: an eviction that misses an entry committed after
it listed a blob's referrers is that entry being committed after the eviction. A statement after a
lock touches only the rows the lock returned: an `update` reads a later snapshot, in which a row
committed meanwhile would match too and be locked out of order (found on the test VMs as
deadlocks between touches and evictions, and fixed). SERIALIZABLE was the alternative: as safe,
but every conflict would abort and retry a transaction, and its predicate locks make conflicts of
unrelated keys.

*No deadlocks*, by one lock order: entry rows by (cache, key), then blob rows by digest, then
`cache_blobs` and `group_blobs` rows (taken only under their blob's lock, so never waited for),
then `group_sizes` rows by (cache, group, shard), then `cache_sizes` rows by (cache, shard), then
`sizes` rows by shard (a stats flush locks only stats rows, in key order, in a transaction of its own); several rows of a table are locked by one
`select ... order by ... for update`. PostgreSQL's deadlock (40P01) and serialization (40001)
aborts are still retried, up to five times, but logged as warnings and counted (`retried()`),
since they mean the order is broken; the concurrency test requires none.

*Counters in shards.* A blob's bytes count in shard `digest[0] % 16` of `sizes` and of its caches'
`cache_sizes` and groups' `group_sizes` (an entry counts as an object in its blob's shard), and a
reader sums the 16: commits of different blobs on different replicas rarely wait on the same
counter row, which one total row would make every commit do. That matters for groups too: the
layers of one image, or the files of one package, are committed at once.

Tested against PostgreSQL 18.6 on a test VM: four replicas (pools of their own) with twelve writers each,
7200 random calls over 48 keys and 10 blobs racing on the same rows (puts, renewals and
replacements, touches, evictions of entries and blobs, forgets, adoptions), then every count
recomputed from the rows (`check_counts`): exact, no retry, no deadlock, 3.5 s.

*Connection.* `url` (a `postgres://` URL, a secret as a whole, without `sslmode`) or the separate
keys `host`, `hostaddr` (connect to this address, check the certificate for `host`), `port`,
`user`, `password` (a secret) and `database`. What is left out comes from libpq's environment
(`PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGAPPNAME`), then
`~/.pgpass`, then libpq's defaults, so a password can live in the service's environment file.
`tls`: `verify-full` (default: the certificate checked against the trusted roots and its name
against `host`), `verify-ca`, `require` (encrypted, not checked) or `disable`; rustls on `aws-lc-rs`
(X25519MLKEM768 first, see *Post-quantum key exchange*),
Mozilla's roots built in, and `ca_file` (PEM) trusted besides them. `pool`: `max_connections`
(16), `min_connections` (0), `acquire_timeout` (`10s`), `idle_timeout` (`10m`), `max_lifetime`
(`30m`), `statement_timeout` (`30s`, sent as the session's `statement_timeout`). The store counts
1 MiB per pooled connection against the memory cap (an allowance for buffers and the statement
cache).

*Versions.* Schema changes are `sqlx::migrate!` migrations embedded in the binary and run when a
store opens, one replica at a time (sqlx holds an advisory lock while it migrates); `meta` records
the version, and a store migrated further by a newer build is refused, naming both versions.
PostgreSQL's own on-disk format is PostgreSQL's (`pg_upgrade`), so there is no format version.

```toml
[metadata]
type = "postgres"
host = "db.example.org"
user = "cachedaddy"
database = "cachedaddy"
# password = "..."           # or PGPASSWORD in the service's environment, or the whole
# url = "postgres://..."     # connection as one secret URL instead of the keys
schema = "cachedaddy"
tls = "verify-full"
ca_file = "/etc/cachedaddy/db-ca.pem"
pool = { max_connections = 16, statement_timeout = "30s" }

# Leases for replicas, in the same schema (see *Coalescing*): the same connection keys, and these.
[coordination]
type = "postgres"
host = "db.example.org"
user = "cachedaddy"
database = "cachedaddy"
schema = "cachedaddy"
ca_file = "/etc/cachedaddy/db-ca.pem"
lease = "30s"
# owner: with [internal], set to its endpoint (http://<advertise>); else a name for the logs.
```

**One conformance test suite** lives with the trait and runs against every backend (redb in the
gate, PostgreSQL in CI and on the test VMs), so redb and PostgreSQL cannot drift: transactions and
reference counts, eviction queries; stats roll-ups and retention and Actions cache records join
with those features. The leases have a suite of their own, with the coordinator.

**Format upgrades** (R49). redb promises no stable file format, so its major version is pinned
and each store records a schema and format version, checked at open: a store of any other
version is refused with what to do. `cachedaddy meta export` and `cachedaddy meta import` write
and read a portable dump (any backend to any backend), so a redb major upgrade is offline:
export, upgrade, import. Schema changes within a backend are migrations run at startup
(PostgreSQL's, above).

`cachedaddy meta export --config <path> [--output <file>|-]` writes the store `[metadata]` names
(standard output by default; a file is never overwritten, and one an export fails to finish is
removed), and `cachedaddy meta import --config <path> --input <file>|-` reads a dump into a new
store and refuses one that exists. They are generic over the backend: the `MetadataStore` trait
does not carry the dump; each backend crate provides `export` and `import` beside its store, and
the binary dispatches on `type`; another `type` fails with "export/import not implemented for
<type>". For redb both are offline, with the server stopped (a running server holds the file's
lock, and the command says so); an export reads one snapshot, and an import builds the store
beside its path and renames it into place only once the whole dump has been read and checked.
For PostgreSQL an export is one `repeatable read`, read-only transaction, so it is consistent
even beside running servers; an import runs in one transaction that locks the tables against
writers and refuses a store holding any blob, entry, state document or stats row ("exists"), so
a failed import leaves the store as empty as it found it.

The dump is JSON Lines: a header `{"dump":{"version":2}}`; every blob record
(`{"blob":{"digest","size","last_used_ns","orphaned_at_ns"}}`); every entry
(`{"entry":{"cache","key","digest","size","headers","etag","last_modified","fetched_at_ns","last_used_ns","group"}}`,
headers as `[name, value]` pairs in order, `group` the stats group or `null`); every state document (`{"state":{"key","value"}}`,
the value in standard base64: the ACME account, certificates and failure counts, so a restored
store serves its certificates without ordering again); every stats row (`{"stats":{"period",
"start_s","cache","kind","name","counts"}}`, hourly rows then daily, the counts by name with
`storage_bytes` `null` where the row has no level: the whole history, R38); and
`{"end":{"blobs":n,"entries":n,"state":n,"stats":n}}`, so a truncated dump is an error, not a
smaller store. Version 1 (blobs and entries only) is not read: no release wrote one, and a
format upgrade that dropped the history and the certificates would lose what R49 promises to
keep. Times are nanoseconds since the Unix epoch, a bucket's start seconds. Reference
counts, cache and group sizes and objects, and indexes are not in it: an import derives them from
the entries, so they
cannot disagree, and a blob the dump calls referenced that no entry refers to is orphaned by the
import. The format, its writer and its checking reader (order, version, counts, every field,
naming the line of the first problem) are `cachedaddy_api::dump`, shared by both backends; a
backend checks only what needs its store (an entry, a blob, a state document or a stats row
twice). Both list blobs by digest, entries by (cache, key), state by key and stats rows by
(start, cache, kind, name), by bytes, so one store dumps to the same bytes from either backend:
tested redb to PostgreSQL and back, byte for byte, through the commands too.

**Hot index.** An in-memory, bounded map of recently used entries answers most hits without
touching the store. The store mostly sees misses and periodic flushes. It is an LRU map sized
by the memory cap (see *The fetcher*); an entry evicted from it is still in the store. The order is
approximate: a use of an entry already among the newest quarter of the order leaves it in place,
so a hot entry costs no reordering, and it can then go before at most that quarter of the index,
never before the older rest. A hit shares the index's copy of an entry rather than copying it,
and the response fields its hits send: made on the entry's first hit (the stored fields parsed,
the core's own taken out, then `ETag`, `Last-Modified`, `Accept-Ranges` and `Content-Length`,
in the order they always went out), kept with the entry (one copy for a plan that rewrites it,
whose `ETag` is the digest's, one for a plan that does not), and copied by each hit, which sets
only what changes with time or with the request: `Cache-Control` (the protocol's, for what is
left of the entry's freshness), a stale answer's `Warning`, a range's length. The memory cap
counts an entry's stored fields twice for it.

**Touches.** Last-used times are collected in memory and flushed in one batch every 60 s
(`[touches] interval`), and at shutdown. A crash loses at most one interval of touches, which
only makes eviction a little early (R33).

**Memory cap.** One budget (default about 1 GiB, R28) is shared by the hot index, metadata caches,
rewrite buffers, in-flight buffers and connection buffers. Over budget, the hot index shrinks
first; a document too large to rewrite inside the budget is an error, never an OOM. The
accounting is in *The fetcher*.

**glibc's malloc arenas: `MALLOC_ARENA_MAX=2`.** The cap counts what cachedaddy allocates, not what
the allocator keeps. glibc's malloc gives threads arenas of their own (up to eight per core), and
memory freed in an arena stays mapped for that arena's next use; the blocking pool's threads (file
reads and writes, hashing) come and go, so after a busy spell a process holds memory none of its
live data needs. Measured on the test VMs (e2e round 3's O1, 64 clients reading one 124 MB object
over HTTPS from the filesystem store at once, peak resident memory): on a fresh process 90.4 MiB;
after the generic tests 01 and 02 had run on it (some 60 entries, parts fetches of 124 MB files),
103.6 and 106.2 MiB, and 30 s later, idle with 6 threads left of 57, 108.7 MiB resident (85 MB
anonymous). With `MALLOC_ARENA_MAX=2`: 79.6 MiB fresh, then 83.4, 83.4, 83.4 and 83.9 MiB across
four repeats after the same tests (level: no leak), 61 MB anonymous when idle. Throughput was
unchanged (over HTTPS, each run's last download ended at 32.8 to 34.3 s either way). Warm hits from
S3 on 4 CPUs agree ([tests/load/s3.sh](../tests/load/README.md), `LOAD_S3_MALLOC_ARENA_MAX`): two
arenas against glibc's default added about 2 points of arena lock waits to a small hit's profile
(3.2 to 3.8% against 1.5%) and no measurable CPU or throughput (0.15 to 0.17 ms per small hit at
32 clients either way, large hits and fills alike). So the shipped
deployments set it: the container image (`ENV`), the Helm chart (`mallocArenaMax`, default 2) and
the systemd units in this document (`Environment=MALLOC_ARENA_MAX=2`). No other allocator is linked in:
glibc's, bounded so, is enough, and another would be a dependency with C code of its own (see
*Container image*).

## Coalescing

- **In-process, always.** A map from key to the in-flight fetch. The first request starts it;
  others subscribe and read the spool from the start, following a watermark of bytes written.
  A failed fetch fails its waiters; none is retried behind the client's back (R17). The
  cancellation rules are in *The fetcher*.
- **Across replicas.** `[coordination] type = "postgres"` (`cachedaddy-coord-pg`): leases in the
  metadata schema's `leases` table, one row per key being fetched (and, for eviction across
  replicas, one per blob being committed or swept, one per long read, and one for the sweep:
  *Eviction*, *Across replicas*; their rows have the cache `""`, which no cache can be named,
  and the key `blob/<hex>`, `read/<hex>` with the reader as the part, or `sweep`). A lease table is used rather
  than advisory locks, because an advisory lock belongs to one session, and a pooled connection is
  not one fetch's. Every decision is one statement, judged by the database's clock
  (`clock_timestamp()`), never a replica's:
  - *acquire* inserts the key's row, or takes over a row whose `expires_at` has passed, with a new
    fencing token from the `lease_tokens` sequence (so larger than any earlier grant's), the
    owner other replicas are told (`owner`, default the holder) and the holder (host name,
    process id, start time); a live row is answered as held, naming its owner;
  - *renew* moves `expires_at` on for the row with the lease's key **and token**;
  - *release* deletes the row with the lease's key and token.

  A holder is told how long its lease has left, which it turns into a time on its own clock when
  the answer arrives, so a replica's clock skew only moves when it renews, never who holds a
  lease. **Fencing:** once a lapsed lease is taken over the row has a larger token, so the old
  holder's renewal finds nothing (it learns it lost; its fetch carries on and commits, harmlessly:
  the same bytes under the same digest) and its release deletes nothing, however stale the lease
  it names; a lapsed lease nobody took over still has its token and renews. The fetcher keeps the
  latest renewal and releases it when the fetch ends, also when the fetch is stopped at the end
  of a shutdown's grace (from a task of its own, which the shutdown waits for up to 5 s), so other
  replicas never wait for a stopped fetch's lease to lapse. Leases that lapsed more than an hour
  ago are deleted when a coordinator starts. `lease` (default `30s`, at least `1s`) and `owner`
  are the section's keys besides the connection's, which are `[metadata] type = "postgres"`'s
  (normally the same database and schema; they are given again, since each section configures
  its own plugin). The in-process coordinator (`type = "in-process"`, the default) keeps the same
  tokens in memory.

  A replica that finds a live lease streams the object from the owner's internal listener while
  it is in flight, when both run one (*Streaming between replicas*, below). Otherwise, or when
  that fails before a body starts, the fetch waits: it asks for the
  lease again (after 50 ms, doubling to 1 s) until the owner releases it (after its commit) or it
  lapses, then holds it, and if the metadata store has an entry for the key that the plan accepts
  (and newer than the stale one it would have revalidated) serves that from the shared blob store
  (result `coalesced`) and releases; otherwise (the owner failed, or died) it fetches itself. So a
  key is fetched once across replicas and its clients get the same bytes, never a 503 for it; they
  wait for the whole fetch on the other replica before their first byte (measured: 26.7 s for a
  512 MiB object at 25 MB/s, the whole download plus the commit's upload). Tested on the test VMs:
  two instances sharing PostgreSQL and an S3 bucket, 32 clients on each for one cold 256 MiB file,
  one upstream fetch, 64 identical bodies; before this, the second instance's 32 clients all got
  503 ("<owner> is fetching this already; try again").
- **Streaming between replicas** (`[internal]`, off unless configured; refused unless
  `[coordination] type = "postgres"`). Each replica runs an internal listener, never a client
  listener, and its fetch leases name it: `[internal]` sets the PostgreSQL coordinator's `owner`
  to `http://<advertise>` (`https://` with `[internal.tls]`), and `[coordination] owner` is then
  refused, so there is one source for the address. `advertise` is the `host:port` other replicas
  dial (default `address` unless that is a wildcard): on Kubernetes the pod IP, or the pod's name
  under a headless Service (the Helm chart sets either from the downward API). The coordinator
  is the discovery: no membership list, no DNS lookup of peers; a lease names exactly the replica
  fetching the key, and only for as long as it does.

  *The waiting side.* On `Held { owner }`, a fetch whose replica runs an internal listener sends
  `GET /internal/v1/flights/<cache>/<hex of the key>` to the owner, once per owner, and on a
  `200` streams the answer into a spool and flight of its own, so its own clients coalesce on it
  in process as on any fetch (one stream per replica per key) and read it as it lands (ranges
  included). It verifies the body as a fetch from upstream would: the length upstream declared,
  every digest the plan, the request and upstream's fields name plus the digests the holder
  verifies against, and the SHA-256 the holder appends after the body; a mismatch aborts every
  client's body (`cachedaddy.verification_failures`). It never commits: the holder does, and
  later requests are hits from the shared stores. If the owner names no endpoint (a replica
  without `[internal]`), cannot be reached (connect or head within the cache's `connect_timeout`
  plus `response_timeout`), refuses (`401`), or has no body in flight (`404`: none, a 304, a
  failure, a rewritten document, which commits before serving), the fetch falls back to waiting
  for the commit as above, counted in `cachedaddy.replica.fallbacks` by `reason`
  (`no_endpoint`, `unreachable`, `refused`, `not_in_flight`). If the holder dies or its fetch
  fails mid-stream, the stream breaks off and the waiting clients' bodies are cut, exactly as an
  in-process waiter's are (R17: no retry behind a client's back, no resume from upstream); the
  next request finds the lease released (or lapsed within `lease`) and fetches.
  `cachedaddy.replica.streams` counts streams by `result` (`complete`, `cut`).

  *The holder* answers from the fetch in its in-flight map: it waits until the fetch has an
  answer, and for a body sends `200` with only what the waiting side needs: the fields an entry
  stores (`content-type`, `content-encoding` and the rest of *Tee and commit*'s list, the
  protocol's own, the validators), `x-cachedaddy-length` (upstream's length) and
  `x-cachedaddy-checksums` (the digests known when the body starts, in hex; those of checksum
  documents still being read then are checked by the holder alone), then the spool from byte 0,
  read as an in-process waiter reads it: the last byte goes out only once the holder's own verification passed, so a body it refuses
  reaches the other replica as a broken stream, never a complete one; then the body's SHA-256
  (32 bytes). Chunked, HTTP/1.1. No upstream credential (the cache's `fetch.headers`, a token) and
  nothing of upstream's other fields (a cookie) is sent; the request carries nothing of the
  client's (no credential, no header), only the cache and the key.

  *Authentication* is a signature with the cluster's shared secret (`secret`, at least 32 bytes,
  from `secret_file` or `CACHEDADDY_INTERNAL__SECRET`): HMAC-SHA256 over a version tag and,
  length-prefixed, the method, the path, the holder's advertised address, the cache, the key, the
  time (Unix seconds) and a 128-bit random nonce, sent as `x-cachedaddy-time`,
  `x-cachedaddy-nonce` and `x-cachedaddy-signature`. The holder checks the signature (in constant
  time) with `secret` and with `rotating_secret`, if set (signatures are made with `secret`
  alone: rotate by setting the new secret as `rotating_secret` everywhere, then swapping the two,
  then removing it), then the time within `window` (default `30s`) of its own clock, then that it
  has not seen the nonce within twice the window (at most 100 000 remembered; past that it
  answers `401 busy`, and the other replica falls back). Signing the holder's address means a
  captured request cannot be replayed to another replica either. Refusals are `401`, logged with
  the peer, and counted in `cachedaddy.replica.refusals` by `reason` (`malformed`, `signature`,
  `expired`, `replayed`, `busy`). The bytes are objects the cache serves to any allowed client, so
  plain HTTP on the internal network is the default; `[internal.tls]` adds TLS from files (`cert`,
  `key`), verifying peers by `ca_file` (default the Mozilla roots) and `server_name` (for
  certificates that do not name pod IPs). `allow` narrows the peers by address, as on any
  listener. mTLS could be added; it is not built.

  *Shutdown.* The internal listener keeps serving through the drain while this replica's fetches
  run to their commits, and stops after them, within what is left of `shutdown.grace` (at least a
  second); a stream still open past that is cut.

  ```toml
  [internal]
  address = "0.0.0.0:9465"
  advertise = "10.0.0.5:9465"      # default: address, unless a wildcard
  secret_file = "/run/credentials/cachedaddy.service/internal"   # or CACHEDADDY_INTERNAL__SECRET
  # rotating_secret_file = "..."   # accepted, never signed with
  # window = "30s"
  # allow = ["10.0.0.0/24"]
  # [internal.tls]
  # cert = "/etc/cachedaddy/internal.pem"
  # key = "/etc/cachedaddy/internal.key"
  # ca_file = "/etc/cachedaddy/internal-ca.pem"
  # server_name = "cachedaddy-internal"
  ```
- **Consistent-hash routing** at the load balancer is an optional optimisation: when it sends one
  key to one replica, the lease is uncontended. Nothing depends on it.

## Eviction

`cachedaddy_core::Evictor` (`crates/cachedaddy-core/src/evict`). Every limit is optional and
they combine freely (R31). Each is a built-in policy registered through a `Factory` like any
plugin (its `TYPE` is the `reason` its evictions are counted under):

| Limit | Policy | Scope | Action |
|---|---|---|---|
| `max_idle` | `idle-age` | per cache | drop entries unused for longer |
| `max_size` | `max-size` | per cache | past it, drop the cache's least recently used entries down to the low-water mark; a shared blob counts in full toward each cache, so dropping this cache's entries frees it here while another cache keeps the blob |
| `Protocol::retention`'s size per repository | `repository-size` | per repository of a writing cache | past it, drop that repository's least recently used entries (committed entries, and reservations and upload parts no longer in progress: each key names its repository; an upload in progress counts but is never dropped, see *Client writes*) down to the low-water mark; other repositories keep theirs |
| `[limits] max_size` | `budget` | everything but caches kept outside it | past it, drop the least recently used blobs, with every entry referring to them, down to the low-water mark; a writing cache kept outside the budget (the default) neither counts toward it nor loses a blob to it (`EvictionView::blob_caches`) |

**The pass.** Every `[eviction] interval` (default `5m`), and soon after a commit (a limit may
now be over) or a full disk, at most once a second: write the pending touches first, so the
policies see current last-used times; run the policies in order (every idle age, then every max
size, then every size per repository, then the budget), each one's victims applied with one `MetadataStore::evict` before the
next reads the view, and each called again until it chooses nothing (at most `Victims::MAX`,
4096, a call, so one eviction is one bounded transaction); drop every entry `evict` returns from
the hot index; then the orphan sweep; after a full disk, one emergency round, less what the sweep
freed; then the gauges.

**Hysteresis.** A size limit starts draining when usage passes it and drains, across calls and
passes, until usage is at the low-water mark, `[eviction] low_water` per cent of the limit
(default 95): a cache at its limit is not evicted a little on every commit. At the limit is
within it.

**The budget counts what entries refer to** (`total_size - orphaned_size`): orphans waiting out
their grace go anyway, and counting them would evict live blobs for space the sweep frees
regardless. The disk can hold more than the budget by what was orphaned within the last grace
(*Sizing the disk*, below), and when it runs short of room the sweep shortens the grace (*Short
of room*).

**What is in use is kept** (`crates/cachedaddy-core/src/pins.rs`). The fetcher pins:

- while a fetch for a key is in flight, the key and the stale entry's blob it may renew;
- while a client streams an entry from the blob store, the entry and its blob (the pin travels
  in the response body and drops when it ends or the client leaves);
- during a commit, its digest, from before `BlobStore::put` until the entry is in the hot index.

Before an `evict` the evictor *blocks* its victims under the same lock, leaving out every pinned
one (it is chosen again by a later pass); a pin of something blocked waits for the block to lift
(one metadata write), and a request that waited looks the key up again. So no entry is evicted
while its fetch runs or a client streams it, and an entry read from the store just before its
eviction is not put back in the hot index (a block raises an epoch the lookup checks). The pins
are striped by thread, as the request counters are: a pin counts in its thread's stripe under
that stripe's lock alone, so hits on different cores share no lock; every stripe holds every
block, and a block takes every stripe's lock, so "the same lock" is each pin's stripe.

**The orphan sweep.** Dropping an entry decrements its blob's count; a blob at zero is marked
orphaned. The sweep, on the replica holding the sweep's lease, lists
`orphans(now - orphan_grace)` (default `10m`), oldest first, and for each blob not pinned: blocks it, takes the
blob's lease (skipping it if held), skips it if a long read anywhere holds a read lease of it,
asks `forget_orphan`, and only on `true` deletes the bytes, then lifts the block and releases the
lease (*Across replicas*, below). The race with a commit that refers to the blob again cannot
lose bytes:

- a commit that pinned the digest first keeps the sweep away from it;
- a commit whose `put_entry` lands before `forget_orphan` makes it answer `false`, so nothing is
  deleted;
- a commit that comes while the blob is blocked waits for the delete, and its `put` then writes
  the bytes anew (it is not the no-op it would have been), before `put_entry` refers to them.

A delete that fails records the blob as an orphan again (`adopt_orphans`) for the next sweep.
Within one process pins cover readers; across replicas the read leases and the hot index's
bound do (below).

**Short of room.** The grace keeps an orphan's bytes while a read elsewhere may still want them,
and costs disk: under steady churn, about `orphan_grace` × the write rate is orphans waiting.
When the blob store runs short of room, the sweep spends that first:

- *When.* Each pass, the replica holding the sweep's lease asks the blob store for its room
  (`BlobStore::space`: on a filesystem, the filesystem's size and what can still be written).
  Below `[eviction] free_space_low` (default `10%` of the store's size, or a size such as
  `"20GiB"`), it is short by the difference. A store that cannot tell (S3) has no room to run
  out of unless `[eviction] capacity` is set (a bucket's quota, say): its room is then the
  capacity less every stored blob's bytes, orphans included (`total_size`); on a filesystem,
  with a capacity too, the lesser room counts. A write that found the disk full (below) makes
  the shortfall unbounded.
- *What.* The sweep then lists `orphans(now - orphan_grace_min)` (default `1m`) instead, oldest
  first, and deletes, blob by blob exactly as above, those past their full grace and then the
  oldest of the rest, until what it freed covers the shortfall; the youngest it keeps are the
  ones that went last into the grace. No orphan younger than `orphan_grace_min` goes, whatever
  the shortfall, a full disk included, except on a single node (below). The next pass (a commit
  wakes the evictor, at most once a second) measures again.
- *A single node has no floor.* The floor keeps an orphan's bytes for reads this process cannot
  see: another replica's, or the old process's during a handover. Within the process, pins cover
  every read. With a metadata store one process holds at a time (`MetadataStore::exclusive`:
  redb) over a blob store whose open reads keep their bytes after a delete
  (`BlobStore::open_reads_outlive_delete`: the filesystem), there are no such reads. So short of
  room the sweep lists every orphan and deletes the oldest of any age that nothing in the process
  uses, until the shortfall is freed. A request that looked an entry up just before it was
  replaced, and finds its blob gone, fetches it again, as it does for any missing blob.
  `orphan_grace_min` then only bounds the cross-replica reads, and there are none. Without this,
  the floor alone can fill a disk: a minute of churn at a few hundred MB/s is tens of GB of
  orphans that may not go.
- *How it shows.* `cachedaddy.orphans.early_sweeps` counts sweeps that deleted anything early,
  by `trigger` (`free-space` or `disk-full`), `cachedaddy.orphans.deleted_early` their bytes,
  and `cachedaddy.orphans.grace` is the grace in effect at the last sweep (the configured one;
  after an early sweep, the age of the youngest orphan it deleted; short with nothing left to
  delete, `orphan_grace_min`). A sweep that could not free the shortfall (what entries refer to
  fills the disk, or the orphans left are in use or younger than the minimum) warns, at most once
  an interval: the size limits leave too little headroom.
- *Why it is safe.* What keeps a commit's bytes from a sweep is the pin, the block, the blob's
  lease and `forget_orphan` (above, and 1 and 5 below), and none of them depends on the grace: an
  early sweep goes through the same steps, so a commit racing it either keeps the blob or puts
  the bytes again (tested by the same two deterministic races, swept early). What does depend on
  the grace is a read on another replica that has not yet taken its read lease (3 and 4 below):
  those bounds derive from the shortest grace a sweep may use, `orphan_grace_min` (or
  `orphan_grace` if shorter), so a read is leased after half the minimum and the hot index reads
  the store again after a quarter of it. With the default minute: a read is leased after 30 s,
  and a hot key costs one metadata read per 15 s. Within one process pins cover every read, and
  on a filesystem an open file outlives its unlink. Every replica must share `[eviction]`, as
  it must the grace.
- *Off.* `free_space_low = "0%"` stops sweeping early for want of room (a full disk still does);
  `orphan_grace_min` equal to `orphan_grace` stops shortening the grace at all.

**Sizing the disk.** A filesystem store's disk must hold, besides the metadata store if it is
there:

    disk ≥ live data + orphan_grace × write rate + spool + free_space_low

where live data is what the size limits allow (`[limits] max_size`, plus each cache kept
outside the budget, such as the Actions cache's per-repository sizes), the write rate is the
bytes committed per second at the busiest (each commit later orphans what it replaced or what
eviction drops), and the spool holds the fetches in flight. For example: a 50 GiB budget and
10 GiB of Actions cache kept outside it, 100 MB/s of churn at the busiest and the default
10-minute grace (60 GB of orphans, about 56 GiB), 3 GiB of spool and the default 10% mark need
60 + 56 + 3 = 119 GiB plus a tenth of the disk: about 132 GiB. On a 100 GiB disk the grace is
what gives: short of 10 GiB of room the sweep shortens it, and holds the orphans to the 27 GiB
left between live data, spool and the mark, about four and a half minutes of churn at that
rate. With replicas, a disk too small even at `orphan_grace_min` (live data and a minute of
churn) reaches the full-disk path below. Raising the grace to cover slower replicas' reads costs
disk by the same rule.

A single node (redb on a filesystem) has no floor, so its disk needs only

    disk ≥ live data + spool + free_space_low + a margin

where the margin is what is orphaned between two passes (at most a second of churn at the
busiest), plus the orphans that reads still hold. Short of room, the orphans are held to that
margin at any churn. The grace then only keeps orphans for reuse while the disk has room.

**Room is taken before a write, not found missing during it** (`crates/cachedaddy-core/src/reserve.rs`,
`fetch/room.rs`). Free space alone tells the sweep only what has landed. Writes already under way
can land within one sweep interval and fill the disk from its mark: an Actions block list joins a
whole upload (gigabytes) while its blocks are still stored, and eight at once added 8 GB in 10 s
on a load run, filling a disk that sat at `free_space_low` with tens of gigabytes of orphans the
sweep could have freed. Every blob the core stores has its size known before its first byte, and so
does a body with a `Content-Length`, so each such write reserves its size on its disk first.
The reservation counts what is still to be written: bytes come off as they pass to the store, and
the rest when the write ends. With that:

- **The sweep counts reservations as used.** Its shortfall is `free_space_low` less (free space
  less what is reserved), so short of room it frees orphans for writes still to come.
- **A write that would leave less than the mark free waits for one pass.** It wakes the evictor and
  waits for a pass that started after it reserved, whose sweep has counted it (a pass already
  running may have measured the room without it). Other writers reserve while that pass frees
  room for the ones it counted, so while passes free all they lack the writer checks and waits
  again, at most 30 s in all; a pass that could not free all it lacked (no orphan left that it may
  delete) ends the wait at once. On a load run, refusing after a single pass turned away two
  writers short by a few megabytes, beside tens of gigabytes of orphans. If there is still not room above the
  mark, the write is refused before its first byte: not stored, logged at WARN, counted in
  `cachedaddy.writes_refused` (by `stage`), and the evictor runs its full-disk round, as a write
  that found the disk full would have had it do. No write fails part-way, and no other write fails
  with it.
- **Reserved writes never cut into the mark.** The mark is kept for what is not reserved: bodies of
  unknown length (chunked), the metadata store, and other files on the disk. It does not need to
  grow with the write rate: writes of known size are reserved whatever their rate, and what is left
  is what lands unreserved between two passes (at most a second of it).

What each refused write means to its client:

| Write | Refused | The client |
|---|---|---|
| A fill's blob | after the client was served from the spool | gets the body; it is not stored, so a later request fetches again |
| A fill's spool, with a `Content-Length` | before the body is read | 503 with `Retry-After: 10` and the reason (a stale copy is not served: upstream did not fail) |
| An Actions `Put Blob` or `Put Block`'s spool, with a `Content-Length` | before it is spooled (the body is read and dropped first, so the client sees the answer, not a reset) | 503 (Azure `ServerBusy`), which the Azure SDK retries with backoff; if every try fails, the toolkit warns `Failed to save` and the job goes on |
| Its blob | after it is spooled | the same 503, retried the same way |
| An Actions `Put Block List` (the join) | before the joined blob is written | the same 503, retried the same way |

A finalize writes no blob, so it is never refused for room.

**Where there is room to reserve.** Only disks whose free space is measured: the filesystem blob
store's (`BlobStore::space`), and the spool's. An object store reports no room and has nothing to
reserve. A client's upload declares its length (`Content-Length`, which the Azure SDK always sends), as a fill's upstream response does, so both are reserved before they are spooled; a chunked body is not, and lands in the mark. The spool shares the blob store's count when it is on the same filesystem (the device ids
match, `Space::device`), so the sweep frees room for it too. On a disk of its own (an object store's
node) it has its own count, which only the other spools there take from; with no sweep to free room
there, a body that does not fit is refused at once.

**One process's count is the whole count.** The filesystem store and redb are single-node (the Helm
chart refuses replicas without S3 and PostgreSQL), and replicas share only the object store, each
spooling on its own disk. So no other process writes to a disk whose room is reserved, and nothing
needs sharing between replicas.

**On the filesystem store** a client already reading a blob is safe even without its pin: the
read holds the file open, and on Linux an open file outlives its unlink (tested in
`cachedaddy-blob-fs`). **On S3** the pins are what keep a read whole on one node; across replicas,
below.

**Across replicas** (settled open question 5, 2026-11-29). Replicas share the blob store and the
PostgreSQL metadata, but each has its own pins, hot index and evictor. The metadata cannot
disagree (`put_entry` and `forget_orphan` serialise on the blob's row, so a record is forgotten
only while nothing refers to it); only the bytes can go while another replica still needs them.
Every way that happened, each shown by a two-replica test (`evict::tests::replicas`) that fails
without its fix:

1. *A commit's no-op put.* Replica B fetches bytes that replica A evicted. B's put finds the object
   still stored (on S3 a no-op; on a filesystem a rewrite) and, before B's `put_entry`, A's sweep
   forgets the orphaned record and deletes the object; B's entry then refers to nothing. **Fix:
   a blob's lease** on the coordinator (`LeaseKey::Blob`, a row of the lease table): a commit
   takes it (waiting while another holder has it) before its put and holds it until its entries
   are recorded; the sweep takes it before `forget_orphan` and holds it until the delete, and
   skips a blob whose lease is held (a later pass tries again). The two exclude each other, so
   either the sweep is done first and the put finds nothing and writes the bytes, or the commit
   is, and `forget_orphan` answers `false`. Two commits of the same bytes on two replicas take
   turns, and the second's put is then a no-op rather than a second upload. The sweep deletes
   only while more than 5 s are left of its lease, so a lapse between `forget_orphan` and the
   delete (the one gap the fencing token cannot close, since S3 cannot check a token) needs a
   stall of tens of seconds; the cost even then is one refetch.
2. *A renewal of evicted bytes.* Replica B revalidates a stale entry that replica A evicted and
   swept (B's hot index still held it); upstream answers 304 and B renews an entry whose bytes
   are gone, and its clients get a 502. **Fix:** a 304 is recorded under the blob's lease, after
   a `head` shows the bytes are there; if they are not, the object is fetched again without
   validators, as a miss.
3. *A long read.* A client on replica B reads an entry slowly; replica A evicts it, and once the
   orphan grace has passed A's sweep deletes the bytes. An open S3 read survived that on RustFS
   and RGW (above), but a read that `object_store` resumes after a dropped connection does not,
   and AWS promises nothing. "A grace longer than the longest read" cannot be had: nothing
   bounds how long a client takes (`idle_timeout` only bounds a stall, so 1 byte every 119 s is a
   live read of a gigabyte for years), and enforcing a minimum rate would cut off slow clients.
   **Fix: a read lease** (`LeaseKey::Read`, one per read, any number per blob): a body streamed
   from the blob store for half the orphan grace takes one, renews it while it streams and
   releases it when it ends or its client leaves; the sweep, holding the blob's lease, skips a
   blob any replica has a live read lease of (`Coordinator::reading`). Short reads, nearly all of
   them, cost nothing: a read registers in a slot of a process-wide table (a lock, no task, no
   allocation once the table has grown; one table per thread stripe, so hits on different cores
   share no lock), and one watcher task per table sleeps until the earliest is due and leases
   the reads that come due. It runs while reads come, ending only after a read's
   delay with none registered or started, so hits one after another do not start it anew.
4. *A read that starts late.* The read lease is taken half a grace in, so it must be in place
   before any sweep may delete: an orphan is deleted no sooner than the shortest grace after it
   was orphaned (`orphan_grace_min` short of room, above; "the grace" in this item), so a read
   must not start long after the eviction. Replica B's hot index could serve
   an entry A evicted for as long as B kept it. **Fix:** the hot index serves an entry for at most
   a quarter of the orphan grace (at most a minute) after it last read it from (or wrote it to)
   the metadata store, then reads the store again. So a read on any replica starts within a
   quarter grace after the eviction, takes its lease within half a grace of starting, and the
   lease is there by three quarters of the grace; the quarter left covers the round trip and the
   replicas' clock skew (the orphaned-at time is the evicting replica's clock, the cutoff the
   sweeper's). A hot key costs one metadata read per quarter grace; an entry another replica
   replaced is also seen within it.
5. *A stray adopted while committing.* Replica B's startup reconciliation lists an object replica
   A has put but not yet recorded and adopts it as an orphan. A's commit holds the blob's lease
   (1), so however long the commit takes, no sweep deletes it before A's `put_entry` refers to it.
6. *Two sweeps at once* are harmless (each forget is answered once) but double the work, and the
   upload cleanup wants one runner: **the sweep's lease** (`LeaseKey::Sweep`) lets one replica at
   a time sweep and clean; another replica's pass skips the sweep while the lease is held. A
   sweep lease alone would not have fixed (1), which is a commit racing a sweep, not two sweeps.
7. *A crashed replica's upload*: the S3 store's hourly cleanup, under the sweep's lease (*Blob
   store*, *S3*, *Interrupted uploads*).

The block and pin of a single process stay as they were and still order the local cases; the
leases add the replicas. With the in-process coordinator (one replica) they are a lock in memory.
What is not covered, by choice: reads inside the core (a coded variant's derivation, the Actions
cache's assembly of blocks) are not leased; they read bytes an entry referred to moments before,
and take far less than a grace. And a replica whose coordinator cannot be reached stops committing
(it cannot take a blob's lease; its clients still get their bytes) and stops sweeping, and its long
reads go unmarked: logged.

Tested on the test VMs (2026-11-30, `tests/e2e/replicas.sh`): two replicas sharing RustFS 1.0.6 and
PostgreSQL 18.6, orphan grace 20 s. Six 256 MiB files read at 4 MB/s from replica 2 (about 67 s
each) while replica 1, pushed past a 2 GiB budget, evicted four of them: five read leases appeared
in the lease table about 10 s into the reads, the orphans waited until the reads ended (the one
deleted earlier was a file whose read had joined replica 2's own fetch and streamed from its spool),
and all six downloads were whole and right; then the sweep deleted the rest. A replica killed with
SIGKILL during a 1 GiB multipart upload left the upload listed; restarted once the upload was older
than `abort_uploads_after` (`1m` for the test), its first sweep aborted it. The S3 store's own tests,
the cleanup's included, also passed against Ceph RGW 20.

**Purge.** An operator drops a bad object at once with the admin listener's `POST
/purge?cache=<name>&prefix=<key prefix>` (`crates/cachedaddy-core/src/evict/mod.rs`, `Purger`): every
entry of that cache whose key starts with the prefix (`prefix=` for every entry), its coded
variants and rewritten copies with it (their keys extend the object's: `#coding=`, `#base=`), goes
through the same path an eviction takes, counted under reason `purge`, and so with the same
guarantees: an entry being streamed to a client, or whose fetch is in flight, is blocked out and
waited for (at most 10 s; then the answer's `in_use` says how many are left, and purging again
drops them once released); its blob is orphaned, not deleted, so a read in progress on any
replica finishes, and the sweep deletes it after the orphan grace unless another entry refers to
it (the blob lease and read leases above). The replica that purges also forgets the 404s it
remembers under the prefix. Keys are the access line's `key` field. It needs `[admin] auth` (a
purge names who asked; `allow` alone never permits one: 403), and each one is logged at WARN with
the cache, prefix, principal, client and counts. The answer is JSON: `{"cache", "prefix",
"purged", "in_use"}`.

*Across replicas* the metadata is shared, so every replica's next lookup of a purged key misses;
what each other replica still holds in memory goes within the hot index's bound (a quarter of the
shortest orphan grace, at most a minute, see 4 above), and the 404s it remembers within the
negative TTL.
A fetch already in flight when the purge runs commits its fresh copy afterwards, which is what a
purge followed by a refetch wants.

*During a handover* (see *Shutdown, restart and health*), the old process's metadata store is
handed over: its listings and evictions fail as unavailable. A purge then answers 503 with
`purged` (how many entries went before the store did) and says to purge again; each batch of up
to 4096 entries is dropped in one transaction, and the hot index and remembered 404s change only
for what the store dropped, so nothing is applied in part, and the same purge sent again (to the
process now serving) finishes it.

**Startup reconciliation**, in the background so serving starts at once (R39): every referenced
blob is looked up with `BlobStore::head`, and those whose object is gone are evicted with their
entries (reason `missing-blob`); every one of the 256 two-hex-digit prefixes is listed with
`BlobStore::list`, checked with `known_blobs`, and the objects no record names (a crash between
`put` and `put_entry`) are recorded as orphans with `adopt_orphans`, so the sweep deletes them
after the grace unless a commit refers to one first. It works in pages of 256 with a 10 ms pause
after each, and holds at most one prefix's listing (about 1/256 of the store) in memory.

**A full disk.** A spool or blob store write that fails with `ENOSPC` or `EDQUOT` fails that
fetch's commit: for a streamed body its clients already have the verified bytes, unless the
spool itself was full, when every waiter's body is aborted; a rewritten document answers 503. It
is logged, counted in `cachedaddy.disk_full` (`stage` `spool` or `blob`), and wakes the evictor.
Its sweep (on the replica holding the sweep's lease) first deletes every orphan past
`orphan_grace_min`, oldest first (*Short of room*); then, at most once an interval, it evicts the
least recently used blobs down to a low-water share of what entries refer to (reason
`disk-full`), whatever the limits say, less what the sweep freed: orphans waiting out their
grace count toward it, so a disk filled by them loses no entry. The blobs it evicts are orphans
in turn, deleted once `orphan_grace_min` old while the store is still short of room. Nothing else
stops.

**A full disk under the redb metadata store.** A commit the file refuses fails redb for good:
every later transaction on that database fails with "Previous I/O error occurred" until it is
closed and opened again. The store does that by itself (`crates/cachedaddy-meta-redb/src/handle.rs`):

- *Out of service.* The writer thread, which meets the failure first, takes the database out of
  service and logs it at WARN (at most once a minute: a disk still full fails the first commit
  after each reopen again). The calls of the refused commit fail, and none of them took effect.
  Every later call is answered unavailable (503 for a request) until the store is back.
- *Opened again.* The writer waits for the reads already begun to end, closes the database, and
  opens the file again, which repairs it to its last commit. It tries before the next write, at
  most once a second. A read that finds the store out of service wakes the writer too, so the
  store comes back even with no writes. Until the disk has room for the repair, each attempt fails
  and the store stays out of service, with a WARN at most once a minute. The evictor's emergency
  round and the orphan sweep free blob space meanwhile, when the blobs share the disk.
- *Back.* Once an attempt succeeds, it is logged at INFO and the store serves again, with no
  restart. A commit is atomic, so nothing is half-written: the store holds every call that
  succeeded and none of the refused ones. A commit whose final sync failed may have reached the
  file anyway; its caller saw a failure, and for a cache that is only an entry kept after all.

The Actions cache follows its own age and size limits (R11), from its protocol's retention
defaults (`Protocol::retention`), GitHub's by default: entries unused for 7 days go (the cache's
`max_idle` overrides it), and a repository past 10 GB loses its least recently used entries.
Its data cannot be refetched, so the global budget leaves it alone unless its protocol is
configured to put it in. A full disk's emergency round is the exception: it frees space whatever
the limits say, the Actions cache included; on a single node that is an accepted loss (R46),
and a lost entry is only a cache miss for the next job.

## Minimum release age

A supply-chain defence: a version published less than a cache's `min_age` ago is held back.
Malicious versions of popular packages are often found and removed soon after they are
published; holding new versions back for a few days means a fleet installs only versions that
have been public that long. Each client has a setting of its own for this, in its own unit (npm's
`min-release-age`, pnpm's `minimumReleaseAge`, uv's `exclude-newer`); a cache-side policy covers
every client and tool behind it at once.

**What is held.** Two things, so that both ways of installing are covered:
- *Listings* (a packument, a project page, an index file, a module's version list, a package's
  metadata) are served without the held versions. A resolver given a range then picks the
  newest version old enough, as if the new one did not exist yet; a pointer to a held version
  (npm's `latest`, Go's `@latest`) moves to the newest version left.
- *Artefacts* of a held version (a tarball, a wheel, a crate, a module zip, a dist archive) are
  refused, since an install from a lockfile reads no listing. The status is the protocol's
  (`Protocol::withheld_status`): 404, which clients read as "no such version", except Go's 403,
  since after a 404 or 410 the go command goes on to the next `GOPROXY` entry, and its default
  `,direct` would fetch the version from its origin. The message says what is held and why.

**Configuration.** A cache's `min_age` table, each key falling back to the top-level `[min_age]`:

| Key | Default | Meaning |
|---|---|---|
| `age` | none (`[min_age]`'s) | how long after its release a version is held; `0ms` holds nothing |
| `mode` | `enforce` | `enforce`, or `report`: judge, log and count exactly as enforcing would, but serve everything (for trying a policy out) |
| `exempt` | `[]` | packages never held, as patterns of the protocol's package names: `*` any run of characters but `/`, `**` any run (`@myorg/*`, `github.com/myorg/**`) |
| `packages` | `{}` | an age of its own per package, which wins over `exempt` and `age`; `0ms` exempts one |

`[min_age]` takes `age` and `mode`, and applies to every cache whose protocol supports a minimum
release age (npm, PyPI, crates, Go, Composer, RubyGems, conda, Hex and pub); a protocol without release times (OCI, apt,
TUF, git, the generic cache) ignores it. Names are matched in the protocol's own normal form
(`Protocol::package_name`: a Python project's PEP 503 form, a crate's lowercase), the
configuration's names put in it too. It reloads with SIGHUP, like the rest of a cache.

```toml
[min_age]
age = "3d"

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]
min_age = { exempt = ["@myorg/*"], packages = { "left-pad" = "7d" } }
```

**How it is judged** (`crates/cachedaddy-core/src/min_age.rs`, pure, run under Miri;
`crates/cachedaddy-core/src/fetch/aged.rs`). A cache with a policy asks its protocol what each
request is (`Protocol::aged`, pure like `classify`): a `Listing` of a package (or of several
packages' versions, its `package` empty: a conda subdir's repodata, whose times are read as far
back as the longest age that applies, each version then judged by its own package's age, named by
`Protocol::version_package`), read from the plan's own document or from another of the cache (`source`: npm's full packument, the only one
with release times, for a request for the abbreviated one), in a `view` (the shape served, part of
the filtered entry's key); or an `Artefact` of a package's version, with the document that dates
it (`listing`). The core then:

1. *Reads the document* as it reads a dependency (see *The fetcher*): served to itself as to a
   client (cached, coalesced, revalidated past its TTL, stale on upstream failure), read whole
   within the memory cap.
2. *Reads the times* (`Protocol::release_times`, on the blocking pool). A protocol may ask for
   further documents first (`Releases::more`), which the core fetches the same way, eight at a
   time, at most 512 for one listing, and hands back: Go dates a version list by each version's
   `.info`. A version the protocol names with no readable time is held. A document whose times
   cannot be read is answered 502: a listing is never served unfiltered, an artefact never
   unjudged.
3. *Judges* each version: held while `now < released + age`.
4. *Filters* (`Protocol::withhold`, on the blocking pool), also when nothing is held, so a view
   other than its source is still written; `Error::NotFound` (what the request names is itself
   held, as a Go query or an npm version document) is answered with the withheld status.

**The filtered entry.** The result is stored as an entry of its own, `<document's key>#min_age=
<age in ms>ms[#view=<view>]`, with its codings derived like a rewrite's, so each age and view
has its own and the document itself stays the entry clients without a policy read. It records the
digest of the document it came from, that document's fetch time and when its first held version
matures (`cachedaddy-*` fields, never served). A request is served from it with two index lookups
while the document is fresh, still the one it was made from, and nothing held has matured; past
that the document is read again (revalidated if stale), and an unchanged one renews the filtered
entry, while a changed one, or a maturity passed, makes it again. Its `ETag` is its digest, or
the protocol's own for clients that check the bytes against it (`Protocol::written_etag`: a
RubyGems info file's MD5, as Bundler 2.4 checks it), so a client's `If-None-Match` gets 304 until
its bytes change; its `Last-Modified` is when its bytes
last changed (kept across remakes that come out the same), so a client asking with
`If-Modified-Since` (Composer) also sees a version that matured while the document stayed the
same. It is fresh (`Cache-Control: max-age`) no longer than the document, nor past the first
maturity. One request at a time makes a given filtered entry; the others wait and serve it.

**Artefacts** are judged before their fetch: by the time the request carries (a Go
pseudo-version names its commit time), else by the time recorded with the artefact's entry when
it was committed (`cachedaddy-released`, never served), so a hit costs no listing, else by the
listing. A version the listing does not name is of unknown time: held, unless the protocol says
its registry leaves files undated by design (`Protocol::undated`: conda lets them through). An
artefact cached before
the policy (or a stricter one) was set is judged like any other; nothing already stored is
served unjudged.

**Report mode** judges listings once per change of their document or maturity (remembered in
memory) and artefacts on every request, logs what enforcing would hold
(`min_age report: ...`), counts it with `mode="report"`, and serves everything as without a
policy.

**Observability.** `cachedaddy.min_age.withheld` counts, with `cache`, `ecosystem`, `mode` and
`what`: `version` (left out of a listing, counted when its filtered entry is made), `artefact`
(a download refused) and `listing` (a document naming only a held version refused). Each
filtered listing and each refusal is logged at INFO with the package and versions. The access
line has `min_age` (`filtered` or `withheld`) and `min_age_held` (how many versions it held
back), and `result` `filtered` or `withheld`.

**Per ecosystem.**

| Ecosystem | Listings (times from) | Artefacts (dated by) | Choices |
|---|---|---|---|
| npm | `/<name>` both forms, `/<name>/<version or tag>`, `/-/package/<name>/dist-tags`, all served from the full packument (`time.<version>`; the abbreviated one has none) | tarballs (version from `<name>-<version>.tgz`) and attestations (`<name>@<version>`), by the full packument | the abbreviated packument is built from the full one: per version the fields the registry's docs list for the abbreviated format, empty dependency maps left out and `hasInstallScript` from `scripts`, as registry.npmjs.org writes it (compared field by field on 8 real packuments); `latest` moves to the newest version left that is no newer than it and not a pre-release (else a pre-release, else it goes), so a tag never moves to a version its maintainers did not tag; another tag naming a held version goes (`npm install x@next` then fails as for an unknown tag); a version document for a held version is 404; pre-releases are held like any version |
| PyPI | project pages, HTML and JSON (each file's `upload-time`, PEP 700, from the JSON page; an HTML page is dated by the JSON page of its project, fetched through the cache) | `/files/...` and its `.metadata` and `.asc`, by the JSON page | judged per file, not per release: a new wheel added to an old release is held alone, as uv's `exclude-newer` judges files; `versions` (PEP 700) is left as listed; an index without a JSON form, or without `upload-time`, cannot be judged: 502 |
| crates | index files (`pubtime` per line) | crate files, by the index file | lines dropped byte for byte; yanked lines judged like the rest; a line without `pubtime` is held |
| Go | `@v/list` (each version's `.info`, from the newest down to the newest release old enough), `@latest` (its own `Time`; when held, retargeted to the newest version left from the list), a query's `.info` | a canonical version's `.info`, `.mod` and `.zip`, by its `.info`; a pseudo-version by the time in its name | 403 for anything held; a pseudo-version is held like a release (a commit made an hour ago is as new as a tag); `Time` is the commit's; versions below the newest old release are listed undated and judged only when asked for |
| Composer | `/p2/<vendor>/<name>.json` (each version's `time`) | dist mirror requests, by the metadata file | expanded, filtered and minified again (composer/metadata-minifier's format); dev versions (`~dev.json`, branches) not judged (the owner's decision, 2026-11-30): a branch is not a release, and its `time` is only its last commit's; Composer fetches a refused archive from `dist.url` itself, so the listing filter is what holds it back |
| RubyGems | `/info/<gem>` (each line's `created_at`, the compact index's version 2 format) | gems and gemspecs, by the info file | judged per line, so each platform of a version on its own; lines dropped byte for byte; the written file's `ETag` is its MD5 and its `Repr-Digest` its SHA-256, which Bundler checks; `/versions` is served as upstream wrote it (filtering it would need every gem's info file, and would break its appends), so its MD5 for a gem with a held version differs from the info file served and Bundler asks for that file again on each run (304); a line without `created_at` (a server of the version 1 format) is held, where Bundler's own cooldown lets it through |
| conda | a subdir's `repodata.json` and `current_repodata.json`, plain, `.zst` and `.bz2` (each record's `timestamp`), a listing of every package's files, each judged by its own package's age; the shard index and `repodata.jlap` are withheld (404), so clients read repodata | packages (`.conda`, `.tar.bz2`), each file by its record's `timestamp` in its package's shard, found through the subdir's shard index | judged per file, like PyPI; refused with 404; held files' members dropped from `packages` and `packages.conda` as the document streams, every other byte kept, and the document written again in the form it came in (zstd at level 3, bzip2 at its default); a record without a `timestamp` (about 4 % of conda-forge's, all old builds) is let through, never held, and so is a package its shard does not name or of a channel without shards; a filtered shard would no longer match the SHA-256 that names it, which clients check, and the index has no times to tell which shards to rewrite, so sharded repodata is withheld instead |
| pub | `/api/packages/<package>` and a version's own document (`/api/packages/<package>/versions/<version>`), each version's `published` | archives, by the listing | `published` is pub.dev's own (the repository spec does not name it), so a version without it is let through, never held, and a repository that sends none dates nothing; one whose `published` is not an RFC 3339 time is held; held versions are dropped from `versions`, every byte of the others kept; a held `latest` becomes the newest version left (one not retracted before one that is, a release before a pre-release); a listing left with no version, and a held version's document, are 404 in the spec's error object |

**On the test VMs** (`tests/e2e/min-age.sh`, 2026-11-30, a 3-day age, the AWS SDKs): through the
cache with the policy npm and pnpm resolved `@aws-sdk/client-s3` 3.1178.0 (released 2026-11-25)
and without it 3.1181.0 (that morning); pip and uv `boto3` 1.44.12 against 1.44.15; cargo
`aws-sdk-s3` 1.162.0 against 1.163.0; go `github.com/aws/aws-sdk-go-v2/service/s3@latest`
v1.116.1 against v1.117.0; Composer `aws/aws-sdk-php` 3.408.0 against 3.409.1. An exact pin of
the newest failed in each (npm `ETARGET`, pnpm `ERR_PNPM_NO_MATCHING_VERSION`, pip "No matching
distribution", uv "no version of boto3==1.44.15", cargo "failed to select a version", go `403
Forbidden` on the `.info`, Composer "could not be resolved"). pnpm 12 holds versions back by
itself too: without the cache's policy it resolved 3.1179.0, not the newest, until its own
`minimum-release-age` was set to 0.

**Limits.** Times come from the registry and are unsigned; a registry that lies about them
defeats the policy, and one that gives none (an HTML-only Python index, a cargo registry without
`pubtime`, a gem server without `created_at`) cannot be judged and holds everything. Go's time is a commit's, not the tag's push. A
client that fetches an archive from its origin itself (Composer falls back to a package's
`dist.url` when the mirror refuses it) is out of the cache's reach; the listing filter keeps a
resolution from choosing it.

**No bypass header** (the owner's decision, 2026-11-30): a header that lets a request past the
policy could be sent by any client, which would undo it for everyone who learns of it. An urgent
fix that must be installed before it matures gets a `packages` entry (`"<name>" = "0ms"`, or a
shorter age) and a reload (SIGHUP).

**Replicas.** Each replica judges a request before it starts or joins a fetch, its own or one
another replica leads (*Streaming between replicas*), so a held artefact is never streamed from
another replica either, whatever that replica's own policy; and an artefact another replica
stored is judged by its recorded release time, or its listing, like any other.

## Version denylist

Versions an operator never wants served, such as a release found to be malicious, whatever its
age (`crates/cachedaddy-core/src/deny.rs`). A cache's `deny` lists entries `<package>@<version>`,
or `<package>@*` for every version of a package; `deny_file` names a file of more, one a line,
blank lines and `#` comments ignored. Both are read when the configuration is loaded and again on
every reload (SIGHUP), so an advisory feed compiled outside the cache (a cron job writing the
file) applies without a restart; a file that cannot be read, or holds a bad entry, rejects the
reload and the running list stays. The last `@` splits an entry, so npm's scoped names need
nothing special (`@scope/name@1.0.0`).

```toml
[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.example.org"]
deny = ["event-stream@3.3.6", "ua-parser-js@0.7.29", "flatmap-stream@*"]
deny_file = "/etc/cachedaddy/npm-deny.txt"
```

It goes through the protocol hooks the minimum release age uses (`Protocol::aged`, `withhold`),
so where a protocol rewrites listings for `min_age` (npm, PyPI, crates, Go, Composer, pub; not a
listing of several packages, such as conda's repodata, whose denied files are refused at their
download alone):
- *Listings* are served without the denied versions, so a range resolves to another one, and a
  pointer to a denied version (npm's `latest`) moves to the newest one left. The filtered listing
  is an entry of its own, keyed by the list's digest (`#deny=<12 hex>`) besides the age, so a
  changed list makes new ones. A listing request that names a denied version is refused with 403.
- *Artefacts* of a denied version are refused with 403 (`forbidden: <package> <version> is on this
  cache's denylist`, worded by the protocol's `error_document`), before any age is judged and
  without asking upstream: 403 rather than the 404 a held version gets, since a denied version
  never becomes available, and a client that moves on after a 404 (the go command to `direct`)
  must not fetch it elsewhere. Which package and version a download is comes from
  `Protocol::artefact_version`, by default the artefact `Protocol::aged` names.
- Names are matched as the protocol normalises them (`Protocol::package_name`), versions as it
  normalises those (`Protocol::version_name`): PyPI's PEP 440 normal form, read out of a file's
  name where the listing names files (`1.0`, `1.0.0` and `v1.0` are one version; trailing zero
  release segments, separators and spellings such as `alpha` or `-1` for `.post1` normalised);
  Go's with its leading `v`; elsewhere a leading `v` or `=` dropped (semver versions are
  otherwise compared as written: `1.0.0` and `1.0.0+build` differ, as registries list them).
- The denylist is always enforced; a `min_age` in `report` mode reports the age and still
  withholds what the denylist names.
- Counted in `cachedaddy.denied` (`what`: `version` left out of a listing, `artefact` refused,
  `listing` refused) and logged at INFO with the versions.

**Downloads only**, where listings are signed or name no versions to filter, so they are never
changed: each protocol names its downloads in `Protocol::artefact_version` alone, and a
client pinned to a denied version is refused its download (a resolver may still pick it, and
then fails on it).

| Protocol | What is refused | Package and version |
|---|---|---|
| apt | `pool/` files: `.deb`, `.udeb`, `.ddeb`, `.dsc` | `<name>_<version>_<arch>.deb` and `<source>_<version>.dsc` (Debian Policy 4.5.1, dpkg-name); the version without its epoch, which file names leave out, so `jq@1:1.7.1-3` and `jq@1.7.1-3` are one entry |
| OCI | manifests, by tag or digest (blobs are named by a refused manifest) | `<registry>/<name>` as the stats group names it (`docker.io/library/alpine`), lowercase; the tag as written (`v1.2` and `1.2` are two tags), or `sha256:<hex>` |
| Maven | a version's files, a release's or a SNAPSHOT's, with their checksums and signatures | `groupId:artifactId` and the base version, compared as Maven's `ComparableVersion` does: case, trailing zeros and a final `final`, `ga` or `release` qualifier ignored (`1.0`, `1.0.0` and `1.0-Final` are one version) |
| TUF | a consistent snapshot's target files (`targets/<dir>/<hex>.<name>`) | the target `<dir>/<name>` and its digest, lowercase |

Cached copies of a denied version are kept, never served while it is denied; `POST /purge` (see
*Eviction*) drops them if wanted. The generic cache names no versions, so it has no denylist.

## Protocol modules

A module supplies: its configuration section; request parsing into key and class; freshness
defaults; optional synthesised or rewritten documents; optional digest expectations; and its
grouping for stats (package, image, module...). Defaults below are configurable per cache.

| Module | Immutable | Mutable (default TTL) | Synthesised or rewritten |
|---|---|---|---|
| oci | blobs and manifests by digest | tags (10 min, revalidated with `HEAD`), tag lists and referrers (10 min) | `/v2/`; digests preserved (see *OCI registries*) |
| apt | `pool/` files, `by-hash` indexes (a SHA-256 one verified) | `InRelease`, `Release`, indexes by name (2 min, each index never older than its release), fetched whole, ordered upstream failover | none |
| rpm | packages; `repodata/` files named by checksum (each `repodata/` file verified against `repomd.xml`) | `repomd.xml` (2 min), its signature (planned from it, one per `repomd.xml`), metadata by a plain name (never older than its `repomd.xml`), ordered upstream failover | none |
| npm | tarballs | packuments, version documents, dist-tags, signing keys, attestations (30 min, ETag) | tarball URLs (see *npm*) |
| pypi | files and their metadata, verified by the page's sha256 | project pages (10 min), the project list (1 day) | file links to the cache, every other byte (fragments, `data-*`, upload times) kept (see *PyPI*) |
| maven | release artefacts and checksums | `maven-metadata.xml`, SNAPSHOT files (10 min); 404s (2 min) | none |
| go | canonical `.info/.mod/.zip`, sumdb tiles and lookups | lists, `@latest`, queries, sumdb `latest` (10 min); 404s (1 min) | `/sumdb/<name>/supported` (see *Go modules*) |
| crates | crate files, verified by the `cksum` in their path | `config.json`, index files (1 min) | `config.json` rewritten (`dl`, `api`; see *crates*) |
| composer | dists (GitHub archives by commit, from codeload; others verified by their `shasum`), asked of the cache as the preferred dist mirror and planned from `/p2/` | `packages.json`, `/p2/`, filter lists (10 min); 404s (1 min) | `packages.json`, with the cache as dist mirror (see *Composer*) |
| rubygems | gems (verified by their info file's `checksum`), gemspecs | `/info/<gem>` (1 min); `/versions`, `/names`, the Marshal indexes (5 min); all served by range, never coded | none (see *RubyGems*) |
| swift | release manifests, source archives (verified by their release metadata's `checksum`) | release lists and `/identifiers` (10 min), release metadata (1 h); 404s (1 min) | release lists' `url`s and the `Link` field pointed at the cache; `/availability` (see *Swift package registry*) |
| apk | packages | `APKINDEX.tar.gz` (2 min), ordered upstream failover | none |
| git | none: a pack for wants and no haves is keyed by its request, mutable (1 h, see *git*) | `info/refs`, v2 `ls-refs` (1 min); clone-shaped packs (1 h); other `upload-pack` requests forwarded | none |
| actions | committed entries (written by CI, never refetched; see *GitHub Actions cache*) | none | twirp answers and signed URLs; job tokens verified |
| tuf | metadata by version (`<N>.root.json`, a consistent snapshot's `<N>.<role>.json`), hashed targets (verified by the digest in their name) | `timestamp.json`, files by a plain name, never older than the timestamp (1 min); 404s (1 min) | none (see *TUF repositories*) |
| huggingface | a file at a commit (verified by its LFS SHA-256); a file at a branch or tag is planned from its revision's commit | repository information, revisions, refs and file listings (1 min) | a file listing without Xet hashes, its next page's `Link` at the cache (see *Hugging Face Hub*) |
| nuget | `.nupkg` (verified by the SHA-512 nuget.org's storage names), `.nuspec`, READMEs | the service index (1 h); version lists, registration documents, vulnerability data (10 min); search passed through; 404s (1 min) | the service index, registration documents and the vulnerability index, their links pointed at the cache (see *NuGet*) |
| terraform | provider packages (verified by their download document's `shasum`), module archives | version listings (10 min), a version's download documents, `<version>.json` and module locations (24 h); 404s (1 min) | `index.json` and `<version>.json` written from the registry protocol, module locations pointed at the cache (see *Terraform and OpenTofu*) |
| http | per pattern; by preset (see *Generic HTTP*); a tagged GitHub release asset verified by its release's JSON | per pattern (10 min); the GitHub API's release listings (5 min, ETag) and a release's JSON (1 h) | a listing's `Link` pointed at the cache (`github-api`) |

Codeload tarballs, mise's version lists, GitHub release downloads, the GitHub API's release
listings and Homebrew's JSON API are presets of the generic `http` module (see *Generic HTTP*). The Maven module verifies an artefact against the SHA-256
its repository gives, in a field or a `.sha256` file, before committing it (see *Maven*).

## Generic HTTP

`cachedaddy-proto-http`, `type = "http"`: a pull-through cache of any upstream, by path (R13).
It is pure configuration: `classify` maps each request to a plan, and the core does the rest
(redirects, ranges, revalidation, stale on failure, coalescing, negative caching). Meets R10
(codeload by commit immutable, by branch or tag short-lived), R13 (any upstream, a path
allowlist with 404 outside it, freshness per pattern, redirects followed and keyed by the
client's URL) and, for these caches, the client side of R14 (`MISE_URL_REPLACEMENTS`, tool
mirror URLs pointed at a cache); the core's fetcher meets R18 to R20, R22 and R25 for them.

**A request.** Only GET and HEAD (POST and PUT 405, `Error::Unsupported`, with `Allow: GET, HEAD`). The path below the cache's prefix is put
in normal form, then matched:

1. *Normal form.* Empty segments collapse (`/a//b` is `/a/b`; a trailing `/` stays);
   percent-encoded unreserved characters (`A-Z a-z 0-9 - . _ ~`) are decoded and every other
   escape is written in uppercase hex, so `/a%7eb` and `/a~b` are one object. Refused with 400:
   a `.` or `..` segment, plain or encoded (`%2e%2E`); an encoded `/` or `\` (`%2F`, `%5C`),
   which an upstream may decode into a separator; a raw `\`; `%00`; a `%` without two hex
   digits.
2. *Allowed?* The normal path must match one of `paths` and none of `deny_paths`, else 404 with
   no upstream call.
3. *Class.* The first rule whose `path` matches gives the class; else the cache's `class`.
4. *Plan.* The key is the normal path, plus `?` and the query as sent when `query = "key"`.
   Each `upstream`, in order, gets the base URL with the normal path (and the kept query)
   appended, and no client field (the object must not depend on who asked first); the core adds
   `fetch.headers`. A cached class is fetched with GET, so a HEAD that misses fills the cache;
   a pass-through request goes as the client sent it. The stats group is the first `group`
   segments, joined by `/`. No expected digest, no rewrite.

**Patterns** match the normal path segment by segment, case-sensitively: `*` any run within a
segment, `?` one character, `**` as a whole segment any number of segments (so `/dl/**` is the
prefix `/dl`, matching `/dl`, `/dl/` and everything below), `{sha}` a full commit id (40 or 64
hex digits); everything else literal, a trailing `/` matching only a path ending in `/`. A
pattern with an empty segment, a `.` or `..` segment, `\`, or braces other than `{sha}` is
refused when the configuration loads, since it could never match.

| Key | Default | Meaning |
|---|---|---|
| `preset` | none | a named preset (below): it fills every key left out; a key set beside it replaces the preset's value whole (lists are not merged) |
| `upstream` | required | a base URL (`http` or `https`, a host, an optional path; no query, fragment or credentials), or a list tried in order on a connect error, a timeout or a 5xx |
| `paths` | required | patterns served; anything else is 404. `["/**"]` serves every path |
| `deny_paths` | `[]` | patterns refused with 404 even inside `paths` |
| `rules` | `[]` | `{ path, class, ttl }`, first match wins; `class` is `immutable`, `mutable` or `pass-through`; only a mutable rule has a `ttl`, the cache's when absent |
| `class` | `mutable` | the class of a path no rule matches |
| `ttl` | `10m` | the TTL of the default class when mutable, and of mutable rules without one |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `query` | `key` | `key`: the query is part of the key and sent upstream; `strip`: dropped from both; `refuse`: 400 |
| `group` | `1` | leading path segments naming the stats group; `0` for none |
| `github_api` | none (`github-releases`: `https://api.github.com`) | the GitHub REST API whose release JSON names each tagged release asset's digest (a GitHub Enterprise Server's `https://<host>/api/v3`), or `false`: see *GitHub releases* below. With it, the cache's `fetch.headers` go to this API alone |
| `github_api_ttl` | `1h` | how long a release's JSON is fresh before it is revalidated; only with `github_api` |
| `rewrite_links` | `false` (`github-api`: `true`) | each URL in an answer's `Link` field that starts with an `upstream` base is given the cache's base instead (a paginated API's next and last pages); the document is then a rewritten one, keyed per alias, its body as upstream sent it |

Upstream credentials and other extra fields go in the core's `fetch.headers` (sent only to the
upstream's own origin); a host a redirect may lead to goes in `fetch.redirect_hosts`. Both are
the core's keys, so a preset cannot set them. `check-config` prints the settings resolved, with
the preset expanded and every mutable rule's TTL filled in; reading the printed form back gives
the same settings. [examples/http.toml](examples/http.toml) is a complete configuration (fs
and redb, every preset, one cache written out in full), checked by `check-config` in the tests.

**Compression.** A mutable path whose file name ends in a text extension (`.json`, `.txt`,
`.toml`, `.yaml`, `.yml`, `.xml`, `.html`, `.htm`, `.csv`, `.tsv`, `.md`, either case) is
compressible: version lists, conda's `repodata.json`. An immutable path, a name without an
extension (a release's `latest/download/<binary>`) or any other extension (`.gz`, `.zip`, even
mutable) never is.

**Presets.** Checked on 2026-11-29 against each upstream's documentation and, with HEAD
requests only, its answers:

| Preset | Upstream | Paths | Classes | Checked |
|---|---|---|---|---|
| `codeload` | `https://codeload.github.com` | `/<owner>/<repo>/<format>/**`, format `tar.gz`, `zip`, `legacy.tar.gz` or `legacy.zip` | ref a full commit id (`{sha}`): immutable; any other ref (`main`, `refs/heads/main`, `refs/tags/v1`, a short id): mutable `10m`. Group `<owner>/<repo>` | GitHub's archive docs give `github.com/<o>/<r>/archive/{refs/heads/<b>,refs/tags/<t>,<sha>}.{tar.gz,zip}`; those answer 302 to `codeload.github.com/<o>/<r>/tar.gz/<ref>` (the ref as given). codeload answers `tar.gz/main`, `tar.gz/refs/heads/main` and `legacy.zip/main` with 200, no redirect. The docs promise the same *contents* for a commit but not the same compressed bytes; the cache keeps the first bytes it fetched, which is what a client pinning a checksum needs. A branch named like a full commit id is cached as immutable |
| `mise-versions` | `https://mise-versions.jdx.dev` | `/data/**`, `/api/github/**` | mutable `5m`. Group: the first two segments | mise reads `data/<tool>.toml` (mise's `version_list_url`), `data/index.v1.json`, `data/github/<owner>/<repo>/{releases,tags}.json` and `data/<python index>.gz`; the mise-versions docs name `/api/github/...` as the older listings. Answers carry `Cache-Control: max-age=0, must-revalidate` and an `ETag` (revalidated with 304); the data is rebuilt every 15 minutes and mise keeps its own copy an hour; an unknown tool is 404. Its `/t` usage report is outside the paths (404) |
| `github-releases` | `https://github.com` | `/<owner>/<repo>/releases/download/**`, `/<owner>/<repo>/releases/latest/download/**` | a tag's files immutable, each verified by the digest its release's JSON names (`github_api`, below); `latest/download` mutable `10m`. Group `<owner>/<repo>` | GitHub's docs name `releases/latest` and `releases/latest/download/<asset>`; `latest/download/<f>` answers 302 to `releases/download/<tag>/<f>` on github.com, which answers 302 to a signed `release-assets.githubusercontent.com` URL (GitHub's runner docs name that host for release assets). The cache needs `fetch.redirect_hosts = ["release-assets.githubusercontent.com"]` (the example adds `objects.githubusercontent.com`, the older asset host): a preset cannot set the core's keys. A release's assets can be deleted and uploaded again under the same name: see *GitHub releases* |
| `github-api` | `https://api.github.com` | `/repos/<o>/<r>/releases`, `/repos/<o>/<r>/releases/latest`, `/repos/<o>/<r>/releases/tags/<tag>`, `/repos/<o>/<r>/tags`, and `/repositories/<id>/releases` and `/tags` (the pages their `Link` names) | mutable `5m`, revalidated with the `ETag`; the `Link` pointed at the cache (`rewrite_links`). Group `repos/<o>/<r>` | GitHub's REST docs for releases, tags and pagination (checked 2026-11-30): the listings take `per_page` (at most 100) and `page`, and their `Link` names `https://api.github.com/repositories/<id>/releases?per_page=..&page=..` (seen live, `rel="next"` and `rel="last"`). Answers carry a weak `ETag` and `Vary: Accept`; a conditional request answered 304 does not count against the primary rate limit *when made with an `Authorization` header* (GitHub's best-practices page), and an anonymous one does (seen live: `x-ratelimit-remaining` fell on a 304). 60 requests an hour per address anonymously, 5000 with a token |
| `homebrew-api` | `https://formulae.brew.sh/api` | `/*.jws.json`, `/formula.json`, `/cask.json`, `/internal/*.json`, `/formula/*.json`, `/cask/*.json` | mutable `5m`, revalidated with the `ETag`, served as upstream sent it (the `.jws.json` files are signed). Group: the first segment | brew 7.0.19's source (checked 2026-12-04): `Homebrew::API.fetch_json_api_file` and `cmd/update.sh` fetch `<HOMEBREW_API_DOMAIN>/internal/packages.<bottle tag>.jws.json` and nothing else, with curl's `--compressed` and `--etag-compare` (brew 4.6 fetched `formula`, `cask`, `formula_tap_migrations` and `cask_tap_migrations`, each `.jws.json`); brew checks each file's JWS signature against the key it ships. formulae.brew.sh's API docs name `formula.json`, `cask.json`, `formula/<name>.json`, `cask/<token>.json` and the analytics files (not served). Answers (seen live): `Cache-Control: max-age=600`, a weak `ETag`, gzip with `Vary: Accept-Encoding`. Bottles are not here: see *Homebrew* |

**GitHub releases.** GitHub's REST API gives each release asset a `digest`, `sha256:<hex>`
(GitHub's release-asset docs list it as a required field, a string or `null`; the changelog of
2025-06-03 announced it; assets uploaded before then answer `null`, seen live on a 2024 release
and a 2019 one). A cache with `github_api` (the `github-releases` preset's default) verifies a
tagged asset, `/<owner>/<repo>/releases/download/<tag>/<asset>`, against it:

- *Planned from the release's JSON* (`Class::Dependent`). The JSON, `GET
  <github_api>/repos/<owner>/<repo>/releases/tags/<tag>`, is a document of the same cache, kept
  under `/-/api/repos/<owner>/<repo>/releases/tags/<tag>` (no GitHub owner name starts with `-`,
  so no asset path is one; served to a client asking for it too, and outside `paths`), mutable for
  `github_api_ttl` (`1h`) and revalidated with its `ETag`. It is asked always the same way
  (`Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`), since GitHub's
  answers vary by `Accept`. The asset's plan is the preset's immutable one with the digest of
  the asset of that name (decoded from the path) as its expected digest: a body that does not
  match is never stored and reaches the client aborted. An asset the JSON lists with `null`, or
  does not list, or a JSON that cannot be read, leaves the plan unverified, as before. One JSON
  serves every asset of the release, so a release costs one API request however many of its
  assets are fetched.
- *Why dependent, not a checksum document.* A checksum document is read only when the object is
  fetched, and an immutable entry is never fetched again, so it could verify the first download
  but never notice a replaced asset. A dependent plan is made on every request, hits included,
  from the JSON the cache holds, and the core fetches again an immutable entry whose digest
  differs from the plan's. The cost is reading the cached JSON on each hit (a few kilobytes to a
  few hundred for a release with hundreds of assets, parsed on the blocking pool); the API is
  asked only when the JSON is past its TTL.
- *A replaced asset.* An asset can be deleted and uploaded again under its name with other
  bytes. Its stored copy is checked when the release's JSON is revalidated, not on every hit: once
  the JSON is past its TTL, the next request for any of its assets revalidates it (a 304 when
  nothing changed), and an asset whose digest moved is fetched again, verified against the new
  one. Rechecking on every hit would cost an API request per download, against a rate limit; the
  TTL bounds how long a replaced asset is served (an hour by default). `download_count` is part of
  the JSON, so a release still being downloaded changes its `ETag` and is answered 200 rather
  than 304 on revalidation: one request per release per TTL either way.
- *Out of reach.* When the JSON cannot be had (the API refuses or rate-limits the cache, fails
  with nothing cached, or does not have the tag), the asset is served unverified
  (`Protocol::unresolved`), as it was before the JSON, since its download host is another
  service. A 401 or 403 from the API is remembered for the negative TTL (`upstream_refused`), so a
  hot asset does not ask the API on every request while it is refused; a 403 that is its rate limit
  (`x-ratelimit-remaining: 0`, or a `Retry-After`) holds the API's origin until the reset instead
  (see *Upstreams that ask the cache to slow down*), which downloads, on another host, ignore. A
  stale JSON is served when the API fails (5xx, unreachable), as any mutable document is.
- *The token.* GitHub allows 60 API requests an hour per address anonymously and 5000 with a
  token, and a 304 is free only with an `Authorization` header. The cache's `fetch.headers`
  (`authorization_file` naming a file that holds `Bearer <token>`; a fine-grained token with no
  permissions reads public repositories) go to `github_api` alone
  (`Protocol::upstream_credentials`), never to github.com or the asset storage host. No client
  credential goes upstream (R22).
- *Not verified:* `latest/download/<asset>` (the release `latest` names may move between the
  JSON and the download), a tag holding a `/` (its JSON's path would need an encoded `/`, which
  the normal form refuses), and the bytes of an asset whose digest is `null`.

**The GitHub API.** The `github-api` preset caches the REST API's release and tag listings, what
tools that install from GitHub releases read: mise (`/repos/<o>/<r>/releases?per_page=100`
following `Link`, `/tags?per_page=100`, `/releases/latest`, `/releases/tags/<tag>`), ubi and
eget (`/releases/latest`, `/releases/tags/<tag>`, `/releases?page=`), gh (`gh release view`,
`gh release download`: `/releases/tags/<tag>` and `/releases/latest`), aqua (`/releases/tags/<tag>`
for an asset's digest). Each is mutable for `5m` and revalidated with its `ETag`, with the
cache's one token, so a fleet shares one rate limit and a 304 costs none of it. A listing's
`Link` is pointed at the cache (`rewrite_links`), so a client walks its pages through it; its
body is left as upstream sent it, so the URLs inside (`url`, `assets[].url`,
`browser_download_url`) still name GitHub. No other API path is served (404 without asking
upstream): no repository, user or search endpoints, no GraphQL, no asset downloads by id.

On the test VMs (anonymous, `tests/e2e/github.sh`): three real assets cold took 6.0 s and 8
upstream requests (two release JSONs, one per release, and a redirect and a download per
asset), each matching its release's digest or, for a 2019 asset, stored unverified; warm, 0.3 s
and none. 16 parallel cold downloads of an 18 MB asset made one request to github.com and one to
the storage host. mise (`ls-remote` and `install` of ripgrep) through both caches asked
api.github.com three times cold and not at all warm; past the listings' TTL the release documents
were answered 200 (their download counts had moved) and `/tags` 304.

Client settings, checked against each tool's source on 2026-11-30:

| Tool | Setting | Notes |
|---|---|---|
| mise | `MISE_URL_REPLACEMENTS='{"https://api.github.com/":"https://<cache>/","regex:^https://github\\.com/([^/]+/[^/]+/releases/download/)":"https://<releases cache>/$1"}'` (or `[settings.url_replacements]`) | mise's docs give exactly this pair of rules. Rerouting the API stops mise using mise-versions for GitHub metadata. mise also asks `/repos/<o>/<r>/attestations/sha256:<hex>` (on the test VMs, installing ripgrep), and for some tools `/repos/<o>/<r>` and `/repos/<o>/<r>/commits/<tag>`, which the cache answers 404; the install goes on |
| ubi | `UBI_API_BASE_URL=https://<cache>` (`--api-base-url`) | its asset downloads use the asset's API `url` from the JSON, which still names api.github.com |
| gh | `GH_HOST=<cache host>` treats it as GitHub Enterprise Server: REST at `https://<host>/api/v3/` (serve the cache there with `path_prefix = "/api/v3"`), GraphQL at `https://<host>/api/graphql`, which the cache does not serve | HTTPS only; `gh release list` uses GraphQL and fails; `gh release download` downloads by the asset's API URL |
| eget, aqua | none: `https://api.github.com` is written into their code | aqua downloads public assets from `github.com/.../releases/download/...` directly, also written in |
| Renovate | none useful: its `github-releases` and `github-tags` datasources read GraphQL | |
| GitHub Actions (setup-* actions using `GITHUB_API_URL`) | none: `GITHUB_*` variables cannot be overwritten in a workflow (GitHub's variables reference) | an action that takes an API URL input can be given the cache |

A deployment with only one of the two caches gives mise its rule alone:
`MISE_URL_REPLACEMENTS='{"regex:^https://github\\.com/([^/]+/[^/]+/releases/download/)":"https://<releases cache>/$1"}'`
for `github-releases`, `MISE_URL_REPLACEMENTS='{"https://api.github.com/":"https://<cache>/"}'` for
`github-api`.

**Choices.** POST and PUT are 405 (the read-only surface, R43): the method is what is refused,
not the request's form, and it is the status the OCI cache answers pushes with. The query is kept in the key by default, since keying is never wrong
and stripping can be. An empty query (`?` alone) is no query. `paths` is required rather than
defaulting to everything, so a cache states what it serves. Patterns are globs, not regular
expressions (no new dependency, no pathological matching), with `{sha}` for the one shape globs
cannot write; prefixes are written `/prefix/**`. Matching backtracks, which is fine for patterns
from configuration.

## npm

`cachedaddy-proto-npm`, `type = "npm"`: a read-only pull-through cache of an npm registry
(registry.npmjs.org by default, or any registry with its API), R3. Pure configuration and
classification; the core does revalidation, stale on failure, coalescing and negative caching.
[examples/npm.toml](examples/npm.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://registry.npmjs.org` | the registry's base URL (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `metadata_ttl` | `30m` | how long packuments, version documents, dist-tags, the signing keys and attestations are fresh before they are revalidated |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `online` | `pass-through` | audit, search and ping: `pass-through` forwards them uncached, `refuse` answers 404 without asking upstream |

A private registry's token goes in the core's `fetch.headers` (`authorization = "Bearer ..."`,
or `Basic` for registries that take it), a `Secret` sent only to the upstream's own origin; the
core strips `authorization` from a protocol's own fields, so a plugin key could not send it.
Anyone the cache admits reads what the token can: such a cache wants an `allow` list or auth.

A run of slashes in a request path counts as one (`//pnpm` is `/pnpm`, as a registry URL with a
trailing slash makes clients send): the key and the upstream URL use the single-slash path.

**Requests.** Names are what validate-npm-package-name accepts (legacy capitals and `~'!()*`
included), at most 214 characters, never starting with `.` or `_` (CouchDB's own paths). A
scoped name's `/` may be plain or encoded (`/@types/node`, `/@types%2fnode`, `%2F`): npm writes
`%2f` (npm-package-arg's `escapedName`), pnpm and Verdaccio `%2F`, Yarn 2+ `%2f`; all are one
entry. The same holds below `/-/package/` and in an attestations path, where npm sends
`@scope%2fname@1.0.0` and pnpm 12 `@scope/name@1.0.0` (seen on the test VMs). An encoded `/` anywhere else, `%00`, `\` or a bad escape is 400; anything else that is
not a package path is 404.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET /<name>`, `Accept` naming `application/vnd.npm.install-v1+json` (q > 0) | mutable, rewritten | `/<name>#install-v1` | `/<escaped name>`, npm's own `Accept` (`…install-v1+json; q=1.0, application/json; q=0.8, */*`) |
| `GET /<name>`, any other `Accept` (Yarn 2+ sends none) | mutable, rewritten | `/<name>` | `/<escaped name>`, `Accept: application/json` |
| `HEAD /<name>` | as GET, but any `Accept` that allows the abbreviated form (none, `*/*`, `application/*`) gets it | | |
| `GET /<name>/<version or tag>` | mutable, rewritten | `/<name>/<version>` | `/<escaped name>/<version>` |
| `GET /<name>/-/<file>` (more segments allowed, as some registries put the scope there) | immutable | `/<name>/-/<file>` | the same path, the scope's `/` plain, as `dist.tarball` writes it |
| `GET /-/package/<name>/dist-tags` | mutable | `/-/package/<name>/dist-tags` | `/-/package/<escaped name>/dist-tags` |
| `GET /-/npm/v1/keys`, `GET /-/npm/v1/attestations/<name>@<version>` | mutable | the path, scope decoded | the path, scope `%2f` |
| `POST /-/npm/v1/security/advisories/bulk`, `…/audits/quick`, `…/audits`; `GET /-/v1/search`, `GET /-/ping` | pass-through (or 404 with `online = "refuse"`) | | the path and query, with the client's `Accept`, `Content-Type` and `Content-Encoding` (npm gzips audit bodies) |
| `PUT`/`POST` anything else (publish, login, `dist-tag add`, deprecate, unpublish's `PUT`) | 405 with `Allow: GET, HEAD` and `{"error": "unsupported: this npm cache is read-only: ..."}`, never asked upstream (R43) | | |
| any other `/-/` path (whoami, tokens, orgs, teams, hooks, `/-/all`) | 404, never asked upstream | | |

Writes are 405 rather than 400 for npm's own sake. npm-registry-fetch prints a failed request as
`<status> <reason> - <METHOD> <url>`, then ` - <error>` when the body is JSON with an `error` (or
`message`), and nothing of a plain-text body, so a refused `npm publish` reads `405 Method Not
Allowed - PUT https://npm.cache.example.org/<name> - unsupported: this npm cache is read-only: ...`.
A 400 misled: npm-profile's legacy login turns an `E400` from `PUT /-/user/org.couchdb.user:<name>`
into `There is no user with the username "<name>"`; its web login takes any 4xx as "not
supported" and falls back to that `PUT`. Only the 405 is worded as JSON; other errors keep the
core's text.

The two packument forms are two entries because they are two documents at one URL; each is
served with `Vary: Accept` (as the registry does), so a client's HTTP cache (npm's
make-fetch-happen) keeps them apart and `npm view` after an install still sees the full
document. Which form a client asks for: pnpm, Yarn and bun the abbreviated one; npm 11 the full
one as it resolves (Arborist's `#fetchManifest` passes `fullMetadata: true` to pacote, so
typescript costs it 16 MB plain, 2 MB gzipped, against 8.8 MB and 1.7 MB) and the abbreviated
one only to fill in a lockfile entry that lacks metadata. A cache that npm 11 filled so holds
no abbreviated packument: the first request for one is a first fetch, not a refetch. That was
the "fresh packument fetched again" seen on the test VMs (2026-11-29): a `curl` asking for
typescript's abbreviated form after npm had cached only the full one. Each access line names
the entry it is about (`key`) and when it was fetched (`fetched_at_ms`), and a miss that
replaced a stale entry when that one was (`stale_fetched_at_ms`; absent for a first fetch), so
the two cases read apart. Package paths take no query. The stats group is the package name.

**Rewrite.** Packuments' `versions.*.dist.tarball` and a version document's `dist.tarball` are
the only strings changed; every other byte (layout, key order, `integrity`, `shasum`,
`signatures`) stays as upstream sent it. A URL is rewritten to `base_url` plus its path below the
upstream when it is on the upstream (same host without case, the scheme's default port written
or not, `http` or `https`, under the upstream's path), has no query or fragment, and its path
below is a tarball path (`/<name>/-/...`). Anything else (a tarball on another host or in
another layout) is left alone and the client fetches it from where it points. The registry's
signatures sign `<name>@<version>:<integrity>`, not the URL, so `npm audit signatures` still
verifies; attestations are fetched by npm from the configured registry, so their URLs need no
rewrite. A document that is not JSON (or nests deeper than 128) is answered 502.

**Integrity.** npm publishes SHA-512 (`dist.integrity`) and SHA-1 (`dist.shasum`), never SHA-256,
and a tarball request names neither unless the client is pacote: npm 7 and later send the
integrity they have from the packument or the lockfile as `pacote-integrity` (an SRI, pacote's
`remote.js`), and the cache verifies the tarball against it (`request_checksums`) before storing
it. npm 6 (pacote 9) sends none, nor do Yarn 1, Yarn 2+, pnpm and bun (none of their sources
names it). For those, a tarball miss reads its package's packument from the cache
(`checksum_documents`, read when stored: the abbreviated one, else the full one, through the
alias the request came by, fresh or stale, or being fetched for a client already) and verifies
the tarball against
`versions.<version>.dist.integrity`, or `dist.shasum` for a version older than integrity; the
version is the file name's (`<name>-<version>.tgz`), and only when that version's `dist.tarball`
is the file asked for. The packument is scanned once without being built (every other member
skipped as it is read), within its size of the memory cap: typescript's 8.8 MB abbreviated one
costs one pass, on a miss only. It is never fetched for this (the owner's decision, 2026-11-30): an install without a lockfile has
the packument cached by then, while one from a lockfile asks for none first (Yarn 1 and bun ask
for none at all; pnpm 12's frozen install sends its `HEAD /<name>` per package seconds after the
tarballs), and fetching one per tarball would cost the registry more than the tarball (on the
test VMs packuments were most of a cold install's bytes). Such a tarball is checked by length,
as before, and every client verifies the `integrity` itself. On the test VMs (the e2e project,
an empty cache each run): pnpm, Yarn 1 and bun without a lockfile had every tarball verified
from its packument (290, 341 and 290), with the same server CPU as without the check (16.5 s
against 16.1 s for pnpm); npm sent `pacote-integrity` for all 289; from a lockfile, Yarn 1 and
bun had none verified and pnpm 58 of 294. A published version's integrity never changes (the registry never lets a
name and version be published twice), so a stale packument names it as well as a fresh one.

**Compression.** Packuments, version documents, dist-tags, the signing keys and attestations
are compressible (`compressible`: every mutable plan); tarballs never are. The registry answers
in the coding it picks from `zstd, br, gzip`; npm, which accepts only `gzip,deflate`, gets gzip,
stored or derived, and pnpm 12, which accepts zstd, gets zstd (see *The fetcher*, *Compression*). What it costs npm, measured on the test VMs (a 40 Gbit/s link between them; 10 warm runs each,
interleaved with the same build serving packuments plain): a warm `npm install` without a
lockfile (365 packages, an empty client cache) took a median of 10.6 s (9.8 to 11.7) against
9.4 s (8.5 to 10.5), because npm spent 1.9 s more CPU inflating 435 MB of gzip (11.2 s against
9.4 s of user time); the server spent less (0.41 s against 0.68 s of CPU, and no decoding in its
profile: it serves the stored gzip variant as it is). The coded answers moved 111 MB instead of
435 MB, so below about 1.4 Gbit/s between client and cache they are the faster ones as well, and
`npm ci` from a lockfile, which asks for no packument, took 3.4 s either way.

**Clients**, with only the registry URL set:

| Client | Setting |
|---|---|
| npm | `npm config set registry https://npm.cache.example.org/`, or `registry=` in `.npmrc`, or `npm_config_registry`. Lockfiles made against registry.npmjs.org install unchanged: npm's `replace-registry-host` (default `npmjs`) points their `resolved` URLs at the configured registry |
| pnpm | `registry=` in `.npmrc` (pnpm's settings docs: only auth, registry, TLS and proxy settings are read from `.npmrc`); its lockfile records no URL for registry packages |
| Yarn 1 | `yarn config set registry https://npm.cache.example.org/`, or `registry "..."` in `.yarnrc` |
| Yarn 2+ | `npmRegistryServer: "https://npm.cache.example.org"` in `.yarnrc.yml` (or `YARN_NPM_REGISTRY_SERVER`); a plain `http` cache also needs its host in `unsafeHttpWhitelist` |
| bun | `[install] registry = "https://npm.cache.example.org/"` in `bunfig.toml`; its lockfile then records each tarball's URL, where it writes `""` for the default registry |
| corepack | `COREPACK_NPM_REGISTRY` (not tested) |

**Checked** on 2026-11-29: the registry API docs (`GET /{package}`, `/{package}/{version}`,
`/-/v1/search`; tarballs at `<name>/-/<name>-<version>.tgz`); the package metadata docs (the
abbreviated form by `Accept: application/vnd.npm.install-v1+json`, full without; `dist.integrity`
SRI, `dist.shasum` SHA-1); npm's audit docs (`POST /-/npm/v1/security/advisories/bulk`,
`/-/npm/v1/keys`) and config docs (`registry`, `replace-registry-host`); npm-package-arg
(`escapedName` replaces the scope's `/` with `%2f`); pacote (`corgiDoc` and `fullDoc` Accept
values, `pacote-integrity` on tarballs, attestations fetched from the configured registry's host);
npm's own source for dist-tags (`/-/package/<escaped>/dist-tags`), ping, search and whoami;
npm-registry-fetch (`content-encoding: gzip` bodies, its headers); pnpm 12 (the corgi `Accept`,
`%2F`), Yarn 2+ (no `Accept`, `If-None-Match` and `If-Modified-Since` from its metadata cache,
tarballs at `/@scope%2fname/-/...` with a plain-`/` retry) and Verdaccio (two-minute default
`maxage`; issues 438, 2905, 3366, 6115); registry.npmjs.org answers packuments with
`Vary: accept-encoding, accept`, an ETag and `Cache-Control: public, max-age=300`. pnpm 12's
`HEAD /<name>` with `Accept: */*` and its attestation reads on every frozen install were seen on
the test VMs (`tests/e2e/npm.sh`).

## PyPI

`cachedaddy-proto-pypi`, `type = "pypi"`: a pull-through cache of one Python package index that
speaks the simple repository API, pypi.org by default (R4). Another index (the PyTorch or NVIDIA
index, devpi, a private one) is another cache; any number run side by side.

**One cache per index.** A host that serves several indexes is several caches, one per index,
each under its own prefix: download.pytorch.org serves one simple index per variant below
`/whl/<variant>/` (`cpu`, `cu128`, ...), each with its own page for the same project name
(`torch` lists different wheels in each), so one cache spanning them could not tell which index
a client means by `/simple/torch/`. Two of them on one host:

```toml
[[cache]]
name = "pytorch-cpu"
type = "pypi"
hosts = ["cache.example.org"]
path_prefix = "/pytorch/cpu"
upstream = "https://download.pytorch.org/whl/cpu/"
file_hosts = ["download-r2.pytorch.org"]

[[cache]]
name = "pytorch-cu128"
type = "pypi"
hosts = ["cache.example.org"]
path_prefix = "/pytorch/cu128"
upstream = "https://download.pytorch.org/whl/cu128/"
file_hosts = ["download-r2.pytorch.org"]
```

A client then names `https://cache.example.org/pytorch/cu128/simple` as its index.

**Layout.** Below the cache's prefix, a client's index URL is `<cache>/simple`, or
`<cache><path>` for each of `index_paths`:

| Path | What | Class |
|---|---|---|
| `/simple/` | the project list | mutable, `project_list_ttl` (`1d`), rewritten; or 404 with `project_list = "refuse"` |
| `/simple/<project>/` | a project page, HTML or JSON | mutable, `ttl` (`10m`), rewritten |
| `/files/<scheme>/<host>/<sha256>/<metadata sha256>/<path>` | a file a page links | immutable, verified against the first digest |
| the same with `.metadata` appended | its core metadata (PEP 658, 714) | immutable, verified against the second |
| the same with `.asc` appended | its signature (`data-gpg-sig`) | immutable |

Anything else is 404, a method other than GET or HEAD 405 (twine reports it as an HTTP error, as it does pypi.org's own 405 for a wrong upload URL). A digest the page did not publish
(no `#sha256=`, `data-core-metadata="true"`) is `-`, and that object is stored unverified.

**Index paths.** `/simple` is the default of `index_paths`. A cache that replaces a proxy which
served its index elsewhere (some serve it at `/index/<project>/`) lists both,
`index_paths = ["/simple", "/index"]`: clients set by an environment variable move to the new
URL, but uv.lock, pip.conf and requirements files with `--index-url` recorded the old one. Each
path serves the whole API the same way: the project list, project pages in HTML and JSON, and
negotiation. A project page's key names no path (`/simple/<name>/#html`, whichever path asked),
so the paths share one entry and one upstream fetch per project and serialisation; its links name
only `/files/`, the same under every path. The project list's links name the path the client
used (`<base><path>/<project>/`), so it is one entry per path (`/simple/#html#path=/index`; the
default path's key has no suffix). A release-time lookup asks for a JSON page through the first
path. Each path is absolute, of plain segments (letters, digits, `-._~+`), kept without a trailing
`/`; one repeated, inside another, or inside `/files` is refused, naming `index_paths`.

**Project pages.** The name is put in normal form (PEP 503: lowercase, runs of `-`, `_` and `.`
one `-`; an invalid name is 404), so `/simple/Foo_Bar` and `/simple/foo-bar/` are one object,
fetched as `<upstream>/foo-bar/`; no redirect. The serialisation is negotiated from `Accept`
(PEP 691), or from a `format` query parameter, which takes precedence. JSON only when the
client prefers it strictly; a tie, no `Accept` or nothing acceptable is HTML, as pypi.org
answers. Each serialisation is its own entry (`/simple/<name>/#json`, `#html`), fetched with its
own `Accept`: `text/html, application/vnd.pypi.simple.v1+html;q=0.1` (pip before 22.2 takes only
`text/html`), and for JSON pip's header, which falls back to HTML for indexes that serve only HTML
(the PyTorch and NVIDIA ones): the client then gets HTML with its type. The served page keeps
upstream's `Content-Type` and gets `Vary: Accept`.

**Rewrite.** Only the `href` of each `<a>` (HTML) and the `url` of each file (JSON) change; every
other byte is upstream's, so `#sha256=` fragments, `data-requires-python`, `data-yanked`,
`data-dist-info-metadata`, `data-core-metadata`, `data-upload-time`, their JSON equivalents,
`upload-time`, `size`, `versions`, `project-status` and keys added later pass through. A link is
resolved against the page's first `<base href>`, else the page's upstream URL (RFC 3986), as pip,
uv and Poetry resolve it. On a project page, a link to the index's own origin or to a
`file_hosts` host over HTTPS becomes a `/files/` URL at the request's `base_url` (the alias the
client used), carrying the file's sha256 (the fragment's, or JSON `hashes.sha256`) and its
metadata's (`data-core-metadata`, else `data-dist-info-metadata`; JSON `core-metadata`, else
`dist-info-metadata` or pypi.org's `data-dist-info-metadata`); the fragment is kept. A link to any
other host, or one the cache would refuse to fetch, is left pointing at upstream, made absolute.
On the project list, links below the index root become `<base><path>/...`, `<path>` the index
path the client asked under (`/simple` by default). The HTML side is a
small tokenizer (comments and `<script>` skipped, HTML's quoting and character references), the
JSON side a scanner that parses only each file's few values: both linear, neither builds a tree.

**Files.** The upstream URL is read back from the path: the origin must be the index's own or a
`file_hosts` entry over HTTPS, else 404; dot segments, encoded `/`, `\` or NUL are 400. pip
quotes each path segment of a link before fetching it, so a port's `:` arrives as `%3A`; it is
read as `:`, and the key is the request in one spelling (authority and digests lowercase), so
the URL pip sends and the one uv sends are one object. Stats group: the project, from the
filename.

**Settings.**

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://pypi.org/simple` | the index root (`http` or `https`; credentials go in `fetch.headers`, sent only to its origin) |
| `file_hosts` | `["files.pythonhosted.org"]` for pypi.org, else `[]` | hosts files are fetched from besides the index's own origin, HTTPS, exact names with an optional port |
| `index_paths` | `["/simple"]` | the paths below the prefix that each serve the simple API (see *Index paths*) |
| `ttl` | `10m` | project pages |
| `project_list` | `cache` | `cache` or `refuse` |
| `project_list_ttl` | `1d` | the project list |
| `negative_ttl` | `1m` | an upstream 404 (a project one index lacks is asked of every index a client names) |

[examples/pypi.toml](examples/pypi.toml) runs pypi.org (also at `/index`), the PyTorch CPU and
CUDA 12.8 indexes, and NVIDIA's.

**Clients**, with only the index URL set (`https://cache.example.org/pypi/simple`):

| Client | Setting |
|---|---|
| pip | `PIP_INDEX_URL=<url>` or `--index-url <url>`; over plain HTTP also `PIP_TRUSTED_HOST=<host>`. A second cache as `PIP_EXTRA_INDEX_URL` / `--extra-index-url` |
| uv | `UV_DEFAULT_INDEX=<url>` (or the older `UV_INDEX_URL`), `--default-index`, or `[[tool.uv.index]]` with `url = "<url>"` and `default = true`; `uv.lock` then records the cache's file URLs |
| poetry | `poetry source add --priority=primary <name> <url>` (`[[tool.poetry.source]]`, `priority = "primary"`), which leaves pypi.org out |
| pipx | `PIP_INDEX_URL=<url>` (it runs pip), or `pipx install --index-url <url>` |

**Compression.** Pages (project pages and the project list, HTML or JSON) are compressible; files
and their `.metadata` never are, since the client checks them against the page's digest. pip
gets gzip (or zstd on Python 3.14), uv zstd.

**Choices.** The project list (about 49 MB of HTML, 47 MB of JSON on pypi.org) is cached for a day
rather than refused or passed through: no installer reads it, but `poetry search` does, and
passing it through would leave its links naming upstream or, with a path prefix, the wrong path.
Rewriting it reserves three times its size from the memory cap for a few seconds (on the test
VMs, 3.2 s cold and 60 ms warm, 79 MB rewritten). Files with no published sha256 are still
immutable: PyPI forbids re-uploading a filename, and other indexes are trusted to the same rule.
The JSON API (`/pypi/<project>/json`) is not served: no installer needs it with a simple index.
A page keeps pypi.org's `X-PyPI-Last-Serial` (`kept_headers`), and a revalidation answered with a
lower serial than the cached page's is refused (`older`): a CDN node can lag behind the one asked
before; devpi refuses such a page the same way, as a "serial mismatch" upstream error.
The cached page is served as a stale copy and not renewed, so the next request asks again. Only a
page and an answer that both carry a serial are compared: devpi counts a missing serial as -1
and so refuses an answer without one, which would freeze the cache on an index that stopped
sending it.

**Checked** on 2026-11-29 against the simple repository API specification (PEP 503, 592, 629,
658, 691, 700, 714, 740, 792), pypi.org's answers (headers and pages), the PyTorch and NVIDIA
indexes' pages, and the request code of pip, uv and Poetry; proxpi's, devpi's and bandersnatch's
handling and issue trackers, and warehouse's negotiation, were read for their quirks.

## Maven

`cachedaddy-proto-maven`, `type = "maven"`: a read-only pull-through cache of one repository in
the Maven 2 layout, Maven Central (`https://repo.maven.apache.org/maven2`) by default (R5).
Another repository (the Gradle plugin portal, Google's, JitPack, a vendor's, a SNAPSHOT
repository) is another cache, under its own path prefix; any number run side by side. A cache
never asks a second repository for what the first lacks (R17): build tools list their
repositories and ask each in turn themselves. [examples/maven.toml](examples/maven.toml) runs
Central, the plugin portal, Google's repository and a SNAPSHOT repository.

**Layout.** An artefact is `<groupId as directories>/<artifactId>/<baseVersion>/<artifactId>-<version>[-<classifier>].<extension>`;
checksum files (`.md5`, `.sha1`, `.sha256`, `.sha512`) and signatures (`.asc`, and their
checksums) sit beside the file they are of.

| Path | Class |
|---|---|
| a file of a release version (jar, pom, `.module`, aar, `-sources.jar`, `-javadoc.jar`, any classifier and extension), its checksums and signature | immutable |
| a file of a SNAPSHOT version (a base version ending in `SNAPSHOT`, any case, as Maven's `ArtifactUtils.isSnapshot`; the file `<artifactId>-<base>SNAPSHOT...` or `<artifactId>-<base><yyyyMMdd.HHmmss>-<build>...`), its checksums and signature | mutable, `snapshot_ttl` (`10m`) |
| `maven-metadata.xml` at the group level (plugin prefixes), the artifact level (versions) and a SNAPSHOT's version level, and its checksums | mutable, `metadata_ttl` (`10m`) |
| `archetype-catalog.xml` and `.meta/prefixes.txt` (Maven Resolver's prefix filter) at the root, and their checksums | mutable, `metadata_ttl` |
| anything else: a file that is not its directory's artefact, a directory listing, the Nexus index | 404 without asking upstream (`layout = "strict"`), or mutable `metadata_ttl` (`layout = "permissive"`) |

GET and HEAD only; `PUT` (`mvn deploy`) and `POST` are 405 (R43). With `versions = "release"`
a SNAPSHOT's files and version-level metadata are 404 without asking upstream, and with
`"snapshot"` a release's files, as Nexus's version policy does. The query is left out of the key
and of the upstream request: no client sends one and no repository's file depends on one. A path
is decoded once (`%2B` and `+` are one file) and sent upstream with each segment encoded where
RFC 3986 requires it; a `.` or `..` segment, an empty one, an encoded `/`, `\` or NUL, a raw `\`
or an escape that is not UTF-8 is 400. The stats group is `<groupId>:<artifactId>`.

**Checksums and verification.** Every file is stored and served as upstream sent it, checksum
files and signatures included (R21). Central answers every file with `x-checksum-sha1` and
`x-checksum-md5`; Artifactory adds `x-checksum-sha256`; Nexus 2 names the SHA-1 in its `ETag`
(`{SHA1{...}}`). These fields are stored with the entry and replayed (`x-checksum-sha1`, `-md5`,
`-sha256`, `-sha512`, and Google Cloud Storage's `x-goog-meta-checksum-sha1` and `-md5`); the
`ETag` the core replays anyway. Maven Resolver's "smart checksums" (on by default) check a
download against `x-checksum-sha1`/`-md5` or the Nexus `ETag` and then skip fetching the `.sha1`
file; Gradle reads `x-checksum-sha1` (or the Nexus `ETag`) before fetching `.sha1` to match a
file it already has. An artefact is verified against every digest the repository gives for it:
its answer's `x-checksum-sha1` (Central sends it with every file), `-sha256` (Artifactory) and
`-sha512` (`Protocol::answer_checksums`, each only if it reads as a digest of its own algorithm),
and a release artefact also against the first of its `checksum_files` (on Maven Central by
default `.sha512`, elsewhere none unless set) the repository has, fetched through the cache beside it on a miss (`Protocol::checksum_documents`,
fetched: see *The fetcher*, *Checksum documents*; a file holding the hex alone, `sha256sum`'s
`<hex>  <file>` or BSD's `SHA256 (<file>) = <hex>`, counting only in the algorithm of its
extension). The file is so the entry a client asking for it next gets, and a missing one (a 404)
is remembered for `negative_ttl` and never fails the artefact. A mismatch is stored nowhere and
every client gets an aborted body. MD5 is not checked. Central's requirements make `.md5` and
`.sha1` mandatory and `.sha256` and `.sha512` optional; many artefacts published lately have
both (guava 33.5.0, jackson-core 2.20.1, JUnit 6.0.0, micrometer 1.16.0), others neither
(spring-boot 4.0.0, maven-core 4.0.0-rc-5, guava 33.3.1), and Central names neither in its
answers' fields. So on Central `.sha512`, the strongest, is fetched by default, and on an
artefact without one costs a 404 (one request, remembered). Another repository checks none
(the owner's decision, 2026-11-30) unless its cache sets `checksum_files`, since a repository's checksum files need not match its
own files: the Gradle plugin portal serves plugin marker POMs it makes itself (Spring Boot's
`org.springframework.boot.gradle.plugin-4.0.10.pom`, 682 bytes, its `.sha1` matching) but answers
their `.sha256` and `.sha512` with a 303 to Central's, which are of the different POM Central
holds under that name; checked against it, every Gradle build applying the plugin failed (seen
on the test VMs). Google's repository publishes `.sha256` for every file: `["sha256"]`. A SNAPSHOT's files are not checked against their
files: a repository may replace them between the artefact's fetch and its checksum file's, each
fresh for its own TTL, and the artefact would fail against an older file. On the test VMs
(`tests/e2e/maven.sh`), Apache's Maven 3.9.12 resolving a Spring Boot application (865 files)
through the cache made 875 requests and asked for no `.sha1`; Ubuntu's `maven` package of the
same version, which ships without Maven Resolver's HTTP transporter and falls back to Wagon (it
reads no checksum fields), made 1750, a `.sha1` for every file. Gradle 9.8 asked for no `.sha1`
either: it sent `HEAD`s for the files it already had from the plugin portal and took the
replayed `x-checksum-sha1` for them. Neither asks for a `.sha256` or `.sha512` (Maven 3.9.12 and
Gradle 9.8.2 through the cache, 2026-11-30), so the cache's own check is the only one against
them. Its cost on the same resolve, on an empty cache each time (three runs each, alternating):
a median of 21.8 s (20.2 to 22.0) with Central's default `.sha512` fetched beside each
artefact, against 18.7 s (18.2 to 19.2) with `checksum_files = []`, and 1740 upstream requests
against 875; warm, none either way. Sixteen parallel cold resolves still fetched each object
and each `.sha512` once.

**Metadata checksums.** `maven-metadata.xml` and its `.sha1` are two entries, each fresh for
`metadata_ttl`, so across an upstream change a client can get the new metadata with the old
`.sha1` for up to one TTL. The replayed `x-checksum-sha1` always matches the metadata it comes
with, so Maven, which reads it first, does not ask for the `.sha1` at all.

**Settings.**

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://repo.maven.apache.org/maven2` | the repository's root (`http` or `https`; credentials go in `fetch.headers`, sent only to its origin), or a list of mirrors of that one repository, tried in order on a connect error, a timeout or a 5xx |
| `metadata_ttl` | `10m` | `maven-metadata.xml`, its checksums, the root's catalog and prefix file |
| `snapshot_ttl` | `10m` | a SNAPSHOT version's files |
| `negative_ttl` | `2m` | an upstream 404 or 410; the core's `fetch.negative_ttl` overrides it |
| `versions` | `mixed` | `mixed`, `release` or `snapshot` |
| `layout` | `strict` | `strict` or `permissive` |
| `checksum_files` | `["sha512"]` on Maven Central (every upstream `repo.maven.apache.org/maven2` or `repo1.maven.org/maven2`), else `[]` | the checksum files (`sha512`, `sha256`, `sha1`) a release artefact is verified against, tried in order on its miss, the first the repository has counting; `[]` for none. Google's repository publishes `.sha256` alone: `["sha256"]` |

A repository that redirects (the plugin portal answers with 303 to `plugins-artifacts.gradle.org`
or to Central; `maven.google.com` with 301 to `dl.google.com`) needs those hosts in
`fetch.redirect_hosts`; the result is kept under the cache's own URL.

**Clients**, with only the repository URL changed (`https://cache.example.org/maven2`):

| Client | Setting |
|---|---|
| Maven | a `<mirror>` in `~/.m2/settings.xml`: `<mirrorOf>central</mirrorOf>` for Central alone, `*` for every repository a build names, `<url>` the cache |
| Gradle | `repositories { maven { url = uri("<url>") } }` in the build (or once in `settings.gradle(.kts)`'s `dependencyResolutionManagement`); plugins through `pluginManagement { repositories { maven { url = uri("<plugin portal cache>") } } }` in `settings.gradle(.kts)`. A plain `http` cache also needs `isAllowInsecureProtocol = true` |
| sbt | `~/.sbt/repositories` with `[repositories]`, `local`, `cache: <url>`, and `-Dsbt.override.build.repos=true` so builds' own resolvers are ignored (not tested) |
| coursier | `COURSIER_REPOSITORIES="ivy2Local\|<url>"` (`\|`-separated, the `-r` syntax; not tested) |

The mirror, in `settings.xml`'s `<mirrors>`:

```xml
<mirror>
  <id>cache</id>
  <mirrorOf>central</mirrorOf>
  <url>https://cache.example.org/maven2</url>
</mirror>
```

**Choices.** One repository per cache, rather than one cache answering for several under
sub-paths: the core's router already gives every cache its prefix, and a cache that tried a
second repository on a 404 would fall back behind the client's back (R17). Strict layout by
default, as Nexus's strict layout policy: a mistyped or odd path costs no upstream call, and a
mutable file can never be kept as immutable. SNAPSHOT files are mutable even when timestamped,
as R5 says: a repository may delete or rebuild them. A 404 is remembered for two minutes: long
enough that a Gradle build asking several repositories for each module asks each once, short
enough that a release published while builds run shows up within two.

**Checked** on 2026-11-29: Maven's repository layout reference (paths, `baseVersion` against the
timestamped `version` of a deployed SNAPSHOT) and its repository metadata reference (the three
levels and what each holds); Maven's `ArtifactUtils.isSnapshot` and `Artifact.VERSION_FILE_PATTERN`;
Central's publishing requirements (`.md5` and `.sha1` required, `.sha256` and `.sha512` optional,
an `.asc` per file, no SNAPSHOT versions); Maven Resolver 1.9's HTTP transporter (`Cache-Control:
no-cache, no-store` and `Pragma: no-cache` on every request, `Range` with `If-Unmodified-Since`
to resume) and checksum extractors (`x-checksum-sha1`/`-md5` "Central style", Google's
`x-goog-meta-checksum-*`, the Nexus 2 `ETag`), and `ChecksumValidator` (provided, then included,
then external checksums); Gradle's `HttpResponseResource` (`X-Checksum-Sha1`, the Nexus `ETag`),
`DefaultCacheAwareExternalResourceAccessor` (`HEAD`, then `.sha1` only when it has a candidate
file) and its dependency caching docs; sbt's proxy repository docs; coursier's
`COURSIER_REPOSITORIES`; Nexus OSS's Maven proxy (strict layout policy, its path parser, version
policy, a cache controller of its own for metadata) and Reposilite's mirror service (in-flight
fetches coalesced, a metadata max age, hosts tried in order on a 404). Answers checked with
`HEAD`: repo.maven.apache.org (`x-checksum-sha1`/`-md5` on every file, no `.sha256` or `.sha512`
for guava 33.3.1 or spring-boot 4.0.0, `.meta/prefixes.txt` and `archetype-catalog.xml`
present), plugins.gradle.org/m2 (303s, `x-checksum-sha1` on metadata), maven.google.com (301 to
dl.google.com, `.sha256` files, no checksum fields), repo.spring.io (Artifactory:
`x-checksum-sha256`), repository.apache.org (Nexus 2: `ETag: "{SHA1{...}}"`).

## Go modules

`cachedaddy-proto-go`, `type = "go"`: a read-only pull-through cache of a GOPROXY server,
proxy.golang.org by default, and of the checksum databases the go command verifies modules
against, sum.golang.org by default (R6). A client sets `GOPROXY` to the cache alone, with no
`,direct`, and leaves `GOSUMDB` at its default: the go command asks the cache for
`/sumdb/sum.golang.org/supported`, gets 200, and sends every lookup and tile through the cache
too. [examples/go.toml](examples/go.toml) runs the default cache and one in front of goproxy.cn.

**Layout.** Below the cache's prefix (`GOPROXY=https://cache.example.org/go`):

| Path | Class |
|---|---|
| `$module/@v/$version.info`, `.mod`, `.zip`, `$version` canonical (a release, a pre-release, a pseudo-version, `+incompatible`) | immutable |
| `$module/@v/list`, `$module/@latest` | mutable, `metadata_ttl` (`10m`) |
| `$module/@v/$query.info`, `$query` not canonical (a branch, `v1.2`, a commit prefix): what `go get m@query` resolves | mutable, `metadata_ttl` |
| `$module/@v/$version.mod` or `.zip`, `$version` not canonical | 404 without asking upstream |
| `sumdb/<name>/supported`, for a configured database | synthesised: 200, empty |
| `sumdb/<name>/lookup/$module@$version`, `$version` canonical | immutable |
| `sumdb/<name>/tile/$H/$L/$N[.p/$W]` and `tile/$H/data/...`, in the one spelling `tlog.Tile.Path` writes | immutable |
| `sumdb/<name>/latest` | mutable, `metadata_ttl` |
| anything else: another path, an unknown database, a lookup of a version that is not canonical, a tile spelled otherwise | 404 without asking upstream |

GET and HEAD only; any other method is 405. The protocol's requests have no query (`go help
goproxy`), so a query is left out of the key and of the upstream request.

**Paths.** `$module` and `$version` are case-encoded: every uppercase letter is `!` and its
lowercase (`github.com/!burnt!sushi/toml`, `v1.0.0-!r!c1`). The go command percent-encodes the
path as `url.PathEscape` does, keeping `/`, so the `!` arrives as `%21` and a space in a branch
name as `%20`. A path is decoded once; the module path is case-decoded and checked as
`module.CheckPath` would decide whether it could be one (elements of letters, digits and `-._~`,
none empty, all dots, or starting or ending with a dot; the first a lowercase domain name with a
dot), the version as `module.UnescapeVersion` (one file-name element, no `!`); a raw uppercase
letter, a `!` not followed by a lowercase letter, an encoded `/`, a byte outside printable ASCII
or a malformed escape fails. The key is the decoded, still case-encoded path
(`/github.com/!burnt!sushi/toml/@v/v1.3.2.zip`), so `%21` and `!` are one object; the upstream
request is spelled as the go command spells it. A canonical version is one
`module.CanonicalVersion` returns unchanged: `vMAJOR.MINOR.PATCH`, no part left out and no
leading zero, an optional pre-release, no build metadata but `+incompatible`. The stats group is
the module path (`github.com/BurntSushi/toml`), and `sumdb/<name>` for tiles and `latest`.

**404 and 410.** The go command reads a 404 or 410 as "not on this proxy" and anything else as a
failure that stops it: in a list it goes on to the next entry only after a 404 or 410 (after any
error with `|`). `go get` asks for every prefix of a package path to find its module, in
parallel, and expects 404s for most of them. So everything the cache refuses for a path (a
malformed module path, an unknown file) is 404, never 400 or 500, as proxy.golang.org answers
("not found: unrecognized version", "invalid escaped module path"); Athens answered 500 for
`github.com/gorilla/@v/list` and broke `go get` with Go 1.13 (athens#1372, #1290). An upstream
404 or 410 is passed on with its status and remembered for `negative_ttl` (1 minute); an
upstream 5xx is a 502 or the stale copy, which the go command reports as an error, as it must:
a cache that answered 404 for an upstream failure would make it report a module missing. No
`,direct` is needed: the cache is a full proxy itself, since its upstream fetches every public
module from its origin. Private modules (`GOPRIVATE`, `GONOPROXY`) never go to a proxy at all.

**The checksum database.** proxy.golang.org does not proxy sum.golang.org (its
`/sumdb/sum.golang.org/supported` is 404), so the default database URL is
`https://sum.golang.org` itself. The go command (`modfetch/sumdb.go`) asks each proxy in
`GOPROXY` for `<proxy>/sumdb/<name>/supported`: a 200 makes it use `<proxy>/sumdb/<name>` for
every lookup and tile, a 404 or 410 moves it on (with no proxy left, to the database directly),
any other answer fails every verification. The cache answers `supported` itself, so it never
depends on an upstream. Tiles are immutable by construction: a full tile never changes, and a
partial tile `.p/$W` holds the first `$W` hashes of one. A lookup's record never changes; the
signed tree head it comes with is the one current when it was fetched, which the go command
accepts and proves consistent with the newest tree it has seen (`mergeLatest`, `checkTrees`), as
it does a lookup it cached itself (it keeps every lookup on disk for good); sum.golang.org's CDN
serves lookups hours old. If an old partial tile is gone upstream, the go command falls back to
the full tile itself (`readTile`). `latest` is mutable; the go command itself never fetches it
(it reads trees from lookups), other tools do. Several databases can be configured, each name
(`host[/path]`, as `GOSUMDB` names it) with its URL; a path is matched to the longest name.
`sumdb = {}` proxies none.

**Verification.** The cache cannot check a module against `go.sum`: an `h1:` hash is
`dirhash.Hash1`, the SHA-256 of a list of the files' SHA-256s and names, not a digest of the
`.zip` or `.mod` bytes, so no expected digest exists before the fetch. proxy.golang.org and
sum.golang.org answer every file with `ETag: "<SHA-256 of the body>"` (observed for `.mod`,
`.zip`, lookups, tiles and `latest` on 2026-11-29; not documented): with `etag_sha256` (on by
default) such an `ETag`, strong, 64 hex digits, on a body sent without a content coding, is an
expected SHA-256 (`Protocol::answer_checksums`), and a mismatch is stored nowhere and aborts
every client's body. An `ETag` of any other length is ignored (goproxy.cn names a module file's
MD5, and passes sum.golang.org's on). This catches corruption between the upstream and the
cache, nothing more. The guarantee is the client's: the go command checks every `.mod` and
`.zip` against `go.sum` and the checksum database, whose signed tree it verifies itself, and the
cache never alters a byte of either.

**Compression.** Lists, `@latest`, `.info`, `.mod`, lookups and `latest` are compressible text,
stored and served coded (the go command's net/http asks for gzip and decodes it); a `.zip` and a
tile never are.

**Redirects.** proxy.golang.org answers some zips, the go command's toolchains among them
(`golang.org/toolchain`), with a 302 to a signed URL on `storage.googleapis.com`; that host is
allowed for requests to proxy.golang.org (`Protocol::redirect_hosts`), and the result is kept
under the cache's own key. Another upstream's storage hosts go in the cache's
`fetch.redirect_hosts`.

**On the test VMs** (`tests/e2e/go.sh`, Go 1.27.3): a program needing cobra, viper, gin,
BurntSushi/toml and the AWS SDK v2 (92 modules, 78 zips, 46 MB) tidied, built and downloaded
with `GOPROXY` set to the cache alone and `HTTPS_PROXY` at a closed port, so nothing but the
cache was reachable: `go.sum` equal to a direct run's, every module verified through the cache's
sumdb (92 lookups, about 165 tiles, `supported` 200). Cold: 488 upstream requests for 488
objects; warm: no module file or lookup fetched upstream (a warm run may fetch a new partial
tile, below). Sixteen cold `go mod download`s at once with their own module caches: 3,312
requests, 207 upstream fetches for 207 objects, the rest coalesced or hits, in 40 s.
`GOTOOLCHAIN=auto` fetched go1.27.4 (`golang.org/toolchain`) through the cache, following its
302 to `storage.googleapis.com`, and verified it through the sumdb; warm, with no upstream
request.

**A new tile in a warm run.** Each cached lookup carries the tree head current when the cache
fetched it, so a client meets heads of slightly different sizes, and proves each consistent
with the newest it has seen, in the order it meets them. A client meeting them in another order
than an earlier one can need a partial tile (`tile/8/0/x283/070.p/159`) no client asked for
before: a new immutable object, fetched once. Two of three warm runs on the VMs fetched one.

**Settings.**

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://proxy.golang.org` | the module proxy (credentials go in `fetch.headers`), or a list of mirrors of it, tried in order on a connect error, a timeout or a 5xx |
| `metadata_ttl` | `10m` | lists, `@latest`, a query's `.info`, a database's `latest` |
| `negative_ttl` | `1m` | an upstream 404 or 410; the core's `fetch.negative_ttl` overrides it |
| `etag_sha256` | `true` | check a body against a 64-hex-digit `ETag` as its SHA-256 |
| `sumdb` | `{ "sum.golang.org" = "https://sum.golang.org" }` | the databases proxied under `/sumdb/<name>/`, each with its URL or a list of mirrors |

**Clients**, with the cache's URL as their only proxy (`https://cache.example.org/go`):

| Client | Setting |
|---|---|
| `go mod download`, `go build`, `go get`, `go install`, `go list -m` | `GOPROXY=https://cache.example.org/go` (or `go env -w GOPROXY=...`); `GOSUMDB`, `GONOSUMDB`, `GONOSUMCHECK` and `GOFLAGS` untouched. A plain `http://` URL works as it is: `GOINSECURE` applies only to direct fetches, and the checksum database's signatures make HTTP safe |
| the go command's toolchain switch (`GOTOOLCHAIN=auto`, a `toolchain` line) | the same `GOPROXY`: toolchains are the module `golang.org/toolchain`, verified through the checksum database like any other |
| Athens, goproxy or another proxy in front | its upstream setting (`ATHENS_GLOBAL_ENDPOINT`, goproxy's `GOPROXY`) |

**Choices.** `.mod` and `.zip` of a version that is not canonical are 404 without asking: the go
command asks for them by canonical version only (`modfetch.proxyRepo.GoMod` refuses anything
else) and proxy.golang.org answers 404, as does goproxy; Athens serves them (athens#1318). A
canonical version's `.info` is immutable, as R6 says: the reference says version metadata is not
authenticated and "may change over time", but for a canonical version it names one commit, and
proxy.golang.org serves it as long as its `.mod`. A query's `.info` (`main.info`) moves with the
branch, so it is mutable. A pseudo-version names one commit, so its files are immutable like a
release's. Lookups are immutable (goproxy keeps them a day; sum.golang.org three hours), since
the record cannot change and an old tree head is still verified. One `metadata_ttl` for lists,
`@latest`, queries and `latest`, 10 minutes as the design table had it: a new tag asked for by
version (`go get m@v1.2.3`) is a `.info` of a canonical version, never a list, so the TTL only
delays `@latest` and upgrades.

**Checked** on 2026-11-29: the Go modules reference's "GOPROXY protocol" (the five paths, the
case encoding, "the requests have no query parameters", 200 for success, 404 and 410 as "not
available on the proxy, but it may be found elsewhere", `,` against `|`, `.mod` and `.zip` must
always be the same, lists and `.info` "not authenticated and may change over time"), "Checksum
database" (`latest`, `lookup`, `tile` and `.p/$W`, the fallback to a full tile, proxying it
through `GOPROXY`, `GOSUMDB`'s forms) and "Environment variables" (`GOINSECURE` "only applies to
dependencies that are being fetched directly"); the go command's `modfetch/proxy.go` (the
request paths, `pathEscape`, `TryProxies` and its 404/410 rule, `GoMod` and `Zip` refusing a
version that is not canonical, `Stat` for queries) and `modfetch/sumdb.go` (`supported` per
proxy, falling to the database on 404 or 410, failing otherwise); `golang.org/x/mod`'s
`module` (`EscapePath`, `EscapeVersion`, `unescapeString`, `CheckPath`, `CanonicalVersion`),
`sumdb/client.go` (`Lookup` caching every record on disk, `mergeLatest`, `readTile`'s full-tile
fallback, no `/latest` fetch) and `sumdb/tlog/tile.go` (`Tile.Path`, `ParseTilePath`); goproxy's
`goproxy.go` (404 for `.mod`/`.zip` of a non-canonical version, `supported` answered itself,
`latest` 60 s, lookups and tiles a day, the strict tile parse, the longest database name) and its
issue #168 (toolchains need the checksum database); Athens's sumdb proxy (a plain reverse proxy,
`supported` per configured database) and its issues #1290, #1318 and #1372. Answers checked:
proxy.golang.org (`.mod`, `.info`, `.zip` 3 h, lists and `@latest` 60 s, queries 30 min, 404 for
`main.mod`, `v1.8.mod` and raw uppercase, `ETag` the body's SHA-256, `sumdb/.../supported` 404),
sum.golang.org (lookups and tiles 3 h, `latest` 5 min, 400 for a lookup of `v1.8`, `ETag` the
body's SHA-256), goproxy.cn (`ETag` an MD5 for module files, sum.golang.org's for lookups and
tiles, `supported` 200).

## apt

`cachedaddy-proto-apt`, `type = "apt"`: a mirror by path of any number of Debian-format
repositories (R2): the Ubuntu and Debian archives, their security archives, third-party
repositories (Docker's, PostgreSQL's, a vendor's flat repository), each under its own path below
the cache, with its own upstream mirrors and path allowlist. Pure configuration and
classification; the core does revalidation, stale on failure, coalescing and negative caching.
[examples/apt.toml](examples/apt.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `release_ttl` | `2m` | how long `InRelease`, `Release`, `Release.gpg` and the index files fetched by name are fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `[[cache.repository]]` | at least one | a repository: |
| &nbsp;&nbsp;`path` | required | where it is served below the cache: `/ubuntu`, `/docker/ubuntu`, or `/` for a cache that is one repository; segments of letters, digits and `-._~+` |
| &nbsp;&nbsp;`upstream` | required | the repository's root (the directory holding `dists/` and `pool/`), `http` or `https`, no query, fragment or credentials; or a list of mirrors, tried in order on a connect error, a timeout or a 5xx |
| &nbsp;&nbsp;`paths` | `["/dists/**", "/pool/**"]` | patterns below the repository it serves (segments, `*` and `?` within one, `**` any number); anything else is 404 without asking upstream. A flat repository wants `["/**"]`; `["/dists/noble*/**", "/pool/**"]` serves only some suites |
| &nbsp;&nbsp;`release_ttl` | the cache's | this repository's |

Credentials for a private repository go in the core's `fetch.headers`, sent only to the
upstream's own origin (one origin per cache: a cache of private repositories on several hosts is
several caches).

**Requests.** Only GET and HEAD (POST and PUT 405, `Error::Unsupported`, with `Allow: GET, HEAD`). The path is put in one spelling: empty
segments collapse; an escape of a character valid unencoded in a path (RFC 3986 `pchar`) is
decoded, every other escape kept in uppercase hex; `.` and `..` segments, an encoded `/` or `\`,
a raw `\`, `%00` and a bad `%` are 400. apt encodes `+`, `~` and space in every path it sends
(`Acquire::URIEncode`, default `+~ `, for an S3 bug), so `g%2b%2b` and curl's `g++` are one entry;
upstream gets `+` and `~` encoded, as apt sends them. The query is dropped. The longest
repository `path` that is a prefix (by whole segments) picks the repository; the rest is matched
against its `paths`; a path naming a directory (ending in `/`) is 404.

| Path below the repository | Class | Fresh after |
|---|---|---|
| `…/InRelease`, `…/Release` | mutable, `release_ttl` | |
| `…/Release.gpg` | mutable, `release_ttl` | its `Release` |
| `…/by-hash/<MD5Sum, SHA1, SHA256 or SHA512>/<hex of that length>` | immutable; a `SHA256` one verified against its name (R21) | |
| `pool/**` (`.deb`, `.udeb`, `.dsc`, `.tar.*`, `.diff.gz`, `.asc`, everything there) | immutable | |
| `dists/<suite>/**/<name>.diff/<patch>` (pdiff patches, each with its own name) | immutable | |
| anything else under `dists/<suite>/` (`Packages`, `Sources`, `Contents-*`, `Translation-*`, `i18n/Index`, `Components-*.yml`, `Commands-*`, installer files; every compressed form) | mutable, `release_ttl` | `dists/<suite>/InRelease` and `dists/<suite>/Release` |
| outside `dists/` and `pool/` (flat repositories): `Packages*`, `Sources*`, `Translation-*`, `Contents-*`, `Index*` | mutable, `release_ttl` | `InRelease` and `Release` beside it |
| outside them, a package or source file by its suffix | immutable | |
| outside them, anything else (a key file) | mutable, `release_ttl` | |

The key is the repository's `path` plus the path below it; each upstream gets its base plus the
path below. The stats group is the repository (`ubuntu`), and for `pool/<component>/<prefix>/<source>/…`
the source package (`ubuntu/gcc-13`). No document is rewritten or synthesised: a release file is
served as the archive signed it.

**Consistency, apt's "Hash Sum mismatch".** A client reads a suite's `InRelease` (the signed list
of every index's size and hashes), then its index files; a cache that serves an index from
another moment than the release it served makes apt refuse it. Repositories that set
`Acquire-By-Hash: yes` (the Ubuntu and Debian archives and security archives, checked on
2026-11-29) are safe by construction: apt asks for `…/by-hash/SHA256/<digest>` with the digest
from the release it holds (apt's `acquire-item.cc`, falling back to the plain name only if that
fails), those paths are immutable and verified, and the format keeps the current and two or more
previous versions of each file there. Repositories without it (Docker's and PostgreSQL's, checked
the same day) are read by name, so each index by name is bound to its suite's release files
(`Plan::fresh_after`, see *The fetcher*): it is fresh only while it was fetched at or after the
cached `InRelease` (and `Release`), so revalidating the release, even with a 304, revalidates its
indexes on their next request, and an index is never older than the release the cache serves. On
the test VMs a repository republished every 33 s behind a 20 s `release_ttl`, with clients in a
loop, gave 53 mismatches in 319 `apt-get update`s with the bond compiled out and none in 395 with
it (`tests/e2e/apt.sh republish`). What is left is the race every client has against the archive
itself: an index fetched cold while the cached release is still fresh, after the archive has
published a newer one, is the newer one. approx avoids that too by checking each cached index
against the cached release's hashes, which needs the protocol to read stored documents; with
by-hash it does not arise.

**GPG.** The cache never re-signs and never rewrites a release file: `InRelease`, `Release` and
`Release.gpg` are stored and served as upstream sent them, so apt checks the archive's own
signature against the client's keyring (apt-secure), or a repository's `Signed-By` key. That is
also why plain HTTP is safe (R2).

**Proxy mode.** apt's `Acquire::http::Proxy "http://cache.example.org/";` sends
`GET http://archive.ubuntu.com/ubuntu/dists/… HTTP/1.1` to the cache. The router routes by the
request's authority, so it works when a cache with `path_prefix = "/"` lists the upstream hosts in
its `hosts`; the protocol then sees a base URL naming an upstream's host and matches the path
against that upstream's own path (longest first), never against the repositories' `path`s, and
the key is the same as by path, so both kinds of client share every entry. A request for any
other host, or another path on an upstream's host, is 404; a cache below a path prefix is never a
proxy; `CONNECT` is 405 (the core's), so `https://` sources need `Acquire::https::Proxy "DIRECT";`
or the cache's URL in their sources. This is not a forward proxy in R2's sense: the host is one
the configuration names, never the client's choice. The same matching serves a client that
resolves an archive's name to the cache (a DNS override).

**Clients**, with only the source changed (the cache at `apt.cache.example.org`):

| Client | Setting |
|---|---|
| apt, deb822 (`/etc/apt/sources.list.d/*.sources`, Ubuntu 24.04+, Debian 12+) | `URIs: http://apt.cache.example.org/ubuntu` (and `/ubuntu-security`, `/debian`, `/debian-security`); `Suites`, `Components`, `Signed-By` unchanged |
| apt, one-line (`sources.list`) | `deb http://apt.cache.example.org/ubuntu noble main` |
| a third-party repository | its own `URIs: http://apt.cache.example.org/docker/ubuntu`, keeping the vendor's `Signed-By` keyring |
| over HTTPS | `https://` URIs; a private CA by `Acquire::https::CAInfo` |
| as a proxy | `Acquire::http::Proxy "http://apt.cache.example.org/";` in `/etc/apt/apt.conf.d/`, sources unchanged, plus `Acquire::https::Proxy "DIRECT";` for any `https://` source |
| `apt-get source` | `Types: deb deb-src` on the same URIs |

**Choices.** `release_ttl` defaults to two minutes (apt-cacher-ng holds index files 27 s,
`FreshIndexMaxAge`; approx 60 min, `$interval`): a burst of `apt-get update`s asks upstream once,
and a security update shows two minutes late at most. Index files by name take the release's TTL
rather than their own, since the bond decides when they are revalidated. Everything in `pool/` is
immutable, as the format forbids two contents under one name, version and architecture, and
apt-cacher-ng, approx and squid-deb-proxy all keep pool files without revalidating. A `by-hash`
path of a known hash with the wrong length is 404, not fetched. Proxy mode is matching only, no
new listener or method: it is what apt-cacher-ng's users configure, and refusing it would make
every such client rewrite its sources.

**Conditional requests.** apt sends `If-Modified-Since` and no `If-None-Match`; the core answers
it with a 304 when the entry's `Last-Modified` is no later (see *The fetcher*, *Responses*), so a
warm `apt-get update` no longer gets each `InRelease` whole again (on the test VMs, four of about
135 KB each before), and apt, finding it unchanged, asks for no index. apt sends no
`Accept-Encoding` and decodes no coding, so apt's indexes are not marked compressible: an
uncompressed `Packages` is rarely asked (apt prefers the `.xz`), and every apt client would get
it decoded anyway.

**Checked** on 2026-11-29: Debian's repository format (wiki `DebianRepository/Format`: the
`dists/` layout, flat repositories, `Acquire-By-Hash` and `by-hash/<field name>/<hash>`, "the
current version must and two or more previous versions should be available", SHA256 required,
one content per name and version); apt 3.3.7's source (`acquire-item.cc`: by-hash URIs from the
best expected hash with the plain URI as the last resort; `methods/http.cc` and `aptmethod.h`:
absolute URIs to a proxy, `Cache-Control: max-age=0` on index files, `If-Modified-Since`,
`Range` with `If-Range` to resume, `Acquire::URIEncode` `+~ `) and its man pages (`apt.conf(5)`
`Acquire::By-Hash`; `sources.list(5)` `By-Hash`, `Signed-By`; `apt-transport-http(1)` proxies and
`DIRECT`; `apt-transport-https(1)`: its options default to `Acquire::http`'s, `CAInfo`;
`apt-secure(8)`); apt-cacher-ng 3.7.5's defaults and source (`acfg_defaults.cc`: package files
(`.deb`, `.dsc`, `.tar.*`) and by-hash files as never changing, `InRelease`, `Release`,
`Packages`, `Sources`, `Contents`, `Translation` as volatile; `acng.conf`: `FreshIndexMaxAge` 27 s, `VfileUseRangeOps` for upstreams that answer
ranges of changed files wrongly, `PassThroughPattern` for `CONNECT`, `Remap-` path mappings,
`AllowUserPorts`; `job.cc`: proxy-form requests and `/host/path` URLs); approx 5.13's source
(`release.ml`: a release file per `dists/<suite>`, index files served from the cache only while
they match the cached release's checksums, `.deb`, `.dsc`, `.tar.*` and pdiffs immutable;
`approx.conf(5)` `$interval` 60 min); squid-deb-proxy 1.1's `squid-deb-proxy.conf`
(`.deb`, `/pool/`, `/by-hash/` kept 90 days, everything else revalidated, a destination
allowlist). The Ubuntu archive and security archive, Debian and Debian security, Docker's and
PostgreSQL's `InRelease` were read on the test VMs: `Acquire-By-Hash: yes` on the first four
(SHA256 their strongest hash), absent on Docker's and PostgreSQL's (which list SHA512).

## RPM

`cachedaddy-proto-rpm`, `type = "rpm"`: a mirror by path of any number of RPM (`rpm-md`)
repository trees, for dnf (Fedora, EPEL, Rocky Linux, AlmaLinux, CentOS Stream), yum and zypper
(openSUSE), and vendors' repositories (Docker's), each under its own path below the cache, with
its own upstream mirrors and path allowlist. A tree is any directory at or above repositories (a
Fedora mirror's `/pub/fedora/linux` holds every release, update and architecture), so one entry
serves them all. It shares with apt the repository paths, upstream lists, allowlist patterns, the
path's one spelling and proxy-mode matching (crate `cachedaddy-mirror`; see *apt*). Pure
configuration and classification; the core does revalidation, stale on failure, coalescing,
negative caching and verification. [examples/rpm.toml](examples/rpm.toml) is a complete
configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `metadata_ttl` | `2m` | how long `repodata/repomd.xml`, its signature and key, and metadata files by a plain name are fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `[[cache.repository]]` | at least one | a tree: |
| &nbsp;&nbsp;`path` | required | where it is served below the cache: `/fedora`, `/rocky`, or `/`; segments of letters, digits and `-._~+` |
| &nbsp;&nbsp;`upstream` | required | the tree's root, `http` or `https`, no query, fragment or credentials; or a list of mirrors, tried in order on a connect error, a timeout or a 5xx |
| &nbsp;&nbsp;`paths` | `["/**/repodata/*", "/**/*.rpm", "/**/*.drpm", "/**/media.1/media", "/**/content", "/**/gpg-pubkey-*.asc"]` | patterns below the tree it serves (as apt's): metadata and packages, and the files zypper asks for beside them; anything else (ISO images, `.treeinfo`, boot images) is 404 without asking upstream. `["/10/**/repodata/*", "/10/**/*.rpm"]` serves one major release |
| &nbsp;&nbsp;`metadata_ttl` | the cache's | this tree's |

**Requests** are read as apt's (*apt*, Requests): GET and HEAD only (a write is 405), the path in
one spelling, the longest repository `path` wins, a directory is 404, the query is dropped.

| Path below the tree | Class | Verified |
|---|---|---|
| `…/repodata/repomd.xml` | mutable, `metadata_ttl` | |
| `…/repodata/repomd.xml.asc` | planned from the `repomd.xml` beside it (`Class::Dependent`), keyed by that document's SHA-256; mutable, `metadata_ttl` | |
| `…/repodata/repomd.xml.key`; anything else the allowlist admits that is neither in `repodata/` nor a package | mutable, `metadata_ttl` | |
| `…/repodata/<hex>-<name>`, `<hex>` of 32, 40, 56, 64, 96 or 128 digits (`primary`, `filelists`, `other`, `comps`, `updateinfo`, `modules`; their `.zck` and `.sqlite` forms) | immutable | against `repomd.xml`'s `<checksum>` for its `location href` (SHA-1, SHA-256 or SHA-512) |
| any other `…/repodata/` file (a repository made with plain names) | mutable, `metadata_ttl`, fresh only while fetched at or after its `repomd.xml` | the same |
| `….rpm`, `….drpm` | immutable | no (see below) |

The key is the tree's `path` plus the path below it (a signature's adds `@sha256:<hex>` of its
`repomd.xml`); each upstream gets its base plus the path below, `+` and `~` encoded. The stats
group is the tree (`fedora`), and for a package its name (`fedora/gcc-c++`). No document is
rewritten or synthesised: a client verifies `repomd.xml` against its detached signature
(`repo_gpgcheck`), and every package against its own signature (`gpgcheck`).

**Metadata is verified against `repomd.xml`.** `repomd.xml` lists each metadata file with its
`location href` and the checksum of the file as stored. Every `repodata/` file but the index, its
signature and key names it as a checksum document (`Protocol::checksum_documents`, `fetch =
true`: a client reads `repomd.xml` first, so it is nearly always cached already, and the core
fetches it otherwise); the file's checksum there joins the fetch's expected digests, and a
mismatch is never stored or served whole (R21). The checksum in a file's name is not trusted on
its own: it is `createrepo_c`'s convention (`--unique-md-filenames`, its default), not a rule of
the format. A file that `repomd.xml` does not list, or lists in another algorithm (MD5, SHA-224,
SHA-384), is served unverified rather than refused. A checksum document was chosen over planning
the file from `repomd.xml` (`Class::Dependent`) because only the file's digest depends on the
document, not its plan: a client holding an older `repomd.xml` than the cache's still gets the
files it lists, unverified, where a plan from the newer document would answer 404.

**Packages are not verified by the cache.** Their checksums are in `primary.xml`, which is large
(Fedora 43's updates: 6 MB compressed, 83 MB uncompressed, on 2026-11-30) and coded (`zstd`,
`gzip`, `zchunk`): reading it for every package fetched would cost far more than the package,
and it does not fit the memory cap a document is read within. dnf checks every package's OpenPGP
signature itself (`gpgcheck=1`, set in the distributions' repository files), and the signature
covers the package's header and payload digests, which `rpm` checks.

**Consistency.** A client reads `repomd.xml`, then the files it lists. Files named by checksum
are immutable, so any `repomd.xml` a client holds still finds its files while the repository
keeps them (`createrepo_c --retain-old-md`). Files by a plain name are bound to their
`repomd.xml` (`Plan::fresh_after`, as apt's indexes by name): never older than the `repomd.xml`
the cache serves. A detached signature is only ever served beside the `repomd.xml` it was fetched
with: it is planned from the `repomd.xml` the cache serves at that moment and keyed by that
document's SHA-256, so a new `repomd.xml` means a new entry, and the old signature cannot be
served with it, not even stale when upstream fails for the signature alone (the client gets a 502
and retries). When every upstream fails, the last good `repomd.xml` and its own signature are
served together (stale on failure), and so are the files it lists. What is left is the race every
client has against the repository itself: a signature fetched a moment after the repository
republished signs the newer `repomd.xml`; it is replaced when its `metadata_ttl` runs out.

**Mirror lists.** dnf's `metalink=` and `mirrorlist=` name mirrors chosen per request, on many
hosts: a client of the cache replaces them with `baseurl=` below the cache, and the cache's
`upstream` list does the failover (dnf tries a `baseurl` list in order too). Without a metalink,
dnf no longer checks `repomd.xml` against the metalink's hashes, so `repo_gpgcheck=1` is the way
to verify it where the repository signs it (Rocky Linux, Docker and openSUSE do; Fedora does not,
checked 2026-11-30).

**Clients**, with only the repository's URL changed (the cache at `rpm.cache.example.org`):

| Client | Setting |
|---|---|
| dnf, Fedora (`/etc/yum.repos.d/fedora.repo`, `fedora-updates.repo`) | comment out `metalink=`; uncomment `baseurl=` with `http://download.example/pub/fedora/linux` replaced by `http://rpm.cache.example.org/fedora`; `gpgcheck=1` and `gpgkey` unchanged |
| dnf, EPEL | the same with `/epel` |
| dnf, Rocky Linux (`/etc/yum.repos.d/rocky*.repo`) | comment out `mirrorlist=`; uncomment `baseurl=` with `http://dl.rockylinux.org/$contentdir` replaced by `http://rpm.cache.example.org/rocky`; add `repo_gpgcheck=1` |
| dnf, AlmaLinux (`/etc/yum.repos.d/almalinux*.repo`) | comment out `mirrorlist=`; uncomment `baseurl=` with `https://repo.almalinux.org/almalinux` replaced by `http://rpm.cache.example.org/almalinux` |
| dnf, RHEL | Red Hat's CDN (`cdn.redhat.com`) needs each client's entitlement certificate (`sslclientcert`), which a shared cache cannot present: not supported. The public UBI repositories are, as any tree |
| zypper, openSUSE | `zypper addrepo --gpgcheck-strict 'http://rpm.cache.example.org/opensuse/distribution/leap/$releasever/repo/oss/$basearch' oss`, the cache's upstream one mirror's tree, not download.opensuse.org (see *openSUSE's mirrors* below). Leap 16's own repositories are kept by its `openSUSE` service, which rewrites `/etc/zypp/repos.d` on refresh: remove it first (`zypper removeservice openSUSE`). zypper checks `repomd.xml.asc` against `repomd.xml.key` by default (`zypp.conf` `gpgcheck`). It also asks for `media.1/media`, `content` and `gpg-pubkey-*.asc` (the repository's optional media description and extra keys), which the default `paths` serve, mutable like `repomd.xml` |
| a vendor's repository | its own `baseurl=http://rpm.cache.example.org/docker/fedora/$releasever/$basearch/stable`, keeping the vendor's `gpgkey` |
| as a proxy | `proxy=http://rpm.cache.example.org/` with `http://` `baseurl`s of the configured upstream hosts (listed in the cache's `hosts`): matched against the upstreams' own paths, as apt's proxy mode; `https://` URLs cannot go through it (`CONNECT` is 405) |

**Choices.** `metadata_ttl` defaults to two minutes, as apt's `release_ttl`: dnf's own
`metadata_expire` (48 hours by default) decides how often a client asks, and the cache asks
upstream at most once per two minutes for all of them. The default `paths` serve metadata and
packages at any depth, and the three small files zypper asks for (`media.1/media`, `content`,
`gpg-pubkey-*.asc`), and nothing else (no installer images or ISOs, which are large and not what
dnf or zypper fetch). `.rpm` and `.drpm` files are immutable: a repository never publishes two
contents under one name, version, release and architecture. dnf's `zchunk` metadata (`.zck`, on by default)
is cached as any file named by checksum: librepo asks for its header and chunks by single byte
ranges, which the core serves from the whole file it fetches once (on the test VMs, 206 answers
from a cold cache).

**Checked** on 2026-11-30: dnf's configuration reference (`baseurl` a list tried in order,
`metalink`, `mirrorlist`, `gpgcheck`, `repo_gpgcheck`, `proxy`, `metadata_expire` 48 hours,
`zchunk` default on); `createrepo_c`'s options (`--unique-md-filenames`, "include the file's
checksum in the metadata filename, helps HTTP caching (default)"; `--simple-md-filenames`;
`--checksum`, default `sha256`; `--retain-old-md`); real `repomd.xml` files, read on the test
VMs: Fedora 43 updates (SHA-256, names by checksum, `.zst`, `.zck` and `.sqlite.zst` forms, no
`repomd.xml.asc`), Rocky Linux 10 BaseOS (SHA-256, `.gz`, `repomd.xml.asc`), Docker's Fedora
repository (SHA-256, `.zst`, `repomd.xml.asc`), openSUSE Leap 16.0 OSS (SHA-512, `.zst`,
`repomd.xml.asc`; download.opensuse.org answers `repomd.xml` itself and 302 to a mirror for the
files it lists); Fedora's metalink (`repomd.xml` hashes and mirror URLs).

**openSUSE's mirrors.** download.opensuse.org runs MirrorCache: it answers `repomd.xml` itself
but redirects the files `repomd.xml` lists, and packages, to a mirror near the asking address,
choosing per file and over time which it serves itself (the rpm PR's run on the test VMs fetched
everything from it; e2e round 3's got a 302 to `mirror.freedif.org` for a 5.5 MB
`…-appdata.xml.gz`). Those mirrors are many hosts, and no list of them stays right, so neither the
protocol nor a wildcard in `fetch.redirect_hosts` names them: the tree's `upstream` is one
mirror's tree directly (mirrors.opensuse.org lists them), or a list of mirrors for failover,
tried in order on a connect error, a timeout or a 5xx. A cache pointed at download.opensuse.org
works until MirrorCache redirects a file, then answers 502 for it, and warns of the refused host
(see *The fetcher*, redirects).

**Fedora's mirrors.** dl.fedoraproject.org is Fedora's master for mirrors to sync from, not for
clients ([Infrastructure/Mirroring](https://fedoraproject.org/wiki/Infrastructure/Mirroring)),
and download.fedoraproject.org is MirrorManager's redirector: it answers every file with a 302 to
a mirror near the asking address, any of hundreds of hosts. So, as for openSUSE, a Fedora or EPEL
tree's `upstream` is one or more public mirrors' trees (mirrors.fedoraproject.org lists them;
EPEL is usually beside Fedora, as `/epel` or `/fedora-epel`).

## OCI registries

`cachedaddy-proto-oci`, `type = "oci"`: a read-only pull-through cache of the OCI Distribution
API in front of any number of upstream registries, by default the five most images come from
(Docker Hub, ghcr.io, quay.io, registry.k8s.io, gcr.io), each named as image references name
it (R1). Bytes are upstream's: manifests keep their digest, `Content-Type` and
`Docker-Content-Digest` exactly.

**Routing.** A cache answers at the root of its name (`path_prefix = "/"`), since every client
asks for `/v2/` there. A request `/v2/<name>/<object>` picks its registry by, in order:

1. the name's first component, when it is a configured registry: `/v2/ghcr.io/oras-project/oras/...`
   (crane, skopeo, oras and podman naming the cache in the image reference; podman's and
   containerd's mirrors configured with that path);
2. containerd's `ns` query parameter, which it adds for a mirror: `/v2/library/alpine/...?ns=docker.io`;
   an `ns` naming a registry not configured is 404, so a client never picks the upstream host;
3. else the default registry (`docker.io` when configured): dockerd's `registry-mirrors`, which
   sends Docker Hub's names with no registry.

Docker Hub's one-component names mean `library/<name>` (`registries.<name>.library`, on for
`docker.io` only), so `/v2/alpine`, `/v2/library/alpine` and `/v2/docker.io/library/alpine` are
one image. Names, tags and digests are checked against the specification's grammar (400 for one
that breaks it). Zot and Harbor route the same way, a path per upstream (Zot's `destination`,
Harbor's proxy-cache project); distribution's proxy fronts one upstream per instance. One
cache serving every registry keeps one store, one memory cap and one set of tokens; a cache
per registry also works, each at the root of its own name.

| Object | Class | Key |
|---|---|---|
| `/v2/` | synthesised: `200 {}`, `Docker-Distribution-API-Version: registry/2.0` | |
| `manifests/<tag>` | mutable, `ttl` (`10m`) | `<registry>/<name>/manifests/<tag>#<variant>` |
| `manifests/sha256:<hex>` | immutable, verified against the digest | `<registry>/-/manifests/sha256:<hex>` |
| `blobs/sha256:<hex>` | immutable, verified against the digest | `<registry>/-/blobs/sha256:<hex>` |
| `tags/list` (`n`, `last`) | mutable, `list_ttl` (`10m`) | `<registry>/<name>/tags/list?n=..&last=..` |
| `referrers/sha256:<hex>` (`artifactType`) | mutable, `list_ttl` | `<registry>/<name>/referrers/...` |

Objects by digest are shared across a registry (`-`) when the cache pulls anonymously, since
anything it holds anyone could fetch; with an account they are kept per repository, so a
private repository's objects are never served under another name. A digest of another algorithm
(`sha512:`) is refused as unsupported: only SHA-256 is verified. `_catalog` is not served.

**Manifests by tag.** Negotiated by `Accept`: the four types the cache knows (OCI index and
manifest, Docker manifest list and schema 2) are asked for together, and every current client
accepts all four (containerd's resolver, containers/image, which sends one `Accept` field per
type, crane, oras), so they share one entry, variant `all`; a client accepting fewer gets an
entry of its own, fetched with its own set. Schema 1 is never asked for (Docker Hub no longer
serves it, and its digests are not of its bytes). A tag's manifest is also recorded under its
digest (`Protocol::digest_key`), so containerd's `HEAD` of the tag followed by a `GET` of the
same digest asks upstream once. Past its ttl a tag is revalidated with a `HEAD`
(`Protocol::head_validator`, by `Docker-Content-Digest`; quay.io and gcr.io send no `ETag`):
Docker Hub counts manifest `GET`s against its pull limit, not `HEAD`s, so a warm cache's tags
cost nothing there. On the test VMs a cold `podman pull` of three Docker Hub images made six
manifest `GET`s (a tag and a platform's manifest each), the revalidations only `HEAD`s.

**Upstream auth.** The bearer flow (`token_request`, `token`): on a `401` from the registry, a
`GET` of the challenge's realm with `service` and each `scope` (the repository's pull scope when
the challenge names none), read as `token` or `access_token` with `expires_in` (60 s when
absent, as the token specification says); the token is held per registry, repository and
account (`token_scope`) and tried first. A registry's `username` and `password` go to its token
endpoint only (never to the registry or a redirect), over HTTPS, or in plain HTTP to the
registry's own origin. Clients are anonymous (R42): podman and crane ping `/v2/` first, and
neither they nor containerd ask a registry that answers `200` there for a token.

**Writes** (`POST`, `PUT`, `PATCH`, `DELETE`) are 405 with the specification's `UNSUPPORTED`,
the code and status distribution's proxy answers. Every error the cache answers is in the
specification's format (`Protocol::error_document`): `MANIFEST_UNKNOWN`, `BLOB_UNKNOWN` or
`NAME_UNKNOWN` for a 404, `DIGEST_INVALID`, `NAME_INVALID`, `UNSUPPORTED`, `UNAUTHORIZED`,
`DENIED`, `TOOMANYREQUESTS`, and distribution's `UNAVAILABLE` and `UNKNOWN` for 5xx.

**Settings.**

| Key | Default | Meaning |
|---|---|---|
| `registries` | the five above | a table per registry, keyed by its name as references spell it; naming any replaces the default list |
| `registries.<name>.upstream` | `https://<name>`; `https://registry-1.docker.io` for `docker.io` | the API root (`http` or `https`, a host and port, no path); each registry its own |
| `registries.<name>.username`, `password` | none | the account the cache pulls as (`password` a secret; `password_file` names a file holding it, the way to keep it out of the configuration, since no environment override can name a registry spelled with dots: see *Configuration*, *Secrets from files*) |
| `registries.<name>.library` | true for `docker.io` | one-component names mean `library/<name>` |
| `registries.<name>.redirect_hosts` | a well-known registry's storage hosts, by its upstream (below); else none | hosts its redirects may lead to besides its own and `fetch.redirect_hosts`; `[]` turns the defaults off |
| `default_registry` | `docker.io` when configured, else `""` (none: 404) | the registry of a request that names none |
| `ttl` | `10m` | manifests by tag |
| `list_ttl` | `10m` | tag lists and referrers |
| `negative_ttl` | `1m` | an upstream 404 |

Registries redirect blobs (and registry.k8s.io its manifests) to storage hosts. The cache
follows a registry's own (`Protocol::redirect_hosts`): by default, for a registry whose upstream
is a well-known one's, the hosts below, merged with the core's `fetch.redirect_hosts`; a
registry's `redirect_hosts` replaces them, and `[]` turns them off. Following any HTTPS redirect
was rejected: blobs are verified whichever host serves them, but an upstream could still point
the cache at an internal address, and the core's check that no redirect reaches a private
address (*The fetcher*) is a second fence, not the only one. Checked on 2026-11-29 by following
one small public blob (the image config, under 4 KB) from each registry with `curl -L`, from
the development machine and from a test VM, which leave by different networks (the same hosts
both times), and against each registry's docs:

| Registry (upstream) | Default `redirect_hosts` | Seen, and from where |
|---|---|---|
| `docker.io` (`registry-1.docker.io`) | `production.cloudfront.docker.com` | blob `307` to it; Docker's allowlist docs name it, with `registry-1.docker.io`, for pulls |
| `ghcr.io` | `pkg-containers.githubusercontent.com` | blob `307` to it |
| `quay.io` | `*.quay.io` | blob `302` to `cdn01.quay.io`; Red Hat's firewall docs name `cdn.quay.io` and `cdn01` to `cdn06.quay.io` |
| `registry.k8s.io` | `*.pkg.dev`, `cdn.registry.k8s.io`, `*.amazonaws.com` | manifests `307` to `<region>-docker.pkg.dev` (`asia-east1` from here; its own debugging docs show `us-west1`); blobs `307` to `cdn.registry.k8s.io`, or, for a client in AWS, to `prod-registry-k8s-io-<region>.s3.dualstack.<region>.amazonaws.com` (archeio's `buckets.go` lists 31 `prod-registry-k8s-io-<region>` buckets and one more for `eu-west-2`; its default is `cdn.registry.k8s.io`) |
| `gcr.io`, Artifact Registry (`<region>-docker.pkg.dev`) | none | a layer `GET` answers `302` to a path on its own host (`/artifacts-downloads/...`); a `HEAD` answers `200` without redirecting, so only a `GET` shows it |

`*.amazonaws.com` is wide, but it applies to registry.k8s.io's redirects alone and to public
addresses alone; the 32 bucket hosts would be exact but go stale with the next region.

**Clients**, with the cache at `cache.example.org` (plain HTTP needs each client's insecure
switch, shown in brackets):

| Client | Setting |
|---|---|
| containerd, nerdctl | `config_path = "/etc/containerd/certs.d"` (containerd's CRI registry setting; nerdctl reads that directory, or `~/.config/containerd/certs.d` rootless); per registry, `/etc/containerd/certs.d/<registry>/hosts.toml`: `server = "https://registry-1.docker.io"` (the registry's own) and `[host."https://cache.example.org"]` with `capabilities = ["pull", "resolve"]` (`http://` for plain HTTP). containerd adds `?ns=<registry>`; the server stays the fallback. Leaving out `resolve` sends tags to the registry and only digests to the cache |
| dockerd | `daemon.json`: `"registry-mirrors": ["https://cache.example.org"]` (`"insecure-registries"` for plain HTTP). Docker Hub only: moby applies mirrors to the default index alone and keeps Docker Hub last in the endpoint list. Other registries by reference: `docker pull cache.example.org/ghcr.io/<repository>:<tag>` |
| podman, buildah, CRI-O | `registries.conf`: `[[registry]] prefix = "docker.io"`, `location = "docker.io"`, and `[[registry.mirror]] location = "cache.example.org/docker.io"` (`insecure = true`); the same per registry. The registry itself is tried last |
| skopeo | `docker://cache.example.org/docker.io/library/alpine:3.20` (`--src-tls-verify=false`), or the podman `registries.conf` |
| crane | `crane pull cache.example.org/docker.io/library/alpine:3.20 a.tar` (`--insecure`) |
| oras | `oras pull` / `oras cp cache.example.org/ghcr.io/<repository>:<tag>` (`--plain-http`, `--from-plain-http`) |
| Homebrew (bottles) | `HOMEBREW_ARTIFACT_DOMAIN=https://cache.example.org/v2/ghcr.io` for this cache at the root of its name; `HOMEBREW_ARTIFACT_DOMAIN=<cache URL>` for a cache whose default registry is ghcr.io, at any prefix (see *Homebrew*) |

**Choices.** One cache for many registries, routed by the name's first component, `ns` or the
default, rather than a cache per registry: the spellings clients use differ (containerd's `ns`,
podman's location path, dockerd's bare names), and all three reach one store. Tags revalidate
with `HEAD` rather than a conditional `GET` (Docker Hub answers `If-None-Match` with 304, but only
`HEAD` is documented as not counted). `tags/list` and `referrers` are cached for `list_ttl`;
their `Link` pagination header is not kept (the core stores no `Link`), so a client paging with
`n` sees the first page (Docker Hub and ghcr.io answered the whole list without `n` for the
repositories tried). ghcr.io answers the referrers API 404, which clients take as the cue to use
the referrers tag schema, served as an ordinary tag. An upstream
`401` or `403` that survives the token flow (Docker Hub's answer for a repository that does not
exist or is private: `401` with `insufficient_scope`, even to a fresh anonymous token) is a 404
`NAME_UNKNOWN` (`Protocol::upstream_refused`), remembered for `negative_ttl`, never the
registry's challenge: a client sent a `WWW-Authenticate` would start its own token flow against
the cache, which has none.

**Checked** on 2026-11-29 against the OCI Distribution Specification (endpoints, the name, tag
and digest grammar, `Docker-Content-Digest` and `Content-Length` on `HEAD`, the error codes, the
referrers API and its tag fallback, `tags/list` pagination, redirects), the OCI Image
Specification's media types, Docker's token authentication specification, Docker Hub's pull
limit docs (a `GET` counts, a `HEAD` does not; `ratelimit-limit` and `ratelimit-remaining`, seen
as `100;w=3600` anonymously), the answers of Docker Hub, ghcr.io, quay.io, registry.k8s.io and
gcr.io (`HEAD` and small `GET`s), containerd's resolver (`Accept`, `HEAD` then `GET`, `ns`, next
host on 404 and on any status above 399) and `hosts.toml` docs, moby's mirror code, containers/image's
`Accept` list and `registries.conf` docs, distribution's proxy and error codes, Zot's mirroring
docs and Harbor's proxy cache docs (Harbor also checks a cached tag with `HEAD`, for the same
reason).

## Homebrew

Homebrew needs no protocol of its own. Its bottles are OCI blobs in ghcr.io's `homebrew/core`
repositories, which an `oci` cache serves as it serves any image's, and its JSON API is plain
files from formulae.brew.sh, which the `homebrew-api` preset of `http` serves. Both run under one
name, the API at `/api` (a longer prefix wins): [examples/homebrew.toml](examples/homebrew.toml).

| Path (below the name) | What | Class |
|---|---|---|
| `/api/internal/packages.<tag>.jws.json` and the other API files | the signed package list brew 7 reads (see *Generic HTTP*, `homebrew-api`) | mutable, 5 minutes, revalidated with the `ETag`; served as upstream sent it |
| `/v2/homebrew/core/<formula>/manifests/sha256:<hex>` | one bottle's manifest, by the digest the API names | immutable, verified against the digest |
| `/v2/homebrew/core/<formula>/manifests/<version>` | a manifest by tag, which brew asks for only when neither the API nor the formula's bottle block names a digest | mutable, the `oci` cache's `ttl` (10 minutes) |
| `/v2/homebrew/core/<formula>/blobs/sha256:<hex>` | a bottle, and Portable Ruby (`portable-ruby`) | immutable, verified against the digest |

**Clients.** brew 7 (checked in its source, tag 7.0.19, and on the test VMs):

| Setting | What brew does with it |
|---|---|
| `HOMEBREW_API_DOMAIN=https://homebrew.cache.example.org/api` | fetches `<value>/internal/packages.<bottle tag>.jws.json` there, with `--etag-compare`; if the cache fails, from formulae.brew.sh |
| `HOMEBREW_ARTIFACT_DOMAIN=https://homebrew.cache.example.org` | puts the value in place of `https://ghcr.io` in every bottle's and manifest's URL (`<value>/v2/homebrew/core/...`), and of `https://ghcr.io/v2` when the value's path starts with `/v2` (so `https://cache.example.org/v2/ghcr.io` reaches an `oci` cache at the root of its name by ghcr.io's own name). If the cache fails, brew tries ghcr.io itself, unless `HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK` is set. `brew vendor-install` fetches Portable Ruby the same way |
| `HOMEBREW_BOTTLE_DOMAIN` | not for this cache, see below |

The same `oci` cache is a ghcr.io mirror for container clients as well, set up as *OCI
registries* shows: containerd's `/etc/containerd/certs.d/ghcr.io/hosts.toml` with
`server = "https://ghcr.io"` and `[host."https://homebrew.cache.example.org"]`, podman's
`[[registry]] prefix = "ghcr.io"`, `location = "ghcr.io"` with a `[[registry.mirror]]` at
`location = "homebrew.cache.example.org/ghcr.io"`.

A cache whose default registry is not ghcr.io, under a path prefix, cannot serve brew: brew
writes `/v2` right after the value, so a registry's name never comes first. The `oci` cache's
`/llms.txt` entry gives the value that works for it, or none.

**What brew asks.** For each bottle, the manifest by the digest the API names (`Accept:
application/vnd.oci.image.manifest.v1+json`), whose `sh.brew.tab` annotation it reads, then the
bottle by its SHA-256, which the API also names and brew checks after the download. The cache
checks the same digest before it keeps the bottle, so a bottle it serves is one brew accepts.

**Credentials.** With `HOMEBREW_ARTIFACT_DOMAIN` set, brew sends no `Authorization` field with
bottles and manifests (without it, brew sends its anonymous `Bearer QQ==` to ghcr.io), and the
cache fetches with ghcr.io's own anonymous token flow. For a cache with `auth`,
`HOMEBREW_DOCKER_REGISTRY_TOKEN=<token>` makes brew send `Authorization: Bearer <token>` with them
(`HOMEBREW_DOCKER_REGISTRY_BASIC_AUTH_TOKEN`, base64 of `user:password`, a `Basic` one). brew
also sends it to ghcr.io when it falls back, so set `HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK=1`
beside a token. brew sends no credential with its API requests: admit the clients' network with
`anonymous_from` on the API cache, or leave that cache without `auth` (the files are public and
signed).

**Not through the cache.** brew 7 rewrites only ghcr.io's URLs (and those of its own
`glibc-bootstrap` releases on GitHub) with `HOMEBREW_ARTIFACT_DOMAIN`, although its manpage says
every download URL is prefixed: a source archive (`brew install --build-from-source`), a
formula's Ruby file for a source build (from raw.githubusercontent.com) and a cask's download
keep their own URLs (seen on the test VMs: the archive of `brew fetch --build-from-source jq`
came from github.com, the cache saw only the API request). A `glibc-bootstrap` release is asked
for at `<value>/Homebrew/glibc-bootstrap/releases/download/<tag>/<file>`, which the `oci` cache
answers 404, and brew falls back to github.com.

**Why not `HOMEBREW_BOTTLE_DOMAIN`.** brew takes a value that is not ghcr.io's as a mirror of
bottle files by name: it asks for `<value>/<formula>-<version>.<tag>.bottle[.<rebuild>].tar.gz`
(`jq-1.8.2.x86_64_linux.bottle.1.tar.gz`), with no digest in the path, and for the manifest at
`<value>/<formula>/manifests/sha256:<hex>` with `Bearer QQ==`. The `oci` cache answers both 404,
and brew prints "Bottle missing, falling back to the default domain" and downloads from ghcr.io
itself, past the cache (seen on the test VMs). Serving bottles by file name would need the
name-to-digest map the API holds.

**Not filtered.** The API files are signed, so no minimum release age applies (a held version
cannot be taken out of them). A version denylist entry refuses a bottle's manifest by tag or
digest, as for any image (`ghcr.io/homebrew/core/jq@sha256:<hex>`).

On the test VMs (`tests/e2e/homebrew.sh`, brew 7.0.19 on Linux, an 8-core client, `brew install
jq wget`, 14 bottles with their dependencies): straight from upstream 30.2 s; through the cache
cold 29.3 s (29 objects: 14 bottles, 14 manifests and the API file, and 95 upstream requests in
all with ghcr.io's token flow and its blob redirects to pkg-containers.githubusercontent.com),
warm 27.1 s with no upstream request, every bottle's SHA-256 equal to the direct install's and to
the API's, every formula poured. 16 parallel cold `brew fetch --deps jq wget` (22 bottles, each
with its own `HOMEBREW_CACHE`) took 15.6 s and fetched each of the 45 objects upstream once (86 MB
from ghcr.io, 4.3 MB of API from formulae.brew.sh). `brew vendor-install ruby` fetched Portable
Ruby through the cache, cold then warm.

## apk

`cachedaddy-proto-apk`, `type = "apk"`: a mirror by path of any number of Alpine apk repository
trees (Alpine Linux's, or a vendor's), each under its own path below the cache, with its own
upstream mirrors and path allowlist, for apk-tools 2 (Alpine 3.22 and older) and 3 (Alpine 3.23
and edge). A tree is any directory at or above repositories: Alpine's
`https://dl-cdn.alpinelinux.org/alpine` holds every branch (`v3.22`, `edge`), repository
(`main`, `community`, `testing`) and architecture. It shares with apt the repository paths,
upstream lists, allowlist patterns, the path's one spelling and proxy-mode matching (crate
`cachedaddy-mirror`; see *apt*). Pure configuration and classification; the core does
revalidation, stale on failure, coalescing and negative caching.
[examples/apk.toml](examples/apk.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `index_ttl` | `2m` | how long `APKINDEX.tar.gz` (and anything else the allowlist admits but packages) is fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `[[cache.repository]]` | at least one | a tree: |
| &nbsp;&nbsp;`path` | required | where it is served below the cache: `/alpine`, or `/`; segments of letters, digits and `-._~+` |
| &nbsp;&nbsp;`upstream` | required | the tree's root, `http` or `https`, no query, fragment or credentials; or a list of mirrors, tried in order on a connect error, a timeout or a 5xx |
| &nbsp;&nbsp;`paths` | `["/**/APKINDEX.tar.gz", "/**/Packages.adb", "/**/*.apk"]` | patterns below the tree it serves (as apt's); anything else (release images, minirootfs tarballs, `last-updated`) is 404 without asking upstream. `["/v3.22/**"]` serves one branch |
| &nbsp;&nbsp;`index_ttl` | the cache's | this tree's |

**Requests** are read as apt's (*apt*, Requests): GET and HEAD only (a write is 405), the path in
one spelling, the longest repository `path` wins, a directory is 404, the query is dropped.

| Path below the tree | Class |
|---|---|
| `…/APKINDEX.tar.gz`; `…/Packages.adb` | mutable, `index_ttl` |
| `…/<name>-<version>.apk` (the version usually ending in a build release, `-r<n>`) | immutable |
| anything else the allowlist admits | mutable, `index_ttl` |

The key is the tree's `path` plus the path below it; each upstream gets its base plus the path
below, `+` and `~` encoded. The stats group is the tree (`alpine`), and for a package its name
(`alpine/libstdc++`), split from the version at the last `-` followed by a digit, as apk splits
a `name-version`. No document is rewritten or synthesised.

**Signatures, and why nothing is verified by the cache.** A v2 `.apk` is three concatenated gzip
streams forming one tar archive: the signatures (`.SIGN.<algorithm>.<key>`), the control section
(`.PKGINFO`, with `datahash`, the SHA-256 of the data section) and the data section.
`APKINDEX.tar.gz` is signed the same way, inside the file, so it is served exactly as upstream
wrote it and apk checks it against the keys in `/etc/apk/keys`. The index's `C:` field for a
package is a hash of the package's metadata (the control section), not of the file, so no
document names a digest of the file the cache could check: a package is stored as fetched, and
apk authenticates it against the index and its own signature. apk-tools 3 reads the same
`APKINDEX.tar.gz` for a `v2` repository (the default type of a line in
`/etc/apk/repositories`); a `v3` repository's index is `<arch>/Packages.adb`, classified as an
index too, though Alpine publishes none yet (edge, 2026-11-30: 404). A repository line of type
`ndx` names its index file directly; one with another name than these two needs its own `paths`
pattern.

**Consistency.** apk reads each repository's `APKINDEX.tar.gz`, then packages by name and
version; a package is immutable (Alpine bumps `-r<release>` for every rebuild), so any index a
client holds finds its packages while the mirror keeps them, and there is no bond to keep. When
every upstream fails, the last good index is served (stale on failure), and the packages it names
that are cached.

**Clients**, with only the repository URL changed (the cache at `apk.cache.example.org`):

| Client | Setting |
|---|---|
| apk, `/etc/apk/repositories` | `http://apk.cache.example.org/alpine/v3.22/main` and `…/v3.22/community` (or the branch in use; `edge` likewise) |
| apk, one command | `apk add --repositories-file /dev/null -X http://apk.cache.example.org/alpine/v3.22/main <packages>` |
| apk-tools 3, `/etc/apk/repositories.d/*.list` | the same URLs, in a list file of its own |
| a Dockerfile | `RUN sed -i 's#https\?://dl-cdn.alpinelinux.org/alpine#http://apk.cache.example.org/alpine#' /etc/apk/repositories` |
| Alpine edge images (`https://cdn.alpinelinux.org/edge/main`) | a tree for `https://cdn.alpinelinux.org/edge` (`/edge`), or the `/alpine` tree's `edge` branch |
| as a proxy | `http_proxy=http://apk.cache.example.org/` with `http://` repository URLs of the configured upstream hosts, listed in the cache's `hosts`: matched against the upstreams' own paths, as apt's proxy mode; `https://` repositories cannot go through it (`CONNECT` is 405) |
| over HTTPS | `https://` repository URLs; a private CA in `/usr/local/share/ca-certificates` and `update-ca-certificates` |

**Choices.** `index_ttl` defaults to two minutes, as apt's `release_ttl`: a burst of `apk update`s
asks upstream once. The default `paths` serve indexes and packages at any depth and nothing else.
Dated snapshots of an index (serving the index as it was on a past day) are not offered: they would
need a history of indexes the cache does not keep.

**Checked** on 2026-11-30: apk-tools' manual pages (`apk-v2(5)`: three gzip streams, one tar
archive, `.SIGN.` files first, the control section's `datahash`; `apk-package(5)`: the `C:`
field is the "hash of the package meta data", present only in the index, used to "authenticate
and verify the package against an index"; a `name-version` splits at the last `-[0-9]`; the
version rule ending in an optional `-r{number}`; `apk-repositories(5)`: `/etc/apk/repositories`
and `repositories.d/*.list`, the `v2`, `v3` and `ndx` types, `$base_url/$arch/APKINDEX.tar.gz`,
`$base_url/$arch/Packages.adb` and `$base_url/$arch/$name-$version.apk`); Alpine's images on
the test VMs: 3.22 (apk-tools 2.14.13), 3.23 (apk-tools 3.0.9) and edge (apk-tools 3.0.7, repositories on `https://cdn.alpinelinux.org/edge/`), all reading
`APKINDEX.tar.gz`; dl-cdn.alpinelinux.org's tree (`edge/` and `v3.x/` branches, `MIRRORS.txt`,
`last-updated`; an `ETag` and `Last-Modified` on each index; no `Packages.adb` on edge).

## crates

`cachedaddy-proto-crates`, `type = "crates"`: a read-only pull-through cache of a cargo sparse
registry, R7. By default it fronts crates.io (`index.crates.io` and `static.crates.io`); it can
also front any other registry that speaks the sparse protocol. The plugin is pure configuration
and classification. The core does revalidation, stale on failure, coalescing, negative caching
and verification. [examples/crates.toml](examples/crates.toml) is a complete configuration,
checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `index` | `https://index.crates.io` | the sparse index's base URL, with or without cargo's `sparse+` (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `download` | `https://static.crates.io/crates` for crates.io's index; required for any other | the upstream's download template: the `dl` of its `config.json`. It takes cargo's markers (`{crate}`, `{version}`, `{prefix}`, `{lowerprefix}`, `{sha256-checksum}`); a template with none gets `/{crate}/{version}/download` appended, as cargo does |
| `api` | `https://crates.io` for crates.io's index; none for any other | the upstream's web API: the `api` of its `config.json` |
| `index_ttl` | `1m` | how long `config.json` and each index file are fresh before they are revalidated |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `online` | `pass-through` | `cargo search`: `pass-through` forwards it uncached; `refuse` answers 404 and leaves `api` out of `config.json` |
| `auth_required` | `false` | whether the cache's `config.json` says `auth-required`, which makes cargo send its token on every request. Set it when the cache admits only authenticated clients |

`download` and `api` have to be settings because a plan does no I/O: the cache cannot read the
upstream's `config.json` before it builds a crate request. A private registry's token goes in
the core's `fetch.headers` (`authorization = "<token>"`; cargo sends a registry token as the bare
value). It is a `Secret`, sent only to the upstream's own origin. Anyone the cache admits can
read whatever the token can read, so such a cache needs an `allow` list or auth.

**Requests.** A name may hold what cargo accepts, in ASCII: letters, digits, `-` and `_`, at most
256 characters. A version must start with a digit, then letters, digits, `.`, `-` or `+`;
`%2B` is read as `+`. Any other path is 404, never asked upstream.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET /index/config.json` (or `/config.json`) | mutable (`index_ttl`), rewritten | `/index/config.json` | `<index>/config.json` |
| `GET /index/<prefix>/<name>` (or at the root): `1/a`, `2/ab`, `3/a/abc`, `se/rd/serde`, the prefix matching the name | mutable (`index_ttl`) | `/index/<prefix>/<name>` | `<index>/<prefix>/<name>` |
| `GET /crates/<name>/<version>/<sha256>/download` | immutable, verified against `<sha256>` | `/crates/<name>/<version>/<sha256>`, hex lowercase | `download` filled in |
| `GET /crates/<name>/<version>/download` | immutable, checked by length only | `/crates/<name>/<version>` | the same (404 when `download` needs `{sha256-checksum}`) |
| `GET /api/v1/crates?q=...` (`cargo search`) | pass-through (404 with `online = "refuse"` or no `api`) | | `<api>/api/v1/crates?...`, with the client's `Accept` |
| any other `/api/` read (owners, `/me`) | 404 | | |
| `PUT`/`POST`/`DELETE` anything (publish, yank, unyank, owner changes) | 405 with `Allow: GET, HEAD` (R43) | | |

Index requests go upstream with cargo's own `Accept: text/plain` and `cargo-protocol:
version=1`, so a registry that recognises sparse clients by that header answers the cache as it
answers cargo. Index and crate paths take no query, since cargo sends none. A request's stats
group is its crate name, in lowercase.

**Layout.** The index is served at two places, which share one entry per file:
- under `/index/`, which R7 asks for and which existing crates mirrors' clients often use
  (`sparse+https://<cache>/index/`);
- at the cache's root (`sparse+https://<cache>/`).

The two never collide. An index file's first directory is `1`, `2`, `3` or two characters long,
so it is never `crates`, `api` or `index`.

**Rewrite.** Only `config.json` is rewritten:
- `dl` becomes `<base_url>/crates/{crate}/{version}/{sha256-checksum}/download`;
- `api` becomes `<base_url>`, or is removed when search is refused or no `api` is configured;
- `auth-required` is set from the cache's own `auth_required`, or removed.

Every other key is kept, so a field cargo adds later still reaches it. The rewritten document is
served as `application/json` and keeps the upstream's `Last-Modified`. A `config.json` that is
not a JSON object with a string `dl` is answered 502. Like every rewritten document, it is stored
once per alias.

**Integrity.** Cargo verifies every crate against the `cksum` in the crate's index entry. With
`{sha256-checksum}` in the cache's `dl`, cargo puts that digest in the path of every download.
The plan carries it as `expected_digest`, so the core refuses to store, or to finish serving, a
crate that does not match (R21). This happens on the first fetch and needs no index parse.
kellnr does the same check against its cached index, and panamax has a `verify` step.

The checksum is part of the key. A fetch that names a wrong digest fails only the clients that
named that digest: a client naming the right one is in a fetch of its own, and both entries
share one blob, stored by content. Had they shared a key, a client could forge a checksum and
fail every honest client coalesced onto its fetch (a request's digest is trusted only as far as
that, see `Protocol::request_checksums`).

The path without a checksum (`/crates/<name>/<version>/download`) is cargo's default shape,
panamax's first route and a common mirror `dl`, so a client still holding an old
`config.json` keeps working. It is an entry of its own. A miss through it is checked only by
length, and the client's own `cksum` check covers the rest.

Index files carry no URLs and are never rewritten (R21), so their bytes and `ETag`s are
upstream's.

**Freshness.** Cargo keeps each index file it reads, with its `ETag` (or its `Last-Modified`
when there is no `ETag`). On every resolution that goes to the network it asks again with
`If-None-Match` (or `If-Modified-Since`). Within `index_ttl` the cache answers those 304 itself,
with no upstream call; after that it revalidates upstream with the stored `ETag`.

The TTL is a minute (R7). It bounds how long a newly
published version takes to show up through the cache. Upstream headers don't help: cargo ignores
`Cache-Control`, and crates.io's CDN sends `max-age=600` but is purged on publish. A longer TTL
would hold up `cargo publish` workflows that depend on the crate they just published. A shorter
one buys nothing, because cargo's revalidations are answered locally either way. `config.json`
has the same TTL; cargo fetches it once per run, without validators.

A 404, 410 or 451 is how a registry says a crate does not exist (cargo treats all three as "not
found"). A 404 is remembered for `negative_ttl`, so cargo's `-`/`_` spelling probes for a
missing name do not each go upstream.

No guard against an older answer (`Protocol::older`) is used. A `Last-Modified` comparison would
leave a cache in front of a registry restored from backup stuck on stale files, and the
one-minute TTL already limits how long a lagging CDN node can matter.

**Compression.** `config.json` and the index files are compressible (`compressible`: every
mutable plan). index.crates.io serves them uncoded even when asked for zstd, brotli or gzip (it
is S3 behind a CDN), so the core stores them plain and derives the codings itself. Cargo asks
with libcurl's `accept_encoding("")`, which offers every coding its libcurl was built with, and
decodes what it gets. Crate files never travel coded: they are gzipped tars that cargo checks
byte for byte.

**Web API.** Every call except search sends the user's token, which the cache never forwards
(R22), so none of them could work through it. They are refused without asking upstream: writes
with 405, reads with 404. Each refusal is worded the way the API words its own errors, `{"errors":
[{"detail": "..."}]}`, which cargo prints (`Protocol::error_document`, for `/api/` paths only).
Errors on index and crate paths keep the core's plain text, which cargo prints as the body of a
failed request. With source replacement, cargo's publishing commands already refuse a replaced
source and need `--registry crates-io`, which goes to crates.io itself.

Search is forwarded because it is anonymous and read-only; kellnr forwards it too. panamax names
itself as `api` and implements none of it, so `cargo publish` against it fails confusingly.

**Clients.** Any cargo with sparse registries (1.68 or later) works, pointed at the cache's URL
as a sparse registry. Plain `http` works too: cargo 1.100.0 took `sparse+http://` without a flag
on the test VMs. Over plain HTTP, though, cargo asks to upgrade to HTTP/2 (`Upgrade: h2c`),
which the core's listeners do not do (they speak HTTP/2 on plain TCP only from its connection
preface; see *TLS and access* for why there is no upgrade), so it stays on HTTP/1.1, without
multiplexing. Serve cargo over HTTPS where cold resolutions matter. On the test VMs, a direct
cold fetch of a 132-crate tree took 2.4 s with HTTP/2 and 7.7 s with
`CARGO_HTTP_MULTIPLEXING=false`; through the plain-HTTP cache it took 9.2 s cold and 0.9 s warm
(`tests/e2e/crates.sh`). The protocol is the difference, not the cache: cargo's HTTP client
allows two connections per host (`set_max_host_connections(2)` in `http_async.rs`), so over
HTTP/1.1 at most two of the cold run's 304 requests are in flight at once, each waiting for an
upstream round trip through the cache (9.2 s over 152 pairs is about 60 ms each). Over HTTP/2
they share one connection without that limit. The warm run is the same HTTP/1.1 with no
upstream behind each request, and takes 0.9 s.

| Client | Setting |
|---|---|
| cargo, source replacement (recommended) | In `.cargo/config.toml` or `$CARGO_HOME/config.toml`: `[source.crates-io]` with `replace-with = "cache"`, and `[source.cache]` with `registry = "sparse+https://crates.cache.example.org/index/"`. Cargo has no environment variable for `[source]`; `cargo --config 'source.crates-io.replace-with="cache"' --config 'source.cache.registry="sparse+..."'` sets it for one command. `Cargo.lock` keeps naming crates.io (`registry+https://github.com/rust-lang/crates.io-index`), so lockfiles work unchanged between direct and cached builds, and the checksums match |
| cargo, a named registry | `[registries] cache = { index = "sparse+https://crates.cache.example.org/index/" }` (or `CARGO_REGISTRIES_CACHE_INDEX`). Then either `replace-with = "cache"` under `[source.crates-io]` as above, or `registry = "cache"` on each dependency, for a private registry fronted by the cache. Only a dependency named this way records the cache's URL in `Cargo.lock` (`registry+sparse+https://...`), so that URL must stay stable (R15) |
| `CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse` | Sparse has been the default since cargo 1.70, and this variable only chooses how cargo reaches crates.io directly, not the cache. A replaced crates.io uses its replacement's protocol, taken from the `sparse+` URL |

**Checked** on 2026-11-29:
- The Cargo book's *Registry Index*:
  - `config.json` keys `dl`, `api` and `auth-required`;
  - the `dl` markers, and the `/{crate}/{version}/download` appended when there are none;
  - the `1`/`2`/`3/{c}`/`{ab}/{cd}` layout of lowercased names, and `cksum`;
  - `yanked` is the only field that changes;
  - caching by `ETag` (preferred) or `Last-Modified`;
  - 404, 410 or 451 for a missing crate;
  - the `config.json` probe and its 401.
- The Cargo book's other chapters:
  - *Source Replacement*: `replace-with`, `registry`, and `--registry` for publishing commands;
  - *Registries*: `[registries]`, `CARGO_REGISTRIES_<name>_INDEX`, and the lockfile recording a
    registry's URL;
  - *Web API*: endpoints, methods, `{"errors":[{"detail"}]}`, and search's `q` and `per_page`;
  - *Configuration*: `source.*` has no environment variable; `registries.crates-io.protocol`.
- RFC 2789: the sparse index, conditional requests, and 404/410/451.
- cargo's source at master `dbaabd2`:
  - `http_remote.rs`: `cargo-protocol: version=1` and `Accept: text/plain`; `If-None-Match` from
    a stored `etag`, or `If-Modified-Since` from `last-modified`; `config.json` fetched uncached;
  - `download.rs`, with cargo-util's `crate_url` and `make_dep_path`: the markers, `{prefix}`
    from the name as written, index paths from the lowercased name, and the sha256 check;
  - `http.rs`: `accept_encoding("")`.
- panamax:
  - `serve.rs`: the sparse index at `/index/`, `/crates/{crate}/{version}/download`, and its own
    `{prefix}/{crate}/{version}/{crate}-{version}.crate`;
  - `crates_index.rs`: `config.json` rewritten with `dl` and `api`.
- kellnr:
  - `config_json.rs`: its crates.io proxy has no `api`, and an `auth-required` of its own;
  - `cratesio_api.rs`: a crate checked against the index's `cksum`, 502 on a mismatch, and search
    forwarded;
  - `proxy.rs`: an identifying `User-Agent` for crates.io.
- index.crates.io, with `HEAD` and small `GET`s:
  - `config.json` is `{"dl":"https://static.crates.io/crates","api":"https://crates.io"}`;
  - index files are `text/plain` with an `ETag`, a `Last-Modified` and `Cache-Control:
    public,max-age=600`, and no `Content-Encoding` whatever was asked;
  - a missing or uppercase name is 404.
- static.crates.io, with `HEAD` and small `GET`s:
  - `/crates/<name>/<version>/download` is 200 `application/gzip`, `immutable`;
  - names are case-sensitive: `Inflector` is 200 and `inflector` 404;
  - `0.14.2+1.5.1` and `%2B` are both 200, `%2b` is 403;
  - a missing version is 404.

## Composer

`cachedaddy-proto-composer`, `type = "composer"`: a read-only pull-through cache of a Composer
repository's metadata v2 and of the dist archives it names, R8. By default it fronts Packagist
(`repo.packagist.org`, with its API on `packagist.org`); it can front any Composer 2 repository
(one whose `packages.json` has a `metadata-url`). The plugin is pure configuration,
classification, the `packages.json` rewrite and the dist mirror's lookup in a metadata file; the
core does revalidation, stale on failure, coalescing, negative caching, verification and the
fetch of the metadata a mirror request depends on. [examples/composer.toml](examples/composer.toml) is a
complete configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://repo.packagist.org` | the repository: where `packages.json`, `/p2/` and `/lists/` are |
| `api` | `https://packagist.org` for Packagist; none for any other upstream | where the online endpoints go |
| `metadata_ttl` | `10m` | how long `packages.json`, each metadata file and each filter list are fresh before they are revalidated |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `online` | `pass-through` | the online endpoints: `pass-through` forwards them uncached; `refuse` leaves them out of `packages.json` and answers 404 |
| `dist_hosts` | none | hosts besides GitHub whose archives go through the cache (`gitlab.com`, `bitbucket.org`, a vendor's host), exact names with an optional port |
| `codeload` | `https://codeload.github.com` | where GitHub archives are fetched from |

**Requests.** A package name is Composer's: lowercase `<vendor>/<name>`, letters and digits with
`_`, `.` or `-` between them. Any other path is 404, never asked upstream.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET /packages.json` | mutable (`metadata_ttl`), rewritten | `/packages.json` | `<upstream>/packages.json` |
| `GET /p2/<vendor>/<name>.json`, `~dev.json` | mutable (`metadata_ttl`), `older` by `Last-Modified` | the path | `<upstream>/p2/...` |
| `GET /lists/<list>/<file>.json` (the filter list's `summary-url`) | mutable (`metadata_ttl`) | the path | `<upstream>/lists/...` |
| `GET /dists/<vendor>/<name>/<version>/<reference>.<type>` (the dist mirror) | dependent on `/p2/<vendor>/<name>.json`, or `~dev.json` for a dev version | | the archive the metadata names, below |
| ... a GitHub archive by commit | immutable | `/dists/github/<owner>/<repo>/<commit>`, lowercase | `<codeload>/<owner>/<repo>/legacy.zip/<commit>` |
| ... an archive on one of `dist_hosts` | immutable, verified against the metadata's `shasum` when it gives one | `/dists/url/<sha1 or ->/<scheme>/<host>/<path>[?query]` | the version's `dist.url` |
| `GET /search.json`, `/packages/list.json`, `/providers/<vendor>/<name>.json` | pass-through (404 with `online = "refuse"` or no `api`) | | `<api>/...`, with the query |
| `POST /downloads/` (install notifications), `GET` or `POST /api/security-advisories/` (`composer audit`) | pass-through, with the client's `Content-Type` | | `<api>/...` |
| any other write | 405 (R43) | | |

**`packages.json` rewrite.** Every URL Composer reads from it names the cache, through the alias
the client used:
- `metadata-url` becomes `<base_url>/p2/%package%.json`. It is written absolute: Composer
  resolves a root-relative URL against the repository's origin only, which would lose a
  `path_prefix` (`ComposerRepository::canonicalizeUrl`; Satis prefixes its own path for the same
  reason).
- `mirrors` becomes the cache alone, as the preferred dist mirror:
  `[{"dist-url": "<base_url>/dists/%package%/%version%/%reference%.%type%", "preferred": true}]`.
  Upstream's mirrors are dropped: one of them preferred would be tried before the cache.
- `notify-batch`, `search`, `list`, `providers-api` and `security-advisories.api-url` become the
  cache's, when the upstream has them and `online` is `pass-through`; with `refuse` they are
  removed. Composer refuses `security-advisories` without an `api-url` unless the repository
  lists its packages, so the cache then adds `available-package-patterns: ["*/*"]`, which names
  every package: advisories still come with each package's metadata.
- `filter.summary-url` (Packagist's malware list summary) becomes the cache's when it is a
  `/lists/` file of the upstream, and is removed otherwise; `filter.api-url` is removed.
- The Composer 1 keys (`providers-url`, `provider-includes`, `providers-lazy-url`) and
  `metadata-changes-url` (the feed mirrors poll) are removed. Packagist stopped serving
  Composer 1 in September 2025.

Every other key is kept. A `packages.json` that is not a JSON object with a `metadata-url` is
answered 502.

**Metadata.** `/p2/` files are served as upstream sent them, byte for byte: every `dist.url` and
`source` stays upstream's. Nothing in them names the cache, so every alias shares one entry.

**The dist mirror.** How Composer uses it (Composer 2.11.3's source):
- `ComposerRepository` reads the root `mirrors` once, and `createPackages` sets that list on
  every package of the repository, replacing any per-version `dist.mirrors`.
- `Package::getUrls` lists `dist.url` first and puts a preferred mirror before it;
  `FileDownloader` tries them in order. An HTTP 4xx moves on to the next URL at once, printing
  `Failed downloading <package>, trying the next URL (404: ...)`; a 500, 502, 503 or 504 is
  retried three times, half a second apart, first. A refused connection is retried by the HTTP
  client (`CurlDownloader`, with a delay) and then moves on the same way. When every dist URL fails,
  Composer falls back to the package's `source` (a git clone). The `shasum`, when the metadata
  gives one, is checked whichever URL served the file.
- `Util/ComposerMirror::processUrl` fills the placeholders: `%package%` the name; `%version%`
  the normalized version (`3.9.0.0`, `dev-main`, `3.9999999.9999999.9999999-dev`), its MD5 when
  it holds a `/` (only a branch name does); `%reference%` the dist reference, its MD5 unless it
  is lowercase hex, empty when there is none; `%type%` the dist type.

So a mirror request names a version but not its origin. The protocol classifies it dependent
(see *The fetcher*): its dependency is the package's metadata file, `~dev.json` when the version
is a dev one (it starts with `dev-` or ends with `-dev` or `.dev`, composer/semver's
`parseStability`, or is a hashed branch name), since Packagist keeps branches apart from tagged
releases. `resolve` takes the first version whose `dist.reference` is the request's and whose
`dist.type` is its type (in a minified file a version without a `dist` of its own has the
previous version's, so the first match is the one). That version's `dist.url` is served when it
is a GitHub archive by commit (`https://api.github.com/repos/<owner>/<repo>/zipball/<commit>`,
Packagist's URL for every GitHub package, Composer's `GitHubDriver`) or a URL on one of
`dist_hosts`. Anything else is 404, and Composer fetches the `dist.url` itself: an archive on a
host the cache does not serve, a reference no version has (a hashed one included), a dependency
that is not there.

The metadata file is the entry Composer itself just read through the cache, so a cold install
costs one extra request per package only when a lock is installed with nothing cached yet. Where
the lookup leaves room, the choices:
- **A fresh metadata file without the reference** is 404, not revalidated first: a newer release
  than the cached file shows within `metadata_ttl`, and meanwhile Composer takes the `dist.url`.
  Revalidating on a miss would let any client send the cache upstream at will with made-up
  references.
- **Dev versions** are looked up in `~dev.json` only; a branch's reference moves on as it gets
  commits, and a lock naming an old one falls back to the `dist.url` (GitHub's archive of that
  commit) like any reference the metadata no longer has.
- **Upstream down**: a stale metadata file still resolves the request (stale on failure); with
  nothing cached the answer is 502, which Composer retries and then leaves for the `dist.url`.

**Dists.** A GitHub archive is fetched from `codeload.github.com/<owner>/<repo>/legacy.zip/
<commit>`, where `api.github.com`'s `zipball` redirects (checked 2026-11-29: the same file), so
no request goes to GitHub's API and no token or rate limit applies. An archive by commit never
changes, so it is immutable. Its key leaves out the package name and the version and is
lowercase (GitHub's names are case-insensitive), so packages built from one repository share it.
Packagist gives no `shasum` for GitHub archives (Composer checks none, with or without the
cache); an archive on another host is verified against the SHA-1 the metadata gave, which is
part of its key, so a wrong one fails alone.

**Why a mirror, not a rewritten dist URL** (the owner's decision, 2026-11-29; the first version
rewrote every `dist.url` in `/p2/` to the cache, as Satis does for the archives it builds). With
the mirror, a lock records upstream's URLs and the cache only as a mirror, so the cache is never
a package's only way in. The consequences (the first three seen with Composer 2.11.3 on the test
VMs):
- a `composer.lock` resolved through the cache has the same `dist.url`, versions, references,
  `shasum`s and content hash as a direct resolution's; it adds `dist.mirrors` naming the cache
  (`ArrayDumper`) and a `notification-url` naming the cache (`notify-batch`).
- `composer install` from that lock with the cache unreachable takes every archive from its
  `dist.url`, not from `source`, after its HTTP client's retries against the cache and one
  warning line per package: 13.3 s for the test project's 75 packages, against 1.4 s warm through
  the cache.
- `composer update --lock` through the cache adds the cache's mirror to a lock resolved directly:
  `LockTransaction::updateMirrorAndUrls` copies the repository's mirrors onto each locked package
  of the same name and version (whatever its dist host), so an existing project moves onto the
  cache without re-resolving.
- every archive the cache does not serve costs a 404 from the cache and one warning line before
  Composer fetches it itself.
- the mirror template in `packages.json` and in locks must stay stable (R15); a lock naming an
  old one still installs, from the `dist.url`.

An nginx proxy can do the same lookup (`/dists/%package%/%reference%.%type%`, metadata then
`~dev.json`, as two subrequests); Aliyun's public Composer mirror serves the same shape of
`mirrors` (checked 2026-11-29: `dist-url` `.../dists/%package%/%reference%.%type%`, preferred,
`dist.url` left upstream's, an unknown reference answered 404). The cache adds `%version%` so one
lookup finds the right file.

**Freshness.** Composer stores each metadata file with its `Last-Modified` and asks again with
`If-Modified-Since` on every run; within `metadata_ttl` the cache answers that 304 itself.
Packagist's CDN serves them with `max-age=900`. Ten minutes bounds how long a new release takes to
show through the cache; shorter would make cold resolutions wait on upstream more often, and
Composer's own revalidations are answered locally either way. A metadata file whose
`Last-Modified` is older than the cached one's is not taken (`Protocol::older`): Packagist tells
mirrors that a lagging node can serve an outdated file. A 404 means the repository has no such
package, and Composer asks for many (every `~dev` file of a stable requirement); it is remembered
for `negative_ttl`.

**Compression.** `packages.json`, the metadata files and the filter lists are compressible: the
core asks Packagist for zstd, brotli or gzip, stores what it sends, and serves each client the
best coding it accepts (Composer's curl accepts every coding its libcurl has). Archives never
travel coded.

**Clients.** Composer 2 (2.11.3, with PHP 8.5 from Ubuntu's archive, on the test VMs;
`tests/e2e/composer.sh`). A project requiring laravel/framework, guzzle, monolog and
haydenpierce/class-finder (75 packages, 8 MB of archives, one of them on GitLab, served with
`dist_hosts = ["gitlab.com"]`) resolved and installed in 7.5 s straight from Packagist and 7.8 s
cold through the plain-HTTP cache; it installed warm from the lock in 1.4 s and resolved again
warm in 2.9 s. A cold resolution is 160 requests (packages.json, 83 metadata files, 75 mirror
requests and the install notification) and 160 upstream fetches: each mirror request found its
metadata file already cached, from Composer's own read of it. 16 parallel cold resolutions with
their own `COMPOSER_HOME` made 2560 requests and 175 upstream fetches: one per object (159) and
the 16 notifications. A second resolution with the same `COMPOSER_HOME` asks every metadata file
with `If-Modified-Since`, answered 304 by the cache. The locks through the cache name
`api.github.com` (74) and `gitlab.com` (1) as the direct one does; no request through the cache
reaches GitHub's API.

| Client | Setting |
|---|---|
| Composer, every project of a user | `composer config -g repos.packagist composer https://composer.cache.example.org`: it replaces the default `packagist.org` repository (`repos.packagist` is its old name). It writes `$COMPOSER_HOME/config.json`; Composer has no environment variable for a repository, so a container sets `COMPOSER_HOME` to a directory holding that file |
| Composer, one project | in `composer.json`: `"repositories": [{"type": "composer", "url": "https://composer.cache.example.org"}, {"packagist.org": false}]` |
| Plain HTTP | `composer config -g secure-http false` as well: Composer refuses `http://` URLs otherwise, and `secure-http` has no environment variable. It then warns once per host |

**Checked** on 2026-11-29:
- Composer's documentation: *Repositories* (`metadata-url` and `~dev`, `If-Modified-Since` and
  `Last-Modified`, 404 for a missing package, `available-packages(-patterns)`, `providers-api`,
  `list`, `filter` and its `summary-url`, `notify-batch`), *Config* (`secure-http`, no
  environment variable for it), *CLI* (`config -g`, `repos`).
- Composer 2.11.3's source:
  - `ComposerRepository`: the `packages.json` keys it reads (`mirrors` with `dist-url` and
    `preferred`, read once), `canonicalizeUrl`, the `security-advisories` check,
    `createPackages` setting the repository's mirrors on every package (per-version mirrors
    replaced), and `asyncFetchFile` sending `If-Modified-Since` and taking 404 as no package;
  - `Package::getUrls` (`dist.url` first, a preferred mirror put before it);
  - `FileDownloader`: the URLs tried in order, a 4xx moving on at once and a 5xx retried three
    times first, the warning it prints; `CurlDownloader` retrying a refused connection itself (and `DownloadManager` falling back
    to `source` when every dist URL failed),
    `shasum` checked only when not empty whichever URL served the file, its cache keyed by the
    URL's SHA-1;
  - `LockTransaction::updateMirrorAndUrls` (`update --lock` copies the repository's mirrors onto
    each locked package of the same name and version; it changes a dist URL only on GitHub,
    GitLab or Bitbucket), `UpdateCommand` (`--lock` sets it), `ArrayDumper` (`dist.mirrors` in
    the lock), `Locker` (drops `version_normalized` from the lock),
    `Util/ComposerMirror::processUrl` (the placeholders, and when a version or reference is
    hashed with MD5);
  - `Config` (`repositories.packagist` is `packagist.org`; no environment variable for
    `secure-http`), `CurlDownloader` (HTTP/2 only for `https`, `CURLOPT_ENCODING ""`),
    `HttpDownloader` (12 parallel requests);
  - the VCS drivers' dist URLs: GitHub's `zipball`, GitLab's `archive.zip?sha=`, Bitbucket's
    `get/<ref>.zip`.
- Packagist's API documentation: metadata v2, `~dev.json`, the minified form, `If-Modified-Since`,
  the change feed's "make sure `Last-Modified` is at least the change's time", the security
  advisory API, and its limits (at most 10 concurrent requests, 20 for static files, an
  identifying `User-Agent`).
- composer/semver 3.6.0 (the version Composer 2.11.3 locks): `VersionParser::parseStability`,
  a version starting with `dev-` or ending with `-dev` or `.dev` is a dev one. composer/
  metadata-minifier: `expand` takes a version's missing keys from the version before.
  Packagist's `V2Dumper`: development versions (branches) go to `~dev.json`, tags to `.json`.
- composer/mirror (Packagist's mirroring code): it mirrors metadata only (no archives), revalidates
  with `If-Modified-Since` and retries a file older than the change it knows of. Satis:
  `ArchiveBuilder` sets each dist URL to its own archive, with a SHA-1, and writes no `mirrors`;
  `PackagesBuilder` writes `metadata-url` with its own path.
- Public mirrors' `packages.json` (2026-11-29): Aliyun's names a preferred `dist-url`
  `https://mirrors.aliyun.com/composer/dists/%package%/%reference%.%type%`, leaves each
  `dist.url` upstream's in its `/p2/` files, serves an archive by reference and answers 404 for
  an unknown one; Tencent's names no mirror. An nginx proxy can do the same lookup in two
  subrequests (njs).
- A GitLab-hosted package on Packagist (haydenpierce/class-finder): its `dist.url` is GitLab's
  `api/v4/projects/<owner>%2F<project>/repository/archive.zip?sha=<commit>`, with no `shasum`.
- repo.packagist.org: `packages.json` and `/p2/monolog/monolog.json` (`Last-Modified`, a weak
  `ETag`, `max-age=900`, gzip); `api.github.com/.../zipball/<commit>` answers 302 to
  `codeload.github.com/<owner>/<repo>/legacy.zip/<commit>`, which serves the archive for any
  case of the names.

## Conda

`cachedaddy-proto-conda`, `type = "conda"`: a read-only pull-through cache of the conda channels
below one upstream: `https://conda.anaconda.org` for conda-forge, bioconda and the other community
channels, `https://repo.anaconda.com` for Anaconda's `defaults` (`pkgs/main`, `pkgs/r`,
`pkgs/msys2`), or any host that lays channels out the same way. One cache per upstream.
[examples/conda.toml](examples/conda.toml) is a complete configuration, checked by
`check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | required | the URL channels are below: `<channel>/<subdir>/<file>` is fetched from `<upstream>/<channel>/<subdir>/<file>` (credentials go in `fetch.headers`) |
| `channels` | `[]`: every channel | the channels served, each as its path below the upstream (`conda-forge`, `pkgs/main`); a listed channel's labels (`conda-forge/label/broken`) with it; any other is 404 |
| `repodata_ttl` | `10m` | how long repodata in every form and `channeldata.json` are fresh |
| `shard_index_ttl` | `1m` | how long a subdir's shard index is fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

A channel is one path segment or several (`conda-forge`, `pkgs/main`, `conda-forge/label/rc`); a
subdir is `noarch` or `<platform>-<arch>` (`linux-64`, `osx-arm64`, `win-64`, `linux-aarch64`,
`emscripten-wasm32`).

| Request (`GET`, `HEAD`) | Class | Upstream |
|---|---|---|
| `/<channel>/<subdir>/repodata.json`, `current_repodata.json`, `run_exports.json` | mutable (`repodata_ttl`), compressible | the same path |
| the same with `.zst` or `.bz2`; `/<channel>/<subdir>/repodata.jlap` | mutable (`repodata_ttl`) | the same path |
| `HEAD` of any of those repodata paths | passed through (a `HEAD` upstream, nothing stored) | the same path |
| `/<channel>/channeldata.json` | mutable (`repodata_ttl`), compressible | the same path |
| `/<channel>/<subdir>/repodata_shards.msgpack.zst` | mutable (`shard_index_ttl`) | the same path |
| `/<channel>/<subdir>/<sha256>.msgpack.zst`, or `/<channel>/<subdir>/shards/<sha256>.msgpack.zst` | immutable, verified against `<sha256>` | the same path |
| `/<channel>/<subdir>/<name>-<version>-<build>.conda` or `.tar.bz2` | immutable, verified against its shard's `sha256` | the same path |
| `/<channel>/<subdir>/_shard/<name>` (the cache's own) | planned from the shard index (`Class::Dependent`): the shard of `<name>` | the shard's path |
| any other method | 405 | |
| anything else (a query, another file, a channel not in `channels`) | 404 | |

The key is the path. Repodata names each package by its file name, relative to its subdir, so no
document is rewritten; a channel whose repodata sets an absolute `base_url` (CEP 15) would send
clients past the cache, and none of anaconda.org's does.

**Repodata.** `repodata.json` lists every package of a subdir with its `sha256`, `md5`, `size`,
`depends` and, for most, `timestamp` (milliseconds since 1970). It is large: on 2026-12-04
conda-forge's `linux-64/repodata.json` was 477 MB plain and 61 MB as `repodata.json.zst`
(64 MB as `.bz2`), its `noarch` 199 MB plain, and `pkgs/main`'s `linux-64` 139 MB. anaconda.org
serves it gzip-coded with a weak `ETag`, the `.zst` and `.bz2` files plain with a strong one,
all with `Cache-Control: max-age=1200`; repo.anaconda.com with `max-age=30`. conda, mamba and
micromamba ask for `repodata.json.zst` first and fall back to `repodata.json`; `current_repodata.json`
is a smaller copy with only each package's newest builds. The plain JSON forms are compressible
(the core stores the coding upstream sent and derives the others, see *The fetcher*); the `.zst`
and `.bz2` files are compressed already and travel as they are. Each is fresh for `repodata_ttl`,
then revalidated with its validators, so a subdir that has not changed costs a 304. Repodata is
never read or parsed by the cache: whole, conda-forge's would not fit any sensible memory cap.
micromamba sends a `HEAD` for `repodata.json.zst` in each subdir before it decides whether to use
shards or which form to fetch; cached like a `GET`, that probe filled 91 MB of linux-64's and
noarch's `.zst` on the test VMs that no client then asked for (and would again whenever a
revalidation found them changed). So a `HEAD` of a repodata path is passed through: one small
upstream request, nothing stored.

**JLAP.** conda can fetch `repodata.jlap`, a log of JSON patches to `repodata.json`, with `Range`
requests for its tail (an experimental option of conda's, not its default). Neither anaconda.org
nor repo.anaconda.com publishes one (404 on 2026-12-04 for conda-forge's and `pkgs/main`'s). The path is served as a mutable document when a channel
has one (the core answers ranges from the stored entry), else 404 is remembered and conda falls
back to the whole file.

**Sharded repodata** (CEP 16). A subdir's `repodata_shards.msgpack.zst` (zstd-compressed
MessagePack) maps each package name to the SHA-256 of its shard, `<shards_base_url><sha256>.msgpack.zst`
(relative to the index), which holds that package's records as `repodata.json` has them
(`packages`, `packages.conda`, `removed`), digests as bytes. On 2026-12-04 conda.anaconda.org
served them for conda-forge and bioconda (conda-forge's `linux-64` index: 584 KB, 14,393 packages;
numpy's shard 65 KB), with `shards_base_url` empty, so shards sit beside the index; repo.anaconda.com
served none (404). conda (with the libmamba and rattler solvers), mamba 2.6 and later, and pixi use
shards by default where a channel has them, and fetch only the shards of the packages a solve
needs instead of the whole repodata. A shard is immutable, and its name is its digest: the core
verifies it as it is fetched. The index is fresh for `shard_index_ttl` (CEP 16 suggests a
`max-age` of a minute to an hour). conda does not check a shard against its name; the cache does.

**Packages.** A package file never changes (a rebuild gets a new build string or number), so it
is immutable. Its `sha256` is in its record, which the request alone cannot name, and reading the
repodata for it is out of the question (above). So each package's plan names, as the document its
digest is in (`Protocol::checksum_documents`), the cache's own path `/<channel>/<subdir>/_shard/<name>`
(`<name>` read from the file name: its stem split at the last two `-`, which a version or a build
never holds). That path is `Class::Dependent`: planned from the subdir's shard index, which names
the shard's digest, so it resolves to the shard's own plan. The core fetches it beside the
package, through the cache like any client's request for them (one index per `shard_index_ttl` and
one shard per package name, coalesced and kept), reads the file's record (`packages.conda` for a
`.conda`, `packages` for a `.tar.bz2`), and refuses to store or serve a package whose bytes are not
its `sha256`. This needed one core change: a checksum document may be `Class::Dependent`, its
dependency fetched as any request's is (and the same for the listing a minimum release age dates
an artefact by, below). A package the index or its shard does not name, a channel without shards
(`pkgs/main`), or an index or shard out of reach leaves the package unverified by the cache;
every client checks a package's `sha256` (or `md5`) from the repodata it read itself. A hit reads
neither.

**Minimum release age.** A package is judged per file by its record's `timestamp` in its shard
(milliseconds; a value below 10^11 is read as seconds); see *Minimum release age* for the table.
A record without a `timestamp`, a file its shard does not name and every file of a channel
without shards are let through (`Protocol::undated`): conda's channels leave old builds undated.

A subdir's repodata (`repodata.json`, `current_repodata.json`, each plain, `.zst` or `.bz2`) is a
listing of every package's files (`Listing::package` empty), so a resolver never sees a held
build: `release_times` reads the document as a stream (`crates/cachedaddy-proto-conda/src/
repodata.rs`, one record held at a time, at most 16 MiB) and names only the files built after the
cutoff of the longest age that applies (22,456 of conda-forge's 827,433 `linux-64` files were
built within the 30 days before 2026-12-04); each is judged by its own package's age; `withhold` streams the document
again, decoded (`codec.rs`: libzstd with a 128 MiB window limit, bzip2's pure-Rust port; 4 GiB
decoded at most), the held files' members dropped and every other byte copied, into the same form
(zstd level 3 with a checksum, bzip2 at its default level; at most twice the document). Nothing
held: the document is served as upstream sent it. The filtered entry is made again when upstream's
document changes (every `repodata_ttl` at most) or its first held build matures, one request at a
time, the others waiting for it. Both run in the heavy-work slots, and the
document is held whole within the memory cap like any listing: conda-forge's `linux-64`
`repodata.json.zst` (61.5 MB) needs 185 MB of it, the plain `repodata.json` (477 MB) 1.4 GB,
and a document that cannot fit is answered 503 (mamba, micromamba, pixi and conda read the
`.zst` form first). No hash of repodata is checked by clients beyond the `ETag` of a conditional
request, which is the filtered entry's own.

The shard index and `repodata.jlap` are withheld with 404 while a policy enforces: a shard is
named by its SHA-256, which rattler checks (and keeps shards under), so a shard without its held
records would need a new name and a rewritten index, and the index has no times to say which
shards hold a recent build without reading every one of them; a patch log applies to upstream's
repodata, and conda's own copy would no longer match it. Clients fall back to repodata: rattler
(pixi) and libmamba take a 404 for the index as "no shards" and read `repodata.json.zst`; conda
takes a 404 for the patch log as "no patches". The cache still reads both itself, to verify and
date packages. In report mode both are served.

**Clients.**
- conda, mamba and micromamba, in `.condarc`: `channel_alias: https://cache.example.org/conda`
  makes every channel named by its name (`-c conda-forge`, `channels: [conda-forge]`) resolve
  below the cache; `custom_channels` does it for some channels alone. Anaconda's `defaults` come
  from a second cache whose upstream is `https://repo.anaconda.com`:
  `default_channels:\n  - https://cache.example.org/anaconda/pkgs/main\n  - https://cache.example.org/anaconda/pkgs/r`.
  A channel can also be named by its full URL: `-c https://cache.example.org/conda/conda-forge`.
- pixi, in `~/.pixi/config.toml` (or a workspace's `.pixi/config.toml`): `[mirrors]\n"https://conda.anaconda.org" = ["https://cache.example.org/conda"]`,
  so the lock file keeps naming conda.anaconda.org while every fetch goes through the cache;
  `defaults` the same way, `"https://repo.anaconda.com" = ["https://cache.example.org/anaconda"]`.
- The URLs in an explicit spec (`conda list --explicit`) and a lock file name where a package was
  fetched from; through the cache they name the cache, with the same `sha256` as a direct install.

**On the test VMs** (`tests/e2e/conda.sh`, 2026-12-04, micromamba 2.10.0 and pixi 0.84.2,
`python=3.13 numpy pandas` from conda-forge, 34 packages): micromamba read sharded repodata,
the two subdirs' shard indexes and 1,698 shards. A create straight from conda.anaconda.org took
14.0 s; through an empty cache 15.0 s (104.6 MB from upstream: 1,734 requests, each object once),
warm 6.6 to 7.7 s with nothing fetched upstream. Every package had the same file name and SHA-256
as the direct create, its record's, at the cache's URL. pixi installed the direct `pixi.lock`
through a `[mirrors]` entry and left it unchanged. 16 creates at once on an empty store, each
with its own package and shard cache, took 61.8 s for the same environment: 27,808 client
requests, 1,734 upstream, each object once (19,356 shard requests and 10 package requests
joined a fetch under way). `repodata.json.zst` through the cache matched the upstream's (61.5 MB
linux-64 in 1.3 s cold, 0.5 s warm); `repodata.json` came from upstream gzip-coded (76.0 MB) and
its zstd and brotli variants (78.0 MB and 84.4 MB) were derived in the background once it was
stored (not yet ten seconds later: clients asking only zstd got it decoded meanwhile).
With a 30-day `min_age` (`/conda-held`, 2026-12-04, a 2 GiB memory cap, peak 1.2 GB): the shard
indexes and `repodata.jlap` were 404; `linux-64/repodata.json.zst` came through in 7.9 s cold
(fetched and filtered; 75.7 MB written at zstd level 3 against upstream's 61.5 MB), without the
22,456 of its 827,433 files built within the age and with all 33,134 undated ones; noarch's (8,651 of
399,068 left out) the same in `.zst` (3.5 s), `.bz2` (27.5 s, bzip2's encoder being slow), plain
(194 MB, 23.1 s) and `current_repodata.json.zst`, every other member equal to the unfiltered
document's. micromamba created the environment through it, falling back from the withheld shard
index to `repodata.json.zst`, with no build younger than 30 days: 12 of the direct environment's
34 packages came as older builds (`libzlib` 1.3.2 build 4, 0.9 days old, became build 3, 128 days
old; `pandas` 3.1.2, 3.8 days old, became 3.1.0; `pip` 26.3 became 26.2.2). pixi 0.84.2 solved the
same way (9 of its 36 packages older than its direct lock's). An undated build
(`ag-grid-14.1.1-0.tar.bz2`, no `timestamp` in its record) installed through the policy by its
exact spec.

**Anaconda's terms.** Anaconda's terms of service govern who may use the `defaults` channels
(repo.anaconda.com) and on what terms; caching them does not change that, and whether a
deployment may is for its operator to settle. conda-forge, bioconda and the other community
channels on anaconda.org are not under those terms.

**Checked against:** conda's documentation (channels, `channel_alias`, `default_channels`,
`custom_channels`, mirroring; sharded repodata: the index at `<subdir>/repodata_shards.msgpack.zst`,
shards at `<shards_base_url><sha256>.msgpack.zst`, the fallback to `repodata.json` without one,
shards not checked against their names, `repodata_use_shards`), CEP 16 (the index's and shards'
format, digests as bytes, `Cache-Control: immutable` for shards), CEP 15 (`base_url`), mamba
2.6.0's release notes (`use_sharded_repodata`, on by default), pixi's configuration reference
(`[mirrors]`, `[repodata-config] disable-sharded`); conda.anaconda.org and repo.anaconda.com on
2026-12-04 (the files, sizes and response fields above; packages answered directly, no redirect);
the clients through the cache (`tests/e2e/conda.sh`).

## pub

`cachedaddy-proto-pub`, `type = "pub"`: a read-only pull-through cache of a hosted pub repository
as `dart pub` and `flutter pub` read it, pub.dev by default: the hosted pub repository spec v2
(dart-lang/pub, `doc/repository-spec-v2.md`). A package's listing names every version's archive
by URL and SHA-256; the cache points those URLs at itself and verifies each archive against its
digest. The plugin is pure classification and the listing's rewrite; the core does revalidation,
stale on failure, coalescing, negative caching and verification.
[examples/pub.toml](examples/pub.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://pub.dev` | the repository's hosted URL, as `PUB_HOSTED_URL` names it (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `metadata_ttl` | `10m` | how long a package's listing, its advisories and a version's document are fresh before they are revalidated |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

A private repository's token goes in the core's `fetch.headers` (`authorization = "Bearer
<token>"`), sent to the upstream's origin only; anyone the cache admits reads what it can, so
such a cache needs an `allow` list or auth.

**Clients.** Each client's own setting, unchanged:
- `dart pub` and `flutter pub`: `export PUB_HOSTED_URL=https://<cache>/pub`, the setting the pub
  client reads for its default repository (dart.dev, *Pub environment variables*; Flutter's
  mirror instructions name it too). `pubspec.lock` then names the cache as each package's `url`
  (with the trailing `/` the client adds); its `sha256` values are pub.dev's, so a lockfile
  written directly from pub.dev is used with `--enforce-lockfile` through the cache once its
  `url`s name the cache.
- A single dependency: its `hosted` `url` in `pubspec.yaml` (the spec, *Custom Package Repository
  in pubspec.yaml*).
- With client auth: `dart pub token add https://<cache>/pub --env-var PUB_TOKEN`; the client then
  sends `Authorization: Bearer <token>` to the cache and to every URL below it (archives
  included), and only over HTTPS (or to localhost).

**Requests.** A package's name is what the pub client allows (dot-separated Dart identifiers,
`[a-zA-Z_][a-zA-Z0-9_]*`); a version a semantic version's characters (`[0-9A-Za-z.+-]`, from a
digit), `+` also written `%2B`. Anything but `GET` and `HEAD`, and `GET
/api/packages/versions/new` (where `dart pub publish` starts), is 405 with a message the client
prints, never asked upstream (R43); any other path is 404. Errors the cache answers itself are the
spec's error object, `{"error": {"code": ..., "message": ...}}` as `application/vnd.pub.v2+json`,
coded as pub.dev codes the same status (`NotFound`, `InvalidInput`, `MissingAuthentication`,
`InsufficientPermissions`, `RateLimit`; 405 is `MethodNotAllowed`).

| Request | Class | Upstream |
|---|---|---|
| `/api/packages/<package>` | mutable (`metadata_ttl`), rewritten; stats group the package | `<upstream>/api/packages/<package>`, `Accept: application/vnd.pub.v2+json` |
| `/api/packages/<package>/advisories` | mutable (`metadata_ttl`) | the same path |
| `/api/packages/<package>/versions/<version>` (deprecated since Dart 2.8) | mutable (`metadata_ttl`), rewritten | the same path |
| `/packages/<package>/versions/<version>.tar.gz[?sha256=<hex>]` | immutable, verified | `<upstream>/packages/<package>/versions/<version>.tar.gz` |

**The rewrite.** In a listing, `latest.archive_url` and each `versions[].archive_url` become
`<cache>/packages/<package>/versions/<version>.tar.gz`, with `?sha256=<archive_sha256>` when the
version has one, for the URL the client reached the cache by (each alias its own entry). Every
other member is kept as the repository wrote it, in its order: `archive_sha256`, `pubspec`,
`retracted`, `isDiscontinued`, `advisoriesUpdated` and pub.dev's `published`. A version whose
`version` the cache's URL cannot name keeps its URL, so the client fetches that archive where
the repository said. The deprecated version document is rewritten alike. Listings and advisories
may travel coded (they are JSON); archives never. The client sends `If-None-Match` with the
`ETag` of its own copy of a listing, and the cache answers 304 from its entry.

**Archives.** The download path is the spec's own (*Download a specific version of a package*,
which servers should still support), so the archive's upstream URL needs nothing from the
listing: pub.dev answers it with a 303 to the archive, which the core follows. The spec lets an
`archive_url` be anywhere, even a signed URL elsewhere; such a repository must still serve the
download path, or the cache cannot fetch its archives.
- With `?sha256=<hex>` (every URL the cache's listings give, when the listing names a digest),
  the archive must hash to it (`Plan::expected_digest`) and is keyed with it, so an archive the
  repository changed under the same version (the spec's `archive_sha256` lets a client notice
  that) is a new object, and a digest a client makes up fails its own fetch only. On a hit the
  entry's digest is compared with it, as for any expected digest.
- Without one (an older client, a hand-written URL), it is verified against its version's
  `archive_sha256` in the package's listing, which the core reads beside the fetch
  (`Protocol::checksum_documents`), fetching it through the cache when it is not cached. A
  version the listing gives no digest is not verified.

An archive that does not match is never stored, and its client's body is cut short; `dart pub`
retries a download that fails, and also checks the archive against the listing's
`archive_sha256` itself.

**Denylist and minimum release age.** An archive is one version of its package for a cache's
`deny` (`Protocol::artefact_version`), and the listing and a version's document list versions, so
both are filtered as *Version denylist* and *Minimum release age* say. pub.dev dates every version
of a listing and its version document with `published` (RFC 3339, microseconds); the repository
spec v2 does not name the field, so a minimum release age works with pub.dev and any repository
that sends it, and a version without `published` is let through (a repository that sends none
is served as without a policy). A version whose `published` cannot be read is held. The listing
is written again without the held versions, each version left byte for byte; when `latest` is
held it becomes the newest version left: one not retracted before one that is, then a release
before a pre-release, then by semantic version. `dart pub get` resolves from `versions`, so a
range picks the newest version old enough. A held version's archive and version document are
refused with 404 and the spec's error object (`NotFound`, "withheld by min_age: ..."), which
`dart pub` prints; a listing whose every version is held is refused the same way.

**On the test VMs** (`tests/e2e/pub.sh`, 2026-12-04; Dart SDK 3.14.2 on Ubuntu 26.04; a project of
`args`, `collection`, `http`, `intl`, `json_annotation`, `path`, `shelf`, `shelf_router` and
`yaml`, with `build_runner`, `json_serializable`, `lints` and `test` for development: 71
packages, 8 MB of archives):
- Direct from pub.dev, `dart pub get` into an empty pub cache took 2.0 s. Through the cache,
  cold 3.3 s with 214 upstream requests (71 listings, 71 archives each through pub.dev's 303,
  one package's advisories), warm 1.1 s with none; the SHA-256 the client computed of every
  archive, and the `pubspec.lock` but for its `url`s, equal to the direct run's.
- Sixteen cold `dart pub get --enforce-lockfile` at once, each with its own pub cache: 4.8 s,
  2,288 requests, 1,923 coalesced, 143 upstream answers with a body for 143 distinct objects,
  every run's archives equal to the direct run's.
- `dart pub upgrade` twice with one pub cache: the second asked all 71 listings with their
  `ETag`s and got 304 (0.3 s).
- The latest `path` archive by the cache's URL equal to pub.dev's and to its `archive_sha256`; the
  same archive under a made-up digest cut short; advisories and the deprecated version
  document served; a missing package 404 three times; publishing refused (405, the spec's
  error object).
- A 30-day `min_age` (`/pub-held`, the `min-age` step): `grpc` 5.2.1, published 66 hours
  before, left out of its listing (57 of 58 versions, `latest` 5.2.0); `dart pub get` with
  `grpc: any` resolved 5.2.0 through the cache and 5.2.1 from pub.dev; a pin of 5.2.1 failed
  ("depends on grpc 5.2.1 which doesn't match any versions"), and its archive was refused with
  404, `{"code":"NotFound","message":"withheld by min_age: grpc 5.2.1 was released 66 hours ago,
  less than 30d"}`.

**Checked** (2026-12-04):
- The hosted pub repository spec v2 (https://github.com/dart-lang/pub/blob/master/doc/repository-spec-v2.md,
  at `ba7d522`): the hosted URL (no user-info, query or fragment), `Accept:
  application/vnd.pub.v2+json`, the error object, `Authorization: Bearer` for HTTPS hosted URLs
  and for an `archive_url` the hosted URL is a prefix of, the listing's members
  (`archive_url`, `archive_sha256` as the hex SHA-256 of the archive and optional,
  `retracted`, `isDiscontinued`, `replacedBy`, `advisoriesUpdated`), redirects followed for
  `archive_url`, temporary and signed `archive_url`s with queries, the advisories endpoint, the
  deprecated version document and download path that servers should still support, and the
  publishing flow (`GET /api/packages/versions/new`).
- The pub client (dart-lang/pub at `ba7d522`, `lib/src/source/hosted.dart`, `http.dart`,
  `authentication/client.dart`, `command/token_add.dart`, `pubspec_parse.dart`): `PUB_HOSTED_URL`
  validated and normalised to a path ending in `/`; the listing at `api/packages/<name>` and
  advisories at `api/packages/<name>/advisories`, fetched only for a listing with
  `advisoriesUpdated`; `archive_url` taken as an absolute URL; each archive's SHA-256 checked
  against the fresh listing's `archive_sha256` while it downloads (and a GCS `x-goog-hash`
  crc32c when present), a mismatch retried; `If-None-Match` from the `ETag` of its copy of a
  listing; 5xx, 408 and 429 retried; a 401 deletes the stored token, a 403 does not; tokens only
  for `https` (or localhost) and only for URLs below the hosted URL; package names as
  dot-separated identifiers.
- pub.dev's error codes (dart-lang/pub-dev at `95314cb`, `app/lib/shared/exceptions.dart`):
  `InvalidInput` 400, `MissingAuthentication` 401, `InsufficientPermissions` 403, `NotFound` 404,
  `RateLimit` 429.
- pub.dev's answers: `/api/packages/path` (`application/json`, `max-age=120`, weak `ETag`, every
  version with `archive_url` at `https://pub.dev/api/archives/<package>-<version>.tar.gz` with `+`
  as `%2B`, `archive_sha256` and `published`), `/api/packages/path/advisories`, a missing
  version's 404 `{"error":{"code":"NotFound",...}}`, `/packages/path/versions/1.9.1.tar.gz` and
  `.../1.4.3+1.tar.gz` (either spelling of `+`) answered 303 to `/api/archives/...`, the archive
  itself 200 `max-age=7200`.
- dart.dev, *Pub environment variables* (`PUB_HOSTED_URL` for a mirror), and Flutter's *Using
  Flutter in China* (`PUB_HOSTED_URL` for `flutter pub`'s mirror, unset to publish to pub.dev).

## RubyGems

`cachedaddy-proto-rubygems`, `type = "rubygems"`: a read-only pull-through cache of a gem server
as Bundler and RubyGems read it, RubyGems.org by default. The compact index (the RubyGems guides,
*Compact Index API*) is what both clients resolve with; gems are fetched by file name. The plugin
is pure classification; the core does ranges, revalidation, stale on failure, coalescing,
negative caching and verification. [examples/rubygems.toml](examples/rubygems.toml) is a
complete configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://rubygems.org` | the gem server, as a Gemfile's `source` names it (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `index_ttl` | `1m` | how long a gem's `/info/<gem>` is fresh before it is revalidated (RubyGems.org's own `max-age=60`) |
| `full_index_ttl` | `5m` | how long `/versions`, `/names` and the Marshal indexes are fresh before they are revalidated |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

A private server's credentials go in the core's `fetch.headers` (`authorization = "Basic
<base64 of user:key>"`), sent to the upstream's origin only; anyone the cache admits reads what
they can, so such a cache needs an `allow` list or auth.

**Clients.** Each client's own setting, unchanged:
- Bundler, every Gemfile at once: `bundle config set --global mirror.https://rubygems.org
  https://<cache>/rubygems/` (Bundler's *bundle config*, mirrors of gem sources). The Gemfile and
  `Gemfile.lock` keep naming RubyGems.org, so a lockfile is the same with and without the cache.
- Bundler, one Gemfile: `source "https://<cache>/rubygems/"` (the lockfile then names the cache).
- RubyGems: `gem sources --add https://<cache>/rubygems/ --remove https://rubygems.org/`, which
  loads the source's list of released gems before adding it (`Gem::Source#load_specs`).
- With client auth: `bundle config set --global <cache host> ci:$TOKEN` (Bundler's credentials for
  gem sources, also used for a mirror), and `https://ci:$TOKEN@<cache>/rubygems/` for RubyGems.

**Requests.** A gem's name, and a file's name, may hold what RubyGems allows in a name
(`[A-Za-z0-9._-]`); never `.` or `..`. The query is dropped. Any other path is 404 and anything
but `GET` and `HEAD` 405 (`gem push`, `gem yank`, owner changes: R43), never asked upstream.

| Request | Class | Upstream |
|---|---|---|
| `/versions` | mutable (`full_index_ttl`), uncoded | `<upstream>/versions` |
| `/info/<gem>` | mutable (`index_ttl`), uncoded; stats group the gem | `<upstream>/info/<gem>` |
| `/names`, `/specs.4.8.gz`, `/latest_specs.4.8.gz`, `/prerelease_specs.4.8.gz` | mutable (`full_index_ttl`) | the same path |
| `/gems/<name>-<version>[-<platform>].gem` | immutable, verified against the info file's `checksum` | the same path |
| `/quick/Marshal.4.8/<name>-<version>[-<platform>].gemspec.rz` | immutable | the same path |

**Ranges, validators and digests.** `/versions` lists every gem's versions with the MD5 of its
info file; RubyGems.org's is 24 MB, appended to as gems are released and rewritten each month.
`/info/<gem>` is appended to as versions are released and rewritten on a yank. A client keeps
both and asks for what was added with `Range: bytes=<its size - 1>-` and `If-None-Match` (the
guide, *Fetching and Caching*; Bundler's compact index updater):
- The cache serves each from its own copy, `206` for the range, `304` when the `ETag` matches,
  `416` for a copy longer than its own (Bundler then asks for the whole file). Never coded: a
  range of one coding is not a range of another, so a coded document is served whole, which
  would cost Bundler the whole file on every update.
- The `ETag` is upstream's, the MD5 of the file. Bundler 2.4 (Ubuntu 24.04's) takes it for that:
  after an update it compares the file's MD5 with it, and refuses the file when they differ
  twice.
- `Repr-Digest` (RFC 9530, the whole file's SHA-256, on a `206` too) and RubyGems.org's older
  `Digest` are kept with the entry (`Protocol::stored_fields`) and served. Bundler 2.5 and later
  check the appended file against it, and without it throw the append away and fetch the whole
  file again: 24 MB for every update of `/versions`.

The cache fetches each whole: a revalidation that finds `/versions` changed costs 24 MB, which
`full_index_ttl` bounds (five minutes: at most a dozen an hour, however many clients). A newly
released version shows through `/versions` at most that late; a client that asks for its gem's
info file sees it within `index_ttl`. The two need not agree: Bundler reads `/versions` for the
MD5 of each info file, fetches the info files whose MD5 differs from its own copy's, and checks
each against its own `ETag` and digest, never against `/versions`.

**Gem files.** A file is `<name>-<version>[-<suffix>].gem`, the suffix a platform
(`x86_64-linux-gnu`, `java`) or a content address (8 to 64 hex digits of the gem's SHA-256).
The info file's lines name `<version>[-<suffix>]` and split it at the first `-`, so a version has
none; a name may hold `-` and digits. The file name is split at each `-` before a digit whose
rest is a version (digits, then dot-separated letters and digits) followed by nothing, a content
address or a platform; the likeliest first: a suffix that is surely a platform (its first segment
a CPU or OS RubyGems knows: `x86_64`, `arm64`, `java`, `universal`...) or none, then the shortest
name. So `bootstrap-4-rails-4.0.0` is gem `bootstrap-4-rails` and `ffi-1.17.0-arm64-darwin-23` gem
`ffi`. The likeliest split names the stats group and, under a minimum release age, the info file
that dates it.

**Integrity.** A gem is verified against the `checksum` (SHA-256 of the `.gem`) its version's
line gives in its gem's info file, which the core reads beside the fetch
(`Protocol::checksum_documents`): the likeliest split's info file, fetched through the cache when
it is not cached (Bundler reads it before any gem, so it usually is), then the other splits'
only when cached. A gem that does not match is never stored, and its client's body is cut
short. A gemspec has no published digest; the client reads it as Marshal data and the gem
itself is verified.

**Minimum release age.** See *Minimum release age*: each info file line is dated by its
`created_at` (the compact index's version 2 format, which RubyGems.org serves for every
version), and an info file is served without the held lines, every other byte kept, with its own
MD5 as `ETag` (`Protocol::written_etag`) and its own `Repr-Digest`, so both Bundler 2.4 and later
versions accept it. A held version's gem and gemspec are 404. `/versions` and the Marshal
indexes are served as upstream wrote them.

**On the test VMs** (`tests/e2e/rubygems.sh`, 2026-12-04; Ubuntu 26.04's Ruby 3.3.8, Bundler
2.6.7, RubyGems 3.6.7; a Gemfile of Rails 8.1, Puma, sqlite3, Sidekiq and rspec-rails: 75 gems,
16 MB):
- Direct from RubyGems.org, `bundle install` took 35.6 s. Through the cache as Bundler's mirror,
  cold 44.0 s with 379 upstream requests (41 MB: `/versions`, 303 info files, 75 gems), warm 0
  upstream requests; the `Gemfile.lock` and every `.gem`'s sha256 equal to the direct run's, and
  the same with the cache as the Gemfile's `source`. The install's time is Bundler building
  native extensions on the client, not the cache.
- Sixteen cold runs at once, each with its own Bundler home and path, resolving and downloading
  as `bundle install` does (`bundle cache --no-install`; sixteen extension builds at once do not
  fit the 2-vCPU, 4 GB client, nor do sixteen Bundlers, at about 265 MB each holding the parsed
  `/versions`: its OOM killer took three of them after their downloads): 46.4 s, 6,064
  requests, 4,051 coalesced, 379 upstream fetches for 379 distinct objects, every run's gems
  equal to the direct run's.
- One Bundler home installing twice: the second asked `/versions` with its `ETag` (304) and took
  2.3 s. `/versions` by range from its last byte: 206 with the whole file's `Repr-Digest`; its
  `ETag` the file's MD5.
- `gem sources --add` and `gem install rack` through the cache, the gem equal to RubyGems.org's;
  `gem push` refused with the cache's message, push and yank 405, a missing gem 404.
- A 3-day `[min_age]`: aws-sdk-core 3.273.0 (released within the three days) left out of its
  info file, whose `ETag` is still its MD5; `bundle lock` resolved 3.272.0, a pin of 3.273.0
  failed ("Could not find gem"), and its `.gem` was 404.

**Checked** (2026-12-04):
- The RubyGems guides, *Compact Index API* (https://guides.rubygems.org/rubygems-org-compact-index-api/):
  the three endpoints and their formats, `ETag` and `If-None-Match`, `Range`, `Repr-Digest` of the
  whole file on a partial answer, `Digest` deprecated, `/versions` append-only within a month,
  info files rewritten on a yank, `checksum` the SHA-256 of the `.gem`, `created_at` in format
  version 2, the first `-` of `VERSION[-SUFFIX]` splitting the suffix off.
- The guides' glossary (content-addressable gem: `name-version-<SHA-256 prefix>.gem`) and
  *How to delay new gem versions with cooldown* (versions without `created_at`).
- Bundler and RubyGems sources (rubygems/rubygems): the compact index client's updater (the
  range from the copy's size minus one, `If-None-Match`, a `206` appended and checked against
  `Repr-Digest` or `Digest`, else the whole file asked for; in Bundler 2.4, against the `ETag` as
  MD5, retried once and then refused), its cache (an info file fetched when its MD5 in
  `/versions` differs from the copy's), Bundler's downloader (a `416` retried without `Range`, a
  404 a fallback error), Bundler's `Source::Rubygems::Remote` (a mirror gets the credentials
  configured for its own host), its *bundle config* manual (*Mirrors of gem sources*,
  *Credentials for gem sources*), and RubyGems' `Gem::Source` (`/versions` then `info/`, the
  Marshal indexes without a compact index).
- RubyGems.org's answers: `/versions` (24 MB, `text/plain`, `ETag` the MD5, `Repr-Digest` and
  `Digest`, `Accept-Ranges`, `206` with `Content-Range`, never gzip even when asked), `/info/rack`
  and `/info/nokogiri` (every line with `created_at`, platforms as suffixes), `/names`,
  `/specs.4.8.gz` (6.4 MB), `/gems/rack-3.1.8.gem` (served directly, `max-age=31536000`).

## Hex

`cachedaddy-proto-hex`, `type = "hex"`: a read-only pull-through cache of a Hex repository as Mix
and rebar3 read it, Hex.pm's (`repo.hex.pm`) by default, and of the builds of Hex and rebar3 that
`mix local.hex` and `mix local.rebar` install. The repository is described by Hex's
specifications (hexpm/specifications, *Endpoints*, *Registry v2*, *Registry signing keys*). The
plugin classifies and reads registry files for checksums and release times; the core does
revalidation, stale on failure, coalescing, negative caching and verification.
[examples/hex.toml](examples/hex.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://repo.hex.pm` | the repository (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `builds_upstream` | `https://builds.hex.pm` | where `/installs/` paths are fetched from |
| `package_ttl` | `1m` | how long a package's `/packages/<name>` is fresh before it is revalidated (Hex.pm's own `max-age=3600`) |
| `index_ttl` | `5m` | how long `/names`, `/versions`, `/keys/*`, `/public_key`, documentation tarballs and `/installs/` lists are fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

A private repository's credentials go in the core's `fetch.headers`, sent to the upstream's
origin only; anyone the cache admits reads what they can, so such a cache needs an `allow` list
or auth.

**Clients.** Each client's own setting, unchanged:
- Mix: `export HEX_MIRROR=https://<cache>/hex` (or `HEX_MIRROR_URL`), or
  `mix hex.config mirror_url https://<cache>/hex` (Hex's `Hex.State`, `mirror_url`). The
  repository stays `hexpm`, so `mix.lock` is the same with and without the cache. Hex treats this
  mirror as untrusted: it sends it no repository key and verifies every registry file as it would
  Hex.pm's.
- rebar3: `export HEX_CDN=https://<cache>/hex` (falling back to `HEX_MIRROR`), or
  `{rebar_packages_cdn, "https://<cache>/hex"}.` in the global `~/.config/rebar3/rebar.config`
  (rebar3's `rebar3.erl`, `rebar_hex_repos.erl`).
- `mix local.hex` and `mix local.rebar`: `export HEX_BUILDS_URL=https://<cache>/hex`; without it
  they read `HEX_MIRROR` too (Elixir's `Mix.Hex.url/0`). Hex's own update check reads
  `/installs/hex-1.x.csv` from the mirror.
- With client auth: a `~/.netrc` line `machine <cache host> login ci password $TOKEN`, which Hex
  sends as Basic auth to that host (`Hex.HTTP`, `Hex.Netrc`).

**Requests.** A package's name is `[A-Za-z0-9_]+`; a version starts with a digit and holds
letters, digits, `.`, `-` and `+` (Hex.pm's own names are `[a-z][a-z0-9_]*`, its versions
SemVer). An install path's segments hold `[A-Za-z0-9._-]`, never `.` or `..`. The query is
dropped. Organizations' repositories (`/repos/<org>/...`, private, keyed per user), the
deprecated `/registry.ets.gz` and any other path are 404, and anything but `GET` and `HEAD` 405,
never asked upstream.

| Request | Class | Upstream |
|---|---|---|
| `/packages/<name>` | mutable (`package_ttl`); stats group the package | `<upstream>/packages/<name>` |
| `/names`, `/versions`, `/public_key`, `/keys/intermediate`, `/keys/signing` | mutable (`index_ttl`) | the same path |
| `/tarballs/<name>-<version>.tar` | planned from `/packages/<name>`: immutable, kept under and verified against its outer checksum | the same path, `+` as `%2B` |
| `/docs/<name>-<version>.tar.gz` | mutable (`index_ttl`) | the same path |
| `/installs/hex.csv`, `/installs/rebar.csv`, `/installs/hex-1.x.csv` and other lists | mutable (`index_ttl`) | `<builds_upstream>` and the same path |
| `/installs/<elixir>/hex-<version>-otp-<otp>.ez`, `/installs/<elixir>/rebar3-<version>-otp-<otp>` | immutable, verified against its list's SHA-512 | `<builds_upstream>` and the same path |

A tarball's version may hold `+` (build metadata). Mix asks for it as written, rebar3 (through
`hex_core`) percent-encoded; both name one entry, and upstream is asked with `%2B`.

**Registry files are signed.** `/names`, `/versions` and `/packages/<name>` are gzipped protobuf
`Signed` messages: the payload, Hex.pm's RSA signature of it, and (Hex's main branch, its next
release) signatures by keys that chain to root keys built into the client through the signed
key lists `/keys/intermediate` and `/keys/signing`. Each answer of Hex.pm's also carries
`x-hex-freshness: expires=<unix time>; key=...; signature=...`, Hex.pm's signed statement that
the file is current until then (about a day after the answer, re-signed on every answer,
`304`s included). The cache serves every registry file and key list byte for byte, never
rewritten, and keeps `x-hex-freshness` with the entry (`Protocol::stored_fields`) so that it is
served with every hit, as the specification's *Mirrors and proxies* asks. A revalidation's `304`
replaces it (RFC 9111, 4.3.4: the core renews the protocol's stored fields from a `304`, not only
the validators, unless the document is rewritten), so a cached file's statement is never older
than `package_ttl` or `index_ttl`, well inside its day.

**Integrity.** A tarball is planned from its package's registry file (`Class::Dependent`), which
the core serves to itself as to a client: cached, revalidated after `package_ttl`, fetched
through the cache when it is not cached (Mix and rebar3 read it before any tarball, so it
usually is). The plan is the release's `outer_checksum` (SHA-256 of the whole `.tar`, field 5 of
`Release`): the tarball is kept under `/tarballs/<name>-<version>.tar@sha256:<outer checksum>`
and verified against it (`Plan::expected_digest`). A tarball that does not match is never
stored, and its client's body is cut short. A release the file does not name is 404; a file of
another package, or one that cannot be read, 502. The cache reads only the payload; the
signature is the client's to check. A release without an outer checksum (a registry written
before the field) is kept under its own name, unverified. A build of Hex or rebar3 is verified
against the SHA-512 its line in `hex.csv` or `rebar.csv` names (`version,sha512,elixir,otp`), as
`mix local.hex` itself checks it. Documentation tarballs have no published digest.

Hex.pm lets a release be replaced (`mix hex.publish --replace`) within an hour of its
publication, or a day of its package's creation. The replaced release's registry file names a
new outer checksum, so once the cache revalidates that file (within `package_ttl`) the tarball
is a new entry, fetched and verified; the old one is never served for it again, and is evicted
like any unused entry. Each tarball request reads its package's registry file from the cache
and decodes it (once per response; a package's file is a few to tens of kilobytes gzipped).

**Minimum release age.** See *Minimum release age*: each release is dated by its registry file's
`published_at` (field 7, a protobuf `Timestamp`); a release without one is held. A held release's
tarball is 404. The registry files are signed, so they are served whole, the held release in
them: Mix and rebar3 may resolve to it and then fail its download (`Request failed (404)`), and a
project that must avoid young releases pins older ones in its lock. Builds and documentation are
not held.

**On the test VMs** (`tests/e2e/hex.sh`, 2026-12-04; Erlang/OTP 28.5.0.9, Elixir 1.19.7, Hex
2.7.0, rebar3 3.28.0; a Mix project of Phoenix 1.8, LiveView, Ecto with Postgrex, Bandit, Swoosh
and Req: 28 packages, 3.2 MB; a rebar3 project of cowboy, jsx, hackney and recon: 14):
- Direct from Hex.pm, `mix local.hex` and `mix deps.get` took 3.7 s. Through the cache
  (`HEX_MIRROR`, the client's HTTPS proxy a closed port), cold 2.8 s with 79 upstream requests
  (5.4 MB: the Hex build and its lists, 46 registry files, 28 tarballs), warm 1.8 s with none;
  `mix.lock` and every tarball's sha256 equal to the direct run's.
- rebar3 through the cache (`HEX_CDN`): `rebar.lock` and every tarball equal to the direct run's.
- Sixteen cold `mix deps.get` at once, each with its own Hex home: 4.8 s, 1,200 requests, 63
  coalesced, 75 upstream fetches for 75 distinct objects, every run's tarballs equal to the
  direct run's.
- Hex built from its main branch, which verifies registry files with the root keys, the key
  lists and `x-hex-freshness`, fetched the project through the cache.
- Registry files, key lists, `/public_key` and a tarball equal to Hex.pm's byte for byte,
  `x-hex-freshness` served, a `304` for the `ETag`; a Hex build matching `hex.csv`;
  `/repos/...` and `/registry.ets.gz` 404, a `POST` 405.
- A 30-day `min_age`: the 14 locked releases published within it had their tarballs refused, an
  older one's served, and `mix deps.get` of the lock failed at the first held tarball.

**Checked** (2026-12-04):
- Hex's specifications (hexpm/specifications): *Endpoints* (the repository's paths,
  organizations under `/repos/<org>`), *Registry v2* (`Signed`, `Package` and `Release` messages,
  `outer_checksum` the SHA-256 of the tarball, `published_at`), *Registry signing keys* (root
  keys, key lists, `x-hex-freshness`, and *Mirrors and proxies*: serve the key lists, pass the
  header through on `200` and `304`, refetch before it expires).
- Hex (hexpm/hex, 2.7.0 and main): `Hex.State` (`HEX_MIRROR`, `HEX_MIRROR_URL`,
  `HEX_TRUSTED_MIRROR`, `mirror_url`), `mix hex.config`, `Hex.Repo` (tarball URLs with `+` kept),
  `Hex.HTTP` and `Hex.Netrc` (Basic auth from `~/.netrc`), `Hex.Registry.Server` (the freshness
  header and key lists on main), the update check's `installs/hex-1.x.csv`.
- `hex_core` (hexpm/hex_core): `hex_repo` (the paths, percent-encoded segments), `hex_registry`
  (decoding and signature checks).
- rebar3 (erlang/rebar3): `rebar3.erl` (`HEX_CDN`, then `HEX_MIRROR`), `rebar_hex_repos.erl`
  (`rebar_packages_cdn`, the mirror overrides).
- Elixir (elixir-lang/elixir): `Mix.Hex.url/0` (`HEX_BUILDS_URL`, then `HEX_MIRROR`, then
  `builds.hex.pm`), `mix local.hex` and `mix local.rebar` (`/installs/hex.csv` and `rebar.csv`,
  each build checked against its SHA-512).
- Hex.pm's server (hexpm/hexpm): package names, replacing a release within an hour of
  publication or a day of the package's creation, its mirrors page, `max-age=3600` on registry
  files.
- Hex.pm's answers: `/packages/jason` (gzipped `Signed`; jason 1.4.4's `outer_checksum` equal to
  the sha256 of `/tarballs/jason-1.4.4.tar`), `x-hex-freshness` on `200` and `304`, about a day
  ahead; `repo.hex.pm/installs/*` redirecting to `builds.hex.pm`, whose `hex.csv` names the SHA-512
  of `hex-2.7.0-otp-29.ez`.

## git

`cachedaddy-proto-git`, `type = "git"`: clone and fetch through the cache over git's smart HTTP,
read-only, R9. One cache fronts one git server: GitHub by default, or any server that speaks
smart HTTP (GitLab, Gitea, Forgejo, git's own `http-backend`). The plugin reads each request
and names its key; the core stores, coalesces and streams the answers. It runs no git and keeps
no repository. [examples/git.toml](examples/git.toml) is a complete configuration, checked by
`check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://github.com` | the server's base URL; a client's repository path is appended to it (credentials go in `fetch.headers`, sent only to its origin) |
| `refs_ttl` | `1m` | how long `info/refs` and a protocol v2 `ls-refs` answer are fresh: a push is seen at most this late |
| `pack_ttl` | `1h` | how long the answer to a clone-shaped request is fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or refusal is remembered; the core's `fetch.negative_ttl` overrides it |
| `lfs_batch_ttl` | `10m` | how long the answer to a Git LFS batch request is fresh; keep it well below the life of the server's storage URLs (GitHub's: 1 hour) |
| `lfs_hosts` | `["github-cloud.githubusercontent.com"]` for GitHub, `["*.hf.co"]` for `huggingface.co`, else none | hosts besides the server's own that Git LFS objects are fetched from: exact names, or `*.<domain>` for any name below it |

A git cache wants a larger `max_request_body` than the core's default (`8MiB` in the example: a
protocol v0 clone sends one `want` per ref), and a longer `fetch.response_timeout` for large
repositories whose pack an upstream may take a while to start sending.

**The protocol.** Smart HTTP (gitprotocol-http) is `GET <repo>/info/refs?service=git-upload-pack`,
the ref advertisement (protocol v0/v1) or the server's capabilities (v2, asked for with
`Git-Protocol: version=2`; gitprotocol-v2), then one or more `POST <repo>/git-upload-pack`, each
a pkt-line request answered by the server with a document it builds for it: a pack, or a v2
`ls-refs` listing. A pack is not a file the server has: identical requests get answers that
differ byte for byte (two identical v0 clones of one commit from GitHub, 2026-11-29: different
SHA-256s; v2 ones matched), with the same objects. Nothing checks those bytes but the client,
which checks the pack itself, so the cache keeps the first answer and serves it again. Caching
by the request is what GitLab's Gitaly does for its pack-objects cache (the key is the request
and the objects asked for; it too helps CI's repeated fetches of one commit, and nothing else).

**Requests.** The repository is the path before `/info/refs` or `/git-upload-pack`: one or more
segments, none empty, `.` or `..`, kept as the client sent it (with or without `.git`, groups
nested). Its stats group is that path without a trailing `.git`.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET`/`HEAD <repo>/info/refs?service=git-upload-pack` | mutable (`refs_ttl`), compressible | the path and query, then `#protocol=<Git-Protocol>` | `<upstream><repo>/info/refs?service=git-upload-pack`, with the client's `Git-Protocol` |
| `POST <repo>/git-upload-pack`, a v2 `ls-refs` | mutable (`refs_ttl`), compressible | `<repo>/git-upload-pack#protocol=<Git-Protocol>#ls-refs/<sha256>` | `POST <upstream><repo>/git-upload-pack` with the client's body, `Content-Encoding` and `Git-Protocol` |
| `POST <repo>/git-upload-pack`, wants and no haves, ending in `done` (v0/v1 or v2 `fetch`) | mutable (`pack_ttl`) | `...#pack/<sha256>` | as above |
| `POST <repo>/git-upload-pack`, anything else | pass-through | | as above |
| `<repo>/info/refs?service=git-receive-pack`, `POST <repo>/git-receive-pack`, any `PUT` | 405 | | |
| anything else (the dumb protocol's `info/refs` without a query, `HEAD`, `objects/...`) | 404 | | |

The `<sha256>` is over the request's pkt-lines, decoded from gzip (git codes a body over 1 KiB,
`remote-curl.c`), each line framed with its length, less the client's identity: the
`agent=<version>` and `session-id=<id>` capabilities (a v2 capability line, a v0 capability on
the first want). gitprotocol-v2 says an agent string is "purely informative" and "MUST NOT be
used to programmatically assume the presence or absence of particular features", and a session
id is one process's; GitHub answered two clone requests that differed only in `agent=` with
identical bytes. Every other line stays: wants, `shallow`, `deepen`, `deepen-since`,
`deepen-relative`, `filter`, `thin-pack`, `ofs-delta`, `no-progress` (it changes the answer's
progress messages), `include-tag`, `object-format`, `server-option`. The `Git-Protocol` header
is part of every key, since a v0 and a v2 `info/refs` share a URL; one that is not a list of
`key=value` parameters (letters, digits, `=:._-`, at most 256 bytes) is 400.

**What is cached.** A request with wants and no `have`, its negotiation finished in the one
request (`done`), names its objects completely: a clone, a shallow (`--depth`) or partial
(`--filter`) clone, a fetch into an empty repository (`actions/checkout`'s `git fetch --depth=1
origin +<sha>:refs/remotes/origin/<branch>`), and a partial clone's fetch of the blobs it lacks.
These are what CI repeats. Everything else is forwarded uncached: a fetch with haves (it depends
on what one clone has, rarely the same twice), a negotiation round without `done`, `want-ref`
and `deepen-not` (they name refs, which the server resolves as they are now), `packfile-uris`
(URIs of the server's choosing in place of objects), other v2 commands (`object-info`,
`bundle-uri`), git's 4-byte `0000` probe before a chunked request, a body coded other than gzip,
one that is not pkt-lines, and one that decodes past 64 MiB.

**Why packs are not immutable.** The objects a commit names never change, but a server answers a
want it cannot serve with `ERR upload-pack: not our ref <oid>` in a `200` (GitHub and GitLab,
2026-11-29), for a commit not pushed yet, say, and the cache cannot tell that answer from a pack
without reading it. So a pack is fresh for `pack_ttl` and fetched again after it: an error is
served for at most that long, and CI's repeats of one commit mostly fall within an hour. A
stale pack is served when the upstream fails (R19).

**Freshness and consistency.** `info/refs` and `ls-refs` are up to `refs_ttl` old, so a client
sees a push up to a minute late, and two clients may see different tips within that minute.
What they then fetch is consistent: a pack is keyed by the commits it names. A cached pack may
lack a tag created after it was fetched that `include-tag` would now add; `git fetch`, following
tags (its default), fetches in a second request the advertised tags that point at objects it
now has (`builtin/fetch.c`, `backfill_tags`), so nothing is missed.

**Answers.** Each answer keeps upstream's `Content-Type` (`application/x-git-upload-pack-
advertisement` or `-result`), and is served with `Cache-Control: no-cache, max-age=0,
must-revalidate`, as GitHub sends: gitprotocol-http says a server SHOULD keep `info/refs` from
being cached and MUST keep an `upload-pack` answer from being reused, and git never reuses one
(`Protocol::cache_control`). `info/refs` and `ls-refs` may travel coded (git accepts `deflate,
gzip, br, zstd`); a pack never is.

**Credentials.** Client credentials never go upstream (R22), so a client's own GitHub token
cannot open a private repository through the cache, and one client's private answer can never be
served to another. The cache reaches public repositories anonymously, or what its own
`fetch.headers` credentials reach, for every client it admits: such a cache is limited by its
`allow` list (and client authentication, R42, once built). An upstream `401` (GitHub's answer
for a repository that does not exist or is private, `WWW-Authenticate: Basic realm="GitHub"`) is
answered 404 (`Protocol::upstream_refused`), so git reports "repository not found" instead of
asking its credential helpers for credentials the cache would drop; a `403` stays 403. Both are
remembered for the negative TTL.

**Clients.** Rewrite the server's URLs to the cache's, so remotes, submodules and recorded URLs
keep naming the server (git-config `url.<base>.insteadOf`):

```sh
git config --global url."https://cache.example.org/github/".insteadOf "https://github.com/"
git -c url."https://cache.example.org/github/".insteadOf=https://github.com/ clone https://github.com/<owner>/<repo>
# In CI, without a config file:
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.https://cache.example.org/github/.insteadOf \
  GIT_CONFIG_VALUE_0=https://github.com/
```

Push still goes to the server (`insteadOf` rewrites push URLs too unless `pushInsteadOf` is set,
so a push through the cache is refused with 405: set `url."https://github.com/".pushInsteadOf
"https://github.com/"` to keep pushing directly). Protocol v2 (git's default) and v0
(`-c protocol.version=0`) both work.

**Upstream behaviour relied on** (checked 2026-11-29 with curl and git 2.53 against GitHub,
gitlab.com and codeberg.org): all three serve smart HTTP to a `User-Agent` that is not git's
(the core sends its own); all accept a gzip-coded request body; none advertises `session-id`,
`sideband-all`, `packfile-uris`, `ref-in-want` or `bundle-uri` (v2: `ls-refs=unborn`,
`fetch=shallow wait-for-done filter`, `server-option`, `object-format=sha1`); all answer an
unknown want with `ERR` in a `200`; GitHub answers a missing or private repository with 401.

**Git LFS.** A repository's large files are pointers in git (`oid sha256:<hex>`, `size <n>`)
whose content git-lfs downloads from an LFS server, the batch API (git-lfs `docs/api/batch.md`).
git-lfs finds that server from the remote's URL by appending `.git/info/lfs` (once, with or
without `.git` already there: `docs/api/server-discovery.md`), and it takes the remote's URL
after git's `url.<base>.insteadOf`, so the `insteadOf` rule above sends LFS to the cache too, on
the same prefix, with no other client setting (checked with git-lfs 3.7.1, 2026-11-30: `git lfs
env` names `<cache>/<repo>.git/info/lfs` as the endpoint, and clones through the cache send their
batch requests to `<cache>/<repo>.git/info/lfs/objects/batch`; git-lfs's own docs say nothing
either way).
`lfs.url` (or `remote.<name>.lfsurl`) set to `<cache>/<repo>.git/info/lfs` does the same for
one repository. Downloads only: an `upload` batch is 405.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `POST <repo>/info/lfs/objects/batch`, `"operation": "download"` | mutable (`lfs_batch_ttl`), rewritten | `<repo>/info/lfs/objects/batch#<sha256>` | `POST <upstream><repo>/info/lfs/objects/batch` with the client's body |
| `GET`/`HEAD <repo>/info/lfs/objects/<oid>/<scheme>/<authority><path>[?<query>]`, a link of a rewritten answer | immutable, verified against `<oid>` | `<repo>/info/lfs/objects/<oid>` | `GET <scheme>://<authority><path>[?<query>]`, the server's storage URL |
| an `upload` batch, a `PUT` | 405 | | |
| anything else below `info/lfs/` (the locking API, the legacy object API) | 404 | | |

The batch's `<sha256>` is over its objects' `oid` and `size`, in order: the `ref`, `transfers`
and `hash_algo` a client sends do not change a download's answer for the cache's own
credentials, so two clients asking for the same objects share it. A batch whose `hash_algo` is
not `sha256`, whose `transfers` lack `basic`, or whose oid is not 64 lowercase hex digits is 400.
The answer is rewritten so each download's `href` names the cache, carrying the storage URL the
server gave (GitHub: `https://github-cloud.githubusercontent.com/alambic/media/...?X-Amz-...`,
signed for an hour); `authenticated` is set, so git-lfs asks for no credentials for it;
`expires_in` is dropped where `expires_at` is given, since it counts from when the answer is
received and a cached answer is served later. Per-object errors (a 404 for an object the server
lacks) pass through. An answer in another `transfer` or `hash_algo` is a 502.

An object is the same bytes whatever URL brings it, so its key is the repository and oid: the
next batch's freshly signed URL is a hit, and the bytes are verified against the oid before
anyone is served. The cache fetches only from the server's own host and `lfs_hosts`, so a link
a client makes up cannot send the cache anywhere else (404). The cache's `fetch.headers` go to
the server's own origin only (`Protocol::upstream_credentials`): a storage host gets no token (S3
refuses a request with both a signature and an `Authorization`), while an object the server
serves itself (Gitea, GitLab) gets the cache's credentials. A refusal from storage (an expired
signature) is a 502, never remembered. A download the cache cannot serve becomes a per-object
error (code 422) naming why, so git-lfs reports it instead of going around the cache: one whose
`header` names fields (the batch API lets a server require them; GitHub and Hugging Face send
none for public repositories), or one on a host outside `lfs_hosts`. Errors the cache answers
below `info/lfs/` are the batch API's JSON (`{"message": ...}`), which git-lfs shows.

LFS objects of a private repository follow the rule for git itself: client credentials never go
upstream, so a client's own token cannot open them through the cache, and only what the cache's
own `fetch.headers` reach is served, to every client the cache admits.

**Not done.** A fetch with haves is never served from the cache: serving one needs a repository
to compute the pack against (Google's goblet keeps a local mirror per repository and runs
`upload-pack` on it, forwarding `ls-refs` upstream), which is stateful, runs git, and does I/O a
protocol plugin may not. git's dumb HTTP protocol, SSH and `git://` are not served.

**Renamed repositories.** git follows the redirect of its first request (`info/refs`) and then
sends its `POST`s to the new name (`http.followRedirects=initial`, `update_url_from_redirect`
in `http.c`); with `http.followRedirects=true` it follows a redirected `POST` as a `POST`, since
`http.c` sets `CURLOPT_POSTREDIR` to `CURL_REDIR_POST_ALL`. Through the cache git never sees the
`info/refs` redirect (the core follows it), so its `POST` names the old name, and the cache
follows its `301` or `302` keeping the method and body, as git would
(`Protocol::redirect_keeps_post`). Followed as a `GET`, the core's default, it would fail.

**Checked against:** gitprotocol-http, gitprotocol-v2, gitprotocol-pack, gitprotocol-common
(pkt-lines, `LARGE_PACKET_MAX`); git's `remote-curl.c` (`post_rpc`: gzip over 1 KiB, the probe,
`Git-Protocol`, `Accept`, `Content-Type`) and `fetch-pack.c` (when `done`, `want-ref`,
`agent=`, `session-id=` and `packfile-uris` are sent); git 2.53's requests (GIT_TRACE_PACKET,
GIT_TRACE_CURL) for clone, `--depth`, `--filter=blob:none`, the `actions/checkout` fetch and a
fetch in an up-to-date clone; Gitaly's pack-objects cache design and its key changes (gitaly!5716
dropped identity fields that split identical requests); goblet (its v2 handler: `ls-refs`
forwarded, `fetch` served from a local mirror); git-cache-http-server (local mirrors, client
basic credentials checked upstream). Git LFS: git-lfs's `docs/api/batch.md` (the request and
answer fields, `expires_in` preferred to `expires_at`, per-object errors and their codes, the
error body), `docs/api/server-discovery.md` (`.git/info/lfs` appended to the remote URL) and
`git-lfs-config` (`lfs.url`, `remote.<name>.lfsurl`); batch answers of GitHub and Hugging Face
for public repositories (2026-11-30: no `header`, GitHub's `expires_in` 3600 with
`X-Amz-Expires=3600`, Hugging Face's `authenticated: true` and `transfer: basic`); git-lfs
3.7.1's requests through the cache (`tests/e2e/lfs.sh`).

## TUF repositories

`cachedaddy-proto-tuf`, `type = "tuf"`: a read-only pull-through cache of a repository of The
Update Framework (R12), Sigstore's public-good trust root (`tuf-repo-cdn.sigstore.dev`) by
default, which cosign, sigstore-go, sigstore-python and sigstore-js refresh before they verify a
signature, and any other TUF repository by configuration (Sigstore's staging one, GitHub's). The
plugin is classification alone: no rewrite, no dependent plan; the core does revalidation, stale
on failure, coalescing, negative caching and verification.
[examples/tuf.toml](examples/tuf.toml) is a complete configuration, checked by `check-config` in
the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://tuf-repo-cdn.sigstore.dev` | the repository's metadata base URL, or a list of its mirrors tried in order on a connect error, a timeout or a 5xx (credentials go in `fetch.headers`) |
| `targets` | each `upstream` with `/targets` after it | where its target files are; the cache serves them below its own `/targets/` |
| `metadata_ttl` | `1m` | how long `timestamp.json`, and any metadata or target file asked for by its plain name, is fresh |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered (the next root's probe); the core's `fetch.negative_ttl` overrides it |
| `verify_target_hashes` | `true` | check a target file named `<hex>.<name>` against that digest (SHA-256 for 64 digits, SHA-512 for 128) |

**Requests.** What the clients ask (python-tuf's and go-tuf's `Updater`, which sigstore-python
and sigstore-go wrap, and tuf-js's, which sigstore-js wraps), below the cache's prefix:

| Request | Class | Upstream |
|---|---|---|
| `<N>.root.json` | immutable | `<upstream>/<N>.root.json` |
| `<N>.<role>.json` (a consistent snapshot's `snapshot`, `targets` and delegated roles, `9.registry.npmjs.org.json`) | immutable | `<upstream>/...` |
| `timestamp.json` | mutable (`metadata_ttl`), `older` by `Last-Modified` | `<upstream>/timestamp.json` |
| `<role>.json` (a repository without consistent snapshots) | mutable (`metadata_ttl`), fresh only after the cached `timestamp.json`, `older` by `Last-Modified` | `<upstream>/<role>.json` |
| `targets/<dir>/<hex>.<name>` (a consistent snapshot's target, `<sha256>.trusted_root.json`) | immutable, verified against `<hex>` | `<targets>/<dir>/<hex>.<name>` |
| `targets/<path>` by its plain name | mutable (`metadata_ttl`), fresh only after the cached `timestamp.json` | `<targets>/<path>` |
| any other path (`/`, a nested path outside `targets/`, a version `0` or with a leading zero) | 404, never asked upstream | |
| `POST`, `PUT` | 405 | |

A version is the integer the clients write (`f"{version}"`, `strconv.FormatInt`): digits from 1,
no leading zero. A role is one path segment, decoded and written as python-tuf escapes it
(`parse.quote(role, "")`: only letters, digits and `-._~` kept), so go-tuf's `url.PathEscape`
spelling (which keeps `:` and `@`) is the same entry. A target path is put in the generic
cache's normal form (unreserved escapes decoded, others in uppercase hex; `.`, `..`, an encoded
`/` or `\`, `%00` refused with 404). The query is dropped: the clients send none. The stats group
is the role, or the target's path without its digest.

**Why these classes.** The specification names every file of a consistent snapshot by what it
holds: metadata as `VERSION_NUMBER.FILENAME.EXT`, "the integer version number listed in the
metadata file", and targets as `HASH.FILENAME.EXT`, one copy per hash the targets metadata
lists; and "all released versions of root metadata files MUST always be provided", whether or
not the repository uses consistent snapshots. So every versioned file and every hashed target
is one object for good. `timestamp.json` is "the only metadata file that may be requested
without known version numbers", written in place on every signing; a repository without
consistent snapshots writes its other roles in place too.

**Freshness, and what bounds staleness.** Each refresh (spec 5.3 to 5.6) probes for the next
root (`<N+1>.root.json`, until a 404), fetches `timestamp.json`, and fetches the snapshot and
targets it names only when they are newer than the client's own copies. The client rejects a
timestamp older than the one it holds (a rollback, "New timestamp version X must be >= Y") and
one past its `expires` (a freeze); an equal one is kept as it is. So:

- *Fresh.* A cached `timestamp.json` is at most `metadata_ttl` (1 minute) behind the
  repository. A client that saw a newer one elsewhere within that minute (directly, then through
  the cache) is refused once, and right on its next refresh. Sigstore's timestamp is valid for 7
  days and signed anew once less than 6 remain (its root's `x-tuf-on-ci-expiry-period` and
  `-signing-period`; tuf-on-ci's online signing runs every six hours), so about once a day, and
  the minute costs nothing in practice; a warm refresh within it asks upstream nothing. Its revalidation is a conditional `GET` (`If-None-Match`; tuf-repo-cdn
  answers 304).
- *Never rolled back.* A revalidation answered with a `Last-Modified` older than the cached
  copy's (a CDN node behind the one asked before) is not taken (`Protocol::older`): the cached
  timestamp is served as a stale copy and asked again on the next request. GitHub's repository
  is served by GitHub Pages with `max-age=600`; Sigstore's own lost a release to its CDN keeping
  an old `snapshot.json` an hour (sigstore/root-signing#166), which is why it now serves every
  file `no-store`.
- *Consistent.* A file asked for by its plain name is fresh only while it was fetched no earlier
  than the cached `timestamp.json` (`Plan::fresh_after`, as an apt index follows its
  `InRelease`), so the cache never serves a `snapshot.json` older than the timestamp naming its
  version; a repository writing non-consistent snapshots in place still has the race the
  specification's consistent snapshots exist to remove (root-signing#171), no wider than
  directly. Sigstore uploads `timestamp.json` last (root-signing's `deploy-to-gcs.yml`), so a
  timestamp never names a version not yet there.
- *The next root.* Its 404 is remembered for `negative_ttl` (1 minute), so a rotation is seen at
  most a minute late; in that minute a client still trusting the old root may meet metadata
  signed with new keys and fail its refresh, as it would directly between the repository's
  uploads of the new root and the new timestamp. Rotations are rare (Sigstore's is at version 16
  after four years).
- *Upstream down.* A stale `timestamp.json` is served for `fetch.stale_if_error` past its TTL
  (default a day). The core reads no body to compare a document's own `expires` with the clock,
  so the cache does not stop at it: a copy served past its `expires` is refused by every client
  as a freeze, as its own expired copy would be, and nothing past that point verifies. A
  Sigstore timestamp has at least about five and a half days left when it is fetched, so a day
  of stale serving stays inside it. A cache that must never
  serve an expired timestamp sets `fetch.stale_if_error` below the repository's signing period.

**Verification.** A consistent snapshot's target is checked against the digest in its own name:
64 hex digits as SHA-256 (the plan's expected digest), 128 as SHA-512 (`request_checksums`, which
every request for that key names alike). The specification lets a repository name targets by any
algorithm, and leaves the algorithm out of the name; go-tuf picks SHA-256, then SHA-512, then the
first by name, python-tuf and tuf-js the first listed. A repository whose names carry a BLAKE2b
digest of those lengths sets `verify_target_hashes = false`. Metadata is not verified by the
cache: what names its hashes is the snapshot (and the timestamp, for the snapshot), which
Sigstore gives only versions for its top-level roles, and finding the right snapshot would need a
chain of two dependent documents (the core plans one level). The cache holds no key and checks no
signature; every client verifies every file against the root it already trusts, and the cache
never alters a byte.

**Refusals.** An upstream 401 or 403 is answered 404 and remembered like one
(`Protocol::upstream_refused`): S3 and GCS answer 403 for a missing object when listing is
denied, and go-tuf (so sigstore-go and cosign) ends its walk of root versions only on a 404,
treating any other status as a failed refresh, while python-tuf and tuf-js take 403 too.

**Compression.** Nothing is coded: the documents are a few KB (Sigstore's largest, a root, 5 KB;
its `trusted_root.json` 7 KB), and the clients check every length against the metadata.

**Clients**, with the cache at `https://cache.example.org/tuf`:

| Client | Setting |
|---|---|
| cosign 3 | `cosign initialize --mirror https://cache.example.org/tuf` once (its embedded root is the public-good repository's, which the cache serves); it writes `remote.json` in its TUF cache (`TUF_ROOT`, default `~/.sigstore/root`), which every later command reads. Or, per command, `TUF_MIRROR=https://cache.example.org/tuf TUF_ROOT_JSON=<root.json>` |
| sigstore-go | `tuf.DefaultOptions().WithRepositoryBaseURL("https://cache.example.org/tuf")`, the embedded root kept; targets are `<base>/targets` |
| sigstore-python | `sigstore --instance https://cache.example.org/tuf trust-instance <root.json>` once, then `--instance https://cache.example.org/tuf` on each command (it bundles roots for its two known URLs only) |
| sigstore-js | `tufMirrorURL: "https://cache.example.org/tuf"` with `tufRootPath` (its seeds are keyed by the mirror URL) |
| python-tuf, go-tuf, tuf-js | the cache as the metadata base URL and `<cache>/targets/` as the targets base URL |
| npm (`npm audit signatures`, provenance) | none: pacote passes sigstore only `tufCachePath` and `tufForceCache`, never a mirror |

Plain HTTP works: every byte is signed or hashed, and the client verifies it. Each client keeps
its own TUF cache per repository URL (sigstore-go and sigstore-python name the directory after
it), so moving a client onto the cache starts from its trusted root again: one walk of root
versions and a fresh snapshot, all hits once any client has asked.

**On the test VMs** (`tests/e2e/tuf.sh`, cosign 3.1.4 and sigstore-python 4.5.1, plain HTTP,
`HTTPS_PROXY` at a closed port so the clients could reach nothing but the cache). cosign's
embedded root is version 14, so a new TUF cache walks 15 and 16, probes 17 (404), and fetches the
timestamp, snapshot 166, targets 14, `signing_config.v0.2.json` and `trusted_root.json`; and
every cosign command refreshes twice (sigstore-go's client for the signing config, then for the
trusted root). `cosign initialize --mirror` and `cosign verify-blob` of cosign's own release
binary against its Sigstore bundle: directly 5.7 s; cold through the cache 3.2 s, 8 upstream
fetches for 8 objects, the metadata and `trusted_root.json` byte for byte the direct run's; warm
(a new TUF cache, within the minute) 0.9 s and nothing upstream, as for a second verify with the
same TUF cache. Past the TTL and the negative TTL, a verify sent two requests upstream: the
timestamp, revalidated (304), and root 17's probe; both refreshes of the command were served by
those. Sixteen cold initialisations and verifies at once, each with its own TUF cache: 224
requests, 8 upstream fetches, the rest coalesced, hits or remembered 404s, in 11 s (16 cosign
processes on 2 cores). sigstore-python trusting the cache from root 5 (`trust-instance`; the
first it takes: roots 1 to 3 write `expires` with fractions or an offset, which python-tuf does
not parse, and root 4's own signatures do not verify under it, directly as through the cache) walked
roots 6 to 16 through it and verified the same binary, its `trusted_root.json` equal to cosign's.
npm cannot be pointed at a mirror (above), so it was not run.

**Checked** on 2026-11-29:
- The TUF specification (theupdateframework/specification, 2026-10-08): the client workflow
  (5.3 the root's `N+1` probe "if this file is not available", 5.4 `timestamp.json` "of the
  fixed form FILENAME.EXT", rollback and freeze checks, 5.5 and 5.6 `VERSION_NUMBER.FILENAME.EXT`
  under consistent snapshots, 5.7 "Fetch target" `HASH.FILENAME.EXT` with "one of the hashes"),
  and *Consistent snapshots* (one copy per listed hash, the algorithm not in the name, the
  timestamp written without a version, every root version kept).
- python-tuf's `ngclient` (`updater.py`: the URLs, `parse.quote(rolename, "")`, the first hash as
  the prefix, 403 and 404 ending the root walk, `max_root_rotations` 256, the snapshot and
  targets downloaded only when the local copy is not valid for the new timestamp;
  `trusted_metadata_set.py`: the rollback, equal-version and expiry checks; `urllib3_fetcher.py`).
- go-tuf v2 (`metadata/updater/updater.go`: `url.PathEscape` of the role, only 404 ending the root
  walk, `selectTargetHashAlgorithm` preferring SHA-256 then SHA-512); sigstore-go's `pkg/tuf`
  (`DefaultMirror`, the targets at `<base>/targets`, the local cache named after the URL, a refresh
  on every client unless `CacheValidity` or `ForceCache`).
- cosign 3 (`cmd/cosign/cli/initialize`, `pkg/cosign/tuf.go`, `pkg/cosign/env`: `--mirror`,
  `remote.json`, `TUF_ROOT`, `TUF_MIRROR`, `TUF_ROOT_JSON`, the embedded root for the default
  mirror only); sigstore-python (`_internal/tuf.py`: the Updater's URLs, the bundled roots for its
  two URLs, `bootstrap_root`; `_cli.py`: `--instance`, `trust-instance`); sigstore-js
  (`@sigstore/tuf`: `mirrorURL`, `rootPath`, seeds keyed by mirror URL, `<mirror>/targets`) and
  tuf-js (403 and 404 ending the root walk); pacote's `lib/registry.js` (no mirror option).
- sigstore/root-signing issues #166 (a CDN's hour-old `snapshot.json`, hence `no-store`) and #171
  (non-consistent uploads racing clients; consistent snapshots adopted), its `online-sign.yml`
  (every six hours) and `deploy-to-gcs.yml` (everything `no-store`, `timestamp.json` uploaded
  last), and `16.root.json` (consistent snapshots; the timestamp's 7-day expiry and 6-day signing
  period, the snapshot's 10 years).
- Answers of tuf-repo-cdn.sigstore.dev: `cache-control: no-store`, an MD5 `ETag` and
  `Last-Modified` on every file, 304 for `If-None-Match`, 404 for a missing object (roots 17 on,
  plain `snapshot.json`, `targets/trusted_root.json`), roots 1 to 16, `timestamp.json` version 847
  naming snapshot 166 by version alone, `166.snapshot.json` naming `targets.json` 14 by version
  and the delegated roles with hashes, `14.targets.json` (11 targets, the delegated role
  `registry.npmjs.org`), `targets/<sha256>.trusted_root.json` hashing to its name;
  tuf-repo-cdn.sigstage.dev the same; tuf-repo.github.com from GitHub Pages with `max-age=600`.

## Helm chart repositories

`cachedaddy-proto-helm`, `type = "helm"`: a read-only pull-through cache of one HTTP chart
repository (Helm's "The Chart Repository Guide": an `index.yaml` and the packaged charts it
links). One cache per repository. OCI registries that hold charts are served by the OCI cache;
this is for the classic HTTP repositories. [examples/helm.toml](examples/helm.toml) is a complete
configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | required | the repository's URL, as `helm repo add` takes it; its index is `<upstream>/index.yaml` (credentials go in `fetch.headers`, sent only to its origin) |
| `chart_hosts` | `["github.com"]` for a repository on `*.github.io`, else none | hosts besides the repository's own that charts are fetched from: exact names, or `*.<domain>` for any name below it |
| `index_ttl` | `10m` | how long `index.yaml` is fresh: a released chart is seen at most this late |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET`/`HEAD /index.yaml` | mutable (`index_ttl`), rewritten, compressible | `/index.yaml` | `<upstream>/index.yaml` |
| `GET`/`HEAD /charts/<chart>/<sha256>/<scheme>/<authority><path>[?<query>]` | immutable, verified against `<sha256>` | the path and query | `<scheme>://<authority><path>[?<query>]` |
| the same with `-` for the digest (a version whose `digest` is missing or not 64 hex digits) | immutable, unverified | the path and query | as above |
| the same with `.prov` after the path, the chart's provenance file | immutable, unverified | `/charts/<chart>/-/prov/<url>`, whatever digest the link carries | the chart's URL with `.prov` |
| any other method | 405 | | |
| anything else | 404 | | |

**The index.** Each entry of `entries.<chart>` is a chart version: its `Chart.yaml` fields plus
`urls`, `digest` and `created`. The guide does not define `digest`; it is the SHA-256 of the
`.tgz` (every chart pulled in `tests/e2e/helm.sh`, from three repositories, hashed to it). Each of
its `urls` becomes the cache's link above, carrying the chart's name, the version's digest and the
chart's URL: an absolute URL as it is, a relative one resolved against the repository URL with a
`/` after it (charts.jetstack.io links `charts/cert-manager-v1.21.3.tgz`), as Helm resolves it.
The link's last segment stays the chart's filename, which `helm pull` saves the chart as, and
`helm pull --verify` asks for the provenance file at the chart's URL with `.prov` appended, which
the cache serves too. A URL on a host that is neither the repository's nor in `chart_hosts`, or
one the cache would not fetch (`..`, credentials, an IP literal), is left as it is, so the client
fetches it directly.

An index is large: prometheus-community's was 6.9 MB on 2026-11-30, grafana's 4.1 MB. It is not
parsed into a tree and written back. A streaming YAML parser (saphyr-parser) reports each scalar
with its span; the URLs under `entries.<chart>[<n>].urls` are noted with their version's
`digest` (before or after them), and only those spans are replaced, each with a double-quoted
scalar (a JSON string: valid YAML in block and flow style, and an index served as JSON stays
JSON). Every other byte, formatting and comment stays. The rewrite needs the document, its copy
and the spans: within the three times its size the core reserves from `limits.memory` for a
rewrite. A document that is not YAML is a 502, and the core serves its stale copy if it has one.

**Charts.** A chart is fetched from the URL its link carries, only from the repository's own host
or `chart_hosts`, so a link a client makes up cannot send the cache anywhere else (404), and
verified against the digest the index gave: the core refuses to store or serve a mismatch. Its
key is its link, so the same URL with another digest is another object. chart-releaser, the usual
tool for repositories on GitHub Pages, uploads charts as release assets
(`https://github.com/<owner>/<repo>/releases/download/<tag>/<chart>.tgz`), which redirect to
`release-assets.githubusercontent.com`: that host is a redirect host for any chart fetched from
`github.com` (`Protocol::redirect_hosts`). The cache's `fetch.headers` go to the repository's
origin only (`Protocol::upstream_credentials`), never to github.com or another chart host.

**Credentials.** Client credentials never go upstream (R22): `helm repo add --username` sends
basic credentials to the cache, which checks them if it authenticates clients (R42) and drops
them. A private repository is reached with the cache's own `fetch.headers`, for every client the
cache admits.

**Clients.** `helm repo add <name> https://cache.example.org/helm/<name>`, then `helm repo
update`, `helm search repo`, `helm pull`, `helm install` and `helm upgrade` as usual; a
`Chart.yaml` dependency names the cache's URL as its `repository` for `helm dependency update`.
Checked with Helm 3.19.2 and 4.3.2 (`tests/e2e/helm.sh`), `helm dependency update` with Helm
4.3.2.

**Checked against:** Helm's chart repository guide (`index.yaml` at the repository's root,
`urls`, `digest`, `created`, charts not required to be on the index's server, `.prov` files beside
the charts) and its provenance guide (the `.prov` file at the chart's URI with `.prov` appended); the
indexes of charts.jetstack.io (relative `urls`), kubernetes.github.io/ingress-nginx,
prometheus-community.github.io/helm-charts and grafana.github.io/helm-charts (GitHub release
assets, redirected to `release-assets.githubusercontent.com`) on 2026-11-30; Helm 3 and 4 through
the cache (`tests/e2e/helm.sh`): the digest `helm pull` saves is the index's.

## Hugging Face Hub

`cachedaddy-proto-huggingface`, `type = "huggingface"`: a read-only pull-through cache of the
Hugging Face Hub's file downloads and the API documents its clients read on the way.
`huggingface_hub` (and the `hf` CLI, `transformers`, `sentence-transformers` and the rest built on
it) reach it with one setting, `HF_ENDPOINT=https://cache.example.org/hf`; git and Git LFS clones
of Hub repositories go through a `git` cache instead (see *git*, `lfs_hosts`).
[examples/huggingface.toml](examples/huggingface.toml) is a complete configuration, checked by
`check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://huggingface.co` | the Hub's URL, as `HF_ENDPOINT` takes it (credentials go in `fetch.headers`, sent only to its origin) |
| `metadata_ttl` | `1m` | how long the `/api/` documents are fresh, and so which commit a branch or tag names: a push is seen at most this late |
| `negative_ttl` | `1m` | how long an upstream 404 or 410, or a refusal, is remembered; the core's `fetch.negative_ttl` overrides it |

`<repo>` is `<namespace>/<name>` (one name for the oldest models), after `datasets/`, `spaces/` or
`kernels/` for those kinds of repository; `<kind>s` is `models`, `datasets`, `spaces` or `kernels`.
Revisions and file paths are kept percent-encoded as the client sent them (`huggingface_hub`
encodes a revision whole: `refs%2Fpr%2F1`).

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET`/`HEAD /<repo>/resolve/<commit>/<file>` (40 hex digits) | immutable, verified by the SHA-256 the Hub names, fetched in parts when large | the path (any query dropped) | `<upstream>/<repo>/resolve/<commit>/<file>`, its redirect to the CDN followed |
| `GET`/`HEAD /<repo>/resolve/<branch or tag>/<file>` | planned from `/api/<kind>s/<repo>/revision/<rev>`: the file at the commit its `sha` names, as above | the commit's | as above |
| the same when that document is out of reach (not found, refused, too large) | mutable (`metadata_ttl`) | the path | `<upstream>/<repo>/resolve/<rev>/<file>` |
| `GET`/`HEAD /api/<kind>s/<repo>`, `.../revision/<rev>`, `.../refs` | mutable (`metadata_ttl`), compressible | path and query | the same below `<upstream>` |
| `GET`/`HEAD /api/<kind>s/<repo>/tree/<rev>[/<path>]` | mutable (`metadata_ttl`), compressible, rewritten | path and query | the same below `<upstream>` |
| any other method | 405 | | |
| anything else (`/<repo>/blob/...`, the Xet token, `paths-info`, uploads) | 404 | | |

**A file.** `hf_hub_download` sends a `HEAD` of the file's `resolve` URL and reads its commit
(`X-Repo-Commit`), its ETag (`X-Linked-Etag`, else `ETag`) and its size (`X-Linked-Size`, else
`Content-Length`); without a commit or an ETag it refuses to download. It then downloads with a
`GET` of the URL in `Location` when the Hub redirected it to another host, else of the URL it asked
(`huggingface_hub` 2.5.0, `file_download.py`: `get_hf_file_metadata`,
`_get_metadata_or_catch_error`). The Hub answers a file in LFS with a 302 to its CDN
(`us.aws.cdn.hf.co`, `cas-bridge.xethub.hf.co`, `cdn-lfs.hf.co`: below `hf.co`) carrying those
three fields, `X-Linked-Etag` being the file's SHA-256, the LFS pointer's oid; it answers a file in
git with a 307 within the Hub (`/api/resolve-cache/...`) whose answer carries the commit and the git
blob's SHA-1 as its `ETag` (both seen on 2026-12-04). The cache follows the redirect itself, so
the client gets a 200 with no `Location` and downloads from the cache. It carries the three fields
from the Hub's redirect onto the CDN's answer (`Protocol::redirect_fields`, see *The fetcher*), so
they are stored with the file and served exactly as the Hub sent them, and checks the bytes
against the SHA-256 as they stream in (`answer_checksums`; a git blob's SHA-1 hashes a header with
the bytes, so a file in git is not verified by it). The CDN's own `ETag` (its Xet hash) is served
as `ETag`; clients read `X-Linked-Etag` first. A file at a branch or tag is planned from the
revision's document (`Class::Dependent`): the document `snapshot_download` and `model_info` read
themselves, cached for `metadata_ttl`, names the commit in `sha`, and the file is the commit's
entry, fetched once for every branch, tag and commit that names it. `snapshot_download` asks for
every file at the commit it read, so it never needs that step. The commit's document can be large
for a repository of many files (its `siblings`); past the memory cap, or when it is not found or
refused, the file is fetched at the branch and kept for `metadata_ttl`, so the Hub's own answer
(its 404 and `X-Error-Code` included) reaches the client.

**Xet.** The Hub stores new files in Xet, and `huggingface_hub` downloads a file from Xet storage
directly (`hf_xet`, a default dependency) when the `HEAD` names an `X-Xet-Hash` and a `Link` with
`rel="xet-auth"`, or when the file listing it keeps from `snapshot_download` names an `xetHash`,
fetching a token from `<endpoint>/api/<kind>s/<repo>/xet-read-token/<commit>` and then the Xet
services, never the endpoint (`utils/_xet.py`, `_tree_cache.py`). The cache never serves those
fields (only the core's and the protocol's stored fields are served), drops `xetHash` from every
entry of a file listing, and answers the token's path 404, so clients download with plain `GET`s
through the cache, with no client setting (`HF_HUB_DISABLE_XET` is not needed).

**Listings.** A file listing (`list_repo_tree`, which `snapshot_download` reads at the commit) is
paginated, 1000 entries a page, the next page linked absolutely in `Link: <...>; rel="next"`
(`utils/_pagination.py`); the rewrite points it at the cache, as the GitHub API preset does. A
rewritten listing is JSON written again: its entries' keys may come in another order, and nothing
else changes (`lfs.oid` and `lfs.size` stay).

**Errors.** The Hub's 404 names its reason in `X-Error-Code` (`EntryNotFound`, `RevisionNotFound`)
and, for a missing file, the commit in `X-Repo-Commit`; `huggingface_hub` raises
`RemoteEntryNotFoundError` or `RevisionNotFoundError` from them, records a missing file at that
commit, and libraries built on it probe optional files that way (`utils/_http.py`,
`hf_raise_for_status`). Both fields are stored fields, kept with the remembered 404 (see *The
fetcher*, negative caching). The Hub answers 401 for a private, gated or missing repository it will
not show the cache, 403 for a token without access; the cache answers the same status
(`upstream_refused`), remembered for the negative TTL, and `huggingface_hub` reports a repository
it cannot access.

**Credentials.** The cache fetches as itself: anonymously, or with the token in its
`fetch.headers` (`authorization = "Bearer hf_..."`, from the environment), which goes to the Hub's
origin alone and never to the CDN, whose URLs are signed. A client's token never goes upstream
(R22; `huggingface_hub` sends the logged-in user's token to the endpoint on every request), so
nothing a token of one client can read is ever served to another: what the cache holds is what
its own identity reads. Passing clients' tokens through uncached would leave every logged-in user
uncached, and keying entries by token would store a copy of each file per user; neither is done. A
private or gated repository is cached only when the operator gives the cache a token that reads
it, and then every client the cache admits reads it: such a cache belongs behind `allow` or client
authentication (R42). With client authentication, clients send the cache's token as `HF_TOKEN`,
which `huggingface_hub` sends as `Authorization: Bearer`.

**Clients.** `HF_ENDPOINT=https://cache.example.org/hf` for `huggingface_hub` (`hf_hub_download`,
`snapshot_download`, `HfApi.model_info`, `list_repo_tree`), the `hf` CLI (`hf download`) and
everything built on them. Checked with `huggingface_hub` 2.5.0 (`tests/e2e/huggingface.sh`). The
`hf` CLI also asks for `/api/agent-harnesses` (a registry it uses to name the AI agent running it,
`utils/_detect_agent.py`); the cache answers 404 and the CLI goes on without it.

**Checked against:** `huggingface_hub` 2.5.0's source (`file_download.py`, `_snapshot_download.py`,
`_tree_cache.py`, `hf_api.py`, `utils/_http.py`, `utils/_xet.py`, `utils/_pagination.py`,
`constants.py`) and its environment variables reference (`HF_ENDPOINT`); the Hub's answers on
2026-12-04 for a public model's files in LFS and in git, a missing file and revision, a missing and
a gated repository, a revision's document, a file listing and a paginated one.
## NuGet

`cachedaddy-proto-nuget`, `type = "nuget"`: a read-only pull-through cache of one NuGet v3 feed
(Microsoft's "NuGet Server API"), nuget.org's by default. One cache per feed. A feed is a
*service index*, a JSON document listing the feed's *resources*, each an absolute URL (`@id`) of a
versioned `@type`, which may be on other hosts than the index. Clients find everything else
through it, so the cache rewrites it. [examples/nuget.toml](examples/nuget.toml) is a complete
configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | `https://api.nuget.org/v3/index.json` | the feed's service index URL, as a `nuget.config` source names it (credentials go in `fetch.headers`, sent only to its origin) |
| `resource_hosts` | `["*.nuget.org"]` for nuget.org, else none | hosts besides the service index's own whose resources the cache serves: exact names, or `*.<domain>` for any name below it. nuget.org's search is on `azuresearch-usnc.nuget.org` and `azuresearch-ussc.nuget.org` |
| `index_ttl` | `1h` | how long the service index is fresh |
| `metadata_ttl` | `10m` | how long version lists, registration documents and vulnerability data are fresh: a published version is seen at most this late |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |
| `verify_blob_sha512` | `true` | verify a `.nupkg` against the SHA-512 its answer names in `x-ms-meta-sha512` (see *Packages* below) |

| Request | Class | Upstream |
|---|---|---|
| `GET`/`HEAD /v3/index.json` | mutable (`index_ttl`), rewritten, compressible | `<upstream>` |
| `.../flat/<scheme>/<authority><base>/<id>/index.json` | mutable (`metadata_ttl`), compressible; stats group `<id>` | `<scheme>://<authority><base>/<id>/index.json` |
| `.../flat/<scheme>/<authority><base>/<id>/<version>/<id>.<version>.nupkg` | immutable, verified (below) | as above |
| `.../flat/.../<id>/<version>/<id>.nuspec`, `.../<id>/<version>/readme` | immutable | as above |
| `.../registration/<scheme>/<authority><path>.json` | mutable (`metadata_ttl`), rewritten, compressible | `<scheme>://<authority><path>.json` |
| `.../search/<scheme>/<authority><path>[?<query>]` | passed through, never stored | `<scheme>://<authority><path>[?<query>]` |
| `.../vulnerabilities/<scheme>/<authority><path>.json` | mutable (`metadata_ttl`), rewritten, compressible | as above |
| `.../data/<scheme>/<authority><path>.json` | mutable (`metadata_ttl`), compressible | as above |
| any method to `/publish` or below it | 405 | |
| any other method | 405 | |
| anything else (a host neither the index's nor in `resource_hosts`, a query outside search, `..`) | 404 | |

Each link carries the upstream URL it stands for, as the Helm cache's chart links do, so the
protocol maps a request back to it with no lookup: no I/O, no state, and the same key whichever
document named it. A resource's base URL may change "based on implementation or infrastructure
changes" (Microsoft's docs); the cache follows the service index.

**The service index.** Each resource's `@id` is rewritten by its `@type`'s name (the part before
`/`), whatever its version:

| `@type` | Link |
|---|---|
| `PackageBaseAddress` (the flat container), `ReadmeUriTemplate` (below it, a URI template whose `{lower_id}` and `{lower_version}` the client fills in) | `flat` |
| `RegistrationsBaseUrl` (every hive: plain, `/3.4.0` gzip, `/3.6.0` gzip with SemVer 2.0.0, `/Versioned`) | `registration` |
| `SearchQueryService`, `SearchAutocompleteService` | `search` |
| `VulnerabilityInfo` | `vulnerabilities` |
| `RepositorySignatures` | `data` |
| `PackagePublish`, `SymbolPackagePublish` | `<cache>/publish`, refused |
| anything else: `Catalog`, the web pages' templates (`PackageDetailsUriTemplate`, `ReportAbuseUriTemplate`, `OwnerDetailsUriTemplate`), nuget.org's undocumented ones (`LegacyGallery`, `SearchGalleryQueryService`, `PackageStaging`, the display metadata templates) | left as the feed wrote it |

A URL on a host that is neither the index's nor in `resource_hosts`, or one the cache would not
fetch, is also left as it is: the client then goes there directly, which Microsoft's docs warn
breaks where nuget.org is blocked, so `resource_hosts` must cover a feed's resource hosts for an
isolated network. The rewrite replaces only the spans of those strings (a scan that keeps every
other byte, as the npm cache's does) after parsing the document once for the types.

**Registrations.** The registration index of a package (`<hive>/<id>/index.json`) holds pages,
inlined (nuget.org inlines fewer than 128 versions) or linked by `@id` to be fetched, and each page
holds leaves, each a version with its `catalogEntry` and its `packageContent`, the `.nupkg` URL.
The cache rewrites, in an index, a page and a leaf document, the URLs that name registration
documents (each document's `@id`, `parent` and `registration`; the pages' and leaves' `@id`,
`parent` and `registration`) to `registration` links, keeping an inlined page's `#page/...`
fragment, and `packageContent` (a leaf's, and its catalog entry's legacy copy) to `flat` links:
the same link, and so the same entry, as the flat container's own. The catalog entry's `@id` and
its dependencies' URLs are the catalog's and are left alone. nuget.org's `/3.4.0` and `/3.6.0`
hives answer `Content-Encoding: gzip` whatever a request accepts (seen 2026-12-04); a registration
document is compressible, so the core decodes it before the rewrite, stores it plain and derives
its codings. `dotnet restore` reads the flat container; the registrations serve the other commands
and Visual Studio's package details.

**Packages.** The flat container lists a package's versions (`<id>/index.json`, listed and
unlisted alike, mutable) and serves `<id>/<version>/<id>.<version>.nupkg` and
`<id>/<version>/<id>.nuspec`, both lowercased by the client (`ToLowerInvariant`) and immutable: a
package ID and version name one content (nuget.org's deletion policy; a deleted-and-republished
version is "very rare" and breaks the client's own assumption too). The catalog's `packageHash`
(SHA-512, base64) is the feed's documented digest of a `.nupkg`, but reaching it takes two lookups
whose URLs are not predictable (the registration leaf, then its `catalogEntry`), and the core's
`checksum_documents` reads one document at a path made from the request; so the catalog is not
used. nuget.org's package storage names the same digest in every `.nupkg` answer's
`x-ms-meta-sha512` field (Azure Blob Storage user metadata, which the NuGet API docs do not
mention, so the check relies on an undocumented field; seen equal to the catalog's `packageHash`
and to the package's own SHA-512 for all 33 packages `tests/e2e/nuget.sh` restores):
`answer_checksums` reads it, and the core fails closed on a mismatch, storing nothing and serving
no whole body. An answer without the field
(another feed) is stored unverified; `verify_blob_sha512 = false` turns it off. Clients verify
anyway: nuget.org repository-signs every package, which a restore verifies on Windows and, from
the .NET 8 SDK, on Linux (`DOTNET_NUGET_SIGNATURE_VERIFICATION`; Microsoft's "NuGet signed-package
verification"), and `packages.lock.json` records each package's SHA-512 (`contentHash`), which a locked restore
checks.

**Search.** Search and autocomplete are passed through, never stored: their answers depend on a
query and change constantly. Their results name registration URLs (`registration`, each version's
`@id`), which are not rewritten, so Visual Studio's package details after a search read the feed
directly; `dotnet restore` never searches.

**Vulnerabilities.** NuGet 6.7 and later (the .NET 8 SDK) audit a restore against the feed's
`VulnerabilityInfo`: an index (a JSON array of `{"@name", "@id", "@updated"}`, its `@id`s
absolute) of vulnerability files. The index is rewritten, its `@id`s to `data` links; the files
are served as the feed sends them. nuget.org serves both gzip-coded whatever is asked, like the
hives.

**Publishing.** The cache is read-only: `PackagePublish` and `SymbolPackagePublish` point at
`<cache>/publish`, where `dotnet nuget push` (a `PUT`), delete (`DELETE <id>/<version>`) and relist
(`POST`) get 405, as does any method but `GET` and `HEAD` anywhere else.

**Credentials.** Client credentials never go upstream (R22): a `<packageSourceCredentials>` entry
sends basic credentials to the cache, which checks them if it authenticates clients (R42) and
drops them. A private feed is reached with the cache's own `fetch.headers`, sent to the service
index's origin only (`upstream_credentials`), never to a resource host or a redirect elsewhere.
A feed whose packages redirect to storage on another host (Azure Artifacts, GitHub Packages)
needs that host in `fetch.redirect_hosts`.

**Clients.** The cache's service index replaces the feed in `nuget.config`, which `dotnet`,
`nuget.exe`, MSBuild and Visual Studio read:

```xml
<packageSources>
  <clear />
  <add key="cache" value="https://cache.example.org/nuget/v3/index.json" />
</packageSources>
```

or, adding it beside the sources already configured:

```sh
dotnet nuget add source https://cache.example.org/nuget/v3/index.json --name cache
```

With client authentication (the .NET SDK on Linux and macOS stores no encrypted passwords):

```sh
dotnet nuget update source cache --username ci --password $TOKEN --store-password-in-clear-text
```

Then `dotnet restore`, `dotnet add package`, `dotnet list package --outdated` and `dotnet package
search` as usual. NuGet in the .NET 9 SDK and later refuses a plain-HTTP source (NU1302): reach the
cache over HTTPS, or, on a network you trust, add `allowInsecureConnections="true"` to the `<add>`
element (`--allow-insecure-connections` for `dotnet nuget add source`).

On the test VMs (`tests/e2e/nuget.sh`, .NET SDK 10.0.404, plain HTTP, 2026-12-04), a console
project with Newtonsoft.Json, Serilog, Serilog.Sinks.Console, Polly and
Microsoft.Extensions.Hosting (33 packages) restored, built and ran with nuget.org blocked: cold in
5.8 s with 71 upstream requests (the service index, the vulnerability index and its two files, the
repository signatures, 33 version lists, 33 packages; 12.3 MB), warm in 3.6 s with none; the lock
file and every package's SHA-512 equal a restore straight from nuget.org, and no NU1900 (the audit
went through the cache). Sixteen parallel cold restores, each with its own packages folder and
HTTP cache, wrote the same lock file in 24.5 s and fetched each of the 71 objects upstream once
(138 requests joined a fetch under way). `dotnet list package --outdated`, `dotnet package search`
and `dotnet nuget add source` worked through the cache; `dotnet nuget push` got 405.

**Checked against:** Microsoft's NuGet Server API reference (learn.microsoft.com/nuget/api): the
overview (resources and which are required, redirects, the methods), the service index
(`@id` absolute, `http` or `https`; several resources may share a `@type`; resources on other
hosts break isolated networks), the package base address (version list, `.nupkg` and `.nuspec`
URLs, lowercase IDs and normalized versions, 404 for none), the registration base URL (the
`@type`s and which hives are gzip-coded or carry SemVer 2.0.0; index, page and leaf shapes; page
inlining; page and leaf URLs not predictable; `published` of 1900 for unlisted), search (query
parameters, `registration` and `@id` in results), vulnerability info (the index's absolute `@id`s,
1 to 16 pages), the catalog (`packageHash`, base64, `packageHashAlgorithm` `SHA512` on nuget.org;
not used by the official client) and push and delete (`PUT`, `DELETE`, `POST` on the publish
resource); nuget.org's service index, registration documents, vulnerability index and `.nupkg`
answers' fields on 2026-12-04.

## Terraform and OpenTofu

`cachedaddy-proto-terraform`, `type = "terraform"`: a read-only pull-through cache of providers
and modules from `registry.terraform.io`, `registry.opentofu.org` and any registry configured,
told apart by the registry's host in the path. Providers are served by the provider network
mirror protocol, written from the provider registry protocol; modules by the module registry
protocol itself, their locations pointed at the cache. One type for both: they share the
registries, their hosts and their credentials, and a client sets both up in one CLI
configuration file. [examples/terraform.toml](examples/terraform.toml) is a complete
configuration, checked by `check-config` in the tests.

| Key | Default | Meaning |
|---|---|---|
| `registry` | `registry.opentofu.org` and `registry.terraform.io` | the registries served, each a `[[cache.registry]]` table; one with the host of a default replaces it |
| `registry.host` | required | the registry's host as provider and module addresses write it (lowercase, an optional port): the path segment after `/providers/` and `/modules/` |
| `registry.providers` | `https://<host>/v1/providers/` | its provider registry API (service `providers.v1`; both public registries' `/.well-known/terraform.json` name `/v1/providers/`) |
| `registry.modules` | `https://<host>/v1/modules/` | its module registry API (service `modules.v1`) |
| `registry.download_hosts` | `["releases.hashicorp.com", "github.com"]` for registry.terraform.io, `["github.com"]` for registry.opentofu.org, else none | hosts besides the API's that packages, checksum files and module archives are fetched from: exact names, or `*.<domain>` for any name below it |
| `registry.credentials` | `false` | whether the cache's `fetch.headers` go to this registry's API: one cache serves several registries, and a token for one must not reach the others; they never go to a download host |
| `git` | none | git caches that module sources on a git host point at, by host: a URL, or a path on the cache's own origin (`{ "github.com" = "/github" }`) |
| `index_ttl` | `10m` | how long a version listing is fresh (a provider's `index.json`, a module's `versions`): a release is seen at most this late |
| `version_ttl` | `24h` | how long a document about one version is fresh: its download documents, its `<version>.json`, a module version's location |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

| Request | Class | Key | Upstream |
|---|---|---|---|
| `GET`/`HEAD /providers/<host>/<ns>/<type>/index.json` | mutable (`index_ttl`), rewritten, compressible | the path | `<providers>/<ns>/<type>/versions` |
| `GET`/`HEAD /providers/<host>/<ns>/<type>/<version>.json` | planned from the `linux_amd64` download document (`Class::Dependent`): mutable (`version_ttl`), rewritten, compressible | the path | the checksum file (`shasums_url`) |
| the same, when that document cannot be had | mutable (`index_ttl`), rewritten | the path and `?platforms` | `<providers>/<ns>/<type>/versions` |
| `GET`/`HEAD /providers/<host>/<ns>/<type>/<version>/download/<os>/<arch>` | mutable (`version_ttl`), compressible | the path | `<providers>/<ns>/<type>/<version>/download/<os>/<arch>` |
| `GET`/`HEAD /providers/<host>/<ns>/<type>/<version>/terraform-provider-<type>_<version>_<os>_<arch>.zip` | planned from that platform's download document: immutable, verified against its `shasum` | the path | its `download_url` |
| `GET`/`HEAD /modules/<host>/<ns>/<name>/<system>/versions` | mutable (`index_ttl`), compressible | the path | `<modules>/<ns>/<name>/<system>/versions` |
| `GET`/`HEAD /modules/<host>/<ns>/<name>/<system>/<version>/download` | mutable (`version_ttl`), rewritten | the path | `<modules>/<ns>/<name>/<system>/<version>/download` |
| `GET`/`HEAD /modules/<host>/<ns>/<name>/<system>/<version>/archive/<hash>/<file>` | planned from the download step's answer: immutable, verified when its location has `checksum=sha256:` | the path (no query) | the archive the location names |
| any other method | 405 | | |
| anything else (a host no registry has) | 404 | | |

**The mirror's documents.** A network mirror answers `<host>/<ns>/<type>/index.json` (a
`versions` object whose keys are the versions) and `<host>/<ns>/<type>/<version>.json` (an
`archives` object keyed `<os>_<arch>`, each with a `url` resolved against the document and
optional `hashes`), both as `application/json`, which both CLIs require. `index.json` is the
registry's version listing rewritten. `<version>.json` comes from the version's checksum file,
the `sha256sum`-format `*_SHA256SUMS` the registry signs: every `<anything>_<version>_<os>_<arch>.zip`
it lists is a package, linked to the cache as `<version>/terraform-provider-<type>_<version>_<os>_<arch>.zip`
(relative, so it follows the alias the client used), with `zh:<sha256>`, the hash scheme for the
SHA-256 of a registry's `.zip`. The file's URL is in a version's download document; the cache
reads the `linux_amd64` one (every provider in both public registries publishes it), the same
entry the `linux_amd64` package is planned from. A provider without it (its download document 404)
gets the version's platforms from the version listing instead, without hashes: the protocol makes
`hashes` optional, and the cache still verifies each package itself.

**`h1:` hashes.** The other hash scheme, `h1:`, is computed over a package's unpacked files, so it
cannot be had without fetching and unpacking every platform's package, and no registry document
carries it. The cache serves `zh:` only and verifies the `.zip`'s SHA-256. A client installing
from a mirror computes `h1:` itself from what it unpacked and records it in
`.terraform.lock.hcl`, the same value a direct install records for that platform. terraform
records a mirror's `zh:` hashes only from a signed source, so a lock file it writes through the
cache holds the installed platform's `h1:`; tofu also records the installed platform's `zh:` from
the mirror (seen in `tests/e2e/terraform.sh`). Either way every hash is one a direct install
records too (a direct install records every platform's `zh:`, and tofu's every platform's `h1:`
too, from its registry's `packages`), and a lock file from a direct install is kept as it is.
`terraform providers lock` adds the other platforms'.

**Packages.** A package is planned from its own platform's download document (cached, so a second
platform costs one small document), fetched from its `download_url` (a relative one resolved
against the document's URL, as the protocol says), and verified against its `shasum`, which the
registry protocol defines as the package's entry in the checksum file; the client verifies the
same bytes against the `zh:` from the checksum file. Only the registry's API host and its
`download_hosts` are fetched from: a document naming any other is a 502. GitHub release downloads
redirect to `release-assets.githubusercontent.com`, a redirect host for anything fetched from
`github.com`. The checksum file's signature is not checked: the download document's keys come
from the same registry over the same TLS, so it would add nothing without keys pinned in the
configuration (a mirror install does no signature check either).

**Modules.** The module registry protocol's version listing has no URLs and is served as the
registry answers it. Its download step names the module's location: registry.terraform.io
answers `204 No Content` with an `X-Terraform-Get` field, registry.opentofu.org a `200` with a
JSON `location`. The core takes a 204 to a plan that rewrites as a document with no body (see
`Plan::rewrite`), and the cache answers both kinds with a `200` carrying the location in both
places: terraform reads the field after a 200 or 204, tofu the body's `location` first. A
location takes a module `source`'s syntax (a forced getter such as `git::`, a URL, a
`//subdirectory`, a query), and one of two kinds is pointed at the cache:
- **An archive over HTTP**: an `http` or `https` URL on the registry's API host or its
  `download_hosts`, or a location starting with `/`, `./` or `../`, which both clients resolve
  against the download step's URL. Its link is `<version>/archive/<hash>/<file>` with the
  location's `//subdirectory` and query after it: `<file>` is the URL's last segment, since the
  client tells an archive's format by its extension or `archive=`, and `<hash>` is the first 16
  hex digits of the location's SHA-256, so a location the registry changes is a new link. The
  archive is planned from the download step's cached answer, which keeps the registry's own
  location in `X-Cachedaddy-Upstream-Get`; a link whose hash or file is not that location's is a
  404. It is fetched without the subdirectory and the client's own `archive` and `checksum`
  arguments, verified when `checksum=sha256:<hex>` names its digest, and kept.
- **A git repository over HTTP** (`git::https://<host>/<path>`, or GitHub's shorthand
  `github.com/<owner>/<repo>`) on a host `git` names: `git::<git cache><path>`, the rest kept, so
  the clone goes through cachedaddy's git cache (see *git*). Both public registries name their
  modules as `git::https://github.com/...?ref=<commit or tag>`.

Anything else is left as the registry named it, and the client fetches it there: a git host with
no cache in `git`, `git::ssh://` and `git@` sources, `s3::`, `gcs::`, `hg::`, an archive on another
host. Without `git`, a public registry's module is cloned from GitHub directly; the module's
version listing and location still come through the cache.

**Credentials.** Client credentials never go upstream (R22). The cache's `fetch.headers` go to
the APIs of registries with `credentials = true` only (`Protocol::upstream_credentials`), never
to another registry or a download host; a module archive below a credited registry's own API is
that registry's and gets them.

**Clients.** HTTPS is mandatory for a network mirror: both CLIs refuse a mirror URL of any other
scheme. In `~/.terraformrc` (terraform) or `~/.tofurc` (tofu):

```hcl
provider_installation {
  network_mirror {
    url = "https://cache.example.org/terraform/providers/"
  }
}
```

For modules, a `host` block replaces the registry's service discovery with the cache's modules
base for that host. Both CLIs read `host` blocks from their configuration (it is in their CLI
configuration loaders, not in their published documentation). The block replaces the whole
discovery document, so it names the registry's own `providers.v1` too, for a provider the mirror
does not cover:

```hcl
host "registry.terraform.io" {
  services = {
    "modules.v1"   = "https://cache.example.org/terraform/modules/registry.terraform.io/"
    "providers.v1" = "https://registry.terraform.io/v1/providers/"
  }
}
```

```hcl
host "registry.opentofu.org" {
  services = {
    "modules.v1"   = "https://cache.example.org/terraform/modules/registry.opentofu.org/"
    "providers.v1" = "https://registry.opentofu.org/v1/providers/"
  }
}
```

Checked with terraform 1.17.3 and OpenTofu 1.13.11 (`tests/e2e/terraform.sh`): `init` of
hashicorp/aws 6.75.0, random 3.9.1 and null 3.3.2 and the registry module cloudposse/label/null
0.25.0 (a `git::` source on GitHub, cloned through the git cache), cold and warm, its lock file
agreeing with a direct `init`'s and a direct lock file left unchanged; 16 parallel cold inits
fetching each object upstream once.

**Checked against:** HashiCorp's and OpenTofu's provider network mirror protocol (the two paths,
`application/json`, `versions`, `archives` keyed `<os>_<arch>`, `url` relative to the document,
`hashes` optional, HTTPS only), provider registry protocol (`providers.v1`, `versions` with
`platforms`, the download document's `download_url` (relative to the document), `shasums_url`,
`shasums_signature_url`, `shasum` and `signing_keys`, the `sha256sum` format) and module registry
protocol (`modules.v1`, the version listing, the download step's 204 and `X-Terraform-Get`, and in
OpenTofu's the 200 with a JSON `location`, read first; a location starting with `/`, `./` or `../`
resolved against the download URL); Terraform's dependency lock file documentation (`zh:` is the
`.zip`'s SHA-256, `h1:` is over the package's contents, a mirror install records the installed
platform's checksum only); both CLIs' sources for the mirror's `application/json` check, the
HTTPS-only mirror, the `host` block and the lock file's hashes (`zh:` recorded only from a signed
source); registry.terraform.io's and registry.opentofu.org's discovery documents, version
listings, download documents (releases.hashicorp.com, GitHub releases) and module download steps
on 2026-12-04.

## Swift package registry

`cachedaddy-proto-swift`, `type = "swift"`: a read-only pull-through cache of a Swift package
registry as SwiftPM reads it (SE-0292; the Swift Package Registry Service specification, API
version 1). It caches a registry, never a git host: packages are fetched as the source archives
the registry publishes. Swift has no registry every client uses by default, so `upstream` is
required; [examples/swift.toml](examples/swift.toml) is a complete configuration, checked by
`check-config` in the tests, with a public registry that needs no account (Tuist's, which serves
the packages the Swift Package Index lists, its archives redirected to its object storage) and a
private one.

| Key | Default | Meaning |
|---|---|---|
| `upstream` | required | the registry, as `swift package-registry set` names it (`http` or `https`, a host, an optional path; no query, fragment or credentials) |
| `list_ttl` | `10m` | how long a package's release list and an `/identifiers` lookup are fresh: a release is seen at most this late |
| `release_ttl` | `1h` | how long a release's metadata is fresh: its body does not change once published, but a registry may withdraw a release, and its `Link` field names the latest one |
| `negative_ttl` | `1m` | how long an upstream 404 or 410 is remembered; the core's `fetch.negative_ttl` overrides it |

A private registry's token goes in the core's `fetch.headers` (`authorization = "Bearer
<token>"`), sent to the upstream's origin only; a registry that redirects archives to its
storage needs that host in `fetch.redirect_hosts`.

**Clients.** SwiftPM's own setting, unchanged:
- `swift package-registry set --global https://<cache>/swift` (without `--global`, for one
  package), which writes `~/.swiftpm/configuration/registries.json` (`.swiftpm/configuration/`
  in the package): `{"version": 1, "registries": {"[default]": {"url": "https://<cache>/swift"}}}`.
  `--scope <scope>` sets it for one scope; a plain `http` URL needs `--allow-insecure-http`.
- Packages named by identifier, `.package(id: "mona.LinkedList", from: "1.0.0")`, resolve through
  it. Packages named by their source URL do with
  `swift package resolve --replace-scm-with-registry` (or `swift build
  --replace-scm-with-registry`), which asks `/identifiers?url=` for each.
- With client auth: `machine cache.example.org login ci password $TOKEN` in `~/.netrc`, which
  SwiftPM reads for registries and sends as `Basic` (a `login` of `token` is sent as `Bearer`).
  `swift package-registry login` posts to the registry's `/login`, which a read-only cache
  refuses; write `~/.netrc` instead.

**Requests.** A scope is letters, digits and single inner hyphens (39 at most), a name letters,
digits and single inner hyphens or underscores (100 at most), a version a semantic version's
characters (`+` also as `%2B`); anything else is 404, and anything but `GET` and `HEAD` 405
(publishing, login), never asked upstream. Scopes and names are case-insensitive (3.6): the key
holds them in lowercase, the upstream request as the client spelled them. Each upstream request
carries the `Accept` SwiftPM sends for it. A request naming an API version other than 1 in its
`Accept` is 400.

| Request | Class | Key | Upstream |
|---|---|---|---|
| `/<scope>/<name>[.json][?<query>]` | mutable (`list_ttl`), rewritten, compressible; stats group `scope.name` | `/<scope>/<name>`, the query kept (a registry's pages) | `<upstream>/<scope>/<name>[?<query>]` |
| `/<scope>/<name>/<version>[.json]` | mutable (`release_ttl`), rewritten, compressible | `/<scope>/<name>/<version>` | the same path |
| `/<scope>/<name>/<version>/Package.swift[?swift-version=<v>]` | immutable, rewritten, compressible | the path, with `swift-version` alone of the query | the same |
| `/<scope>/<name>/<version>.zip` | immutable, verified | the path | the same, its redirects followed |
| `/identifiers?url=<url>` | mutable (`list_ttl`), compressible; `url` required (400 without) | the path and `url` as written | the same |
| `/availability` | synthesised: `200`, `Content-Version: 1` | | none |

**Rewrites.** A registry names its own URLs in a release list's `releases.<version>.url` and in
the `Link` field of a list (`latest-version`, the pages `next`, `prev`, `first`, `last`), of a
release (`latest-version`, `successor-version`, `predecessor-version`) and of a manifest (an
`alternate` for each version-specific manifest), absolute or relative to the document (one
registry writes them relative to its origin). Each one below the upstream is pointed at the cache
by the alias the client used; links elsewhere (the source repository, a sponsor page, a mirror)
stay. A release list keeps every member, release and `problem` in order with its text as
written, only its white space going; metadata and manifests keep their bodies byte for byte, so
a release's `signing` (its signature, base64, and format) is served as the registry wrote it.
SwiftPM follows `next` to the cache, and reads an alternate manifest's `filename` and
`swift-tools-version`, which stay.

**Integrity.** A source archive is verified against the `checksum` (SHA-256, hex) of the
`source-archive` resource of its release's metadata (4.4.1), which the core reads beside the
fetch (`Protocol::checksum_documents`), fetched through the cache when it is not cached
(SwiftPM reads it before every archive, so it usually is); and against the answer's `Digest`
field when it has one (`sha-256=`, base64, or hex as the specification's own example writes it).
An archive that matches neither is never stored, and its client's body is cut short. SwiftPM
checks the same checksum, and the archive's signature when it is signed, itself.

**Fields.** Each answer keeps the registry's `Content-Version` (SwiftPM refuses a JSON answer or
an unqualified manifest without `Content-Version: 1`), `Content-Disposition`, `Link`, an
archive's `Digest` and a signed archive's `X-Swift-Package-Signature-Format` and
`X-Swift-Package-Signature` (`Protocol::stored_fields`). An archive's `Link` (its `duplicate`
mirrors) is served as the registry wrote it; SwiftPM does not read it. Errors the cache answers
itself are problem details (RFC 7807, `application/problem+json`) with `Content-Version: 1`, as
the specification has a registry answer them; a 404 the registry answered is served as it came,
and SwiftPM reads it by its status.

**Not done.** Publishing and login: the cache is read-only. A minimum release age: a release's
`publishedAt` is optional and in its metadata only, one document per version, and the public
registry above omits it. A denylist matches `scope.name` in lowercase and the version of an
archive or manifest.

**Checked against:** the Swift Package Registry Service specification
(`Documentation/PackageRegistry/Registry.md` in swift-package-manager: the endpoints, `Accept`
and `Content-Version`, scope and name rules, `releases`, `problem`, the `Link` relations,
`resources[].checksum` and `signing`, the manifest's alternate links and `303`, the archive's
`Digest`, signature fields and redirects, `/identifiers`); SwiftPM 6.4.3's sources
(`RegistryClient`: the requests it sends and the `Content-Version` and `Content-Type` it checks,
the `next` link it follows, the release `url` it does not read, `/availability`; the registry
command's `set`, `--global`, `--scope`, `--allow-insecure-http`; `registries.json`; `~/.netrc`
for registries); and a public registry's answers on 2026-12-04 (`tuist.dev/api/registry/swift`:
links relative to its origin, archives by `303` to its object storage, no `publishedAt`).

**On the test VMs** (`tests/e2e/swift.sh`, 2026-12-04, SwiftPM 6.4.3, Tuist's public registry; a
project naming swift-argument-parser, swift-log, swift-collections and swift-algorithms by
identifier, which brings swift-numerics by its source URL): a resolve straight from the registry
took 14.1 s; through an empty cache 11.6 s (21 requests, 26 upstream: each object once and each
archive's redirect, 7 MB), warm 2.8 s with nothing fetched upstream. Both wrote the direct run's
`Package.resolved` (every pin a registry release, no repository cloned) and recorded the same
checksum for every archive and manifest; the project built and ran. A package named only by its
source URL resolved through the cache's `/identifiers` as a registry release. 16 resolves at once
on an empty store took 12.0 s: 336 requests, 21 objects fetched once each (26 upstream requests),
269 joined a fetch under way, and each run's pins and checksums equal the direct run's. A
release's checksum through the cache equalled the registry's and its archive's SHA-256 both ways;
an alternate manifest's `Link` named the cache and the manifest it names equalled the registry's.

## GitHub Actions cache

`cachedaddy-proto-actions`, `type = "actions"` (R11): the cache service v2 that `actions/cache`,
the `setup-*` actions' caches, every tool built on `@actions/cache` and BuildKit's `type=gha`
cache talk to at `ACTIONS_RESULTS_URL`. Its clients write, and its data cannot be refetched
(R46). The core does the writes (see *Client writes*); the plugin speaks the wire formats, signs
URLs and words answers. Its job tokens are verified by the cache's `[cache.job_token]`
validator, `cachedaddy-auth-github` (see below), never trusted unverified. Cache service v1
(`ACTIONS_CACHE_URL`, `_apis/artifactcache`), retired on github.com from 2025-02-01, and GHES
(whose toolkit still uses v1) are out of scope. [examples/actions.toml](examples/actions.toml)
is a complete configuration, checked by `check-config` in the tests.

**The cache answers at the root of its own host.** The toolkit builds its calls with
`new URL('/twirp/...', ACTIONS_RESULTS_URL)`, which drops any path, so the cache needs its own
hostname (`path_prefix = "/"`, the default).

| Request | What it is | Answer |
|---|---|---|
| `POST /twirp/github.actions.results.api.v1.CacheService/CreateCacheEntry` | reserve a key and version in the token's writable scope | `{"ok":true,"signed_upload_url":...}`; twirp `already_exists` (409) if reserved or committed, as GitHub answers (BuildKit tolerates only that); `permission_denied` (403) `cache write denied: ...` for a read-only token (a low-trust trigger's) |
| `POST .../FinalizeCacheEntryUpload` | commit the upload, `size_bytes` checked | `{"ok":true,"entry_id":"<n>"}`; `not_found` with the reason when the upload is gone (see *Client writes*), `invalid_argument` on a size mismatch, `already_exists` |
| `POST .../GetCacheEntryDownloadURL` | match the key and restore keys | `{"ok":true,"signed_download_url":...,"matched_key":...}`, or `{"ok":false,...}` for a miss; `permission_denied` `cache read denied: ...` for a write-only token |
| `POST /twirp/<any other service>/...` | the artifact service and anything else on the results URL | forwarded to `results_upstream` with the job's token (R22's one exception), streamed back; a twirp `unavailable` (502) when GitHub does not answer, and 503 at once for `connect_timeout` after that (see *The artifact calls* below) |
| `PUT /upload/<payload>?sig=...` | Azure `Put Blob` (no `comp`), `Put Block` (`comp=block&blockid=`), `Put Block List` (`comp=blocklist`, XML) | `201 Created` with `ETag`, `Last-Modified`, `x-ms-request-id`, `x-ms-version`; Azure's XML errors (`InvalidBlockList` for a block never uploaded, `BlobNotFound` with the reason for an upload that is gone: committed, replaced or expired, `RequestBodyTooLarge` past `max_entry_size`, `AuthenticationFailed` for a bad or expired URL) |
| `GET`/`HEAD /download/<payload>?sig=...` | the committed entry's bytes | `200`, or `206` for `x-ms-range` (preferred, as Azure does: BuildKit resumes with it alone) or `Range` |

Requests are read as both clients send them: protobuf JSON with proto field names (the
toolkit's protobuf-ts, which also reads lowerCamelCase) and go-actions-cache's snake_case, with
`size_bytes` as a string or a number, a `null` restore list as empty, and the primary key
repeated among the restore keys; answers use snake_case and `int64` as strings. Keys and
versions are 1 to 512 characters, at most 10 keys a lookup (the toolkit's limits). Only JSON is
taken (both clients send it).

**Uploads.** The toolkit's v2 save always uploads with Azure's SDK, whatever the URL's host:
`Put Blob` up to 128 MiB, else 64 MiB `Put Block`s eight at once and a `Put Block List`;
go-actions-cache uses blocks too. Blocks are stored by their id, any order, any replica, and
joined in the list's order (an id may repeat). Bodies stream; a `Put Block List` is read whole,
within `max_request_body` (50,000 blocks at most, so `16MiB` is set in the example).
**Downloads** are plain `GET`s for the toolkit (it uses the Azure SDK only for hosts ending in
`.blob.core.windows.net`) and the Azure SDK's ranged `GET`s for BuildKit.

**Signed URLs.** `/<upload|download>/<payload>?sig=<signature>`: the payload is the base64url
JSON of the record (repository, scope, version, key), the upload's id and an expiry; the
signature the base64url HMAC-SHA256 of the kind and the payload under `signing_key`. The toolkit
masks `sig` in job logs, as it does an Azure SAS. An upload URL works for `upload_url_ttl`, a
download URL for `download_url_ttl` (go-actions-cache asks for a new one when one stops
working). The URLs name the cache by the alias the client used.

| Key | Default | Meaning |
|---|---|---|
| `signing_key` | required | at least 32 bytes, the same on every replica; a secret (`signing_key_file`) |
| `upload_url_ttl` | `6h` | how long an upload URL works |
| `download_url_ttl` | `1h` | how long a download URL works |
| `max_entry_size` | `10GiB` | the largest entry |
| `idle` | `7d` | entries unused for longer go (GitHub's), unless the cache's `max_idle` is set |
| `max_size_per_repository` | `10GiB` | past it, a repository's least recently used entries go (GitHub's) |
| `uploads_share` | `50` | the per cent of the cache's size (its `max_size`, or `[limits] max_size` with `in_global_budget`) and of `max_size_per_repository` that uploads in progress may hold; past it a save is refused (*Client writes*) |
| `in_global_budget` | `false` | whether `[limits] max_size` may evict the cache too; by default only its own limits do, since the data cannot be refetched |
| `results_upstream` | `https://results-receiver.actions.githubusercontent.com` | where the other twirp calls go: `https` on `*.actions.githubusercontent.com` only, the one host the token may reach |

**Job tokens** (`[cache.job_token] type = "github"`). GitHub documents the OIDC ID token a job
may request (`id-token: write`, [OpenID Connect reference](https://docs.github.com/en/actions/reference/security/oidc):
issuer `https://token.actions.githubusercontent.com`, discovery at
`<issuer>/.well-known/openid-configuration`, audience by default the repository owner's URL or
whatever the job asks for) but not the runtime token (`ACTIONS_RUNTIME_TOKEN`) that the
toolkit sends to the results service. What a runtime token is, decoded from real runs on
2026-11-29 (a hosted runner) and 2026-12-04 (a self-hosted one): `RS256` with a `kid`; `iss`
exactly `https://token.actions.githubusercontent.com` (also for enterprises with a custom OIDC
issuer), the ID token's issuer, and signed by the same key set (`<issuer>/.well-known/jwks`,
four keys on 2026-12-04; both tokens of one job verified against it); one token for the whole
job, never refreshed per step, valid from 5 minutes before it is issued until the job's
`timeout-minutes` plus 10 minutes after; `aud` `vso:6ffd4cd6-bd3a-44a6-86cc-bded83adaed8` in
every run seen (jobs, runs and runner kinds apart; GitHub does not say it is fixed); `scp`, a
space-separated list holding `Actions.Results:<plan>:<job>` (and `Actions.Runner`,
`Actions.UploadArtifacts`, `generate_id_token`, `Actions.GenericRead`); `repository_id` and
`repository_owner_id`; and `ac`, a JSON string of
`[{"Scope":"refs/heads/main","Permission":3}]`, bit 1 read, bit 2 write, in the issuer's order
(the job's own ref, then its base and default branches; a pull request's own ref is
`refs/pull/<n>/merge`; a low-trust trigger, `pull_request_target`, `issue_comment` or a fork's
`workflow_run`, gets the default branch read-only unless the job declares `cache-mode: write`).
An ID token carries `repository_id`, `repository_owner_id` and any audience its job names
(`vso:...` included), but never `scp` or `ac`, so the signature and issuer alone do not tell
the two apart. The validator checks the signature against the key the `kid` names (a token
without one is refused when the set has several keys; a key published for another `alg` or
`use` is not used; only `RS256`, `RS384` and `RS512`, never `none`, HMAC or EC), `iss` exactly,
`exp` and `nbf` with `leeway`, `aud` (a `vso:` audience, or exactly `audience` when set), a
`scp` holding `Actions.Results:`, then requires `ac` scopes and `repository_id`. GitHub's issuer
signs runtime tokens for every repository on github.com, so a valid token proves a job of *some*
repository: a cache names the owners whose jobs may use it, `repository_owner_ids` (numeric:
`gh api users/<owner> --jq .id`), or the repositories, `repository_ids`; without them any
repository's job could store up to `max_size_per_repository`. **One of them is required** (a
configuration error on `cache.<name>.job_token.repository_owner_ids` otherwise) unless the cache
is reachable only from private addresses: its own `allow`, or the `allow` of every listener it
answers on, lists only prefixes inside `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` (RFC
1918), `100.64.0.0/10` (RFC 6598, carrier NAT), `127.0.0.0/8`, `169.254.0.0/16`, `fc00::/7`
(RFC 4193), `::1` or `fe80::/10` (an IPv4-mapped `::ffff:` prefix as its IPv4 one). Nothing else
counts, an empty `allow` (everyone) included. `anonymous_from` does not enter into it: a cache
with job tokens has no `auth`, and `anonymous_from` needs `auth`. Behind a proxy, `allow` judges
the client address the trusted proxy forwards. Refusals are `401 unauthenticated` with the reason (`the token is for
another audience: not an Actions runtime token`, `the token's repository owner is not one this
cache serves`), never a claim's value.
Keys come from OIDC discovery (whose `jwks_uri` must be on the issuer's origin), `jwks_url`, or
a pinned `jwks_file` for a site without internet access, valid until GitHub rotates its keys.
Fetched keys are refreshed every `refresh`, and fetched again for a token naming a key not seen
yet, once for any number of such requests and at most once a `cooldown`; meanwhile, and while
the issuer is unreachable with no keys yet, the answer is `unavailable` (503, which the toolkit
retries), never acceptance.

**The artifact calls make the cache a hard dependency of `upload-artifact`.** The patched runner
has one results URL for everything at `ACTIONS_RESULTS_URL`: `@actions/cache` (v2) and
`@actions/artifact` both read it, and no other variable splits them. So the artifact actions'
twirp calls (`CreateArtifact`, `FinalizeArtifact`, `ListArtifacts`, `GetSignedArtifactURL`,
`DeleteArtifact`) reach GitHub only through the cache: **while the cache is down, every
`upload-artifact` and `download-artifact` of the patched runners fails**, where a cache miss
alone would only slow a job. `@actions/artifact` gives up at once on a refused or reset
connection (`ECONNREFUSED`, `ECONNRESET`, `ETIMEDOUT`, `ENOTFOUND`, `EHOSTUNREACH`; no retry),
and retries 500, 502, 503, 504 and 429 five times, 8 s apart and growing by half each time
(a 429's `Retry-After` in whole seconds instead). The artifact bytes themselves never pass
through the cache: `CreateArtifact` and `GetSignedArtifactURL` answer signed Azure Blob URLs
that the toolkit uploads to and downloads from directly. What the cache does to keep its share
small:
- **Forwarded as they come.** Each call is a small JSON request, read whole within
  `max_request_body`, sent to `results_upstream` with the job's token on GitHub's own origin
  only, and the answer streamed back without being stored. GitHub's answer, error or not, is
  the client's as it is, `Retry-After` included; it starts no hold for other jobs (above,
  *Holds*).
- **Timeouts** are the cache's `fetch` table's: `connect_timeout`, `response_timeout` and
  `read_timeout` (10 s, 30 s, 60 s by default; the example sets 5 s to connect, since GitHub
  either answers quickly or not at all).
- **Fail fast.** Once GitHub cannot be reached, the forwarded calls after it are answered 503 at
  once, with a `Retry-After`, for `connect_timeout`, instead of each waiting it out again.
- **Clear errors.** A call GitHub did not answer gets a twirp error the toolkit reads and shows:
  `{"code":"unavailable","msg":"bad gateway: ... cannot be reached ..."}` (502), or the fail-fast
  503 naming the origin and why; both are retried by the toolkit. Checked on 2026-12-04 with a
  real runner and GitHub's address dropped for the cache's user: `upload-artifact` logged
  "Attempt 1 of 5 failed with error: Failed request: (502) Bad Gateway: bad gateway: POST
  https://results-receiver.actions.githubusercontent.com/...CreateArtifact: connect failed: ...
  no connection within 10000ms", then attempt 2 was answered 503 "could not be reached a moment
  ago" in 0.1 ms, while `actions/cache/save` in the same job saved as usual.
- **Metrics.** `cachedaddy.forwarded` counts the calls by `cache` and `result`: `answered` (with
  GitHub's `status`), `unreachable` and `failed_fast`; the forwarded requests are also in
  `http.server.request.duration` and `http.client.request.duration` with `result` `pass`.
  Alert on `unreachable` and `failed_fast`, and on the cache's own availability.

**The forwarder cannot be turned off for some calls and not others.** Answering artifact calls
with a redirect to GitHub does not work: the toolkit's HTTP client drops `Authorization` on a
redirect to another host. A cache that refused them would only fail them faster. The choice is
per runner: patched, its caches and artifacts both go through the cache (availability of the
cache is availability of artifacts); unpatched, both go to GitHub (no self-hosted cache). Run the
cache as replicas behind a load balancer where artifacts matter, and keep a runner group
unpatched as the fallback for jobs that must not depend on it.

**Matching** follows GitHub's: for each readable scope in the token's order, each key in order
(the primary key, then the restore keys), the exact key, then the newest entry the key prefixes,
the version always exact and the repository the token's. A pull request finds its own caches,
then its base branch's and the default branch's; a branch never finds a child's or a sibling's,
nor another repository's. Entries are immutable: a second save of a key, version and scope is
`already_exists`.

**Retention.** GitHub's defaults (7 days unused; 10 GB a repository, least recently used first),
outside the global budget unless `in_global_budget` (see *Eviction*). On a single node the data
lives on its disk: losing it is an accepted loss (R46), only cache misses for the next jobs, with
no repair. Replicated, it lives in the shared blob store and PostgreSQL.

**Uploads across replicas need no affinity.** The toolkit's save is several requests (reserve,
up to eight `Put Block`s at once, `Put Block List`, finalize), and a load balancer may send each
to a different replica. Nothing of an upload stays on the replica that took a request: a block's
body is spooled to that replica's local spool only while it arrives and is hashed, then stored as
a blob in the shared store and recorded in PostgreSQL (`p/<repository>/<upload>/block/<id>`)
before the `201` goes out; the reservation, the joined upload (`.../whole`) and the committed
entry are entries in PostgreSQL too, and every step reads them from there, not from a replica's
hot index. So a `Put Block List` on one replica joins blocks stored by others, and a finalize on
a third commits it. What replicas must share: the blob store (S3; a filesystem store per replica
would lose each other's blocks), the PostgreSQL metadata store, and the same `signing_key`, which
every replica checks the upload and download URLs with. Each replica needs spool room for the
uploads in flight through it (64 MiB a block, 128 MiB a whole `Put Blob`, at most
`max_entry_size`). The load balancer must pass the `Host` the runner sent, port included
(nginx: `proxy_set_header Host $http_host`, not `$host`), or `X-Forwarded-*` from an address in
`trusted_proxies`: the upload and download URLs are built from it, and the first real-runner run
behind nginx with `$host` had every upload sent to port 80 (`connect ECONNREFUSED ...:80`).
Checked in process (`an_upload_spread_over_replicas_is_joined_and_committed_on_any_of_them`)
and with a real runner behind a round-robin load balancer (`tests/e2e/actions.sh replicas`).

**Sizing.** GitHub's 10 GB a repository is a hosted service's ration, not a recommendation: a
repository whose working set is larger evicts entries before the jobs that would restore them
run, and every job then saves again (writes go up as hits go down). On a self-hosted cache the
limits are the operator's, and four of them act on the Actions cache, in this order each
eviction pass (*Eviction*):

| Limit | Key | What it bounds | Past it |
|---|---|---|---|
| idle | `idle` (or the cache's `max_idle`), default `7d` | how long an unused entry stays | it goes, whatever the sizes |
| one cache | the cache's own `max_size`, default none | all repositories together: the Actions cache's budget | the least recently used entries of the whole cache go, down to `low_water` |
| per repository | `max_size_per_repository`, default `10GiB` | one repository, so a busy one cannot push the others out | that repository's least recently used entries go, down to `low_water` |
| global | `[limits] max_size` | every other cache; the Actions cache only with `in_global_budget = true` | the least recently used blobs go |

With the default `in_global_budget = false` nothing but these limits (and a full disk's
emergency round) removes Actions entries, so set the cache's own `max_size`: without it the
Actions cache is bounded only by `max_size_per_repository` times the number of repositories that
write to it. With `in_global_budget = true` it competes with the refetchable caches for the
global budget instead, which is rarely what is wanted for data that cannot be fetched again.

How much each repository holds, with `W` the bytes it saves a day, `D` the idle time in days and
`L` the limit per repository: `min(L, W × D)`, since what is not restored within `D` goes and the
rest stays up to `L`. Choose `L` from the working set, not the write rate: the entries the
repository's jobs restore in a week (each pipeline's keys times their size, for the default
branch and each branch or pull request active at once), plus half again for keys whose version
changes (lockfile updates, toolchain bumps). BuildKit's `type=gha` with `mode=max` is usually
the largest part, 5 to 30 GB for one image's layers. The cache's `max_size` is then the sum of
those shares, with headroom; the disk (or the bucket's quota) needs, beyond `max_size`:

- the uploads in flight, spooled locally before they are stored: concurrent saves times their
  size, up to `max_entry_size` each;
- the blocks of uploads joined within the last `[eviction] orphan_grace` (`10m` by default: an
  upload in blocks takes twice its size until the sweep frees its blocks);
- the other caches' `[limits] max_size`.

| | Formula | Example: a CI saving 20 to 250 GB a day across 40 repositories |
|---|---|---|
| per-repository limit `L` | working set × 1.5 | the busiest repositories restore about 25 GB a week (BuildKit layers, toolchains): `L = 40GiB` |
| busy repository's share | `min(L, W × D)` | 60 GB a day × 7 days, capped: 40 GiB, for each of the 6 busiest: 240 GiB |
| quiet repository's share | `min(L, W × D)` | 0.5 to 5 GB a day × 7: 3.5 to 35 GiB; 34 of them, about 250 GiB together |
| the cache's `max_size` | sum of shares + 10% | `max_size = "550GiB"`; it drains to 95%, about 520 GiB, when passed |
| disk for it | `max_size` + spool + orphaned blocks | 550 GiB + 16 saves at once × 2 GiB + ten minutes of joined blocks (a few GiB) ≈ 600 GiB |

A cache that keeps hitting its `max_size` (`cachedaddy.evictions` with `reason="max-size"` on
it every pass) evicts entries younger than `idle`: raise it, or lower `idle` so dead entries go
sooner; one repository's `reason="repository-size"` evictions mean its `L` is below its working
set. [examples/actions.toml](examples/actions.toml) carries this example's settings.

**Pointing runners at the cache.** The stock runner writes `ACTIONS_RESULTS_URL` from the job's
system connection into each action's environment after the step's own (`NodeScriptActionHandler`
and `ContainerActionHandler` in actions/runner), so neither a workflow's `env:`, `$GITHUB_ENV`,
the runner's `.env` nor a hook can change it. A self-hosted runner is patched instead:
[scripts/patch-actions-runner.sh](../scripts/patch-actions-runner.sh) renames that one string in
`bin/Runner.Worker.dll` (UTF-16, `ACTIONS_RESULTS_URL` to `ACTIONS_RESULTS_ORL`, the change
falcondev's github-actions-cache-server documents), so the runner writes GitHub's URL to an
unused name and the variable comes from the runner's own environment, set in its `.env`:
`ACTIONS_RESULTS_URL=https://actions-cache.example.org/`. Checked against actions/runner
v2.338.2 (2026-10-26). Register the runner with `./config.sh --disableupdate`, since a
self-update would bring back the stock binary (and send caches to GitHub again); patch each new
release.

**How long a runner may go without updating.** GitHub states two windows, and the shorter is the
one to plan for:
- The changelog of 2026-06-12, *[Minimum version enforcement timeline for self-hosted
  runners](https://github.blog/changelog/2026-06-12-github-actions-minimum-version-enforcement-timeline-for-self-hosted-runners/)*,
  for github.com (Enterprise Cloud, and Enterprise Cloud with data residency; not Enterprise
  Server): runners must keep "installing each new runner release within 30 days of its
  publication"; one that is not updated within 30 days of an update becoming available, "the
  GitHub Actions service will stop queuing jobs to it". Full enforcement began on
  2026-07-31 (data residency) and 2026-09-25 (Enterprise Cloud), after brownouts that first
  blocked registration, then jobs. Registering at all needs v2.329.0 or later. Runners that
  update themselves meet it "as long as they can reach the update service"; with
  `--disableupdate`, upgrading is the operator's job.
- The reference, *[Self-hosted runners: runner software updates on self-hosted
  runners](https://docs.github.com/en/actions/reference/runners/self-hosted-runners)*, still says
  "you must update your runner version within 63 days of a newer version being made
  available", after which "the GitHub Actions service will not assign jobs to it".
- Both say a critical security update stops jobs at once: "the service will not assign jobs
  until the runner is updated".

At the deadline nothing fails loudly on the runner: it stays registered and online, and GitHub
stops giving it jobs, which wait in the queue for another runner with the labels, or until they
time out. So a patched fleet needs a routine within the 30 days: when actions/runner publishes a
release, install it, run `scripts/patch-actions-runner.sh` (it refuses a release whose
`Runner.Worker.dll` no longer holds the one string, and then the patch must be checked again),
and restart the runner. Releases have come every two to six weeks (v2.336.0 2026-07-20, v2.337.0
2026-08-26, v2.338.0 2026-10-06, v2.338.1 2026-10-22, v2.338.2 2026-10-26).

**Container jobs and container actions.** The patch moves `ACTIONS_RESULTS_URL` from the job's
variables to the runner's own environment, and a container gets only the job's: in a job with
`container:` the runner runs every step, JavaScript actions included, with `docker exec -e` of
the job's variables, and a container action (`runs: using: docker`, `uses: docker://...`) with
`docker run -e` of them. Checked on 2026-12-04 with runner v2.338.2 and Docker 29.1.3: with the
patch alone, both see `ACTIONS_RESULTS_URL` unset (and GitHub's URL as `ACTIONS_RESULTS_ORL`), and
`actions/cache` in a container job fails to save and to restore ("An internal error has occurred
in cache backend"; the job goes on, uncached). The patch script therefore also installs a job
started hook (`ACTIONS_RUNNER_HOOK_JOB_STARTED=<runner>/cachedaddy-job-started.sh` in the
`.env`), which writes `ACTIONS_RESULTS_URL` to `$GITHUB_ENV`: the hook runs on the host before the
first step, and from then on the variable is one of the job's, which the runner passes into
containers. With it, the same container job saved and restored through the cache
(`cache-hit=true`) and the container action saw the cache's URL. Its marks: each job's log says
"A job started hook has been configured by the self-hosted runner administrator", and each step's
`env:` listing shows `ACTIONS_RESULTS_URL` (not a secret). A runner that already has a job started
hook keeps it, and the script says which line to add to it. A container reaches the cache through
Docker's network: by an address or a name in DNS, not a name only in the runner host's
`/etc/hosts`. JavaScript and composite actions on the host, and BuildKit through
`docker/setup-buildx-action` (which passes the runner's variables to BuildKit), need no hook. The runner sets `ACTIONS_CACHE_SERVICE_V2` from the job
(github.com set it in the runs checked on 2026-11-29); without it the toolkit falls back to v1,
which the cache does not serve.

| Client | Setting |
|---|---|
| `actions/cache`, `actions/cache/restore`, `actions/cache/save`, `setup-node`, `setup-python`, `setup-go`, `setup-java` and every `@actions/cache` user | the patched runner with `ACTIONS_RESULTS_URL` in its `.env`; nothing in workflows |
| BuildKit `type=gha` (`docker/build-push-action` with `cache-from`/`cache-to: type=gha`) | the same; `docker/setup-buildx-action` passes the runner's variables to BuildKit |
| a job with `container:`, and container actions (`runs: using: docker`, `uses: docker://...`) | the same, with the job started hook the patch script installs: without it they lose the cache (checked 2026-12-04, above) |
| `upload-artifact`, `download-artifact` | the same; their calls are forwarded to GitHub (`results_upstream`), so they fail while the cache is down (*The artifact calls* above) |

## TLS and access

- **TLS** with rustls via tokio-rustls, from certificate files or ACME (`cachedaddy-acme`, see
  *ACME* below). ACME uses instant-acme, whose challenge types include HTTP-01, DNS-01 and
  TLS-ALPN-01; cachedaddy orders by DNS-01 only, so wildcards work and no port 80 is needed. DNS-01
  providers are plugins: RFC 2136 dynamic update first (`cachedaddy-dns-rfc2136`), built with
  hickory-proto's update messages and signed with its TSIG signer (RFC 8945, HMAC-SHA256 by
  default); unsigned updates only when configured explicitly. Cloudflare's API
  (`cachedaddy-dns-cloudflare`) with an API token. Amazon Route 53
  (`cachedaddy-dns-route53`), signed with Signature Version 4.
  A renewed certificate is swapped in without a restart.
  TLS uses rustls's `aws-lc-rs` provider, with ALPN offering `h2` and `http/1.1`, and
  post-quantum key exchange everywhere (X25519MLKEM768; see *Post-quantum key exchange*).
- **Listeners** serve HTTP/1.1 and HTTP/2 on every listener: by ALPN over TLS, by HTTP/2's
  connection preface on plain TCP (prior knowledge). A plain HTTP/1 connection is served by the
  core's own HTTP/1 path (`listener/h1.rs`) for as long as its requests are `GET` or `HEAD`
  without a body: each head is parsed with httparse (hyper's own parser, and a fuzz target), the
  request handed to the router as hyper would hand it over, and the response written there, a
  file's span with `sendfile` (*Serving a hit*). The first request that is anything else (another
  method, a body or a `Content-Length` other than 0, `Transfer-Encoding`, `Expect`, `Upgrade`, a
  head the parser refuses or larger than `max_header_size`) hands the connection to hyper for the
  rest of its life, with every byte read so far replayed first, so hyper answers it, its errors
  (400, 431) included, exactly as it would have from the start. The responses follow hyper's
  rules: `HTTP/1.0` to an HTTP/1.0 client, `Content-Length` when the length is known, else chunked
  (HTTP/1.1) or delimited by the close (HTTP/1.0); no body for `HEAD`, 204 and 304; a `date`
  field; keep-alive unless either side says `close` or the listener drains; a body that fails
  after its head closes the connection without its last chunk; a client that closes the
  connection while its answer is prepared drops it; `header_timeout` holds for every head and
  between requests. Everything else (TLS, HTTP/2, requests with a body) is served by hyper 1. The HTTP/1.1 upgrade to HTTP/2
  (`Upgrade: h2c`, which cargo and other libcurl clients asking for HTTP/2 send over plain HTTP)
  is ignored, and the request is answered over HTTP/1.1, as RFC 7540 allows. Taking it would mean
  answering the upgraded request on HTTP/2 stream 1, which neither hyper nor h2 can do: h2's
  server takes streams only from HEADERS frames it receives, and hyper-util's auto builder
  only sniffs the preface. RFC 9113 dropped the upgrade, and HTTPS gives every client HTTP/2 by
  ALPN, so HTTPS is the recommendation where it matters (see *crates*). Each connection is
  served by hyper's own HTTP/1 or HTTP/2 builder rather than hyper-util's auto builder, whose protocol sniffing has no
  timeout and which does not expose HTTP/1's header size limit. Per listener: `max_connections`
  (past it the listener stops accepting, so clients wait in the kernel's backlog rather than
  being refused); `max_header_size` (431 for HTTP/1, HTTP/2's header list limit);
  `header_timeout` for the TLS handshake, the preface and every HTTP/1 request head, which is
  also how long an idle HTTP/1 keep-alive connection lives (slow-loris protection);
  `idle_timeout` closing a connection on which no byte moves either way (an idle HTTP/2
  connection, a client that stopped reading); `body_timeout` for a request body.
- **Behind a proxy**, listeners run plain HTTP; forwarded headers are trusted only from
  configured proxy addresses, and only the family the listener's `forwarded_headers` names:
  `x-forwarded` (the default: `X-Forwarded-For`, `-Proto`, `-Host`) or `forwarded` (RFC 7239).
  The other family is ignored entirely: proxies pass on what a client sent in a field they do
  not set themselves, and Envoy, nginx, Caddy, Traefik and ingress-nginx set only
  `X-Forwarded-*`, so a `Forwarded` that won over them let any client choose the address the
  allowlists judge and the scheme and host of `base_url` (the Envoy run: a client's
  `Forwarded` set the logged client to 192.0.2.66). The address list is walked from the right
  past every trusted proxy; the first untrusted address is the client (an `unknown` or
  obfuscated one stops the walk at the last trusted hop), so what a client put to the left of
  what the proxy appended is never reached: a proxy may append to the address list or overwrite
  it. The scheme and host are taken only from what trusted proxies added: in `Forwarded`, the
  walked element nearest the client that has them; `X-Forwarded-Proto` and `X-Forwarded-Host`,
  the last value, so the proxy appends or overwrites those too, or removes a client's when it
  does not set them. They set the request's `base_url` and, for the host, its route. What the
  proxy must do (forwarded fields, timeouts, buffering) is in *Behind a reverse proxy*.
- **ACME**: `[acme]` names the CA and account, each `[[certificate]]` a set of names, and a
  listener takes one with `tls.certificate = "<name>"`. Every replica runs one task per
  certificate:
  - *Storage.* The account (its URL and key, keyed by the SHA-256 of the directory URL), each
    certificate (what was ordered: directory, names, profile; the chain and its PKCS#8 key, PEM)
    and each certificate's failed orders in a row are JSON documents in the metadata store's
    state (`state`/`put_state`: keys `acme/account/<sha256>`, `acme/certificate/<name>`,
    `acme/failures/<name>`; redb's `state` table, PostgreSQL's `state` table from migration
    0002). So a single node keeps them in its data directory, replicas on PostgreSQL share them,
    and a restart serves the stored certificate before anything touches the network. Keys are
    as safe as the metadata store's file or database.
  - *When to order.* At once when nothing is stored, or the stored certificate's names,
    directory or profile differ from the configuration, or it has expired. Otherwise at a time
    chosen uniformly in the CA's renewal window (ARI, RFC 9773), asked again as its
    `Retry-After` says (1 minute to 12 hours), but never later than a sixth of the lifetime before
    expiry (15 days of 90), so failed orders are retried in time; without ARI, when a third of the
    lifetime is left (half, under ten days). A renewal names the certificate it `replaces`, retried without it if
    the CA refuses. A task looks at its certificate at least every 12 hours.
  - *One replica orders.* A task whose certificate is due asks the coordinator for the lease
    `acme`/`certificate/<name>` (part `i64::MAX`, the largest PostgreSQL's lease table stores,
    which no fetch reaches), renews it halfway to each
    expiry while it orders, and abandons the order if the lease is lost. A replica finding the
    lease held looks again 15 s later and picks the new certificate up from the store. Every task
    also re-reads the store at least once a minute (`PICK_UP`) between its own looks, so a
    certificate another replica renewed is served everywhere within about a minute: behind a
    load balancer, replicas do not serve different certificates for hours.
  - *An order.* For each authorisation: the challenge name `_acme-challenge.<name>` is followed
    through its CNAMEs (`follow_cname`, on by default) through the `resolvers` (else
    `/etc/resolv.conf`), the zone found from the SOA, the record created by the certificate's
    provider beside any at that name (a name and its wildcard share one), and every
    authoritative nameserver of the zone (its NS records, or `nameservers`) asked without
    recursion until it serves the value, for `propagation_timeout`, unless the provider declares
    that it reports propagation itself (`Dns01Needs::reports_propagation`, as Route 53's `INSYNC`). Only then is the CA asked to
    validate. instant-acme makes the key and CSR with rcgen (ECDSA P-256), and every record
    created is deleted afterwards, whether the order passed, failed or was abandoned at shutdown (for up to
    10 s).
  - *Swapping.* Each certificate is a rustls resolver (`Certificates` in core) whose
    `CertifiedKey` is replaced atomically; listeners hold the resolver, so the next handshake
    gets the new certificate while open connections keep theirs, and a reload's new listeners
    take the same resolvers. A listener naming a certificate not issued yet refuses handshakes
    until it is.
  - *Failures.* A failed order keeps the certificate served and stored, records the error, and
    is retried after 1 minute, 10, 100, then every 6 hours (Let's Encrypt allows five failed
    authorisations per name per hour). Metrics: `cachedaddy.acme.orders` (by certificate and
    `result`), `cachedaddy.acme.failures` (in a row) and `cachedaddy.certificate.not_after`.
  - `[acme]`, `[[certificate]]` and `[[dns]]` are restart-only.
  - *Providers* are plugins on `Dns01Provider` (`cachedaddy-api`): only the API calls, typed
    errors, and what they declare (`needs`). One crate and one cargo feature each, registered by
    one line; each passes the `dns01` conformance suite against a fake of its service.
    docs/dns-providers.md is the guide to writing one.
  - *Cloudflare* (`type = "cloudflare"`): TXT records through its API v4 with an API token;
    the zone by `zone_id` or looked up by name (the zone the core found, then each other name
    the record is under, the first the token sees); an identical record counts as presented, a
    missing one as deleted; 401, 403 and its authentication codes are `Unauthenticated`. Its
    tokens cannot be narrower than a zone, so a token can change every record there:

    ```toml
    [[dns]]
    name = "cloudflare"
    type = "cloudflare"
    api_token_file = "/run/credentials/cachedaddy.service/cloudflare"
    ```
  - *acme-dns* (`type = "acme-dns"`, joohoi/acme-dns): a small authoritative server for
    challenge records with an HTTP API, the ready-made form of a delegated challenge zone.
    Once per name, by hand: `curl -X POST https://acme-dns.example.org/register` answers an
    account (`username`, `password`, `subdomain`, `fulldomain`), and the name's
    `_acme-challenge` gets a CNAME to that `fulldomain`:

    ```
    _acme-challenge.cache.example.org. CNAME d420c923-bbd7-4056-ab64-c3ca54c9b3cf.acme-dns.example.org.
    ```

    The core follows the CNAME; the provider picks the account whose `fulldomain` the record
    is at and posts the value (`POST /update`, `X-Api-User`, `X-Api-Key`). acme-dns keeps the
    last two values of an account and has no delete, so the provider declares
    `Dns01Needs::rolling(2)` and its `delete` does nothing: one account serves a name and its
    wildcard; each further name of a certificate needs its own account in `accounts`.

    ```toml
    [[dns]]
    name = "acme-dns"
    type = "acme-dns"
    server = "https://acme-dns.example.org"

    [[dns.accounts]]
    fulldomain = "d420c923-bbd7-4056-ab64-c3ca54c9b3cf.acme-dns.example.org"
    subdomain = "d420c923-bbd7-4056-ab64-c3ca54c9b3cf"
    username = "eabcdb41-d89f-4580-826f-3e62e9755ef2"
    password_file = "/run/credentials/cachedaddy.service/acme-dns-cache"
    ```

    Checked against acme-dns 1.0 on the test VMs: an account registered, a name's and its
    wildcard's values posted, both served by its DNS.
  - *Route 53* (`type = "route53"`): a value joins the TXT record set at its name by
    `ChangeResourceRecordSets` `UPSERT` (the set read first, so records beside it stay), and
    `GetChange` is polled every 2 s until `INSYNC`, which means every Route 53 nameserver has
    it: the provider declares `reports_propagation` and the core skips its own check. Removing
    it `UPSERT`s the rest, or `DELETE`s the set with its last value. Changes to a set are made
    one at a time. Requests are signed with Signature Version 4 by a small signer on aws-lc-rs,
    tested against AWS's published suite, rather than the AWS SDK: `aws-config` with
    `aws-sdk-route53` resolve to 200 crates, where the provider needs 53, all already in the
    build. Credentials: the settings, else
    the environment, else the shared credentials file. IAM: `route53:ChangeResourceRecordSets`
    and `route53:ListResourceRecordSets` on the hosted zone, `route53:GetChange`, and
    `route53:ListHostedZonesByName` without `hosted_zone_id`.

    ```toml
    [[dns]]
    name = "route53"
    type = "route53"
    hosted_zone_id = "Z0123456789ABCDEFGHIJ"
    profile = "acme"
    ```

    Todo: instance roles (IMDSv2: a `PUT` for a token, then the role's credentials as JSON)
    and IRSA (STS `AssumeRoleWithWebIdentity` with the projected token file). Each is about a
    hundred lines, but both hand out credentials that expire within hours, so the provider
    would have to hold refreshable credentials rather than a fixed key; left for when a
    deployment needs it.
  - *Delegating `_acme-challenge`.* A cache need not hold a credential for its whole zone. Delegate
    a small zone for challenges to an authoritative server the cache may update (BIND or Knot by
    RFC 2136 with a key scoped to that zone, or acme-dns), and point the challenge name at it with
    a CNAME. For `cache.example.org` and `*.cache.example.org`, in the parent zone:

    ```
    acme.cache.example.org.            NS     ns-acme.example.org.
    ns-acme.example.org.               A      203.0.113.53
    _acme-challenge.cache.example.org. CNAME  cache.acme.cache.example.org.
    ```

    and in the delegated zone `acme.cache.example.org` (on 203.0.113.53) the key may change TXT
    records only:

    ```
    zone "acme.cache.example.org" {
      type primary; file "acme.cache.example.org.zone";
      update-policy { grant cachedaddy-acme zonesub TXT; };
    };
    ```

    ```toml
    [[certificate]]
    name = "main"
    names = ["cache.example.org", "*.cache.example.org"]
    dns = "challenges"

    [[dns]]
    name = "challenges"
    type = "rfc2136"
    server = "203.0.113.53:53"
    tsig_key = "cachedaddy-acme"
    tsig_secret_file = "/run/credentials/cachedaddy.service/tsig"
    ```

    The name and its wildcard share the one challenge name, so one CNAME serves both. The core
    follows the CNAME (`follow_cname`, on by default), finds `acme.cache.example.org` from its
    SOA, has the provider write `cache.acme.cache.example.org`, and waits for that zone's own
    nameservers (its NS records), not the parent's. Notes:
    - The NS delegation wins over a `*.cache.example.org` wildcard in the parent: a wildcard never
      matches below a delegation point, and the explicit CNAME wins over it for the challenge name.
    - The delegated server must answer on port 53, UDP and TCP, from the internet: the CA
      validates from several public vantage points through recursive resolvers. The cache itself
      can stay internal; it needs to reach only the server it updates, its resolvers and the CA.
    - Cloudflare API tokens cannot be narrower than a zone, so a token there can change every
      record of `example.org`; delegating keeps such a credential off the cache.
    - Checked on the test VMs: BIND serving `example.test` with the CNAME and NS above and the
      delegated zone, unbound as the CA's recursive resolver, Pebble validating through it; the
      record went to the delegated zone and the wait asked its nameservers.

    **A challenge zone at a DNS provider.** The zone need not be a subzone or self-hosted: any
    zone the cache's provider serves will do, kept for challenge records alone, such as
    `challenges.example.net` at Cloudflare or Route 53. Point each challenge name at a name in it:

    ```
    _acme-challenge.cache.example.org.  CNAME  cache.challenges.example.net.
    ```

    ```toml
    [[certificate]]
    name = "main"
    names = ["cache.example.org", "*.cache.example.org"]
    dns = "challenges"

    [[dns]]
    name = "challenges"
    type = "cloudflare"
    api_token_file = "/run/credentials/cachedaddy.service/cloudflare"
    zone_id = "<the challenge zone's id>"   # else the token also needs Zone:Zone:Read
    ```

    The core follows the CNAME as above, finds `challenges.example.net` from its SOA, and the
    provider writes the TXT record at `cache.challenges.example.net` and deletes it after. The
    credential is scoped to that zone alone:
    - Cloudflare: `Zone:DNS:Edit` on `challenges.example.net`, plus `Zone:Zone:Read` without
      `zone_id`.
    - Route 53: `route53:ChangeResourceRecordSets` and `route53:ListResourceRecordSets` on the
      challenge zone's ARN, and `route53:GetChange`, with `hosted_zone_id` set. The provider
      reads the record set before each change and polls `GetChange` until `INSYNC`. Without
      `hosted_zone_id` it also needs `route53:ListHostedZonesByName`, which IAM cannot limit to
      one zone (it reveals every hosted zone's name and ID). Set `hosted_zone_id` too where a
      private and a public zone share a name, since the lookup takes the first.

    Of everything the zone serves, a leaked credential can change only challenge records, so at
    most it can have a certificate issued for the names delegated to it, never move their traffic
    or change any of `example.org`'s records. A name and its wildcard share one challenge name;
    any other name on a certificate has its own, which needs its own CNAME. The CNAME is followed
    again at every order, so moving the challenge zone needs only new CNAMEs. Tested (#124): in
    process, and with Pebble on the test VMs, for a wildcard and its apex two levels below the
    zone.
- **Access**: anonymous by default; allowlists of address prefixes per listener and per cache
  (an IPv4 client seen through a dual-stack socket matches its IPv4 prefix; see *IPv6*); optional per-cache
  client authentication, below, with prefixes that may skip it (`anonymous_from`). A request must pass the allowlists *and* the cache's auth.
  A cache may also be kept to some listeners (`listeners`; see *Configuration*, *Caches per
  listener*), so a plain-HTTP listener for apt does not expose the rest in plain text.
- **Actions cache**: every request's job token (a JWT) is verified against GitHub's published
  keys (fetched and cached), and its claims scope the request to repository and branch.

### Post-quantum key exchange

Every TLS connection cachedaddy accepts or makes agrees its keys with **X25519MLKEM768**, the
hybrid of X25519 and ML-KEM-768 (draft-ietf-tls-ecdhe-mlkem, group `0x11ec`; what OpenSSL 3.5,
Go, Chrome, Firefox and Cloudflare offer first). What is post-quantum is the **key exchange**: it
protects recorded traffic from being decrypted later by a quantum computer ("harvest now, decrypt
later"). **Certificates stay classical** (ECDSA or RSA; public CAs issue no post-quantum ones):
forging a signature would need a quantum computer during the handshake, not years after it, so
the signature can wait for post-quantum certificates without exposing today's traffic. Being a
hybrid, the group is at least as strong as X25519 alone.

The TLS provider is rustls's `aws-lc-rs` (AWS-LC), since `ring` has no ML-KEM; `cachedaddy-tls`
builds every configuration, so the groups are chosen in one place. Building it needs a C compiler
only: `aws-lc-sys` compiles AWS-LC with the `cc` crate, without CMake, Go or NASM on Linux, from
pregenerated bindings for x86_64 and aarch64 (no bindgen), so development machines, CI and the image's
build stage (`gcc` natively, `gcc-aarch64-linux-gnu` for arm64) need nothing new. Checked: a
release build on a test VM with no CMake installed. ring is gone from the build: nothing depends
on it (`cargo tree -i ring` finds no path; `Cargo.lock` names it only as an optional dependency of
crates whose `ring` features are off). The HMACs, digests and signature checks that used ring
(replica signatures, SigV4, TSIG, JWT and job-token signatures) use aws-lc-rs's ring-compatible
modules.

**Listeners** accept, per listener, `tls.key_exchange`:

- `pq-only` (the default): X25519MLKEM768 alone, over TLS 1.3 (the group exists only there). A
  client that offers no X25519MLKEM768, or TLS 1.2 alone, fails the handshake
  (`handshake_failure` or `protocol_version`) and is counted.
- `pq-first`: X25519MLKEM768 for clients that offer it, else X25519, P-256 or P-384, and TLS 1.2
  too: the escape hatch for clients whose TLS library has no ML-KEM yet (see the table below).
  The client's preference decides among groups both offer, as TLS 1.3 says.

```toml
[[listener]]
address = "[::]:443"
tls = { certificate = "main" }                 # pq-only

[[listener]]
name = "legacy"
address = "[::]:8443"
tls = { certificate = "main", key_exchange = "pq-first" }
```

Each listener logs the mode in effect when it starts and on every reload
(`TLS key exchange: X25519MLKEM768 only, over TLS 1.3; a client without it is refused`), and
counts its handshakes: `cachedaddy.tls.handshakes` (by `listener` and `group`, one of
`X25519MLKEM768`, `X25519`, `secp256r1`, `secp384r1`, `other`) and `cachedaddy.tls.refused` (by
`listener`: handshakes failed for want of a shared group or of TLS 1.3). A refusal is also logged
at `DEBUG`. Counting is two atomic additions per handshake, nothing per request.

**The internal listener and its client** (`[internal.tls]`, *Streaming between replicas*) are
`pq-only`, with no setting: both ends are cachedaddy.

**Outbound clients** offer `[outbound] key_exchange`: `pq-first` by default (X25519MLKEM768 first,
the classical groups after it for a server without it), or `pq-only`, which refuses such a
server. A cache's `fetch.upstreams` may set `key_exchange` per upstream URL prefix, for that
upstream's requests, redirects and parts:

```toml
[outbound]
key_exchange = "pq-first"        # the default; "pq-only" for every client

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["pypi.cache.example.org"]
fetch.upstreams."https://files.pythonhosted.org" = { key_exchange = "pq-only" }
```

A pq-first client sends key shares for X25519MLKEM768 and for X25519 (the hybrid's own X25519
half, so no second key is made), so a classical server answers without a retry. Each outbound
handshake is counted in `cachedaddy.tls.client.handshakes` by `client` (`upstream`, `s3`,
`acme`, `dns-cloudflare`, `dns-acmedns`, `dns-route53`, `exporter`, `replica`, `jwt`), `host` and
`group`: a classical `group` is a fallback, and the first per client and host is warned of
(`TLS fell back to classical key exchange: the server offers no X25519MLKEM768`). Under
`pq-only` a refusal (the server's `handshake_failure`) is counted in
`cachedaddy.tls.client.refused` (by `client`, `host`) and warned of once per host. Hosts are those
the configuration names, and redirects only reach the ones `redirect_hosts` allows, so `host`
mints no series per request.

How each client is given the configuration (and where a crate offers no hook):

| Client | Crate | Hook | Counted |
|---|---|---|---|
| Upstream fetches | hyper-rustls | `with_tls_config`: a pool per connect timeout and key exchange | by `Observed`, which reads each new connection's group (`MaybeHttpsStream` → `negotiated_key_exchange_group`) with the URI's host |
| ACME | instant-acme | its `HttpClient` trait: our hyper-rustls client replaces its `DefaultClient`, which takes no configuration | `Observed` |
| DNS providers (Cloudflare, acme-dns, Route 53) | hyper-rustls | `with_tls_config` | `Observed` |
| OTLP, Loki, Sentry exporters | the core's hyper client | `with_tls_config` (the exporters only encode; the core sends) | `Observed` |
| Replica streaming | hyper-rustls | `with_tls_config`, always `pq-only` | `Observed` |
| S3 | the store's own connections (tokio-rustls); object_store's reqwest (`rustls-no-provider`) with a proxy set, and for credential endpoints | `system_roots_config` for its own connections (the `[outbound]` groups, the system's roots and `ca_file`); none in `ClientOptions`, so reqwest takes the process-default `CryptoProvider`, which the S3 store installs with the same groups | by the groups themselves (`observed_provider`: each counts the key exchange it completes), as `s3` with the endpoint's host; a `pq-only` refusal shows only as the store's error |
| JWT and job-token key fetches | reqwest | `tls_backend_preconfigured` with a configuration of ours (the system's roots, as reqwest verifies them) | `observed_provider`, as `jwt` with the issuer's host |
| PostgreSQL (sqlx) | sqlx `tls-rustls-aws-lc-rs` | **none**: sqlx builds its `ClientConfig` from `aws_lc_rs::default_provider()` itself. With rustls's `prefer-post-quantum` feature (on) that offers X25519MLKEM768 first, so it is `pq-first`; `pq-only` cannot be enforced and fallbacks are not counted | not counted |

The smallest route for sqlx is upstream: a feature (or `PgConnectOptions` setting) that takes the
process-default provider, as reqwest's `rustls-no-provider` does, or an `Arc<ClientConfig>`.
Until then a `pq-only` `[outbound]` does not reach PostgreSQL; run it over a private network or
TLS that the database's side requires.

**Clients, as they come.** Every common client on Ubuntu 26.04 reached a `pq-only` listener
through the cache and agreed X25519MLKEM768 (counted by the listener), but podman: its Go build
keeps ML-KEM off. Checked on the test VMs (2026-12-04), fetching through the cache:

| Client | Version | TLS | Against `pq-only` | Escape hatch |
|---|---|---|---|---|
| openssl s_client | 3.5.5 | OpenSSL 3.5.5 (X25519MLKEM768 first in its default groups) | X25519MLKEM768 | |
| curl | 8.18.0 | OpenSSL 3.5.5 | X25519MLKEM768 | |
| pip | 25.1.1 (Python 3.14) | `ssl`, OpenSSL 3.5.5 | works | |
| uv | 0.13.12 | rustls, or `--native-tls` | works, both | |
| npm | 9.2.0 (Node 22.22.1) | OpenSSL 3.5.5 | works | |
| cargo | 1.100.0 | libcurl, OpenSSL 3.5.5 | works | |
| go (`go mod download`) | 1.27.4 | crypto/tls (ML-KEM on by default since 1.24) | works | |
| Java `HttpClient`, Maven | JDK 25.0.5.1, Maven 3.9.12 | JSSE | works | |
| apt | 3.2.1 | OpenSSL 3.5.5 | works | |
| podman | 5.7.0 (built with Go 1.25.0) | crypto/tls, ML-KEM off (`tlsmlkem=0`: Go keeps a module's defaults for the Go version its `go.mod` names) | **refused** (`remote error: tls: handshake failure`) | `GODEBUG=tlsmlkem=1` on the client (checked: pulls), or `key_exchange = "pq-first"` on the listener (checked: pulls with X25519) |
| older clients: `openssl -groups X25519`, `curl --curves X25519`, TLS 1.2 only | | | **refused** (`handshake_failure`, `protocol_version`), counted | `pq-first` (checked: X25519 and TLS 1.2 accepted) |

`tests/e2e/pq-tls.sh` runs these checks (and the upstream ones below) against a unit of its own.
Not installed on the test VMs, so not checked: containerd (Go, like podman: ML-KEM on only when
built with a `go.mod` of Go 1.24 or later, else `GODEBUG=tlsmlkem=1`), and .NET (`SslStream` uses
the system's OpenSSL on Linux, 3.5 on Ubuntu 26.04, which offers it; older systems' OpenSSL 3.0 to
3.4 do not, so `pq-first` for those). A client on an OpenSSL before 3.5, GnuTLS, Go before 1.24,
or an older JDK has no X25519MLKEM768: give it a `pq-first` listener of its own, as above.

Upstreams, checked from the test VMs the same day: files.pythonhosted.org, pypi.org,
index.crates.io, static.crates.io, repo.maven.apache.org, proxy.golang.org, deb.debian.org and
objects.githubusercontent.com agree X25519MLKEM768; registry.npmjs.org, registry-1.docker.io,
github.com, ftp.gnu.org and archive.apache.org do not, so their fetches are counted fallbacks
under `pq-first` and refused under `pq-only`.

**Cost.** Measured on a test VM (QEMU vCPU with AES-NI and AVX2 but no PCLMULQDQ), one core, full
TLS 1.3 handshakes in memory with a P-256 certificate, no resumption (the median of three runs of
`crates/cachedaddy-tls/examples/handshakes.rs`; the ring row with ring's provider put in its
place):

| Provider and group | Server µs per handshake | Server handshakes/s per core | Client µs | Bytes exchanged |
|---|---|---|---|---|
| ring, X25519 (before) | 127 | 7,900 | 219 | 1,150 |
| aws-lc-rs, X25519 | 109 | 9,170 | 205 | 1,158 |
| aws-lc-rs, X25519MLKEM768 | 131 | 7,600 | 247 | 3,430 |

The hybrid costs the server about 20 µs per full handshake over X25519 on the same provider (a
sixth fewer handshakes per core) and about 2.3 KB more on the wire (ML-KEM's 1,184-byte key share
and 1,088-byte ciphertext), which leaves it within 4% of what ring's X25519 cost before. A
handshake happens once per connection, and clients keep connections alive. Sealing records, the
part of a TLS hit that grows with the body, got faster with the provider on that CPU: AES-256-GCM
in 16 KiB writes, 174 MB/s per core on ring and 490 MB/s on aws-lc-rs on the same VM (ring has no
fast GHASH without PCLMULQDQ). On other CPUs it did not (*Cipher suites*, below). The release
binary grows by 1.7 MB (37.3 MB to 39.0 MB stripped).

**Cipher suites.** Every configuration offers aws-lc-rs's suites in its order (TLS 1.3's
AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305, then TLS 1.2's; `cachedaddy_tls::cipher_suites`),
and a listener follows the client's order: OpenSSL's clients (Python's, curl's) get
AES-256-GCM. Preferring AES-128-GCM on the listener was measured and left out: AES-128-GCM
seals a sixth to a fifth faster, but on a whole TLS hit the difference was within the noise
(1,330 MB per CPU-second forced against AES-256-GCM's 1,369, below), and it would move what
those clients negotiate from NIST's fifth post-quantum category (AES-256) to its first (AES-128;
X25519MLKEM768 sits in the third). ChaCha20-Poly1305 costs a server with AES instructions about
a third more per byte (858 MB per CPU-second); clients pick it when they lack AES instructions.

AES-GCM comes from the faster library on the CPU (`AesGcm`): aws-lc-rs has AES-GCM code for VAES
with AVX-512 and for AES-NI one block at a time, but none for VAES with AVX2 alone, which *ring*
has. Sealing 16 KiB records on one core, MB/s:

| CPU features | ring AES-128 / AES-256 | aws-lc-rs AES-128 / AES-256 | ChaCha20 (either) |
|---|---|---|---|
| VAES and AVX2, no AVX-512 (a VM's x86-64-v3 with AES, PCLMULQDQ, VAES, SHA-NI) | 8,750-9,150 / 7,600-7,720 | 5,940 / 4,930-5,040 | 1,840-2,030 |
| VAES and AVX-512 (the host's CPU model, Sapphire Rapids) | 8,990-9,090 / 7,620-7,670 | 13,530-14,030 / 10,420-11,800 | 1,930-1,980 |
| AES-NI without PCLMULQDQ (QEMU's plain x86-64-v3) | 200-207 / 172-173 | 495-498 / 477-491 | 1,850-1,970 |

So *ring*'s AES-GCM is used on a CPU with VAES, VPCLMULQDQ and AVX2 but not AVX-512 F, DQ, BW
and VL (AMD Zen 3, Intel's client cores, a virtual CPU that hides AVX-512), and aws-lc-rs's
everywhere else; key exchange, signatures, hashing and ChaCha20-Poly1305 stay aws-lc-rs's. On
such a VM (4 vCPUs, the cachedaddy servers pinned to them, 32 curl clients on another VM,
`tests/load/ab.sh`, medians of three alternating rounds), MB per CPU-second of the server:

| Warm hits (curl's offer, so AES-256-GCM) | before (ring) | aws-lc-rs | now | nginx 1.28 |
|---|---|---|---|---|
| 300 MB file, TLS, 1 stream | 1,803 | 1,302-1,619 | 1,505 | 1,089-1,291 |
| 300 MB file, TLS, 32 streams | 1,457 | 1,200-1,305 | 1,369 | 1,012-1,185 |
| a mix of sizes shaped like CI traffic, TLS, 32 clients | 1,353 | 1,122-1,317 | 1,490 (against 1,317 in the same rounds) | 1,030-1,109 |
| 300 MB file, plain HTTP, 32 streams | 15,500 | 14,273-17,455 | 15,428 | 17,364-19,939 |

In a profile of the TLS hits, AES-GCM's share of the server's samples falls from 26% (aws-lc-rs's
one-block AES-NI code) to 17% (*ring*'s VAES code); the rest is the kernel's copies into socket
buffers and its zeroing of the pages it allocates for them. A TLS hit is encrypted in user space:
it has neither `sendfile` nor kernel TLS.

### Client authentication

R42. A cache with `auth` admits only clients that prove they are one of the principals of the
auth schemes it names; every request to it is checked, reads included (every cache is
read-only but the Actions cache, whose job tokens are R11's, not this). A cache without `auth`
stays anonymous.

**Configuration.** Auth schemes are plugins (`AuthScheme`), instantiated as named `[[auth]]`
sections like exporters; a cache names the ones whose principals may use it. Two plugins:
`static` (`cachedaddy-auth-static`) holds a list of principals, and `jwt`
(`cachedaddy-auth-jwt`) takes an identity provider's tokens (*JWT and OIDC*, below):

```toml
[[auth]]
name = "local"                 # default: the type
type = "static"

[[auth.principals]]
name = "ci"                    # in logs and metrics, and the Basic user name
token_sha256 = "9f2c...e1"     # `cachedaddy new-token` prints a token and this
# or: token = "..."  /  token_file = "/run/credentials/cachedaddy.service/ci-token"

[[auth.principals]]
name = "alice"
password_hash = "$argon2id$v=19$m=19456,t=2,p=1$..."   # `cachedaddy hash-password`
# or a bcrypt hash from `htpasswd -nB alice` ($2y$...)

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]
auth = ["local"]               # any listed scheme allowing is enough

[[listener]]
address = "[::]:443"
auth_failures = { max = 10, per = "1m" }   # the default
```

- **Principals.** A name (1 to 64 of ASCII letters, digits, `.`, `_`, `-`, `@`) and a token, a
  password hash, or both. Every secret key is a secret (`<key>_file`, `CACHEDADDY_*`:
  `CACHEDADDY_AUTH__LOCAL__PRINCIPALS__CI__TOKEN`), printed redacted by `check-config`. Errors
  are reported when the configuration loads, keyed by scheme and principal.
- **Tokens** are machine secrets of at least 16 characters, kept as their SHA-256: with that much
  entropy a fast hash cannot be reversed, and the check costs one SHA-256 per request. Two
  principals cannot share a token.
- **Passwords** are given only as a hash: Argon2 (PHC string; at most 64 MiB of memory per hash)
  or bcrypt (cost 4 to 14; `htpasswd -B` files from distribution, Zot, Verdaccio or nginx carry
  over). A slow hash on every request would cost each npm install hundreds of hashes, so each
  principal's last verified password is remembered as a digest keyed by a random per-instance
  key: a request with the same password costs one SHA-256. Only a new or wrong password runs the
  hash, on the blocking pool, at most two at a time (bounding memory, R28). A reload builds new
  instances, so a changed hash takes effect at once.
- **Reload.** `[[auth]]` and each cache's `auth` and `anonymous_from` are applied by a reload
  like the caches; secret files are read again. A listener's `auth_failures` applies to the
  connections it accepts after a reload; the refusal counts themselves survive reloads.

**Anonymous networks.** A cache's `anonymous_from` lists address prefixes whose requests need
no credential, while everyone else authenticates: the internal or the CI network reads freely,
the internet signs in.

```toml
[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]
auth = ["local"]
anonymous_from = ["10.20.0.0/16", "2001:db8:20::/48"]
```

- **Where it sits.** On the cache, beside `allow` (the other per-cache list of prefixes) and
  `auth`, not on an `[[auth]]` scheme: a scheme is shared by the caches that name it, while which
  networks may skip credentials differs per cache; and a scheme only judges credentials, so
  "no credential needed here" is not a question any scheme is asked. It needs `auth` (on a cache
  without it everyone is admitted already, so the configuration is refused as meaningless). The
  `allow` lists still apply first: `anonymous_from` admits without a credential, it never admits
  an address the allowlists refuse.
- **The address** is the client address the listener resolved: the socket's, or the client a
  trusted proxy's forwarded fields name, read only in the listener's `forwarded_headers` family
  (*TLS and access*); the same address the allowlists and the refusal limit see. A client
  cannot claim a place in an anonymous prefix: forwarded fields from an untrusted peer, the other
  family's fields, and addresses a client wrote left of its proxy's entry are never read (tested
  in `forwarded_fields_place_no_one_in_an_anonymous_prefix_unless_trusted`). A proxy's own
  address is the client only for what it sends itself, so list a proxy in `anonymous_from` only
  if everything it forwards may skip credentials.
- **A credential sent from an anonymous prefix is checked** like any other: allowed, the request
  is logged and counted as its principal; refused, it gets 401 (and counts toward
  `auth_failures`), never admitted as anonymous instead. A client that sends a credential means
  to be someone: a wrong token silently let in would work inside the network and fail the day the
  client leaves it, and the logs would name nobody. Being strict costs nothing on the network,
  where a client can simply send no credential.
- **Logs and metrics** call a request admitted without a credential `principal="anonymous"`
  (`cachedaddy_auth_total{result="allowed",principal="anonymous"}`); the name is reserved, so no
  scheme may allow a principal called `anonymous`.

**JWT and OIDC (`jwt`).** The `jwt` scheme (`cachedaddy-auth-jwt`) admits clients that send a
JWT from an identity provider: Keycloak, Dex, Authentik, Okta, Entra ID, Google, or a CI system's
own ID tokens (GitHub Actions' `id-token: write`, GitLab's `id_tokens`). Access is per scheme, not
per principal (owner, 2026-11-29): which tokens are admitted is said by the scheme's audience and
required claims, and a cache names the schemes it takes.

```toml
[[auth]]
name = "sso"
type = "jwt"
issuer = "https://sso.example.org/realms/corp"   # discovery: <issuer>/.well-known/openid-configuration
audience = "cachedaddy"                          # `aud` must be or hold this
# jwks_url = "https://sso.example.org/keys"      # instead of discovery
# jwks_file = "/etc/cachedaddy/sso-jwks.json"    # pinned, never fetched (offline sites)
algorithms = ["RS256", "ES256"]                  # default ["RS256"]; asymmetric only
principal_claim = "preferred_username"           # default "sub"
leeway = "60s"                                   # on exp and nbf
# refresh = "1h", cooldown = "10s", timeout = "10s"

[auth.require]                                   # every listed claim must match
groups = "ci"                                    # equals, or an array claim holds it
email_verified = true
"realm_access.roles" = ["cache-reader", "cache-admin"]   # any one of these; a dotted path

# CI jobs' own ID tokens: GitHub Actions, one owner's repositories only.
[[auth]]
name = "actions"
type = "jwt"
issuer = "https://token.actions.githubusercontent.com"
audience = "https://cache.example.org"
principal_claim = "repository"

[auth.require]
repository_owner = "example-org"

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]
auth = ["local", "sso", "actions"]
```

- **Verification.** A token is a compact JWS whose `alg` is one of `algorithms`: `RS256`,
  `RS384`, `RS512`, `PS256`, `PS384`, `PS512`, `ES256`, `ES384` or `EdDSA` (Ed25519). `none` and
  the HMAC algorithms cannot even be configured: a verifier that held the shared secret could
  mint tokens. Its key is the issuer's key with its `kid` (a token without one is tried only
  when exactly one key could have signed it), of the type the algorithm takes (RSA for `RS*` and
  `PS*`, P-256 for `ES256`, P-384 for `ES384`, Ed25519 for `EdDSA`) and published for that
  algorithm if the key names one, with `use` `sig` and `key_ops` holding `verify` where given.
  A key is never read as an HMAC secret, so a token cannot pick how its key is used (RFC 8725
  2.1). A token's own `jwk`, `jku`, `x5u` and `x5c` headers are ignored, and a `crit` header is
  refused (RFC 7515 4.1.11: no extensions are understood). Then `iss` must equal the issuer
  exactly, `aud` must be or hold the audience, `exp` must be present and not past (with the
  leeway), and `nbf`, if present, not ahead.
- **Admission.** Every `require` claim must match: a string, integer or boolean the claim
  equals or, for an array claim (`groups`, `roles`), holds; or a list of such values, any one of
  which will do. A claim name is looked up as itself first (namespaced claims like
  `https://example.org/roles` have dots), then as a dotted path through nested objects
  (Keycloak's `realm_access.roles`). The principal is the `principal_claim`, which must be a
  string of 1 to 256 characters without control characters and is never `anonymous` (reserved,
  see *Anonymous networks*); a token without one is refused.
- **Keys** (shared with the Actions job-token validator in `cachedaddy-jwt`): from the issuer's
  OIDC discovery document, which must name the issuer and keys on the issuer's own origin (a
  discovery document cannot send the cache to another host for keys); or from `jwks_url`; or
  pinned in `jwks_file`. Fetched at start, again every `refresh`, and again for a token naming
  a key not seen yet, at most once a `cooldown` and once for any number of such tokens, so tokens
  naming made-up keys cannot make the cache hammer the issuer: the `jwt` scheme's default
  `cooldown` is 10 s (at most six fetches a minute per scheme and replica, however many tokens
  name unknown keys), short so that a client holding a token from a freshly rotated key waits
  little (the Actions validator keeps its 30 s). A failed fetch keeps the last good
  set. Redirects are not followed. Discovery and keys go over HTTPS verified against the system's
  roots; an `http://` issuer works (for a test bed) but is logged as a warning at start, since
  anyone on the path could forge tokens. Verifying costs one signature check and no network,
  unless the token names a new key.
- **Unavailable, not refused.** A token naming a key not known yet when the keys cannot be
  fetched (the issuer is down, or within the cooldown) is neither good nor bad: the scheme
  answers `Unavailable` (`AuthDecision::Unavailable`). If no other scheme of the cache allows the
  request, it gets 503 (`result="unavailable"` in the log and the metric), not 401: the client's
  credential may be fine, and a 401 would tell it otherwise. It does not count toward
  `auth_failures`.
- **Refusal reasons** (wrong audience, expired, a required claim missing...) are logged by the
  scheme at `info` with the issuer, naming claims, never their values or the token. They are
  bounded by `auth_failures` like the refusals themselves.
- **Logs and metrics.** A principal from a token is no name from the configuration, so there
  can be many: the access line carries it as `principal`, and the metric counts it by `scheme`
  (the `[[auth]]` name) without `principal`. Every allowed request's metric carries `scheme`;
  `principal` only for configured names (the `static` scheme's) and `anonymous`.

**Carrying a JWT.** Clients send it the way they send any token (*Credentials*), each tested
with the real client and ID tokens from a Dex 2.46.1 dev instance by `tests/e2e/jwt.sh`
(2026-11-29, on the test VMs: pip 25.1.1, uv 0.13.9, npm 11.20, cargo 1.100, curl 8.18):

| Client | How | What the cache sees |
|---|---|---|
| npm, pnpm | `.npmrc`: `//cache.example.org/npm/:_authToken=${CACHE_JWT}` (npm expands environment variables in `.npmrc`) | `Bearer <jwt>` |
| pip | the index URL `https://__token__:${CACHE_JWT}@cache.example.org/pypi/simple/` (pip.conf or `PIP_INDEX_URL`), or `.netrc` with the JWT as the password; any user name | `Basic` with the JWT as the password |
| uv | `UV_INDEX_CACHE_USERNAME=__token__` and `UV_INDEX_CACHE_PASSWORD=$CACHE_JWT` | `Basic` |
| cargo | the crates cache's `auth_required = true`, `[registry] global-credential-providers = ["cargo:token"]`, `CARGO_REGISTRIES_CACHE_TOKEN=$CACHE_JWT` | the bare token |
| curl | `-H "Authorization: Bearer $CACHE_JWT"`, or `-u __token__:$CACHE_JWT` | either |

The other ecosystems' clients take the JWT as the password of their `Basic` settings in the
table above. A JWT has only base64url characters and dots, so it needs no escaping in a URL's
user information or a `.netrc`. JWTs expire (an IdP's access tokens in minutes; GitHub's and
GitLab's ID tokens with the job), so they suit CI jobs that mint one per run; a long-lived client
uses a `static` token.

**Credentials.** The core reads the `Authorization` field, the same for every protocol, since
every ecosystem's standard client sends one of three forms; the schemes see only the parsed
credential:

| Form | Taken as | Clients |
|---|---|---|
| `Basic` (`user:password`) | the user's password or token; for a user name that is no principal's, the password as a token (`__token__:<token>`), or with no password the user name (`https://<token>@host/`) | pip, uv, Maven, Gradle, apt, Go, git, Composer `http-basic`, OCI clients, npm `_auth`, curl `-u` |
| `Bearer <token>` | a token | npm `_authToken`, pnpm, yarn `npmAuthToken`, Composer `bearer`, Go `GOAUTH` commands, git `http.extraHeader` |
| `<token>` with no scheme word | a token | cargo (registry tokens are sent bare) |

Any other value (`Digest`, `Negotiate`, malformed base64) is a refused credential. Tokens are
compared against every principal's in constant time; argon2 and bcrypt compare in constant
time themselves.

**The challenge.** A request with no credential gets 401 with `WWW-Authenticate: Basic
realm="<cache>", charset="UTF-8"`, worded by the protocol like any error (an OCI registry's
`{"errors":[{"code":"UNAUTHORIZED",...}]}`); a refused credential gets the same 401. `Basic` is
the one challenge every client handles: clients that send credentials only when challenged (Maven,
Gradle, git, OCI clients, pip and uv with a keyring or `.netrc`) answer it; the others send
theirs unasked and ignore it (npm, cargo, Composer, Go, apt). A `Bearer` challenge is never sent:
an OCI client would start a token flow against its realm. cargo sends its token only once
`config.json` says `auth-required`, which the crates cache's own `auth_required` sets; cargo's
first request for `config.json` gets the 401, and it retries with the token (the registry index
documentation's sparse authentication).

**The OCI token flow.** OCI clients take a `Basic` challenge from `/v2/` as distribution's and
Zot's htpasswd modes do, and send the credential on every request; cachedaddy issues no tokens of
its own (a token endpoint would need a signing key shared by replicas, and its only gain, fewer
password checks, the remembered digest already gives).

**Limiting refusals.** Per client address (an IPv4 address, an IPv6 `/64`), refused credentials
are limited by a token bucket: `auth_failures.max` at once, refilled at `max` per `per`. Past
it, a request carrying a credential gets 429 with `Retry-After` and its credential is not
checked, so guessing is slow and wrong passwords cost bounded CPU. Requests without a credential
never count: that is how clients learn of the challenge. At most 4096 addresses are remembered,
those whose buckets have refilled forgotten first. A NAT that hides many clients shares one
bucket: raise `max` on the listener they use.

**R22.** A client's credential never goes upstream: the fetcher strips `authorization`,
`proxy-authorization` and `cookie` from every upstream request whatever the protocol copied, and
sends only the cache's own `fetch.headers` and its token flow's. The one protocol that forwards a
client's `Authorization` (`Protocol::forwards_authorization`: the Actions cache's artifact calls,
with the job's runtime token) never does so on a cache with auth schemes, whose `Authorization`
is a credential of this cache. The Actions cache authenticates by job tokens (R11, its
`job_token` validator), not by `auth`: naming `auth` on it would refuse every job token.

**Logs and metrics.** The access line carries `principal` (the name) when a scheme allowed the
request (or `anonymous`); `result` is `unauthorized` for a 401, `limited` for a 429 and
`unavailable` for a 503 when a scheme could not judge the credential. No credential, user name
sent or token is ever logged. The counter `cachedaddy.auth` (`cachedaddy_auth_total`) counts
requests to caches with auth by `cache`, `ecosystem` and `result` (`allowed`, `missing`,
`refused`, `limited`, `unavailable`); for `allowed`, by `scheme` (the `[[auth]]` name that
allowed it) and by `principal` when the name comes from the configuration (a `static`
principal, or `anonymous`): those series are bounded. A name a client sent is never an
attribute, and neither is one a token names (a JWT's claim), which only the access line carries.

**Admin (R43).** The admin listener (`/livez`, `/readyz`, `/startupz`, `/metrics`, `/stats`,
`/stats/top`, `POST /purge`, see *Eviction*, `POST /log-level`, see *Log levels*, and its own `OpenAPI` document, `/openapi.json` and
`/openapi`, see *Self-description*) is local by default and has its own `allow`. `[admin] auth` names `[[auth]]`
schemes, as a cache does; with it, `/metrics` and the stats API need a credential one of them
allows, read and checked as above (the same three forms, a `Basic` challenge with realm
`cachedaddy-admin`, refusals limited per address by `[admin] auth_failures`, and 503 without
counting a refusal when a scheme cannot judge the credential now, such as a `jwt` scheme whose
issuer's new key cannot be fetched), while the probes
stay open: the kubelet and systemd send no credentials, and they reveal only up or down. `allow`
still comes first, probes included. Without `auth` (the default) the admin listener is as before,
guarded by its address and `allow` alone, and `/purge` is refused (403). `[admin]` is restart-only; a reload rebuilds its
schemes from the same names, so a rotated token or password file applies to it as to the caches.

```toml
[[auth]]
name = "ops"
type = "static"

[[auth.principals]]
name = "prometheus"
token_file = "/run/credentials/cachedaddy.service/metrics-token"

[admin]
address = "[::]:9464"
allow = ["10.0.0.0/8"]
auth = ["ops"]
```

Prometheus sends the token as `Authorization: Bearer` with a scrape job's `authorization`
section (`type` defaults to `Bearer`), reading it from a file it rereads on each scrape; or a
user and password with `basic_auth`:

```yaml
scrape_configs:
  - job_name: cachedaddy
    authorization:
      credentials_file: /etc/prometheus/cachedaddy-token
    static_configs:
      - targets: ["cache-1.example.org:9464"]
```

The Prometheus Operator's ServiceMonitor takes the same from a Secret (`authorization: {type:
Bearer, credentials: {name, key}}`; the chart's `serviceMonitor.authorization`). Admin requests
are not access-logged or counted in `cachedaddy.auth` (whose series are per cache); a refusal is
logged at `info` with the client address.

**Client settings,** each tested with the real client by `tests/e2e/auth.sh` (2026-11-29, on the
test VMs: pip 25.1, uv 0.13.9, npm 11.20, podman 5.7, crane 0.22.1, apt 3.2.1, Maven 3.9.12,
Gradle 9.8.2, go 1.27.3, cargo 1.100, Composer 2.11.3, git 2.53, cosign 3.1.4), with the
principal `ci` and its token `$TOKEN` (or a user and password), the cache at
`https://cache.example.org/<prefix>`. Where a client matches credentials by host, a cache on a
port other than 443 is named with its port (`cache.example.org:8443`) by go's `.netrc`,
Composer's `auth.json` and apt's `auth.conf`; curl, pip and uv match the host name alone.

| Ecosystem | Client | Setting |
|---|---|---|
| http | curl | `curl -u ci:$TOKEN`, `-H "Authorization: Bearer $TOKEN"`, or a `~/.netrc` entry with `--netrc` |
| pypi | pip | `PIP_INDEX_URL=https://ci:$TOKEN@cache.example.org/pypi/simple/` (or `--index-url`) |
| pypi | uv | the bare index URL (`UV_DEFAULT_INDEX`, `--index-url`) and `machine cache.example.org login ci password $TOKEN` in `~/.netrc`; or the user and token in the URL, or `UV_INDEX_<NAME>_USERNAME` and `_PASSWORD` for a named `[[tool.uv.index]]` (these two not tested) |
| npm | npm, pnpm | `.npmrc`: `registry=https://cache.example.org/npm/` and `//cache.example.org/npm/:_authToken=$TOKEN` (sent as `Bearer`), or `//cache.example.org/npm/:_auth=` base64 of `user:password` (`Basic`) |
| oci | podman, crane | `podman login cache.example.org` (`crane auth login`; docker's and oras's `login` work the same way, not tested) with `ci` and `$TOKEN`, or a user and password; the client takes `/v2/`'s `Basic` challenge |
| apt | apt | `/etc/apt/auth.conf.d/cachedaddy.conf`, mode 0600: `machine cache.example.org/apt login ci password $TOKEN` |
| maven | Maven | `settings.xml`: a `<server>` whose `<id>` is the `<mirror>`'s, with `<username>ci</username>` and `<password>$TOKEN</password>`. Maven answers challenges, so many of its requests come twice, first without credentials: 211 of 681 in the test |
| maven | Gradle | `credentials { username = "ci"; password = "$TOKEN" }` in the `maven { url = uri(...) }` block |
| go | go | `~/.netrc` (go's default `GOAUTH=netrc`): `machine cache.example.org login ci password $TOKEN`, the port included when there is one; go sends credentials only over HTTPS |
| crates | cargo | the cache's `auth_required = true`; `.cargo/config.toml`: `[registries.cache] index = "sparse+https://cache.example.org/crates/"`, `[source.crates-io] replace-with = "cache"`, `[registry] global-credential-providers = ["cargo:token"]`; and `CARGO_REGISTRIES_CACHE_TOKEN=$TOKEN` (or `cargo login --registry cache`). cargo asks for `config.json` without the token, takes the 401, and sends the token from then on |
| composer | Composer | `auth.json` (or `COMPOSER_AUTH`): `{"bearer": {"cache.example.org": "$TOKEN"}}`, or `{"http-basic": {"cache.example.org": {"username": "ci", "password": "$TOKEN"}}}` |
| rubygems | Bundler | `bundle config set --global cache.example.org ci:$TOKEN` (or `BUNDLE_CACHE__EXAMPLE__ORG=ci:$TOKEN`), which Bundler sends to that host as a source or as a mirror (`Basic`) |
| rubygems | RubyGems | the user and token in the source's URL: `gem sources --add https://ci:$TOKEN@cache.example.org/rubygems/` |
| swift | SwiftPM | `~/.netrc`: `machine cache.example.org login ci password $TOKEN` (`Basic`; a `login` of `token` is sent as `Bearer`); not tested |
| git | git | the user and token in the URL (`https://ci:$TOKEN@cache.example.org/git/...`, or an `insteadOf` base), or a credential helper (`git credential approve`); git answers the challenge |
| huggingface | huggingface_hub, hf | `HF_TOKEN=$TOKEN`, which `huggingface_hub` sends as `Bearer` |
| tuf | cosign | `cosign initialize --mirror https://ci:$TOKEN@cache.example.org/tuf` |

Maven's `<server>`, in `settings.xml`'s `<servers>`, its `<id>` the mirror's:

```xml
<server>
  <id>cache</id>
  <username>ci</username>
  <password>$TOKEN</password>
</server>
```

## IPv6

cachedaddy serves, fetches and stores over IPv6 as over IPv4, and on hosts and clusters with
either family alone.

**Listeners.** An address is a socket address, an IPv6 one in brackets: `[::]:443`,
`[2001:db8::10]:443`. A listener on `[::]` takes both families on one socket: `IPV6_V6ONLY` is
turned off explicitly, whatever the system's `net.ipv6.bindv6only`, and an IPv4 client arrives as
`::ffff:a.b.c.d`, which is logged, counted and matched as the IPv4 address. This is the default,
and the examples' and the chart's. `ipv6_only = true` makes a listener on an IPv6 address take
IPv6 alone, so a second listener on `0.0.0.0` and the same port can take IPv4 (with its own
allowlist or certificate):

```toml
[[listener]]                 # both families (the default)
address = "[::]:443"

# or one listener per family:
[[listener]]
address = "[::]:443"
ipv6_only = true
[[listener]]
address = "0.0.0.0:443"
```

Listeners that would take each other's connections are refused at load: the same port and
address, or a wildcard and an address it covers (`[::]` covers IPv4 too, unless `ipv6_only`), so
`[::]:443` beside `0.0.0.0:443` names the fix. The admin and internal listeners are dual-stack on
`[::]` the same way. On a host whose kernel has IPv6 turned off (`ipv6.disable=1`), a listener on
`[::]` that is not `ipv6_only` listens on `0.0.0.0` instead and says so, so one configuration
serves hosts with and without IPv6. A socket systemd passes (`LISTEN_FDS`, `ListenStream=[::]:443`)
keeps the `IPV6_V6ONLY` it was bound with, which systemd sets from the unit's `BindIPv6Only=`
(`default` follows the sysctl): on `[::]`, one that disagrees with the listener's `ipv6_only` is
refused at start, naming `BindIPv6Only=both` or `ipv6-only` (on a particular IPv6 address the
kernel makes every socket IPv6-only, so there is nothing to agree on). The handover binds `[::]` with the same
setting in the new process, so the two share the port. Link-local listener addresses
(`[fe80::1%eth0]`) cannot be written: a socket address in the configuration has no zone.

**Client addresses.** The access log's `client`, the request span's `client.address`, the
refused-credential limit (per IPv6 `/64`), the stats history's `[stats] clients` and every
allowlist see an IPv6 address in its canonical form and an IPv4 address seen through `[::]` as
IPv4. Prefixes are written `2001:db8::/32`; an IPv4-mapped prefix (`::ffff:10.0.0.0/104`) is
taken as the IPv4 prefix it maps (`10.0.0.0/8`). `allow`, `anonymous_from`, `trusted_proxies`
and `fetch.redirect_private` take IPv6 prefixes alike. Behind a proxy, `Forwarded` gives an IPv6
node quoted and bracketed, with or without a port (`for="[2001:db8::7]:4711"`, RFC 7239), and
`X-Forwarded-For` bare (`2001:db8::7`) or bracketed with a port; a forwarded host may be an IPv6
literal (`host="[2001:db8::1]:8443"`).

**Hosts and URLs.** A request's authority may be an IPv6 literal (`Host: [2001:db8::1]:8080`):
it is normalised to its canonical form, routes to a cache whose `hosts` lists that address
(written without brackets, `hosts = ["2001:db8::1"]`, any spelling), and makes a `base_url` with
the brackets (`http://[2001:db8::1]:8080`), so every rewritten document (npm, PyPI, Composer,
Helm and the rest) links to a valid URL. A literal with a zone, or without brackets, is no
authority (400). Clients differ: curl, pip and apt take a bracketed literal; npm (9 and 11)
does not (it looks the bracketed text up as a name), so give an npm registry a name with an AAAA
record.

**Upstreams.** An upstream URL may name an IPv6 literal (`http://[2001:db8::5]:8080/`), and
`fetch.upstreams` keys match it, with or without a port. The dialer resolves a name's A and AAAA
records in the system's order (RFC 6724), leaves out every address of a family this host has no
route to (so an IPv4-only host never waits on an AAAA record, nor an IPv6-only one on an A), and
races the families as *The fetcher* describes. A redirect between two spellings of one IPv6
address stays on the upstream's host; `fetch.redirect_hosts` may list an IPv6 address
(canonical, without brackets). The redirect guard refuses IPv6 loopback, unspecified, unique
local, link-local, site-local and multicast addresses, the local-use NAT64 prefix
`64:ff9b:1::/48` (whose layout only the network knows), and judges an IPv4 address inside IPv6
(mapped, or translated under `64:ff9b::/96`) as that address: through NAT64 a public IPv4
upstream is reached and a private one refused. A network's own NAT64 prefix goes in
`fetch.nat64_prefixes` (RFC 6052's lengths: /32, /40, /48, /56, /64, /96), and addresses under it
are judged the same way; an IPv4 prefix in `fetch.redirect_private` also allows its addresses
behind NAT64. Upstream fetches never go through an HTTP proxy.

**Stores and services.** PostgreSQL takes an IPv6 address as `host` (bare) or in a `url`
(bracketed); S3 an endpoint with an IPv6 literal (`http://[2001:db8::10]:9000`) in path style,
the default (virtual-hosted style is refused for an IP endpoint, since no bucket name can go in
front of an address); exporters' endpoints, the Sentry DSN, the ACME directory, the DNS
providers' APIs and an RFC 2136 `server` (`[2001:db8::53]:53`) likewise. ACME's propagation
check asks each authoritative nameserver at the addresses this host has a route to, so an
IPv6-only host waits on the nameservers' AAAA addresses and an IPv4-only one on their A
addresses. Replicas advertise `[address]:port` (`[internal] advertise`; a bare address takes the
listener's port), sign that authority, and stream over IPv6 as over IPv4.

**Tests.** In process, on `[::1]` (a test without IPv6 loopback passes, printing `SKIPPED`):
dual-stack and IPv6-only listeners, sockets passed with either `IPV6_V6ONLY`, IPv6 hosts and
`base_url`, forwarded IPv6 clients and hosts with v6 allowlists and `anonymous_from`, the
NAT64 guard, and the configuration checks. Checked on the test VMs, over unique local addresses
on one network segment (`tests/e2e/ipv6.sh`):
- Two replicas on `[::]` with PostgreSQL (`hostaddr`, TLS) and S3 (`http://[...]:9000`) reached
  over IPv6 alone, an upstream bound to an IPv6 address alone: curl (by literal, a second
  spelling, and IPv4 through the same socket, logged as IPv4), pip and apt by literal, npm by a
  name with only an AAAA record; an allowlist by IPv6 address admitting and refusing; nginx over
  IPv6 setting `Forwarded: for="[...]"`, the forwarded client judged by its prefix; a second
  replica streaming an object in flight from the first over `[...]:9465`, the bytes equal.
- systemd-socket-activate on `[::]`, served over both families; the same socket with
  `ipv6_only = true` refused; a handover on `[::]` with 400 requests over both families during
  it, none failed.
- k3s 1.34 single-stack IPv6 (pods and Services IPv6 alone, `ipFamilyPolicy: SingleStack`): two
  pods ready through their probes, the client and admin Services answering an in-cluster client
  by name, a NodePort from another host, and one pod streaming from the other by its advertised
  `http://[<pod IP>]:9465`.
- NAT64 (tayga, a network-specific `/96`): an IPv4-only upstream reached through it; with the
  prefix in `fetch.nat64_prefixes`, a redirect to a private IPv4 address behind it refused and
  one to a public address followed; without it, both refused as unique local.

## Observability

| Signal | Default | When configured |
|---|---|---|
| Logs | JSON (or pretty) to stdout, one access line per request with trace id at `info`, fewer below it (see *Log levels*; `[log] access = false` leaves them out) | OTLP logs; Loki: the server's own lines at the exporter's level, and only failed requests' access lines unless its `access` says more (see *Exporters*) |
| Metrics | Prometheus `/metrics`; JSON stats API | OTLP metrics |
| Traces | off | OTLP, sampling configurable; W3C context sent upstream |
| Errors | logged | Sentry, with module, upstream and trace id; panics caught |

Nothing leaves the machine unless configured (R37); the OTLP exporter honours the standard
`OTEL_*` variables (see *Exporters*). Exporters sit behind bounded queues and drop with a counter
when full.

**Metric names.** OpenTelemetry semantic conventions where they exist:
`http.server.request.duration` and, for upstream calls, `http.client.request.duration`
(histograms in seconds, with `http.request.method`, `http.response.status_code`, `url.scheme`,
`server.address`, `error.type` as the conventions require). Everything cache-specific is
`cachedaddy.*`, with `cache` and `ecosystem` attributes: so far `cachedaddy.hits`,
`cachedaddy.misses`, `cachedaddy.revalidations`, `cachedaddy.not_modified` (304s),
`cachedaddy.stale` (stale copies served), `cachedaddy.coalesced`, `cachedaddy.negative_hits`,
`cachedaddy.bytes_served` and `cachedaddy.upstream_bytes` (in `By`), `cachedaddy.lookups` (with
`kind` and `result`, below) and
`cachedaddy.verification_failures`, `cachedaddy.upstream.redirects_refused` (redirects refused for
their host; the host is in the warning, not an attribute, since upstream chooses it),
`cachedaddy.disk_full` and `cachedaddy.writes_refused` (each with `stage`; see *Sizing the disk*),
`cachedaddy.actions.uploads_gone` and `cachedaddy.actions.reservations_refused` (each with
`reason`; see *Client writes*), `cachedaddy.auth` (with
`result` and, when allowed, `principal`; see *Client authentication*), `cachedaddy.replica.streams`
(with `result`) and `cachedaddy.replica.fallbacks` (with `reason`), and without `cache`
`cachedaddy.replica.refusals` (with `reason`; see *Streaming between replicas*), `cachedaddy.min_age.withheld` (with `what`
and `mode`; see *Minimum release age*), and the TLS handshakes: `cachedaddy.tls.handshakes` (by `listener`, `group`), `cachedaddy.tls.refused` (by `listener`), `cachedaddy.tls.client.handshakes` (by `client`, `host`, `group`) and `cachedaddy.tls.client.refused` (by `client`, `host`; see *Post-quantum key exchange*). The request counters (`hits`, `misses`,
`revalidations`, `not_modified`, `stale`, `revalidate_timeouts`, `coalesced`, `negative_hits`)
count clients' requests only, so a hit ratio from them is the clients': a document the cache
reads for another request is counted in `cachedaddy.lookups` instead, by `kind` (`dependency`:
the document a `Class::Dependent` request is planned from, such as the release JSON behind a
GitHub asset; `release_time`: a listing dating an artefact for a minimum release age, or a further
document of release times; `checksum`: a document naming a download's digest) and `result`
(`hit`, `miss`, `coalesced`, `negative`, `stale`, `revalidation`, `not_modified`,
`revalidate_timeout`). The listing a filtered one is made from is the client's own count, since
the client's request is answered from it alone. The evictor's:
`cachedaddy.evictions` (entries, with `cache`, `ecosystem` and `reason`: `idle-age`,
`max-size`, `budget`, `disk-full`, `missing-blob`), the gauges `cachedaddy.storage.used` (in
`By`, per `cache`, and without `cache` the total, orphans included) and
`cachedaddy.orphans.pending` (`By` of orphans waiting out the grace) and
`cachedaddy.orphans.grace` (`s`, the grace in effect at the last sweep: shorter after an early
sweep), and the counters `cachedaddy.orphans.deleted`, `cachedaddy.orphans.early_sweeps` (sweeps
that deleted orphans before their grace was out, with `trigger`: `free-space` or `disk-full`),
`cachedaddy.orphans.deleted_early` (their `By`) and `cachedaddy.reconciled` (with `result`:
`stray-blob` or `missing-blob`); the gauges are recorded at the end of every pass (the grace by
the replica that swept).
`http.client.request.duration` is recorded per upstream hop, to the response head, or for a
fetched 200 (or a part's 206) to the end of its body, with `server.port`, `cache` and
`ecosystem` besides the conventions' attributes, and `error.type` `connect`, `request`,
`timeout`, `body`, `cancelled` (a body dropped before the fetch had what it asked of it; a part
read to its length, and a parts fetch's first answer read to its part's end, are complete) or
the 5xx status. `/metrics` uses the standard
OpenTelemetry-to-Prometheus translation: dots become underscores, the unit is suffixed and
counters end in `_total`, e.g. `http_server_request_duration_seconds`.

`/metrics` is opentelemetry-prometheus reading the same OpenTelemetry instruments the OTLP
exporter will read, into a Prometheus registry. Tested (open question 1, settled): its
0.33.1 release names a histogram `http.server.request.duration` in `s`
`http_server_request_duration_seconds` and a counter in `By` `…_bytes_total`; each series also
carries `otel_scope_name="cachedaddy"`, and a `target_info` gauge holds the resource
(`service_name="cachedaddy"`, its version). Its default histogram buckets are in milliseconds
(0 to 10000), so `http.server.request.duration` sets OpenTelemetry's recommended boundaries in
seconds (0.005 to 10) and adds 30, 60, 300 and 1800 for large downloads. Process metrics
(`process_cpu_seconds_total`, `process_resident_memory_bytes`, open and max file descriptors,
threads, start time) come from the Prometheus client's process collector in the same registry.

`http.server.request.duration` is recorded when the response body ends, so it covers the whole
transfer, with `http.request.method` (`_OTHER` for unknown methods), `http.response.status_code`,
`url.scheme`, `network.protocol.version`, `error.type` (the status code, for 5xx; `client_gone`, with no status
code, when the client left before the response head) and, for a
routed request only, `server.address` (the cache host), `cache` and `ecosystem`, so a client
cannot mint series with made-up hosts.

**Metrics on the hot path.** Every request records a duration and one or two counts, so these
must cost little next to serving a small hit. A synchronous OpenTelemetry instrument builds its
attribute list, hashes it, takes the instrument's shared read lock and finds the series, on every
call; for a 10 KiB hit that was about a tenth of the user-space instructions. So:
- *The request counts* (`cachedaddy.hits`, `misses`, `revalidations`, `not_modified`, `stale`,
  `revalidate_timeouts`, `coalesced`, `negative_hits` and `bytes_served`) are observable counters.
  A request adds a relaxed atomic to its thread's stripe of its cache's counts (16 stripes on cache
  lines of their own, a thread taking one in turn), found once per route and kept for the process,
  so a reload counts on; the counters' callbacks sum the stripes at collection. A series is
  exported once something was added to it, as before.
- *`http.server.request.duration`* cannot be read that way: OpenTelemetry has no observable
  histogram. It is recorded through handles bound to each attribute set (opentelemetry's
  `experimental_metrics_bound_instruments`), which each thread keeps, up to 1,024, by a key of
  values the request already has (the interned cache and ecosystem, the host's place among the
  cache's hosts, method, scheme, version and status), so the attributes are built and hashed once
  per set rather than per request. The feature is experimental: its API may change between
  releases, so `opentelemetry` and `opentelemetry_sdk` are pinned to exact versions, and its use is
  confined to one module of the core (`metrics/bound.rs`), whose fallback, a plain `record` with
  the attribute list kept per set the same way, changes nothing else. Measured with
  [tests/load/pinned.sh](../tests/load/pinned.sh) (10 KiB hits): bound handles 51,700 user
  instructions per request, the fallback 54,700, before either 57,000.
- A test records the same requests from several threads both ways, through these and through the
  synchronous instruments as they were, and compares every line of the families in `/metrics`.

The access line (target `cachedaddy::access`) has `method`, `host`, `path` (without the query,
which may hold tokens), `status`, `bytes` sent, `complete` (false when the body failed or the
client left; a body that sent its whole `Content-Length` is complete, though hyper's HTTP/1 path
stops polling it there), `duration_ms`, `cache`, `result` (the handler's `Outcome`: `hit`, `miss`,
`revalidated`, `stale`, `coalesced`, `negative`, `pass`, `synthesised`, `filtered` or `withheld` (a minimum release age's), or `error`; for a request
the router answers itself `no_route`, `not_allowed` (a path no rule of the cache allows, R13),
`forbidden`, `unauthorized`, `limited` (refused credentials, 429), `rejected` (method, `Host`, request body), `unavailable` or `error`;
`client_gone` when the client left before the response head, a line with no `status`; and
`unknown` from a handler that does not say),
`upstream_ms` (to the upstream response head, absent when upstream was not asked), for a cached
answer `key` (the entry's key: two requests for one path can be two entries, such as an npm
packument's two forms or a rewritten document's aliases), `fetched_at_ms` (when the entry served
was fetched, in milliseconds since the epoch; absent for one streamed from its own fetch) and
`stale_fetched_at_ms` (when the stale entry a fetch revalidated was fetched; absent for a first
fetch, so a refetch and a first fetch read apart), `min_age` and `min_age_held` (what a
minimum release age did: `filtered` or `withheld`, and how many versions it held back; see
*Minimum release age*), `principal`
(who a cache's auth schemes allowed, absent otherwise), `client` (the resolved address) and `trace_id`: the incoming W3C `traceparent`'s trace id when valid, else a
fresh one.

### Log levels

`[log] level` is one of four modes, each emitting its level and the more severe:

| Mode | What it emits |
|---|---|
| `error` | failures that lose work or refuse a request: a request that failed (its access line too), a store or upstream that cannot be used, a panic |
| `warning` (or `warn`) | also what an operator should look at though serving goes on: a refused request's access line (a 4xx), a refused reload, a failed export, a full disk, a changed log level |
| `info` (default) | also the access line of every request (target `cachedaddy::access`) and the process's life: starting, listening, reloads, draining |
| `debug` | also detail for finding a problem: connections closed early or refused by an allowlist, fetches streamed between replicas, an admin request allowed |

`trace` adds the libraries' own detail, for developers. `tracing` filter directives are the
advanced form (`warn,cachedaddy::access=info` keeps the access lines at `warning`); a bare word
that is not a mode is refused, since it is more often a misspelt mode than a target.

**Access lines follow the level.** They are `info` lines, but against a level below `info` each
counts at the level its status gives:

| Request | Counts at | Its line at `error` | `warning` | `info`, `debug` |
|---|---|---|---|---|
| failed: a 5xx, a client that left before the response head (`client_gone`), a body that did not go out whole (`complete` false), or `result` `error` | `error` | yes | yes | yes |
| refused: any other 4xx (a 404, a 401 challenge, a 403, a 429) | `warning` | no | yes | yes |
| anything else (a 2xx, a 304, a 3xx) | `info` | no | no | yes |

"Failed" is defined once, in the core, and is the same test an exporter's `access = "errors"`
ships by. `[log] access = false` leaves every access line off stdout at every level. Filter
directives (the advanced form) decide for themselves: `warn,cachedaddy::access=info` keeps every
access line, `info,cachedaddy::access=warn` none. Exporters see what the process's level passes,
then weigh each access line the same way against their own `level`, then by their `access` (see
*Exporters*): an exporter at `warning` with the default `access = "errors"` ships the failed
requests' lines. The level filter cannot see a status, so below `info` it passes the access lines'
call site and one filter shared by stdout and the exporters weighs each line by its fields; at
`info` and `debug` that costs one comparison per line, with nothing allocated.

**Changing it while running.** `serve --log-level` overrides the configuration, on every reload
too. A reload (SIGHUP) applies a changed `[log] level`. `POST /log-level?level=debug&for=10m` on the
admin listener sets a level for a while (`for` at most `24h`, so nobody leaves `debug` on by
accident) and answers the level in force, the configured one and when it comes back
(`LogLevel` in the admin API's document); like `/purge` it needs `[admin] auth`, and is refused
without it. Each change is logged at warn with who asked (the principal and the client) before it
applies, so a change to `error` is still seen; the return to the configured level is logged once
it applies. A reload that changes `[log] level` ends a temporary level; one that does not leaves it
running.

**Cost.** Both filters (stdout's and the exporters') sit behind `tracing-subscriber`'s reload
layer, and a change rebuilds the call sites' interest, so a level left out still costs nothing at
its call site (the static max-level check: 0 ns measured per disabled `debug!`). A line that is
written pays the reload layer's read lock, about 20 to 40 ns on a 1.2 µs JSON access line.

**The JSON lines.** stdout's JSON lines are formatted by the core's own formatter, which writes
`tracing-subscriber`'s JSON format byte for byte (`timestamp`, `level`, `fields`, `target`, the
timestamp RFC 3339 in microseconds, its date worked out once a second) into a thread-local
buffer, without the format's intermediate map; an event inside a span, or one logged while a line
is being formatted, takes `tracing-subscriber`'s own formatter. Strings are escaped as
`serde_json` escapes them, checked eight bytes at a time and copied whole when nothing in them
needs it (nearly always); a callsite's keys (`"name":`) and target are escaped on its first line
in a thread and copied in every later one (for up to 64 callsites a thread; others escape them
each time). The access line records its method, path, trace id and client as text, the client
written without the formatting machinery. The line is then copied into a shared buffer, directly
rather than through the logging layer's own string (which the layer then writes empty, as
nothing), that a thread of its own (`log-writer`) writes: the first line into an empty buffer
wakes it, and it lets more join for up to 10 ms or until 64 KiB wait, then writes them in one
`write`. Busy, one system call carries hundreds of lines, and a request's thread makes none.
The buffer and the one the writer swaps it with each hold 64 KiB from the start, so a line is
copied into room already there rather than into a buffer reallocated as a gather grows (how
many times depended on how many lines the clock let a gather take). A line reaches stdout at most
10 ms after it is logged. The buffer holds at most 1 MiB: when the
reader of stdout falls that far behind, logging waits for it, as a direct write would. At exit
the buffer is written out before the process ends; anything logged after that is written directly.
Pretty lines are written directly.

### Exporters

Each `[[exporter]]` is a plugin that only encodes; the core collects, queues, batches and sends,
so every exporter runs on one bounded path (R37):

- **Collection.** A `tracing` layer beside the stdout one turns events into log records and the
  core's own spans (target `cachedaddy::span`) into span records; it sees what `[log] level`
  passes (the access lines too, whatever `[log] access` says: each exporter's own `level` and
  `access` choose them, below). Spans are never created unless an exporter is configured, and never reach
  stdout, whose lines stay as they are. Metrics come from an OpenTelemetry periodic reader per
  exporter that takes them, on the same instruments as `/metrics`, cumulative, at the exporter's
  interval. The layer and the readers only `try_send` into the exporter's queue for that signal;
  a full queue drops the record and counts it. Nothing on a request's path waits on an exporter.
- **Access lines.** One per request is too many to ship by default, so each exporter that takes
  logs chooses its own with `access`: `errors` (the default) ships only the lines of requests
  that went wrong: a 5xx (an upstream that failed or answered 5xx, a body that failed
  verification before its head, the router's own 500 or 503), a client that left before the
  response head (`client_gone`), a body that did not go out whole (`complete` false: an
  upstream or verification failure mid-stream, or a client that left mid-body), and with
  `access_slow = "10s"` any request that took at least that long (off by default). A 4xx is not
  an error: a cache answers 404 to probes and 401 to clients that authenticate on a challenge
  all day; use `all` to ship them. `all` ships every line, or with `access_sample` (0.0 to 1.0,
  default 1.0) that share of requests by trace id, the same test a trace sampled at that ratio
  passes (`sample_ratio` without the client's flag), so a kept line's trace is kept too; a failed
  request's line always goes. `none` ships none. The layer decides from the line's status,
  `complete`, `result`, `duration_ms` and (only when sampling, and no span gave it) its trace
  id, before it formats a field or allocates a record: a line no exporter ships costs a few
  comparisons. Each line an exporter's `access` leaves out is counted in
  `cachedaddy.exporter.access_filtered` (by `exporter`), so its operators see what they are not
  shipping. Before its `access`, an exporter's `level` weighs an access line as the process's
  does (*Log levels*): at `warning` it takes the failed and refused requests' lines, at `error`
  the failed ones'; a line its level leaves out is not counted. Every other line follows the
  exporter's level alone.
- **Sending.** One task per exporter and signal takes up to `batch_size` records, or what has
  arrived after `batch_interval`, has the plugin encode them, and posts each push with the core's
  own HTTP client (rustls, the Mozilla roots plus `ca_file`; HTTP/2 by prior knowledge or ALPN
  when the push asks, as gRPC does), within `timeout`. A batch that fails to encode, cannot be
  sent, or is not accepted is dropped and counted (`reason="failed"`); there are no retries, so a
  dead endpoint costs one queue per signal at most (`queue_size` records; two metric collections,
  since each is cumulative). The first failure is logged, and the recovery; not every batch.
- **Never feeding itself.** The exporters' own logs (target `cachedaddy::export`) and, below
  `WARN`, the HTTP and TLS stacks' (`hyper`, `h2`, `rustls`) are never exported.
- **Counted.** `cachedaddy.exporter.exported` (by `exporter`, `signal`) and
  `cachedaddy.exporter.dropped` (by `exporter`, `signal`, `reason`: `queue_full`, `failed`,
  `shutdown`), and `cachedaddy.exporter.access_filtered` (by `exporter`, for one taking logs: the
  access lines its `access` left out, by choice rather than loss), on `/metrics` and to every
  metrics exporter.
- **Shutdown.** After the drain and the last touches, the metrics are collected once more and
  every queue is sent, until the end of `shutdown.grace` from SIGTERM (at least one second);
  whatever is still queued then is dropped and counted (`reason="shutdown"`).

**Traces.** A request's span (kind server) joins the client's trace when it sent a valid W3C
`traceparent` (its trace id, its span as parent, its sampled flag), else starts one with the
trace id the access line already logs. Its children are `lookup` (the hot index and metadata
store), `fetch` (the coalesced fetch a leader starts, which may outlive the response), one span
per upstream call (kind client, named by the method, as OpenTelemetry's HTTP conventions say) and
`write` (the blob put and the entry's commit). Log lines in a span carry its trace and span ids,
the access line among them. Sampling is per exporter: `sample_ratio` of traces by trace id (as
OpenTelemetry's `TraceIdRatioBased`, so whole traces are kept), and with `parent_based` the
client's sampled flag wins.

| Span | Attributes |
|---|---|
| request (`GET npm`: the method and the cache) | `http.request.method`, `url.path` (no query), `url.scheme`, `server.address`, `client.address`, `network.protocol.version`, `http.response.status_code`, `http.response.body.size`, `error.type` (5xx, `client_gone`), `cachedaddy.cache`, `cachedaddy.ecosystem`, `cachedaddy.class` (`immutable`, `mutable`, `synthesised`, `pass-through`, `write`, `dependent`), `cachedaddy.result` (the access line's `result`: `hit`, `miss`, `stale`, `coalesced`...), `cachedaddy.complete` |
| `lookup` | `cachedaddy.cache`, `cachedaddy.found` (`entry`, `negative`, `none`) |
| `fetch` | `cachedaddy.cache`, `cachedaddy.key`, `cachedaddy.revalidation` |
| upstream (`GET`) | `http.request.method`, `url.full` (no query: signed URLs carry signatures), `server.address`, `server.port`, `http.response.status_code`, `error.type`, `cachedaddy.cache` |
| `write` | `cachedaddy.cache`, `cachedaddy.bytes`, `cachedaddy.digest` |

Paths, keys and digests are span attributes only: metric attributes stay those of *Metric names*,
so no request mints a series.

**Trace context upstream** (R36) is opt-in per cache: `fetch.trace_context = true` sends the
upstream span's `traceparent` to the upstream's own origin (never on a redirect to another, as
with credentials). Off by default, because a cache's upstreams are mostly third parties
(registry.npmjs.org, pypi.org, Docker Hub): the header would tell them the cache's trace ids and
sampling decisions, and a client's own `traceparent` is a forwarding header R22 keeps from them;
and a fetch coalesced from many clients belongs to the first client's trace alone. It is for an
upstream the operator also traces (an internal mirror, a CI artefact store). It needs an exporter
that takes spans.

**OTLP** (`type = "otlp"`): traces, metrics and logs as OTLP protobuf, over HTTP (`http/protobuf`,
to `<endpoint>/v1/traces`, `/v1/metrics`, `/v1/logs`) or gRPC (unary calls over HTTP/2 to the
collector services, `grpc-status` read from the trailers); no tonic, only the message types of
opentelemetry-proto. Settings left out fall back on `OTEL_EXPORTER_OTLP_ENDPOINT`,
`OTEL_EXPORTER_OTLP_PROTOCOL` and `OTEL_EXPORTER_OTLP_HEADERS`, then OpenTelemetry's defaults
(`http://localhost:4318`, `:4317` for gRPC). The resource is `service.name` (`cachedaddy`),
`service.version` and `host.name`, then `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME` and the
`resource` table over them. Log records are grouped by target, each target an instrumentation
scope (as OpenTelemetry's `tracing` bridge does), with severity, body, fields and trace context.
Process metrics stay on `/metrics` only: they come from the Prometheus client, not OpenTelemetry
instruments.

```toml
[[exporter]]
type = "otlp"
endpoint = "https://otel.example.org:4318"   # or OTEL_EXPORTER_OTLP_ENDPOINT
protocol = "http/protobuf"                    # or "grpc" (endpoint :4317)
headers = { authorization_file = "/run/credentials/cachedaddy.service/otlp" }
compression = "gzip"                          # default "none"
signals = ["traces", "metrics", "logs"]       # the default
log_level = "info"                            # the default; `[log] level` filters first
sample_ratio = 0.1                            # default 1.0
parent_based = true                           # the default
metrics_interval = "60s"                      # the default
resource = { "service.instance.id" = "cache-1", "deployment.environment.name" = "prod" }
# The core's keys, every exporter:
queue_size = 2048                             # per signal
batch_size = 512
batch_interval = "5s"
timeout = "10s"
# ca_file = "/etc/cachedaddy/collector-ca.pem"
access = "errors"                             # the default; or "all", "none"
# access_sample = 0.1                         # with "all": a tenth of requests, by trace id
# access_slow = "10s"                         # a slower request counts as an error; off by default
```

**Loki** (`type = "loki"`): log lines pushed as JSON to `<url>/loki/api/v1/push` (gzip if
asked), with `X-Scope-OrgID` for a tenant. Labels stay few, since every label set is a stream:
`service_name` (`cachedaddy`), `level`, and the static `labels` of the configuration, nothing per
request. The line is a JSON object of the message, the target and the fields, which LogQL's
`| json` reads; each line's `trace_id` and `span_id` are structured metadata (Loki 3, and
`allow_structured_metadata`, its default since 3.0), which Grafana links to the trace. Not
tracing-loki: it drops silently on a full channel, holds an unbounded queue per level while it
backs off (up to 30 s before dropping), and brings a second reqwest and snappy; the push API
needs neither protobuf nor snappy with JSON.

```toml
[[exporter]]
type = "loki"
url = "https://logs.example.org"          # /loki/api/v1/push is appended
tenant = "cache-team"                     # X-Scope-OrgID, for a multi-tenant Loki
headers = { authorization_file = "/run/credentials/cachedaddy.service/loki" }
labels = { env = "prod", instance = "cache-1" }
level = "info"                            # the default
compression = "gzip"                      # default "none"
access = "errors"                         # the default: failed requests' access lines only
# access = "all"                          # every request's, or with access_sample a share of them
# access_sample = 0.01
# access_slow = "10s"                     # also ship requests that took this long; off by default
```

**Sentry** (`type = "sentry"`): error lines (and warnings, with `level = "warn"`) as Sentry
events, one envelope each, posted to the DSN's `/api/<project>/envelope/` with `X-Sentry-Auth`;
any Sentry-compatible server takes them (sentry.io, self-hosted Sentry, GlitchTip, Bugsink). An
event has the line's message, target (`logger`), level, `cache`, `ecosystem` and `stage` as tags,
the other fields as extra data, the request's trace as its trace context, `release`
(`cachedaddy@<version>`), `environment` and `server_name`. Panics are caught by a hook the
binary installs with logging: each is logged as an error line (target `cachedaddy::panic`, with
`location`, `thread` and the backtrace), which becomes an unhandled `panic` exception with its
stack frames, oldest first, `in_app` for cachedaddy's own. `sample_rate` thins errors, never
panics. A 429 is a failed push like any other (dropped, counted). Not the sentry crate: its
transport queues 30 envelopes and drops silently past them, with a reqwest, ureq or curl client
of its own; an envelope is a few lines of JSON.

```toml
[[exporter]]
type = "sentry"
dsn_file = "/run/credentials/cachedaddy.service/sentry-dsn"   # or dsn = "https://<key>@<host>/<project>"
environment = "production"
# release = "cachedaddy@0.0.0"      # the default
# server_name = "cache-1"           # default: the host's name
level = "error"                     # the default; or "warn"
sample_rate = 1.0                   # the default; panics are always sent
```

### Stats history

R38: per cache, per stats group and per named client address prefix, hourly and daily, kept in
the metadata store, so the history needs no other service and replicas sharing a store see one
history. The admin listener serves it as JSON (`/stats`, `/stats/top`); it is read-only and, like
everything on that listener, behind `[admin] allow` (local only by default) and, when set,
`[admin] auth` (see *Client authentication*).

**What is counted.** One row per bucket, cache and dimension: the cache as a whole, one of its
stats groups (the protocol's `Plan::group`: a package, image, module, crate, repository), or one
named client (`[stats] clients`). Each row has `requests` (routed to the cache, whatever the
result), `hits`, `misses`, `revalidated`, `stale`, `coalesced`, `negative` (the access line's
`result` of each), `errors` (5xx answers), `bytes_served`, `upstream_bytes` and `upstream_errors`
(calls that got no connection, no answer in time, a 5xx, a broken body); and, on the cache row
only, `evictions` and `storage_bytes`. A fetch's upstream counts go to its cache and to the group
of the request it fetches for, carried down to the upstream client with the plan (a token
request's to the cache only, as the cache's own). A coalesced fetch counts once, against the
group of the request that started it: requests coalesce only on the same key of the same cache,
and a protocol derives the group from the key, so every request sharing the fetch names that
group. Splitting the bytes among them would count each request's share of one transfer, which is
not what came from upstream, and a group's upstream bytes would then depend on how many clients
happened to ask at once. Client rows have no upstream counts: a fetch belongs to no client.
`storage_bytes` is a level (each blob the cache refers to, once), recorded at every flush, and
summed across caches in a series point. A client in several named prefixes counts under the
longest; one in none counts in the totals only.

**On the request path, atomics only.** The router adds a finished request to an in-memory
accumulator when it writes the access line: a read lock on a map of caches, a hash lookup of the
group and the named client, and a few relaxed atomic adds; the write lock is taken only the
first time a group or client is seen in a bucket. The upstream body adds its bytes when it ends,
the evictor what each pass dropped. Groups are capped per cache and bucket (`max_groups`, default
1000): past it, a new group counts as `~other`, as does a name longer than 512 bytes (longer than
any name a protocol makes), so a client cannot fill memory or the store with made-up names, and
the cache's totals still count every request.

**Memory (R28).** The accumulator is bounded: per cache its totals, at most `max_groups` groups
and one row per named client, each at most 2 KiB (a name of at most 512 bytes, the map's slot of
a `String` and twelve atomics at its load factor, and the copies a flush and a live answer take).
That bound, `caches × (1 + max_groups + clients) × 2 KiB`, is set aside from `[limits] memory`
at startup like the connection buffers, so the hot index never counts on it: about 2 MiB a cache
with the defaults, 40 MiB for 20 caches, against a 1 GiB cap. A reload that adds caches is not
set aside again until a restart (the cap's other set-asides are restart-only too).

**The same events as the metrics, never counted twice.** The accumulator is fed at the call sites
of the OpenTelemetry instruments (`http.server.request.duration`, `cachedaddy.bytes_served`,
`cachedaddy.upstream_bytes`, `http.client.request.duration`'s errors, `cachedaddy.evictions`),
from the same values. `/metrics` and the OTLP exporters read the instruments; the stats rows are
never exported as metrics, so nothing reaches Prometheus twice. The two differ where they should:
`/metrics` is cumulative since the process started and per process; the history survives restarts
and is summed across replicas. Where the instruments count at decision time (`cachedaddy.hits`
when the handler chooses to serve from storage) the history counts the access line's result, so
a request whose client left before the response head is `client_gone` there, not a hit.

**Flushes.** Every `[stats] interval` (default `60s`), at every bucket's end, and at shutdown
(after the drain and the evictor, before the store closes), the counts are taken (swapped to zero
under the write lock) and added to the store in one `add_stats` call, to the hourly bucket and to
its day. A flush's counts belong to the bucket in which the previous flush happened: every bucket
ends with a flush, so the counts of one interval lie in one bucket, and a flush a moment late
(`23:00:00.4`) still lands in the bucket it counted (`22:00`). A flush the store refuses puts its
counts back for the next one, so a database outage loses nothing while the process lives; a
crash or a kill loses at most one interval. Each replica flushes its own counts, adding to the
same rows (redb: one write transaction; PostgreSQL: `insert ... on conflict do update set x = x +
excluded.x`, rows in key order), so no leaseholder is needed and nothing is double counted.

**Retention.** Once per bucket, the flush deletes hourly rows older than `hourly_retention`
(default `7d`) and daily rows older than `daily_retention` (default `90d`), each from the bucket
boundary. Daily rows are written by the same flushes as hourly ones, so there is no compaction
job: a day's row is complete when the day ends, and nothing is lost when the hourly rows go.
Rows are small (twelve counters): with the defaults, a cache with 1000 groups a bucket has at most
about 168,000 hourly and 90,000 daily group rows.

**What groups and caches hold.** Storage per group is not a history but a level: the metadata
store keeps, per group, the bytes of the distinct blobs its entries refer to (each blob once, as
a cache's size) and its entries, and per cache its entries, in the same transaction as every
change to the entries (`put_entry`, `insert_entry`, `evict`; an import derives them from the
entries), by a count per (cache, group, blob) like the one per (cache, blob) behind a cache's
size. So they cannot drift from the entries, whoever changes them:

- *Eviction*, by any policy (a cache's size or age, the global budget, an Actions retention), goes
  through `evict`, which gives up each dropped entry's group and cache counts with its blob's,
  in one transaction (PostgreSQL: one statement per table, rows in the lock order).
- *Replicas* sharing PostgreSQL move the counters only by deltas, under the documented lock order
  (`group_blobs` under the blob's row lock, `group_sizes` rows by (cache, group, shard) before
  `cache_sizes`), so concurrent commits add up whatever their order; the counters are sharded by
  blob like `cache_sizes`, so the layers of one image committed at once on several replicas
  rarely wait on one row.
- *The orphan sweep and reconciliation* touch only blobs no entry refers to (`forget_orphan`,
  `adopt_orphans`), which no group or cache counts.
- *Coalescing* stores one entry per key, so a shared fetch is counted once.

The conformance suite checks it on both stores (`group_usage_follows_the_entries`: puts sharing
blobs within and across groups and caches, replacements, an entry moving between groups, inserts,
evictions of entries and of blobs, the sweep, each step against the sums worked out from the
entries; `concurrent_group_writers_keep_counts`), and PostgreSQL's `check_counts` recomputes the
group and object counts after its concurrency test of four replicas. The cost is two more rows
written per new blob of a group and a counter delta per entry change, in transactions that
already write the cache's; the ranking (`top_groups`) reads every group of the cache, which only
the admin API asks for.

**Buckets.** An hour is `[stats] bucket` (`1h`), a day 24 of them from midnight UTC. A shorter
bucket (it must divide an hour into whole seconds) only exists to watch buckets roll over in a
test: with `bucket = "1m"`, a "day" is 24 minutes.

**The API.** On the admin listener; JSON, `Cache-Control: no-store`. Every answer adds the counts
not flushed yet to the current bucket, so it is live. Times are RFC 3339 in UTC to the second
(`2026-11-29T10:00:00Z`); `from` and `to` also take a date (`2026-11-29`) or seconds since the
Unix epoch, and are rounded down to their bucket. A bad parameter is 400 with
`{"error": "..."}`; an unknown parameter too.

- `GET /stats`: every configured cache (and any other with rows in range, `configured: false`)
  with its `ecosystem`, `storage_bytes` and `objects` (entries) now, and its counts over `24h`
  (the last 24 hourly buckets, the current one included), `7d` and `30d` (daily buckets, today
  included); `total` sums them and adds `storage_bytes` (every blob once, orphans included),
  `storage_bytes_cached` (the caches' sizes added up) and `objects`.
- `GET /stats?period=hour|day[&from=][&to=][&cache=][&group=|&client=]`: a series, one point per
  bucket from `from` to `to` inclusive, zeros included (default: the last 24 hours or 30 days; at
  most 10,000 points). Without `cache`, every cache's rows are summed; with `group` or `client`,
  that dimension's rows instead of the caches'.
- `GET /stats/top?by=group|client[&cache=][&window=24h|7d|30d][&sort=<count>][&limit=]`: the
  groups or named clients with the most of one count (default `requests`; any count above) over
  the window, most first, ties by cache and name (default limit 20, at most 1000). Groups also
  carry `storage_bytes` and `objects` now, and `sort=storage_bytes` or `sort=objects` (groups
  only) ranks them by what they hold now, with their counts over the window beside (zero for a
  group nobody asked for in it).

```json
{
  "generated_at": "2026-11-29T10:15:02Z",
  "bucket_seconds": 3600,
  "caches": [
    {
      "cache": "npm", "ecosystem": "npm", "configured": true, "storage_bytes": 734003200,
      "objects": 5120,
      "24h": { "requests": 18211, "hits": 16020, "misses": 1803, "revalidated": 310,
               "stale": 0, "coalesced": 41, "negative": 37, "errors": 0,
               "bytes_served": 9321000000, "upstream_bytes": 812000000,
               "upstream_errors": 2, "evictions": 0 },
      "7d": { "...": "..." }, "30d": { "...": "..." }
    }
  ],
  "total": { "24h": { "...": "..." }, "7d": { "...": "..." }, "30d": { "...": "..." },
             "storage_bytes": 901000000, "storage_bytes_cached": 734003200,
             "objects": 5120 }
}
```

**Why built in, when Prometheus can keep this.** Prometheus recording rules over `/metrics`
(`increase(cachedaddy_hits_total[1h])` recorded hourly, or `sum by (cache)` across replicas) are
the usual answer, and they stay the answer for alerting and dashboards. But they need a
Prometheus with long retention that someone runs; per-group counts cannot be Prometheus labels
(each package a series: unbounded cardinality, which is why the instruments have none); counters
reset on restart and are summed by the query; and "what used the cache this month, and which
packages" should be one request to the cache itself (R37: nothing leaves the machine by default;
R38: no extra service). Verdaccio has no download counts of its own (plugins add them, writing to
PostgreSQL, Redis or Elasticsearch); Nexus Repository counts requests per day for its usage page,
with no per-component counts or API (people parse its request log); Zot's metrics extension keeps
per-repository download counters in memory, reset on restart, with no history; apt-cacher-ng's
report page shows hits and misses since its logs began, read from its logs. The history here is
the small part of those that a cache needs: counts by bucket, per cache and per group, kept by
the store it already has.

## Self-description

A deployment says what it serves and how to use it, so a person or an AI agent pointed at
`https://cache.example.org/` can set up its clients without the operator writing it down. Three
documents, each generated from the live configuration on every request (a reload changes them at
once), never written by hand:

| Path | What | Where |
|---|---|---|
| `/llms.txt` | the host's caches in the [llmstxt.org](https://llmstxt.org/) format: an H1 title, a blockquote summary, free text without headings (each cache: its name, what it is, its URL on this host and its other names, the credentials it needs, and each client's setting with the URL filled in), then H2 sections that only list links (the `OpenAPI` documents, each ecosystem's section of this design, client authentication) | client listeners, `text/markdown` |
| `/openapi.json` | `OpenAPI` 3.1: on a client listener the host's caches in summary (each cache a tag, with the paths its ecosystem's clients ask for below its prefix, path parameters declared, credentials as `basic` or `bearer` security where needed), and the documents themselves; on the admin listener the admin API (every endpoint, its parameters, its answers and their schemas) | both |
| `/openapi` | the same document as one HTML page, rendered here from the document: no script, no stylesheet, font or anything else from elsewhere, so it works on an internal network; `Content-Security-Policy: default-src 'none'` says so to the browser | both |

```toml
[docs]
llms_txt = true    # /llms.txt on the client listeners
openapi = true     # /openapi.json and /openapi, on the client listeners and the admin listener
```

**From the protocols.** Each protocol describes itself (`Protocol::describe(base)`: a title, the
anchor of its section here, its clients' settings, its clients' credential settings, its paths),
and the core assembles the documents, so a new ecosystem documents itself with the rest of its
crate. A protocol may read its configuration (the OCI cache names its registries, apt, RPM and
apk their trees, a generic HTTP cache its preset and its paths), and names an upstream only where
a client's setting rewrites the upstream's own URL (git's `insteadOf`, a generic HTTP cache's
`<cache>/<path>` in place of `<upstream>/<path>`): an upstream the client already uses, never a
credential (no upstream URL may hold one). README.md's client table and this design's settings
sections stay the source of truth for the wording: `every_setting_reads_as_the_readme_and_the_design_word_it`
(`crates/cachedaddy/tests/docs.rs`) builds every protocol from a sample configuration placed
where the examples here put it, and fails if any part of a setting other than the cache's URL and
a `<placeholder>` is in neither file, or if a protocol describes no client, no path or a section
that does not exist.

**Where, and who sees what.** On a client listener, the documents answer a `GET` or `HEAD` of
their path on any host a cache on that listener names, and describe only that listener's caches
(*Caches per listener*), unless a cache on that host answers the path itself: the
core asks the cache's protocol to classify a plain `GET` of it, and a cache that would serve it
keeps it: an npm cache at a host's root (`openapi` and `llms.txt` are package names), a TUF
cache at a host's root for `/openapi.json` (a role's metadata by its plain name), and a generic
HTTP cache whose `paths` take them; such a host has no documents at those paths
unless the cache moves below a prefix. Every other protocol refuses the three paths wherever it sits
(OCI's are below `/v2/`), which `a_cache_keeps_the_paths_its_protocol_serves` checks for
every protocol at a host's root. Each document shows the caches the request may use, decided as the caches
themselves decide (*A request, end to end*, step 3):

- the listener's allowlist first, then each cache's: a cache the address may not use is left
  out, and an address no cache on the host takes gets 403;
- a cache without `auth` is shown;
- without a credential, a cache with `auth` is shown when the address is in its
  `anonymous_from` ("none needed from your address"); otherwise it is left out, the document
  says that more caches need credentials, and if no cache is left, the request gets 401 with a
  `Basic` challenge (realm `cachedaddy`), so `curl -u` and browsers answer it;
- with a credential, each scheme of the host's caches is asked once; a cache any of its schemes
  allows is shown, with its clients' credential settings (`ci` standing for the user, `$TOKEN`
  for the token). A credential no scheme allows is refused with 401 and counted against the
  address like a cache's refusal (`auth_failures`, 429 past it), even where open caches would
  show: a credential sent is meant, as on a cache; one no scheme can judge now is 503.

So a host whose caches all need credentials needs them for its documents too, and a host
that mixes open and private caches shows each requester what it may use. A reduced document for
everyone was the alternative; it would either name private caches to anyone (their names,
prefixes and ecosystems) or describe nothing useful, and it would teach clients no more than the
401 does. Nothing secret is ever written: no credential, scheme name, principal, address prefix
(`anonymous_from` and `allow` are never named) or upstream credential, and on a client listener
no software version (the documents' `info.version` is the document format's, `1`). Answers carry
`Cache-Control: private, no-cache` and `Vary: Authorization`, since they depend on who asks. The
URLs are the request's own scheme and authority (as `base_url`, behind a trusted proxy the
forwarded ones), and a cache's other `hosts` are shown on the same port.

On the admin listener, `/openapi.json` and `/openapi` sit with `/metrics` behind `[admin] allow`
and, when set, `[admin] auth` (the probes stay open); the admin document says whether `auth`
guards it. `[docs] openapi` applies to the client listeners on a reload and to the admin listener
on a restart, as `[admin]` does.

**Kept in step with the code.** The admin listener answers from one table of its routes
(`admin::ROUTES`: path, method, whether `auth` guards it, its parameters and its answers with the
schema of each), and its `OpenAPI` document is generated from that table; a path not in it is the
listener's 404. The answers' schemas are written beside it (`docs::schema`), the counts' read off
`StatsCounts` itself, and every answer the stats and purge tests get from the real code is checked
against the schema its route documents, strictly (no field missing, none extra, every type):
a field added, renamed or dropped fails a test until the schema follows.
`the_admin_document_follows_the_admin_routes` asks the listener for every path its document
names, by the method it names. The client documents of a sample configuration are golden files
(`crates/cachedaddy/tests/golden/`: `llms.txt`, `openapi.json`, `admin-openapi.json`), compared
by `the_documents_of_a_sample_configuration_match_their_golden_files` and rewritten with
`CACHEDADDY_BLESS=1`; `mise run lint:openapi` (in the gate) validates both `OpenAPI` files with
vacuum (pinned in `mise.toml`), errors failing, the `OpenAPI` 3.1 schema among its rules.

**Why built here, not derived.** A derive-based generator (utoipa 5.5) was measured on a probe
crate on the development machine (2026-12-01): its proc macro and runtime crates (utoipa,
utoipa-gen; syn, indexmap and serde already in the build) took a two-job debug build from 4.8 s
to 10.9 s and the probe's code from 0.48 MB to 1.21 MB of text (debug), and `cargo audit` passed
on it. It would describe only the admin API: the client document is built from the configuration
at run time, which no derive sees, and the stats answers are assembled as JSON values, so deriving
their schemas would first mean rewriting them as types. Building the document from the route
table and the counts' type, with the strict schema check over real answers, keeps spec and code
in step without a dependency. Revisit if the admin API grows to many typed endpoints.

**Size.** For the sample configuration (eight caches on `cache.example.org`), `llms.txt` is
about 5 KB, the client `openapi.json` about 55 KB, the admin one about 33 KB.

## Configuration

TOML, one file, with environment overrides for secrets and containers. `cachedaddy check-config
--config <path>` validates it and prints it resolved: defaults filled in, overrides applied,
secrets as `"<redacted>"` (or `"<redacted, read from /path>"`, see *Secrets from files*).

| Section | Keys |
|---|---|
| `[log]` | `format`: `json` (default) or `pretty`, overridden by `serve --log-format`; `level`: a mode, `debug`, `info` (default), `warning` (or `warn`) or `error` (`trace` too, for developers), or as an advanced use `tracing` filter directives (`info,cachedaddy::fetch=debug`); overridden by `serve --log-level`, applied by a reload, and changed for a while by `POST /log-level` (see *Log levels*); `access` (default `true`): whether stdout gets the access lines the level shows: every one at `info` and `debug`, the failed and refused (4xx) requests' at `warning`, the failed ones' at `error` (see *Log levels*; exporters choose theirs with their own `level` and `access`) |
| `[limits]` | `memory`: the memory cap (default `1GiB`); `max_size`: the global storage budget (optional) |
| `[admin]` | `address` (default `127.0.0.1:9464`, local only); `allow`; `auth` (`[[auth]]` names: credentials for all but the probes) and `auth_failures` (as a listener's). Serves `/livez`, `/readyz`, `/startupz`, `/metrics`, `/stats`, `/stats/top`, `/openapi.json`, `/openapi`, and with `auth` `POST /purge` and `POST /log-level`; never a client listener's address |
| `[docs]` | `llms_txt` (default `true`): `/llms.txt` on the client listeners; `openapi` (default `true`): `/openapi.json` and `/openapi` on the client listeners and the admin listener. See *Self-description* |
| `[internal]` | Streaming between replicas, off when left out; needs `[coordination] type = "postgres"`, whose `owner` it sets. `address`; `advertise` (`host:port`, an IPv6 address bracketed, or a bare IP address taking `address`'s port; default `address` unless a wildcard or port 0); `secret` (a secret, at least 32 bytes); `rotating_secret` (a secret, accepted, never signed with); `window` (default `30s`, `1s` to `10m`); `allow`; `tls = { cert, key, ca_file, server_name }`, post-quantum only both ways (no setting: both ends are cachedaddy). See *Coalescing*, *Streaming between replicas* |
| `[shutdown]` | `grace`: how long in-flight requests may run after SIGTERM (default `30s`) |
| `[outbound]` | `key_exchange`: what every connection cachedaddy makes offers, `pq-first` (default: X25519MLKEM768, then classical groups, each fallback counted) or `pq-only`; a cache's `fetch.upstreams` may override it per upstream. Restart-only. See *Post-quantum key exchange* |
| `[handover]` | Off when left out; Linux only. `socket`: the control socket, an absolute path of at most 96 bytes; `timeout`: how long each step of a handover may take (default `30s`). Every listener binds with `SO_REUSEPORT`; `serve --handover` takes over from the process serving there. See *Shutdown, restart and health* |
| `[[listener]]` | `name`: what caches' `listeners` call it, unique (default: its `address` as written back, `0.0.0.0:80`, `[::]:443`); `address` (`[::]` takes both families); `ipv6_only` (default `false`: IPv6 alone on an IPv6 address, see *IPv6*); `allow` and `trusted_proxies`: address prefixes; `forwarded_headers`: the family the trusted proxies set, `x-forwarded` (default) or `forwarded`, the other ignored; `tls = { cert, key }`: PEM files, or `tls = { certificate = "<name>" }`: a `[[certificate]]` ACME keeps; plain HTTP without; `tls.key_exchange`: `pq-only` (default: clients must offer X25519MLKEM768, over TLS 1.3) or `pq-first` (classical groups and TLS 1.2 accepted too, see *Post-quantum key exchange*). `max_connections` (default 1024), `max_header_size` (default `64KiB`, 1 KiB to 1 MiB), `header_timeout` (default `30s`), `body_timeout` (default `60s`), `idle_timeout` (default `2m`); `auth_failures = { max, per }`: refused client credentials per address (default 10 per `1m`, see *Client authentication*) |
| `[spool]` | `path`: a directory on local disk for bodies in flight (default `/var/lib/cachedaddy/spool`) |
| `[touches]` | `interval`: how often last-used times are written (default `60s`) |
| `[stats]` | `interval`: how often counts are flushed to the metadata store (default `60s`, at least `1s`); `hourly_retention` (default `7d`), `daily_retention` (default `90d`); `max_groups`: groups counted on their own per cache and bucket (default `1000`, the rest `~other`); `clients`: named address prefixes, `{ ci = ["10.1.0.0/16"] }`; `bucket`: an hour's length (default `1h`; shorter only for tests). See *Stats history* |
| `[min_age]` | `age` (none) and `mode` (`enforce` or `report`): the minimum release age of every cache whose protocol supports one and that sets none of its own (see *Minimum release age*) |
| `[eviction]` | `interval`: how often the evictor runs (default `5m`, at least `1s`); `low_water`: the percentage of a size limit usage is brought down to once past it (default `95`, 1 to 100); `orphan_grace`: how long an unreferenced blob is kept before it is deleted while the blob store has room (default `10m`); `orphan_grace_min`: the shortest it gets short of room (default `1m`, at least `1s`; an `orphan_grace` shorter than it is the floor instead; a single node, redb on a filesystem, has no floor and deletes orphans of any age short of room); with replicas the floor also sets when a read is leased (after half of it) and how long the hot index serves an entry before reading the store again (a quarter, at most a minute), so keep it well above a coordinator round trip and the replicas' clock skew; `free_space_low`: below this much room in the blob store, orphans go early, oldest first, down to `orphan_grace_min` (default `"10%"` of the store's size, 0 to 50, or a size such as `"20GiB"`; `"0%"` turns it off, a full disk still sweeps early); `capacity`: how much the blob store may hold, orphans included, for a store that cannot report its room (S3) or to keep a filesystem store off part of its disk (default none; more than 0, and more than a `free_space_low` given as a size). See *Eviction*, *Short of room* and *Sizing the disk*. The limits are `[limits] max_size` and each cache's `max_size` and `max_idle` |
| `[[cache]]` | `name`; `type`: the protocol plugin; `hosts`: at least one, the rest aliases; `path_prefix` (default `/`); `listeners`: the `[[listener]]` names it answers on (default every listener; see *Caches per listener*); `allow`; `max_size`; `max_idle`; `max_request_body` (default `1MiB`); `fetch`, a table: `connect_timeout` (`10s`), `response_timeout` (`30s`), `read_timeout` (`60s`), `max_redirects` (`5`, at most 20), `redirect_hosts` (none), `redirect_private` (none: address prefixes a redirect or token realm on another host may reach although not public, see *The fetcher*), `nat64_prefixes` (none: the network's NAT64 prefixes besides `64:ff9b::/96`, see *IPv6*), `negative_ttl` (the protocol's), `stale_if_error` (`1d`), `revalidate_timeout` (none: wait for every revalidation), `rate_limit_hold` (`1m`: a 429 without `Retry-After` or reset), `max_hold` (`1h`; `0ms` turns holds on upstreams off), `budget_wait` (`2s`: the longest a request waits for room in its upstream's request budget), `user_agent_suffix` (none: appended to the `User-Agent`, see *Hygiene*), `headers` (upstream credentials, secrets), `trace_context` (`false`: send `traceparent` to the upstream's own origin, see *Exporters*), `parts` (`4`, from 1 to 16: connections per object fetched in parts), `part_size` (`16MiB`, at least `1MiB`), `parts_above` (`64MiB`; see *The fetcher*, *Parts*), `upstreams` (none: timeouts, key exchange and a request budget per upstream URL prefix, each of `connect_timeout`, `response_timeout`, `read_timeout`, the rest the table's, `key_exchange`, else `[outbound]`'s, and `budget`, a table of `requests` with `window` (1 s to 7 d) and `concurrent`, replacing the protocol's, see *Upstreams that ask the cache to slow down*; see *The fetcher*, *Upstream client*, *Post-quantum key exchange*); `job_token`, a table: the cache's job-token validator, `type` and its keys (see below); `auth`: the `[[auth]]` schemes whose principals may use it (none: anonymous); `anonymous_from`: address prefixes admitted without a credential on a cache with `auth` (none; see *Client authentication*); `min_age`, a table: `age`, `mode`, `exempt`, `packages`, each falling back to `[min_age]` (see *Minimum release age*); `deny`: versions never served, `<package>@<version>` or `<package>@*`, and `deny_file`: a file of more, one a line, read again on every reload (see *Version denylist*). Every other key is the plugin's |
| `[cache.job_token]`, `type = "github"` | the Actions cache's job-token validator (`cachedaddy-auth-github`): `issuer` (`https://token.actions.githubusercontent.com`, which a runtime token's `iss` must equal exactly); `jwks_url` (none: the issuer's discovery document names it); `jwks_file` (none: a pinned key set for a site without internet access, never fetched, valid until the issuer rotates its keys); `leeway` (`60s`, the clock skew allowed on `exp` and `nbf`); `refresh` (`1h`); `cooldown` (`30s`, the least time between fetches for tokens naming unknown keys); `timeout` (`10s`); `audience` (none: `aud` must be a results-service `vso:` audience; set, exactly this); `repository_owner_ids` and `repository_ids` (numeric ids, as numbers or strings; one of them required unless the cache is reachable only from private prefixes, see *Job tokens*) |
| `[blob]`, `[metadata]` | `type`, then the plugin's keys. Both required. `type = "fs"`: `path`. `type = "s3"`: see *Blob store*, *S3*. `type = "redb"`: `path`; `cache_size` (default `64MiB`). `type = "postgres"`: `url` (a secret) or `host`, `hostaddr`, `port`, `user`, `password` (a secret), `database`, each else from libpq's `PG*` variables; `schema` (default `cachedaddy`); `tls` (`verify-full`, `verify-ca`, `require`, `disable`; default `verify-full`); `ca_file`; `pool` (`max_connections` 16, `min_connections` 0, `acquire_timeout` `10s`, `idle_timeout` `10m`, `max_lifetime` `30m`, `statement_timeout` `30s`): see *Metadata store* |
| `[coordination]` | `type`: `in-process` (the default when the section is left out; no keys) or `postgres`: `lease` (default `30s`, at least `1s`), `owner` (what other replicas are told holds a lease; default the host name and process id; with `[internal]`, set from it and refused here), and the connection keys of `[metadata] type = "postgres"`: see *Coalescing* |
| `[[exporter]]` | `name` (default: the `type`); `type`; `queue_size` (default 2048, per signal), `batch_size` (512), `batch_interval` (`5s`), `timeout` (`10s`, per push), `ca_file` (PEM certificates trusted besides the Mozilla roots); for an exporter taking logs, `access`: the access lines it ships, `errors` (default: failed requests only; a 4xx is not a failure), `all` or `none`, `access_sample` (default `1.0`: with `all`, the share of requests by trace id; failures always go) and `access_slow` (none: a request taking at least this long counts as failed); then the plugin's keys (see *Exporters*) |
| `[[auth]]` | `name` (default: the `type`); `type`; then the plugin's keys. `type = "static"`: `principals`, each `name` and one or both of a token (`token` or `token_sha256`, secrets) and `password_hash` (a secret). `type = "jwt"`: `issuer` and `audience` (required); `jwks_url` or `jwks_file` (none: discovery); `algorithms` (`["RS256"]`; asymmetric only); `principal_claim` (`sub`); `require` (none: a table of claim to value, or list of values any of which will do); `leeway` (`60s`); `refresh` (`1h`); `cooldown` (`10s`); `timeout` (`10s`). See *Client authentication* |
| `[acme]` | Required by any `[[certificate]]`. `directory`: the CA's directory URL, `https://` (default Let's Encrypt's staging, `https://acme-staging-v02.api.letsencrypt.org/directory`); `accept_terms`: must be `true`; `contact`: URLs (`mailto:ops@example.org`); `ca_file`: PEM roots trusted for the CA's own HTTPS besides Mozilla's; `resolvers`: `address:port` recursive resolvers for CNAMEs, zones and nameservers (default `/etc/resolv.conf`'s); `nameservers`: `address:port` servers that must all serve a challenge record (default every NS of its zone, port 53); `propagation_timeout` (default `2m`, at least `1s`); `follow_cname` (default `true`) |
| `[[certificate]]` | `name`; `names`: DNS names, the first the subject, `*.example.org` for a wildcard (IDNs as punycode); `dns`: the `[[dns]]` provider answering its challenges; `profile`: the CA's certificate profile (Let's Encrypt's `classic`, `tlsserver`, `shortlived`; default the CA's) |
| `[[dns]]` | `name` (default: the `type`); `type`; then the plugin's keys. `type = "rfc2136"`: `server` (`host:port`, the zone's primary); `zone` (default: found from the SOA); `tsig_key`, `tsig_algorithm` (`hmac-sha256` default, `hmac-sha384`, `hmac-sha512`), `tsig_secret` (base64, a secret); or `unsigned = true` instead of a key; `ttl` (default `60`); `timeout` (default `10s`). `type = "cloudflare"`: `api_token` (a secret: `Zone:DNS:Edit` on the zone, and `Zone:Zone:Read` without `zone_id`); `zone_id` (default: looked up by name, the zone the core found first); `ttl` (default `60`; 60 at least, or 1 for automatic); `timeout` (default `10s`); `endpoint` (default Cloudflare's API, for a test double or proxy). `type = "acme-dns"`: `server` (the acme-dns API); `accounts`, each as `/register` answered it: `fulldomain`, `subdomain`, `username`, `password` (a secret); `timeout` (default `10s`). `type = "route53"`: `hosted_zone_id` (default: found by name, the zone the core found first); `access_key_id`, `secret_access_key`, `session_token` (secrets; else `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, else the shared credentials file's `profile`, `AWS_PROFILE` or `default`); `ttl` (default `60`); `timeout` (default `10s`); `propagation_timeout` (default `2m`, until `INSYNC`); `region` (default `us-east-1`, the signing region); `endpoint` (default Route 53's API) |

Sizes are bytes or a whole number with a unit (`B`, `KiB` to `TiB`, `KB` to `TB`); durations a
whole number with `ms`, `s`, `m`, `h` or `d`. Names are 1 to 63 of `a-z`, `0-9` and `-`, starting
with a letter. Unknown keys are errors, in the core's sections and (by each plugin's choice) in
its settings.

**Environment overrides:** `CACHEDADDY_` plus the key path, `__` between levels:
`CACHEDADDY_LOG__LEVEL=debug`. After an array of tables the next segment picks an element by
index or by name (an unnamed exporter's `type`), `_` standing for `-`:
`CACHEDADDY_CACHE__PYPI_TORCH__TOKEN`. The value is read as one TOML value, or as a string if it
is not one; where the file has a string at that key it is always a string, so a numeric token
stays text.

**Secrets from files.** Every secret setting `<key>` (a `fetch.headers` value, an S3 key, a
registry's `password`, PostgreSQL's `password` or `url` in `[metadata]` and `[coordination]`, a
TSIG `tsig_secret`, a plugin's token) may instead be given as `<key>_file = "/path"`, an
absolute path; setting both is an error. The file is read at startup and on every reload, one
trailing newline (`\n` or `\r\n`) is trimmed, and it is refused, naming the key, the path and its
mode, if other users may read or write it (any of the mode's `0o006` bits) or if it is empty.
Only a secret takes a value from a file (`upstream_file` is an error). `check-config` prints such
a secret as `"<redacted, read from /path>"`, never its value. A reload that finds a restart-only
section's file changed names that section, as it does for a changed secret in the file. This is
how secrets reach the server without being in the configuration file or the environment:

- **systemd credentials:** `LoadCredential=dockerhub:/etc/cachedaddy/dockerhub-token` in the
  unit (or `LoadCredentialEncrypted=`, or a credential from `/etc/credstore`), then
  `password_file = "/run/credentials/cachedaddy.service/dockerhub"`. systemd copies the file into
  `$CREDENTIALS_DIRECTORY`, `/run/credentials/<unit>` for a system service, a read-only directory
  only the unit's `User=` (and root) can open, each file owned by root and readable by `User=`
  through an ACL (`stat` shows `0440`: the group bits are the ACL's mask; systemd 259 on the test
  VMs); the source file need be readable by the service manager alone. `systemd-creds` makes
  encrypted ones. The path must be written out (the configuration does not expand
  `$CREDENTIALS_DIRECTORY`), or set in the unit with `%d`, which names the directory: see
  *Secrets managers*.
- **Kubernetes:** a Secret mounted as a volume, with `defaultMode: 0400` (or `0440` with the
  pod's `fsGroup`); the default, `0644`, is refused. Each key is a file under the mount path.
- **Docker:** Compose and swarm secrets appear under `/run/secrets/<name>`, mode `0444` unless
  set, which is refused: give the secret `mode: 0400` (with `uid`), or for a secret from a host
  file, which Compose bind-mounts keeping its mode and owner, make that file `0400` or `0440` and
  readable by the container's user.

It is also the way to give a secret that no environment override can reach: a registry named
with dots, as OCI's are, is a key the override's `__` segments cannot spell
(`CACHEDADDY_CACHE__OCI__REGISTRIES__DOCKER_IO__PASSWORD` names `docker_io`), so its password goes
in `password_file`, in the configuration file, and the token in the file it names.

**Validated in full before use:** every section is checked and every problem reported, named by
its key (`cache.npm.max_size`, `listener[0].tls`, `listener.https.tls` for a named one,
`cache.npm.type` for a type this build lacks, with the types it has) or by the variable that
caused it. What is allowed but probably unwise is a warning, named the same way: `check-config`
prints warnings to standard error (the configuration stays on standard output), and `serve`
logs them at startup and on every reload.

**Reload on SIGHUP**, without restarting the process; a bad reload is rejected and the old
configuration keeps running. Loading has no side effects, so a reload is a second load beside the
running configuration. A valid one is then prepared in full (the caches' protocol instances
built, certificates read, new listener addresses bound); if any step fails nothing changes.
Then it is applied at once: the route table is swapped whole, so each request is routed by the
old table or the new one, never a mix (the caches' `listeners` with it, on open connections
too); a listener whose `address` is unchanged keeps its socket
and open connections and applies its new settings (allowlists, trusted proxies, TLS files,
header size, timeouts) to connections it accepts from then on; new addresses start serving;
removed ones stop accepting and drain within the grace period in the background; the new
`shutdown.grace` applies; the caches' `max_size` and `max_idle` apply to the evictor's next pass
(a size limit's hysteresis starts afresh); a changed `[log] level` applies at once (unless
`serve --log-level` set it), ending a temporary level `POST /log-level` set, and is logged at warn.
A reload cannot change, and logs as needing a
restart: a kept listener's `max_connections`, `[admin]`, `[internal]`, `[log]`'s `format` and `access`, `[limits]`, `[spool]`,
`[touches]`, `[eviction]`, `[stats]`, `[blob]`, `[metadata]`, `[coordination]` and the exporters. It warns only of those that
differ from the configuration the process started with (the plugin sections compared as written
too, since their printed form hides secrets), naming each.

```toml
[log]
format = "json"

[limits]
memory = "1GiB"
max_size = "500GiB"

[[listener]]
address = "[::]:443"
tls = { cert = "/etc/cachedaddy/cert.pem", key = "/etc/cachedaddy/key.pem" }

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]       # one hostname per cache ...
upstream = "https://registry.npmjs.org/"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["cache.example.org"]
path_prefix = "/pypi"                   # ... or one hostname with path prefixes
upstream = "https://pypi.org/simple/"
max_size = "60GiB"
max_idle = "30d"

[blob]
type = "fs"
path = "/var/lib/cachedaddy/blobs"

[metadata]
type = "redb"
path = "/var/lib/cachedaddy/metadata.redb"
```

### Caches per listener

A cache answers on every `[[listener]]` unless its `listeners` names some. On any other listener
it does not exist: a request there is routed as if the cache were not configured, so it gets the
same 404 as an unknown host (`not found: no cache answers at <host><path>`), never a 403 that
would say the cache is there, and a shorter `path_prefix` on the same host may answer instead.
Hosts and prefixes are matched per listener in that sense; two caches still may not claim one host
and prefix, whatever their listeners. The admin and internal listeners are not `[[listener]]`s
and are unaffected.

A listener is named by its `name`, or else by its address as written back (`0.0.0.0:80`,
`[::]:443`; check-config prints each cache's list, a left-out one filled in with every name).
Internally a cache's list resolves to the listeners' addresses, which is also what keeps a
listener across a reload, so renaming a listener changes nothing for the connections it has open.

Loading refuses a name no listener has (`cache.npm.listeners[1]: no [[listener]] is named
"htps"; there are http, https`), an empty list (no client could reach the cache), and two
listeners with one name. It **warns** when a cache that takes credentials (any `auth`, or the
Actions cache's job tokens) is reachable on a plain-HTTP listener: the credentials would cross the
network unencrypted. A warning rather than an error, because a plain listener is also how
cachedaddy runs behind a TLS-terminating proxy (*Behind a reverse proxy*) and may be what a
trusted network or loopback wants; a plain listener with `trusted_proxies` is taken to be behind
such a proxy and is not warned about.

The shape is a list of names on the cache, as a router names its entry points, rather than a flag
such as `tls_only`: a flag says only "HTTPS", and cannot keep a cache to an internal listener, or
to one plain listener among several; and behind a TLS-terminating proxy every listener is plain,
so the flag would misjudge them. Plain HTTP for apt (apt verifies the archive's signatures
itself, and many apt sources and minimal images are `http://` only) beside HTTPS for everything
else:

```toml
[[listener]]
name = "http"
address = "[::]:80"

[[listener]]
name = "https"
address = "[::]:443"
tls = { cert = "/etc/cachedaddy/cert.pem", key = "/etc/cachedaddy/key.pem" }

[[cache]]
name = "apt"
type = "apt"
hosts = ["apt.cache.example.org"]          # on both: left out is every listener

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org"]
listeners = ["https"]                       # http://npm.cache.example.org/ is a 404
upstream = "https://registry.npmjs.org/"

[[cache]]
name = "actions"
type = "actions"
hosts = ["actions-cache.example.org"]
listeners = ["https"]                       # job tokens never cross port 80
```

`/llms.txt` and the OpenAPI documents (*Self-description*) follow the same rule: a listener's
documents describe only its caches, so a client reading them on port 80 sees only apt, and a host
whose caches are all on other listeners has no documents there (the same 404).

### Secrets managers

cachedaddy has no secrets-manager plugins, by design. A secrets manager hands a process its
secrets in one of two ways, and cachedaddy takes both: as environment variables, read as
`CACHEDADDY_*` overrides (*Environment overrides*), or as files, read by `<key>_file` (*Secrets
from files*). So OpenBao, Vault, Infisical, prick, systemd, Kubernetes and the rest need no code
in cachedaddy; what follows is their configuration, not cachedaddy's.

- **Environment variables** are the least setup. They are fixed for the life of the process
  (`/proc/<pid>/environ` shows them to root and the same user), so a new value takes a restart,
  which a manager's runner may do itself (OpenBao Agent's exec mode does).
- **Files** are re-read on every reload (SIGHUP), so a rotated `fetch.headers` value or plugin
  token takes effect without a restart; a restart-only section's secret (`[blob]`, `[metadata]`,
  `[coordination]`) still takes one.
- **Spelling a variable.** The name is the key path: `fetch.headers.authorization` of the cache
  named `origin` is `CACHEDADDY_CACHE__ORIGIN__FETCH__HEADERS__AUTHORIZATION`, and a `<key>_file`
  works the same way (`..._AUTHORIZATION_FILE=/path`). A header name with a `-` cannot be spelled
  as a segment (`PRIVATE_TOKEN` names `private_token`), so give the whole table as one TOML
  value: `CACHEDADDY_CACHE__ORIGIN__FETCH__HEADERS={ "private-token" = "..." }`. A value that
  reads as a TOML number or boolean is taken as one unless the file has a string at that key, so
  a token of digits alone needs a placeholder string in the file, or a file.

Every example below ran on the test VMs (Ubuntu 26.04, systemd 259) except Kubernetes, which says
what was checked instead. Each run gave the cache named `origin` (`type = "http"`) an upstream
credential, `fetch.headers.authorization`, and a fake upstream logged the `Authorization` header
the cache sent it: the value from the manager. Where an example also gives S3 keys, the cache
stored its blobs in RustFS with them. The examples use the usual install paths and
`cachedaddy.service`; the runs used their own names and the managers' development servers, as
each says. A unit that runs cachedaddy as its main process takes `Type=notify-reload` (systemd
253 or later; `Type=notify` with `ExecReload=/bin/kill -HUP $MAINPID` before that): systemd counts
it started once it serves, sends the reload's SIGHUP itself, and `systemctl reload` returns once
the reload is applied (*Shutdown, restart and health*, systemd readiness).

**prick** (`prk run`). prick stores the secret under the override's name; `prk run` puts the
environment's secrets in the command's environment and `exec`s it, so cachedaddy is the unit's
main process and gets reload and stop signals directly, and its readiness reaches systemd (prk
keeps `NOTIFY_SOCKET` in the environment). The service token's secret is a systemd credential, so
it is in neither the unit nor the environment (`%d` is the unit's credentials directory):

```sh
printf 'Bearer ...' | prk secrets set CACHEDADDY_CACHE__ORIGIN__FETCH__HEADERS__AUTHORIZATION \
  --stdin -P cachedaddy -E production
```

```ini
[Service]
Type=notify-reload
User=cachedaddy
Environment=MALLOC_ARENA_MAX=2
Environment=PRK_API_URL=https://secrets.example.org PRK_PROJECT=cachedaddy PRK_ENV=production
Environment=PRK_ACCESS_CLIENT_ID=<the service token's client id>
LoadCredential=prick-secret:/etc/cachedaddy/prick-client-secret
ExecStart=/usr/local/bin/prk run --no-input --access-client-secret-file %d/prick-secret -- /usr/local/bin/cachedaddy serve --config /etc/cachedaddy/config.toml
```

Run with prk 2026.1119.0 against prick's own local server (`mise run demo` in prick's
repository at that release): `systemctl start` returned with the listeners serving, the main
process was cachedaddy, the upstream got the header, and `systemctl reload` returned once the
reload was applied, the process id unchanged. That server is not a deployed Worker: its harness
stands where Cloudflare Access would and signs every request in, so the service token itself was
not checked.

**Infisical** (`infisical run`). A machine identity with Universal Auth logs in, and
`infisical run` starts cachedaddy with the environment's secrets. It stays the parent process
and passes SIGHUP and SIGTERM on to cachedaddy (both checked), so `ExecReload` works as usual. Its
access token is in cachedaddy's environment too (`INFISICAL_TOKEN`); the client secret is not:

```ini
[Service]
User=cachedaddy
Environment=MALLOC_ARENA_MAX=2
Environment=INFISICAL_DOMAIN=https://infisical.example.org INFISICAL_DISABLE_TELEMETRY=1
Environment=INFISICAL_PROJECT_ID=<project id>
Environment=INFISICAL_UNIVERSAL_AUTH_CLIENT_ID=<the identity's client id>
LoadCredential=infisical-client-secret:/etc/cachedaddy/infisical-client-secret
ExecStart=/bin/sh -c 'INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET=$(cat "$CREDENTIALS_DIRECTORY/infisical-client-secret") && export INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET && INFISICAL_TOKEN=$(/usr/local/bin/infisical login --method=universal-auth --silent --plain) && export INFISICAL_TOKEN && unset INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET && exec /usr/local/bin/infisical run --silent --env=prod -- /usr/local/bin/cachedaddy serve --config /etc/cachedaddy/config.toml'
ExecReload=/bin/kill -HUP $MAINPID
```

Run with Infisical CLI 0.45.8 against a self-hosted Infisical v0.167.10 (its container with
PostgreSQL and Redis, set up with `infisical bootstrap`), the identity holding the project's
viewer role. Not run again with readiness: `infisical run` is cachedaddy's parent, so
`Type=notify-reload` would need `NotifyAccess=all`, and whether `infisical run` passes
`NOTIFY_SOCKET` on, or says `READY=1` itself, is unchecked; the unit above keeps the default
type, with its reload race (see *Shutdown, restart and health*).

**OpenBao Agent, exec mode.** The agent logs in (AppRole here), renders each `env_template`
into an environment variable and runs cachedaddy as its child; when a secret changes it restarts
the child with the new value. Vault Agent takes the same configuration.

```hcl
# /etc/cachedaddy/bao-agent.hcl
vault {
  address = "https://bao.example.org:8200"
}

auto_auth {
  method "approle" {
    config = {
      role_id_file_path                   = "/run/credentials/cachedaddy.service/role-id"
      secret_id_file_path                 = "/run/credentials/cachedaddy.service/secret-id"
      remove_secret_id_file_after_reading = false
    }
  }
}

env_template "CACHEDADDY_CACHE__ORIGIN__FETCH__HEADERS__AUTHORIZATION" {
  contents             = "{{ with secret \"secret/data/cachedaddy\" }}{{ .Data.data.authorization }}{{ end }}"
  error_on_missing_key = true
}

exec {
  command                   = ["/usr/local/bin/cachedaddy", "serve", "--config", "/etc/cachedaddy/config.toml"]
  restart_on_secret_changes = "always"
  restart_stop_signal       = "SIGTERM"
}
```

```ini
[Service]
# Not Type=notify or notify-reload: the agent is the main process (see below).
Type=exec
User=cachedaddy
# The agent passes its environment on to cachedaddy, its child.
Environment=MALLOC_ARENA_MAX=2
LoadCredential=role-id:/etc/cachedaddy/bao-role-id
LoadCredential=secret-id:/etc/cachedaddy/bao-secret-id
ExecStart=/usr/local/bin/bao agent -config=/etc/cachedaddy/bao-agent.hcl
KillMode=mixed
# SIGHUP to the agent reloads the agent; send cachedaddy its own.
ExecReload=/usr/bin/pkill -HUP --parent $MAINPID -x cachedaddy
```

The agent re-reads a KV secret every `template_config { static_secret_render_interval }`
(default 5 minutes). Run with OpenBao 2.7.2 against `bao server -dev`, the render interval set to
10 s (5 s in a second run, with this unit): a changed secret restarted cachedaddy with the new
header within it; `systemctl reload` reloaded cachedaddy, and `systemctl stop` drained it.

This unit cannot use cachedaddy's readiness. The agent, not cachedaddy, is the main process, and
it says `READY=1` itself as soon as it starts, before it has rendered the secret and started
cachedaddy (about 2 s later in the runs), so `Type=notify` counts the service started before
cachedaddy runs. `NotifyAccess=all` lets cachedaddy's own messages through, but then a secret
change ends the whole service: the agent stops cachedaddy to restart it, cachedaddy says
`STOPPING=1` as its drain starts, and systemd stops the unit ("Service must stop after
STOPPING=1 notification"; seen with both `Type=notify` and `Type=notify-reload`, systemd 259).
`Type=notify-reload` fails besides: its SIGHUP goes to the agent, which does not pass it on, so
the reload times out. Under `Type=exec` systemd sets no `NOTIFY_SOCKET`, so cachedaddy says
nothing.

**OpenBao Agent, template mode.** The agent runs as its own service and writes each secret to a
file, which `<key>_file` names; cachedaddy waits for the files, and a rotated header is applied
by a reload, not a restart. The agent runs as root to give the files to cachedaddy's user and to
reload it.

```hcl
# /etc/cachedaddy/bao-agent.hcl (vault and auto_auth as above, with the credentials of
# cachedaddy-bao-agent.service)
template {
  contents             = "{{ with secret \"secret/data/cachedaddy\" }}{{ .Data.data.authorization }}{{ end }}"
  destination          = "/run/cachedaddy/authorization"
  user                 = "cachedaddy"
  perms                = "0400"
  error_on_missing_key = true
  exec {
    command = ["systemctl", "try-reload-or-restart", "cachedaddy.service"]
  }
}

# The S3 keys: [blob] is restart-only, so a new key takes effect on the next restart.
template {
  contents             = "{{ with secret \"secret/data/cachedaddy\" }}{{ .Data.data.s3_access_key_id }}{{ end }}"
  destination          = "/run/cachedaddy/s3-access-key-id"
  user                 = "cachedaddy"
  perms                = "0400"
  error_on_missing_key = true
}

template {
  contents             = "{{ with secret \"secret/data/cachedaddy\" }}{{ .Data.data.s3_secret_access_key }}{{ end }}"
  destination          = "/run/cachedaddy/s3-secret-access-key"
  user                 = "cachedaddy"
  perms                = "0400"
  error_on_missing_key = true
}
```

```ini
# /etc/systemd/system/cachedaddy-bao-agent.service
[Service]
RuntimeDirectory=cachedaddy
LoadCredential=role-id:/etc/cachedaddy/bao-role-id
LoadCredential=secret-id:/etc/cachedaddy/bao-secret-id
ExecStart=/usr/local/bin/bao agent -config=/etc/cachedaddy/bao-agent.hcl
Restart=on-failure

# /etc/systemd/system/cachedaddy.service
[Unit]
Wants=cachedaddy-bao-agent.service
After=cachedaddy-bao-agent.service

[Service]
# Started once cachedaddy serves, and reloads held back until then: see below.
Type=notify-reload
User=cachedaddy
Environment=MALLOC_ARENA_MAX=2
# The agent renders its templates after it starts; wait for the last one.
ExecStartPre=/bin/sh -c 'until [ -s /run/cachedaddy/s3-secret-access-key ]; do sleep 1; done'
TimeoutStartSec=60
ExecStart=/usr/local/bin/cachedaddy serve --config /etc/cachedaddy/config.toml
Restart=on-failure
```

```toml
[[cache]]
name = "origin"
# ...
fetch = { headers = { authorization_file = "/run/cachedaddy/authorization" } }

[blob]
type = "s3"
# ...
access_key_id_file = "/run/cachedaddy/s3-access-key-id"
secret_access_key_file = "/run/cachedaddy/s3-secret-access-key"
```

The server waits for the files because it reads them as it starts, and the agent writes them
only once it is running. The agent runs a template's `exec` on its first render too, while
cachedaddy may still be waiting for the files or starting: `try-reload-or-restart` does nothing
while the service is stopped, is merged into the start while it starts (the start reads the
files anyway), and reloads it once it is running (it never restarts cachedaddy, which has a
reload). A plain `systemctl reload` would fail while the service is stopped.
`Type=notify-reload` matters here: with the default `Type=simple` (or `Type=exec`) the service
counts as running as soon as systemd has forked (or executed) its process, so a reload queued
behind the start is sent at once, before cachedaddy catches SIGHUP, which ends it, and systemd
takes an end by SIGHUP for a clean exit, so `Restart=on-failure` does not start it again. On the
test VMs, with a 20 ms `ExecStartPre=` and a reload sent 0 to 40 ms after
`systemctl start --no-block`, that stopped the service in 5 of 100 starts with `Type=simple`
(14 of 100 in an earlier run) and in none of 250 with `Type=notify-reload`, where no SIGHUP
reached cachedaddy before it was serving. With `Type=notify-reload` one gap is left: a rotation
rendered after cachedaddy read the files and before it serves has its reload merged into the
start, so it applies with the next reload. Run against `bao server -dev` as above, with S3
against RustFS: the cache stored the upstream's body under its SHA-256 in the bucket, and a
changed header was re-rendered and applied by a reload, the process id unchanged. Run again with
`Type=notify-reload`, without S3: 20 cold starts of both units, each on a new metadata store,
each serving as `systemctl start` returned, with the agent's header and none restarted; a
rotation applied by a reload, the process id unchanged; and 100 starts with the agent's command,
`try-reload-or-restart`, sent 0 to 40 ms after the start, none lost.

**systemd credentials.** systemd copies each credential into the unit's credentials directory
when it starts (see *Secrets from files*); `%d` names that directory in the unit, so a `_file`
override need not spell it out. `LoadCredential=` reads a file only root can read,
`LoadCredentialEncrypted=` one `systemd-creds encrypt` made (bound to the host's key, or its TPM),
and `SetCredential=` takes the value written in the unit itself, so it suits only what is not
secret from whoever can read the unit:

```sh
printf %s "$SECRET_ACCESS_KEY" | systemd-creds encrypt --name=s3-secret-access-key - \
  /etc/cachedaddy/s3-secret-access-key.cred
```

```ini
[Service]
Type=notify-reload
User=cachedaddy
Environment=MALLOC_ARENA_MAX=2
LoadCredential=authorization:/etc/cachedaddy/authorization
LoadCredentialEncrypted=s3-secret-access-key:/etc/cachedaddy/s3-secret-access-key.cred
SetCredential=s3-access-key-id:<access key id>
Environment=CACHEDADDY_CACHE__ORIGIN__FETCH__HEADERS__AUTHORIZATION_FILE=%d/authorization
ExecStart=/usr/local/bin/cachedaddy serve --config /etc/cachedaddy/config.toml
```

```toml
[blob]
type = "s3"
# ...
access_key_id_file = "/run/credentials/cachedaddy.service/s3-access-key-id"
secret_access_key_file = "/run/credentials/cachedaddy.service/s3-secret-access-key"
```

Run as written (both the `Environment=` form and `authorization_file` in the configuration): the
header and S3 against RustFS worked. A credential is copied only at start, so after its source
file changed a reload still sent the old header and a restart the new one. Run again with
`Type=notify-reload` (the `Environment=` form, S3 against RustFS): `/startupz` answered 200 as
`systemctl start` returned, the upstream got the header, the blob was stored under its SHA-256,
and `systemctl reload` returned once the reload was applied.

**Kubernetes.** A Secret reaches the pod as an environment variable (`env[].valueFrom.secretKeyRef`
naming the override) or as files in a mounted `secret` volume (`<key>_file`, with
`defaultMode: 0440` and the pod's `fsGroup`, since the default `0644` is refused).
[examples/kubernetes.yaml](examples/kubernetes.yaml) does both: the npm cache's upstream header
from the environment, the S3 keys from files.

```yaml
env:
  - name: CACHEDADDY_CACHE__NPM__FETCH__HEADERS__AUTHORIZATION
    valueFrom:
      secretKeyRef:
        name: cachedaddy
        key: npm-authorization
# ...
volumes:
  - name: secrets
    secret:
      secretName: cachedaddy
      defaultMode: 0440
```

Not run on a cluster (none is available to the tests). `mise run lint:k8s` (kubeconform, in the
gate) checks the manifests against the Kubernetes 1.34 schemas, and on a test VM the
configuration in it passed `check-config` with the Secret's files laid out as the kubelet lays
them out (each key a symlink through `..data` to a file of mode `0440`, owned by root and the
pod's group) and the override set, and was refused with the files at `0644`.

## Shutdown, restart and health

- SIGTERM or SIGINT: readiness goes false, client listeners close their sockets, every open
  connection is asked to finish (hyper's graceful shutdown: HTTP/1 closes after the response in
  flight, HTTP/2 sends GOAWAY). A connection ends only once its client has every byte: hyper shuts
  the write side down as soon as the last bytes are in the socket, and the process could then exit
  with them still in the kernel's send queue, which is lost if the network goes with the process
  (a container's namespace, see *Container image*). So while draining, a connection's close sends
  the FIN, then waits until the kernel holds nothing unacknowledged for it (the client has it all,
  or has gone), or until the queue has not shrunk for the listener's `idle_timeout`; a connection
  with nothing in flight (an idle keep-alive one) closes at once. The count is the socket's
  `tx_queue` in `/proc/net/tcp`, the same number as `SIOCOUTQ` (an `ioctl`, which the workspace's
  ban on unsafe code rules out), read once for all connections waiting at a time; elsewhere than
  Linux, nothing is waited for (the loss is a Linux network namespace's). Reading until the client
  closes, the portable alternative, cannot tell delivered bytes from bytes in flight, so it would
  hold every idle keep-alive connection whose client does not react to the FIN; `SO_LINGER` blocks
  a runtime thread in `close` for a fixed time per socket rather than what is left of the grace,
  and is skipped for sockets the process's exit closes. Then, once no connection is left to start
  one, every fetch still in flight runs to its commit: those whose clients have left, and those
  whose clients have every byte while the blob is put and the entry recorded (`Handler::idle`).
  All of it shares one `shutdown.grace`. Past it, connections still open are cut and fetches still
  running are stopped (`Handler::abort`, logged with their count): each stores nothing, since its
  spool file is already unlinked and closes with it, and a blob put in progress removes its
  temporary file. The admin listener stops last (so probes see the whole drain, `/readyz` 503
  throughout), the evictor stops, touches and stats are flushed after the last commit, then the
  stores close and the process exits (R39).
- Signals during startup. SIGTERM, SIGINT and SIGHUP are caught from the moment the async
  runtime exists, before the configuration is read and long before a store opens; only the
  first instant of the process (before the runtime has started, well under a millisecond) is left
  to a signal's default action, which ends it. Under systemd that instant is longer with the
  default `Type=simple`, which counts the service as started once forked, before it executes, and
  with `Type=exec`, which counts it started once executing: a reload sent then ends the process,
  and systemd takes an end by SIGHUP for a clean exit, so `Restart=on-failure` does not start it
  again. `Type=notify-reload` closes it (see *systemd readiness* below). SIGTERM or SIGINT during
  startup stops the startup
  where it is: what it has opened closes (a store being opened on the blocking pool finishes
  opening and is closed, as the runtime waits for blocking work when it stops), nothing listens
  yet, and the process exits with the normal shutdown code, 0. A SIGHUP during startup is kept
  and applied once started (logged when it arrives), rather than ignored: what it asks to read
  again (`_file` secrets, the configuration) may have changed after the startup read it, as when
  a secrets manager renders a file and reloads the service while it starts.
- systemd readiness (`sd_notify(3)`, written directly: a datagram to `$NOTIFY_SOCKET`, a path or
  `@` and an abstract name; no libsystemd). Without `NOTIFY_SOCKET` nothing is sent; an address
  that is neither (`vsock:`) is logged as a warning and nothing is sent. The variables are left
  set, since cachedaddy starts no child processes.
  - `READY=1` once every listener is bound and serving (when `/startupz` turns 200), with
    `STATUS=serving N caches`. Under `Type=notify` or `Type=notify-reload` systemd counts the
    service started only then: `systemctl start` returns once it serves, units ordered `After=`
    it start once it serves. systemd merges a reload asked for while the service is starting
    into the start, so no SIGHUP is sent then: nothing reaches cachedaddy in the instant before
    it catches signals. The flip side: a file that changes after the startup read it, while the
    start is still running, is picked up by the next reload, not this one.
  - On SIGHUP, `RELOADING=1` with `MONOTONIC_USEC` (`CLOCK_MONOTONIC`, read after the signal
    arrived, so after systemd sent it), then `READY=1` once the reload is applied or rejected.
    This is `Type=notify-reload` (systemd 253 or later), where systemd sends the SIGHUP itself
    and `systemctl reload` returns once cachedaddy says `READY=1`. A rejected reload still ends
    with `READY=1`, as the old configuration keeps serving, so `systemctl reload` succeeds; the
    status says `reload rejected (see the log); the running configuration stays` until the next
    one. Before systemd 253 (Debian 12 and RHEL 9 have 252), `Type=notify` with
    `ExecReload=/bin/kill -HUP $MAINPID` gives the same readiness at start; its `systemctl
    reload` returns once the signal is sent, not once it is applied.
  - `STOPPING=1` when the drain starts (or a startup is stopped), with the signal and grace.
  - `WATCHDOG=1` every half of `WATCHDOG_USEC` when the unit sets `WatchdogSec=` (and
    `WATCHDOG_PID`, if set, is this process), from a task on the runtime: a runtime too wedged to
    run a timer gets the service killed and, with `Restart=on-failure`, started again. Off unless
    the unit asks for it; no example does.
  - Only the main process may notify by default (`NotifyAccess=main`). A supervisor that runs
    cachedaddy as its child is the main process instead; letting the child notify takes
    `NotifyAccess=all`, and is wrong for a supervisor that restarts it, since the child's
    `STOPPING=1` then stops the whole unit. OpenBao Agent's exec mode is such a supervisor and
    keeps `Type=exec` (see *Secrets managers*).
- Binary upgrade: under systemd, sockets come from socket activation (`LISTEN_FDS`, with
  `LISTEN_PID` checked): each passed TCP socket is matched to the listener (or `[admin]`) whose
  configured address it is bound to; a listener with no passed socket binds its own, and a
  passed socket no listener claims is closed with a warning. The new process takes over the
  listening sockets and the old one stops accepting and drains within the grace period, so no
  connection is refused. **But a new connection waits:** `systemctl restart` is stop, then start,
  so while the old process drains nothing accepts, and connections queue in the socket's
  backlog until the new process starts: up to the whole grace period (seen on the test VMs: one
  request waited 30.0 s behind a slow download, with `grace = 30s`). For an upgrade with no wait,
  either keep `shutdown.grace` short (a few seconds: a cut download is retried by the client and
  its fetch, if it finished, is a hit), or use the handover below, where the new process accepts
  while the old one drains. On Kubernetes, rolling updates gated by readiness.
- **Handover** (Linux; for a server run without systemd, by hand or a script): a new process
  takes over from the serving one, and no connection is refused or reset. `[handover] socket`
  turns it on: every listener (clients, `[admin]`, `[internal]`, and those a reload adds) is
  bound with `SO_REUSEPORT`, so another process of the same user can bind the same addresses,
  and the serving process listens on the control socket (mode `0600`: a connection can take its
  metadata store away). A new process started with `serve --handover` (same socket) takes over:
  1. It binds its own control socket beside the path (`<socket>.<pid>`), connects to the path
     and says `release`. With a store one process may hold at a time
     (`MetadataStore::exclusive`: redb, which locks its file), the old process closes it at
     once: new calls are answered without it, streams reading it end, and the store is dropped
     once the calls already running have ended (bounded by `timeout`), which closes the file.
     Until it exits the old process serves without it: a lookup finds nothing, so a request is
     fetched from upstream and streamed to its client but not recorded (the next request fetches
     it again; its blob, if stored, is recorded by the next fetch of the same bytes, or adopted by
     startup reconciliation); every other call fails as unavailable (logged), so in-flight
     downloads still finish streaming to their clients and are not recorded, and touches, stats
     and eviction from then on are lost. With PostgreSQL nothing is closed: the two processes
     share the store and overlap cleanly. Either way it answers `released`.
  2. The new process opens its stores (redb: trying again every 100 ms while the old one's last
     calls still hold the file, up to `timeout`), builds everything, binds with `SO_REUSEPORT`,
     and is ready (`/startupz` 200). It says `drain`; the old process answers `draining`, then
     does what SIGTERM does: readiness drops, it stops accepting at once and closes its listening
     sockets, and drains its connections (`Linger` included) and fetches within `shutdown.grace`,
     then exits 0. Connections the kernel had queued on its listening sockets, not yet accepted,
     move to the new process's sockets only with `net.ipv4.tcp_migrate_req = 1` (Linux 5.14);
     with the default 0 they are reset (seen on the test VMs: 99 of 200 queued connections reset
     with 0, none with 1). **Set it to 1 for no resets**; a process with `[handover]` reads it at
     startup and warns if it is not 1 (or cannot be read).
  3. The new process renames its control socket over the path (`rename(2)`, atomic), so the path
     names the serving process at every instant. The old one stops serving handovers once
     draining, and leaves the path alone after a handover (removing it could race the rename and
     remove the new process's socket: seen on the test VMs); stopped otherwise (SIGTERM), it
     removes the path if it is still its own socket (device and inode).

  **Failures.** If the new process exits or its startup fails before `drain` (a bad
  configuration, a port it cannot bind, SIGTERM), the kernel closes its end of the connection;
  the old process opens its store again (redb: retrying every 100 ms until the new process has
  let it go) and serves on, and its next handover works the same way. The new process's listening
  sockets close as it exits, and their queued connections move to the old process's (with
  `tcp_migrate_req = 1`). **Timeouts:** every step waits at most `[handover] timeout` (default
  `30s`): the new process for `released` and for `draining` (it stops if either is late), the
  old one for `release` after a connection and for `drain` after `released`. An old process kept
  waiting for `drain` says `abort`, closes the connection and opens its store again (retrying
  until the new process has let it go); a new process told `abort` (while starting, or in answer
  to `drain`) stops: during startup at once, once serving by draining, and exits 1. An old process
  that has gone (closed the connection without a word) leaves the new one serving. A process
  started without `--handover` whose control socket answers refuses to start (another serves
  there); a socket left by a killed process (nothing listening) is replaced. `--handover` with no
  process answering is an error. The first upgrade to a build with `[handover]`, or turning it on,
  is a restart: the old process must have bound with `SO_REUSEPORT` too.

  **When to use which.** Under systemd, `Type=notify-reload` stays the way: SIGHUP for a
  configuration change, and for an upgrade a restart (socket activation, a short
  `shutdown.grace`). A handover changes the main process, which systemd tracks (`MAINPID`,
  `NotifyAccess=main`, the stop on the old one's exit), so it is not supported under a unit;
  use it where nothing supervises the process, or a supervisor that does not track its process
  id. Elsewhere than Linux (`SO_REUSEPORT` without the kernel's load balancing or
  `tcp_migrate_req`), `[handover]` is a configuration error: restart instead.
- Startup serves at once: the hot index fills lazily; no storage scan blocks serving (startup
  reconciliation runs in the background, see *Eviction*).
- `/livez`, `/readyz` and `/startupz` on an admin listener (R40). `/startupz` answers 200 once
  every listener is bound; `/readyz` once started and until the drain begins, and while the blob
  store answers its probe (`BlobStore::probe`) within 2 s; each failure is logged with its cause.
  The probe runs on every `/readyz`, so it is a cheap request. The metadata store joins when its
  trait has a probe.

## Deployment

- **Single node, first class:** one VM, a systemd unit, local disk for blobs, redb for metadata,
  TLS built in. This ships and is tested first.
- **Replicas, later:** the same binary as a non-root container, blobs in any S3-compatible store,
  metadata and leases in PostgreSQL, a small scratch volume for spools, probes as above. Envoy is
  one example front: its ring hash and Maglev load balancers are consistent hashing, keyed by a
  route hash policy (header, cookie, connection properties, query parameter or filter state); a
  header key can be regex-rewritten. Envoy Gateway's BackendTrafficPolicy offers consistent hash
  (Maglev) on source IP, headers or cookie. Whether either can hash on the request path is not
  documented (Envoy's header hash looks the name up in the request header map, which also holds
  pseudo-headers, but no doc or test shows `:path`); it is a fact to check on a test VM, not a
  dependency, since the lease makes affinity optional.

### Container image

The `Dockerfile` at the repository's root builds `ghcr.io/yashau/cachedaddy` for amd64 and
arm64; `.github/workflows/image.yml` pushes it, with BuildKit's provenance and SBOM
attestations, on a `v*` tag or by hand, never on a pull request, and signs it with GitHub artifact
attestations.

- **Base: distroless `cc` (Debian 13), the binary linked dynamically against glibc.** The binary
  needs only glibc, libm and libgcc_s: TLS is rustls with `aws-lc-rs` (no OpenSSL), and the only
  C it carries is AWS-LC's and zstd's, compiled in. `cc` adds those to distroless's `base` (CA
  certificates, tzdata, `/etc/passwd` with `nonroot`, 65532), with no shell or package manager.
  The CA bundle matters: the S3 client verifies with the platform's roots
  (`rustls-platform-verifier`), the fetcher and PostgreSQL with the roots built in.
- **Not a static musl build, though one works.** `x86_64-unknown-linux-musl` builds unchanged
  (Alpine's toolchain; tested on a test VM: a static-pie binary, an image of 13 MB compressed on
  distroless `static`, against 22 MB) but it is slower: musl's allocator and memcpy are slower
  under many threads, and cachedaddy is a multi-threaded server moving bodies. Measured on the
  test VMs (oha from one VM, both images on another with 4 cores, hot hits, 15 s each): 64 KiB
  hits at 64 connections 12,100 requests/s with glibc and 6,900 with musl (43% fewer, and more
  CPU per request); 1 MiB hits at 16 connections 1,950 against 1,340; at 64 connections both hit
  the network's limit (about 2.8 GB/s). Making musl fast means bringing an allocator (mimalloc or
  jemalloc, a dependency and C code of their own); the 9 MB saved is not worth that.
- **Reproducible:** both base images and the Dockerfile frontend pinned by digest, the build image
  is the Rust toolchain pinned in `mise.toml` (they move together), the arm64 cross compiler comes
  from the Debian snapshot the build image was made from (`DEBIAN_SNAPSHOT`), cargo-auditable by
  checksum, crates by `Cargo.lock`, and the workflow sets `SOURCE_DATE_EPOCH` to the commit's time with
  `rewrite-timestamp`. The arm64 image is cross-compiled on the build host, never emulated.
- **The binary carries its dependency list (cargo auditable).** The Dockerfile builds with
  `cargo auditable build` (cargo-auditable 0.7.8, the release `mise.toml` pins, fetched by
  checksum), which links a `.dep-v0` section into the binary: zlib-compressed JSON naming every
  crate compiled in, with its version, source (crates.io, git or local) and whether it is a runtime
  or build-time dependency. That is the crates actually built for that binary's features and
  target: when measured (before client auth landed), 279 in each of the amd64 and arm64 binaries
  (249 runtime, 30 build-time), against 372 in `Cargo.lock`. The section is about 4 KiB and does nothing at run time. Scanners read it from
  the binary or the image with no other file (tried on the test VMs: `cargo audit bin` reports
  every crate; syft 1.57, Trivy 0.76 and Grype 0.122 skip the build-time ones):

  ```sh
  cargo audit bin ./cachedaddy        # or: mise run audit:bin ./cachedaddy
  trivy image ghcr.io/yashau/cachedaddy:<tag>
  grype ghcr.io/yashau/cachedaddy:<tag>
  syft ghcr.io/yashau/cachedaddy:<tag>   # lists the crates as rust-crate packages
  ```

  (Copy the binary out of the image with `docker create` and `docker cp`: the image has no
  shell.) **Release gate:** before pushing, the image workflow exports both platforms'
  filesystems and runs `cargo audit bin` on each binary; it fails unless the output has the line
  `Found 'cargo auditable' data in … (N dependencies)` with N of at least 100, and fails on any
  known vulnerability or warning (unmaintained, unsound, yanked), as the owner's prick does.
  Matching that exact line matters: on a binary without the section, `cargo audit bin` guesses about
  100 crates from panic messages, warns that the report is incomplete and exits 0, which looks like
  a clean result. Ignores live in `.cargo/audit.toml`, each with why, what pulls the crate in, what
  replacing it would take and a revisit date: today chrono and humantime (unmaintained,
  RUSTSEC-2026-0543 and -0542), both pulled in only by `object_store`, the S3 client, non-optionally
  (chrono is in its public API); upstream has issue #909 and pull request #908 open, and dropping
  them here would mean replacing the S3 client. **The gate** (`mise run ci`) also runs `mise run
  audit`, `cargo audit` over `Cargo.lock`, so an advisory against a locked crate shows on the next
  pull request rather than at release time. It takes a few seconds and needs the advisory database,
  a git clone cargo audit keeps in `~/.cargo/advisory-db` and updates on each run. If the update
  fails, it audits against the cached copy only if that was updated within three days, and says so;
  otherwise it fails. Vulnerabilities and warnings fail alike. CI fetches the database fresh on each
  run (a few seconds, from GitHub to GitHub) rather than caching it.
- **Contract (R47):** runs as 65532 with a read-only root filesystem; the only writable path is
  `/var/lib/cachedaddy` (spool, and the default place for fs blobs and redb), a volume. The
  default command is `serve --config /etc/cachedaddy/config.toml`; ports 8080 (client) and 9464
  (admin) are the convention, and the configuration must move `[admin] address` off loopback for
  probes to reach it. No `HEALTHCHECK`: the binary has no check command and the image no HTTP
  client; orchestrators probe `/livez`, `/readyz` and `/startupz`.
- **Signed with GitHub artifact attestations**, each signed with a short-lived Sigstore
  certificate issued to the workflow and pushed to GHCR beside the image as an OCI referrer of the
  image index: SLSA build provenance (`actions/attest-build-provenance`), and an SPDX SBOM of the
  source's dependency tree (syft over the checkout, through `anchore/sbom-action`, attested with
  `actions/attest`'s `sbom-path`). Both name the index's digest, and the index names each
  platform's manifest and BuildKit's SBOM and provenance manifests by digest, so those are covered
  too. A dispatched run attests as well: its `sha-<commit>` image is pushed and can be pulled.
  **The SBOMs and the embedded list:** BuildKit's SBOM of each platform's image (`sbom: true`,
  made by syft scanning the image) lists the crates too, read from the binary's embedded list (its
  runtime crates, on the test VMs); the attested SBOM is the source's view, every crate in
  `Cargo.lock` whatever the features, signed by the workflow. The embedded list is
  the record of what a binary contains and travels with it (copied out of the image, it still
  answers `cargo audit bin`), but it is not signed on its own: its integrity comes from the
  image's digest, which the provenance attestation covers.
  Users verify with the GitHub CLI (`--repo yashau/cachedaddy` pins the repository rather than
  the owner; add `--predicate-type https://spdx.dev/Document/v2.3` for the SBOM; for a private
  image, `docker login ghcr.io` first):

  ```sh
  gh attestation verify oci://ghcr.io/yashau/cachedaddy:<tag> --owner yashau
  ```

  **Attestations work only once the repository is public.** On GitHub Free, Pro and Team they are
  available for public repositories only; private ones need Enterprise Cloud. The owner's account
  is Pro and the repository goes public before the first `v*` tag; until then a run of the
  workflow is expected to fail at the attestation step, after the image is pushed (not tried:
  the workflow has not run). A public repository's attestations are signed by Sigstore's
  public-good instance and logged in its public transparency log (Rekor). The job also holds
  `artifact-metadata: write` for storage records (the linked-artifacts page), as GitHub's example
  does, though `actions/attest` creates them only for organisation-owned repositories and skips
  them here.
- **Run on the test VMs** (Docker 29, `--read-only --cap-drop ALL --security-opt
  no-new-privileges`, a named volume): the process is uid 65532 with no capabilities, seccomp on;
  HashiCorp release files fetched from another VM matched their published SHA-256 and hit after a
  restart. SIGTERM (`docker stop`) dropped `/readyz` to 503 at once and exited 0 when the download
  in flight finished, or cut it at `shutdown.grace`. Two builds from scratch with the same
  `SOURCE_DATE_EPOCH` gave identical image manifests for both platforms (only BuildKit's
  provenance attestation differs), and still do with cargo auditable (fresh builder with the
  workflow's BuildKit, cache mounts pruned, `--no-cache`: the same binaries and platform
  manifests). **Drained downloads under Docker:** the drain used to end once
  a body was written into the socket, and Docker then removed the port mapping and the container's
  interface, so the kernel could not send what was still queued: the socket was left in FIN-WAIT-1
  with 1,289,001 bytes unacknowledged, the host reset the client 38 ms after the exit, and curl
  came up short (exit 56; 6 of 15 drained downloads at 16 MiB/s; under systemd and on k3s nothing
  was lost, since the network outlives the process there). The drain now waits for each
  connection's send queue (see *Shutdown, restart and health*): 11 of 11 such downloads complete,
  each close waiting 45 to 500 ms for up to 3.7 MB to be acknowledged.

### Helm chart

`deploy/helm/cachedaddy` (its README and `values.yaml` are the reference): a Deployment, a
Service, optionally an Ingress, an admin Service and a ServiceMonitor; the configuration as YAML
rendered to TOML in a ConfigMap; secrets from existing Secrets as `secretKeyRef` variables or
files mounted for `<key>_file`; a PersistentVolumeClaim at `/var/lib/cachedaddy` for the
single-node stores. One workload kind for both shapes: a Deployment with `Recreate` for one pod
on its own volume, a rolling update for replicas. It refuses more than one replica unless blobs
are in S3 and metadata and leases in PostgreSQL, refuses an admin listener the probes cannot
reach, and derives the termination grace period from `shutdown.grace` plus the preStop sleep.
With `internal.enabled` each pod runs the internal listener (`internal.port`, never on the client
Service) and names its own address in its leases through `CACHEDADDY_INTERNAL__ADVERTISE`: its
pod IP from the downward API (`internal.advertise: podIP`, the default; IPv4 or IPv6, passed
bare so cachedaddy adds the port and an IPv6 address's brackets), or its name under the headless
Service `<release>-internal`, which publishes pods before they are ready (`advertise: dns`, with
the pod's `subdomain`; for certificates issued for names). `service.ipFamilyPolicy` and
`service.ipFamilies` set the families of all three Services (see *IPv6-only Kubernetes*).
The shared secret comes from an existing Secret (`internal.secret.name`, `key`, and `rotatingKey`
while rotating), mounted `0440`; TLS from a cert-manager-shaped Secret (`internal.tls`); an
optional NetworkPolicy lets only the release's pods reach the internal port. The chart refuses
`internal.enabled` without PostgreSQL leases or without the Secret.
`mise run lint:k8s` lints it, renders it with each values file in its `ci/` directory, checks the
renderings against the Kubernetes 1.30 and 1.34 schemas, and checks that each file in
`ci/fail/` is refused with the expected reason.

Run on k3s 1.34 on a test VM: the single-node shape (local-path volume, a NodePort, a header
from a Secret file and an override from `secretKeyRef`) served misses and hits to another VM,
ran as 65532 with a read-only root, no capabilities and seccomp, and on deletion slept, drained
and delivered a download in flight whole; the replicated shape (two pods, RustFS and PostgreSQL)
answered 20 concurrent requests for one new file, spread over both pods, with one upstream fetch.
A Secret mounted with `defaultMode: 0400` was readable too: the kubelet adds the group's read
bit for the pod's `fsGroup`, so the files are `0440`, owned by root and that group.

#### IPv6-only Kubernetes

A cluster whose pods and Services have IPv6 addresses alone (single-stack IPv6) needs these
values and nothing else; the defaults of every other key hold:

```yaml
service:
  ipFamilyPolicy: SingleStack     # PreferDualStack with [IPv6, IPv4] on a dual-stack cluster
  ipFamilies: [IPv6]
internal:
  enabled: true                   # pods stream to each other by their IPv6 pod IPs
  advertise: podIP
  secret: {name: cachedaddy-internal}
config:
  listener:
    - address: "[::]:8080"
      trusted_proxies: ["fd00:10:42::/56"]   # the ingress controller's pod network
  cache:
    - name: pypi
      type: pypi
      hosts: ["pypi.cache.example.org"]
      upstream: "https://pypi.org/simple/"
      fetch:
        nat64_prefixes: ["2001:db8:64::/96"]   # only for a network-specific NAT64 prefix
```

The admin, client and internal listeners are on `[::]`, so the kubelet's probes, the
ServiceMonitor's scrapes (through the admin Service) and the pods' streams reach each pod at its
IPv6 address; the leases name `http://[<pod IP>]:9465`, and the replicas sign that authority.
Upstreams with IPv4 addresses alone are reached through the cluster's DNS64 and NAT64: the dialer
takes the AAAA records DNS64 synthesises, and the redirect guard judges an address under
`64:ff9b::/96`, or under a prefix in `fetch.nat64_prefixes`, as the IPv4 address it translates
to (see *IPv6*). The cache does not send upstream fetches through an HTTP proxy (`HTTPS_PROXY` is
not read for them), so a cluster whose only egress is a proxy cannot reach IPv4-only upstreams.
PostgreSQL and S3 given by IPv6 literal (`host = "2001:db8:5::20"`,
`endpoint = "http://[2001:db8:5::10]:9000"`, path style) or by a name with AAAA records alone
work as on IPv4.

### Behind a reverse proxy

A proxy terminating TLS in front of a plain listener (see *TLS and access*) needs five things
from its configuration, whatever the proxy:

- **Forwarded headers.** The listener names the proxy in `trusted_proxies`, and in
  `forwarded_headers` the family it sets: `x-forwarded`, the default, or `forwarded`. The
  proxy appends the peer's address to `X-Forwarded-For` (or overwrites it), sets
  `X-Forwarded-Proto` to the scheme the client used, and passes `Host` (HTTP/2's `:authority`)
  on as the client sent it, port included, since that is what `base_url` and every rewritten
  URL (npm tarballs, PyPI files, crates' `dl`, Composer's mirror) are built from (normalised:
  case, a trailing dot and the default port do not matter, another port does); a proxy that
  changes the Host sets `X-Forwarded-Host` to the client's instead. Without `trusted_proxies`
  the documents name the socket's scheme: behind a TLS proxy, `http://<public name>:<TLS
  port>`, which clients cannot use. What each proxy sets by default (checked 2026-11-29 in
  their docs): Envoy appends to `X-Forwarded-For` only with `use_remote_address: true` (left
  untouched otherwise), always overwrites `X-Forwarded-Proto` from an untrusted downstream, and
  adds `X-Forwarded-Host` only with `append_x_forwarded_host` on a host rewrite; nginx sets
  none (its defaults are `Host $proxy_host` and `Connection close`; `$proxy_add_x_forwarded_for`
  appends); Caddy's `reverse_proxy` sets `X-Forwarded-For` (appending), `-Proto` and `-Host`,
  ignoring a client's unless Caddy's own `trusted_proxies` names it; Traefik adds
  `X-Forwarded-For` (appending), `-Proto`, `-Host`, `-Port`, `-Server` and `X-Real-Ip`;
  ingress-nginx sets `X-Forwarded-For` (replacing a client's unless `use-forwarded-headers` and
  `compute-full-forwarded-for`), `-Host`, `-Port`, `-Proto`, `-Scheme` and `X-Real-IP`, a
  client's `X-Forwarded-*` replaced unless `use-forwarded-headers`. None of them sets
  `Forwarded`, and Envoy, nginx and Traefik pass a client's on untouched (Traefik's docs say
  so), which is why `x-forwarded` is the default and `Forwarded` is then ignored. Choose
  `forwarded` only for a proxy configured to set it (HAProxy's `option forwarded`, an nginx
  `proxy_set_header Forwarded ...`); `X-Forwarded-*` is then ignored.
- **Client-sent fields of the chosen family the proxy does not set, removed.** The address list
  is safe whether the proxy appends or overwrites (it is walked from the right). But
  `X-Forwarded-Proto` and `X-Forwarded-Host` are read as their last value, so a proxy that
  passes on a client's without setting its own (Envoy does, for `X-Forwarded-Host`) lets the
  client choose the scheme or host of `base_url` (never another cache's entries: the host still
  has to be one a cache answers to, and the entry is keyed by the `base_url` it names). The
  proxy removes those fields unless it sets them itself. A client's `Forwarded` under
  `x-forwarded` (or `X-Forwarded-*` under `forwarded`) does nothing, removed or not.
- **No response deadline.** A layer or a large file streams for as long as it takes; only a
  stream on which nothing moves for a while should be stopped. An overall deadline (Envoy's route
  timeout, 15 s by default) resets every response that lasts longer, after its status has gone
  out, so the client sees a truncated body.
- **No buffering** of responses or requests: bodies stream both ways (cachedaddy never collects a
  response; git's negotiation and uploads are read as they arrive).
- **Request bodies** up to the largest `max_request_body` of a cache behind it (git's
  negotiation; Actions cache uploads stream past it and need the proxy's limit off or above the
  largest upload).

The listener takes HTTP/1.1 and HTTP/2 with prior knowledge (h2c) from the proxy alike.

**Envoy, tested.** [tests/e2e/envoy.yaml](../tests/e2e/envoy.yaml) is the configuration
`envoy.sh` runs (Envoy 1.40.2, the official release binary); the parts that matter:

```yaml
- name: envoy.filters.network.http_connection_manager
  typed_config:
    "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
    codec_type: AUTO
    use_remote_address: true      # append the peer to XFF, overwrite the client's X-Forwarded-Proto
    stream_idle_timeout: 300s     # stop only a stream on which nothing moves
    route_config:
      virtual_hosts:
        - name: cachedaddy
          domains: ["*"]
          request_headers_to_remove: ["x-forwarded-host"]   # Envoy does not set it
          routes:
            - match: { prefix: "/" }
              route: { cluster: cachedaddy, timeout: 0s }   # no overall deadline
    http_filters:                 # no buffer filter
      - name: envoy.filters.http.router
        typed_config:
          "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
# the cluster, to the listener's address; h2c, or http_protocol_options: {} for HTTP/1.1
typed_extension_protocol_options:
  envoy.extensions.upstreams.http.v3.HttpProtocolOptions:
    "@type": type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions
    explicit_http_config: { http2_protocol_options: {} }
```

with `trusted_proxies = ["127.0.0.1/32"]` on cachedaddy's loopback listener. Envoy keeps the
client's `:authority` and has no request body limit without a buffer filter (its
`per_connection_buffer_limit_bytes`, 1 MiB by default, is a flow-control watermark, not a cap).

Run on two test VMs (Envoy and cachedaddy on one, the clients on the other, the test CA in the
client's system store), with HTTP/1.1 and with h2c between Envoy and cachedaddy: npm, pip, uv,
cargo (sparse), Composer, Go (`GOPROXY` alone, sum.golang.org through the cache), crane pulling
python:3.13-slim, apt (`apt-get update` and `download` over HTTPS), a git clone (protocol v2, its
second POST gzipped, 7 KiB) and a 102 MiB GitHub release file, each cold and then warm into empty
client caches: every run succeeded, every warm run made no upstream request (Composer's install
notification is passed through each time), and every URL the clients recorded (npm's lockfile,
pip's report, uv's downloads, crates' `config.json`, Composer's lock mirrors) and every rewritten
document named `https://<name>:<port>`, never cachedaddy's own address. Envoy took HTTP/2 from
uv, cargo, Composer, Go, crane, git and curl and HTTP/1.1 from npm, pip and apt. Through
Envoy's defaults, a 102 MiB file and a 28 MiB layer read at 1 MiB/s were reset at 15.0 s (curl:
`HTTP/2 stream 1 was not closed cleanly: INTERNAL_ERROR`, Envoy's `UT` response flag and
`upstream_rq_timeout` counter); with `timeout: 0s` both completed. A client's `Forwarded`,
`X-Forwarded-Host`, `X-Forwarded-Proto: http` and `X-Forwarded-For: 127.0.0.1` sent through
Envoy changed nothing (the access log named the client's own address); without
`request_headers_to_remove`, its `Forwarded: for=192.0.2.66;proto=http;host=...` set both the
logged client address and `base_url`, which is why `forwarded_headers` exists: under its
default, a client's `Forwarded` is ignored whatever the proxy passes on. Five spellings of one
Host (case, port, trailing dot) gave five upstream fetches and five entries for one npm
document, which is why the authority is normalised. `X-Forwarded-Host` sent straight to cachedaddy's port from
an address outside `trusted_proxies` was ignored, and from the proxy's address believed. Without
`trusted_proxies`, the documents named `http://<name>:<port>` and `npm install` failed
(`ECONNRESET`: plain HTTP to the TLS port).

**nginx, not run.** `$host` drops the port, so the Host is `$http_host`; nginx passes the
client's other fields on, so `X-Forwarded-Host`, which this configuration does not set, is
blanked (a client's `Forwarded` is ignored under the default `forwarded_headers`):

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Host "";
    proxy_buffering off;
    proxy_request_buffering off;
    proxy_read_timeout 300s;    # between two reads, not the whole response
    proxy_send_timeout 300s;
    client_max_body_size 0;     # or at least the largest max_request_body
}
```

**Caddy, not run.** `reverse_proxy 127.0.0.1:8080` passes the Host on and sets
`X-Forwarded-For`, `-Proto` and `-Host`, replacing a client's unless Caddy's own
`trusted_proxies` names it; it has no response deadline or body limit by default. Add
`flush_interval -1` (write each chunk as it arrives). It passes a client's `Forwarded` on,
which the default `forwarded_headers` ignores.

**A Kubernetes ingress, not run.** With ingress-nginx, the annotations
`nginx.ingress.kubernetes.io/proxy-body-size: "0"`, `proxy-buffering: "off"`,
`proxy-request-buffering: "off"`, `proxy-read-timeout: "300"` and `proxy-send-timeout: "300"`,
and `trusted_proxies` naming the controller pods' range; the controller sets every
`X-Forwarded-*` field itself (leave `use-forwarded-headers` off unless another trusted proxy is
in front). With the Gateway API (Envoy Gateway and others), an HTTPRoute rule's
`timeouts.request: 0s` disables the overall deadline, and a client's `X-Forwarded-Host` is
removed with a `RequestHeaderModifier` filter (`remove: ["X-Forwarded-Host"]`).

## Workspace layout

| Crate | Holds |
|---|---|
| `cachedaddy` | the binary and its library: configuration loading, the plugin registry (one feature-gated line per plugin), logging, signals |
| `cachedaddy-api` | every plugin trait and the owned types they exchange |
| `cachedaddy-conformance` | the shared test suite for each trait |
| `cachedaddy-bench` | the instruction-count benchmarks of the hit and write paths (*Testing*) |
| `cachedaddy-core` | listeners, router, request pipeline, admin endpoints, metrics, the fetcher (coalescer, upstream client, spool, freshness, hot index, memory budget, touches), the pins, the evictor with the built-in policies, the orphan sweep and startup reconciliation, the in-process coordinator, the stats history, and the `Certificates` resolvers listeners take |
| `cachedaddy-acme` | ACME: the manager (one task per certificate), orders, the DNS lookups around a challenge, its state in the metadata store; in every build, beside the core |
| `cachedaddy-proto-{http,oci,apt,rpm,apk,npm,pypi,maven,go,crates,composer,rubygems,swift,git,actions,tuf,helm,nuget,terraform}` | protocol plugins, one per ecosystem |
| `cachedaddy-mirror` | what the mirror-by-path protocols (apt, rpm, apk) share: repository paths, upstream lists, path allowlists, request paths, proxy-mode matching |
| `cachedaddy-blob-{fs,s3}` | blob stores |
| `cachedaddy-meta-{redb,pg}` | metadata stores |
| `cachedaddy-coord-pg` | PostgreSQL leases |
| `cachedaddy-auth-static`, `cachedaddy-auth-jwt`, `cachedaddy-auth-github` | the `static` and `jwt` auth schemes; the Actions job-token validator |
| `cachedaddy-jwt` | JWT verification and issuer key sets (discovery, caching, rotation), shared by `cachedaddy-auth-jwt` and `cachedaddy-auth-github` |
| `cachedaddy-dns-{cloudflare,rfc2136}` | DNS-01 providers |
| `cachedaddy-export-{otlp,loki,sentry}` | exporters (`/metrics` is in the core) |

Why: plugins depend only on `cachedaddy-api`, a small crate, so they are built in parallel
without touching each other or the core, and a later loader has one stable surface; heavy
dependencies (the S3 client, the PostgreSQL driver, Sentry) stay in the crates that need them,
behind features; conformance suites are one crate every plugin's tests use.

## Testing

- **Unit and in-process tests** in every crate, in the gate (`mise run ci`).
- **Conformance suites** against every plugin on every PR: every protocol plugin in process;
  blob stores filesystem and S3; metadata stores redb and PostgreSQL; the in-process and
  PostgreSQL coordinators. CI starts RustFS (local S3-compatible server), pinned through mise's
  `github:` backend with a locked checksum (`mise run test:s3`, in CI's servers job: one process and one bucket, gone with the job), and PostgreSQL 18 the same way (`mise run test:pg`: theseus-rs's
  prebuilt PostgreSQL binaries, `initdb` on a scratch directory with a throwaway password, loopback
  only, without fsync; each test makes and drops a schema of its own). A pinned service container
  (an image by digest) was the alternative; mise keeps one way of pinning every tool, needs no
  image pull, and its server is up in about a second. The S3 tests run only where
  `CACHEDADDY_TEST_S3=1` points them at a server, and the PostgreSQL tests only where
  `CACHEDADDY_TEST_PG=1` does (with libpq's `PG*` variables; `CACHEDADDY_TEST_PG_TLS` and
  `CACHEDADDY_TEST_PG_CA_FILE` for TLS): CI and the test VMs. Elsewhere they pass after printing
  why they skipped (`skip` on the harness). CI's PostgreSQL is plain TCP on loopback; TLS with a
  private CA (`verify-full`) is covered on the test VMs. Before a release the S3 suite also runs
  against a Ceph RGW (last on 2026-11-29: every test passed; see *Blob store*, *Ceph RGW*).
- **Integration and end-to-end tests** (real clients: docker, apt, npm, pip, mvn, go, cargo,
  composer, git, the Actions runner) run on dedicated test VMs, never on the development machine.
  The harness is [tests/e2e](../tests/e2e/README.md): shell scripts run over SSH against a server
  and a client host: the generic HTTP caches (correctness, real clients, coalescing, freshness,
  ranges, restarts, eviction, throughput, logs), each ecosystem's real clients, the S3 store, and
  the PostgreSQL store and coordinator (`meta-pg.sh`: one instance, then two sharing PostgreSQL and
  S3). It is not part of the gate or CI.
- **Load tests** in [tests/load](../tests/load), on the same two hosts. `serve.sh` measures a
  warm hit's cost against nginx on the same server, file and certificate: MB and requests per
  CPU-second of the server, plain HTTP, TLS with each cipher and HTTP/2, one stream and 32; small
  files; a small request's latency alone and beside 32 large downloads; and `perf` profiles (with
  flame graphs where inferno is installed). Its run directory starts with the binary's version
  and the server's CPU flags, since AES-GCM's cost depends on them. Rerun it after a change to the
  serving path (*Serving a hit* has its last numbers). `ci-load.sh` runs the CI-shaped load of
  the performance targets, `big.sh` multi-gigabyte fills and hits, `profile.sh` a profile of any
  of them; [tests/README.md](../tests/README.md) indexes every level and `tests/lab` sets up
  the hosts.
- **Fuzzing** (`fuzz/`, cargo fuzz on libFuzzer, the nightly in `mise.toml`, AddressSanitizer
  and debug assertions on) where untrusted bytes meet a parser. Every protocol plugin has a target
  that drives its whole pure interface with a request and a document: classify, rewrite,
  release times and `withhold` under a minimum release age (a cutoff the documents' fuzzed
  times fall on both sides of; a withheld listing reads again and lists no held version),
  synthesise, write calls, dependencies and their resolution, token answers and checksums. Its
  input is text-framed, so seeds are real-shaped requests and documents. The core's header parsers
  (`Range`, `Authorization`, the authority, `Forwarded` and `X-Forwarded-*`, an upstream's
  rate-limit fields), JWTs and key sets,
  the metadata dump reader and the configuration with its environment overrides have targets of
  their own; those with typed inputs use `arbitrary`. Each target checks invariants as well as
  "no panic": a plan's upstream URLs name only hosts the configuration names; `classify` is pure;
  a plan has upstreams exactly when its class fetches; a dependency's plan is immutable or
  mutable; a rewritten document rewrites again, and one served as JSON from JSON is JSON; a
  satisfiable range lies within the object; Basic and Bearer credentials read back as they were
  written; an authority a route can name prints and parses back to itself; an untrusted peer's
  forwarding headers change nothing; a raw token never verifies and a signed one verifies exactly
  when its claims pass the rules; a dump read without error writes and reads back unchanged;
  `check-config`'s output is a fixed point; the requests left read from rate-limit fields are
  never more than a plain `*-remaining` field sent, a hold lasts at most `max_hold` and is never
  zero, and an answer whose fields leave requests is held only for its status. Allocations over 512 MiB at once, or 2 GiB resident,
  and inputs slower than 10 s are crashes. Seeds (`fuzz/seeds/`) are written for the purpose, in
  the shape of real documents, so no third-party data is committed. `fuzz.yml` runs every target
  for 60 s once a week on main, two at a time, from the committed corpus (`fuzz/corpus.tar.zst`,
  one deterministic archive of inputs derived from the seeds), and minimises the corpus after; a
  changed corpus is uploaded, and a maintainer commits a new archive now and then (when coverage
  grows a lot or a crash is found), not weekly. Longer runs happen on the test VMs. The DNS messages of RFC 2136
  answers have no target: they are parsed by hickory-proto, which has fuzz targets of its own,
  and cachedaddy reads only the parsed message's id, response code and signature.
- **Instruction counts** ([crates/cachedaddy-bench](../crates/cachedaddy-bench/benches/insn.rs),
  `scripts/insn-bench.sh`, `mise run bench:insn [<base>]`): the performance targets' check against
  regressions (AGENTS.md, target 4). The bench builds a cache as `serve` does (the configuration
  through the compiled-in registry, the filesystem and redb stores on a scratch directory on disk,
  the fetcher, the server, JSON access lines through the log writer thread, the metrics) with a
  fake upstream inside the process, on one current-thread runtime, and drives it over one kept-alive
  plain HTTP/1.1 connection on loopback: a warm hit of a 10 KiB entry (its body read onto its head),
  the same with a typical client's request fields and an entry holding a typical upstream's fields
  (what costs more with each field: parsing, the router's copy, the response's head; the bare one
  has none), a warm hit of a 4 MiB entry (`sendfile`, two windows), and a cold fill of a new 1 MiB
  object, hashed while it streams and committed. Valgrind's Cachegrind counts every instruction of the process, in every
  thread, on a simulated CPU, so the count does not move with the host's load and needs no hardware
  counter (GitHub's hosted runners expose none, so `perf stat -e instructions:u`, which
  `tests/load/pinned.sh` uses on a lab host, cannot run there). Setup is left out by difference:
  each scenario runs twice, with two iteration counts, in processes that exit without their
  teardown, and the extra iterations' instructions are divided by their number. Valgrind's client
  requests would mark the counted window instead, but the crate that makes them generates its
  bindings with bindgen (libclang) and a C compiler at build time, which every build of the
  workspace would then need; Callgrind's windows set by function name (`--toggle-collect`,
  `--zero-before`) count only the thread that enters the function, and the redb writer and the
  blocking pool do part of a fill's work on threads of their own. Under Cachegrind's
  CPU, which has no SHA extensions, SHA-256 runs in software and is most of a fill's count, so the
  fill is also counted beside SHA-256. A scratch directory on tmpfs is refused: it cannot read
  without waiting, so a hit there is read and written instead of sent with `sendfile`.
  The difference takes setup out only while the two runs' setups are the same work, and three
  things made them differ with how the process's threads happened to interleave (each found by
  comparing the per-function counts of two runs of one binary that counted differently): the
  blocking pool started a thread whenever a task found none idle, a few hundred thousand
  instructions each; the C library's allocator kept seven freed blocks of a size in a thread's
  cache and sent the rest back to an arena, whose bins the next allocations searched at a cost
  that depended on what the other threads had freed there; and the log writer's buffer grew as a
  gather took lines, reallocated as many times as the clock let it take. One more thread, a
  different heap or one more growth in one of the two runs moved a count per iteration by up to
  2%, on unchanged code. So the bench's blocking pool has one thread, the script raises the
  allocator's cache to 65,535 blocks a size (`GLIBC_TUNABLES`), and the log buffers hold a batch
  from the start (*The JSON lines*). Ten runs of each on a 32-CPU build VM shared with other
  builds, before and after: per small hit 41,652 to 42,014 (0.87% apart), then 41,648 to 41,655
  (0.02%); with request and answer fields 48,331 to 48,503 (0.36%), then 47,883 to 47,890
  (0.02%); per large hit 52,523 to 53,632 (2.1%), then 52,402 to 52,500 (0.19%); per fill
  60,471,166 to 60,495,153, then 60,452,800 to 60,459,583 (beside SHA-256, 4,303,119 to 4,327,097,
  then 4,284,753 to 4,291,527). What is left is the kernel's timing: how many readiness events
  moving an entry over loopback takes, and the runtime's timer wheel and the `date` field, which
  follow the clock. The large hit's long run is a thousand iterations longer than its short one,
  like the small hits', so its setup's share of that (a fill of 4 MiB) weighs a quarter of what
  it did. The 2% threshold is ten times the widest spread left. The counts differ between CPUs (the C library picks its copy and
  string routines by what the CPU offers), which is why the base is counted in the same job as
  the head, never against numbers from another machine. Valgrind counts a `rep movsb` or
  `rep stosb` once per byte it moves, where the CPU retires it as one instruction, and the C
  library's `memcpy` and `memset` use them past a few KiB: a large copy or zeroing weighs far
  more in this count than in a profile or in time (a 10 KiB zeroing was 10,000 of a small hit's
  60,000 here, and one instruction under `perf stat`). Such a count is still worth taking out,
  as a copy or zeroing that should not happen, but its share of the bench overstates what it
  costs. A large hit costs what a small one does, as `sendfile` should make it;
  a fill is 116.6 million, 112.3 million of it SHA-256, since the filesystem store hashes each blob
  again as it writes it, to check its digest.
  CI's `insn` job runs it on every pull request that touches a crate the bench links (by `cargo
  tree`), a lockfile, the toolchain pin or the job: the base (main, as the branch merges into it)
  is built in a worktree and counted in the same job with the same toolchain, and a count more
  than 2% above the base's fails the job, with the table in its summary. An intended rise is
  explained in the pull request and labelled `insn-regression-accepted`.
- **CI** (GitHub-hosted runners, free for the public repository). `ci.yml` runs the gate and the
  server-backed suites on every pull request and every push to main, as parallel jobs that each
  run a group of the gate's tasks (the groups `mise run ci` is composed of): `lint` (`ci:lint`:
  rustfmt and the linters that build nothing), `audit`, `clippy` (`ci:clippy`: `lint` and
  `lint:features`) and `test` (`cargo test`), plus `servers` (`ci:servers`: `test:s3`, then
  `test:pg`, with `test:acme` beside them, each starting its own servers) and `insn`. Clippy and
  the tests each keep a build cache of their own, which only main saves; `servers` reads the
  tests' cache. A final job named `ci`, the required check, waits for all of them
  and passes only when each passed or was skipped because the change does not need it. A change
  to documentation alone (`scripts/ci-scope.sh`: Markdown at the top level, in `docs/` or
  `tests/e2e/`, and `docs/assets/`) runs none of them but `insn` (which finds nothing to
  measure), and with `README.md` or this file among it the test job runs only the test that reads
  them (`mise run test:docs`); `ci` still reports. Only the Rust toolchains `mise.toml` pins stay
  installed (`scripts/ci-rust-toolchains.sh`), as the build cache's key hashes every installed
  toolchain and the runner image's own stable moves with each image. `miri.yml` runs `test:miri`
  once a day on main (a schedule, skipped when main has not moved since a run tested it) and by
  hand on any branch, never on pull requests: warm, it is minutes of interpretation no cache
  shortens. GitHub's schedules are best effort (Miri's first one, due 2026-11-30, was never
  created, with nothing wrong in the workflow or the repository), so on a push to main ci.yml's
  `housekeeping` job (not part of the gate, and the only one holding `actions: write`) dispatches
  each scheduled workflow whose last run on main is older than its period plus a margin.
  **Failures surface as issues:** a scheduled or dispatched run that
  fails on main opens an issue with a fixed title per workflow ("Miri failed on main"), labelled
  `ci-failure` and assigned to the account in the workflow's `FAILURE_ISSUE_ASSIGNEE`, with the
  run, the commit and the first error lines of the failed steps; a later failure comments on it
  while it is open, and the next run on main that passes closes it with a link. A separate
  `report` job does it (`scripts/ci-issue.sh`, with `gh` and the job's token), the only job given
  `issues: write`; runs on other branches report nothing. `fuzz.yml` (weekly) works the same way
  ("Fuzzing failed on main"), and the housekeeping job's dispatch covers it with an eight-day period.

## Build order

1. **Core**, in sequence: `cachedaddy-api` traits and the registry, conformance suites,
   configuration schema, listeners, router, filesystem blob store, redb, fetcher, coalescer,
   freshness, eviction, logs and the Prometheus exporter.
2. **Generic HTTP**, the first protocol: it exercises every core path (allowlists, redirects,
   ranges and parts, stale on failure).
3. **In parallel**, one crate each, so they do not collide: oci, apt, npm, pypi, maven, go,
   crates, composer, git, tuf, actions; and beside them ACME and the DNS providers, the S3 and
   PostgreSQL backends, auth schemes, OTLP/Loki/Sentry, the stats API.
4. **Replicas:** leases, inter-replica streaming, the container image and a chart.

## Crates considered

Checked on 2026-11-29 against crates.io (latest stable release and its date) and each crate's
docs.rs page or repository. Only what is listed here was verified.

| Crate | Version (released) | Verified | Role |
|---|---|---|---|
| tokio | 1.54.1 (2026-10-21) | features `rt-multi-thread`, `net`, `fs`, `signal`, `sync` | runtime |
| bytes | 1.12.2 (2026-11-17) | `Bytes`, the chunk type hyper and tokio use | body chunks in `cachedaddy-api` |
| futures-core | 0.3.34 (2026-08-11) | the `Stream` trait alone, no executor | `ByteStream` and listings in `cachedaddy-api` |
| serde | 1.0.229 (2026-07-18) | `derive` | configuration types |
| serde_path_to_error | 0.1.20 (2025-09-15) | the key path of a deserialisation error (`hosts[0]`); toml 1.2.3 keeps its own error's key path private | configuration errors that name the key |
| thiserror | 2.0.21 (2026-09-23) | `derive(Error)` | error types |
| clap | 4.6.10 (2026-11-24) | `derive`; subcommands, value enums | command line |
| hyper | 1.13.0 (2026-11-23) | features `server`, `client`, `http1`, `http2`; HTTP/1 `header_read_timeout` restarts for every request head, keep-alive included; `max_header_size` answers 431; both connection types have `graceful_shutdown` | HTTP servers; the upstream client's connections |
| hyper-util | 0.1.21 (2026-09-24) | `tokio` feature: `TokioIo`, `TokioTimer`, `TokioExecutor`. Its auto builder reads the HTTP/2 preface with no timeout and does not expose HTTP/1's `max_header_size`, so the listener chooses the protocol itself; its `server-graceful` is not needed, since hyper's own `graceful_shutdown` is used. `client-legacy`: the pooled `Client` (`pool_idle_timeout` with a `pool_timer`) over the core's own TCP dialer, since `HttpConnector` reports only one address's error (see *The fetcher*, *Upstream client*) | tokio glue; the upstream connection pool |
| hyper-rustls | 0.27.10 (2026-09-20) | `HttpsConnectorBuilder::with_tls_config`, `https_or_http`, `enable_all_versions` (ALPN `h2`, `http/1.1`); features `aws-lc-rs`, `http1`, `http2`, `tls12`; `MaybeHttpsStream` gives the connection, whose key exchange group is counted | upstream TLS |
| webpki-roots | 1.0.12 (2026-11-10) | Mozilla's root certificates as `TLS_SERVER_ROOTS` | upstream trust, built in |
| http, http-body, http-body-util | 1.5.0 (2026-07-29), 1.1.0 (2026-07-13), 0.1.5 (2026-08-12) | `Limited` (a body size cap with `LengthLimitError`), `collect` | request and response types, the bounded request body |
| httpdate | 1.0.3 (2023-08-13), already in the build through hyper | `parse_http_date` reads all three HTTP-date forms (IMF-fixdate, RFC 850, asctime) to a `SystemTime` | `If-Modified-Since` against an entry's `Last-Modified` |
| async-compression | 0.4.54 (2026-11-24), MIT or Apache-2.0, Nullus157 | features `tokio`, `gzip`, `zstd`, `brotli` (default features off): `tokio::bufread` encoders (`with_quality`, `Level::Precise`) and decoders over an `AsyncBufRead`; `GzipDecoder::multiple_members`; `ZstdDecoder::new_for_http` (the window bounded as RFC 8878 asks of HTTP). Its codecs are `compression-codecs` 0.4.49 over flate2 1.1.11 (miniz_oxide 0.9.1, pure Rust), zstd 0.14.5 (zstd-sys 2.2.0, libzstd 1.6.0, built with `cc`; BSD-3-Clause) and brotli 9.1.3 with brotli-decompressor 6.4.0 (Dropbox, pure Rust; BSD-3-Clause and MIT) | compressible documents: decoding as they stream, deriving variants (see *The fetcher*, *Compression*) |
| ruzstd | 0.9.1 (2026-10-11), MIT | a zstd decoder in pure Rust (`decoding::StreamingDecoder`, an `io::Read`), so Miri runs it, unlike zstd's C library; feature `std`, default features off; checked on 2026-12-04 | conda's shard index and shards, decoded within the protocol, at most 64 MiB each |
| zstd | 0.14.5, BSD-3-Clause (as libzstd) | the libzstd async-compression already builds in; `stream::read::Decoder` (with `window_log_max`) and `stream::write::Encoder`, default features off; checked on 2026-12-04 | conda's `repodata.json.zst` decoded and written again without held files, as streams (ruzstd only decodes) |
| bzip2 | 0.6.1, MIT or Apache-2.0, with libbz2-rs-sys 0.2.7 (the bzip2-1.0.6 licence, libbzip2's own) | `read::MultiBzDecoder`, `write::BzEncoder` over its default backend, a pure-Rust port of libbzip2 (no C library); checked on 2026-12-04 | conda's `repodata.json.bz2`, the same way |
| listenfd | 1.0.2 (2025-01-19) | reads `LISTEN_FDS` (and `LISTEN_PID`), validates each descriptor as a TCP socket, marks it close-on-exec; the `unsafe` stays in that crate (cachedaddy forbids its own) | systemd socket activation |
| rustix | 1.1.6, already in the build through tempfile | feature `time`: `clock_gettime(ClockId::Monotonic)`, safe, on Linux through raw system calls (no libc) | `MONOTONIC_USEC` for sd_notify; the datagram itself is std's `UnixDatagram` (`SocketAddrExt::from_abstract_name` for `@` names) |
| sd-notify | 0.5.0, MIT or Apache-2.0 | pure Rust over libc; opens a socket per message; its variants that unset `NOTIFY_SOCKET` are `unsafe` (`remove_var`) | not used: the protocol is a few lines, and only the clock needs `unsafe`, which rustix keeps |
| tower, tower-http | 0.5.3 (2026-01-12), 0.7.1 (2026-08-31) | `timeout`, `limit`, `trace`, `sensitive-headers` features | not used: the few layers needed are written directly |
| utoipa | 5.5.0, MIT or Apache-2.0 | `derive(ToSchema)`, `#[utoipa::path]`, `derive(OpenApi)`; with utoipa-gen, two crates beyond syn, indexmap and serde already in the build; `cargo audit` clean (2026-12-01) | not used: the client document is built from the configuration at run time and the stats answers are JSON values, so it would describe only part of the admin API (see *Self-description*) |
| axum | 0.8.9 (2026-04-14) | maintained (tokio-rs); `json`, `query` features | not used for the admin endpoints (four fixed paths); maybe for the stats API |
| rustls, tokio-rustls | 0.23.46 (2026-10-14), 0.26.6 (2026-09-28) | `aws-lc-rs` and `ring` providers, `tls12`; `pki_types::pem::PemObject` reads PEM certificates and keys; `crypto::aws_lc_rs::kx_group::X25519MLKEM768` (and `prefer-post-quantum`, which puts it first in the provider's defaults); `CryptoProvider::kx_groups` chooses the groups, `negotiated_key_exchange_group` reads the one agreed | TLS, `aws-lc-rs` provider |
| aws-lc-rs | 1.19.0 (aws-lc-sys 0.47.0) | rustls's provider with ML-KEM; ring-compatible `hmac`, `digest`, `rand`, `signature` (`RsaPublicKeyComponents::verify`, ECDSA, Ed25519). `aws-lc-sys` builds AWS-LC with the `cc` crate: a C compiler, no CMake, Go or NASM on Linux (CMake only with `AWS_LC_SYS_CMAKE_BUILDER=1`); bindings pregenerated for x86_64 and aarch64 Linux, so no bindgen or libclang | TLS; HMAC for replicas and SigV4; job-token and JWT signatures (RS*, ES*, EdDSA); TSIG |
| rustls-platform-verifier | 0.7.1 (already in through reqwest) | `Verifier::new_with_extra_roots`: the system's roots, as reqwest verifies them | the job-token and JWT key fetches' own TLS configuration |
| rcgen | 0.14.10 (2026-08-28) | `generate_simple_self_signed`, `aws_lc_rs` feature | test certificates; through instant-acme's `rcgen` feature, each ACME certificate's key and CSR |
| instant-acme | 0.8.5 (2026-02-24) | async RFC 8555 client on tokio; challenge types Http01, Dns01, TlsAlpn01; ARI renewal info (`renewal_info`, `replaces`), profiles; a pluggable `HttpClient` (ours: hyper-rustls with cachedaddy-tls's configuration, so the key exchange is `[outbound]`'s and counted; instant-acme's own `DefaultClient` takes no configuration) | ACME |
| rustls-acme | 0.15.4 (2026-08-11) | TLS-ALPN-01 or HTTP-01 only, no DNS-01 | rejected: no wildcards |
| hickory-proto | 0.26.4 (2026-11-24) | `op::update_message`: create, append, delete; `rr::TSigner` (RFC 8945) with `sign_message`, behind `dnssec-ring` or `dnssec-aws-lc-rs` (ours); HMAC-SHA256, -384, -512 usable; `TSigner::finalize` returns the verifier for a signed answer | RFC 2136 with TSIG; ACME's queries (CNAME, SOA, NS, TXT) |
| x509-parser | 0.18.1 | the version instant-acme uses for ARI | a stored certificate's validity and serial |
| data-encoding | 2.11.1 | already in the build through hickory | TSIG secrets, base64 |
| redb | 5.0.0 (2026-11-18) | pure Rust, ACID, MVCC readers beside a writer, crash-safe; no file-format stability promise; one write transaction at a time; tuple, array and `Option` keys and values; `Durability::None` commits made durable by the next `Immediate` one; the default `ExclusiveWriter` mode locks the file against every other process (`DatabaseAlreadyOpen`); page cache 1 GiB unless `set_cache_size` | single-node metadata; major pinned (`5.0.0`, so below 6) |
| sqlx | 0.9.1 (2026-11-18), still the latest on 2026-11-29 | features `postgres`, `runtime-tokio`, `tls-rustls-aws-lc-rs` (rustls on aws-lc-rs's default provider with webpki's roots; `ssl_root_cert` adds a CA beside them; no hook for a configuration of ours, see *Post-quantum key exchange*), `migrate`, `macros` (for `migrate!`, which embeds the migrations); default features off (no `any`, `json`, other databases). `PgConnectOptions::new` reads libpq's `PG*` variables and `~/.pgpass`; `hostaddr` connects to an address while the certificate is checked for `host`; `options` sends session settings at startup. Dynamic SQL must be wrapped in `AssertSqlSafe`. `Migrator::run` holds an advisory lock while it migrates. | the PostgreSQL metadata store and coordinator |
| tokio-postgres | 0.7.18 (2026-06-12) | maintained; lower level | alternative to sqlx |
| object_store | 0.14.2 (2026-09-15), still the latest on 2026-11-29 | features `aws-base`, `reqwest`, `aws-lc-rs`, `tokio`; `AmazonS3Builder::from_env` (the credential chain), `with_endpoint`, `with_virtual_hosted_style_request`, `with_disable_bulk_delete`; `ClientOptions` timeouts, `with_root_certificate`, `with_allow_http`; `WriteMultipart` (`wait_for_capacity`; `abort` stops the parts, then aborts); ranged `get_opts`, a failed body resumed only while the `ETag` is unchanged; `list` pages itself. Its issues: a ranged body that ends short comes back complete (#902), a 200 to a ranged GET is an error (#806, #846), every list error is `Generic` (#851), `delete` sends a bulk `DeleteObjects` unless that is turned off (#731) | S3 blob backend |
| reqwest | 0.13.5 (2026-09-08) | object_store's HTTP client; with `rustls-no-provider` it uses the process's default crypto provider, which the S3 store installs (aws-lc-rs, the `[outbound]` groups, counting); `tls_backend_preconfigured` takes a whole `ClientConfig` (the key fetches') | S3 blob backend; the job-token validator's key fetches |
| ring | 0.17.14 (2025-03-11) | no longer used (#6 chose it to avoid CMake; it has no ML-KEM); still in `Cargo.lock` only as an optional dependency of crates whose `ring` features are off (`cargo tree -i ring` finds no path) | none |
| base64 | 0.23.1 (2026-08-04) | already in the dependency tree; URL-safe without padding | JWS parts and JWK values |
| opendal | 0.59.5 (2026-10-18) | fs and s3 services, `read_with().range()`, chunked concurrent writers; docs.rs build of 0.59.5 failed | alternative |
| sha2 | 0.11.2 (2026-11-25) | RustCrypto, maintained; `Sha256`, `Sha512` | SHA-256, and SHA-512 for an expected digest in it; built with `opt-level = 3` in test builds too, where unoptimised hashing is slow |
| sha1 | 0.11.0 (2026-03-27), already in the build through sqlx | RustCrypto, the same `Digest` trait as sha2 | SHA-1, only for an expected digest in it (Maven's `x-checksum-sha1`, npm's older `integrity`) |
| md-5 | 0.11.0 (2026-03-27), MIT or Apache-2.0, already in the build through sqlx and object_store | RustCrypto, the same `Digest` trait as sha2 | MD5, only for the `ETag` of a RubyGems info file written without its held versions, which Bundler 2.4 checks as the file's MD5; never for integrity |
| tokio-util | 0.7.20 (2026-10-09) | `io::ReaderStream::with_capacity` turns an `AsyncRead` into a stream of `Bytes`; `io::StreamReader` the reverse | ranged reads of the filesystem store; the coders of compressible documents |
| serde_json | 1.0.154 (2026-10-11) | serde's JSON, one value per call (`to_writer`, `from_str`) | the metadata dump |
| tempfile | 3.27.0 (2026-03-11) | `tempdir()` under `TMPDIR`, removed on drop; `tempfile_in(dir)`, a file unlinked at once (`O_TMPFILE` on Linux) | test directories; spool files |
| tracing, tracing-subscriber | 0.1.44 (2025-12-18), 0.3.23 (2026-03-13) | `json`, `env-filter`, `fmt` features | logs |
| opentelemetry, opentelemetry-otlp, tracing-opentelemetry, opentelemetry-appender-tracing | 0.33.1, 0.33.1 (2026-10-09), 0.34.0 (2026-09-23), 0.33.1 | the SDK's own pipeline: batch processors with their own bounded queues and threads, whose drops are logged, not counted; exporters with their own HTTP clients (reqwest, or tonic for gRPC, a second HTTP/2 stack and its build time) | not used: the core's own queues count every drop, send through its hyper client, and keep plugins free of I/O |
| opentelemetry-proto | 0.33.1 | the OTLP protobuf messages as prost structs (`gen-tonic-messages` without `gen-tonic`: no tonic) | OTLP's encoding |
| prost | 0.14.6 | protobuf encoding of those messages | OTLP |
| opentelemetry_sdk | 0.33.1 (2026-10-09) | `SdkMeterProvider` with several readers; histogram `with_boundaries` | the instruments |
| opentelemetry-prometheus | 0.33.1 (2026-10-09) | exports OTel instruments to a Prometheus registry; tested: dots to underscores, unit suffixes (`s` -> `_seconds`, `By` -> `_bytes`), `_total` on counters, an `otel_scope_name` label, a `target_info` gauge; its README suggests OTLP for new projects | `/metrics` |
| prometheus | 0.14.0 (2025-03-27) | the registry opentelemetry-prometheus writes to; `process` feature: a Linux process collector (procfs) | `/metrics` encoding, process metrics |
| prometheus-client | 0.26.0 (2026-11-11) | official Prometheus client | not needed: opentelemetry-prometheus names correctly |
| tracing-loki | 0.2.7 (2026-05-04) | tracing layer shipping to Loki from a background task: a 512-event channel that drops silently when full, then an unbounded queue per level while it backs off (up to 30 s, then drops); reqwest below 0.13 (a second copy here), snap, protobuf | not used: the Loki exporter is JSON on the core's queues (open question 2, settled) |
| sentry | 0.49.6 (2026-11-16) | `panic` (default), `tracing`, `tower` features; transports on reqwest, ureq or curl, each a thread with a 30-envelope channel that drops silently when full | not used: the Sentry exporter writes envelopes itself on the core's queues, which count every drop |
| argon2 | 0.6.0 (2026-08-27), MIT or Apache-2.0, RustCrypto | `Argon2::default()` is Argon2id v19, m=19456 KiB, t=2, p=1; `hash_password` with a random salt (`getrandom` feature, default); `verify_password` against `password_hash::phc::PasswordHash`, using the hash's own parameters; `Params::try_from(&PasswordHash)` reads them | client password hashes (`static` auth) |
| bcrypt | 0.19.3 (2026-07-27), MIT | `verify(password, hash)` takes `$2a$`, `$2b$` and `$2y$` (what `htpasswd -B` writes) | client password hashes carried over from htpasswd files |
| subtle | 2.6.1 (2024-06-24), BSD-3-Clause, already in the build | `ConstantTimeEq` on byte arrays | comparing token digests |
| getrandom | 0.4.3, already in the build | `fill` from the OS's source | the per-instance key of remembered passwords; `cachedaddy new-token` |
| jsonwebtoken | 12.0.0 (2026-11-13) | `DecodingKey::from_jwk`, `from_rsa_components`; `jwk` module | Actions job tokens |
| oci-spec | 0.10.0 (2026-05-27) | `image` (`ImageManifest`, `ImageIndex`, `Descriptor`, `Digest`), `distribution` | OCI types |
| toml | 1.2.3 (2026-11-25) | `serde`, `parse` features | configuration |
| figment | 0.10.19 (2024-05-17) | no release since 2024 | rejected |
| libfuzzer-sys | 0.4.13 (2026-06-04), (MIT or Apache-2.0) and NCSA (libFuzzer's own) | `fuzz_target!`, libFuzzer built from source with the `cc` crate; checked on 2026-11-30 | the fuzz targets in `fuzz/` |
| arbitrary | 1.5.0 (2026-10-06), MIT or Apache-2.0 | `derive(Arbitrary)`: typed values from fuzz bytes; the version libfuzzer-sys takes; checked on 2026-11-30 | structure-aware fuzz inputs |
| cargo-fuzz | 0.13.2 (2026-06-09), MIT or Apache-2.0 | prebuilt x86_64 musl binary on GitHub; defaults to a musl target, so the tasks pass `--target x86_64-unknown-linux-gnu`; checked on 2026-11-30 | builds and runs the fuzz targets (a tool in mise.toml, not a dependency) |

Also checked on 2026-11-29:

| Subject | Verified |
|---|---|
| PostgreSQL for CI | theseus-rs/postgresql-binaries: PostgreSQL's own sources, built for each platform and released on GitHub with SHA-256 digests and build attestations, under the PostgreSQL licence; 18.7.0 released 2026-11-12 (19.0.0 on 2026-11-22). `mise lock` resolves `github:theseus-rs/postgresql-binaries` 18.7.0 for linux-x64 to the gnu tarball with a checksum equal to GitHub's digest and `provenance = "github-attestations"`. On a test VM (Ubuntu): installed by mise in 6 s; `initdb` and `pg_ctl start` in 0.6 s. |
| RustFS (local S3 for CI) | Apache-2.0; releases 1.0.0 (2026-09-16) to 1.0.7 (2026-11-26), every one to three weeks; versioned linux x86_64 gnu and musl zips with a SHA-256 digest on GitHub; not in the aqua registry. mise 2026.11.12's `github:rustfs/rustfs` lists 1.0.0-1.0.7, and `mise lock` for linux-x64 resolves the gnu zip with a checksum equal to GitHub's digest. Its S3 compatibility matrix lists ListObjectsV2, multipart create/upload/complete/abort, range and conditional reads, conditional writes as supported; its tests cover `If-None-Match: *` on PutObject and CompleteMultipartUpload. Uploads slower than 64 KiB per 60 s are refused. |
| Pebble (local ACME CA for CI) | MPL-2.0, Let's Encrypt's test CA; 2.10.3 from GitHub releases through mise's github backend, checksum locked; the archive's binary has no executable bit (mise.toml's `postinstall`). `-dnsserver` points its DNS-01 validation at a test DNS server; `profiles` set each profile's `validityPeriod`, so a renewal can be tested in under a minute; ARI, `replaces` and profiles as Boulder; `/roots/0` on its management port gives the root it signs with (new every start); `PEBBLE_AUTHZREUSE=0` makes every order validate again |
| OpenTelemetry HTTP metrics | `http.server.request.duration` and `http.client.request.duration` are stable histograms in `s`; the other HTTP metrics are in development |
| OTel to Prometheus | unit suffix added (`s` -> `seconds`), `_total` on monotonic sums, invalid characters to `_`; opentelemetry-prometheus 0.33.1 does all three (tested, see *Observability*) |
| Maven | repository layout (`groupId` as path, `artifactId/baseVersion/artifactId-version[-classifier].ext`); `maven-metadata.xml` at group (plugins), artifact (versions) and SNAPSHOT version level, deployed with checksums; MD5, SHA-1, SHA-256, SHA-512 checksum files beside each file; `settings.xml` `<mirror>`/`<mirrorOf>`; Gradle `repositories { maven { url = ... } }` |
| Envoy | ring hash and Maglev are consistent hashing; route hash policy sources and header `regex_rewrite`. The cache filter page states no stability status. `:path` as a hash key: not documented or tested. |
| Envoy Gateway | BackendTrafficPolicy `ConsistentHash` (Maglev) on SourceIP, Headers or Cookie; path not listed |
