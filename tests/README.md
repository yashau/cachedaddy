# Tests

Every test cachedaddy has, what it proves, and how to run it. Everything here is reproducible
from this repository alone: tools are pinned (mise, with checksums in the lockfiles), secrets are
made at run time or passed by environment variables, and the tests that need hosts set them up
with [tests/lab](lab/README.md) on any Linux machines reached over SSH.

## Levels

| Level | Proves | Where | Run | Time |
|---|---|---|---|---|
| Unit and in-process | each module's behaviour; whole caches in process against fake upstreams (every protocol, auth, eviction, coalescing, restarts, the admin API), the documentation's examples and golden files | `crates/*/src` (`#[cfg(test)]`), `crates/*/tests` | `mise run test` (part of the gate) | 3 to 5 min built |
| Conformance | every blob store, metadata store and coordinator meets the same contract | [crates/cachedaddy-conformance](../crates/cachedaddy-conformance), run by each store's `tests/conformance.rs` | with `test`; PostgreSQL and S3 with the next row | with `test` |
| Stores against real servers | the S3 blob store against RustFS, the PostgreSQL metadata store and coordinator against PostgreSQL, ACME against Pebble with RFC 2136 | `crates/cachedaddy-blob-s3/tests`, `crates/cachedaddy-meta-pg/tests`, `crates/cachedaddy-coord-pg/tests`, `crates/cachedaddy-acme/tests` | `mise run test:s3`, `test:pg`, `test:acme` (they start local servers, pinned in mise.toml: run them in CI or on a lab host with `CI=true`) | 1 to 2 min each |
| The gate | formatting, clippy for every feature set, the tests, the workflow and manifest linters, the advisory audit | [mise.toml](../mise.toml) `ci` | `mise run ci`; CI on every pull request | about 9 min in CI |
| Instruction counts | the hit and write paths cost no more than on main: instructions per warm 10 KiB hit (with a bare request and answer, and with a typical client's and upstream's fields) and 4 MiB hit and per cold 1 MiB fill, through the path as served (router, lookup, hot index, headers, access line, metrics; the fill hashed while it streams and committed to the filesystem and redb stores) | [crates/cachedaddy-bench](../crates/cachedaddy-bench/benches/insn.rs), [scripts/insn-bench.sh](../scripts/insn-bench.sh) | `mise run bench:insn [<base>]` (Cachegrind, a release build; Linux); CI's `insn` job on every pull request that touches a crate the bench links, against its base built in the same job: a rise over 2% fails | about 7 min in CI with a base, 5 without (2-CPU runner, cold build cache); counting alone about 40 s per tree on 32 CPUs |
| Miri | no undefined behaviour in the pure unit tests | `mise run test:miri` (date-pinned nightly) | each pull request and push to main that touches library code or the pins, as four parallel shards (`ci.yml`, required); by hand on any branch ([miri.yml](../.github/workflows/miri.yml)) | about 17 min, or about 5 per shard |
| Fuzzing | no panic or hang on hostile input in every parser of untrusted input | [fuzz/](../fuzz) (seeds and corpus committed) | each pull request and push to main that can reach a target: every corpus replayed, the reached targets fuzzed briefly (`mise run fuzz:check`, `ci.yml`, required); `mise run fuzz:all <seconds>` by hand ([fuzz.yml](../.github/workflows/fuzz.yml)) or long runs on a lab host to grow the corpus | replay seconds; 60 s a reached target, two at a time, about 5 min for all; 18 min for `fuzz:all` at 60 s |
| End to end | the real binary as a systemd service with real clients (npm, pip, cargo, Maven, Go, apt, docker/podman, helm, git, ...) and real upstreams; restarts, eviction, TLS, the stores on real servers, replicas, the Actions cache, ACME certificates issued and renewed over DNS-01, IPv6-only networks with NAT64 and k3s | [tests/e2e](e2e/README.md) | on lab hosts: see its README | minutes per script; a full round is a day |
| Load and performance | the performance targets: warm hits against nginx as a caching proxy, over plain HTTP and TLS, the CI-shaped load, big transfers, big documents, Actions uploads under eviction, the S3 store against its service, profiles | [tests/load](load/README.md) | on lab hosts: see its README | 10 to 90 min per script |
| The lab | the hosts the last two need, from bare Ubuntu, with a role for every script: `all` for most, the optional `acme` (Pebble, BIND and unbound) and `ipv6` (tayga, k3s, the image) for acme.sh and ipv6.sh | [tests/lab](lab/README.md) | `tests/lab/lab.sh all`, then `acme ipv6` | about 15 min (most of it apt and the first build), the optional roles 2 more |

The development machine runs the gate's static checks and small in-process tests at most; the
build, servers, containers and every end-to-end or load test run on disposable hosts
([AGENTS.md](../AGENTS.md#where-things-run)).

## Reproduction

From nothing to a green run, on three bare Ubuntu 26.04 virtual machines (server and client 8 vCPUs
and 16 GB, backends 4 vCPUs and 8 GB):

```sh
cp tests/lab/lab.env.example tests/lab/lab.env && $EDITOR tests/lab/lab.env
tests/lab/lab.sh all                       # packages, tools, PostgreSQL, RustFS, the build
eval "$(tests/lab/lab.sh env)"
cd tests/e2e
./00-setup.sh server client && ./01-correctness.sh && ./05-ranges.sh   # an end-to-end smoke
./blob-s3.sh origin s3 clean && ./meta-pg.sh origin single clean       # the stores on the backends
cd ../load
LOAD_STEPS="1 4 8" LOAD_STEP_SECONDS=60 LOAD_TARGET_STEP=4 ./ci-load.sh setup cold steps collect analyse clean
LOAD_BIG_GB=2 ./big.sh setup ceiling fill hit clean
```

On hosts of those sizes, from the machines' creation to the last green check took 23 minutes:
the lab 13, the end-to-end smoke 1.5, the short CI-shaped load 6, the big transfers with a profile
2. Each load run's `meta.json` records the commit, the hosts and their CPU features.

## Pinned versions

| What | Pinned in |
|---|---|
| Rust (stable and the nightly for Miri and fuzzing), every linter, RustFS, PostgreSQL and Pebble for the CI tests, cargo-fuzz, cargo-audit, Valgrind for the instruction counts | [mise.toml](../mise.toml), [mise.lock](../mise.lock), [rust-toolchain.toml](../rust-toolchain.toml) |
| GitHub Actions | each workflow, by commit SHA (`lint:pinact`) |
| mise itself | the workflows' `PINNED_MISE_VERSION` and [tests/lab/versions.sh](lab/versions.sh) |
| The lab's tools (sccache, inferno, the backends' servers, the client's package managers, Pebble, k3s) | [tests/lab](lab/README.md#pinned-versions): [versions.sh](lab/versions.sh) and each role's `mise.toml` with its lock |
| The end-to-end scripts' own downloads (Envoy, crane, ...) | at the top of each script, with its SHA-256 |
| The load tests' inputs (an npm lockfile, the images and release archives fetched) | [tests/load/ci-load](load/ci-load) and the variables at the top of each script |

Ubuntu's own packages (nginx, perf, podman, Docker, curl, BIND, unbound, tayga) follow the release's updates; every load run
records their versions in its `meta.json`.
