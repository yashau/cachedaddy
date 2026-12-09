# Load and performance tests

How fast cachedaddy is, measured the same way every time: the performance targets in
[AGENTS.md](../../AGENTS.md#performance) each have a script here that measures them
and judges them. Like the end-to-end tests they run from an orchestrating machine over SSH on
disposable hosts, never on a development machine, and they share
[tests/e2e/lib.sh](../e2e/lib.sh) and its variables (`E2E_SERVER`, `E2E_CLIENT`, ...). Set the
hosts up with [tests/lab](../lab/README.md) first.

| Script | Measures | Target | Time |
|---|---|---|---|
| [ci-load.sh](ci-load.sh) | CI-shaped load: 1 to 100 concurrent jobs (npm, pnpm, pip, a PyTorch wheel, image pulls, apt, release archives, Actions cache saves and restores) against real upstreams, warm; each job's slowdown against its time alone, the server's CPU, memory and connections, requests/s, MB/s, hits and small responses' p99 | 2 | about 90 min for the full steps; 10 min for a short run |
| [big.sh](big.sh) | multi-gigabyte files filled cold and served warm, one and many at once, with a probe of small requests beside them; MB/s, MB per server CPU-second, the probe's p50/p99/max, the origin-to-server ceiling | 1, 3 | about 10 min with 4 x 4 GiB |
| [s3-fill.sh](s3-fill.sh) (one host, all local: run it on a disposable test or build machine) | cold fills on the S3 store against a local RustFS, plain HTTP or TLS (`S3FILL_TLS=1`): cachedaddy's CPU seconds per GB from the request until the object is in the bucket, and with `S3FILL_PROFILE=1` the hottest functions | 3 | about a minute for 4 x 1 GiB |
| [profile.sh](profile.sh) | a CPU profile of any running unit under its load: the hottest functions and a flame graph; with `LOAD_PROFILE_EXPECT="h1::serve sendfile"` (a plain-HTTP warm hit) it fails when those frames are missing, so a profile of an older binary or another path is not taken for the hit path; with `LOAD_PROFILE_CPUS` it records every process on the CPUs a server is pinned to, kernel included, and counts cycles, instructions, system calls and context switches over a second load (`.stat`), so cachedaddy and nginx pinned alike compare whole | 5 | the profile's length (15 s) plus a minute |
| [pinned.sh](pinned.sh) | warm 10 KiB hits against nginx on one host, both pinned to the same CPUs and the clients on others, rounds alternating: requests per CPU-second, and per request the user and kernel instructions and cycles (`perf stat`); the medians and cachedaddy's share of nginx | 1 | about 2 min for three rounds |
| [ab.sh](ab.sh) | several cachedaddy builds and nginx as a caching proxy (with its access log by default, and optionally without it, or nginx serving the files itself as a ceiling) side by side on one host, each pinned to the same CPUs, rounds alternating with the order rotated, nginx's TLS set to cachedaddy's (protocol, key exchange group, suites; the TLS each agrees recorded from the client's side), with and without nginx's kernel TLS: per case (a large file, 10 KiB files or the mix over plain HTTP or TLS with a chosen cipher suite, one stream or 32; 10 KiB files kept alive; a new TLS connection per request with X25519MLKEM768 or X25519; a mix of sizes shaped like CI traffic) MB and requests per CPU-second, requests/s, the p50 and p99 of responses under 1 MiB, the host's steal, the server's context switches per request, the JSON log lines a build dropped because stdout's reader fell behind; the medians per build. From one client host or several at once, optionally beside a background of large TLS downloads (warm, or cold fills with `LOAD_AB_BG_COLD`), each result recording how many the background finished; HTTP/2 cases, one connection with many streams (`<files>-<transport>-h2-<n>`); clients that offer `h2` and `http/1.1` and let the server choose (`alpn`), fetching several files at once (`mux`, or `muxh1` offering `http/1.1` alone), and an image pull's files (`pull`), each run recording the connections opened and the answers over HTTP/2; nginx with HTTP/2 on, with and without kernel TLS (`nginx-cache-h2`, `nginx-cache-h2ktls`); a build's own environment (one binary with a setting and without); the units' standard output sent elsewhere than the journal, so the journal's work per access line does not cap a fast host. For an A/B of builds (a regression, a fix) and the comparison with nginx as a caching proxy (the README's chart) | 1, 4 | about 25 min per round with three builds and nginx |
| [cargo.sh](cargo.sh) | real cargo against a crates cache over TLS offering HTTP/1.1 first (`http1`, kernel TLS) and HTTP/2 first (`http2`), runs alternating: a cold `cargo fetch` of a few hundred crates' lockfile with the cache empty, a warm one into an empty `CARGO_HOME`, and a `cargo update` through the warm index; wall seconds, the server's CPU seconds, its requests and the connections kernel TLS took or HTTP/2 kept, and the medians per version and phase. For the crates protocol's choice of HTTP version | 1, 3 | about 10 min for three runs |
| [serve.sh](serve.sh) | warm hits against nginx on the same host, file and certificate: plain HTTP, TLS with AES-256-GCM and with ChaCha20-Poly1305, HTTP/2; one stream and 32; a 10 KiB file's requests/s; MB and requests per CPU-second; the suite each negotiates; small requests' latency beside big downloads; profiles | 1 | about 15 min |
| [npm-bigdocs.sh](npm-bigdocs.sh) | 20 to 40 MB npm documents (a made-up registry on the client, [npm-bigdocs/](npm-bigdocs)) fetched, rewritten and served beside 300 small requests a second: the small ones' p99 against their baseline, cold, warm and with the big documents changing upstream | 1, 2 | about 10 min |
| [pypi-hits.sh](pypi-hits.sh) | warm PyPI hits by kind of path (a big and a small project's pages, HTML and JSON, plain, gzip and zstd; `.metadata`; wheels at their `/files/` URLs and at an old proxy's, `legacy_files`) beside npm hits of the same sizes and Composer's metadata and dist mirror (planned from that metadata, as a legacy URL is from its page), against pypi.org, the npm registry and Packagist: time to first byte and total, requests per CPU-second; pip and uv with no cache of their own; a profile of one case | 1 | about 10 min |
| [actions-uploads.sh](actions-uploads.sh) | about thirty concurrent Actions cache saves of 200 MiB and 1.5 GiB ([actions-uploads/](actions-uploads): a test issuer's tokens, the client and the driver), each restored at once, against a per-repository size small enough that eviction runs throughout: no upload lost to eviction, every save restored whole | 3 | about 15 min |
| [disk-churn.sh](disk-churn.sh) | cold misses churning a small filesystem of the server's own (loop-mounted) behind a small `max_size`, a share of them chunked, from an origin that makes its files on the fly ([disk-churn/](disk-churn)), while another process eats the filesystem's room and then lets go: its least room in each phase, the requests by result, every body checked byte for byte; with `LOAD_CHURN_REPLICAS=2`, two processes on PostgreSQL sharing the filesystem store | never filling the disk; orphans held to what was orphaned since the last pass, replicas on one machine included | about 10 min |
| [s3.sh](s3.sh) | the S3 blob store against the filesystem store and nginx on one host: warm 10 KiB, 100 MiB and 1 GiB hits, one client and 32, plain and TLS (requests/s, MB/s, time to first byte and total p50/p99, CPU per request and per GB, the store's TLS handshakes and the addresses its connections went to); cold fills and the time each object takes to reach the store; a burst of small cold fills (fills per second until all are stored, CPU per fill); the same objects fetched straight from the S3 service, so cachedaddy's share is told from the service's; profiles of the S3 hit and fill paths | 1, 3 | about 35 min with two S3 routes |

## Running

```sh
eval "$(tests/lab/lab.sh env)"     # E2E_SERVER, E2E_CLIENT, ...
cd tests/load

# The CI-shaped load, short (three small steps, a minute each), then in full.
LOAD_STEPS="1 4 8" LOAD_STEP_SECONDS=60 LOAD_TARGET_STEP=4 ./ci-load.sh setup cold steps collect analyse clean
./ci-load.sh setup cold steps collect analyse clean

# Big transfers, with the profiling build, and a profile of the warm hits.
E2E_BINARY=cachedaddy/target/profiling/cachedaddy ./big.sh setup ceiling fill hit
LOAD_PROFILE_EXPECT="h1::serve sendfile" E2E_UNIT=cachedaddy-big ./profile.sh big-hit-16x \
  'for i in $(seq 16); do curl -s -o /dev/null -H "Host: big.load.example.test" http://server.lab.example:18221/files/big-1.bin & done; wait'
./big.sh clean

# Two builds against nginx as a caching proxy from three client hosts, standard output not read
# (the docs, *When stdout's reader falls behind*).
LOAD_AB_BUILDS="main=bin/main new=bin/new" LOAD_AB_CLIENTS="$E2E_CLIENT $LOAD_CLIENTS" \
  LOAD_AB_STDOUT=null LOAD_AB_SERVER_CPUS=0-7 ./ab.sh setup compare stop

# Warm hits against nginx; big npm documents; Actions uploads under eviction.
./serve.sh setup matrix latency profile stop
LOAD_NPMBIG_CPUS=0-3 ./npm-bigdocs.sh origin server prime baseline cold warm churn judge clean
E2E_BINARY=cachedaddy/target/profiling/cachedaddy ./pypi-hits.sh server prime hits clients profile clean
./actions-uploads.sh setup run check stop

# cargo against a crates cache, HTTP/1.1 first against HTTP/2 first.
./cargo.sh setup client compare stop

# The S3 store against its service, the filesystem store and nginx (routes: below).
E2E_BINARY=cachedaddy/target/profiling/cachedaddy LOAD_S3_ROUTES="direct=/etc/s3-bench/direct.env" \
  ./s3.sh setup fill hit profile clean
```

Every script follows one convention ([lib.sh](lib.sh)): the hosts, the binary and the unit are
the end-to-end tests' `E2E_*` variables, a script's own settings are `LOAD_<SCRIPT>_*`, secrets
(test issuers' keys and tokens) go in `LOAD_STATE` outside the run directory, and
`LOAD_CLIENT_LOCK` names a lock file on the client that the heavy client steps hold (`flock`),
for a client other runs share. Each script lists its steps and variables at its top. Each run
writes to a directory of its own, `tests/load/runs/<UTC time>-<script>-<commit>/` (ignored by
git; `LOAD_RUN` names another, outside the checkout, or the same one again to add steps to a
run):

| File | Holds |
|---|---|
| `meta.json` | this checkout's commit and whether it had changes; the server binary's version and commit (`~/cachedaddy/COMMIT`, written by the lab's build); the script and its arguments; every `E2E_*` and `LOAD_*` variable (none secret); per host: OS, kernel, CPU model, count and flags, memory, tool versions (`python`: the one the helpers run on, the repository's pin through uv, with its executable) |
| `config.toml` | cachedaddy's configuration for the run |
| `results.txt` | the table the script printed |
| `results.jsonl` | one JSON object per measurement (each script's header names the fields) |
| `checks.txt` | every PASS and FAIL |
| the rest | raw data: ci-load's job lines (`jobs/`, with each failed job's stderr in `jobs/failed/`), every host's samples, the access log as TSV, the server's warnings; a profile's `.top`, `.folded` and `.svg` |

Two runs compare when `meta.json` matches in the binary, the CPU model and flags, the CPU count
and the step variables. Keep the run directories of a release candidate with its notes.

### ci-load.sh

Real CI jobs, each in a fresh directory with no client-side cache, against one cachedaddy pinned
to 4 CPUs (`LOAD_CPUS`), on the caches a CI system uses: npm (with a 1-minute metadata TTL, so
revalidations run under load), PyPI and PyTorch's index, OCI (Docker Hub and GHCR), apt over plain
HTTP, GitHub releases, Node.js and HashiCorp downloads, and the GitHub Actions cache with its real
job-token validator. The Actions tokens come from a test issuer [ci-load/mint.py](ci-load/mint.py)
makes for the run (a new RSA key in `LOAD_STATE`, deleted by `clean`); the server pins its key set
in a file, so no token or key is ever committed or reused. The scripts' Python (the issuer and the
analysis on the orchestrating machine, the drivers on the clients) runs as mise tasks through uv
on the repository's pinned Python ([tests/e2e/README.md](../e2e/README.md#python-helpers)).

The mix per worker ([ci-load/driver.py](ci-load/driver.py)): `npm ci` of a 268-package lockfile
(twice as often as the rest), `pnpm install` of five packages, `pip download` of six wheels with
their dependencies, the CPU PyTorch wheel, three image pulls (every layer), two apt jobs of four
packages, four release archives, and an Actions save and restore of 200 MiB (one in five also
1.5 GiB). The `cold` step runs each once to fill the cache; each step then runs N jobs at once for
`LOAD_STEP_SECONDS`, split over the client hosts (`LOAD_CLIENTS`; four 4-vCPU clients for the full
100 steps, so the clients are never the bottleneck: the table shows their CPU).

The table, one row per step: jobs done and failed, jobs per hour, the median and p90 slowdown
(each job's time over its type's median alone, at step 1), cachedaddy's CPU as a share of its
CPUs, its peak RSS and connections, requests/s and MB/s served, the hit ratio, 5xx answers, and the
p99 of small responses (under 1 MiB, the Actions cache aside) from the access log. The targets are
judged at `LOAD_TARGET_STEP` (60): median slowdown within 1.2x, under 70 % CPU, small p99 under
50 ms, more jobs per hour at the next step, and no failed job or 5xx at any step.

With replicas (`LOAD_REPLICAS`, the hosts, and `LOAD_REPLICA_COUNT`), the unit on the server is
replaced by replicas placed round-robin on those hosts, sharing the S3 store, PostgreSQL metadata
and the coordinator, and streaming to each other over `[internal]`: `LOAD_STORES` names a file
with those tables (the secrets in the unit's `LOAD_UNIT_ENV_FILE`, never in the file). Each client
spreads its connections over the replicas with a local L4 balancer (nginx's stream module), and the
table's server columns are per replica: the busiest one's CPU and RSS, connections summed.
`LOAD_BACKENDS` samples the PostgreSQL and S3 host as well. [ci-load/stores.example.toml](ci-load/stores.example.toml)
is such a file for the lab ([tests/lab](../lab/README.md): `LAB_REPLICAS` for the replica hosts,
`LAB_CLIENTS` for more clients, which `lab.sh env` prints as `LOAD_CLIENTS`; the internal secret
and TLS files are those [replicas-hosts.sh](../e2e/replicas-hosts.sh)'s `setup` makes). The Actions
saves write tens of GB in a few minutes, and what eviction frees stays in the bucket for the
orphan grace (10 minutes by default): on a small S3 host keep the grace short (the example's
`1m`), lower `LOAD_MAX_SIZE` and `LOAD_ACTIONS_MAX_SIZE`, and on RustFS set
`LAB_RUSTFS_TRASH_MINUTES` (its trash keeps deleted objects' bytes for long). With a smaller
`LOAD_ACTIONS_MAX_SIZE`, some saves are refused by the cap on uploads in progress, as the toolkit
sees it (the job goes on without its cache). `clean` leaves the objects and the schema; `purge`
deletes them. Five replicas, then one on the same stores to compare with:

```sh
eval "$(../lab/lab.sh env)"
export LOAD_REPLICAS="$E2E_RH_HOSTS" LOAD_STORES=stores.toml LOAD_BACKENDS=$E2E_BACKENDS \
  LOAD_UNIT_ENV_FILE=/etc/cachedaddy-test/secrets.env LOAD_MAX_SIZE=14GiB \
  LOAD_ACTIONS_MAX_SIZE=10GiB LOAD_STEPS="1 15 30 60" LOAD_STEP_SECONDS=180
for n in 5 1; do
  LOAD_REPLICA_COUNT=$n ./ci-load.sh setup cold steps collect analyse clean purge
done
```

Upstreams are the internet, so a step's time includes theirs for whatever expired (npm's metadata,
image tags): compare runs from the same network. The files fetched are immutable releases and
long-lived tags (`LOAD_IMAGES`, `LOAD_HTTP_FILES`, `LOAD_APT_PACKAGES` change them).

### pinned.sh

The quick check of the small-hit path against nginx, on one host (`E2E_SERVER`; the clients run
there too). nginx comes from the distribution's packages unpacked into the run's directory on the
host (`apt-get download`, `dpkg -x`), so nothing is installed; an nginx already on the `PATH` is
used as it is. nginx and cachedaddy each run as a transient unit pinned to
`LOAD_PINNED_SERVER_CPUS` (default `0-3`), the curl clients on `LOAD_PINNED_CLIENT_CPUS` (default
`4-15`), and each round measures nginx, then cachedaddy. The CPU is the unit's cgroup's, so nginx's
workers count; the instruction and cycle counts are `perf stat` over the unit's processes. On a
host other work shares, the cycles move between runs and the instruction counts barely do: read
the medians, and the instructions for a change's effect.

```sh
E2E_SERVER=admin@build.example.test E2E_BINARY=cachedaddy/target/profiling/cachedaddy \
  LOAD_PINNED_SERVER_CPUS=28-31 LOAD_PINNED_CLIENT_CPUS=16-27 ./pinned.sh setup compare stop
```

### s3.sh

The S3 store measured beside the filesystem store and nginx, on one host (`E2E_SERVER`; the
clients run there too, pinned to other CPUs, as in pinned.sh), so the S3 service is the only thing
over the network. Each S3 service is a route: an environment file on the host with the endpoint,
bucket, region and keys, and `S3_CA_FILE` for an endpoint with a private CA (trusted for that
store only, through its `ca_file`). Several routes to one service compare its paths, for
example straight to a Ceph RGW and through an HTTP proxy in front of it. Everything is written
under `LOAD_S3_PREFIX` (default `bench/<UTC date>/`), which `clean` lists and deletes, and nothing
else in the bucket is touched.

```sh
# On the host, mode 0600: S3_ENDPOINT, S3_BUCKET, AWS_REGION, AWS_ACCESS_KEY_ID,
# AWS_SECRET_ACCESS_KEY (and S3_CA_FILE); one file per route.
E2E_SERVER=admin@server.lab.example E2E_BINARY=cachedaddy/target/profiling/cachedaddy \
  LOAD_S3_ROUTES="proxy=/etc/s3-bench/proxy.env direct=/etc/s3-bench/direct.env" \
  ./s3.sh setup fill hit profile clean
```

What to read in it:

- **The raw rows** (`raw-<route>`): curl fetching the very objects cachedaddy stored, signed, over
  HTTP/1.1 like the store's client. A route's S3 row against its raw row is cachedaddy's cost; the
  raw row against the filesystem row is the store's. `fill`'s raw PUT and GET of the big file also
  run with the HTTP version curl negotiates (h2 where a proxy offers it), and say which it was.
- **CPU per request and per GB** is the unit's cgroup's: everything cachedaddy did for the
  requests, the TLS to the S3 service included.
- **`s3_handshakes`** counts the store's TLS handshakes during a run
  (`cachedaddy.tls.client.handshakes`, client `s3`): one per pooled connection when connections
  are reused. **`peers`** are the S3 service's addresses the store's connections went to: a name
  over several gateways shows whether they are all used.
- **The fill's `store_s`** is the time from the client's last byte to the object in the store: the
  put, which starts once the spool is verified. The profile's `sha256_pct` shows how much of a
  fill is hashing.

The CI-shaped load runs on the S3 store too: give ci-load.sh a file holding the store's `[blob]`
table (`LOAD_BLOB`, its own prefix) and the route's environment file on the server
(`LOAD_UNIT_ENV_FILE`), then delete the prefix afterwards (`s3.sh clean` does, if it is under
`LOAD_S3_PREFIX`).

## Reference setup for the nginx comparison

The README's chart and the tables on the docs' *Performance* page compare cachedaddy with nginx
as a caching reverse proxy ([ab.sh](ab.sh)). A ratio depends on the hosts as much as on the code:
the same commit, on the same physical machine, measured 66% of nginx serving a static file on the
CI-shaped mix with the virtual CPU below and 58% with the host's CPU passed through, where both
servers ran faster but nginx gained more. A ratio is only comparable with one from this setup,
and a published one is measured on it:

- **Two virtual machines on one physical host**, a server and a client, each 8 vCPUs and 16 GB,
  Ubuntu 26.04 LTS, set up by [tests/lab](../lab/README.md) (`check base server client`). The
  physical host otherwise quiet: during the published runs its other guests used 3 to 6 of its 64
  hardware threads (3.4 at the median, sampled every 30 s), and the server's steal stayed under
  0.2%.
- **A virtual CPU model exposing x86-64-v3 plus the crypto extensions**: SSE4.2, AVX, AVX2, BMI1/2,
  FMA, F16C, MOVBE and XSAVE, with AES-NI, PCLMULQDQ, VAES, VPCLMULQDQ and SHA-NI, and no AVX-512
  (on QEMU, a custom model of those flags on `qemu64`). Not the host's CPU passed through, which
  gives different ratios (above).
- **The server's units pinned to CPUs 0-3** (`LOAD_AB_SERVER_CPUS`, the default); the other four
  are for the journal and the samplers.
- **nginx as the distribution packages it** (1.28 on Ubuntu 26.04, unpacked by `setup`) and the
  distribution's curl (8.18, OpenSSL 3.5) on the client, one client host.
- **cachedaddy as `setup` configures it**: default settings, JSON access lines on standard output
  to the journal (no `LOAD_AB_STDOUT`), `[log] overflow` at its default (`drop`); the run's
  `log_dropped` column says whether any line was lost, and a case that dropped lines is run again
  with `CACHEDADDY_LOG__OVERFLOW=wait` (`LOAD_AB_ENV_<label>`) and both are given.
- **nginx as a caching reverse proxy** in front of the same origin, the comparison: `nginx-cache`
  (the default contestant), and `nginx-cache-nolog` beside it for the access line's share
  (`LOAD_AB_NGINX_CACHE="nginx-cache nginx-cache-nolog"`). nginx serving the files itself, its
  access log off, is not measured by default: it is a ceiling (no cache's work at all), there for
  reference with `LOAD_AB_NGINX=true`. The proxy, as `setup` writes it: `proxy_cache_path` under
  the same directory as cachedaddy's store (`keys_zone` 16 MB, `max_size` 20 GB, `inactive` 7
  days, `use_temp_path=off`), `proxy_cache_valid 200 7d`, `proxy_cache_lock on`,
  `proxy_cache_revalidate on`, `sendfile on`, the origin's keep-alive settings, a keep-alive pool
  to the origin, and `X-Cache-Status` added to every response. `nginx-cache` writes one JSON line per request (method, host, path, status,
  bytes, request time, cache status, upstream status and time, client address) to the journal
  through syslog (`access_log syslog:server=unix:/dev/log`), as cachedaddy writes its own through
  standard output; `nginx-cache-nolog` has its access log off. `setup`'s fetch of every file warms
  both caches as it warms cachedaddy's, and every measured response must say HIT (the run fails
  otherwise). The journal's rate limit discards lines past its burst from either; `compare` ends
  with the lines it kept per unit.
- **The same TLS on both**: TLS 1.3 alone, the key exchange X25519MLKEM768 alone (cachedaddy's
  default listener, `pq-only`; nginx's `ssl_protocols TLSv1.3` and `ssl_ecdh_curve
  X25519MLKEM768`), the same TLS 1.3 suites (nginx's `ssl_conf_command Ciphersuites` set to
  cachedaddy's), the client's order choosing, and the client offering TLS_AES_256_GCM_SHA384
  alone in the TLS cases, so both agree AES-256-GCM; the same certificate (P-256 ECDSA, made by
  `setup`); session tickets at each server's default (two per connection, and a ticket resumes on
  both), though no measured connection resumes (each is a new curl process's); HTTP/1.1. The
  `tls` step records it from the client's side (openssl s_client and curl), and the host's kernel
  TLS counters, which `compare` prints again at its end.
- **Kernel TLS: cachedaddy's own, and nginx both ways.** cachedaddy moves an HTTP/1.1
  connection's records into the kernel before its first file response of 64 KiB or more (the
  docs, *Kernel TLS*): the large file and the mix go out with `sendfile`, and 10 KiB files stay in
  rustls; a build with `LOAD_AB_TLS_<label>="kernel = false"` keeps every connection in user space.
  `nginx-cache` has it off (OpenSSL encrypts; nginx reads the cached
  file into `output_buffers 4 256k` with `ssl_buffer_size 64k`, its best on the large file over
  TLS, about a tenth more MB per CPU-second than the defaults of 2 x 32k and 16k).
  `nginx-cache-ktls` is the same proxy with `ssl_conf_command Options KTLS`: after the handshake
  OpenSSL hands the records to the kernel, and `sendfile` serves TLS too, nginx's best case. Each
  run counts the connections the kernel took over (`ktls_conns`, from `/proc/net/tls_stat`) and
  fails unless the builds in `LOAD_AB_KTLS` have some (nginx's on every TLS case, cachedaddy's on
  the large file and the mix, and on any case beside a warm background of TLS downloads) and the
  others none. A trap: nginx's `ssl_conf_command`
  lines in a `server` block replace the `http` block's, so an `Options KTLS` at `http` level is
  silently ignored once the server sets its own (the suites); ab.sh puts it in the server block.
  Without kernel TLS, nginx's TLS costs more per byte for two reasons, from a profile of the large
  file with 32 streams: OpenSSL writes each 16 KB record with its own `write` (about 60,000 per
  GB, where cachedaddy's `writev` calls carry about 53 KB each, 19,000 per GB), so the kernel's
  share per GB is nearly twice cachedaddy's (more system calls, packets and virtio-net
  notifications); and OpenSSL's AES-256-GCM on this CPU model seals at about two thirds of the
  rate of the code cachedaddy uses (`openssl speed -evp aes-256-gcm`: 4.8 GB/s per core in 16 KiB
  records; the docs, *Post-quantum key exchange*, *Cipher suites*).
- **The five warm-hit cases over plain HTTP and over TLS**, runs of five alternating rounds, each
  run with fresh servers (`setup tls compare stop`). Per run, the ratio of the servers' medians
  per CPU-second; the published number is the average of the runs' ratios, with their range.
  Plain HTTP and TLS are run separately; the access line's share (`nginx-cache-nolog`) is
  measured over plain HTTP the same way.

```sh
# plain HTTP (add nginx-cache-nolog for the access line's share)
for run in 1 2 3; do
  LOAD_AB_BUILDS="main=bin/main" LOAD_AB_ROUNDS=5 LOAD_AB_NGINX_CACHE="nginx-cache nginx-cache-nolog" \
    LOAD_AB_CASES="big-plain-1 big-plain-N mix-plain-N small-plain-1 small-plain-N" \
    ./ab.sh setup compare stop
done
# TLS, nginx-cache with and without kernel TLS
for run in 1 2 3; do
  LOAD_AB_BUILDS="main=bin/main" LOAD_AB_ROUNDS=5 LOAD_AB_NGINX_CACHE="nginx-cache nginx-cache-ktls" \
    LOAD_AB_CASES="big-aes256-1 big-aes256-N mix-aes256-N small-aes256-1 small-aes256-N" \
    ./ab.sh setup tls compare stop
done
```

### HTTP/2 or HTTP/1.1 for clients that offer both

Most clients offer `h2` and `http/1.1`, and the server's ALPN decides (the docs, *TLS and
listeners*, *Choosing the HTTP version*). The `alpn` cases have the client offer both and fetch
one file at a time; `mux` fetches `LOAD_AB_MUX` (8) at once, as container engines do, and `pull`
is an image pull's files (four blobs, then small requests). To compare the two choices, run one
binary as two builds, one offering `h2` (`http_version = "http2"`) and one at the default
(`http/1.1` first, so these clients get HTTP/1.1, carried by kernel TLS), beside nginx with HTTP/2 on, with and without kernel
TLS:

```sh
for run in 1 2 3; do
  LOAD_AB_BUILDS="h2=bin/main h1=bin/main" LOAD_AB_TLS_h2='http_version = "http2"' \
    LOAD_AB_KTLS="h2 h1 nginx-cache-ktls nginx-cache-h2ktls" LOAD_AB_ROUNDS=5 \
    LOAD_AB_NGINX_CACHE="nginx-cache-h2 nginx-cache-h2ktls nginx-cache-ktls" \
    LOAD_AB_CASES="big-aes256-alpn-1 big-aes256-alpn-N mix-aes256-alpn-N small-aes256-alpn-1 small-aes256-alpn-N pull-aes256-mux-1 pull-aes256-muxh1-1 pull-aes256-mux-N pull-aes256-muxh1-N" \
    ./ab.sh setup tls compare stop
done
# Small requests beside large downloads that offer h2 too.
for run in 1 2 3; do
  LOAD_AB_BUILDS="h2=bin/main h1=bin/main" LOAD_AB_TLS_h2='http_version = "http2"' \
    LOAD_AB_KTLS="h2 h1 nginx-cache-ktls nginx-cache-h2ktls" LOAD_AB_ROUNDS=5 \
    LOAD_AB_NGINX_CACHE="nginx-cache-h2 nginx-cache-h2ktls nginx-cache-ktls" \
    LOAD_AB_BG_CLIENT="$E2E_CLIENT" LOAD_AB_BG_HTTP=http2 \
    LOAD_AB_CASES="small-aes256-alpn-1 small-aes256-alpn-N" ./ab.sh setup tls compare stop
done
```

Compare the HTTP/2 build under `mux` with the HTTP/1.1 build under `muxh1`: curl offering `h2`
to a server that answers HTTP/1.1 waits for its first connection's answer before it opens more,
a stall of hundreds of milliseconds in the `mux` p99 that Go's client (one connection per
request in flight once ALPN has said HTTP/1.1) does not have; `muxh1` is that client. A build
in `LOAD_AB_KTLS` is expected to use kernel TLS only where its answers were HTTP/1.1 (the HTTP/2
build does under `muxh1`, whose client offers `http/1.1` alone), so both builds are listed; the
background counts for a build unless it prefers `h2` and `LOAD_AB_BG_HTTP=http2`. Each result's
`conns` and `h2_responses` say which protocol was served and over how many connections. The
`tls` module is loaded in `setup`, before the servers start: a build probes for it at startup
(and again on a reload), so one loaded after it would leave kernel TLS unused.

## CPU features

TLS and hashing dominate the server's CPU, and both depend on instructions the CPU may or may not
offer, so a number is only comparable with one from a CPU with the same features
(`meta.json`'s `cpu_flags`; `tests/lab/lab.sh check` prints them):

- **AES-NI and PCLMULQDQ**: AES-GCM in hardware (the cipher clients prefer). Without carry-less
  multiply GHASH runs in software and AES-GCM falls to a few hundred MB/s per core, below
  ChaCha20-Poly1305.
- **VAES and VPCLMULQDQ** (with AVX2 or AVX-512): AES-GCM over several blocks at once, about twice
  the throughput per core of AES-NI alone, in the TLS library and in the client's OpenSSL.
- **AVX2**: ChaCha20-Poly1305's fast path.
- **SHA-NI**: SHA-256 in hardware, for the hash every fill and upload computes while it streams.

Virtual machines hide what the CPU model does not pass through: a generic model (`qemu64`,
`x86-64-v2`) has no AES-NI or SHA-NI at all. Give lab hosts the host's CPU model or one that
includes those flags. The client's CPU matters too: its own TLS decrypts every byte, and a weak
client caps what is measured (read the client CPU columns). On a laptop, fix the CPU governor and
turn turbo off for repeatable numbers.

## Profiles

The lab's build makes `target/profiling/cachedaddy` beside the release binary: the release code
with frame pointers and line tables (`[profile.profiling]` in [Cargo.toml](../../Cargo.toml),
built with `RUSTFLAGS="-C force-frame-pointers=yes"`), so perf records whole call stacks at no
measurable cost. Run any script with `E2E_BINARY=cachedaddy/target/profiling/cachedaddy` and
[profile.sh](profile.sh) records its unit while the load runs. A performance PR states the
before/after numbers and links the profile it was based on (AGENTS.md, target 5).

## Gaps

- The instruction-count benchmarks of the hit and write paths (AGENTS.md, target 4) do not exist
  yet.
- No step here measures latency over the internet from many sites; the lab's network is one
  segment.
