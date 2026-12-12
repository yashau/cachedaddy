# End-to-end tests

Scripts that run cachedaddy for real, as a systemd service with generic HTTP caches in front of
real upstreams (GitHub releases, codeload, mise's version lists, Playwright's browser builds,
HashiCorp releases), and test it with real clients. They are not part of the gate and never run
in CI: they need two hosts, root on them, and the internet. Never run them on a development
machine; use two disposable test hosts. [tests/lab](../lab/README.md) sets such hosts up with
every tool these scripts need, and `tests/lab/lab.sh env` prints the variables below for them;
[tests/README.md](../README.md) is the index of every level of testing.

## Shape

The scripts run on an orchestrating machine and do all their work over SSH on two hosts:

- the **server** builds and runs cachedaddy (`/usr/local/bin/cachedaddy`, unit `cachedaddy`,
  configuration `/etc/cachedaddy/config.toml`, data and spool on `/var/lib/cachedaddy`), and its
  admin listener (`/metrics`, health) is read there, on `127.0.0.1:9464`;
- the **client** runs curl, mise, `npx playwright` and the load, and reaches the caches by name
  through its `/etc/hosts`.

The scripts for one ecosystem or feature each run their own unit (`cachedaddy-<name>`, with a
system user of that name, `/etc/<unit>`, `/usr/local/lib/<unit>` and `/var/lib/<unit>`); their
`stop` (npm.sh's `cleanup`) removes all of it (`uninstall_unit` in [lib.sh](lib.sh)), so a round
leaves no stale units behind. The generic tests' `cachedaddy` unit is kept between runs. Each unit
has its own default ports, so scripts run side by side with no variable set: the gate's
`lint:e2e-ports` ([scripts/e2e-ports.sh](../../scripts/e2e-ports.sh)) fails when two scripts of
different units default to one port, with no exceptions. A new script takes a free port.

The orchestrating machine needs bash, ssh (key access, no prompts), scp, git, zstd, jq, mise and
coreutils. Both hosts need passwordless sudo, mise, curl, jq, bc, nftables, zstd and rsync; the
server also openssl, sysstat (`pidstat`) and iperf3; the client sysstat (`mpstat`), iperf3 and
node (for `npx`). On Ubuntu: `apt-get install -y curl jq bc nftables zstd rsync sysstat iperf3
openssl`, and mise from its release ([tests/lab](../lab/README.md) installs all of it). No host
needs a Python of its own.

## Python helpers

The scripts' own Python (the helper servers such as [auth-logger.py](auth-logger.py),
[ipv6-origin.py](ipv6-origin.py) and [throttle-proxy.py](throttle-proxy.py), the load drivers,
the analyses, and `python -m http.server` origins) runs as mise tasks of this repository
(`e2e:*` and `load:*` in [mise.toml](../../mise.toml)), each through [tests/py](../py): uv
(pinned in `mise.toml`) runs the Python [.python-version](.python-version) pins, standard
library only, never a host's `python3`. A script keeps a copy of this checkout's `mise.toml`,
`mise.lock` and `tests/` (the files git tracks, as they are in the working tree) on each host it
starts a helper on, in `~/.cache/cachedaddy-e2e/repo`, brought up to date once a run
(`sync_repo` in [lib.sh](lib.sh)), and calls the task there:

```sh
mise -C ~/.cache/cachedaddy-e2e/repo run --raw -q e2e:throttle-proxy -- <arguments>
```

The task runs in the directory it was called from, with standard input and output passed
through and the helper's exit status. The first run on a host downloads uv and the pinned Python
(about 40 MB, checked against the checksums in `mise.lock` and in uv); the copy's
`mise.local.toml` stops mise installing the repository's other tools (Rust and the rest) there.
Analyses on the orchestrating machine run the same tasks from the checkout (`local_task` in
[lib.sh](lib.sh)). A helper started in the background is stopped by its process group (`setsid`,
then `kill -- -<pid>`) or its systemd unit, since stopping `mise` alone leaves its children
running. Python that a tested client needs (pip, conan, the Hugging Face client, ansible-core)
comes from the client's own pinned Python ([tests/lab](../lab/README.md)) in venvs the scripts
make, or from the pins of the script testing it.

The helper servers have unit tests of their own, in process on loopback with nothing else
needed, in the gate as `mise run test:e2e-helpers` ([helpers_test.py](helpers_test.py)). By hand,
in this directory: `uv run --no-project python -B helpers_test.py`.

## Configuration

Everything is an environment variable; the defaults are placeholders.

| Variable | Default | Meaning |
|---|---|---|
| `E2E_SERVER` | required | SSH target of the server, e.g. `admin@server.example.test` |
| `E2E_CLIENT` | required | SSH target of the client |
| `E2E_SERVER_ADDR` | the host part of `E2E_SERVER` | the address the client reaches the server at |
| `E2E_DOMAIN` | `cache.example.test` | the caches' names: `github.`, `codeload.`, `mise-versions.`, `playwright.` below it, HashiCorp at `<domain>/hashicorp` |
| `E2E_HOST_GITHUB`, `_CODELOAD`, `_MISE`, `_PLAYWRIGHT`, `_SHARED` | derived from `E2E_DOMAIN` | one cache's name |
| `E2E_SCHEME` | `https` | `https` (the TLS listener) or `http` (the plain one) |
| `E2E_ADMIN` | `127.0.0.1:9464` | the admin listener, as seen on the server |
| `E2E_UNIT` | `cachedaddy` | the systemd unit |
| `E2E_SERVICE_USER` | `cachedaddy` | the system user it runs as (pick another name if a login user already has that one) |
| `E2E_BINARY` | `cachedaddy/target/release/cachedaddy` | the binary on the server, relative to the SSH user's home |
| `E2E_CLIENT_DIR` | `e2e` | scratch directory on the client, under its home |
| `E2E_OUT` | `./e2e-out` | logs of the run on the orchestrating machine; `checks.txt` collects every PASS and FAIL |

Each script names the further variables it reads at its top (the files it fetches, sizes and
timings), so a run can use other files or limits.

[config.example.toml](config.example.toml) is the server's configuration: plain HTTP on `:80`,
TLS on `:443` (a test CA and certificate made by `00-setup.sh`), `[limits] memory = "512MiB"`,
the presets `github-releases`, `codeload`, `mise-versions` and `playwright` (whose Chrome for
Testing builds redirect to `storage.googleapis.com` and whose `/dbazure/...` mirror redirects to
`playwright.download.prss.microsoft.com`, hosts each preset names itself), and one cache written
out: HashiCorp's releases under a path prefix, with a 1-minute TTL on its index pages so freshness
can be watched.

## Running

Build on the server first (`mise exec -- cargo build --release` in its clone), then:

```sh
export E2E_SERVER=admin@server.example.test E2E_CLIENT=admin@client.example.test
cd tests/e2e
./00-setup.sh server client accounting   # install, trust the CA, name the caches, count bytes
./01-correctness.sh                      # direct vs cold vs warm: sha256 and headers
./02-clients.sh mise playwright          # mise install and npx playwright install, cold then warm
E2E_SCHEME=http ./03-coalesce.sh all warm kill-half kill-all
./04-freshness.sh revalidate stale negative
./05-ranges.sh
E2E_SCHEME=http ./06-restart.sh restart orphan kill9 drain socket   # socket: the control run
./00-setup.sh socket && ./06-restart.sh socket                       # with socket activation
./07-eviction.sh limits budget pinned clear
./08-throughput.sh
./09-logs.sh health log
./00-setup.sh accounting-show stop
```

Most tests need files the cache has not seen: run them on a fresh store, or point the variables
at other files. They fetch about 3 GB from the internet in all, and keep concurrency against
upstreams low (the 64-client tests hit the cache, which makes one upstream fetch).

| Script | Test |
|---|---|
| `01-correctness.sh` | each cache: a real file directly, cold and warm through the cache; equal sha256; Content-Length, ETag, Content-Type, Accept-Ranges |
| `02-clients.sh` | `mise install` with `MISE_URL_REPLACEMENTS`, `npx playwright install chromium` (or `E2E_PLAYWRIGHT_BROWSERS`, e.g. `chromium firefox webkit`; `E2E_PLAYWRIGHT_VERSION` and, for a release older than the client's OS, `E2E_PLAYWRIGHT_HOST_PLATFORM`) with `PLAYWRIGHT_DOWNLOAD_HOST`; the warm run must take nothing from upstream |
| `03-coalesce.sh` | 64 clients on one cold file: one upstream fetch, identical bytes; half killed; all killed (the fetch still commits); the warm baseline |
| `04-freshness.sh` | revalidation past the TTL (304 upstream), stale on error with the upstream blocked by an nftables rule on the server, a remembered 404 |
| `05-ranges.sh` | single ranges, first and last byte, 416, several ranges; HEAD on a hit and a miss; a range of a file still arriving; `curl -C -` |
| `06-restart.sh` | restart during a download, a client-less fetch at shutdown, `kill -9` during a blob write, the SIGTERM drain, socket activation |
| `07-eviction.sh` | per-cache and global limits draining to the low-water mark, the orphan grace, a streamed entry kept while it streams, a reload |
| `08-throughput.sh` | iperf3 as the ceiling; one and 32 parallel warm downloads over HTTP and HTTPS; server RSS and CPU |
| `09-logs.sh` | every WARN and ERROR of the run, and the health endpoints through a drain |
| `blob-s3.sh` | the S3 blob store, on its own unit (`cachedaddy-blob-s3`, port 18120) in front of an origin it starts on the client (no internet): a 1 GiB file cold, warm and 32 parallel, on S3 and on the filesystem for comparison; eviction and the orphan sweep deleting objects while a client reads a pinned one; a stray object adopted and swept; a deleted object fetched again. It names the S3 store by an environment file on the server (`E2E_S3_ENV`: `S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`), which only the unit and curl read, and uses the key prefix `E2E_S3_PREFIX` (default `blob-s3-test/`), emptied by its `clean` step. Its other variables are at its top. `blob-s3.sh origin s3 fs evict clean` |
| `meta-pg.sh` | the PostgreSQL metadata store and coordinator, on their own units (`cachedaddy-meta-pg`, port 18121, and for `pair` also `cachedaddy-meta-pg-2`, port 18122) in front of an origin it starts on the client (no internet): one instance on the filesystem store, a 256 MiB file cold and warm, then 64 parallel cold downloads making one upstream fetch; then two instances sharing PostgreSQL and an S3 store, 32 clients on each for one cold file, making one upstream fetch across both, every client's bytes compared. It names the servers by an environment file on the server (`E2E_PG_ENV`: libpq's `PGHOST` as the address, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, and the S3 variables above), which only the units, psql and curl read, checks TLS as `verify-full` against `E2E_PG_TLS_NAME` with the CA in `E2E_PG_CA` (fetched from the server once if absent), and uses the schemas `E2E_PG_SCHEMA` (default `meta_pg_e2e`, and `_pair` after it) and the key prefix `E2E_PG_S3_PREFIX` (default `meta-pg-test/`), dropped and emptied by its `clean` step. `meta-pg.sh origin single pair clean` |
| `meta-disk-full.sh` | the redb metadata store on a disk that fills and gets room again, on its own unit (`cachedaddy-meta-full`, port 18197, admin 18198) with a generic HTTP cache in front of a local origin on the server (port 18196, no internet) and its metadata on a small tmpfs (`E2E_META_SIZE`, default `16m`): fills the tmpfs to the last byte while fetching (the store goes out of service, 503), frees it, and checks with no restart (the same process) that fetches are stored and served again, the files stored before are still hits, and the store logged going out of service and coming back. Needs `E2E_BINARY`, a release build on the server. `meta-disk-full.sh setup run stop` |
| `disk-full.sh` | the whole cache (blobs, spool, redb metadata) on one small loop-mounted ext4 image (`E2E_DISKFULL_SIZE`, default `256M`) that fills under load and gets room again, on its own unit (`cachedaddy-disk-full`, port 18273, admin 18274) with a generic HTTP cache in front of a local origin on the server (port 18272, no internet) and the evictor's free-space round off: stores a warm set, runs parallel fetchers (half hits, misses paced at `E2E_DISKFULL_MISS_RATE` a second), fills the image to the last byte, holds it full, frees it, and checks that every hit and miss is served while full (misses uncached), every answer is a 200 from a few seconds after it has room, the warm set is still hits, `/readyz` is ready at the end, and the process never changed. Prints each phase's answers, `/readyz` and the `cachedaddy_metadata_*` metrics. Needs `E2E_BINARY`, a release build on the server. `disk-full.sh setup run stop` |
| `replicas.sh` | two replicas (`cachedaddy-rep1` and `cachedaddy-rep2`, ports 18264 and 18265) sharing an S3 key prefix (`E2E_REP_S3_PREFIX`, default `replicas-e2e/`), PostgreSQL metadata and the PostgreSQL coordinator (schema `E2E_REP_SCHEMA`, default `replicas_e2e`), in front of an origin it starts on the client (no internet): `evict` reads files slowly from replica 2 while replica 1 is pushed past its budget, every download whole and right, the read leases and orphans sampled as it runs; `crash` kills replica 1 during a multipart upload and shows the restarted replica abort it once older than `abort_uploads_after`; `wait` times a client on replica 2 for an object replica 1 is fetching from a slow origin (the baseline for streaming across replicas). The same environment file and TLS checking as `meta-pg.sh` (`E2E_REP_ENV`, `E2E_REP_TLS_NAME`). `replicas.sh origin start evict crash wait clean` |
| `replicas-hosts.sh` | five replicas (`cachedaddy-rh1` to `-rh5`, ports 18301 to 18305, the internal listeners 18321 to 18325, admin on 28301 to 28305) spread round-robin over the hosts in `E2E_RH_HOSTS` (`lab.sh env` sets it from `LAB_REPLICAS`), sharing an S3 key prefix (`E2E_RH_S3_PREFIX`, default `replicas-hosts/`), PostgreSQL metadata and the coordinator (schema `E2E_RH_SCHEMA`, default `replicas_hosts`), streaming in-flight fetches to each other over TLS (`E2E_RH_TLS=0` for plain HTTP), in front of an origin and a budget fake on the client (no internet but for the real clients): see [Replicas on several hosts](#replicas-on-several-hosts). `replicas-hosts.sh setup clients hit coalesce stream baseline many fallback kill finish verify evict chaos rotate budgets purge outage audit clean` |
| `ipv6.sh` | IPv6 on three hosts on one segment (server, client, and a backends host with PostgreSQL and S3, `E2E_BACKENDS`), each given a unique local address at run time (`E2E_V6_SERVER`, `E2E_V6_CLIENT`, `E2E_V6_BACKENDS` on `E2E_V6_IFACE`; no IPv6 routing needed): two replicas on `[::]` (`cachedaddy-v6`, `cachedaddy-v6b`, ports 18180 to 18191) with PostgreSQL and S3 by IPv6 address and an origin bound to IPv6 alone (`ipv6-origin.py`); curl, pip and apt by literal, npm by an AAAA-only name, IPv4 through the same socket, an allowlist by IPv6 address; nginx setting `Forwarded` over IPv6; a replica streaming from the other over IPv6; socket activation and a handover on `[::]`; NAT64 with tayga and `fetch.nat64_prefixes`; k3s single-stack IPv6 with the chart (`ipv6-k3s-values.yaml`; the image as an OCI archive on the backends host, `E2E_V6_IMAGE`). `tests/lab/lab.sh ipv6` puts tayga, the pinned k3s installer, the binary and the image on the backends host. The environment file and TLS checking as `replicas.sh` (`E2E_V6_ENV`, `E2E_V6_TLS_NAME`). `ipv6.sh addrs origin backends start clients proxy stream activation nat64 k3s clean unaddrs` |
| `acme.sh` | ACME with DNS-01, on the lab's ACME host (`lab.sh acme`: BIND 9 with a delegated challenge zone taking TSIG-signed RFC 2136 updates, unbound, and Pebble issuing 5-minute certificates; `E2E_ACME_HOST`, `E2E_ACME_ADDR`, `E2E_ACME_ZONE`): two replicas (`cachedaddy-acme-a` and `-b`, TLS on 18240 and 18241) sharing PostgreSQL metadata and the coordinator keep one certificate for `cache.<zone>` and `*.cache.<zone>` through the `_acme-challenge` CNAME; both serve it, verified against Pebble's root, and the same one (one order); handshakes every 50 ms across renewals, none failing; BIND refusing the updates until a replica logs it, the certificate still served, and a renewal once they are taken again; no challenge record left. The environment file and TLS checking as `replicas.sh` (`E2E_ACME_ENV`, `E2E_ACME_TLS_NAME`). `acme.sh start issue renew refuse clean` |
| `s3-rgw.sh` | the S3 blob store on a real S3 service (written for Ceph RGW), with real clients, on its own unit (`cachedaddy-rgw`, port 18261, admin `127.0.0.1:28261`, data in `/var/lib/cachedaddy-rgw`), redb metadata: an npm cache, an OCI cache (Docker Hub) and a generic HTTP cache in front of an origin it starts on the client. 16 parallel cold `crane pull`s of one image (one upstream fetch per blob); `npm install` cold and `npm ci` warm; `crane pull`s cold and warm (digests as the registry's); a 1 GiB file over the part size (its object's ETag names the part count); a restart (nothing upstream, the same objects); a SIGKILL during a multipart upload (the incomplete upload it leaves, listed with `ListMultipartUploads`, and the entry fetched again); a budget below what is stored (the objects gone from the bucket, counted by listing); the bucket's lifecycle configuration (`E2E_RGW_LIFECYCLE_PUT=1` puts a rule aborting incomplete uploads under the prefix, reads it back and deletes it, only where the bucket has none). The store is named by `E2E_S3_ENV` on the server (`S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION` or `AWS_REGION`, the keys), read only by the unit's `EnvironmentFile` and curl, under the key prefix `E2E_S3_PREFIX` (default `s3-rgw-test/`), emptied with every upload aborted by its `clean` step. About 1 GB from the internet. `s3-rgw.sh setup parallel npm oci large restart interrupt evict lifecycle clean` |
| `envoy.sh` | cachedaddy behind Envoy terminating TLS ([envoy.yaml](envoy.yaml), the official release binary `E2E_ENVOY_VERSION` with its sha256 checked), on its own units (`cachedaddy-envoy`, plain HTTP on `127.0.0.1:18145` with `trusted_proxies = ["127.0.0.1/32"]`, admin `127.0.0.1:28145`, data in `/var/lib/cachedaddy-envoy`; `cachedaddy-envoy-proxy`, HTTPS on 18445, admin `127.0.0.1:19145`): one name (`E2E_ENVOY_NAME`, default `envoy.<E2E_DOMAIN>`) with OCI at the root and npm, PyPI, crates, Composer, Go, apt, git and GitHub releases below their paths, a test CA it makes in the client's system store and the name in its `/etc/hosts`. npm, pip, uv, cargo, Composer, Go, crane, apt, a git clone and a 102 MiB file through Envoy, cold then warm into empty client caches (the warm run makes no upstream request), with the URLs they record and the rewritten documents naming `https://<name>:18445`, never the internal address; with Envoy forwarding over HTTP/1.1 (`proxy-h1`) and h2c (`proxy-h2`); throttled downloads that complete with the tuned timeouts and are reset by Envoy's default 15 s route timeout (`proxy-defaults`); forwarding fields a client sends through Envoy and straight to cachedaddy's port (ignored), and what a client's `Forwarded` does when Envoy passes it on (`proxy-noscrub`); `trusted_proxies` unset (`untrusted`). About 0.5 GB from the internet. `envoy.sh setup client proxy-h1 fresh urls npm pip uv cargo composer go oci apt git large timeout spoof proxy-h2 fresh ... proxy-defaults timeout proxy-noscrub spoof proxy-h1 untrusted cleanup` |
| `pq-tls.sh` | post-quantum key exchange (the docs, *Post-quantum key exchange*), on its own unit (`cachedaddy-pq`, TLS on 18170 with the default `pq-only`, admin `127.0.0.1:28170`): a test CA (P-256) for `*.E2E_PQ_DOMAIN` (default `pq.example.test`, names in the client's `/etc/hosts` on marked lines); the startup log names the mode; openssl and curl agree X25519MLKEM768 and are refused when forced to X25519 or TLS 1.2; pip, uv, npm, node, cargo, go, Java's HttpClient, Maven, apt and podman each fetch through the cache (go and uv installed into the client's directory, pinned, when missing); an upstream with X25519MLKEM768 (`E2E_PQ_UPSTREAM_PQ`, default files.pythonhosted.org), a classical one (`E2E_PQ_UPSTREAM_CLASSICAL`, default ftp.gnu.org) counted as a fallback, and refused when held to `pq-only`; the `pq-first` escape hatch by reload. The TLS metrics after each step. A few MB from the internet. `pq-tls.sh setup clients upstreams hatch stop` |
| `tls-tail.sh` | HTTP/1.1 responses over TLS end on time (the docs, *Kernel TLS*), on its own unit (`cachedaddy-tls-tail`, TLS on 18460 with `tls.kernel` as `E2E_TLS_TAIL_KERNEL`, default on; admin `127.0.0.1:28460`; an origin on the server's loopback, 18461): bursts of parallel requests on fresh connections, timed, a request slower than `E2E_TLS_TAIL_STALL` seconds (default 5) a stall. `E2E_TLS_TAIL_KINDS` picks the hits: `docs` (compressible documents, streamed and encrypted by rustls; the default) and `files` (artefacts, sent with `sendfile` once the connection moves into the kernel's TLS). Prints the stalls and how many connections the kernel took; `observe` captures both hosts' sockets mid-round (`ss -tmi`) and `/proc/net/tls_stat`, to tell a tail held above TCP from one in TCP; `netem` adds delay or loss on the client. No internet. `tls-tail.sh setup warm bursts stop` |
| `listeners.sh` | caches per listener (the docs, *Caches per listener*), on its own unit (`cachedaddy-listeners`, plain HTTP on 18263 as listener `http`, TLS on 18440 as `https`, admin `127.0.0.1:28263`, data in `/var/lib/cachedaddy-listeners`): apt at the server's address on every listener, npm at `E2E_LISTENERS_NPM_HOST` (default `npm.listeners.example.test`, put in the client's `/etc/hosts` on one marked line) with `listeners = ["https"]` and a test CA. check-config shows both lists; `apt-get update` and `apt-get download` through the plain listener into a lists directory of its own; `npm view` and `npm install` refused over plain HTTP with the 404 of an unknown host, working over HTTPS; a reload putting npm on both listeners and back; `redirect_to_https` on the plain listener (by a reload): apt still answers there, npm's name is a 308 to the TLS listener's port for GET, HEAD and POST (curl -L follows it to npm), an unknown name and an IP literal stay 404 without a Location, and it is undone again. A few MB from the internet. `listeners.sh setup apt npm reload redirect stop` |
| `../load/npm-bigdocs.sh` | whether a few huge npm packuments (20 to 40 MB, synthetic, from a made-up registry it starts on the client) slow every other request: small packument requests at an open-loop rate beside clients looping over the big ones, cold, warm and while the big ones change upstream; the small requests' p99 must stay under 50 ms on the client and, inside the server (its access log), within 1.2× of the warm reference; on its own unit (`cachedaddy-npmbig`, plain HTTP on 18195, four CPUs). The steps and variables are in its header. `../load/npm-bigdocs.sh origin server prime baseline cold warm churn judge clean` |

## The npm cache

`npm.sh` runs its own instance beside the generic ones (unit `cachedaddy-npm`, plain HTTP on
`E2E_NPM_PORT`, default 18101, admin on `127.0.0.1:28101`, data in `/var/lib/cachedaddy-npm`),
in front of `E2E_NPM_UPSTREAM` (registry.npmjs.org). On the client it pins npm (with node), pnpm,
Yarn 1, Yarn 2+ and bun through mise, one directory each, and installs
[npm/package.json](npm/package.json) (about 350 packages, scoped and platform-specific ones
among them):

```sh
./npm.sh server clients
./npm.sh cold-warm      # per client: direct, then cold, warm and warm again through an empty cache
./npm.sh parallel       # 16 npm ci of one cold set at once: upstream fetches per distinct object
./npm.sh extras         # npm view, dist-tag, audit, search, ping, publish refused, an alias
./npm.sh cleanup        # stops and disables the unit, deletes its data, the hosts line and the client's installs
```

The lockfiles are compared with the direct install's, with the registry's URL normalised (npm,
Yarn 1 and bun record tarball URLs). Each check is a `PASS` or `FAIL` line in `checks.txt`.
`E2E_NPM_CLIENTS`, `E2E_NPM_PARALLEL`, the pinned versions (`E2E_NODE`, `E2E_PNPM`, `E2E_YARN1`,
`E2E_BERRY`, `E2E_BUN`) and `E2E_NPM_PACKAGE_JSON` change what runs; sixteen npm processes need
`E2E_NPM_PARALLEL_NODE_OPTIONS` (a small heap) to fit a 4 GB client. It fetches about 2.5 GB
from the registry in all (packuments arrive uncompressed, see the docs, *npm*).

Each script prints what it measured and `PASS` or `FAIL` lines, and appends them to
`$E2E_OUT/checks.txt`. A FAIL is a finding to chase, not something to rerun until it passes.

## The PyPI caches

[pypi.sh](pypi.sh) runs on its own unit (`cachedaddy-pypi`, plain HTTP on port 18102, admin on
`127.0.0.1:28102`, data in `/var/lib/cachedaddy-pypi`), so it runs beside the caches above. It
needs only `E2E_SERVER`, `E2E_CLIENT` and the binary (`E2E_BINARY`), plus mise and pipx on the
client; `E2E_PYPI_*` at its top change the port, the pinned python, uv and poetry, the
requirement set and the large wheel (CPU torch, about 185 MB). About 1.5 GB from the internet:

```sh
./pypi.sh setup client pages fresh pip fresh uv parallel clients legacy stop
```

`client` pins the tools and resolves the sets with hashes directly against pypi.org and the
PyTorch index; `pip` and `uv` install them with `--require-hashes`, cold then warm (the warm run
must make no upstream request); `parallel` runs 16 cold `uv pip install`s at once and counts the
upstream fetches against the objects; `clients` checks `[[tool.uv.index]]`, poetry, pipx and
`--extra-index-url` across two caches; `stop` disables the unit and deletes its data. The `pypi`
cache serves its index at `/index` too (`index_paths`): `index-paths` checks a page is the same
under both, installs `E2E_PYPI_PATHS_SET` (requests, about 1 MB) with pip through `/index/`, then
with uv through `/simple/`, which must fetch nothing upstream. It pins its own tools, so
`./pypi.sh setup index-paths stop` runs alone.

`legacy` checks `legacy_files`, a move from another proxy without locking again, in both shapes:
`project` on the `pypi` cache (`/pypi/index/<project>/<filename>`, `E2E_PYPI_LEGACY_SET`) and
`flat` on `pytorch-cpu` (`/pytorch-cpu/whl/cpu/<filename>`, `E2E_PYPI_LEGACY_FLAT_SET`, plus
the `+cpu` wheel `E2E_PYPI_LEGACY_LOCAL` for pip; about 3 MB in all). For each, it locks the set
with uv through the cache under the old index path and rewrites the lock's file URLs into the old
layout with [pypi-legacy-lock.py](pypi-legacy-lock.py), which also writes a requirements file of
`name @ <old url> --hash=...` lines; checks a wheel and its `.metadata` by their old URLs against
the page's digests; then, each on an empty store, runs `uv sync --locked` and `pip install
--no-deps --require-hashes` cold and warm. The warm runs must fetch nothing upstream, and the
access log must show the old URLs asked for and never the cache's own. It pins its own tools:
`./pypi.sh setup legacy stop` runs alone.

## The Maven caches

[maven.sh](maven.sh) runs on its own unit (`cachedaddy-maven`, plain HTTP on port 18105, admin
on `127.0.0.1:28105`, data in `/var/lib/cachedaddy-maven`): Maven Central at `/maven2` and the
Gradle plugin portal at `/gradle-plugins`. It needs `E2E_SERVER`, `E2E_CLIENT` and the binary,
plus Maven, a JDK and mise (Gradle through it) on the client; `E2E_MAVEN_*` at its top change
the port, the pinned Gradle, the Spring Boot version and starters, and the parallel run. About
0.5 GB from the internet:

```sh
./maven.sh setup client direct maven fresh gradle parallel extras stop
```

`direct` resolves a Spring Boot web application with `mvn dependency:go-offline` (no mirror) and
a Gradle build of the same starters with `--write-verification-metadata sha256`, straight from
upstream; `maven` runs `go-offline` through a `<mirror>` (mirrorOf `*`) cold then warm, each into
an empty local repository, and compares every file's sha1 with the direct run's (the warm run
must make no upstream request); `gradle` runs the build through the caches (plugins through
`pluginManagement`), cold (its verification metadata must equal the direct run's) then warm
under strict verification with the direct run's metadata; `parallel` runs 16 cold `go-offline`s
at once, each with its own local repository, and counts the upstream fetches against the
objects; `extras` checks the replayed checksum fields against Central's, a remembered 404, the
strict layout and a refused deploy; `stop` disables the unit and deletes its data.

## A minimum release age

[min-age.sh](min-age.sh) runs on its own unit (`cachedaddy-minage`, plain HTTP on port 18156,
admin on `127.0.0.1:28156`, data in `/var/lib/cachedaddy-minage`): npm, PyPI, crates, Go and
Composer twice, at `/aged/<ecosystem>` with a `min_age` of `E2E_MINAGE_AGE_DAYS` (3) days and at
`/plain/<ecosystem>` without one. It needs `E2E_SERVER`, `E2E_CLIENT` and the binary, plus mise
on the client (node, pnpm, python, uv, rust and go through it; PHP from the archive and Composer
checked by sha256). `E2E_MINAGE_*` at its top change the port, the versions and the packages
(the AWS SDKs by default: each publishes several times a week). A few hundred MB:

```sh
./min-age.sh setup client npm pnpm pip uv cargo go composer metrics stop
```

Each client step resolves its package through both caches: through `/plain` it must get the
newest version upstream lists, through `/aged` one released before the cutoff (now minus the age,
read from upstream's own metadata), and an exact pin of the newest through `/aged` must fail as
the client reports a missing version (Go: `403 Forbidden`; cargo also has its crate file answered
404). pnpm runs with its own `minimum-release-age` set to 0, so only the cache's applies. When
upstream has nothing younger than the age, the step says so and skips those checks. `metrics`
prints `cachedaddy_min_age_withheld_total` and the policy's log lines.

## The crates cache

[crates.sh](crates.sh) runs on its own unit (`cachedaddy-crates`, plain HTTP on port 18107,
admin on `127.0.0.1:28107`, data in `/var/lib/cachedaddy-crates`): crates.io at `/crates`. It
needs `E2E_SERVER`, `E2E_CLIENT` and the binary, plus mise on the client (rust through it, the
minimal profile). `E2E_CRATES_*` at its top change the port, the pinned rust, the project's
dependencies, the target fetched, the parallel run and the index TTL waited out. About 0.2 GB
from the internet, most of it the toolchain (each fetch of the project is 12 MB):

```sh
./crates.sh setup client direct fresh fetch parallel revalidate forms extras stop
```

- `direct` runs `cargo fetch` for a project depending on tokio, serde, clap and reqwest, straight
  from crates.io, into an empty `CARGO_HOME`.
- `fetch` runs `cargo fetch` through the cache with source replacement, three times, and
  compares every `.crate`'s sha256 and the `Cargo.lock` with the direct run's:
  - cold, resolving with no lockfile;
  - warm at once, with `--locked`, which must make no upstream request;
  - warm again past the index TTL, which may only revalidate index files.
- `parallel` runs 16 cold `cargo fetch --locked` at once, each with its own `CARGO_HOME`, and
  counts the upstream fetches against the objects.
- `revalidate` resolves twice with one `CARGO_HOME`: cargo asks every index file again with the
  `ETag` it kept, and the cache answers 304.
- `forms` fetches through the index at the cache's root and through the `[registries]` form.
- `extras` checks:
  - the rewritten `config.json`;
  - a crate with build metadata, verified against its index `cksum`;
  - a wrong checksum, refused;
  - a missing crate's remembered 404;
  - `cargo search`;
  - a refused `cargo publish`.
- `stop` disables the unit and deletes its data.

## The RubyGems cache

[rubygems.sh](rubygems.sh) runs on its own unit (`cachedaddy-rubygems`, plain HTTP on port
18151, admin on `127.0.0.1:28151`, data in `/var/lib/cachedaddy-rubygems`): RubyGems.org at
`/rubygems`. It needs `E2E_SERVER`, `E2E_CLIENT` and the binary; the client gets Ruby, Bundler
and a compiler from its own distribution (apt). `E2E_RUBYGEMS_*` at its top change the port, the
Gemfile's gems, the parallel run, Bundler's `--jobs` and the gem `minage` expects a young release
of. Each run of the project fetches its gems and `/versions` (24 MB), so a whole round is a few
hundred MB from the internet:

```sh
./rubygems.sh setup client direct fresh install source parallel revalidate gem extras minage stop
```

- `direct` runs `bundle install` for a Gemfile of Rails, Puma, sqlite3, Sidekiq and rspec-rails,
  straight from RubyGems.org, into an empty Bundler home and path.
- `install` runs `bundle install` through the cache as Bundler's mirror of RubyGems.org
  (`bundle config set mirror.https://rubygems.org`), and compares every `.gem`'s sha256 and the
  `Gemfile.lock` with the direct run's:
  - cold, resolving with no lockfile;
  - warm, frozen to the direct run's lockfile, which must make no upstream request.
- `source` installs with the cache as the Gemfile's `source`.
- `parallel` runs 16 cold frozen `bundle cache --no-install` at once (resolving and downloading
  every gem as `bundle install` does, without building extensions), each with its own Bundler
  home and path, compares each run's gems with the direct run's, and counts the upstream
  fetches (answers with a body; a run past `index_ttl` may also revalidate, 304) against the
  objects. Each Bundler holds about 265 MB: on a 4 GB client the OOM killer may take a few once
  their gems are down, which the step reports apart.
- `revalidate` installs twice with one Bundler home: the second asks `/versions` by range from
  its copy's size, with its `ETag`, and the cache answers 206 or 304.
- `gem` adds the cache with `gem sources --add` and installs a gem with `gem install`.
- `extras` checks:
  - `/versions` whole (its `ETag` the file's MD5, its `Repr-Digest` its SHA-256), by range (206
    with the whole file's digest), and with its `ETag` (304);
  - a gem against its info file's `checksum`;
  - a missing gem's remembered 404;
  - a refused `gem push`, push and yank (405) without asking upstream.
- `minage` restarts the unit with a 3-day `[min_age]`: the young versions of a gem released often
  (aws-sdk-core) are left out of its info file, whose `ETag` is still its MD5; `bundle lock`
  resolves an older one, a pin of the newest fails, and its `.gem` is 404. The unit is restarted
  without it.
- `stop` disables the unit and deletes its data.

## The pub cache

[pub.sh](pub.sh) runs on its own unit (`cachedaddy-pub`, plain HTTP on port 18200, admin on
`127.0.0.1:28200`, data in `/var/lib/cachedaddy-pub`): pub.dev at `/pub`, and at `/pub-held` with
a minimum release age (`E2E_PUB_MIN_AGE`, 30 days by default). It needs `E2E_SERVER`,
`E2E_CLIENT` and the binary; the client gets the Dart SDK from its official archive (version
`E2E_PUB_DART`, checked against the archive's published SHA-256; about 270 MB). `E2E_PUB_*` at its
top change the port, the SDK, the project's dependencies, the parallel run and the package the
extras check. Each run of the project fetches about 8 MB of archives:

```sh
./pub.sh setup client direct fresh install parallel revalidate extras min-age flutter-client flutter stop
```

- `direct` runs `dart pub get` for a project of `args`, `http`, `shelf`, `intl`, `yaml` and more,
  with `build_runner`, `json_serializable` and `test` as development dependencies (71 packages),
  straight from pub.dev into an empty pub cache.
- `install` runs `dart pub get` through the cache (`PUB_HOSTED_URL`), each into an empty pub
  cache, and compares the SHA-256 the client computed of every archive (its `hosted-hashes`) and
  the `pubspec.lock` with the direct run's, each package's `url` aside:
  - cold, resolving with no lockfile;
  - warm, `--enforce-lockfile` on the direct run's lockfile, which must make no upstream request.
- `parallel` runs 16 cold `dart pub get --enforce-lockfile` at once under the client's lock, each
  with its own pub cache, compares each run's archives with the direct run's, and counts the
  upstream answers with a body against the objects.
- `revalidate` upgrades twice with one pub cache: the second asks each listing with the `ETag` of
  the client's own copy, and the cache answers 304.
- `extras` checks:
  - the latest `path` archive by the URL the cache's listing gives, equal to pub.dev's and to the
    listing's `archive_sha256`;
  - the same archive under a digest it does not have, cut short;
  - the advisories and the deprecated version document;
  - a missing package's remembered 404;
  - publishing refused (405, the spec's error object) without asking upstream.
- `min-age` picks the first of `E2E_PUB_MIN_AGE_CANDIDATES` (Dart packages that publish often)
  whose newest version on pub.dev is younger than the age, and checks through `/pub-held` that its
  listing leaves out every version that young (by pub.dev's `published`) with `latest` moved to the
  newest one left, that `dart pub get` with `<package>: any` resolves that version where pub.dev
  resolves the newest, that a pin of the newest fails to resolve, and that the newest archive is
  refused with 404 and the spec's error object.
- `flutter-client` installs the Flutter SDK from its release archive (version `E2E_PUB_FLUTTER`,
  checked against the SHA-256 Flutter's release list gives; about 1.5 GB, 2.6 GB unpacked, held
  under the client's lock `E2E_PUB_CLIENT_LOCK` while it unpacks) with its own `HOME` below the
  client's directory, and writes a Flutter app's `pubspec.yaml` (`E2E_PUB_FLUTTER_DEPENDENCIES`):
  `flutter`, `flutter_localizations` and `flutter_test` from the SDK, and pub.dev packages that
  depend on them (`provider`, `flutter_riverpod`, `go_router` and federated plugins).
- `flutter` runs `flutter pub get` for the app straight from pub.dev, then on an empty store
  through the cache, cold and warm (`--enforce-lockfile`, nothing upstream), each into an empty
  pub cache, comparing the archives of the app's lock and its `pubspec.lock` as `install` does;
  the SDK's packages must be `source: sdk` in the lock and never asked of the cache. Flutter also
  fetches its own tool's packages into a pub cache it has not used before; they are counted, not
  compared.
- `stop` disables the unit, deletes its data and removes the client's directory, the SDKs with it.

## The Composer cache

[composer.sh](composer.sh) runs on its own unit (`cachedaddy-composer`, plain HTTP on port
18108, admin on `127.0.0.1:28108`, data in `/var/lib/cachedaddy-composer`): Packagist at
`/composer` with `dist_hosts = ["gitlab.com"]` (`E2E_COMPOSER_DIST_HOSTS`), and again at
`/composer-offline` with `online = "refuse"`. It needs `E2E_SERVER`, `E2E_CLIENT` and the
binary, plus sudo on the client (PHP's CLI from the distribution's archive). Composer is its
versioned phar, its sha256 checked. `E2E_COMPOSER_*` at its top change the port, Composer's
version and sha256, the project's requirements, the dist hosts and the parallel run. About
0.2 GB from the internet (each resolution of the project is about 75 packages, 8 MB):

```sh
./composer.sh setup client direct fresh install unreachable lockmove unversioned parallel revalidate extras stop
```

- `direct` runs `composer update` for a project requiring laravel/framework, guzzle, monolog and
  haydenpierce/class-finder (its archives on GitLab), straight from Packagist, with an empty
  `COMPOSER_HOME` and cache.
- `install` goes through the cache (`composer config -g repos.packagist composer ...` and
  `secure-http false`), each with an empty `COMPOSER_HOME` and cache, and compares every
  archive's sha256 and the lock with the direct run's: the lock must be the same, dist URLs
  included, but for each package's `dist.mirrors` (which must be the cache's mirror) and
  `notification-url`:
  - cold, `composer update`, resolving;
  - warm, `composer install` from that lock, which must make no upstream request;
  - warm again, resolving, which must make none inside the metadata TTL.
- `unreachable` stops the unit and runs `composer install` from the cache's lock: every archive
  must come from its `dist.url` (no package from source), equal to the direct run's.
- `lockmove` runs `composer update --lock` through the cache on the direct run's lock: every
  package must gain the cache's mirror and nothing else may change; then `composer install`
  from it must take every archive through the cache.
- `unversioned` writes the direct run's lock with every package's dist mirror set to
  `<cache>/dists/%package%/%reference%.%type%` (as a mirror whose template has no version leaves
  a lock) and runs `composer install` from it with no repository configured, on an empty store
  then warm: every archive must be asked for in that shape and answered 200 (the access log),
  with no "trying the next URL" line and each sha256 equal to the direct run's; the warm run
  fetches nothing upstream.
- `parallel` runs 16 cold `composer update` at once, each with its own `COMPOSER_HOME` and
  cache, and counts the upstream fetches against the objects.
- `revalidate` resolves twice with one `COMPOSER_HOME`: Composer asks every metadata file again
  with `If-Modified-Since`, and the cache answers 304.
- `extras` checks the rewritten `packages.json` (its mirror), a metadata file equal to
  Packagist's byte for byte, a mirror request for an unknown reference (404), `composer search`,
  `composer audit`, a missing package's 404, a refused write, a resolution and an audit through
  the offline cache, and which hosts the locks' dist URLs name.
- `stop` disables the unit and deletes its data.

## The Go module cache

[go.sh](go.sh) runs on its own unit (`cachedaddy-go`, plain HTTP on port 18106, admin on
`127.0.0.1:28106`, data in `/var/lib/cachedaddy-go`): one `go` cache at `/go` with every default
(proxy.golang.org, sum.golang.org proxied). It needs `E2E_SERVER`, `E2E_CLIENT`, the binary and
mise on the client (Go through it); `E2E_GO_*` at its top change the port, the pinned Go, the
program's requirements, the toolchain asked for and the parallel run. About 0.4 GB from the
internet:

```sh
./go.sh setup client direct cold warm parallel extras toolchain stop
```

`direct` runs `go mod tidy` and `go build` for a program depending on cobra, viper, gin,
BurntSushi/toml and the AWS SDK v2 (config and S3) straight from proxy.golang.org; `cold` and
`warm` run `go mod tidy` (no `go.sum`, so every module is looked up in the checksum database),
`go build` and `go mod download` with `GOPROXY` set to the cache alone, `GOSUMDB` and
`GONOSUMDB` untouched and `HTTPS_PROXY` at a closed port, so the go command can reach nothing but
the cache: `go.sum` must equal the direct run's, lookups must go through the cache, and the warm
run must make no upstream request; `parallel` runs 16 cold `go mod download`s at once on an empty
store, each with its own module cache, and counts the upstream fetches against the objects;
`extras` runs `go get` of `@latest` and of a branch, `go list -m -versions`, a module that does
not exist (a 404 error), refused paths and a write, and compares lookups and tiles with
sum.golang.org's; `toolchain` has `GOTOOLCHAIN=auto` download a newer Go through the cache;
`stop` disables the unit and deletes its data.

## The apt cache

[apt.sh](apt.sh) runs on its own unit (`cachedaddy-apt`, plain HTTP on port 18104 and HTTPS on
18114 with a test CA it makes, admin on `127.0.0.1:28104`, data in `/var/lib/cachedaddy-apt`):
one apt cache with the Ubuntu and Debian archives and security archives, PostgreSQL's and
Docker's repositories, and a repository the client serves itself, each under its own path, and
the archives' host names as aliases for proxy mode. It needs `E2E_SERVER`, `E2E_CLIENT`, the
binary (`E2E_BINARY`), podman on an Ubuntu client, and the client reachable from the server on
`E2E_APT_REPO_PORT` (18199); `E2E_APT_*` at its top change the set, the images and the timings.
About 450 MB from the internet:

```sh
./apt.sh setup keys point update proxy https install parallel debian thirdparty republish restore stop
```

`point` backs up the client's own sources and lists and points them at the cache, and `restore`
puts both back; `update` is `apt-get update` cold then warm (nothing upstream); `proxy` and
`https` read the same entries through `Acquire::http::Proxy` and the TLS listener; `install` is
`apt-get install` of the set in Ubuntu containers, cold then warm, with every `.deb` checked
against the archive's index and some downloaded directly; `parallel` runs 16 Debian containers'
`update` and `install --download-only` at once on the cold Debian archive and counts upstream
fetches against the objects; `debian` adds `apt-get download` and `apt-get source`;
`keys` fetches PostgreSQL's and Docker's signing keys through the cache (cold, then warm with
nothing upstream; the vendors' own bytes; `gpg --dearmor`) and runs `apt-get update` of both
repositories with those keyrings, and checks that other paths beside them stay 404 without asking
upstream; `thirdparty` uses the vendors' `Signed-By` keys fetched directly; `republish` republishes a by-name signed
repository while clients loop `apt-get update`, through the cache and directly, and counts Hash
Sum mismatches; `stop` disables the unit and deletes its data.

## The rpm cache

[rpm.sh](rpm.sh) runs on its own unit (`cachedaddy-rpm`, plain HTTP on port 18164, admin on
`127.0.0.1:28164`, data in `/var/lib/cachedaddy-rpm`): one rpm cache with Fedora's, Rocky
Linux's, Docker's and openSUSE's trees, each under its own path (`E2E_RPM_*_UPSTREAM`, one URL or
several mirrors separated by spaces; a mirror close to the server makes the run much faster than
the projects' main hosts; openSUSE's is one mirror's tree by default, since download.opensuse.org
redirects to mirrors on many hosts). It needs `E2E_SERVER`, `E2E_CLIENT`, the binary (`E2E_BINARY`), nft on
the server and podman on the client; `E2E_RPM_*` at its top change the sets, the images and the
timings. About 1 GB from the internet:

```sh
./rpm.sh setup fedora docker parallel stale zypper stop
```

`fedora` is `dnf install` of the set in Fedora containers with `metalink=` replaced by `baseurl=`,
cold then warm (nothing upstream), every package checked with `rpm -K` and some fetched directly;
`docker` uses Docker's repository with `repo_gpgcheck=1`; `parallel` empties the store and runs
16 Rocky Linux containers' `dnf install --downloadonly` at once with `repo_gpgcheck=1`, counting
upstream fetches against the objects; `stale` refuses the unit's own upstream connections (an
nftables rule on its user) past the Rocky metadata TTL and runs dnf on the last good metadata;
`zypper` is `zypper refresh` and `install` in openSUSE Leap, cold then warm; `stop` disables the
unit, deletes its data and removes the images it pulled.

## The apk cache

[apk.sh](apk.sh) runs on its own unit (`cachedaddy-apk`, plain HTTP on port 18165, admin on
`127.0.0.1:28165`, data in `/var/lib/cachedaddy-apk`): one apk cache with Alpine's tree under
`/alpine` and edge's CDN tree under `/edge` (`E2E_APK_*_UPSTREAM`, one URL or several mirrors
separated by spaces), their hosts as aliases for proxy mode, indexes fresh for
`E2E_APK_INDEX_TTL` (300 s). It needs `E2E_SERVER`, `E2E_CLIENT`, the binary (`E2E_BINARY`), nft
on the server and podman on the client; `E2E_APK_*` at its top change the set, the images and
the timings. About 300 MB from the internet:

```sh
./apk.sh setup install proxy parallel stale stop
```

`install` is `apk add` of the set in Alpine 3.22 (apk-tools 2), 3.23 and edge (apk-tools 3)
containers, cold then warm (nothing upstream), the packages compared cold against warm and with
the mirror's; `proxy` reaches the same entries through `http_proxy`; `parallel` empties the store
and runs 16 containers' `apk add` at once, counting upstream fetches against the objects; `stale`
refuses the unit's own upstream connections (an nftables rule on its user) past the index TTL and
runs `apk update` and `apk add` on the last good indexes; `stop` disables the unit, deletes its
data and removes the images it pulled.

## The Arch Linux (pacman) cache

[arch.sh](arch.sh) runs on its own unit (`cachedaddy-arch`, plain HTTP on port 18251, admin on
`127.0.0.1:28251`, data in `/var/lib/cachedaddy-arch`): one arch cache under `/arch`
(`E2E_ARCH_PREFIX`) with an Arch Linux mirror's tree under `/archlinux` (`E2E_ARCH_UPSTREAM`, one
URL or several mirrors separated by spaces), databases fresh for `E2E_ARCH_DATABASE_TTL` (300 s),
and a `/signed` tree whose origin the `signed` step makes on the client (port
`E2E_ARCH_ORIGIN_PORT`, 18253, which the server must reach; databases fresh for
`E2E_ARCH_SIGNED_TTL`, 30 s). It needs `E2E_SERVER`, `E2E_CLIENT`, the binary (`E2E_BINARY`), nft
on the server and podman on the client; `E2E_ARCH_*` at its top change the set, the image and the
timings. About 200 MB from the internet:

```sh
./arch.sh setup install signed parallel stale stop
```

`install` is `pacman -Syu` of the set in Arch Linux containers, cold then warm (nothing upstream),
every package fetched cold counted as verified against its sync database (the unit logs checksum
verification at debug), the packages compared cold against warm and with the mirror's; `signed`
starts an origin container that signs its repository's database with a key made at run time
(`repo-add --sign`), has a client trusting that key refresh with `SigLevel = Required
DatabaseRequired`, republishes, and refreshes again within and past the TTL, pacman verifying the
signature each time; `parallel` empties the store and runs 16 containers' `pacman -Syu` at once,
counting upstream fetches against the objects; `stale` refuses the unit's own upstream connections
(an nftables rule on its user) past the database TTL and runs `pacman -Syu` on the last good
databases; `stop` disables the unit, deletes its data and removes the images it pulled.

## The FreeBSD pkg cache

[freebsd.sh](freebsd.sh) runs on its own unit (`cachedaddy-freebsd`, plain HTTP on port 18257,
admin on `127.0.0.1:28257`, data in `/var/lib/cachedaddy-freebsd`): one freebsd cache with
`pkg.FreeBSD.org`'s tree under `/freebsd` (`E2E_FREEBSD_UPSTREAM`), its host as an alias for proxy
mode, the catalogue fresh for `E2E_FREEBSD_INDEX_TTL` (420 s). The client is the real pkg, built
for Linux on the client from its release tarball (`E2E_FREEBSD_PKG_VERSION`, 2.9.4, its SHA-256
checked; pkg is portable C and its own CI builds it on Ubuntu) and run under sudo with the FreeBSD
ABI named (`-o ABI=FreeBSD:14:amd64`) and fingerprint checking on, so every catalogue's signature
and every package's digest is checked by pkg itself. No FreeBSD machine is needed. It needs
`E2E_SERVER`, `E2E_CLIENT` and the binary (`E2E_BINARY`); `E2E_FREEBSD_*` at its top change the
repositories, the sets and the timings. About 150 MB from the internet:

```sh
./freebsd.sh setup client install update proxy edges parallel stop
```

`client` builds pkg once; `install` runs `pkg update` and `pkg fetch -d` of a set from the
ports `latest` repository of FreeBSD 14 and the base system's `base_latest` of FreeBSD 15 (its
packages in `Hashed/` at the repository's root), straight from `pkg.FreeBSD.org`, then through the
cache cold and warm (nothing upstream), the packages identical in all three; `update` runs
`pkg update` on a current catalogue within the TTL (nothing upstream) and past it (`meta.conf` and
the catalogue revalidated without a body, pkg answered 304 and up to date); `proxy` reaches the
same entries through `HTTP_PROXY` with the upstream's own URL (hits, and no miss on a key the cache
already held: a build upstream published meanwhile brings misses under new names only); `edges` checks `HEAD`,
`If-Modified-Since` and the refusals with curl; `parallel` empties the store, fetches the
catalogue once, and runs 16 `pkg fetch` of a cold set at once, counting upstream fetches against
the objects; `stop` disables and uninstalls the unit and deletes the client's run directories.

## The OCI registry cache

[oci.sh](oci.sh) runs on its own unit (`cachedaddy-oci`, plain HTTP on port 18103, admin on
`127.0.0.1:28103`, data in `/var/lib/cachedaddy-oci`): one `oci` cache at the root of the
listener in front of Docker Hub, ghcr.io, quay.io, registry.k8s.io and gcr.io, tags fresh for
`E2E_OCI_TTL` (`90s`, so revalidation can be watched). It needs `E2E_SERVER`, `E2E_CLIENT` and
the binary, plus podman, mise (oras and crane through it) and jq on the client; `E2E_OCI_*` at
its top change the port, the images and the parallel pull. Under 0.5 GB from the internet, a
few dozen Docker Hub manifest `GET`s:

```sh
./oci.sh ratelimit setup client direct cold warm revalidate containerd mirror push referrers parallel ratelimit stop
```

`direct` reads each image's digests straight from its registry; `cold`, `warm` and `revalidate`
pull alpine, nginx (a multi-arch index), python:3.13-slim and a ghcr.io image with podman through
the cache and compare digests and image IDs with the direct ones (the warm run, with crane and
oras too, must make no upstream request; past the ttl only `HEAD`s may go upstream);
`containerd` sends containerd's requests (`HEAD` of the tag with `?ns=`, `GET` by digest) and
dockerd's mirror path with curl, for registries podman does not pull from; `mirror` pulls with a
podman `registries.conf` mirror; `push` checks pushes get `UNSUPPORTED`; `referrers` runs
`oras discover` of subjects pinned by digest (`E2E_OCI_REFERRERS`: a notation-signed image on
Docker Hub, which serves the referrers API, and a cosign-signed one on ghcr.io, which answers it
404 and keeps referrers under the tag schema) through the cache, cold then warm, against the same
straight from the registries, then with an `artifactType` filter (applied by the cache where
the registry ignores it, with `OCI-Filters-Applied`), and checks the `referrers` row of `/stats`;
`parallel` runs 16
cold `crane pull`s of one image and counts upstream fetches per blob; `ratelimit` prints Docker
Hub's rate-limit headers for the address (a `HEAD`, which is not counted).

Each run keeps its client state in its own client directory (`E2E_OCI_CLIENT_DIR`, default
`e2e-oci`): podman runs with its own store there (`--root`, `--runroot`) and oras with no cache,
so a client shared with other runs is no matter. podman skips any layer its store holds under
any image's name, so with the user's shared store another run's images made `cold` skip blobs
that the warm crane and oras pulls then fetched upstream. `cold` starts from an empty podman
store; `stop` deletes the client directory.

## The git cache

[git.sh](git.sh) runs on its own unit (`cachedaddy-git`, plain HTTP on port 18109, admin on
`127.0.0.1:28109`, data in `/var/lib/cachedaddy-git`): three `git` caches, `github` at `/github`
(refs fresh for 30 minutes, so warm runs ask nothing upstream), `gitlab` at `/gitlab`, and
`origin` at `/origin` in front of a git server the script runs on the client (git's
`http-backend` behind a small Python CGI server, port `E2E_GIT_ORIGIN_PORT`, default 18271, which
the server reaches at `E2E_CLIENT_ADDR`, default the host part of `E2E_CLIENT`), with short TTLs so a push can be watched arriving. It needs
`E2E_SERVER`, `E2E_CLIENT`, the binary, and git, curl and bc on the client (the CGI server is
a [Python helper](#python-helpers));
`E2E_GIT_*` at its top change the port, the repositories and the parallel run. About 1.2 GB
from the internet (git/git, about 320 MB, cloned directly and through the cache):

```sh
./git.sh setup origin direct fresh cold warm v0 shallow parallel renamed moved extras stop
```

Every clone through the cache rewrites `https://github.com/` and `https://gitlab.com/` with
`url.<cache>.insteadOf` (in `GIT_CONFIG_*`) and sets `HTTPS_PROXY` to a closed port, so git
reaches nothing but the cache. `direct` clones octocat/Hello-World, BurntSushi/ripgrep and
git/git straight from GitHub; `cold` and `warm` clone them through the cache (protocol v2) and
compare HEAD and every ref with the direct clone, with `git fsck --full`, and the warm run must
make no upstream request; `v0` does the same with `protocol.version=0`; `shallow` runs
`--depth=1`, `--filter=blob:none` and actions/checkout's fetch of one commit into an empty
repository, cold then warm; `parallel` runs 16 cold clones of one repository on an empty store
and expects three upstream requests (the v2 capabilities, `ls-refs` and the pack); `renamed`
clones and fetches `old-name.git`, which the client's server answers with a 301 to `repo.git`
for every request, POSTs included, as a forge does after a rename; `moved`
pushes to the client's own server and fetches through the cache before and after the refs TTL,
then asks for a commit before it is pushed (`not our ref`, kept for the pack TTL) and again after;
`extras` checks a missing repository ("not found", no credential prompt), a push (405), push
URLs with `pushInsteadOf`, a GitLab clone and the dumb protocol's paths (404); `stop` stops the
client's server, disables the unit and deletes its data.

[lfs.sh](lfs.sh) runs Git LFS through git caches on its own unit (`cachedaddy-lfs`, plain HTTP on
port 18268, admin on `127.0.0.1:28268`, data in `/var/lib/cachedaddy-lfs`): `github` at
`/github` and `hf` at `/hf` (Hugging Face), every LFS default. It needs git-lfs on the client.
The variables `E2E_LFS_*` at its top change the port, the repositories and the parallel run.
About 120 MB from the internet:

```sh
./lfs.sh setup endpoint direct fresh cold warm parallel extras stop
```

Every clone sets `url.<cache>.insteadOf` and nothing else for LFS, and `HTTPS_PROXY` to a closed
port, so neither git nor git-lfs reaches anything but the cache. `endpoint` checks that git-lfs
takes its server from the rewritten remote (`git lfs env`); `direct`, `cold` and `warm` clone
jimthoburn/github-lfs-example (GitHub, signed storage URLs on
`github-cloud.githubusercontent.com`) and hf-internal-testing/tiny-random-bert (Hugging Face,
CDN URLs below `hf.co`) and compare HEAD and every file's SHA-256 with the direct clone, with no
LFS pointer left and `git lfs fsck` clean; the warm run must make no upstream request. `parallel`
runs 16 cold clones on an empty store and expects each LFS object fetched upstream once;
`extras` pulls LFS files after a `GIT_LFS_SKIP_SMUDGE` clone, one path and then the rest, and
checks that `git lfs push` is refused with the cache's message.

The scripts change the server: they restart cachedaddy, add and remove a systemd drop-in, edit
the github cache's `max_size` in the configuration, and add nftables tables (`e2e_block`, removed
after the test, and `e2e_acct`, a counter). Use hosts that exist for this.

## The Helm chart repository caches

[helm.sh](helm.sh) runs on its own unit (`cachedaddy-helm`, plain HTTP on port 18269, admin on
`127.0.0.1:28269`, data in `/var/lib/cachedaddy-helm`): one `helm` cache per repository at
`/helm/<name>`, for charts.jetstack.io (charts beside the index, relative `urls`),
kubernetes.github.io/ingress-nginx and prometheus-community.github.io/helm-charts (GitHub
release assets). It needs helm binaries on the client (`E2E_HELM_BINS`, Helm 3 and Helm 4 by
default). The variables `E2E_HELM_*` at its top change the port, the repositories, the charts and
the parallel run. About 40 MB from the internet:

```sh
./helm.sh setup direct fresh cold warm parallel dependency stop
```

Every run has its own helm home (`HELM_CACHE_HOME`, `HELM_CONFIG_HOME`, `HELM_DATA_HOME`), and
through the cache `HTTPS_PROXY` points at a closed port, so helm reaches nothing but the cache.
`direct` adds each repository straight from its server and pulls each chart's latest version,
checking its SHA-256 is the index's digest; `cold` and `warm` do the same through the cache with
each helm, compare version, bytes and provenance file with the direct pull and check the
cache's index names the same digest, and run `helm install --dry-run=client` of each chart
(`helm template` with Helm 3, whose client dry run still asks a cluster for its version); the
warm run must make no upstream request. `parallel` runs 16 helm homes at once on an empty store
and expects each index and chart fetched upstream once; `dependency` runs `helm dependency
update` for a chart whose dependency names the cache as its repository.

## The Hugging Face Hub cache

[huggingface.sh](huggingface.sh) runs on its own unit (`cachedaddy-huggingface`, plain HTTP on
port 18155, admin on `127.0.0.1:28155`, data in `/var/lib/cachedaddy-huggingface`): one
`huggingface` cache at `/hf`, its metadata fresh for 10 minutes so the warm run follows the cold
one without a revalidation. `client` installs `huggingface_hub` (2.5.0 by default, with
`hf_xet`, its default dependency) in a virtualenv on the client. The variables `E2E_HF_*` at its
top change the port, the version, the models (each with the `hf download --include` patterns
that leave out its other frameworks' weights) and the parallel run. About 1 GB from the internet:
two models of about 90 and 270 MB, each downloaded directly and through the cache, and the small
one again for the parallel run:

```sh
./huggingface.sh setup client direct fresh cold warm branch errors parallel latency stop
```

Every run has its own `HF_HOME`, and through the cache `HTTPS_PROXY` points at a closed port, so
the client reaches nothing but the cache: not the Hub, not its CDN, not Xet storage. `direct`
runs `hf download` of each model straight from the Hub; `cold` and `warm` run it through the
cache and compare every file's path, SHA-256, the commit huggingface_hub files it under and the
blob name it keeps it by (the file's ETag) with the direct download; the warm run must make no
upstream request. `branch` asks `hf_hub_download` for files at `main`, which must be the
commit's copies with no file fetched again; `errors` checks a missing file, revision and
repository raise the same exceptions through the cache as from the Hub. `parallel` runs 16
homes at once on an empty store and expects each object fetched upstream once.
`latency` measures small requests (the first model's JSON files, cached hits, 50 a second on new
connections) alone, during one and two cold 3 GB fills from a static server on the server's own
loopback (a second cache, `hflocal`, so no internet is used), and while 4 rate-limited and 8
unlimited clients download a warm 3 GB file in a loop: p50, p99 and max of each phase. It needs
about 3 GB free in `/var/tmp` on the server and deletes the files after.

## The conda channel cache

[conda.sh](conda.sh) runs on its own unit (`cachedaddy-conda`, plain HTTP on port 18153, admin on
`127.0.0.1:28153`, data in `/var/lib/cachedaddy-conda`): a `conda` cache of conda.anaconda.org at
`/conda`, every default, and the same at `/conda-held` with a minimum release age
(`E2E_CONDA_MIN_AGE`, 30 days, so some package of the environment is young enough to be held).
`setup` installs micromamba and pixi on the client with mise, at the versions `E2E_CONDA_MICROMAMBA`
and `E2E_CONDA_PIXI`. The variables `E2E_CONDA_*` at its top change the port, the channel, the
specs (`python=3.13 numpy pandas`) and the parallel run. About 1.5 GB from the internet, most of
it repodata (`repodata`) and the direct and cold creates' packages:

```sh
./conda.sh setup direct fresh cold warm pixi parallel repodata minage extras stop
```

Every create has its own package cache (`CONDA_PKGS_DIRS`) and root prefix, and through the cache
`HTTPS_PROXY` points at a closed port, so the client reaches nothing but the cache. `direct`
creates the environment straight from conda.anaconda.org; `cold` and `warm` create it through the
cache (`channel_alias`) and compare each package's file name and SHA-256 with the direct run's,
check each is the SHA-256 its record names and that every URL is the cache's (fetching each
again through it); the warm run must fetch nothing upstream (micromamba's `HEAD` probes of
`repodata.json.zst` are passed through by design, and a shard index past its TTL is revalidated).
micromamba keeps shards below `XDG_CACHE_HOME`, so each create gets its own. The memory-heavy
steps (`pixi`, `parallel`, `minage`) hold `E2E_CONDA_CLIENT_LOCK` (`/tmp/cachedaddy-client.lock`) on the
client, for a client shared with other runs. micromamba reads sharded repodata, so a create fetches the shard index
of each subdir and one shard per package its solve looks at (about 1,700 for these specs).
`pixi` installs a workspace of the same specs directly, then installs that lock file through the
cache (a `[mirrors]` entry) and expects the lock file unchanged. `parallel` runs 16 creates at
once on an empty store and expects each object fetched upstream once. `repodata` fetches
conda-forge's `repodata.json.zst` (linux-64 and noarch) through the cache, cold and warm, equal to
the upstream's, and linux-64's `repodata.json` in each coding. `minage` (after `direct`, and
`pixi` for its comparison) expects through `/conda-held` the shard indexes and `repodata.jlap`
withheld (404), repodata in each form (linux-64's and noarch's `.zst`, noarch's `.bz2`, plain and
`current_repodata.json.zst`) lacking exactly the files built within the age, against the same
through `/conda`, with every undated file kept; micromamba and pixi then create the environment
with no build younger than the age, older builds where the direct environment has young ones, and
an undated build with no dependencies installs by its exact spec. Anaconda's `defaults` (repo.anaconda.com) are not exercised: their terms of
service are for an operator to settle (the docs, *Conda*).

## The Hex cache

[hex.sh](hex.sh) runs on its own unit (`cachedaddy-hex`, plain HTTP on port 18201, admin on
`127.0.0.1:28201`, data in `/var/lib/cachedaddy-hex`): a `hex` cache of Hex.pm at `/hex`
(`package_ttl` `E2E_HEX_PACKAGE_TTL`, 15 minutes, so the warm run revalidates nothing), and the
same at `/hex-held` with a minimum release age (`E2E_HEX_MIN_AGE`, 30 days). `client` installs
Erlang, Elixir and rebar3 with mise at `E2E_HEX_ERLANG`, `E2E_HEX_ELIXIR` and `E2E_HEX_REBAR`
(Erlang built from source, under the client lock) and writes a Mix project (`E2E_HEX_DEPS`:
Phoenix, LiveView, Ecto with Postgrex, Bandit, Swoosh, Req) and a rebar3 one
(`E2E_HEX_REBAR_DEPS`). Its logs and checks go to `$TMPDIR/cachedaddy-e2e-hex` unless `E2E_OUT`
is set. About 20 MB from the internet:

```sh
./hex.sh setup client direct fresh install rebar parallel rootkeys extras minage stop
```

Every run has its own `HEX_HOME`, `MIX_HOME` and `MIX_ARCHIVES` (mise points the last two at the
Elixir install) or rebar3 cache, and through the cache `HTTPS_PROXY` points at a closed port, so
the client reaches nothing but the cache. `direct` runs `mix local.hex` and `mix deps.get` straight
from Hex.pm; `install` runs both through the cache (`HEX_MIRROR`, which `mix local.hex` also
reads), cold resolving without a lockfile and warm from the direct run's, and compares the
`mix.lock` and every tarball's sha256 with the direct run's; the warm run must fetch nothing
upstream. `rebar` does the same with `rebar3 get-deps` and `HEX_CDN`. `parallel` runs 16
`mix deps.get` at once on an empty store and expects each object fetched upstream once.
`rootkeys` builds Hex from a commit of its main branch (`E2E_HEX_MAIN_REF`), which verifies the
registry with Hex.pm's root keys, its key lists and the signed `x-hex-freshness` header, and
fetches the project through the cache with it. `extras` compares registry files, key lists and a
tarball byte for byte with Hex.pm's, checks `x-hex-freshness` and a 304, a Hex build against
`hex.csv`, and the 404s and 405 that never reach upstream. `minage` dates each locked release
with Hex.pm's API and expects the young ones' tarballs refused through `/hex-held`, an old one's
served, and `mix deps.get` of the lock to fail.

## The CRAN cache

[cran.sh](cran.sh) runs on its own unit (`cachedaddy-cran`, plain HTTP on port 18250, admin on
`127.0.0.1:28250`, data in `/var/lib/cachedaddy-cran`): a `cran` cache with CRAN
(`E2E_CRAN_UPSTREAM`, cloud.r-project.org) at `/cran` and Bioconductor
(`E2E_CRAN_BIOC_UPSTREAM`) at `/bioc`, every default. `client` installs R from the client's
distribution (`E2E_CRAN_APT`: `r-base-core` and `r-base-dev`, under the client lock). The set is
`E2E_CRAN_PACKAGES` (jsonlite, R6, glue, digest, yaml, withr, cli, rlang, magrittr) and what they
need. Its logs and checks go to `$TMPDIR/cachedaddy-e2e-cran` unless `E2E_OUT` is set. About
40 MB from the internet besides R:

```sh
./cran.sh setup client direct fresh install parallel binaries archive extras stop
```

Every R run is `Rscript --vanilla` under the client lock, with its own library and download
directory, and through the cache `http_proxy` and `https_proxy` point at a closed port (the cache's
host in `no_proxy`), so R reaches nothing but the cache. `direct` downloads the set's source
packages straight from CRAN; `install` runs `download.packages` and `install.packages` through the
cache (compiled and loaded), cold then warm, compares every tarball's sha256 with the direct run's,
and expects the warm run to fetch nothing upstream. `parallel` runs 16 R processes downloading the
set at once on an empty store and expects each object fetched upstream once. `binaries` does the
same as `direct` and through the cache for Windows and macOS (arm64) binaries, and compares them.
`archive` gives `download.packages` an index naming an archived version (`E2E_CRAN_ARCHIVED`, R6
2.5.0) as a stale index would, so R asks for it at its old path, where CRAN answers 404: the
cache fetches it from the archive, R installs it, it equals CRAN's archived file, and its archived
path is then a hit. `extras` compares indexes and a Bioconductor package byte for byte with
upstream's, and checks the 404s and the 405 that never reach upstream.

## The Swift package registry cache

[swift.sh](swift.sh) runs on its own unit (`cachedaddy-swift`, HTTPS on port 18202 with a test CA,
admin on `127.0.0.1:28202`, data in `/var/lib/cachedaddy-swift`): a `swift` cache of a public
registry that needs no account (`E2E_SWIFT_UPSTREAM`, Tuist's) at `/swift`, following its archives'
redirects to its storage (`E2E_SWIFT_STORAGE`), and the same at `/swift-auth` behind a `static`
auth scheme whose token `setup` makes for the run (only its digest goes to the server). SwiftPM on
Linux trusts only the system's certificate store and logs in over HTTPS only, so `setup` puts the
test CA in the client's (`/usr/local/share/ca-certificates`, which needs sudo there) and `stop`
takes it out. `client` installs the Swift toolchain (`E2E_SWIFT_VERSION`,
6.4.3) from swift.org, its signature checked with swift.org's keys, and writes a project naming
swift-argument-parser, swift-log, swift-collections and swift-algorithms by registry identifier.
The variables `E2E_SWIFT_*` at its top change the port, the packages, the releases `extras`
checks and the parallel run. About 1.1 GB from the internet, nearly all of it the toolchain; the
packages are a few MB a round:

```sh
./swift.sh setup client direct fresh cold warm build scm parallel extras login stop
```

Every resolve has its own SwiftPM configuration, security and cache paths (`--config-path`,
`--security-path`, `--cache-path`): SwiftPM keeps them below the account's home otherwise, whatever
`HOME` says (it still makes empty `~/.swiftpm` directories, a link to
`~/.cache/org.swift.swiftpm` and an empty `~/.cache/org.swift.foundation.URLCache` there). Each
runs with `--replace-scm-with-registry`, so swift-numerics, which
swift-algorithms names by its source URL, is looked up through `/identifiers` and comes from the
registry too, and no run clones a repository. `direct` resolves straight from the registry; `cold`
(no `Package.resolved`) and `warm` (the direct run's) resolve through the cache, set with
`swift package-registry set --global`, and compare `Package.resolved` and the
checksums SwiftPM records for each archive and manifest (its fingerprints) with the direct run's;
the warm run must make no upstream request. `build` builds and runs the warm resolve's project.
`scm` resolves a package named only by its source URL. `parallel` runs 16 cold resolves at once on
an empty store and expects each object fetched upstream once (an archive is two requests: the
registry's redirect, and its storage). `extras` checks the API version, the release URLs and an
alternate manifest's `Link` naming the cache, a release's checksum against its archive both ways,
a `swift-version` manifest the registry redirects, another API version (400), a write (405), a
login the anonymous cache answers itself (200), `/availability` and a missing package's remembered
404. `login`, against `/swift-auth` with its own netrc file (`--netrc-file`): a resolve without
credentials is refused (401); `swift package-registry login` with a wrong token fails (401), with
the run's token as a user and password (`Basic`) and as a token (`Bearer`) succeeds and saves it;
the resolve then writes the direct run's `Package.resolved` and checksums. SwiftPM 6.4.3 on Linux
often aborts as it exits after a successful login (Foundation's `_MultiHandle deallocated with
non-zero retain count`, also against a plain HTTPS server that answers 200), so a login is judged
by the credentials it saved, its exit status printed. `build` and `parallel` hold the
client lock `E2E_SWIFT_CLIENT_LOCK` (`/tmp/cachedaddy-client.lock`).

## The Homebrew caches

[homebrew.sh](homebrew.sh) runs on its own unit (`cachedaddy-homebrew`, plain HTTP on port
18154, admin on `127.0.0.1:28154`, data in `/var/lib/cachedaddy-homebrew`): under one name, an
`oci` cache at the root whose default registry is ghcr.io (bottles, `HOMEBREW_ARTIFACT_DOMAIN`)
and the `homebrew-api` preset at `/api` (`HOMEBREW_API_DOMAIN`). `client` installs Homebrew on
Linux in its default prefix with the official installer (pinned by commit) and pins brew to a
tag; it needs sudo on the client, as the installer does. The variables `E2E_HOMEBREW_*` at its
top change the port, the installer's commit, brew's tag, the formulae and the parallel run.
About 200 MB from the internet:

```sh
./homebrew.sh setup client direct fresh cold warm parallel ruby tarball bottle-domain stop
```

`direct` empties the prefix and installs the formulae (`jq wget` by default, with their
dependencies) straight from upstream with a fresh `HOMEBREW_CACHE`, checking each bottle's
SHA-256 is the one the API names; `cold` and `warm` do the same through the cache with
`HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK` set, so a bottle the cache failed is an error rather than
a silent download from ghcr.io, and compare every bottle with the direct install's; the warm run
must make no upstream request. `parallel` runs 16 `brew fetch --deps` at once on an empty store,
each with its own `HOMEBREW_CACHE`, and expects each object fetched upstream once; 16 brew
processes need most of a 4 GB client's memory, so the run takes the client lock
`E2E_CLIENT_LOCK` (`/tmp/cachedaddy-client.lock`) first. `ruby` reinstalls Portable Ruby through
the cache (`brew vendor-install ruby`); `tarball` shows that `HOMEBREW_ARTIFACT_DOMAIN` leaves a
source archive's URL alone; `bottle-domain` shows that `HOMEBREW_BOTTLE_DOMAIN` asks for bottles
by file name, which the cache answers 404, so brew falls back to ghcr.io (the docs, *Homebrew*).
`stop` also empties the client's prefix of formulae.

## The CPAN cache

[cpan.sh](cpan.sh) runs on its own unit (`cachedaddy-cpan`, plain HTTP on port 18254, admin on
`127.0.0.1:28254`, data in `/var/lib/cachedaddy-cpan`): one cpan cache with CPAN's tree
(`E2E_CPAN_UPSTREAM`, `https://www.cpan.org`) under `/cpan`, every default. It needs
`E2E_SERVER`, `E2E_CLIENT` and the binary (`E2E_BINARY`); the client installs cpanminus,
Module::Signature, make and gcc from its distribution. `E2E_CPAN_*` at its top change the module
set, the author whose `CHECKSUMS` is checked, the parallel count and the client lock. About 50 MB
from the internet:

```sh
./cpan.sh setup client direct fresh install parallel cpm extras stop
```

`direct` installs the set (`E2E_CPAN_MODULES`, pure-Perl modules with about 20 distributions
between them) with `cpanm --from` CPAN itself into an empty local::lib, saving every
distribution: their sha256 is the reference. `install` runs `cpanm --from <cache> --verify`, with
proxies at a closed port so cpanm reaches only the cache, cold then warm (nothing upstream), each
module loaded and the distributions equal to the direct run's; `parallel` empties the store and
runs 16 `cpanm --verify` at once, counting one upstream fetch per path; `cpm` empties the store,
installs cpm through the cache and runs `cpm install --resolver 02packages,<cache>` of the set,
its archives equal to the direct run's, then reads an author's `CHECKSUMS` (which neither client
asked for) as a hit, since the cache fetched it to verify that author's distributions; `extras`
compares the indexes and a `CHECKSUMS` with upstream's byte for byte and checks 404 outside the
layout and 405 for a write without asking upstream; `stop` uninstalls the unit.

## The Ansible Galaxy cache

[galaxy.sh](galaxy.sh) runs on its own unit (`cachedaddy-galaxy`, plain HTTP on port 18256, admin
on `127.0.0.1:28256`, data in `/var/lib/cachedaddy-galaxy`): one galaxy cache with
galaxy.ansible.com (`E2E_GALAXY_UPSTREAM`) under `/galaxy`, every default, and a second below
`/held` with a minimum release age (`E2E_GALAXY_HELD_DAYS`, 10) and a denylist entry
(`E2E_GALAXY_DENY`, `community.general:10.0.0`). It needs `E2E_SERVER`,
`E2E_CLIENT` and the binary (`E2E_BINARY`); the client installs ansible-core
(`E2E_GALAXY_ANSIBLE`, pinned) from PyPI in a venv of its pinned Python (mise's, as
[tests/lab](../lab/README.md) installs it). `E2E_GALAXY_*` at its top change the collection set, the parallel count and the client lock. About 15 MB from the
internet (the artefacts are about 2 MB a set):

```sh
./galaxy.sh setup client direct fresh install parallel min-age extras stop
```

`direct` installs the set (`E2E_GALAXY_COLLECTIONS`, five collections with a dependency among
them) with `ansible-galaxy collection install --server` galaxy.ansible.com into an empty
directory: the sha256 of every installed file is the reference (each collection's `GALAXY.yml`,
which records the server and `download_url` used, aside). `install` runs the same with `--server`
at the cache and `--no-cache`, with proxies at a closed port so the client reaches only the cache,
cold then warm (nothing upstream), the files equal to the direct run's; `parallel` empties the
store and runs 16 installs at once, each object fetched once; `min-age` installs
`E2E_GALAXY_HELD` (`community.general`) through `/held` and must get the newest release upstream's
own pages date before the cutoff, while upstream's newest, when younger, is out of the cache's
pages and its document and artefact are 404, and the denied version's artefact is 403 and out of
the pages; `extras` checks that the API root
offers `v3` alone and `role install` says so, that `collection download` through the cache gives
upstream's artefacts byte for byte, that an artefact asked for before its version's document is
verified against it (then a hit for a client, its `download_url` on the cache), and 404 outside
the layout and 405 for a write without asking upstream; `stop` uninstalls the unit.

## The Conan cache

[conan.sh](conan.sh) runs on its own unit (`cachedaddy-conan`, plain HTTP on port 18259, admin on
`127.0.0.1:28259`, data in `/var/lib/cachedaddy-conan`) with three conan caches: ConanCenter
(`E2E_CONAN_UPSTREAM`) at `/conan` and, behind a `static` token made at run time, at
`/conan-auth`; and at `/conan-local` a conan_server the script runs on the client (port 19259,
reached from the server at `E2E_CLIENT_ADDR`), fresh for `E2E_CONAN_LOCAL_TTL` (30 s). It needs
`E2E_SERVER`, `E2E_CLIENT` and the binary (`E2E_BINARY`); the client installs Conan and
conan_server (`E2E_CONAN_VERSION`, pinned) from PyPI in a venv. Installs use a profile of settings
ConanCenter builds binaries for (`E2E_CONAN_PROFILE`, GCC 13 on Linux x86_64) with
`--build=never`, so nothing is compiled. About 30 MB from the internet:

```sh
./conan.sh setup client direct fresh cold warm list paths login update parallel stop
```

`direct` installs `E2E_CONAN_REQUIRES` (zlib by a version range, which Conan resolves with a
search; spdlog, with fmt; openssl) straight from ConanCenter into an empty Conan home and records every package's
reference with both revisions and a digest of its files; `cold` and `warm` install the same
through the cache and must match, warm with nothing upstream. `list` compares `conan list` of a
pattern, a recipe's revisions, a revision's binaries and a binary's revisions through the cache
with ConanCenter's. `paths` checks with curl the ping's capabilities, that every file the cold run
read equals upstream's and the SHA-256 upstream names, a HEAD, that two spellings of a search are
one entry, and 404 for a missing recipe and a Conan 1 path (never asked upstream) and 405 for an
upload. `login` checks that `/conan-auth` refuses Conan without credentials and works after
`conan remote login` with the token. `update` uploads a header-only recipe to the conan_server,
installs it through the cache, uploads a new revision, and expects `conan install --update` to
keep the first revision until the cache's `latest` expires, and to get the second after.
`parallel` empties the store and runs 16 installs at once under the client lock
(`E2E_CLIENT_LOCK`), each resource fetched upstream once. `stop` uninstalls the unit, stops the
conan_server and deletes the client's directory.

## The Go vulnerability database cache

[govulndb.sh](govulndb.sh) runs on its own unit (`cachedaddy-govulndb`, plain HTTP on port 18252,
admin on `127.0.0.1:28252`, data in `/var/lib/cachedaddy-govulndb`): the `go-vulndb` preset of
`http` at `/govulndb`. `client` installs Go with mise and govulncheck (pinned, `go install
golang.org/x/vuln/cmd/govulncheck@<version>`) on the client, and writes a small module that calls
into a version of `golang.org/x/text` with known vulnerabilities. The variables `E2E_GOVULNDB_*`
at its top change the port, the versions, the module's requirement and the parallel run. A few
MB from the internet:

```sh
./govulndb.sh setup client direct fresh cold warm paths revalidate parallel stop
```

`direct` runs `govulncheck -format json ./...` against vuln.go.dev itself and keeps its findings
and the reports it read (each report's ID and `modified`); `cold` and `warm` run it with `-db` at
the cache and compare both with direct, checking that govulncheck's `HEAD` probe of
`index/modules.json.gz` was answered 200 on an empty store; the warm run must make no upstream
request. `paths` checks with curl that a report's gzipped form unzips to its plain form, that the
cache adds no content coding to a `.json.gz` file, that a missing report and a legacy path are
404 (the legacy path never asked upstream), and that a conditional GET is answered 304 by the
cache. `revalidate` restarts the unit with every file fresh for 5 seconds (its store kept), runs
govulncheck again and expects every file revalidated with its `ETag` and answered 304 upstream,
then restores the preset's freshness. `parallel` runs 16 govulncheck at once on an empty store,
under the client lock `E2E_CLIENT_LOCK` (`/tmp/cachedaddy-client.lock`), and expects each file
fetched upstream once.

## Julia's package servers

[julia.sh](julia.sh) runs on its own unit (`cachedaddy-julia`, plain HTTP on port 18255, admin on
`127.0.0.1:28255`, data in `/var/lib/cachedaddy-julia`): the `julia` preset of `http` at `/julia`.
`client` installs Julia (`E2E_JULIA_VERSION`, 1.13.4 by default) on the client from its release
tarball, its SHA-256 checked. Each run is `Pkg.add` of `E2E_JULIA_PACKAGES` (`CodecXz JSON3`
by default: packages with dependencies and an artifact) in an empty depot, without precompiling,
and lists the depot's registry, the manifest's package versions and tree hashes, and the
artifacts installed. The variables `E2E_JULIA_*` at its top change the port, the upstream, the
version, the packages and the parallel run. About 200 MB from the internet, Julia included:

```sh
./julia.sh setup client direct fresh cold warm paths registry parallel stop
```

`direct` runs against pkg.julialang.org itself; `cold` and `warm` run with `JULIA_PKG_SERVER` at
the cache and compare their depots with direct (a different registry may resolve other versions,
which the step reports; with the same registry the manifest and artifacts must match). Pkg checks
the tree hash of everything it unpacks. The warm run must fetch no tarball upstream (`/registries`
may be asked again once its minute is over). `paths` checks with curl that `/registries` lists the
registry, that every tarball the cold run read is, asked with `Accept-Encoding: zstd, gzip`, the
gzip form upstream serves byte for byte, and that a `HEAD`, a missing tree (404), a path outside
the protocol (404, never asked upstream) and a query (400) are answered. `registry` restarts the
unit with the list fresh for 5 seconds (its store kept), runs `Pkg.Registry.update()` in the warm
depot and expects `/registries` asked again and the depot holding the registry the cache names,
then restores the preset's freshness. `parallel` runs 8 `Pkg.add` at once on an empty store, each
in its own depot, under the client lock, and expects each resource fetched upstream once.

## The Chef Supermarket cache

[chef.sh](chef.sh) runs on its own unit (`cachedaddy-chef`, plain HTTP on port 18258, admin on
`127.0.0.1:28258`, data in `/var/lib/cachedaddy-chef`): one `chef` cache of supermarket.chef.io at
`/chef`, every default. `client` installs Berkshelf (`E2E_CHEF_BERKSHELF`, 8.1.31 by default),
knife (`E2E_CHEF_KNIFE`, 19.0.153) and chef-cli (`E2E_CHEF_CLI`, 6.1.42) from rubygems.org into a
`GEM_HOME` of their own, under the client lock (native extensions build), with the system's Ruby.
Each run is `berks install` of `E2E_CHEF_COOKBOOKS` (`chef-client`, `apache2`, `jenkins`,
`postgresql`, `git`, `haproxy` and `apt ~> 7.5.0` by default: 14 cookbooks with their
dependencies) in an empty Berkshelf (`BERKSHELF_PATH`), and lists the lockfile's graph and a digest
of each installed cookbook's files. The variables `E2E_CHEF_*` at its top change the port, the
upstream, the versions, the cookbooks and the parallel run. About 40 MB from the internet, the gems
included:

```sh
./chef.sh setup client direct fresh cold warm paths knife policy parallel stop
```

`direct` runs against supermarket.chef.io itself; `cold` and `warm` run with the Berksfile's
`source` at the cache and compare the graph and every cookbook's files with direct; the warm run
must make no upstream request. `paths` checks with curl that every version in the cached
`/universe` names the cache as its `location_path` and `download_url` and that no link to the
upstream is left, that every archive the cold run read is upstream's byte for byte (fetched
directly through its redirect to the storage), that a version's document asked with underscores
(as Berkshelf asks) is the one asked with dots and links its archive at the cache, and that a
`HEAD`, a missing cookbook (404), a path outside the API (404, never asked upstream) and a write
(405) are answered. `knife` runs `knife supermarket download` of `E2E_CHEF_ONE` (`chef-client`)
with `--supermarket-site` at the cache and compares the archive with the cache's. `policy` runs
`chef-cli install` of a Policyfile with `default_source :supermarket` at the upstream and then at
the cache, the run list that cookbook's default recipe, and compares the locks' versions and
identifiers. `parallel` runs 16 `berks install` at once on an empty store, each in its own
Berkshelf, under the client lock, and expects each resource fetched upstream once (a version's
document by either spelling counted once).

## The NuGet feed cache

[nuget.sh](nuget.sh) runs on its own unit (`cachedaddy-nuget`, plain HTTP on port 18152, admin on
`127.0.0.1:28152`, data in `/var/lib/cachedaddy-nuget`): one `nuget` cache of nuget.org at
`/nuget`, every default. Its `client` step installs the .NET SDK (`E2E_NUGET_SDK`, 10.0.404 by
default) on the client from Microsoft's release archive, its SHA-512 checked against Microsoft's
release metadata, and writes a console project referencing Newtonsoft.Json, Serilog,
Serilog.Sinks.Console, Polly and Microsoft.Extensions.Hosting with a lock file. The variables
`E2E_NUGET_*` at its top change the port, the SDK, the packages and the parallel run. About
200 MB from the internet, the SDK included:

```sh
./nuget.sh setup client direct fresh cold warm tools parallel stop
```

Every run has its own packages folder (`NUGET_PACKAGES`), HTTP cache and `DOTNET_CLI_HOME`, and a
`nuget.config` with `<clear />` and one source, marked `allowInsecureConnections="true"` since the
cache is reached over plain HTTP (the .NET 9 SDK and later refuse such a source otherwise, NU1302). `direct` restores, builds and runs the project
straight from nuget.org and checks that each package's `x-ms-meta-sha512` there is the SHA-512 the
SDK computed of it; `cold` and `warm` do the same through the cache with `HTTPS_PROXY` pointing at
a closed port, so the SDK reaches nothing but the cache (the vulnerability audit included: no
NU1900), and compare the lock file and every package's SHA-512 with the direct restore; the warm
run must make no upstream request. `tools` makes a `nuget.config` with `dotnet new nugetconfig`,
`dotnet nuget add source` and `remove source`, then runs `dotnet list package --outdated`
(registrations), `dotnet package search` (search, passed through) and `dotnet nuget push`, which
the cache refuses with 405. `parallel` runs 16 restores at once on an empty store and expects
each object fetched upstream once.

## The Terraform and OpenTofu registry cache

[terraform.sh](terraform.sh) runs on its own unit (`cachedaddy-terraform`, HTTPS on port 18150
with a test CA it makes, admin on `127.0.0.1:28150`, data in `/var/lib/cachedaddy-terraform`): a
`terraform` cache at `/terraform` for registry.terraform.io and registry.opentofu.org, whose module
sources on github.com point at a `git` cache at `/github`. The provider mirror protocol is HTTPS
only, so the client trusts the test CA beside its system roots (`SSL_CERT_FILE`, and
`GIT_SSL_CAINFO` for git's clone of a module). It needs mise on the client, which installs the CLIs
(`E2E_TF_CLIS`, terraform and OpenTofu by default); `E2E_TF_HOST` is the name (or address) the
client reaches the server at and the certificate names. The variables `E2E_TF_*` at its top change
the port, the CLIs, the providers (aws, random and null by default), the registry module and the
parallel run. About 1 GB from the internet, mostly the aws provider (some 150 MB per platform and
registry):

```sh
./terraform.sh setup direct fresh cold warm parallel stop
```

Every `init` has its own data directory (`TF_DATA_DIR`) and CLI configuration
(`TF_CLI_CONFIG_FILE`): `provider_installation { network_mirror { ... } }` and a `host` block for the
registry's `modules.v1`, and through the cache `HTTPS_PROXY` points at a closed port, so the CLI and
git reach nothing but the cache. `direct` inits straight from each CLI's registry and keeps the lock
file; `cold` and `warm` init through the cache with no lock file and check its lock file holds one
`h1:` per provider and only hashes the direct one has (a mirror install records the installed
platform's hashes only, see the docs, *Terraform and OpenTofu*), then init again through the cache
from the direct lock file and check it is left unchanged; each runs `validate`, which starts every
provider. The warm run must make no request of the registries (the git cache revalidates a
repository's refs after its own one-minute `refs_ttl`). `parallel` runs 16 cold inits at once, from
one SSH session, on an empty store, without `validate` (16 aws providers at once do not fit a small
client's memory), expects the same lock file from each and each object of the terraform cache
fetched upstream once.

## The TUF repository cache

[tuf.sh](tuf.sh) runs on its own unit (`cachedaddy-tuf`, plain HTTP on port 18110, admin on
`127.0.0.1:28110`, data in `/var/lib/cachedaddy-tuf`): one `tuf` cache at `/tuf` in front of
Sigstore's public-good repository (`E2E_TUF_UPSTREAM`, tuf-repo-cdn.sigstore.dev). It needs
`E2E_SERVER`, `E2E_CLIENT`, the binary, and mise and pipx on the client (cosign and
sigstore-python through it); `E2E_TUF_*` at its top change the port, the pinned clients, the
parallel run and the wait past the TTL. A few MB from the internet:

```sh
./tuf.sh setup client direct fresh cold warm refresh parallel python stop
```

`direct` runs `cosign initialize` and `cosign verify-blob` of cosign's own release binary
against its Sigstore bundle straight from the repository; `cold` and `warm` do the same with a
new TUF cache each and `cosign initialize --mirror` at the cache, `HTTPS_PROXY` at a closed port
so cosign can reach nothing else: the metadata and `trusted_root.json` must equal the direct
run's, and `warm` (within the cache's one-minute TTL) must fetch nothing upstream, nor a second
verify with the same TUF cache; `refresh` waits past the TTL and verifies with the cold run's TUF
cache, which may only revalidate the timestamp and probe the next root; `parallel` runs 16 cold
initialisations and verifies at once on an empty store and counts the upstream fetches against
the paths; `python` has sigstore-python trust the cache from the repository's root 5 (the first
python-tuf takes: roots 1 to 3 write `expires` in a form it does not parse, and root 4's own
signatures do not verify under it), walking every root after it, and verify the same binary;
`stop` disables the unit and deletes its data.

## Client authentication

[auth.sh](auth.sh) runs on its own unit (`cachedaddy-auth`, TLS on port 18140 with the
certificate `00-setup.sh` made, admin on `127.0.0.1:28140`, data in `/var/lib/cachedaddy-auth`).
One process serves two layers: a cache of every ecosystem at `https://auth.<domain>:18140/<eco>`
(OCI at `oci-auth.<domain>`), each needing the principals of one `static` scheme (`ci` with a
token from `cachedaddy new-token`, `alice` with a password hashed by `cachedaddy hash-password`);
and, behind them through a logging proxy ([auth-logger.py](auth-logger.py), a unit of its own
that records every request's fields), anonymous caches of the same protocols on a loopback
listener in front of the real upstreams. So the logger sees exactly what the caches under test
send upstream. `setup` also installs on the client the clients the script pins (go, rust, Gradle
and cosign by mise, `E2E_AUTH_*` at its top; PHP from the distribution and Composer's release,
checked by SHA-256), so it needs no other script run first. The listener takes classical key
exchange too (`key_exchange = "pq-first"`), since git and podman offer no post-quantum group.
A few tens of MB from the internet, plus the clients the first time:

```sh
./auth.sh setup challenge http pypi npm oci apt maven gradle go crates composer git tuf limit upstream metrics stop
```

`challenge` asks every cache with curl: no credentials and a wrong token get 401 with a `Basic`
challenge; the token as `Bearer`, as `Basic` (`ci:<token>`) and bare (cargo's form) gets 200.
Each ecosystem step runs the real client three ways (no credentials, a wrong token: both must
fail; the token, and for pypi, npm, oci, composer, git and gradle also alice's password: must
succeed), configured as the docs' *Client authentication* table says: pip and uv, npm, podman
and crane, apt, Maven, Gradle, go, cargo, Composer, git (URL and credential helper), cosign.
`limit` sends twelve wrong passwords (ten refused, then 429) and the token (429 with
`Retry-After`); `upstream` checks that no request the logger saw has an `Authorization`,
`Proxy-Authorization` or `Cookie` field or any client secret; `metrics` reads
`cachedaddy_auth_total`; `stop` removes the units, files and the client's host names. The test
token and password live in `$E2E_OUT/auth-secrets` until `stop`.

[jwt.sh](jwt.sh) tests the `jwt` scheme and `anonymous_from` against a real OIDC provider, on
its own unit (`cachedaddy-jwt`, TLS on port 18147, admin on `127.0.0.1:28147`, data in
`/var/lib/cachedaddy-jwt`). It needs a Dex dev instance on a third host (`E2E_JWT_DEX`, its
files in `~/dex-jwt` there): memory storage, the password grant, HTTPS with a CA of its own
(`ca.crt`, which `setup` trusts on the server), static clients `cachedaddy` and `other-app`
sharing the secret in `client-secret`, and the static user `ci@example.org` with the password in
`ci-password`. Caches http, pypi, npm and crates take the scheme (audience `cachedaddy`,
principal `email`, `email_verified` required); the http cache also admits the server's own
address anonymously. `setup` installs rust on the client by mise (`E2E_JWT_RUST`) for cargo:

```sh
E2E_JWT_DEX=admin@idp.example.test ./jwt.sh setup challenge clients issuer logs metrics stop
```

`challenge` asks with curl: no credential 401; Dex's ID token as `Bearer`, as `Basic`'s
password and as its user name 200; `other-app`'s token (another audience), a tampered one and an
unsigned one 401; the server's own address without a credential 200 and with a wrong token 401.
`clients` runs pip, uv, npm and cargo with Dex's token (must succeed) and with `other-app`'s
(must fail). `issuer` stops Dex (a known key still verifies), starts it again (it signs with a
new key, kept in memory) and checks the cache fetches the new key: 503 within the cooldown of
the last fetch, 200 after it. `logs` checks the access lines name `ci@example.org` and
`anonymous` and that no token is in the journal; `metrics` that allowed requests are counted by
`scheme` and never by the token's principal.

## The GitHub release and API caches

[github.sh](github.sh) runs on its own unit (`cachedaddy-gh`, plain HTTP on port 18162, admin
`127.0.0.1:28162`, data in `/var/lib/cachedaddy-gh`): a `github-releases` cache at `/github`
(tagged assets verified against the digest their release's JSON names) and a `github-api` cache at
`/github-api` (the REST API's release and tag listings, TTL `E2E_GITHUB_API_TTL`, default `1m`).
With `E2E_GITHUB_TOKEN_FILE` (a path on the server holding `Bearer <token>`) both send it to
api.github.com as a systemd credential; without it they ask anonymously, which the default run
fits in (well under GitHub's 60 requests an hour). Its other variables are at its top.

```sh
./github.sh setup assets mise stop
```

- `assets` downloads `E2E_GITHUB_ASSETS` cold and warm: each sha256 equals the digest its
  release's JSON names (or the JSON names none, for an asset from before GitHub's digests), the
  warm run asks nothing upstream, and api.github.com is asked once per release.
- `mise` installs `E2E_GITHUB_MISE_TOOL` straight from GitHub, then with `MISE_URL_REPLACEMENTS`
  pointing api.github.com and the release downloads at the caches: cold, warm (nothing to
  api.github.com) and past the listings' TTL (revalidated), each with empty mise directories,
  listing every API path mise asked and its result; the binary equals the direct install's.
- `stop` disables the unit and deletes its data.

## The GitHub Actions cache

[actions.sh](actions.sh) runs on its own unit (`cachedaddy-actions`, plain HTTP on port 18111,
admin on `127.0.0.1:28111`, data in `/var/lib/cachedaddy-actions`): one `actions` cache at the
root of `E2E_ACTIONS_HOST` with a fresh signing key and the `github` job-token validator, which
fetches GitHub's real keys and allows only the repository's owner (`E2E_ACTIONS_OWNER_ID`, by
default looked up with `gh`). The client runs a real self-hosted runner, patched with
[scripts/patch-actions-runner.sh](../../scripts/patch-actions-runner.sh), as its own user
(`E2E_ACTIONS_RUNNER_USER`) in its own directory, registered to `E2E_ACTIONS_REPO` with a
unique label and `--disableupdate`; GitHub runs [actions-workflow.yml](actions-workflow.yml) on
it from throwaway branches, so every token is a real runtime token. It needs `E2E_SERVER`,
`E2E_CLIENT`, the binary, `gh` authenticated as an admin of the repository (to mint the runner's
registration and removal tokens, push the branches and read the runs) and a clone of it on the
orchestrating machine (`E2E_ACTIONS_REPO_DIR`, by default the one the script is in), and Docker on
the client for the container jobs (the lab's client role installs it; `runner` fails at once
without it, and adds the runner's user to the `docker` group). About 300 MB
of cache traffic on the local network and the runner release (about 200 MB) from GitHub:

```sh
E2E_ACTIONS_REPO=owner/name ./actions.sh setup runner run expired cleanup stop
```

`run` pushes `<branch>-a`: it saves a 3 MB and a 150 MB cache (past 128 MiB the toolkit uploads
in 64 MiB blocks, so `Put Block` and `Put Block List` are exercised), restores them by key and
by restore key and checks their hashes, makes 16 lookups and downloads at once through the
cache service's own calls and compares them, has a token with a forged signature refused and the
job's own OIDC ID tokens (GitHub's same issuer and keys; the default audience and the runtime
token's) refused, uploads and downloads an artifact through the cache's forwarding to GitHub,
saves and restores in a job with `container:` and looks up from a container action (both through
the patch script's job started hook); then `<branch>-b`, a
sibling branch, which must find none of `-a`'s caches. A short job of `-a` keeps its token on
the runner's disk (never in a log); `expired` waits until it is past its `exp` and the 60 s
leeway (the job's one-minute timeout plus ten minutes after it was issued) and has it refused.
`cleanup` deletes the branches and their runs (their artifact with them), unregisters the runner
and deletes its user and directory; `stop` disables the unit and deletes its data.

With replicas: `replicas` stops the unit and starts two replicas in its place (`<unit>-r1` and
`-r2` on the next two ports, as the SSH user) on one S3 key prefix and PostgreSQL schema, signing
with the unit's key, behind nginx on the unit's port sending each request to the next replica
(no affinity, no retries, bodies streamed), so the runner's URL does not change. The store and
database come from `E2E_ACTIONS_ENV` on the server (as `E2E_REP_ENV` for replicas.sh), TLS to
PostgreSQL checked against `E2E_ACTIONS_TLS_NAME`; the server needs nginx. A `run` then spreads
each upload over both replicas, and `replicas-check` shows which replica took each block, block
list and finalize, and that none answered 5xx:

```sh
E2E_ACTIONS_TLS_NAME=<name> ./actions.sh setup runner replicas run replicas-check replicas-stop cleanup stop
```

## The stats history

[stats.sh](stats.sh) runs on its own unit (`cachedaddy-stats`, plain HTTP on port 18266, admin
on `127.0.0.1:28266`, data in `/var/lib/cachedaddy-stats`): an `npm` cache at `/npm` and a
`pypi` cache at `/pypi`, with `[stats]` flushing every `E2E_STATS_INTERVAL` seconds (5) into
buckets of `E2E_STATS_BUCKET` (`1m`, so a "day" is 24 minutes) and the client's address
(`E2E_STATS_CLIENT_ADDR`, the host of `E2E_CLIENT`) as the named client `client`. It needs
`E2E_SERVER`, `E2E_CLIENT`, the binary, and npm, pip and jq on the client; `E2E_STATS_NPM` and
`E2E_STATS_PIP` name what the clients fetch (a few MB):

```sh
./stats.sh setup traffic totals restart kill9 rollover stop
```

`traffic` runs `npm install` and `pip download` through the caches, cold then warm, each into
empty client caches; `totals` waits for a flush and checks `/stats` per cache against `/metrics`
(requests, hits, misses, coalesced, bytes served and fetched upstream) and against the access
lines of the unit's run (requests by result), that every package the clients fetched is a group
in `/stats/top`, and that the named client made every request; `restart` checks the history is
unchanged across a SIGTERM and start (the last counts are flushed at shutdown), `kill9` that a
SIGKILL after a flush loses none of it; `rollover` makes traffic in two consecutive buckets and
finds two points in the series, and the day holding both; `storage` stops the unit, exports its
store and measures, in the blob directory, each group's distinct blobs and entries, each cache's
and every blob, against what `/stats` and `/stats/top?sort=storage_bytes` said, and checks the
groups' upstream bytes add up to no more than the cache's; `dump` exports, imports into a new
store and exports again (the same bytes, stats rows included) and finds `/stats` and
`/stats/top` unchanged on the new store; `stop` disables the unit and deletes its data. With
`E2E_STATS_ADMIN_TOKEN` set before `setup`, the admin listener needs that token (`[admin] auth`,
R43; every step sends it) and `adminauth` checks that the probes answer without credentials
while `/metrics` and the stats API refuse none or a wrong one with the `Basic` challenge and take
the token as `Bearer` and as `Basic`:

```sh
./stats.sh setup traffic totals storage dump adminauth restart kill9 rollover stop
```

## Upstreams that ask the cache to slow down, and slow revalidations

[policy.sh](policy.sh) runs on its own unit (`cachedaddy-policy`, plain HTTP on port 18157, admin
on `127.0.0.1:28157`, data in `/var/lib/cachedaddy-policy`) with an npm, a PyPI, a crates, a Go
and an OCI cache whose upstreams are [throttle-proxy.py](throttle-proxy.py) on the client: a
forwarding proxy to the real registries (npm, PyPI's index, crates.io, the Go proxy on one port,
ghcr.io on another) that the test tells to answer 429 with `Retry-After`, or to wait before each
answer (a [Python helper](#python-helpers)). It needs `E2E_SERVER`, `E2E_CLIENT` and the
binary, plus podman and mise with node and python on the client (tests/lab's); `setup` installs
go and rust there by mise. `E2E_POLICY_*` at its top change the port, the TTLs, the
`revalidate_timeout`, the `Retry-After`, the delay, the packages and the go and rust versions. A
few MB from the internet, plus go and rust the first time:

```sh
./policy.sh setup warm hold slow stop
```

`hold` lets the TTLs pass while the proxies answer 429: the warm installs must succeed from stale
copies with each origin asked once, and new packages get 503 with `Retry-After` (each client's
reaction is printed: exit status, time, requests); once the hold ends, they install. `slow` makes
the proxies wait before answering: past the TTLs, the warm installs must be answered within
`revalidate_timeout` from stale copies, counted in `cachedaddy_revalidate_timeouts_total`.

## Upstream rate-limit fields, request budgets and the User-Agent suffix

[ratelimit.sh](ratelimit.sh) runs on its own unit (`cachedaddy-ratelimit`, plain HTTP on
`127.0.0.1:18210`, admin on `127.0.0.1:28210`, data in `/var/lib/cachedaddy-ratelimit`), all on the
server: a `fake` cache in front of [ratelimit-upstream.py](ratelimit-upstream.py) on the server's
loopback (port 18211), which answers with the rate-limit fields of GitHub, GitLab, the IETF draft
or Docker Hub saying how many requests are left, and an anonymous `github-api` cache. It needs
`E2E_SERVER` and the binary, plus curl and jq on the server (the upstream is a
[Python helper](#python-helpers)); `E2E_RATELIMIT_*` at its top
change the ports, the budget and the repository read. One or two requests to api.github.com:

```sh
./ratelimit.sh setup budget spent forbidden github stop
```

`budget` spends a budget of three requests an hour and sees the fourth miss answered 503 with
`Retry-After` without asking the upstream, and the configured `User-Agent` suffix arrive. `spent`
shows each family's "nothing left" holding the origin until its reset (5 s), warned of once.
`forbidden` shows a 403 with `x-ratelimit-remaining: 0` held rather than remembered. `github` reads
api.github.com's `x-ratelimit-remaining` into `cachedaddy_upstream_rate_limit_remaining`.

### Budgets across replicas

[shared-budgets.sh](shared-budgets.sh) starts a throwaway PostgreSQL on the server (its own data
directory in `/var/lib/cachedaddy-sb`, loopback port 18234, a password made there), the same fake
upstream (port 18233), and two replicas (`cachedaddy-sb1` and `cachedaddy-sb2`, ports 18231 and
18232, admin on 28231 and 28232) sharing a schema of it, each with blobs of its own. The client
sends the misses, alternating replicas, holding `E2E_CLIENT_LOCK`. It needs PostgreSQL's server
binaries on the server (`E2E_SB_PGBIN`, default `/usr/lib/postgresql/18/bin`):

```sh
./shared-budgets.sh setup share lease failing stopped clean
```

`share` sends three times a budget of 20 an hour and sees exactly 20 fetched between the two
replicas. `lease` sends 1920 against 1280 an hour: at most 1280 fetched, at most a lease's
leftovers per replica fewer, in a small fraction as many `budget_take` calls. `failing` renames
`budget_take` away: each replica warns once and counts alone (more than the budget, at most the
budget per replica), and together again once it is back. `stopped` stops PostgreSQL: misses are
answered 503 without asking the upstream.

### Replicas on several hosts

[replicas-hosts.sh](replicas-hosts.sh) runs five replicas on separate hosts (`E2E_RH_HOSTS`, SSH
targets, and `E2E_RH_ADDRS`, the addresses the others and the client reach them by; replica i on
host ((i - 1) mod hosts) + 1), with the S3 bucket and PostgreSQL of the backends host
(`E2E_BACKENDS`, the environment file `E2E_RH_ENV` as for `replicas.sh`). `setup` makes a CA on
the first host and a certificate for each host (its address and `internal.replicas.test`), the
internal secrets (the current, the next and a wrong one) and an admin token, copies them host to
host, and writes the origin's files on the client (about 18 GB): [replicas-origin.py](replicas-origin.py)
serves each whole, with no validators, and trickles it under a `slow` segment (`E2E_RH_SLOW_RATE`,
25 MB/s) or names a wrong SHA-256 under `baddigest`. Each step prints what it measured and its
checks:

- `clients`: npm, pip, cargo, an OCI pull and a plain file, each through one replica and again
  through another, the second a hit; `hit`: one miss and four hits of the same entry.
- `coalesce`: two clients on each replica at once for one cold object: the origin asked once, the
  others streaming it from the holder.
- `stream` and `baseline`: one holder and four waiting replicas, each with several clients
  (`E2E_RH_CLIENTS`), from the slow origin and a fast one, beside the origin directly; first byte,
  total and throughput per client, the holder's CPU and network sampled. `baseline` is the same
  with `[internal]` off (the waiters wait for the commit).
- `many`: many objects, small and 128 MiB, each held by one replica and asked of the others: every
  body right, and the streams and fallbacks counted.
- `fallback`: a waiting replica that cannot stream: the holder's internal port dropped (with a
  pooled connection, and again just restarted with none), refused, a wrong secret, a TLS name its
  certificate lacks, and a control; every client whole, the fallback's reason in the metrics and
  the log.
- `kill`: the holder killed mid-stream: every body cut, none wrong, a retry whole. `finish`: the
  holder commits while the waiters are still streaming through [peer-proxy.py](peer-proxy.py),
  which slows the stream; every body whole. `verify`: the proxy flips one byte of each stream:
  each waiting replica refuses the body (`cachedaddy_verification_failures_total`), and an origin
  naming a wrong digest has nothing committed. These run every replica's internal listener on plain
  HTTP, since the proxy does not speak TLS.
- `evict`, `chaos` (replicas, holders among them, killed and restarted under traffic: no wrong
  body, retries whole, no multipart upload or orphan left), `rotate` (a rolling restart through
  the three steps of rotating the internal secret, under traffic: no client error, no refusal),
  `budgets` and `purge` (a shared request budget and a purge across five), `outage` (PostgreSQL
  and then S3 stopped and started, every replica recovering without a restart), and `audit` (the
  bucket's keys against the blob records, the leases left, PostgreSQL's connections).

Keys of the steps that must start cold carry a tag of the run (`E2E_RH_RUN`, the time), so a step
can be run again. `clean` stops every unit and deletes the schema and the key prefix.

## Purges

[purge.sh](purge.sh) runs on its own unit (`cachedaddy-policy`, plain HTTP on port 18157, admin on
`127.0.0.1:28157`, data in `/var/lib/cachedaddy-policy`) with an npm and a PyPI cache and `[admin]
auth` (a static principal `ops`, its token made by `setup` and kept in `$E2E_OUT`). `purge`
fetches a package with npm and one with pip, shows that a purge without the token or with a wrong
one is refused and drops nothing, purges the npm tarball's key and the whole PyPI cache, and
fetches again: only the purged objects go upstream, with the same bytes, and both purges are
logged with the principal. A few MB from the internet:

```sh
./purge.sh setup purge stop

## The version denylist

[deny.sh](deny.sh) runs on its own unit (`cachedaddy-policy`, plain HTTP on port 18157, admin on
`127.0.0.1:28157`, data in `/var/lib/cachedaddy-policy`) with an npm cache that denies the newest
`lodash@4.17.x` in `deny` and a PyPI cache that denies `six@1.17.0` in its `deny_file`. `resolve`
shows a range resolving past the denied version (npm's `~4.17.0` to the 4.17.x before it, pip to
1.16.0), the exact pins
failing to resolve, and the artefacts, fetched as a lockfile would (`npm ci` with the version
locked; the wheel's URL), refused with 403; `reload` denies `six@1.16.0` too in the file and
sends SIGHUP, and pip then gets 1.15.0. `E2E_DENY_*` at its top change the packages and versions.
A few MB from the internet:

```sh
./deny.sh setup resolve reload stop
```

[deny-downloads.sh](deny-downloads.sh) covers the protocols whose listings are signed or name no
versions, where only downloads are refused: on the same unit, an OCI cache (ghcr.io) denying
`ghcr.io/containerd/busybox@1.36`, a Maven cache (Maven Central) denying
`org.apache.commons:commons-lang3@3.17` (equal to `3.17.0` as Maven compares versions) and an apt
cache (archive.ubuntu.com, the client's own release) denying `jq@*`. `downloads` has podman, mvn
and apt-get each refused the denied one with the cache's 403 and fetch another, and checks that
nothing denied went upstream. `E2E_DENY_*` at its top change the entries and the packages.

```sh
./deny-downloads.sh setup downloads stop
```

## Round 3: the full run before a release candidate

Every script above and the features without one (ACME with Pebble and RFC 2136 across two
replicas, the handover under load, `notify-reload` units, the image under Docker, the Helm chart
on k3s, parts fetches, the exporters) ran on the test hosts against one build of main at 1d2eeac,
with real clients: 570 scripted checks and the hand-run tests, every ecosystem and feature
passing, cold, warm (nothing upstream) and with 16 parallel cold clients making one upstream
fetch per object. It moved about 11 GB from upstream in all. What it found:

- npm: `GET /-/npm/v1/attestations/@scope/name@version` with the scope's slash as is (as pnpm 12
  asks) is refused 404 without asking upstream, which answers it.
- rpm: with download.opensuse.org as upstream, zypper fails when MirrorCache redirects a file to a
  mirror outside `redirect_hosts` (502), and the refused redirect is not logged; one mirror's tree
  as upstream works.
- Metrics: every part of a parts fetch is recorded as a `cancelled` upstream request; a protocol's
  dependency lookups (the release JSON behind a GitHub asset) count as hits and misses.
- Peak memory of 64 warm HTTP/1.1 clients is about 30 % above round 2 on a fresh store, and
  about twice after a longer run (still far under the memory cap).
- The scripts' fixes: compressible documents are served whole without `Accept-Ranges`; a publish
  through npm is 405; coalescing's kill-half and OCI's parallel counts; a SIGPIPE in lfs.sh;
  npm.sh's cleanup frees the client's disk; replicas.sh's origin files written atomically;
  git.sh's new `renamed` step (a 301 from a repository's old name).
