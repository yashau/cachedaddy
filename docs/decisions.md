# Decisions

The owner's decisions, newest last. Each is final until a new entry replaces it.
[design.md](design.md) applies them.

| Date | Decision | Why |
|---|---|---|
| 2026-11-28 | A personal open-source project, MIT, in its own repository; nothing of any one deployment built in. | Anyone's network should be able to run it; every name, upstream and credential is configuration. |
| 2026-11-28 | One binary on one VM with local disk and systemd is first class; many replicas behind a load balancer use the same binary and schema. | Small sites need no cluster; large ones scale out. |
| 2026-11-28 | Single node first: that shape ships and is tested first; shared backends and replicas are designed in from the start and may follow. | Prove the cache where it is simplest. |
| 2026-11-28 | Storage is pluggable: blobs and metadata are each a trait with several backends. Shared: any S3-compatible store and PostgreSQL. | Use whatever storage a site has; PostgreSQL can also hold leases, so no third store. |
| 2026-11-28 | Observability built in: `/metrics`, OTLP (metrics, traces, logs), Loki, Sentry; each optional. | Diagnosis needs per-request latency, not log scraping. |
| 2026-11-28 | Rust. | No stop-the-world GC; async I/O suits streaming and coalescing. |
| 2026-11-29 | Every ecosystem in the first design ("everything including the kitchen sink"). | One storage, coalescing, eviction and metrics path for all. |
| 2026-11-29 | Every protocol implemented natively, including the OCI registry and the Actions cache; ordinary crates for formats are fine. | Fronting other servers keeps their memory, stalls and separate stats. |
| 2026-11-29 | Content-addressed blobs: each file stored once under its SHA-256. | Dedupes across ecosystems, matches OCI digests, gives integrity checks; costs hashing while streaming and reference counts. |
| 2026-11-29 | Metadata: redb for a single node, PostgreSQL for shared, behind one trait with one conformance suite; in-memory hot index; batched last-used touches. | SQLite was judged not fast enough; one suite stops the backends drifting. |
| 2026-11-29 | Cross-replica coalescing by a short PostgreSQL lease; in-process coalescing always; consistent-hash routing only as an optimisation. | No dependency on a particular proxy. |
| 2026-11-29 | TLS built in (rustls, cert files or ACME DNS-01 and HTTP-01), a proxy optional; forwarded headers trusted only from configured proxies. | A single VM runs the binary alone. |
| 2026-11-29 | Observability defaults: stdout logs, `/metrics` and the stats API on; OTLP, Loki and Sentry only when configured. | Nothing leaves the machine unless asked. |
| 2026-11-29 | Memory bounded by one configurable cap (default about 1 GiB); everything streams. | Over the cap, state is evicted, never an OOM. |
| 2026-11-29 | Eviction: global budget (LRU), per-cache max size and/or idle age, any combination; a shared blob is deleted only when no cache references it. | "Any combination." |
| 2026-11-29 | Access: anonymous by default with address allowlists; optional per-cache auth including each protocol's native scheme; Actions cache always validates job tokens. | Safe on a private network, usable on a wider one. |
| 2026-11-29 | Cover traffic usually left uncached: git smart-HTTP, codeload, Sigstore TUF, tool version lists, extra PyPI indexes. | All of it. |
| 2026-11-29 | Maven added: pull-through of Maven repositories, Maven Central first. | A major ecosystem missing from the first list. |
| 2026-11-29 | Metric names: OpenTelemetry semantic conventions where they exist (`http.server.request.duration`, `http.client.request.duration`); `cachedaddy.*` for cache-specific metrics, by cache and ecosystem; the standard Prometheus translation on `/metrics`. | Standard dashboards work; nothing is invented that already has a name. |
| 2026-11-29 | Stats history built in: hourly and daily roll-ups in the metadata store per cache, group and named client prefix (defaults: hourly 7 days, daily 90 days), served by the JSON stats API. | No extra service for history. |
| 2026-11-29 | Every PR runs the blob and metadata conformance suites against real servers in CI (filesystem, S3, redb, PostgreSQL); integration and end-to-end tests on dedicated test VMs; the S3 suite against a Ceph RGW before a release. | Backends must not drift, and a mock S3 hides real behaviour. |
| 2026-11-29 | RustFS for local S3 testing; never MinIO. | Apache-2.0 and released as versioned binaries; MinIO's community edition is archived and source-only. |
| 2026-11-29 | Pluggable throughout: protocols, blob and metadata stores, coordination, auth, DNS-01 providers, exporters and eviction policies are plugins behind traits; each plugin a Cargo feature, all in the default build; any number of instances from configuration; a new ecosystem needs no core change. | Builds and deployments take only what they need, and ecosystems are added without touching the core. |
| 2026-11-29 | Plugins are in-tree only for now: Rust crates compiled in, no dynamic or WASM loading; the traits stay shaped so an out-of-tree loader can be added later. | Keep the first version simple without closing that door. |
| 2026-11-29 | Composer archives go through the cache as the repository's preferred dist mirror (`packages.json` `mirrors`), each found in its package's cached metadata by a plan that depends on another cached document (a core feature any protocol may use); `/p2/` metadata and every `dist.url` stay upstream's. Replaces the first version's rewritten `dist.url`s. | A lock resolved through the cache keeps upstream's URLs and installs without the cache; a lock made directly moves onto the cache with `composer update --lock`. R8 as written. |
| 2026-11-29 | TUF (R12): the cache does not read `expires`. Staleness is bounded by `metadata_ttl` while upstream is reachable and by `fetch.stale_if_error` while it is not; operators keep `stale_if_error` below the repository's signing period. Keeps #39's behaviour and replaces R12's "never served past their `expires`". | The core reads no body to judge freshness, and every TUF client refuses an expired timestamp as a freeze anyway, so a copy past its `expires` verifies nothing; a bound in configuration keeps one path for every protocol. |
| 2026-11-29 | The container image is signed with GitHub artifact attestations (`actions/attest`, verified with `gh attestation verify`), not cosign keys. The repository becomes public at release, before the first `v*` tag. | No key to keep: Sigstore issues the workflow a short-lived certificate. The owner's account is GitHub Pro, where attestations work only in public repositories. |
