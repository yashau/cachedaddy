# Design

How cachedaddy meets [requirements.md](requirements.md) (cited as `R<n>`). The choices behind it
are in [decisions.md](decisions.md); what is still open is in
[open-questions.md](open-questions.md). Read this before changing the architecture.

## Shape

One binary. A shared core does everything that is the same for every ecosystem: listening, TLS,
routing, access, coalescing, storage, freshness, eviction, metrics. Each ecosystem is a protocol
module: it parses its requests, decides what is immutable and what expires, and rewrites the few
documents that must name the cache. Two traits hide storage: a blob store for bytes and a
metadata store for everything else. A backend is a configuration choice, not a build.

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

## A request, end to end

1. **Accept.** A listener accepts TCP, with TLS if configured. The client address is the socket
   peer, or the forwarded header's value when the peer is a configured trusted proxy (R44).
2. **Route.** The router picks one cache by Host and the longest matching path prefix. Unknown
   names and paths get 404. Aliases are extra names on the same cache (R16).
3. **Admit.** Source-address allowlists, then the cache's auth if it has any (R42).
4. **Classify.** The protocol module turns the request into a cache key and a class:
   *immutable* (kept until evicted), *mutable* (fresh for a TTL, then revalidated), *synthesised*
   (built by the module, e.g. crates' `config.json`), *pass-through* (forwarded uncached, e.g.
   `npm audit`, Actions artifacts) or *write* (Actions cache uploads). A path no rule allows is 404
   (R13).
5. **Look up.** The hot index maps the key to an entry: blob hash, size, headers to replay,
   validators (ETag, Last-Modified), fetched-at. A fresh entry is served from the blob store,
   honouring `Range` (R20). The entry's last-used time is marked in memory (see *Touches*).
6. **Miss or stale.** The coalescer finds or starts the one fetch for this key (R25). Every
   waiter streams from that fetch's spool as bytes arrive.
7. **Fetch.** The fetcher strips client credentials, cookies and forwarding headers, verifies
   upstream TLS, applies per-upstream timeouts, follows redirects itself and keys the result by
   the client's URL (R13, R22). A stale entry is revalidated with its validators; a 304 just
   renews the entry. Upstream failure with a stale copy present serves the copy, marked stale
   (R19). Huge objects are fetched in parts (default 16 MiB), each coalesced on its own (R20).
8. **Tee.** The body goes, chunk by chunk, to a SHA-256 hasher, a local spool file and every
   waiter. Nothing is buffered whole (R24). Rewritten documents (npm, PyPI pages, Composer) are
   parsed and rewritten on a blocking-task pool, never on the request's async thread (R23).
9. **Commit.** If an expected digest is known (OCI digest, `#sha256=`, Maven checksum file), the
   hash must match or the object is discarded and the client gets an error (R21). The blob is
   written under its hash, a no-op if it already exists, then one metadata transaction records
   the entry and the reference.
10. **Record.** Access log line, metrics, trace spans and the stats accumulator are updated off
    the request path (R35-R38).

## Blob store

Content-addressed: every object is stored once under its SHA-256, whichever caches reference it
(R30). Keys are `sha256/<2 hex>/<2 hex>/<64 hex>`.

| Operation | Contract |
|---|---|
| `put(hash, size, stream)` | Writes the object under its hash. Idempotent: same hash, same bytes, so concurrent puts are safe without conditional writes. |
| `get(hash, range)` | Streams the object or a byte range. |
| `head(hash)` | Size, or absent. |
| `delete(hash)` | Removes it; absent is success. |
| `list(prefix)` | For the orphan sweep only. |

The hash is known only at the end of a download, so every fetch spools to local disk first (the
spool is also what waiting clients read). Then:

- **Filesystem** (first): the spool file is fsynced and renamed into place, atomic on one
  filesystem.
- **S3-compatible** (second): uploaded from the spool by multipart upload once the hash is known;
  when the digest is known in advance (OCI, PyPI, Maven), the upload streams alongside the
  download. The spool is a bounded scratch directory.

Other backends (Azure Blob, GCS, WebDAV) fit the same trait later.

## Metadata store

One trait, two backends: **redb** for a single node, **PostgreSQL** for replicas. It holds:

| Data | Notes |
|---|---|
| Entries | cache id + key -> blob hash, headers, validators, fetched-at, last-used |
| Blobs | hash -> size, reference count, last-used, orphaned-at |
| Leases | key -> owner replica, its internal address, expires-at (PostgreSQL only) |
| Stats roll-ups | hourly and daily buckets (see *Stats history*) |
| Actions cache | cache records, scopes, upload state |
| ACME state | account key and certificates, so replicas share one certificate |

Each write that changes references (add an entry, replace it, evict it) is one transaction that
adjusts reference counts, so a count cannot drift.

**One conformance test suite** lives with the trait and runs against every backend, so redb and
PostgreSQL cannot drift: transactions and reference counts, eviction queries, leases, stats
roll-ups and retention, Actions cache records.

**Hot index.** An in-memory, bounded map of recently used entries answers most hits without
touching the store. The store mostly sees misses and periodic flushes.

**Touches.** Last-used times are collected in memory and flushed in one batch every 60 s
(configurable). A crash loses at most one interval of touches, which only makes eviction a little
early (R33).

**Memory cap.** One budget (default about 1 GiB, R28) is shared by the hot index, metadata caches,
rewrite buffers and in-flight buffers. Over budget, the hot index shrinks first; a document too
large to rewrite inside the budget is an error, never an OOM.

## Coalescing

- **In-process, always.** A map from key to the in-flight fetch. The first request starts it;
  others subscribe and read the spool from the start, following a watermark of bytes written.
  A failed fetch fails its waiters, who may retry once.
- **Across replicas.** The first replica to miss inserts a lease row (key, owner, internal
  address, expiry of about 30 s) and renews it while fetching. A replica that finds a live lease
  streams the object from the owner's internal endpoint while it is in flight, or from the blob
  store once committed. An expired lease is taken over. A lease table is used rather than
  advisory locks, because an advisory lock is tied to one pooled connection.
- **Consistent-hash routing** at the load balancer is an optional optimisation: when it sends one
  key to one replica, the lease is uncontended. Nothing depends on it.

## Eviction

An evictor task runs every few minutes and when a budget is crossed. Every limit is optional and
they combine freely (R31):

| Limit | Scope | Action |
|---|---|---|
| Idle age | per cache | drop entries unused for longer |
| Max size | per cache | drop the cache's least recently used entries until under; a shared blob counts in full toward each cache |
| Global budget | everything | drop the least recently used blobs, with every entry referring to them |

Dropping an entry decrements its blob's count. A blob at zero is marked orphaned and deleted
after a grace period (default 10 min) if still at zero, so a commit racing with eviction cannot
lose its bytes. The Actions cache follows its own age and size limits (R11).

## Protocol modules

A module supplies: its configuration section; request parsing into key and class; freshness
defaults; optional synthesised or rewritten documents; optional digest expectations; and its
grouping for stats (package, image, module...). Defaults below are configurable per cache.

| Module | Immutable | Mutable (default TTL) | Synthesised or rewritten |
|---|---|---|---|
| oci | blobs and manifests by digest | tags (10 min) | none; digests preserved |
| apt | `pool/` files | indexes (2 min), fetched whole, ordered upstream failover | none |
| npm | tarballs | packuments (30 min, ETag) | tarball URLs |
| pypi | files | index pages (10 min) | links to the cache, `#sha256=` kept; upload times |
| maven | release artefacts and checksums | `maven-metadata.xml`, SNAPSHOT files (10 min); 404s (2 min) | none |
| go | canonical `.info/.mod/.zip`, sumdb tiles | lists, `@latest`, sumdb `latest` (10 min) | `/sumdb/<name>/supported` |
| crates | crate files | sparse index (1 min) | `config.json` |
| composer | dists by commit | `packages.json`, `/p2/` (10 min) | `packages.json`, dist mirror via codeload |
| git | packs for a given want/have set | `info/refs` (1 min) | none |
| actions | committed entries | n/a (written by CI) | none; JWT validation |
| tuf | versioned metadata, targets | `timestamp.json` etc., never past `expires` | none |
| http | per pattern | per pattern (10 min) | none |

Codeload tarballs, mise's version lists and other plain downloads are presets of the generic
`http` module. The Maven module verifies an artefact against the strongest checksum file the
upstream offers before committing it.

## TLS and access

- **TLS** with rustls via tokio-rustls, from certificate files or ACME. ACME uses instant-acme,
  whose challenge types include HTTP-01, DNS-01 and TLS-ALPN-01. DNS-01 providers first:
  Cloudflare (its HTTP API) and RFC 2136 dynamic update. HTTP-01 is answered on the port-80
  listener. A renewed certificate is swapped in without a restart.
- **Behind a proxy**, listeners run plain HTTP; forwarded headers are trusted only from
  configured proxy addresses.
- **Access**: anonymous by default; allowlists of address prefixes per listener and per cache;
  optional per-cache auth (static bearer or basic tokens, and the protocol's own scheme: registry
  token login, npm `_authToken`, pip basic auth). Credentials are compared in constant time and
  never logged.
- **Actions cache**: every request's job token (a JWT) is verified against GitHub's published
  keys (fetched and cached), and its claims scope the request to repository and branch.

## Observability

| Signal | Default | When configured |
|---|---|---|
| Logs | JSON (or pretty) to stdout, one access line per request with trace id | OTLP logs; Loki |
| Metrics | Prometheus `/metrics`; JSON stats API | OTLP metrics |
| Traces | off | OTLP, sampling configurable; W3C context sent upstream |
| Errors | logged | Sentry, with module, upstream and trace id; panics caught |

Nothing leaves the machine unless configured (R37); standard `OTEL_*` variables are honoured.
Exporters sit behind bounded queues and drop with a counter when full.

**Metric names.** OpenTelemetry semantic conventions where they exist:
`http.server.request.duration` and, for upstream calls, `http.client.request.duration`
(histograms in seconds, with `http.request.method`, `http.response.status_code`, `url.scheme`,
`server.address`, `error.type` as the conventions require). Everything cache-specific is
`cachedaddy.*` (hits, misses, coalesced, stale, bytes served, upstream bytes, evictions,
storage used), with `cache` and `ecosystem` attributes. `/metrics` uses the standard
OpenTelemetry-to-Prometheus translation: dots become underscores, the unit is suffixed and
counters end in `_total`, e.g. `http_server_request_duration_seconds`.

**Stats history** (R38). Each request adds to an in-memory accumulator keyed by hour, cache,
group and named client prefix. It is flushed every minute as upserts through the metadata trait;
daily buckets are derived, and buckets past retention are pruned. The JSON stats API reads only
these roll-ups and the storage counters, so history needs no other service.

## Configuration

TOML, one file, with environment overrides (`CACHEDADDY_` plus the key path, `__` between levels)
for secrets and containers. Validated in full before use; a bad reload is rejected and the old
configuration keeps running. Reload on SIGHUP, without restarting the process.

```toml
[[listener]]
address = "[::]:443"
tls = { acme = { domains = ["*.cache.example.org"], dns01 = "cloudflare" } }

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
```

## Shutdown, restart and health

- SIGTERM: readiness goes false, listeners stop accepting, in-flight downloads run to completion
  within the grace period (hyper-util's graceful shutdown), touches and stats are flushed, then
  the process exits (R39).
- Startup serves at once: the hot index fills lazily; no storage scan blocks serving.
- `/livez`, `/readyz` and `/startupz` on an admin listener; readiness also requires the blob and
  metadata backends to answer (R40).

## Deployment

- **Single node, first class:** one VM, a systemd unit, local disk for blobs, redb for metadata,
  TLS built in. This ships and is tested first.
- **Replicas, later:** the same binary as a non-root container, blobs in any S3-compatible store,
  metadata and leases in PostgreSQL, a small scratch volume for spools, probes as above. Envoy is
  one example front: its ring hash and Maglev load balancers are consistent hashing, keyed by a
  route hash policy (header, cookie, connection properties, query parameter or filter state); a
  header key can be regex-rewritten. Envoy Gateway's BackendTrafficPolicy offers consistent hash
  (Maglev) on source IP, headers or cookie.

## Workspace layout

| Crate | Holds |
|---|---|
| `cachedaddy` | the binary: configuration loading, wiring, signals |
| `cachedaddy-core` | router, request pipeline, protocol module trait, coalescer, fetcher, freshness, hot index, memory budget, eviction, stats accumulator |
| `cachedaddy-blob` | blob-store trait and its conformance suite |
| `cachedaddy-blob-fs`, `cachedaddy-blob-s3` | blob backends |
| `cachedaddy-meta` | metadata trait and its conformance suite |
| `cachedaddy-meta-redb`, `cachedaddy-meta-pg` | metadata backends |
| `cachedaddy-tls` | rustls setup, ACME, DNS-01 providers |
| `cachedaddy-telemetry` | logs, metrics, traces, Loki, Sentry, stats API |
| `cachedaddy-proto-{http,oci,apt,npm,pypi,maven,go,crates,composer,git,actions,tuf}` | one per protocol |

Why: each backend and protocol depends only on the traits in `core`, `blob` and `meta`, so
protocols are built in parallel without touching each other; a backend's heavy dependencies
(the S3 client, the PostgreSQL driver) stay out of crates that don't need them and can sit behind
cargo features; conformance suites ship with the trait, so every backend runs the same tests.

## Testing

- **Unit and in-process tests** in every crate, in the gate (`mise run ci`).
- **Conformance suites** against every backend on every PR: filesystem and S3; redb and
  PostgreSQL. CI starts a pinned RustFS (local S3-compatible server) and a pinned PostgreSQL on
  GitHub's runners. Before a release the S3 suite also runs against a Ceph RGW.
- **Integration and end-to-end tests** (real clients: docker, apt, npm, pip, mvn, go, cargo,
  composer, git, the Actions runner) run on dedicated test VMs, never on the development machine.

## Build order

1. **Core**, in sequence: configuration schema, listeners, router, blob trait + filesystem, meta
   trait + redb, both conformance suites, fetcher, coalescer, freshness, eviction, logs and
   `/metrics`.
2. **Generic HTTP**, the first protocol: it exercises every core path (allowlists, redirects,
   ranges and parts, stale on failure).
3. **In parallel**, one crate each, so they do not collide: oci, apt, npm, pypi, maven, go,
   crates, composer, git, tuf, actions; and beside them ACME, the S3 and PostgreSQL backends,
   OTLP/Loki/Sentry, the stats API.
4. **Replicas:** leases, inter-replica streaming, the container image and a chart.

## Crates considered

Checked on 2026-11-29 against crates.io (latest stable release and its date) and each crate's
docs.rs page or repository. Only what is listed here was verified.

| Crate | Version (released) | Verified | Role |
|---|---|---|---|
| tokio | 1.54.1 (2026-10-21) | features `rt-multi-thread`, `net`, `fs`, `signal`, `sync` | runtime |
| hyper | 1.13.0 (2026-11-23) | features `server`, `client`, `http1`, `http2` | HTTP |
| hyper-util | 0.1.21 (2026-09-24) | `server-graceful` feature; `server::graceful::GracefulShutdown` | server glue, graceful drain |
| tower, tower-http | 0.5.3 (2026-01-12), 0.7.1 (2026-08-31) | `timeout`, `limit`, `trace`, `sensitive-headers` features | middleware |
| axum | 0.8.9 (2026-04-14) | maintained (tokio-rs); `json`, `query` features | only for the stats and admin API, if it helps |
| rustls, tokio-rustls | 0.23.46 (2026-10-14), 0.26.6 (2026-09-28) | `aws-lc-rs` and `ring` providers, `tls12` | TLS |
| instant-acme | 0.8.5 (2026-02-24) | async RFC 8555 client on tokio; challenge types Http01, Dns01, TlsAlpn01; ARI renewal info | ACME |
| rustls-acme | 0.15.4 (2026-08-11) | TLS-ALPN-01 or HTTP-01 only, no DNS-01 | rejected: no wildcards |
| hickory-proto | 0.26.4 (2026-11-24) | `op::update_message`: create, append, delete; TSIG **not** found | RFC 2136 (TSIG open) |
| redb | 5.0.0 (2026-11-18) | pure Rust, ACID, MVCC readers beside a writer, crash-safe; no file-format stability promise | single-node metadata |
| sqlx | 0.9.1 (2026-11-18) | PostgreSQL, `runtime-tokio`, `tls-rustls`, `PgPool`, `migrate!` | shared metadata |
| tokio-postgres | 0.7.18 (2026-06-12) | maintained; lower level | alternative to sqlx |
| object_store | 0.14.2 (2026-09-15) | local filesystem and S3 (`with_endpoint`, `with_allow_http`, path style), range reads (`GetOptions::with_range`), `WriteMultipart` streaming upload, `PutMode` conditional puts | S3 blob backend |
| opendal | 0.59.5 (2026-10-18) | fs and s3 services, `read_with().range()`, chunked concurrent writers; docs.rs build of 0.59.5 failed | alternative |
| sha2 | 0.11.2 (2026-11-25) | RustCrypto, maintained | SHA-256 |
| tracing, tracing-subscriber | 0.1.44 (2025-12-18), 0.3.23 (2026-03-13) | `json`, `env-filter`, `fmt` features | logs |
| opentelemetry, opentelemetry-otlp, tracing-opentelemetry | 0.33.1, 0.33.1 (2026-10-09), 0.34.0 (2026-09-23) | OTLP over gRPC (`grpc-tonic`) and HTTP (`http-proto`, `http-json`); traces, metrics, logs | OTLP |
| opentelemetry-prometheus | 0.33.1 (2026-10-09) | exports OTel instruments to a Prometheus registry; dots to underscores and `_total` shown; unit suffixes not documented | `/metrics` (to test) |
| prometheus-client | 0.26.0 (2026-11-11) | official Prometheus client | fallback for `/metrics` |
| tracing-loki | 0.2.7 (2026-05-04) | tracing layer shipping to Loki from a background task; batching and drop behaviour not documented | Loki (to test) |
| sentry | 0.49.6 (2026-11-16) | `panic` (default), `tracing`, `tower` features; `rustls` transport | errors |
| jsonwebtoken | 12.0.0 (2026-11-13) | `DecodingKey::from_jwk`, `from_rsa_components`; `jwk` module | Actions job tokens |
| oci-spec | 0.10.0 (2026-05-27) | `image` (`ImageManifest`, `ImageIndex`, `Descriptor`, `Digest`), `distribution` | OCI types |
| toml | 1.2.3 (2026-11-25) | `serde`, `parse` features | configuration |
| figment | 0.10.19 (2024-05-17) | no release since 2024 | rejected |

Also checked on 2026-11-29:

| Subject | Verified |
|---|---|
| RustFS (local S3 for CI) | Apache-2.0; releases 1.0.0 (2026-09-16) to 1.0.7 (2026-11-26), every one to three weeks; versioned linux x86_64 gnu and musl zips with a SHA-256 digest on GitHub; not in the aqua registry. Its S3 compatibility matrix lists ListObjectsV2, multipart create/upload/complete/abort, range and conditional reads, conditional writes as supported; its tests cover `If-None-Match: *` on PutObject and CompleteMultipartUpload. Uploads slower than 64 KiB per 60 s are refused. |
| OpenTelemetry HTTP metrics | `http.server.request.duration` and `http.client.request.duration` are stable histograms in `s`; the other HTTP metrics are in development |
| OTel to Prometheus | unit suffix added (`s` -> `seconds`), `_total` on monotonic sums, invalid characters to `_` |
| Maven | repository layout (`groupId` as path, `artifactId/baseVersion/artifactId-version[-classifier].ext`); `maven-metadata.xml` at group (plugins), artifact (versions) and SNAPSHOT version level, deployed with checksums; MD5, SHA-1, SHA-256, SHA-512 checksum files beside each file; `settings.xml` `<mirror>`/`<mirrorOf>`; Gradle `repositories { maven { url = ... } }` |
| Envoy | ring hash and Maglev are consistent hashing; route hash policy sources and header `regex_rewrite`. The cache filter page states no stability status. |
| Envoy Gateway | BackendTrafficPolicy `ConsistentHash` (Maglev) on SourceIP, Headers or Cookie; path not listed |
