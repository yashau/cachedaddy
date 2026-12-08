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
  🎬 <b>self-hosted Actions cache</b> &nbsp;·&nbsp; 🔀 <b>streams another replica's fetch while it's still arriving</b><br>
  🔐 <b>verified before stored</b> &nbsp;·&nbsp; 🔁 <b>one upstream fetch per object</b><br>
  ⚡ <b>measured against nginx</b> &nbsp;·&nbsp; 🦀 <b>one binary, one TOML file</b>
</p>

<p align="center">
  <a href="#-quick-start">Quick start</a> ·
  <a href="#-supported-ecosystems">Ecosystems</a> ·
  <a href="#-built-for-ops">Observability</a> ·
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

cachedaddy is built for one job: making a CI fleet's downloads fast, correct and boring, from
one small Rust binary and one TOML file, on one VM or on a cluster of replicas.

## ✨ What makes it different

### 🎬 A self-hosted GitHub Actions cache

`actions/cache`, the `setup-*` caches and BuildKit's `type=gha` keep their caches on your own
storage, scoped and token-checked the way GitHub does it. We've measured GitHub Actions' cache at
about 40% of all cache traffic by bytes, from under 1% of requests
([docs](docs/src/content/docs/actions-cache/overview.mdx)).

### 🔀 Streams from another replica's fetch in flight

When several replicas miss the same object, one fetches it and the others stream that fetch as it
arrives: upstream is asked once and no client waits for the fill. Say 40 runners on three
replicas pull the same new 2 GB image: upstream sees one download
([docs](docs/src/content/docs/concepts/replicas.mdx)).

### ✅ Correct before fast

- 🔐 **Verified before it is stored.** Every object is checked against the digest its ecosystem
  publishes, and its bytes are never changed, so your clients still verify end to end.
- 🔁 **One fetch per object.** Concurrent misses share one upstream fetch, and every waiter
  streams the bytes as they arrive.
- 🧩 **Huge objects in parts,** fetched over several connections at once, then verified whole.
- 🕰️ **Honest freshness.** Artefacts are kept, indexes revalidated on the ecosystem's schedule;
  when upstream is down, the last good index is served and the response says so.

### 🏭 Made for CI fleets

- 🛡️ **Supply-chain guards:** `min_age` holds back versions younger than a set age, and
  denylists drop bad versions, for every client behind the cache at once.
- 🤝 **Polite to upstreams:** a 429, or a 503 with `Retry-After`, holds that upstream off for
  every replica, while stale copies keep serving.

### ⚡ Fast, and verified

Warm hits come from the cache's own storage (`sendfile` on plain HTTP), and bodies stream to the
client and to storage at once. Every pull request that touches the code counts the instructions
of a warm hit and a cold fill under Cachegrind and fails on a rise over 2%, and the
[load tests](tests/load/README.md) measure throughput per CPU-second against nginx as a caching
proxy on the same machine.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/perf-dark.svg">
  <img src="docs/assets/perf-light.svg" alt="Warm hits, throughput per CPU-second, each case scaled to nginx as a caching proxy over plain HTTP at 100%. Plain HTTP, cachedaddy: 1000 MB file 99% with 1 stream and 96% with 32; a CI-shaped mix of sizes 87%; 10 KiB files 101% with 1 client and 94% with 32. TLS 1.3 with X25519MLKEM768 and AES-256-GCM, the nginx cache, the nginx cache with kernel TLS and cachedaddy: 1000 MB file, 1 stream, 3.9%, 11% and 8.1%; 32 streams, 4.7%, 11% and 8.6%; the mix, 5.6%, 13% and 10%; 10 KiB files, 1 client, 76%, 66% and 78%; 32 clients, 80%, 66% and 73%" width="580">
</picture>

The chart compares cachedaddy with nginx doing the same job: a caching reverse proxy in front of
the same origin, every measured response a cache HIT, and a JSON access line per request to the
journal, as cachedaddy writes its own.¹ Each case is scaled to the nginx cache over plain HTTP,
so the TLS bars also show what TLS costs each server.

- **Plain HTTP:** the two are on par on large files and on 10 KiB files with one client (96 to
  101%, within how much the runs move). With 32 clients on 10 KiB files, cachedaddy does about
  94% of the nginx cache's work per CPU-second, and on the CI-shaped mix of sizes about 88%.
- **TLS** (the same on both: TLS 1.3, X25519MLKEM768, AES-256-GCM, one certificate)**:**
  cachedaddy has no kernel TLS; it encrypts in user space. Against the nginx cache encrypting in
  user space too, cachedaddy does about 1.8 to 2 times the work per CPU-second on large files and
  on the mix.² On 10 KiB files they are on par with one client, and the nginx cache is ahead with
  32 (cachedaddy at about 91%).
- **TLS, nginx with kernel TLS:** with kernel TLS (`sendfile` over TLS, nginx's best case), the
  nginx cache leads on large files and on the mix, where cachedaddy does 71 to 78% of its work.
  cachedaddy leads on 10 KiB files, at 111 to 119%, because kernel TLS costs nginx more per small
  response than its own encryption does.

Both servers are pinned to the same 4 CPUs of one machine, and every run is five alternating
rounds on the [reference setup](tests/load/README.md#reference-setup-for-the-nginx-comparison)
([tests/load/ab.sh](tests/load/ab.sh)). The plain HTTP bars average six runs from two sessions
with the same binary, and the TLS bars average three runs that measured all three servers
together. Method, the runs' ranges and raw numbers:
[Performance](docs/src/content/docs/concepts/performance.mdx).

<sub>¹ Per hit, nginx parses the request, looks its cache key up in shared memory, opens the cached
file, sends the stored head and the body with `sendfile`, and writes the access line. cachedaddy
parses the request, routes it to its cache and protocol, looks the entry up and checks its
freshness, pins it and records the read for eviction, sends the head and the body with `sendfile`
from a file it keeps open, records a metric point, and writes the access line. Neither checks a
digest on a hit.<br>
² Without kernel TLS, OpenSSL writes each 16 KB record with its own system call, three times as
many as cachedaddy makes per GB. On this CPU model, OpenSSL's AES-256-GCM also seals at about
two thirds of the rate of the code cachedaddy uses. Both are measured on the Performance page.</sub>

## 📈 Built for ops

- 🔍 Need debug logging for just an hour, without a restart? `POST /log-level?level=debug&for=1h`, and it reverts by itself.
- 🧾 One JSON access line per request, naming the cache entry served and when it was fetched.
- 🗑️ A bad object, or everything under a prefix, purged at once, safely beside readers and replicas.
- 🔄 Configuration reloaded on SIGHUP; the binary swapped with `serve --handover`, no connection refused.
- 📊 Prometheus `/metrics`, OTLP, Loki and Sentry built in, on queues that never block a request.
- 🗓️ `/stats` history, hourly and daily, per cache, package and client prefix.

<details>
<summary><b>🔍 Observability details</b>: metric names, spans, access line fields, stats rows</summary>

- **Exporters** each sit behind a bounded queue, and what they drop is counted; nothing leaves
  the machine unless you configure it. OTLP carries traces, metrics and logs over HTTP or gRPC;
  Sentry gets errors and panics with trace context; the Helm chart has a ServiceMonitor.
- **The admin listener** (`/metrics`, `/stats`, the probes `/livez`, `/readyz`, `/startupz`) is
  local by default; `[admin] auth` requires credentials, and `/purge` and `/log-level` need it.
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
  `ttfb_ms`, `principal`, `client` and `trace_id`, among others. Serving never waits for
  stdout's reader: a line it has no room for is dropped and counted (`cachedaddy.log.dropped`),
  unless `[log] overflow = "wait"`.
- **Every response** says what the cache did in a `Cache-Status` field (RFC 9211):
  `cachedaddy; hit`, or `cachedaddy; fwd=uri-miss; fwd-status=200; stored` and the like, so
  `curl -I` or a test sees a hit without reading counters ([response
  headers](docs/src/content/docs/reference/response-headers.mdx); `cache_status = false` turns
  it off).
- **Stats rows** count requests, hits, misses, revalidations, refetches of stale copies, stale,
  coalesced, errors, bytes served, upstream requests (revalidations and redirects included),
  upstream not-found answers, upstream bytes and upstream errors, and Actions cache saves and
  their bytes, per cache, per stats group (a package, image, module, crate, or the Actions cache's repository), per named
  client prefix and per request type (an OCI manifest or blob), with storage per group; each
  answer says where its history begins, and replicas sharing a store see one history.

Every name and field: [Observability](docs/src/content/docs/operations/observability.mdx),
[Log levels](docs/src/content/docs/operations/log-levels.mdx) and [Stats history](docs/src/content/docs/operations/stats-history.mdx).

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

How each is built and kept in step with the code: [Self-description](docs/src/content/docs/operations/self-description.mdx).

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
> - **no vulnerability scanner:** it caches the Go vulnerability database for govulncheck, but
>   `min_age` and denylists are guards, not a scanner;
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
(two npm registries, five PyPI indexes, a dozen HTTP upstreams). 33 of them are built, in four
groups:

| Group | Ecosystems |
|---|---|
| 🧑‍💻 Language registries | npm · PyPI · Maven · Go · crates · Composer · RubyGems · Hex · NuGet · Conda · pub · Swift · CRAN · CPAN · Julia · Conan |
| 🐧 OS packages | apt · RPM · apk · Arch Linux · FreeBSD pkg · Homebrew |
| 🏗️ Containers and infra | OCI · Helm · Terraform/OpenTofu · Ansible Galaxy · Chef Supermarket |
| 🧰 CI and tooling | GitHub Actions cache · git and Git LFS · Hugging Face Hub · Sigstore TUF · Go vulnerability database · Generic HTTP |

Expand a group for what is cached and the one client setting that points at it.

<details>
<summary><b>🧑‍💻 Language registries</b> (16 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| **npm** | tarballs (kept), packuments (30 min, ETag), tarball URLs rewritten | `npm config set registry https://npm.cache.example.org/` |
| **PyPI** | files and their metadata (kept, sha256-verified), project pages (10 min), extra indexes such as PyTorch's | `PIP_INDEX_URL=https://cache.example.org/pypi/simple` or `UV_DEFAULT_INDEX=...` |
| **Maven** | release artefacts and checksums (kept, verified), `maven-metadata.xml` and SNAPSHOTs (10 min) | a `<mirror>` in `settings.xml` with `<url>https://cache.example.org/maven2</url>` |
| **Go modules** | `.info`, `.mod`, `.zip` and sumdb tiles (kept), lists and `@latest` (10 min); the checksum database proxied | `GOPROXY=https://cache.example.org/go` (no `,direct` needed) |
| **crates** | crate files (kept, `cksum`-verified), sparse index (1 min), `config.json` synthesised | `[source.crates-io] replace-with = "cache"` with `registry = "sparse+https://crates.cache.example.org/index/"` |
| **Composer** | dists (GitHub archives by commit from codeload; no API token), `packages.json` and `/p2/` (10 min) | `composer config -g repos.packagist composer https://composer.cache.example.org` |
| **RubyGems** | gems (kept, sha256-verified against `/info`), gemspecs (kept), `/info/<gem>` (1 min), `/versions` and the Marshal indexes (5 min), served by range for Bundler's appends | `bundle config set --global mirror.https://rubygems.org https://cache.example.org/rubygems/` |
| **Hex** | tarballs (kept, sha256-verified against the signed registry file), registry files and key lists byte for byte with their signed freshness (1 min / 5 min), Hex and rebar3 builds for `mix local.hex` | `HEX_MIRROR=https://cache.example.org/hex` for Mix, `HEX_CDN=...` for rebar3 |
| **NuGet** | packages (kept, SHA-512-verified on nuget.org), version lists and registrations (10 min), the service index (1 h) pointing every resource at the cache; search passed through | `<add key="cache" value="https://cache.example.org/nuget/v3/index.json" />` after `<clear />` in `nuget.config`, or `dotnet nuget add source` |
| **Conda** | packages (kept, verified against their shard's sha256), shards (kept), repodata in every form (10 min), shard indexes (1 min); conda-forge, bioconda, `defaults` | `channel_alias: https://cache.example.org/conda` in `.condarc` (conda, mamba, micromamba); a `[mirrors]` entry for pixi |
| **pub** (Dart, Flutter) | archives (kept, sha256-verified against the listing), package listings with every `archive_url` pointing at the cache, and advisories (10 min); pub.dev | `export PUB_HOSTED_URL=https://cache.example.org/pub` |
| **Swift packages** | source archives (kept, sha256-verified against their release metadata) and manifests (kept), release lists and `/identifiers` (10 min), release metadata (1 h); any SE-0292 registry, links pointed at the cache | `swift package-registry set --global https://cache.example.org/swift` |
| **CRAN** (R) | source packages (kept; one moved to `Archive/` since its index was read is fetched from there), binaries (1 day), `PACKAGES` indexes (5 min); CRAN, Bioconductor | `options(repos = c(CRAN = "https://cache.example.org/cran"))` in `Rprofile.site` |
| **CPAN** (Perl) | distributions (kept, sha256-verified against their author's `CHECKSUMS`), `02packages.details.txt.gz` and the other indexes, `CHECKSUMS` (5 min); CPAN or a private tree in its layout | `cpanm --from https://cache.example.org/cpan`, or `cpm install --resolver 02packages,https://cache.example.org/cpan` |
| **Julia** | registry, package and artifact tarballs by git tree hash (kept), `/registries` (1 min); pkg.julialang.org's regional and storage redirects followed; the `julia` preset | `JULIA_PKG_SERVER=https://cache.example.org/julia` |
| **Conan** (C, C++) | recipe and package files by revision (kept, verified against the remote's `X-Checksum-Sha256`, each manifest against its revision, and `conanfile.py` and `conaninfo.txt` against the manifest's MD5 on any remote), revision lists, `latest` and searches (5 min), file lists (24 h); ConanCenter or any Conan 2 remote | `conan remote update conancenter --url https://cache.example.org/conan` |

</details>

<details>
<summary><b>🐧 OS packages</b> (6 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| **apt** | `pool/` files and `by-hash` indexes (kept), `InRelease` and indexes (2 min), signing keys beside the repository (1 h), ordered upstream failover | `deb http://apt.cache.example.org/ubuntu noble main` |
| **RPM** (dnf, yum, zypper) | packages and metadata named by checksum (kept, metadata verified against `repomd.xml`), `repomd.xml` and its signature (2 min), ordered upstream failover | `baseurl=http://rpm.cache.example.org/fedora/updates/$releasever/Everything/$basearch/` in place of `metalink=` |
| **Arch Linux** (pacman) | packages and their signatures (kept, each verified against its sync database's SHA-256), `<repo>.db` and its signature (2 min), ordered upstream failover | `Server = https://cache.example.org/arch/archlinux/$repo/os/$arch` in `/etc/pacman.d/mirrorlist` |
| **Alpine apk** | packages (kept), `APKINDEX.tar.gz` (2 min), ordered upstream failover | `http://apk.cache.example.org/alpine/v3.22/main` in `/etc/apk/repositories` |
| **FreeBSD pkg** | packages named by their hash (kept), `meta.conf` and the signed catalogue (2 min, revalidated together), ordered upstream failover | `FreeBSD: { url: "http://pkg.cache.example.org/freebsd/${ABI}/latest", mirror_type: "none" }` in `/usr/local/etc/pkg/repos/FreeBSD.conf` |
| **Homebrew** | bottles and their manifests from ghcr.io (kept, verified by digest), the signed JSON API (5 min, served untouched); an `oci` cache and the `homebrew-api` preset under one name | `HOMEBREW_ARTIFACT_DOMAIN=https://homebrew.cache.example.org` and `HOMEBREW_API_DOMAIN=https://homebrew.cache.example.org/api` |

</details>

<details>
<summary><b>🏗️ Containers and infra</b> (5 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| **OCI registries** | blobs and manifests by digest (kept), tags and tag lists (10 min), digests preserved | dockerd `"registry-mirrors"` (Docker Hub), containerd `hosts.toml`, or `registry.cache.example.org/docker.io/library/alpine:3.20` |
| **Helm chart repositories** | charts and `.prov` files (kept, verified against the index's digest), `index.yaml` (10 min), one cache per repository | `helm repo add jetstack https://cache.example.org/helm/jetstack` |
| **Ansible Galaxy** | collection artefacts (kept, sha256-verified against their version's document) and version documents (kept), the API root, collections and version lists (5 min), links pointed at the cache; galaxy.ansible.com or a private Galaxy NG; collections only, not roles | `ansible-galaxy collection install --server https://cache.example.org/galaxy/ community.general`, or `server` in `ansible.cfg`'s `[galaxy]` section |
| **Terraform/OpenTofu** | provider packages (kept, sha256-verified) through the provider network mirror protocol, module archives (kept); version listings (10 min), a version's documents and module locations (24 h); registry.terraform.io, registry.opentofu.org and any registry configured; HTTPS only | `network_mirror { url = "https://cache.example.org/terraform/providers/" }` in `provider_installation` (`~/.terraformrc`, `~/.tofurc`); a `host` block's `modules.v1` for modules |
| **Chef Supermarket** | cookbook archives (kept; the Supermarket publishes no digest), `/universe` and cookbook documents (10 min), version documents (24 h), every API link pointed at the cache; supermarket.chef.io or a private Supermarket | `source "https://cache.example.org/chef"` in a Berksfile; `default_source :supermarket, "https://cache.example.org/chef"` in a Policyfile |

</details>

<details>
<summary><b>🧰 CI and tooling</b> (6 ecosystems)</summary>

| Ecosystem | What's cached | Point the client at it |
|---|---|---|
| **GitHub Actions cache** | cache service v2 entries, scoped to repository and branch by GitHub's rules | `ACTIONS_RESULTS_URL=https://actions-cache.example.org/` on a [patched runner](docs/src/content/docs/actions-cache/overview.mdx) |
| **git** | `info/refs` (1 min), clone-shaped packs (1 h), Git LFS objects (kept, sha256-verified) and batch answers (10 min); read-only | `git config --global url."https://cache.example.org/github/".insteadOf "https://github.com/"` |
| **Hugging Face Hub** | model, dataset and space files by commit (kept, verified by their LFS sha256), repository metadata and file listings (1 min); the Xet path turned off so downloads stay on the cache | `HF_ENDPOINT=https://cache.example.org/hf` |
| **Sigstore TUF** | versioned metadata and hashed targets (kept), `timestamp.json` (1 min) | `cosign initialize --mirror https://cache.example.org/tuf` |
| **Go vulnerability database** | the index (5 min) and each report (1 h), revalidated by `ETag`, gzipped files served as sent; the `go-vulndb` preset | `govulncheck -db https://cache.example.org/govulndb ./...`, or `GOVULNDB=...` for gopls |
| **Generic HTTP** | any upstream, a path allowlist, freshness per pattern; presets for GitHub releases (assets verified by their release's digest), the GitHub API's release and tag listings, codeload, mise's version lists, Homebrew's JSON API, the Go vulnerability database, Julia's package servers and Playwright's browser builds | `MISE_URL_REPLACEMENTS`, `PLAYWRIGHT_DOWNLOAD_HOST`, ... |

> [!NOTE]
> Hugging Face repositories cloned over git and Git LFS go through the git cache; the Hub's
> file API (`huggingface_hub`, the `hf` CLI, `transformers`) is the Hugging Face Hub cache.

</details>

> [!NOTE]
> Anything else with a plain HTTP upstream can be cached today with Generic HTTP. A new ecosystem
> is a new crate, one feature and one registry line.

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

Each ecosystem's page in the docs covers its layout, defaults, client settings and what was
tested with real clients; each example is a complete, `check-config`-tested configuration.

<details>
<summary><b>📚 Per-client reference and examples</b></summary>

| Ecosystem | Reference | Example |
|---|---|---|
| OCI registries | [docs: OCI registries](docs/src/content/docs/ecosystems/oci.mdx) | [oci.toml](docs/examples/oci.toml) |
| apt | [docs: apt](docs/src/content/docs/ecosystems/apt.mdx) | [apt.toml](docs/examples/apt.toml) |
| dnf, yum, zypper | [docs: RPM](docs/src/content/docs/ecosystems/rpm.mdx) | [rpm.toml](docs/examples/rpm.toml) |
| apk | [docs: apk](docs/src/content/docs/ecosystems/apk.mdx) | [apk.toml](docs/examples/apk.toml) |
| pacman | [docs: Arch Linux](docs/src/content/docs/ecosystems/arch.mdx) | [arch.toml](docs/examples/arch.toml) |
| FreeBSD pkg | [docs: FreeBSD pkg](docs/src/content/docs/ecosystems/freebsd.mdx) | [freebsd.toml](docs/examples/freebsd.toml) |
| npm, pnpm, Yarn, bun | [docs: npm](docs/src/content/docs/ecosystems/npm.mdx) | [npm.toml](docs/examples/npm.toml) |
| pip, uv, Poetry | [docs: PyPI](docs/src/content/docs/ecosystems/pypi.mdx) | [pypi.toml](docs/examples/pypi.toml) |
| Maven, Gradle, sbt | [docs: Maven](docs/src/content/docs/ecosystems/maven.mdx) | [maven.toml](docs/examples/maven.toml) |
| Go | [docs: Go modules](docs/src/content/docs/ecosystems/go.mdx) | [go.toml](docs/examples/go.toml) |
| cargo | [docs: crates](docs/src/content/docs/ecosystems/crates.mdx) | [crates.toml](docs/examples/crates.toml) |
| Composer | [docs: Composer](docs/src/content/docs/ecosystems/composer.mdx) | [composer.toml](docs/examples/composer.toml) |
| conda, mamba, micromamba, pixi | [docs: Conda](docs/src/content/docs/ecosystems/conda.mdx) | [conda.toml](docs/examples/conda.toml) |
| dart pub, flutter pub | [docs: pub](docs/src/content/docs/ecosystems/pub.mdx) | [pub.toml](docs/examples/pub.toml) |
| Bundler, RubyGems | [docs: RubyGems](docs/src/content/docs/ecosystems/rubygems.mdx) | [rubygems.toml](docs/examples/rubygems.toml) |
| Mix, rebar3 | [docs: Hex](docs/src/content/docs/ecosystems/hex.mdx) | [hex.toml](docs/examples/hex.toml) |
| cpanm, cpm | [docs: CPAN](docs/src/content/docs/ecosystems/cpan.mdx) | [cpan.toml](docs/examples/cpan.toml) |
| R (install.packages, renv, pak) | [docs: CRAN](docs/src/content/docs/ecosystems/cran.mdx) | [cran.toml](docs/examples/cran.toml) |
| Julia (Pkg) | [docs: Julia](docs/src/content/docs/ecosystems/julia.mdx) | [julia.toml](docs/examples/julia.toml) |
| SwiftPM | [docs: Swift package registry](docs/src/content/docs/ecosystems/swift.mdx) | [swift.toml](docs/examples/swift.toml) |
| conan (Conan 2) | [docs: Conan](docs/src/content/docs/ecosystems/conan.mdx) | [conan.toml](docs/examples/conan.toml) |
| git, Git LFS | [docs: git](docs/src/content/docs/ecosystems/git.mdx) | [git.toml](docs/examples/git.toml) |
| GitHub Actions | [docs: GitHub Actions cache](docs/src/content/docs/actions-cache/overview.mdx) | [actions.toml](docs/examples/actions.toml) |
| helm (HTTP repositories) | [docs: Helm chart repositories](docs/src/content/docs/ecosystems/helm.mdx) | [helm.toml](docs/examples/helm.toml) |
| ansible-galaxy (collections) | [docs: Ansible Galaxy](docs/src/content/docs/ecosystems/galaxy.mdx) | [galaxy.toml](docs/examples/galaxy.toml) |
| Berkshelf, Policyfiles (chef-cli), knife | [docs: Chef Supermarket](docs/src/content/docs/ecosystems/chef.mdx) | [chef.toml](docs/examples/chef.toml) |
| terraform, tofu | [docs: Terraform and OpenTofu](docs/src/content/docs/ecosystems/terraform.mdx) | [terraform.toml](docs/examples/terraform.toml) |
| huggingface_hub, hf, transformers | [docs: Hugging Face Hub](docs/src/content/docs/ecosystems/huggingface.mdx) | [huggingface.toml](docs/examples/huggingface.toml) |
| cosign, sigstore | [docs: TUF repositories](docs/src/content/docs/ecosystems/tuf.mdx) | [tuf.toml](docs/examples/tuf.toml) |
| govulncheck, gopls | [docs: Go vulnerability database](docs/src/content/docs/ecosystems/govulndb.mdx) | [govulndb.toml](docs/examples/govulndb.toml) |
| curl, mise, Playwright, GitHub releases and API | [docs: Generic HTTP](docs/src/content/docs/ecosystems/http.mdx) | [http.toml](docs/examples/http.toml) |

With client authentication on, each client's credential setting is in
[Client authentication](docs/src/content/docs/security/client-authentication.mdx).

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
  is refused with 403, for npm, PyPI, crates, Go, Composer, pub, NuGet, RubyGems and Ansible
  Galaxy; for apt, OCI, Maven, TUF, Hex, conda, Conan, Chef and Swift, whose listings are signed,
  name several packages or name no versions, every download of one is refused.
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
<summary><b>🖥️ Replicas</b>: stateless, on shared S3 and PostgreSQL, leases with fencing tokens</summary>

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
- 🔭 **Observability:** `Cache-Status` on every response, JSON access logs with trace ids,
  Prometheus `/metrics` with OpenTelemetry names, and optional OTLP (traces, metrics, logs), Loki
  and Sentry exporters on bounded queues that never sit on a request's path. Nothing leaves the
  machine unless you configure it.
- 📊 **Stats API:** hourly and daily history per cache, per package (or image, module, crate,
  Actions repository), per named client prefix and per request type (OCI manifests and blobs),
  with storage per group, on `/stats` and `/stats/top`. No log scraping,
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
| Protocols | oci, apt, rpm, apk, arch, freebsd, cran, cpan, chef, galaxy, conan, npm, pypi, maven, go, crates, composer, conda, pub, rubygems, hex, nuget, swift, git, actions, tuf, helm, terraform, huggingface, http |
| Blob stores | fs, s3 |
| Metadata stores | redb, postgres |
| Coordination | in-process, postgres |
| Auth schemes | static tokens and passwords, JWT/OIDC; GitHub Actions job tokens |
| DNS-01 providers | RFC 2136 (TSIG), Cloudflare, Route 53, acme-dns |
| Exporters | otlp, loki, sentry |
| Eviction policies | budget, max-size, idle-age |

A new ecosystem is a new crate, one feature and one registry line, with no core change, and every
plugin passes its trait's shared conformance suite. Writing a DNS provider has
[its own guide](docs/src/content/docs/development/dns-providers.mdx).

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
  See [Container image](docs/src/content/docs/deployment/overview.mdx).
- ☸️ **Kubernetes.** [deploy/helm/cachedaddy](deploy/helm/cachedaddy/README.md): one pod on a
  volume, or replicas with S3, PostgreSQL metadata and PostgreSQL leases. The chart refuses
  combinations that would not work. A plain manifest:
  [docs/examples/kubernetes.yaml](docs/examples/kubernetes.yaml).
- 🔀 **Behind a reverse proxy.** Run a plain listener, name the proxy in `trusted_proxies`, and
  pick the header family it sets with `forwarded_headers` (`x-forwarded` by default). Turn off
  response buffering and any overall response deadline (see the warning above). Tested Envoy
  configuration and nginx, Caddy and ingress notes:
  [Behind a reverse proxy](docs/src/content/docs/deployment/reverse-proxy.mdx).
- 🤫 **Secrets managers.** Tested recipes for prick, Infisical, OpenBao Agent, systemd credentials
  and Kubernetes: [Secrets managers](docs/src/content/docs/configuration/secrets-managers.mdx).

</details>

## 📖 Documentation

The documentation is a site, **[docs.cachedaddy.dev](https://docs.cachedaddy.dev)**, deployed from
each release. Its source is in [docs/](docs/) (`mise run docs:dev` serves it locally), with the
pages in [docs/src/content/docs/](docs/src/content/docs/):

- 🚀 [Getting started](docs/src/content/docs/getting-started/overview.mdx): install, and a first cache in about ten minutes.
- 🛠️ [How-to guides](docs/src/content/docs/guides/): one task per page, from adding a cache to running replicas.
- 🧭 [Ecosystems](docs/src/content/docs/ecosystems/overview.mdx): each client's settings, layout and freshness.
- ⚙️ [Configuration reference](docs/src/content/docs/reference/configuration/overview.mdx): every key and default;
  the [CLI](docs/src/content/docs/reference/cli.mdx), [metrics](docs/src/content/docs/reference/metrics.mdx) and the admin API.
- 🚢 [Deployment](docs/src/content/docs/deployment/overview.mdx) and [operations](docs/src/content/docs/operations/observability.mdx).
- 🏗️ [Concepts and design](docs/src/content/docs/concepts/overview.mdx): how it does it.
- 📋 [Requirements](docs/src/content/docs/concepts/requirements.mdx): what it must do, numbered (`R1` to `R50`).
- ⚖️ [Decisions](docs/src/content/docs/concepts/decisions.mdx): the owner's decisions, dated, and why.
- ❓ [Open questions](docs/src/content/docs/concepts/open-questions.mdx): what is still to be measured.
- 🔌 [Writing a DNS provider](docs/src/content/docs/development/dns-providers.mdx).
- 🧪 [Configuration examples](docs/examples/) and the [Helm chart](deploy/helm/cachedaddy/README.md).
- 🎯 [Tests](tests/README.md): how it is tested, from unit tests to real clients, load and
  performance runs on a lab anyone can set up.

## 🤝 Contributing

Every tool, the Rust toolchain included, is pinned by [mise](https://mise.jdx.dev): `mise install`,
then `mise run ci` runs the gate every commit passes. [CONTRIBUTING.md](CONTRIBUTING.md) covers the
rest: tests, where the heavier ones run, the performance rules and pull requests. Read the
[concepts and design](docs/src/content/docs/concepts/overview.mdx) before changing the architecture.

## 📄 Licence

MIT. See [LICENSE](LICENSE).
