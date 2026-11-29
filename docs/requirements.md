# Requirements

What cachedaddy must do. Each item is numbered so designs, tests and pull requests can cite it
(`R12`). [design.md](design.md) says how; [decisions.md](decisions.md) says why.

cachedaddy is a read-through download cache for package managers, registries and CI. A client
points its ecosystem's standard setting at cachedaddy; cachedaddy fetches from the configured
upstream on a miss, stores the bytes once, and serves every later request from its own storage.
Nothing about any one network (names, addresses, upstreams, credentials) is built in: all of it
is configuration.

## Ecosystems

Every ecosystem below is in scope from the first design. Each is a cache type in the
configuration; a deployment runs any number of caches of each type.

| # | Ecosystem | Protocol specifics |
|---|---|---|
| R1 | OCI registry | Pull-through of the distribution API for any number of upstream registries. Docker Hub can sit at the root, because dockerd's `registry-mirrors` takes no path; others under `/<registry>/`. Manifests are stored and served with their upstream digest unchanged. Tag lookups are fresh for minutes; digests are immutable. Read-only (no push). Upstream credentials per registry, so a rate-limited registry is asked once. A manifest pulled only by digest is kept like a tagged one. |
| R2 | apt | A mirror by path (`/ubuntu`, `/debian`, ...), never a forward proxy: no `CONNECT`, no client-chosen host. Plain HTTP as well as HTTPS, because minimal images have no CA bundle; apt's signed `InRelease` makes HTTP safe. An ordered list of upstreams per path, failing over on an index error. Index files fetched whole, never by `Range`. The last good index is served when every upstream fails. |
| R3 | npm | Registry protocol, read-only. Tarball URLs in package metadata are rewritten to the cache. `npm audit` is forwarded. Metadata is refreshed conditionally (ETag) and never rewritten whole on every request. Works for npm, pnpm (all versions, including those that read only `pnpm_config_*`), corepack, Yarn 1 and Yarn 2+. |
| R4 | PyPI | Simple index in HTML (PEP 503) and JSON (PEP 691), with upload times (PEP 700) so resolvers' "exclude newer" options work. File links point through the cache, keeping each `#sha256=` fragment. Any number of extra indexes as their own caches (for example a PyTorch or NVIDIA index), with absolute links in their pages rewritten to the cache. |
| R5 | Maven | Pull-through of any Maven 2 layout repository (Maven Central, a plugin portal, a vendor repository). Release artefacts are immutable. `maven-metadata.xml` (group, artifact and SNAPSHOT version level) is mutable and fresh for minutes. SNAPSHOT versions and their timestamped files are mutable. `.md5`, `.sha1`, `.sha256` and `.sha512` files are served beside each artefact, and an artefact is verified against an upstream checksum when one exists. A 404 is cached briefly, since build tools probe many repositories. |
| R6 | Go modules | GOPROXY protocol: canonical `.info`, `.mod`, `.zip` immutable; `@v/list`, `@latest` and non-canonical queries short-lived. The checksum database proxied under `/sumdb/<name>/`, with `/sumdb/<name>/supported` answered by the cache, so `go` verifies through the proxy. No `,direct` fallback is needed or implied. |
| R7 | crates | Sparse index under `/index/`, fresh for about a minute; `/index/config.json` synthesised with `dl` pointing at the cache; crate files immutable. |
| R8 | Composer | Packagist metadata (`packages.json`, `/p2/`) short-lived; `packages.json` rewritten to name the cache and a dist mirror; dist archives for GitHub-hosted packages fetched from codeload by commit, so no API token or rate limit applies. Other archives 404, and Composer falls back by its own design. |
| R9 | git smart-HTTP | Clone and fetch through the cache: `info/refs` short-lived, packs cached so repeated clones of the same commits are served locally. Read-only (no push). |
| R10 | codeload | Repository archives by ref or commit (`tar.gz`, `zip`); by commit immutable, by branch short-lived. |
| R11 | GitHub Actions cache | The runner's cache API (the results service's cache calls). Uploads of any size. Every request's job token is validated against GitHub's signing keys, and caches are scoped to repository and branch by GitHub's rules. Calls the cache does not implement (artifacts) are forwarded to GitHub. Its data is written by CI, so it cannot be refetched (R46). |
| R12 | Sigstore TUF | TUF metadata and targets: versioned metadata and hashed targets immutable, `timestamp.json` and unversioned roles short-lived. The cache does not read a document's `expires`: how stale a copy it serves is bounded by `metadata_ttl` while upstream is reachable and by `fetch.stale_if_error` while it is not, and operators keep `stale_if_error` below the repository's signing period (the repository signs a new timestamp once less than that remains before the current one's `expires`), so a copy served stale has not expired. |
| R13 | Generic HTTP | Any upstream host, with an allowlist of path patterns per cache and 404 for anything else. Freshness per pattern (immutable or N minutes). Upstream redirects followed by the cache and the result keyed by the client's URL, so signed storage URLs that change every time still hit. Covers browser downloads (Playwright), release downloads (GitHub, Node, Go, HashiCorp, Helm), conda packages and repodata, Alpine packages and indexes, PECL archives, and tool version lists such as mise's (short freshness). |

A cache type may synthesise or rewrite a small document (R4, R6, R7, R8). It never alters an
artefact's bytes.

## Client contract

- **R14.** Each ecosystem's standard configuration knob works unchanged: dockerd
  `registry-mirrors`, containerd/BuildKit `hosts.toml` and image references; apt `sources.list`;
  `npm_config_registry`, `pnpm_config_registry`, `COREPACK_NPM_REGISTRY`,
  `YARN_NPM_REGISTRY_SERVER`; `PIP_INDEX_URL`, `UV_DEFAULT_INDEX`, `[[tool.uv.index]]`; Maven
  `settings.xml` `<mirror>`; Gradle `repositories { maven { url = ... } }`; `GOPROXY`; cargo
  `[source]` replacement; Composer `repositories`; `git config url.<base>.insteadOf`;
  `ACTIONS_RESULTS_URL`; and tool mirrors such as `PLAYWRIGHT_DOWNLOAD_HOST`,
  `UV_PYTHON_INSTALL_MIRROR`, `MISE_NODE_MIRROR_URL`, `MISE_URL_REPLACEMENTS`.
- **R15.** URLs are stable. Lock files record some of them (npm, uv, yarn 1, Composer), so a path
  once served keeps working across releases.
- **R16.** Aliases: a cache answers to several names, sharing storage, and requests are counted
  per alias, so an old name can be retired once nothing uses it.
- **R17.** A failure reaches the client. Nothing falls back behind the client's back: no other
  source or path is tried for what the client asked, and once the client has a status or a
  byte, that outcome stands; the client then follows its own documented fallback, if any. An
  upstream request is repeated only where the client cannot tell it from a first try: the
  cache's configured upstreams in order (R2), the protocol's token flow after a 401, and one
  resend of a GET or HEAD whose reused pooled connection failed before any of a response
  arrived, on a new connection (a pool cannot tell a connection the upstream has just closed
  from a live one).

## Correctness

- **R18. Freshness from the protocol**, not from upstream cache headers: immutable artefacts kept
  until evicted; indexes and metadata for a per-cache, per-pattern time; expired entries
  revalidated with ETag or Last-Modified. Defaults follow each ecosystem (minutes, not seconds:
  a metadata freshness that is too short makes every install wait on upstream). Clients are
  served a `Cache-Control` of the cache's own freshness: what is left of a mutable entry's time,
  and `immutable` for an immutable one.
- **R19. Stale on failure:** when upstream errors or times out, the last good copy of an index is
  served, and the response says so.
- **R20. Ranges:** client `Range` requests served from storage, including while the object is
  still arriving. Huge artefacts fetched from upstream in parts (default 16 MiB), each part
  coalesced on its own. Volatile index files are never fetched by `Range` (some upstream caches
  answer a range of a changed file wrongly).
- **R21. Integrity is the client's:** signed indexes, checksum databases, lock-file hashes and
  checksum files are passed through unaltered. cachedaddy may fail a download; it never changes
  one. It also checks what it can (a digest in the URL, a Maven checksum, an OCI digest) and
  refuses to store a mismatch.
- **R22. Upstream hygiene:** client credentials, cookies and forwarding headers are never sent
  upstream, with one exception: the Actions cache forwards the calls it does not implement
  (artifacts) to GitHub's results service with the job's runtime token, the credential that
  service needs, to that host's own origin only (never to a redirect elsewhere); upstream TLS is verified; per-upstream connect and read timeouts; per-upstream
  credentials from configuration or files, never logged. A redirect from an upstream reaches
  only allowed hosts, and neither it nor a token request to a realm the upstream names on
  another host reaches a loopback, link-local or private address unless configured.

## Performance and coalescing

- **R23. No single point of stall.** One slow request, upstream or cache never stalls the others.
  Heavy work (parsing and rewriting a multi-MB document) runs off the request path or
  concurrently.
- **R24. Stream everything:** bodies go to the client and to storage at once; no whole file is
  buffered in memory.
- **R50. Metadata travels compressed:** documents a protocol marks compressible (packuments,
  index pages, JSON and text listings; never an archive or a blob) are fetched in any of zstd,
  brotli and gzip, stored once per coding, and served to each client in the best coding it
  accepts, or decoded as they stream for one that accepts none. An artefact's bytes are never
  coded.
- **R25. Coalesce misses:** concurrent requests for one object make one upstream fetch, and
  waiters stream what has arrived. A waiting client gets its first bytes within seconds (pip
  gives up after 15 s with no byte, uv after 30 s).
- **R26.** Coalescing also holds across replicas (R45).
- **R27. A hit is fast:** served from local storage with no upstream call while fresh, in
  milliseconds; a client's conditional request (`If-None-Match`, or `If-Modified-Since` alone)
  is answered 304 when the entry matches it.
- **R28. Bounded memory:** one configurable cap (default about 1 GiB) covers in-memory indexes,
  metadata caches and buffers. Over the cap, in-memory state is evicted; the process is never
  OOM-killed for caching.

## Storage and eviction

- **R29. Pluggable storage:** blobs and metadata are each an interface with several backends,
  chosen in configuration, in one binary.
- **R30. Stored once:** every artefact is stored once, by content, whichever caches reference it.
- **R31. Eviction:** every limit is optional and they combine freely: a global size budget (least
  recently used across everything), and per cache a maximum size and/or a maximum idle age. A
  blob shared by several caches counts toward each and is deleted only when none references it.
- **R32. Isolation:** a per-cache cap keeps one ecosystem's huge files from evicting the rest.
- **R33. Last use tracked by the cache itself,** not by filesystem access times.
- **R34. Disposable:** a cache's storage can be lost at any time and refills, except the Actions
  cache (R46). No backup is required.

## Observability

- **R35. Metrics with latency:** per cache and ecosystem: requests by status, hit, miss,
  coalesced, stale; bytes served and fetched; request and upstream durations as histograms;
  evictions; storage used. Plus process metrics.
- **R36. Signals:** structured logs (one access line per request, with trace id) to stdout;
  Prometheus `/metrics`; a JSON stats API; OpenTelemetry traces, metrics and logs over OTLP;
  logs to Loki; errors and panics to Sentry. Traces have child spans for lookup, upstream fetch
  and write, and propagate W3C trace context upstream.
- **R37. Local by default:** with no observability configuration, only stdout logs, `/metrics`
  and the stats API are on, and nothing leaves the machine. Exporters never sit on a request's
  critical path: bounded queues, dropped with a counter when full.
- **R38. Stats history built in:** hourly and daily roll-ups per cache, per group (package, image,
  module, crate...) and per named client address prefix, with configurable retention (defaults:
  hourly for 7 days, daily for 90 days). The stats API serves 24 h, 7 d and 30 d summaries, the
  time series, top groups and clients, and storage per group. No log scraping, no extra service.

## Operations

- **R39. Restart without loss:** configuration reload does not restart the process; a binary
  upgrade or shutdown finishes in-flight downloads within a grace period. Startup is fast (no
  full storage scan before serving).
- **R40. Health:** separate liveness, readiness and startup endpoints; readiness drops while
  draining or while a storage backend is unreachable.
- **R41. One configuration file** defines listeners and every cache (type, names, upstreams, path
  rules, freshness, limits, access), with environment overrides for secrets and containers, and
  any secret readable from a file instead (systemd credentials, Kubernetes and Docker secrets).
  Secrets managers (OpenBao, Infisical, prick) reach it by those two routes, with no plugin.
- **R49. Metadata survives upgrades:** each metadata store records its schema and format
  version; a portable export and import moves metadata between versions and backends, so an
  embedded store's incompatible format change is an offline export, upgrade, import.

## Security and access

- **R42. Anonymous by default,** limited by source-address allowlists per listener or per cache.
  Optional client authentication per cache: static bearer or basic tokens and each protocol's own
  scheme (registry token login, npm `_authToken`, pip basic auth). The Actions cache always
  validates job tokens.
- **R43. Read-only surface:** the only writable endpoint is the Actions cache. No admin API
  without authentication; the stats API is read-only.
- **R44. TLS built in:** certificate files or ACME, with HTTP-01 and DNS-01 (for wildcards). It
  also runs plain HTTP behind any proxy, trusting forwarded headers only from configured proxy
  addresses.

## Deployment shapes

- **R45. Two first-class shapes, one binary and schema.** (a) Single node: one process, local disk,
  systemd, TLS by itself. This shape ships and is tested first. (b) Replicated: N stateless
  replicas behind a load balancer, sharing an S3-compatible blob store and PostgreSQL; a replica
  can be added, killed or rescheduled at any time, and N concurrent misses still make one
  upstream fetch.
- **R46. The Actions cache's data** lives in the shared backend when replicated; losing it on a
  single node is an accepted, documented loss.
- **R47. Container contract** (for replicas): a small, signed (GitHub artifact attestations),
  non-root OCI image with a read-only root filesystem; configuration from file and environment;
  SIGTERM stops accepting, drains in the grace period, then exits; resource limits honoured.

## Pluggability

- **R48. Pluggable throughout.** Protocols, blob stores, metadata stores, coordination, auth
  schemes and the Actions job-token validator, ACME DNS-01 providers, telemetry exporters and
  eviction policies each sit behind a trait. At compile time every plugin is a Cargo feature
  (the default build has all); at run time configuration instantiates any number of instances
  (two npm caches with different upstreams, several generic HTTP caches). A new ecosystem is a
  new crate and one registry line, with no core change. Every plugin passes its trait's shared
  conformance suite.
