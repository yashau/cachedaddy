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

<p align="center">
  📦 <b>24 ecosystems</b> &nbsp;·&nbsp; 🔐 <b>verified before stored</b><br>
  🔁 <b>one upstream fetch per object</b> &nbsp;·&nbsp; 🎬 <b>self-hosted Actions cache</b><br>
  🌍 <b>replicas that stream to each other</b> &nbsp;·&nbsp; 🦀 <b>one binary, one TOML file</b>
</p>

<p align="center">
  <a href="#-quick-start">Quick start</a> ·
  <a href="#-supported-ecosystems">Ecosystems</a> ·
  <a href="#-built-for-ops-observability-out-of-the-box">Observability</a> ·
  <a href="#-features">Features</a> ·
  <a href="#-deployment">Deployment</a> ·
  <a href="#-documentation">Docs</a>
</p>

---

cachedaddy has one goal: be a damn good caching proxy for CI/CD.

Every CI job starts the same way: download the internet. The same npm tarballs, the same wheels,
the same base image layers, the same Go modules, again and again, from registries that rate
limit you and networks that hiccup at the worst moment.

cachedaddy sits between your fleet and those upstreams. Point each client's standard setting at
it; the first request fetches from upstream, stores the bytes once, and every later one is served
from its own storage. No client plugins, no patched package managers (one documented exception:
self-hosted Actions runners, below), and nothing about your network built in: every name,
upstream and credential is configuration.

## 🎯 Built for one job

There are good tools for hosting and proxying packages, some covering many ecosystems in one
server, and plenty of excellent single-ecosystem proxies. cachedaddy doesn't try to replace
them. It is built for one job: making a CI fleet's downloads fast, correct and boring, from one
small Rust binary and one TOML file, on one VM or on a cluster of replicas.

## ✨ What makes it different

### 🎬 A self-hosted GitHub Actions cache

`type = "actions"` is a cache service v2 server for self-hosted runners: `actions/cache`, the
`setup-*` actions' caches (`setup-node`, `setup-python`, `setup-go`, `setup-java`), every tool
built on `@actions/cache`, and BuildKit's `type=gha`. Entries are scoped to repository and branch
by GitHub's rules, and every job token is verified against GitHub's published keys (or a pinned
key set for sites without internet access), never trusted unverified: a forged or expired token
is refused. A patched runner sends the artifact actions' calls through the cache too (it has one
results URL), so while the cache is down `upload-artifact` and `download-artifact` fail: run it
where that is acceptable, or as replicas ([design](docs/design.md#github-actions-cache)).

### 🌍 Replicas that stream to each other

Run any number of stateless replicas on any S3-compatible store and PostgreSQL. N concurrent
misses on N replicas are one upstream fetch, held by a PostgreSQL lease with a fencing token. A
replica that finds another one already fetching streams the object from it, serving bytes as they
arrive from the other replica's in-flight fetch instead of waiting for the whole object, and
without asking upstream a second time. Read and commit leases keep one replica's eviction sweep
off blobs another is reading or committing.

### ✅ Correct before fast

- 🔐 **Verified before it is stored.** Every object is checked against the digest its ecosystem
  publishes (an OCI digest, a PyPI `#sha256=`, a crate's `cksum`, an apt `by-hash` name, a Maven
  checksum, npm's `integrity`, a Helm index digest, an RPM checksum, a GitHub release's asset
  digest) before it is stored, and its bytes are never changed, so your clients still verify end
  to end.
- 🔁 **Coalescing, across replicas.** Concurrent misses for one object make one upstream fetch,
  and every waiter streams the bytes as they arrive, so a cold fleet asks upstream once per object
  and a slow first byte never trips a client's timeout.
- 🧩 **Huge objects in parts.** A large immutable object is fetched over several connections at
  once, each part asked by `Range`, and the whole is still verified against its digest before
  it is stored.
- 🕰️ **Honest freshness.** Freshness comes from the protocol, not from upstream cache headers:
  immutable artefacts are kept, indexes are fresh for a per-ecosystem time and then revalidated.
  When upstream is down, the last good index is served and the response says so.

### 🏭 Made for CI fleets

- 🛡️ **Supply-chain guards:** `min_age` holds back versions published less than a set time ago,
  and denylists drop bad versions from listings and refuse their downloads.
- 🤝 **Polite to upstreams:** an upstream that answers 429, or 503 with `Retry-After`, is left
  alone until then by every replica, while stale copies keep serving.
- 🧰 **The odd downloads too:** git clones and Git LFS, Sigstore TUF metadata, GitHub release
  assets and the GitHub API's release listings, browser builds and tool version lists.
- 🔄 **Zero-downtime restarts:** `serve --handover` starts a new binary beside the old one, which
  drains once the new one is ready, with no connection refused; SIGHUP reloads the configuration.
- 📊 **TLS and telemetry built in:** ACME by DNS-01 with pluggable DNS providers (RFC 2136,
  Cloudflare, Route 53, acme-dns), Prometheus metrics, OTLP, Loki and Sentry exporters, and a
  stats API.

### ⚡ Fast where it counts

Once warm, a CI job's packages, layers and modules come from the cache's own storage, and indexes
go upstream only when their freshness runs out. Bodies stream to the client and to storage at
once, so nothing waits for a whole object to be buffered. The full walk of a request, from
listener and router through access, protocol plugin, hot index, coalescer and fetcher to the blob
and metadata stores, is in [A request, end to end](docs/design.md#a-request-end-to-end).

## 📈 Built for ops: observability out of the box

Every signal an operator needs ships in the binary, and nothing leaves the machine unless you
configure it.

| Signal | What you get |
|---|---|
| 📊 **Prometheus `/metrics`** | hits, misses, coalesced, stale, upstream bytes and errors, holds, refused redirects, `min_age` and denylist counts, dependency lookups, exporter drops; a ServiceMonitor in the Helm chart |
| 🔭 **OTLP** | traces, metrics and logs over HTTP or gRPC; request, fetch and upstream spans; W3C trace context |
| 📜 **Loki** | log push with low-cardinality labels and trace ids in structured metadata |
| 🚨 **Sentry** | errors and panics, with trace context |
| 🧾 **Access logs** | structured JSON, one line per request, naming the cache entry served and when it was fetched |
| 🗓️ **Stats API** | JSON history, hourly and daily, per cache and per package group |
| 💓 **Health** | `/livez`, `/readyz`, `/startupz`; systemd readiness via `sd_notify` (`Type=notify-reload`) |

> [!NOTE]
> Exporters never block a request: each sits behind a bounded queue, and what it drops is
> counted. The admin listener (`/metrics`, `/stats`, the probes) is local by default and can
> require credentials with `[admin] auth`.

<details>
<summary><b>🔍 Observability details</b>: metric names, spans, access line fields, stats rows</summary>

- **Metric names** follow the OpenTelemetry semantic conventions where they exist
  (`http.server.request.duration`, `http.client.request.duration`); everything cache-specific is
  `cachedaddy.*`, with `cache` and `ecosystem` attributes. `/metrics` uses the standard
  OpenTelemetry-to-Prometheus translation, e.g. `http_server_request_duration_seconds`.
- **Traces:** a request's span joins the client's trace when it sends a valid W3C `traceparent`;
  its children are `lookup`, `fetch`, one span per upstream call and `write`.
- **Loki labels** stay few (`service_name`, `level` and your static `labels`), nothing per
  request; each line's `trace_id` and `span_id` are structured metadata, which Grafana links to
  the trace.
- **The access line** carries `cache`, `result`, `key`, `fetched_at_ms`, `upstream_ms`,
  `principal`, `client` and `trace_id`, among others.
- **Stats rows** count requests, hits, misses, revalidations, stale, coalesced, errors, bytes
  served, upstream bytes and upstream errors, per cache, per stats group (a package, image,
  module, crate or repository) and per named client prefix, with storage per group; replicas
  sharing a store see one history.

Every name and field: [Observability](docs/design.md#observability) and
[Stats history](docs/design.md#stats-history).

</details>

## 🤖 Discoverable by people and agents

Every deployment describes itself, so a person or a coding agent can find out what it serves and
how to use it without reading its configuration:

- 📜 **`/llms.txt`:** the host's caches in the llmstxt.org format: each cache's URL as clients
  see it, the credentials it needs, and every client's exact setting (`.npmrc`, `PIP_INDEX_URL`,
  `GOPROXY`, `registry-mirrors`, cargo's source replacement...), generated from the running
  configuration and regenerated on reload.
- 🧾 **`/openapi.json`:** an OpenAPI 3.1 spec, generated from the code: on a client listener the
  host's caches and the paths each answers, on the admin listener the admin API with the schemas
  of its answers.
- 📖 **`/openapi`:** the same spec as a readable page, rendered by the server: no script, nothing
  loaded from elsewhere.

Each request sees only the caches it may use: allowlists apply, and a cache that needs
credentials is shown to requests that bring them (or come from its `anonymous_from`), so a host
whose caches all need credentials needs them for these documents too. No secret, address prefix
or upstream credential is ever written. A cache that serves one of these paths itself keeps it.
Each can be switched off in the configuration:

```toml
[docs]
llms_txt = true    # /llms.txt on the client listeners
openapi = true     # /openapi.json and /openapi, client and admin listeners
```

How each is built and kept in step with the code: [Self-description](docs/design.md#self-description).

## 🚫 What cachedaddy is not

> [!IMPORTANT]
> cachedaddy will deliberately stay simple. It is a read-through cache, and only that:
>
> - **not a package registry or private artifact store:** you can't publish or host your own
>   packages, images or builds in it;
> - **no artifact promotion or repository management:** no staging, no release workflows, no
>   virtual repositories to curate;
> - **no UI:** configuration is one TOML file, and the state is in `/metrics` and `/stats` (the
>   `/openapi` page documents the API; it is not a console);
> - **no vulnerability database or scanner:** `min_age` and denylists are guards, not a scanner;
> - **no user and role management** beyond what a cache's access control needs: address
>   allowlists, tokens, passwords and OIDC per cache.
>
> The only writes it accepts are the cache uploads a protocol requires: the GitHub Actions cache.

Why: one job done very well, a small operational surface (one binary, one file, nothing to click
through), and disposable storage. Lose the cache and it refills from upstream; nothing in it is
the only copy of anything, apart from the Actions cache that CI itself wrote. If you need to host
private packages, promote builds between repositories or scan what you ship, run a full artifact
repository for that, and let cachedaddy sit in front of the public upstreams.

## 📦 Supported ecosystems

Every ecosystem is a protocol plugin, and a deployment runs any number of caches of each type
(two npm registries, five PyPI indexes, a dozen HTTP upstreams). 24 of them are built, in four
groups:

| Group | Ecosystems |
|---|---|
| 🧑‍💻 Language registries | 🟥 npm · 🐍 PyPI · ☕ Maven · 🐹 Go · 🦀 crates · 🎼 Composer · 💎 RubyGems · 💧 Hex · 🔷 NuGet · 🟢 Conda · 🎯 pub · 🕊️ Swift |
| 🐧 OS packages | 🍥 apt · 🎩 RPM · 🏔️ apk · 🍺 Homebrew |
| 🏗️ Containers and infra | 🐳 OCI · ⎈ Helm · 🌍 Terraform/OpenTofu |
| 🧰 CI and tooling | 🎬 GitHub Actions cache · 🌿 git and Git LFS · 🤗 Hugging Face Hub · ✍️ Sigstore TUF · 🌐 Generic HTTP |

Expand a group for what is cached and the one client setting that points at it.

<details>
<summary><b>🧑‍💻 Language registries</b> (12 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| 🟥 **npm** | tarballs (kept), packuments (30 min, ETag), tarball URLs rewritten | `npm config set registry https://npm.cache.example.org/` |
| 🐍 **PyPI** | files and their metadata (kept, sha256-verified), project pages (10 min), extra indexes such as PyTorch's | `PIP_INDEX_URL=https://cache.example.org/pypi/simple` or `UV_DEFAULT_INDEX=...` |
| ☕ **Maven** | release artefacts and checksums (kept, verified), `maven-metadata.xml` and SNAPSHOTs (10 min) | a `<mirror>` in `settings.xml` with `<url>https://cache.example.org/maven2</url>` |
| 🐹 **Go modules** | `.info`, `.mod`, `.zip` and sumdb tiles (kept), lists and `@latest` (10 min); the checksum database proxied | `GOPROXY=https://cache.example.org/go` (no `,direct` needed) |
| 🦀 **crates** | crate files (kept, `cksum`-verified), sparse index (1 min), `config.json` synthesised | `[source.crates-io] replace-with = "cache"` with `registry = "sparse+https://crates.cache.example.org/index/"` |
| 🎼 **Composer** | dists (GitHub archives by commit from codeload; no API token), `packages.json` and `/p2/` (10 min) | `composer config -g repos.packagist composer https://composer.cache.example.org` |
| 💎 **RubyGems** | gems (kept, sha256-verified against `/info`), gemspecs (kept), `/info/<gem>` (1 min), `/versions` and the Marshal indexes (5 min), served by range for Bundler's appends | `bundle config set --global mirror.https://rubygems.org https://cache.example.org/rubygems/` |
| 💧 **Hex** | tarballs (kept, sha256-verified against the signed registry file), registry files and key lists byte for byte with their signed freshness (1 min / 5 min), Hex and rebar3 builds for `mix local.hex` | `HEX_MIRROR=https://cache.example.org/hex` for Mix, `HEX_CDN=...` for rebar3 |
| 🔷 **NuGet** | packages (kept, SHA-512-verified on nuget.org), version lists and registrations (10 min), the service index (1 h) pointing every resource at the cache; search passed through | `<add key="cache" value="https://cache.example.org/nuget/v3/index.json" />` after `<clear />` in `nuget.config`, or `dotnet nuget add source` |
| 🟢 **Conda** | packages (kept, verified against their shard's sha256), shards (kept), repodata in every form (10 min), shard indexes (1 min); conda-forge, bioconda, `defaults` | `channel_alias: https://cache.example.org/conda` in `.condarc` (conda, mamba, micromamba); a `[mirrors]` entry for pixi |
| 🎯 **pub** (Dart, Flutter) | archives (kept, sha256-verified against the listing), package listings with every `archive_url` pointing at the cache, and advisories (10 min); pub.dev | `export PUB_HOSTED_URL=https://cache.example.org/pub` |
| 🕊️ **Swift packages** | source archives (kept, sha256-verified against their release metadata) and manifests (kept), release lists and `/identifiers` (10 min), release metadata (1 h); any SE-0292 registry, links pointed at the cache | `swift package-registry set --global https://cache.example.org/swift` |

</details>

<details>
<summary><b>🐧 OS packages</b> (4 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| 🍥 **apt** | `pool/` files and `by-hash` indexes (kept), `InRelease` and indexes (2 min), ordered upstream failover | `deb http://apt.cache.example.org/ubuntu noble main` |
| 🎩 **RPM** (dnf, yum, zypper) | packages and metadata named by checksum (kept, metadata verified against `repomd.xml`), `repomd.xml` and its signature (2 min), ordered upstream failover | `baseurl=http://rpm.cache.example.org/fedora/updates/$releasever/Everything/$basearch/` in place of `metalink=` |
| 🏔️ **Alpine apk** | packages (kept), `APKINDEX.tar.gz` (2 min), ordered upstream failover | `http://apk.cache.example.org/alpine/v3.22/main` in `/etc/apk/repositories` |
| 🍺 **Homebrew** | bottles and their manifests from ghcr.io (kept, verified by digest), the signed JSON API (5 min, served untouched); an `oci` cache and the `homebrew-api` preset under one name | `HOMEBREW_ARTIFACT_DOMAIN=https://homebrew.cache.example.org` and `HOMEBREW_API_DOMAIN=https://homebrew.cache.example.org/api` |

</details>

<details>
<summary><b>🏗️ Containers and infra</b> (3 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| 🐳 **OCI registries** | blobs and manifests by digest (kept), tags and tag lists (10 min), digests preserved | dockerd `"registry-mirrors"` (Docker Hub), containerd `hosts.toml`, or `registry.cache.example.org/docker.io/library/alpine:3.20` |
| ⎈ **Helm chart repositories** | charts and `.prov` files (kept, verified against the index's digest), `index.yaml` (10 min), one cache per repository | `helm repo add jetstack https://cache.example.org/helm/jetstack` |
| 🌍 **Terraform/OpenTofu** | provider packages (kept, sha256-verified) through the provider network mirror protocol, module archives (kept); version listings (10 min), a version's documents and module locations (24 h); registry.terraform.io, registry.opentofu.org and any registry configured; HTTPS only | `network_mirror { url = "https://cache.example.org/terraform/providers/" }` in `provider_installation` (`~/.terraformrc`, `~/.tofurc`); a `host` block's `modules.v1` for modules |

</details>

<details>
<summary><b>🧰 CI and tooling</b> (5 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| 🎬 **GitHub Actions cache** | cache service v2 entries, scoped to repository and branch by GitHub's rules | `ACTIONS_RESULTS_URL=https://actions-cache.example.org/` on a [patched runner](docs/design.md#github-actions-cache) |
| 🌿 **git** | `info/refs` (1 min), clone-shaped packs (1 h), Git LFS objects (kept, sha256-verified) and batch answers (10 min); read-only | `git config --global url."https://cache.example.org/github/".insteadOf "https://github.com/"` |
| 🤗 **Hugging Face Hub** | model, dataset and space files by commit (kept, verified by their LFS sha256), repository metadata and file listings (1 min); the Xet path turned off so downloads stay on the cache | `HF_ENDPOINT=https://cache.example.org/hf` |
| ✍️ **Sigstore TUF** | versioned metadata and hashed targets (kept), `timestamp.json` (1 min) | `cosign initialize --mirror https://cache.example.org/tuf` |
| 🌐 **Generic HTTP** | any upstream, a path allowlist, freshness per pattern; presets for GitHub releases (assets verified by their release's digest), the GitHub API's release and tag listings, codeload, mise's version lists and Homebrew's JSON API | `MISE_URL_REPLACEMENTS`, `PLAYWRIGHT_DOWNLOAD_HOST`, ... |

> [!NOTE]
> Hugging Face repositories cloned over git and Git LFS go through the git cache; the Hub's
> file API (`huggingface_hub`, the `hf` CLI, `transformers`) is the Hugging Face Hub cache.

</details>

### 🗺️ Planned

Not built yet, so not in the count above. The same plugin shape applies to each: a new crate, one
feature and one registry line.

<details>
<summary><b>🔮 9 more ecosystems on the roadmap</b></summary>

| Group | Planned |
|---|---|
| 🧑‍💻 Language registries | 📐 CRAN · 🔴 Julia · 🐪 CPAN · 🧱 Conan |
| 🐧 OS packages | 🏹 pacman · 😈 FreeBSD pkg |
| 🏗️ Containers and infra | 🅰️ Ansible Galaxy · 🔪 Chef Supermarket |
| 🧰 CI and tooling | 🛡️ Go vulnerability database |

> [!NOTE]
> Anything else with a plain HTTP upstream can be cached today with Generic HTTP.

</details>

> [!NOTE]
> "Kept" means immutable: kept until evicted. Every freshness above is a per-cache default you
> can change.

## 🚀 Quick start

**1. 📥 Get it.** The container image is `ghcr.io/yashau/cachedaddy` (amd64 and arm64). Or build
the binary from source with the pinned toolchain:

```sh
cargo build --release --locked -p cachedaddy    # target/release/cachedaddy
```

**2. 📝 Configure it.** A minimal `config.toml`: npm and PyPI on one host, plain HTTP on port
8080, blobs on disk, metadata in redb.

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

> [!TIP]
> `hosts` is the name clients use to reach the cache; use your server's name in place of
> `localhost`. The user running it needs to be able to write `/var/lib/cachedaddy` (blobs,
> metadata and the spool for bodies in flight).

**3. ▶️ Run it.**

```sh
cachedaddy check-config --config config.toml    # prints it resolved, defaults filled in
cachedaddy serve --config config.toml
```

or in a 🐳 container (non-root, read-only root filesystem; `/var/lib/cachedaddy` is the one
writable volume):

```sh
docker run --read-only -p 8080:8080 \
  -v cachedaddy:/var/lib/cachedaddy \
  -v "$PWD/config.toml:/etc/cachedaddy/config.toml:ro" \
  ghcr.io/yashau/cachedaddy:<version>
```

**4. 🎉 Use it.**

```sh
npm config set registry http://localhost:8080/npm/
export PIP_INDEX_URL=http://localhost:8080/pypi/simple
npm install && pip install -r requirements.txt   # cold: fetched once; every run after: from the cache
```

> [!TIP]
> The admin listener on `127.0.0.1:9464` answers `/metrics`, `/stats` and the health probes;
> `http://localhost:8080/llms.txt` lists the caches and each client's setting.
> For TLS, aliases, limits and the rest, start from the complete, commented
> [examples](docs/examples/).

## 🧭 Pointing your clients at it

Each ecosystem's section in the design covers its layout, defaults, client settings and what was
tested with real clients; each example is a complete, `check-config`-tested configuration.

<details>
<summary><b>📚 Per-client reference and examples</b></summary>

| Ecosystem | Reference | Example |
|---|---|---|
| 🐳 OCI registries | [design: OCI registries](docs/design.md#oci-registries) | [oci.toml](docs/examples/oci.toml) |
| 🍥 apt | [design: apt](docs/design.md#apt) | [apt.toml](docs/examples/apt.toml) |
| 🎩 dnf, yum, zypper | [design: RPM](docs/design.md#rpm) | [rpm.toml](docs/examples/rpm.toml) |
| 🏔️ apk | [design: apk](docs/design.md#apk) | [apk.toml](docs/examples/apk.toml) |
| 🟥 npm, pnpm, Yarn, bun | [design: npm](docs/design.md#npm) | [npm.toml](docs/examples/npm.toml) |
| 🐍 pip, uv, Poetry | [design: PyPI](docs/design.md#pypi) | [pypi.toml](docs/examples/pypi.toml) |
| ☕ Maven, Gradle, sbt | [design: Maven](docs/design.md#maven) | [maven.toml](docs/examples/maven.toml) |
| 🐹 Go | [design: Go modules](docs/design.md#go-modules) | [go.toml](docs/examples/go.toml) |
| 🦀 cargo | [design: crates](docs/design.md#crates) | [crates.toml](docs/examples/crates.toml) |
| 🎼 Composer | [design: Composer](docs/design.md#composer) | [composer.toml](docs/examples/composer.toml) |
| 🟢 conda, mamba, micromamba, pixi | [design: Conda](docs/design.md#conda) | [conda.toml](docs/examples/conda.toml) |
| 🎯 dart pub, flutter pub | [design: pub](docs/design.md#pub) | [pub.toml](docs/examples/pub.toml) |
| 💎 Bundler, RubyGems | [design: RubyGems](docs/design.md#rubygems) | [rubygems.toml](docs/examples/rubygems.toml) |
| 💧 Mix, rebar3 | [design: Hex](docs/design.md#hex) | [hex.toml](docs/examples/hex.toml) |
| 🕊️ SwiftPM | [design: Swift package registry](docs/design.md#swift-package-registry) | [swift.toml](docs/examples/swift.toml) |
| 🌿 git, Git LFS | [design: git](docs/design.md#git) | [git.toml](docs/examples/git.toml) |
| 🎬 GitHub Actions | [design: GitHub Actions cache](docs/design.md#github-actions-cache) | [actions.toml](docs/examples/actions.toml) |
| ⎈ helm (HTTP repositories) | [design: Helm chart repositories](docs/design.md#helm-chart-repositories) | [helm.toml](docs/examples/helm.toml) |
| 🌍 terraform, tofu | [design: Terraform and OpenTofu](docs/design.md#terraform-and-opentofu) | [terraform.toml](docs/examples/terraform.toml) |
| 🤗 huggingface_hub, hf, transformers | [design: Hugging Face Hub](docs/design.md#hugging-face-hub) | [huggingface.toml](docs/examples/huggingface.toml) |
| ✍️ cosign, sigstore | [design: TUF repositories](docs/design.md#tuf-repositories) | [tuf.toml](docs/examples/tuf.toml) |
| 🌐 curl, mise, Playwright, GitHub releases and API | [design: Generic HTTP](docs/design.md#generic-http) | [http.toml](docs/examples/http.toml) |

With client authentication on, each client's credential setting is in
[Client authentication](docs/design.md#client-authentication).

</details>

## 🧠 Features

The full list, by area. Click to expand.

<details>
<summary><b>✅ Correctness</b>: freshness, verification, coalescing, stale on failure, denylists</summary>

- 🕰️ **Freshness from the protocol,** not from upstream cache headers: immutable artefacts are
  kept, indexes and metadata are fresh for a per-ecosystem time, then revalidated with ETag or
  Last-Modified. Clients get a `Cache-Control` that says how fresh their copy is.
- 🔐 **Verified, never altered.** A digest in the URL, an OCI digest, a PyPI `#sha256=`, a crate's
  `cksum`, an apt `by-hash` name, a Maven checksum (`.sha512` included) or npm's `integrity` from
  the cached packument: a mismatch is refused, never stored. Signed indexes, checksum databases and
  lock-file hashes pass through untouched, so your clients still verify end to end.
- 🔁 **Coalescing.** Concurrent requests for one object make one fetch; waiters stream what has
  arrived, so a slow first byte never trips pip's or uv's timeout.
- 🧯 **Stale on failure.** When upstream is down, the last good index is served (for up to
  `fetch.stale_if_error`, `1d` by default) and the response says so. With
  `fetch.revalidate_timeout`, a slow revalidation also leaves clients the stale copy while it
  finishes in the background.
- 🤝 **Rate limits respected.** An upstream that answers 429, or 503 with `Retry-After`, is left
  alone until then, by every replica: stale copies are served, and misses get 503 with
  `Retry-After` instead of piling more requests on the upstream.
- ⛔ **Denylist.** `deny = ["event-stream@3.3.6", "flatmap-stream@*"]` (and a `deny_file`, read
  again on SIGHUP): denied versions leave the listings resolvers read, and every download of one
  is refused with 403, for npm, PyPI, crates, Go and Composer; for apt, OCI, Maven and TUF,
  whose listings are signed or name no versions, every download of one is refused.
- 🪄 **No surprises.** Nothing falls back behind the client's back: a failure reaches the client,
  which then follows its own documented fallback. Ranges are served from storage, even while the
  object is still arriving. Metadata travels compressed (zstd, brotli, gzip), stored once per
  coding.

</details>

<details>
<summary><b>💾 Storage</b>: content-addressed, filesystem or S3, redb or PostgreSQL, eviction</summary>

- 🧬 **Content-addressed:** every file is stored once under its SHA-256, whichever caches refer
  to it.
- 🪣 **Blobs:** local filesystem, or any S3-compatible store (AWS S3, RustFS in CI, and Ceph RGW,
  tested with the full S3 suite and end to end).
- 🗃️ **Metadata:** redb, embedded, for one node; PostgreSQL for replicas. Both pass one
  conformance suite, and `cachedaddy meta export` / `meta import` move metadata between versions
  and backends.
- 🧹 **Eviction, any combination:** a global size budget (least recently used across everything),
  and per cache `max_size` and `max_idle`. A blob shared by several caches is deleted only when
  none refers to it.
- 📏 **Bounded memory:** one cap (`[limits] memory`, default `1GiB`) covers indexes, metadata
  caches and buffers.
- ♻️ **Disposable:** lose the storage and it refills. The Actions cache is the one exception,
  since CI wrote it.

</details>

<details>
<summary><b>🌍 Replicas</b>: stateless, leases with fencing tokens, streaming between replicas</summary>

- 🧱 **Stateless replicas** behind any load balancer, sharing an S3 bucket and PostgreSQL; add,
  kill or reschedule one at any time.
- 🎟️ **Leases with fencing tokens** (`[coordination] type = "postgres"`) make N concurrent misses
  on N replicas one upstream fetch. Consistent-hash routing is an optional optimisation, never a
  requirement.
- 🦺 **Eviction safety:** commit, sweep and read leases keep one replica's sweep off blobs another
  is committing or reading; one sweeper at a time; crashed uploads' S3 multipart parts aborted by
  the store itself.
- 📡 **Streaming between replicas:** a replica that finds another already fetching streams the
  object from it while it is still arriving, over an internal listener (off by default) whose
  requests are signed with a shared-secret HMAC.
- 🪪 **One history, one certificate:** stats are summed across replicas, and one replica orders
  each ACME certificate while all of them serve it.

</details>

<details>
<summary><b>🔒 Security</b>: SSRF guard, per-cache auth, OIDC, read-only surface, supply chain</summary>

- 🛡️ **SSRF guard:** a redirect, or a token realm on another host, never reaches a loopback,
  link-local or private address unless you allow it, checked on the addresses actually dialled.
- 🚪 **Anonymous by default,** limited by address allowlists per listener and per cache.
- 🔑 **Client authentication per cache:** static tokens (kept as SHA-256) and passwords (Argon2 or
  bcrypt, `htpasswd -B` files carry over), in whatever form each client sends: Basic, Bearer, or
  cargo's bare token. Refused credentials are rate limited per address.
- 🎫 **JWT/OIDC:** a scheme that admits clients by tokens from an OIDC issuer.
- 🏠 **`anonymous_from`:** per-cache address prefixes that may skip credentials, so your own
  network stays frictionless while everyone else logs in.
- 🎬 **Actions job tokens** verified against GitHub's published keys on every call (or a pinned
  key set for sites without internet access), never trusted unverified.
- 🙈 **Nothing of yours goes upstream:** client credentials, cookies and forwarding headers are
  stripped; upstream TLS is verified; upstream credentials come from configuration or files and
  are never logged.
- 📖 **Read-only surface:** the only writable endpoint is the Actions cache; the admin listener is
  local by default.
- 🔗 **Supply chain:** no `unsafe` code in the workspace; `cargo audit` in every gate; the binary
  carries its dependency list (cargo auditable); the image is non-root, distroless, read-only,
  reproducible, and signed with GitHub artifact attestations (SLSA provenance and an SPDX SBOM).

</details>

<details>
<summary><b>🛠️ Operations</b>: TLS and ACME, observability, stats, purge, restarts, systemd, Kubernetes</summary>

- 🔐 **TLS built in:** certificate files, or ACME by DNS-01 (wildcards, no port 80), renewed and
  swapped without a restart, with ARI renewal windows and `_acme-challenge` CNAME delegation. DNS
  providers: RFC 2136 (TSIG), Cloudflare, Route 53 and acme-dns.
- 🛡️ **Post-quantum key exchange:** every TLS connection, in and out, agrees its keys with
  X25519MLKEM768. Listeners refuse clients without it unless set to `pq-first`; outbound
  connections fall back to classical groups only where the server has no ML-KEM, and count each
  fallback.
- 🔭 **Observability:** JSON access logs with trace ids, Prometheus `/metrics` with OpenTelemetry
  names, and optional OTLP (traces, metrics, logs), Loki and Sentry exporters on bounded queues
  that never sit on a request's path. Nothing leaves the machine unless you configure it.
- 📊 **Stats API:** hourly and daily history per cache, per package (or image, module, crate) and
  per named client prefix, with storage per group, on `/stats` and `/stats/top`. No log scraping,
  no extra service.
- 🗑️ **Purge:** `POST /purge?cache=npm&prefix=<key>` on the admin listener drops a bad object (and
  every key under a prefix) at once, safely beside readers and replicas; authenticated and logged.
- 🔄 **Restarts without loss:** SIGHUP reloads the configuration without restarting; SIGTERM
  drains in-flight downloads within `[shutdown] grace` (and waits until the client has every
  byte); systemd socket activation hands listening sockets over; without systemd,
  `serve --handover` starts a new binary beside the running one, which drains once the new one is
  ready, with no connection refused (Linux, `SO_REUSEPORT`).
- ⚙️ **systemd native:** `Type=notify-reload` readiness, reload and watchdog via `sd_notify`.
- 💓 **Health:** `/livez`, `/readyz`, `/startupz`.
- ☸️ **Kubernetes:** a [Helm chart](deploy/helm/cachedaddy/README.md) for one pod on a volume or
  replicas on shared storage.
- 🤫 **Secrets** from `CACHEDADDY_*` environment variables or `<key>_file` files (systemd
  credentials, Kubernetes and Docker secrets), so any secrets manager works without a plugin.

</details>

<details>
<summary><b>🧩 Extensibility</b>: every part a trait, every plugin a Cargo feature</summary>

Pluggable throughout. Every part is a trait in `cachedaddy-api`, every plugin a Cargo feature (the
default build has them all), and configuration builds any number of instances of each.

| Plugin kind | In the box |
|---|---|
| Protocols | oci, apt, rpm, apk, npm, pypi, maven, go, crates, composer, conda, pub, rubygems, hex, swift, git, actions, tuf, helm, terraform, huggingface, http |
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

</details>

## 🚢 Deployment

🐧 **systemd, one node** is the first-class shape: one VM, local disk, redb, TLS by itself.
🐳 **Containers**, ☸️ **Kubernetes** and running 🔀 **behind a reverse proxy** are covered too.

> [!WARNING]
> Behind a reverse proxy, turn off response buffering and any overall response deadline:
> **Envoy's default route timeout (15 s) cuts every large download**, so set `timeout: 0s` on the
> route.

<details>
<summary><b>📋 Deployment details</b>: systemd, container, Kubernetes, reverse proxy, secrets managers</summary>

- 🐧 **systemd, one node.** The first-class shape: one VM, local disk, redb, TLS by itself. Run it
  as `Type=notify-reload` (systemd 253 or later; `Type=notify` with
  `ExecReload=/bin/kill -HUP $MAINPID` before that), so `systemctl start` returns once it serves
  and `systemctl reload` once the reload is applied. A tested unit:
  [tests/e2e/systemd/cachedaddy.service](tests/e2e/systemd/cachedaddy.service).
- 🐳 **Container.** `ghcr.io/yashau/cachedaddy`: distroless, uid 65532, read-only root, ports 8080
  (client) and 9464 (admin) by convention; move `[admin] address` off loopback for probes.
  Verify it with `gh attestation verify oci://ghcr.io/yashau/cachedaddy:<tag> --owner yashau`.
  See [Container image](docs/design.md#container-image).
- ☸️ **Kubernetes.** [deploy/helm/cachedaddy](deploy/helm/cachedaddy/README.md): one pod on a
  volume, or replicas with S3, PostgreSQL metadata and PostgreSQL leases. The chart refuses
  combinations that would not work. A plain manifest:
  [docs/examples/kubernetes.yaml](docs/examples/kubernetes.yaml).
- 🔀 **Behind a reverse proxy.** Run a plain listener, name the proxy in `trusted_proxies`, and
  pick the header family it sets with `forwarded_headers` (`x-forwarded` by default). Turn off
  response buffering and any overall response deadline (see the warning above). Tested Envoy
  configuration and nginx, Caddy and ingress notes:
  [Behind a reverse proxy](docs/design.md#behind-a-reverse-proxy).
- 🤫 **Secrets managers.** Tested recipes for prick, Infisical, OpenBao Agent, systemd credentials
  and Kubernetes: [Secrets managers](docs/design.md#secrets-managers).

</details>

## 📖 Documentation

- 📋 [Requirements](docs/requirements.md): what it must do, numbered (`R1` to `R50`).
- 🏗️ [Design](docs/design.md): how it does it; every configuration key and default.
- ⚖️ [Decisions](docs/decisions.md): the owner's decisions, dated, and why.
- ❓ [Open questions](docs/open-questions.md): what is still to be measured.
- 🔌 [Writing a DNS provider](docs/dns-providers.md).
- 🧪 [Configuration examples](docs/examples/) and the [Helm chart](deploy/helm/cachedaddy/README.md).
- 🎯 [Tests](tests/README.md): how it is tested, from unit tests to real clients, load and
  performance runs on a lab anyone can set up.

## 🤝 Contributing

Every tool is pinned by [mise](https://mise.jdx.dev) (`mise.toml`, resolved in `mise.lock`),
the Rust toolchain included. Install mise, then:

```sh
mise install
mise run ci       # the gate: rustfmt, clippy (each feature set), tests, cargo audit,
                  # and the workflow, Helm and Dockerfile linters
```

> [!NOTE]
> Every commit passes the gate and CI runs it. Read [AGENTS.md](AGENTS.md) and the
> [design](docs/design.md) before changing the architecture. Line endings are LF.

## 📄 Licence

MIT. See [LICENSE](LICENSE).
