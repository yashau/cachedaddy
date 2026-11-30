<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.png">
    <img src="docs/assets/logo.png" alt="cachedaddy: a relaxed dad with glasses and a moustache, arms crossed, leaning on a big cardboard box above the Cachedaddy wordmark" width="480">
  </picture>
</h1>

<p align="center">
  <strong>Let cachedaddy speed up your CI/CD.</strong><br>
  One small Rust binary that caches every package, image and download your builds pull.
</p>

<p align="center">
  <a href="https://github.com/yashau/cachedaddy/actions/workflows/ci.yml"><img src="https://github.com/yashau/cachedaddy/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-blue.svg" alt="Licence: MIT"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-1.100%2B-orange.svg?logo=rust" alt="Rust 1.100+"></a>
</p>

---

Every CI job starts the same way: download the internet. The same npm tarballs, the same wheels,
the same base image layers, the same Go modules, again and again, from registries that rate
limit you and networks that hiccup at the worst moment.

cachedaddy sits between your fleet and those upstreams. Point each client's standard setting at
it; the first request fetches from upstream, stores the bytes once, and every later one is served
from its own storage. No client plugins, no patched package managers (one documented exception:
self-hosted Actions runners, below), and nothing about your network built in: every name,
upstream and credential is configuration.

## One binary instead of a few dozen pieces

Caching everything a CI fleet uses has traditionally meant running one tool per ecosystem and
gluing them together. Those tools are good at what they do; cachedaddy's bet is that one core
doing storage, coalescing, eviction, TLS and metrics for every protocol beats running each of
them separately, with their own memory, stalls and stats.

| You need | Traditionally | With cachedaddy |
|---|---|---|
| npm, PyPI, Go, crates, Composer, Maven mirrors | a registry proxy per ecosystem (Verdaccio, devpi, Athens, ...) | one `[[cache]]` section each |
| apt | apt-cacher-ng, approx or squid-deb-proxy | `type = "apt"` |
| Container images | a pull-through registry (distribution, Zot, Harbor) | `type = "oci"`, Docker Hub, ghcr.io, quay.io, registry.k8s.io and gcr.io by default |
| GitHub Actions cache | a separate cache server for self-hosted runners | `type = "actions"`, job tokens verified |
| Release files, browser builds, tool version lists | nginx `proxy_cache` rules and scripts | `type = "http"` with presets |
| git clones, Sigstore TUF | usually left uncached | `type = "git"`, `type = "tuf"` |
| TLS, certificates, metrics, usage history | a TLS front end, certbot hooks, log scraping | built in: ACME, `/metrics`, OTLP, a stats API |

What you get:

- **A single binary.** Rust, no garbage collector, no runtime to install. One TOML file
  configures every cache; `cachedaddy check-config` validates all of it before it runs.
- **Fast.** Concurrent misses for one object make **one** upstream fetch, and every waiter streams
  the bytes as they arrive. On the test VMs, 16 parallel cold pulls of `python:3.13-slim` made one
  upstream fetch per blob (105 other blob requests coalesced); a warm `npm ci` of 365 packages
  took about 4 s with **zero** upstream requests; a 4-core server served 12,100 cache hits of
  64 KiB a second.
- **Scalable.** One node with local disk is first class. When you outgrow it, run N stateless
  replicas on any S3-compatible store and PostgreSQL: still one upstream fetch per object, across
  all of them.
- **Safe.** Every artefact is checked against the digest its protocol publishes before it is
  stored, and its bytes are never changed. Client credentials never go upstream.

## How a request flows

```mermaid
flowchart LR
    C[Client<br/>npm, pip, docker, go, cargo, ...] --> L[Listener<br/>TLS, HTTP/1.1 + HTTP/2]
    L --> R[Router<br/>Host + path prefix]
    R --> A[Access<br/>allowlists, auth]
    A --> P[Protocol plugin<br/>key, class, rewrites]
    P --> H{Hot index}
    H -- fresh --> B[(Blob store<br/>fs or S3)]
    H -- miss or stale --> Co[Coalescer<br/>in-process + PostgreSQL lease]
    Co --> F[Fetcher<br/>SSRF guard, timeouts]
    F --> U((Upstream))
    F -- "tee: SHA-256, spool, waiters" --> B
    B --> M[(Metadata<br/>redb or PostgreSQL)]
```

Bodies stream to the client and to storage at once; nothing is buffered whole. The full walk is
in [A request, end to end](docs/design.md#a-request-end-to-end).

## Supported ecosystems

Every ecosystem is a protocol plugin, and a deployment runs any number of caches of each type
(two npm registries, five PyPI indexes, a dozen HTTP upstreams).

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| **OCI registries** | blobs and manifests by digest (kept), tags and tag lists (10 min), digests preserved | dockerd `"registry-mirrors"` (Docker Hub), containerd `hosts.toml`, or `registry.cache.example.org/docker.io/library/alpine:3.20` |
| **apt** | `pool/` files and `by-hash` indexes (kept), `InRelease` and indexes (2 min), ordered upstream failover | `deb http://apt.cache.example.org/ubuntu noble main` |
| **RPM** (dnf, yum, zypper) | packages and metadata named by checksum (kept, metadata verified against `repomd.xml`), `repomd.xml` and its signature (2 min), ordered upstream failover | `baseurl=http://rpm.cache.example.org/fedora/updates/$releasever/Everything/$basearch/` in place of `metalink=` |
| **npm** | tarballs (kept), packuments (30 min, ETag), tarball URLs rewritten | `npm config set registry https://npm.cache.example.org/` |
| **PyPI** | files and their metadata (kept, sha256-verified), project pages (10 min), extra indexes such as PyTorch's | `PIP_INDEX_URL=https://cache.example.org/pypi/simple` or `UV_DEFAULT_INDEX=...` |
| **Maven** | release artefacts and checksums (kept, verified), `maven-metadata.xml` and SNAPSHOTs (10 min) | a `<mirror>` in `settings.xml` with `<url>https://cache.example.org/maven2</url>` |
| **Go modules** | `.info`, `.mod`, `.zip` and sumdb tiles (kept), lists and `@latest` (10 min); the checksum database proxied | `GOPROXY=https://cache.example.org/go` (no `,direct` needed) |
| **crates** | crate files (kept, `cksum`-verified), sparse index (1 min), `config.json` synthesised | `[source.crates-io] replace-with = "cache"` with `registry = "sparse+https://crates.cache.example.org/index/"` |
| **Composer** | dists (GitHub archives by commit from codeload; no API token), `packages.json` and `/p2/` (10 min) | `composer config -g repos.packagist composer https://composer.cache.example.org` |
| **git** | `info/refs` (1 min), clone-shaped packs (1 h), Git LFS objects (kept, sha256-verified) and batch answers (10 min); read-only | `git config --global url."https://cache.example.org/github/".insteadOf "https://github.com/"` |
| **GitHub Actions cache** | cache service v2 entries, scoped to repository and branch by GitHub's rules | `ACTIONS_RESULTS_URL=https://actions-cache.example.org/` on a [patched runner](docs/design.md#github-actions-cache) |
| **Helm chart repositories** | charts and `.prov` files (kept, verified against the index's digest), `index.yaml` (10 min), one cache per repository | `helm repo add jetstack https://cache.example.org/helm/jetstack` |
| **Alpine apk** | packages (kept), `APKINDEX.tar.gz` (2 min), ordered upstream failover | `http://apk.cache.example.org/alpine/v3.22/main` in `/etc/apk/repositories` |
| **Sigstore TUF** | versioned metadata and hashed targets (kept), `timestamp.json` (1 min) | `cosign initialize --mirror https://cache.example.org/tuf` |
| **Generic HTTP** | any upstream, a path allowlist, freshness per pattern; presets for GitHub releases, codeload and mise's version lists | `MISE_URL_REPLACEMENTS`, `PLAYWRIGHT_DOWNLOAD_HOST`, `UV_PYTHON_INSTALL_MIRROR`, ... |

"Kept" means immutable: kept until evicted. Every freshness above is a per-cache default you can
change.

## Features

### Correctness

- **Freshness from the protocol,** not from upstream cache headers: immutable artefacts are kept,
  indexes and metadata are fresh for a per-ecosystem time, then revalidated with ETag or
  Last-Modified. Clients get a `Cache-Control` that says how fresh their copy is.
- **Verified, never altered.** A digest in the URL, an OCI digest, a PyPI `#sha256=`, a crate's
  `cksum`, an apt `by-hash` name, a Maven checksum (`.sha512` included) or npm's `integrity` from
  the cached packument: a mismatch is refused, never stored. Signed indexes, checksum databases and
  lock-file hashes pass through untouched, so your clients still verify end to end.
- **Coalescing.** Concurrent requests for one object make one fetch; waiters stream what has
  arrived, so a slow first byte never trips pip's or uv's timeout.
- **Stale on failure.** When upstream is down, the last good index is served (for up to
  `fetch.stale_if_error`, `1d` by default) and the response says so. With
  `fetch.revalidate_timeout`, a slow revalidation also leaves clients the stale copy while it
  finishes in the background.
- **Rate limits respected.** An upstream that answers 429, or 503 with `Retry-After`, is left
  alone until then, by every replica: stale copies are served, and misses get 503 with
  `Retry-After` instead of piling more requests on the upstream.
- **Denylist.** `deny = ["event-stream@3.3.6", "flatmap-stream@*"]` (and a `deny_file`, read
  again on SIGHUP): denied versions leave the listings resolvers read, and every download of one
  is refused with 403, for npm, PyPI, crates, Go and Composer; for apt, OCI, Maven and TUF,
  whose listings are signed or name no versions, every download of one is refused.
- **No surprises.** Nothing falls back behind the client's back: a failure reaches the client,
  which then follows its own documented fallback. Ranges are served from storage, even while the
  object is still arriving. Metadata travels compressed (zstd, brotli, gzip), stored once per
  coding.

### Storage

- **Content-addressed:** every file is stored once under its SHA-256, whichever caches refer to it.
- **Blobs:** local filesystem, or any S3-compatible store (AWS S3, RustFS in CI, and Ceph RGW,
  tested with the full S3 suite and end to end).
- **Metadata:** redb, embedded, for one node; PostgreSQL for replicas. Both pass one conformance
  suite, and `cachedaddy meta export` / `meta import` move metadata between versions and backends.
- **Eviction, any combination:** a global size budget (least recently used across everything),
  and per cache `max_size` and `max_idle`. A blob shared by several caches is deleted only when
  none refers to it.
- **Bounded memory:** one cap (`[limits] memory`, default `1GiB`) covers indexes, metadata caches
  and buffers.
- **Disposable:** lose the storage and it refills. The Actions cache is the one exception, since
  CI wrote it.

### Replicas

- **Stateless replicas** behind any load balancer, sharing an S3 bucket and PostgreSQL; add,
  kill or reschedule one at any time.
- **Leases with fencing tokens** (`[coordination] type = "postgres"`) make N concurrent misses on
  N replicas one upstream fetch. Consistent-hash routing is an optional optimisation, never a
  requirement.
- **Eviction safety:** commit, sweep and read leases keep one replica's sweep off blobs another is
  committing or reading; one sweeper at a time; crashed uploads' S3 multipart parts aborted by the
  store itself.
- **Streaming between replicas:** a replica that finds another already fetching streams the object
  from it while it is still arriving, over an internal listener (off by default) whose requests are
  signed with a shared-secret HMAC.
- **One history, one certificate:** stats are summed across replicas, and one replica orders each
  ACME certificate while all of them serve it.

### Security

- **SSRF guard:** a redirect, or a token realm on another host, never reaches a loopback,
  link-local or private address unless you allow it, checked on the addresses actually dialled.
- **Anonymous by default,** limited by address allowlists per listener and per cache.
- **Client authentication per cache:** static tokens (kept as SHA-256) and passwords (Argon2 or
  bcrypt, `htpasswd -B` files carry over), in whatever form each client sends: Basic, Bearer, or
  cargo's bare token. Refused credentials are rate limited per address.
- **JWT/OIDC:** a scheme that admits clients by tokens from an OIDC issuer.
- **`anonymous_from`:** per-cache address prefixes that may skip credentials, so the office
  network stays frictionless while everyone else logs in.
- **Actions job tokens** verified against GitHub's published keys on every call (or a pinned key
  set for sites without internet access), never trusted unverified.
- **Nothing of yours goes upstream:** client credentials, cookies and forwarding headers are
  stripped; upstream TLS is verified; upstream credentials come from configuration or files and
  are never logged.
- **Read-only surface:** the only writable endpoint is the Actions cache; the admin listener is
  local by default.
- **Supply chain:** no `unsafe` code in the workspace; `cargo audit` in every gate; the binary
  carries its dependency list (cargo auditable); the image is non-root, distroless, read-only,
  reproducible, and signed with GitHub artifact attestations (SLSA provenance and an SPDX SBOM).

### Operations

- **TLS built in:** certificate files, or ACME by DNS-01 (wildcards, no port 80), renewed and
  swapped without a restart, with ARI renewal windows and `_acme-challenge` CNAME delegation. DNS
  providers: RFC 2136 (TSIG), Cloudflare, Route 53 and acme-dns.
- **Observability:** JSON access logs with trace ids, Prometheus `/metrics` with OpenTelemetry
  names, and optional OTLP (traces, metrics, logs), Loki and Sentry exporters on bounded queues
  that never sit on a request's path. Nothing leaves the machine unless you configure it.
- **Stats API:** hourly and daily history per cache, per package (or image, module, crate) and per
  named client prefix, with storage per group, on `/stats` and `/stats/top`. No log scraping, no
  extra service.
- **Purge:** `POST /purge?cache=npm&prefix=<key>` on the admin listener drops a bad object (and
  every key under a prefix) at once, safely beside readers and replicas; authenticated and logged.
- **Restarts without loss:** SIGHUP reloads the configuration without restarting; SIGTERM drains
  in-flight downloads within `[shutdown] grace` (and waits until the client has every byte);
  systemd socket activation hands listening sockets over; without systemd, `serve --handover`
  starts a new binary beside the running one, which drains once the new one is ready, with no
  connection refused (Linux, `SO_REUSEPORT`).
- **systemd native:** `Type=notify-reload` readiness, reload and watchdog via `sd_notify`.
- **Health:** `/livez`, `/readyz`, `/startupz`.
- **Kubernetes:** a [Helm chart](deploy/helm/cachedaddy/README.md) for one pod on a volume or
  replicas on shared storage.
- **Secrets** from `CACHEDADDY_*` environment variables or `<key>_file` files (systemd
  credentials, Kubernetes and Docker secrets), so any secrets manager works without a plugin.

### Extensibility

Pluggable throughout. Every part is a trait in `cachedaddy-api`, every plugin a Cargo feature (the
default build has them all), and configuration builds any number of instances of each.

| Plugin kind | In the box |
|---|---|
| Protocols | oci, apt, npm, pypi, maven, go, crates, composer, git, actions, tuf, helm, http |
| Blob stores | fs, s3 |
| Metadata stores | redb, postgres |
| Coordination | in-process, postgres |
| Auth schemes | static tokens and passwords, JWT/OIDC; GitHub Actions job tokens |
| DNS-01 providers | RFC 2136 (TSIG), Cloudflare, Route 53, acme-dns |
| Exporters | otlp, loki, sentry |
| Eviction policies | budget, max-size, idle-age |

A new ecosystem is a new crate, one feature and one registry line, with no core change, and every
plugin passes its trait's shared conformance suite. Writing a DNS provider has
[its own guide](docs/dns-providers.md).

## Quick start

**Get it.** The container image is `ghcr.io/yashau/cachedaddy` (amd64 and arm64). Or build the
binary from source with the pinned toolchain:

```sh
cargo build --release --locked -p cachedaddy    # target/release/cachedaddy
```

**Configure it.** A minimal `config.toml`: npm and PyPI on one host, plain HTTP on port 8080,
blobs on disk, metadata in redb.

```toml
[[listener]]
address = "[::]:8080"

[[cache]]
name = "npm"
type = "npm"
hosts = ["localhost"]
path_prefix = "/npm"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["localhost"]
path_prefix = "/pypi"

[blob]
type = "fs"
path = "/var/lib/cachedaddy/blobs"

[metadata]
type = "redb"
path = "/var/lib/cachedaddy/metadata.redb"
```

`hosts` is the name clients use to reach the cache; use your server's name in place of `localhost`.
The user running it needs to be able to write `/var/lib/cachedaddy` (blobs, metadata and the
spool for bodies in flight).

**Run it.**

```sh
cachedaddy check-config --config config.toml    # prints it resolved, defaults filled in
cachedaddy serve --config config.toml
```

or in a container (non-root, read-only root filesystem; `/var/lib/cachedaddy` is the one
writable volume):

```sh
docker run --read-only -p 8080:8080 \
  -v cachedaddy:/var/lib/cachedaddy \
  -v "$PWD/config.toml:/etc/cachedaddy/config.toml:ro" \
  ghcr.io/yashau/cachedaddy:<version>
```

**Use it.**

```sh
npm config set registry http://localhost:8080/npm/
export PIP_INDEX_URL=http://localhost:8080/pypi/simple
npm install && pip install -r requirements.txt   # cold: fetched once; every run after: from the cache
```

The admin listener on `127.0.0.1:9464` answers `/metrics`, `/stats` and the health probes.
For TLS, aliases, limits and the rest, start from the complete, commented
[examples](docs/examples/).

## Pointing your clients at it

Each ecosystem's section in the design covers its layout, defaults, client settings and what was
tested with real clients; each example is a complete, `check-config`-tested configuration.

| Ecosystem | Reference | Example |
|---|---|---|
| OCI registries | [design: OCI registries](docs/design.md#oci-registries) | [oci.toml](docs/examples/oci.toml) |
| apt | [design: apt](docs/design.md#apt) | [apt.toml](docs/examples/apt.toml) |
| npm, pnpm, Yarn, bun | [design: npm](docs/design.md#npm) | [npm.toml](docs/examples/npm.toml) |
| pip, uv, Poetry | [design: PyPI](docs/design.md#pypi) | [pypi.toml](docs/examples/pypi.toml) |
| Maven, Gradle, sbt | [design: Maven](docs/design.md#maven) | [maven.toml](docs/examples/maven.toml) |
| Go | [design: Go modules](docs/design.md#go-modules) | [go.toml](docs/examples/go.toml) |
| cargo | [design: crates](docs/design.md#crates) | [crates.toml](docs/examples/crates.toml) |
| Composer | [design: Composer](docs/design.md#composer) | [composer.toml](docs/examples/composer.toml) |
| git | [design: git](docs/design.md#git) | [git.toml](docs/examples/git.toml) |
| GitHub Actions | [design: GitHub Actions cache](docs/design.md#github-actions-cache) | [actions.toml](docs/examples/actions.toml) |
| helm (HTTP repositories) | [design: Helm chart repositories](docs/design.md#helm-chart-repositories) | [helm.toml](docs/examples/helm.toml) |
| cosign, sigstore | [design: TUF repositories](docs/design.md#tuf-repositories) | [tuf.toml](docs/examples/tuf.toml) |
| curl, mise, Playwright, releases | [design: Generic HTTP](docs/design.md#generic-http) | [http.toml](docs/examples/http.toml) |

With client authentication on, each client's credential setting is in
[Client authentication](docs/design.md#client-authentication).

## Deployment

- **systemd, one node.** The first-class shape: one VM, local disk, redb, TLS by itself. Run it as
  `Type=notify-reload` (systemd 253 or later; `Type=notify` with
  `ExecReload=/bin/kill -HUP $MAINPID` before that), so `systemctl start` returns once it serves
  and `systemctl reload` once the reload is applied. A tested unit:
  [tests/e2e/systemd/cachedaddy.service](tests/e2e/systemd/cachedaddy.service).
- **Container.** `ghcr.io/yashau/cachedaddy`: distroless, uid 65532, read-only root, ports 8080
  (client) and 9464 (admin) by convention; move `[admin] address` off loopback for probes.
  Verify it with `gh attestation verify oci://ghcr.io/yashau/cachedaddy:<tag> --owner yashau`.
  See [Container image](docs/design.md#container-image).
- **Kubernetes.** [deploy/helm/cachedaddy](deploy/helm/cachedaddy/README.md): one pod on a
  volume, or replicas with S3, PostgreSQL metadata and PostgreSQL leases. The chart refuses
  combinations that would not work. A plain manifest:
  [docs/examples/kubernetes.yaml](docs/examples/kubernetes.yaml).
- **Behind a reverse proxy.** Run a plain listener, name the proxy in `trusted_proxies`, and pick
  the header family it sets with `forwarded_headers` (`x-forwarded` by default). Turn off response
  buffering and any overall response deadline: **Envoy's default route timeout (15 s) cuts every
  large download**, so set `timeout: 0s` on the route. Tested Envoy configuration and nginx, Caddy
  and ingress notes: [Behind a reverse proxy](docs/design.md#behind-a-reverse-proxy).
- **Secrets managers.** Tested recipes for prick, Infisical, OpenBao Agent, systemd credentials
  and Kubernetes: [Secrets managers](docs/design.md#secrets-managers).

## Why another cache?

There are excellent single-ecosystem proxies, and multi-format repository managers such as Nexus
Repository and Artifactory that also host and publish packages. cachedaddy is narrower and
deliberately so: a **read-through cache only** (no publishing; the Actions cache is the one
writable endpoint), with every protocol implemented natively on one shared core rather than
fronting other servers. That buys:

- **one storage, one coalescer, one eviction policy and one metrics path** for every ecosystem,
  so a blob is stored once even when two ecosystems ship it;
- **CI-shaped behaviour:** coalesced cold misses, first bytes within seconds, fresh-enough
  metadata measured in minutes, stale copies when upstream is down;
- **small-site simplicity with a path to scale:** one binary and one file on one VM, the same
  binary and schema on a cluster.

## Documentation

- [Requirements](docs/requirements.md): what it must do, numbered (`R1` to `R50`).
- [Design](docs/design.md): how it does it; every configuration key and default.
- [Decisions](docs/decisions.md): the owner's decisions, dated, and why.
- [Open questions](docs/open-questions.md): what is still to be measured.
- [Writing a DNS provider](docs/dns-providers.md).
- [Configuration examples](docs/examples/) and the [Helm chart](deploy/helm/cachedaddy/README.md).
- [End-to-end tests](tests/e2e/README.md): how it is tested with real clients.

## Contributing

Every tool is pinned by [mise](https://mise.jdx.dev) (`mise.toml`, resolved in `mise.lock`),
the Rust toolchain included. Install mise, then:

```sh
mise install
mise run ci       # the gate: rustfmt, clippy (each feature set), tests, cargo audit,
                  # and the workflow, Helm and Dockerfile linters
```

Every commit passes the gate and CI runs it. Read [AGENTS.md](AGENTS.md) and the
[design](docs/design.md) before changing the architecture. Line endings are LF.

## Licence

MIT. See [LICENSE](LICENSE).
