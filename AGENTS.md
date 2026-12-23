# Working on cachedaddy

An open-source caching proxy. Rust, one binary.
Read the docs' [Concepts and design](docs/src/content/docs/concepts/overview.mdx) pages before changing architecture.
The documentation is a Nimbus site (Astro) in `docs/`: pages in `docs/src/content/docs`, one
subject per page, the sidebar in `docs/astro.config.ts`. `mise run docs:dev` serves it,
`docs:build` builds it into `docs/dist`, `docs:lint` builds and lints it (part of the gate). Nimbus's authoring rules (frontmatter, components, the sidebar, upgrades) are in [docs/AGENT.md](docs/AGENT.md).
Code comments cite the docs by section name: `(the docs, *Compression*)`.

## Where things run

- **On a development machine:** editing, git, the gate (`mise run ci`) and small in-process
  tests. On a shared or small machine, limit the build's jobs (`CARGO_BUILD_JOBS`) and run one
  heavy build or test suite at a time.
- **Never on a development machine:** running the server, Docker or any container, VMs, and
  integration, end-to-end, download or load tests. Those run on disposable test machines that
  nothing else depends on, set up by `tests/lab` ([tests/README.md](tests/README.md)).
- **Every test is in the repository** and reproducible from it: each harness, rig, fake upstream
  and load script in `tests/e2e`, `tests/load` or `tests/lab`, generic and parameterised, with
  pinned versions and secrets made at run time. A scratch directory holds logs and results only.
- **CI** runs on GitHub-hosted runners, free now the repository is public. The gate runs as
  parallel jobs, each calling a group of the gate's mise tasks (never re-implementing one inline),
  with build caching on (main saves, pull requests read), superseded runs on a pull request
  cancelled, and one aggregate job named `ci` as the required check (below). Releases are
  `release.yml`, from a CalVer tag only the owner pushes ([RELEASING.md](RELEASING.md)).
- **Code scanning** is CodeQL's advanced setup, `codeql.yml` (Rust, the Python helpers in
  `tests/`, the workflows; no build), on pull requests, pushes to main and once a week, with
  test-only code left out by `.github/codeql/codeql-config.yml`. It is not a gate task and `ci`
  does not require it: alerts are triaged in code scanning (a test-only one is dismissed as used
  in tests), and default setup stays off. `alerts.yml` assigns every open, unassigned code
  scanning alert to the variable `ALERTS_ASSIGNEE` or else the owner (`scripts/assign-alerts.sh`),
  after each `codeql.yml` run on main and each push to main.
- **Dependabot** alerts and security updates are on in the repository's settings.
  `.github/dependabot.yml` adds weekly version updates (cargo, Actions, the docs' npm; minor and
  patch grouped, a seven-day cooldown) and sets what both kinds of Dependabot pull request get:
  the owner assigned, grouped per ecosystem. Dependabot alerts are covered by their
  security-update pull requests, which `dependabot.yml` assigns to the owner. The Rust toolchain
  and mise's tools are not Dependabot's: move them by hand.
- Scratch files stay out of the repository and out of a RAM-backed `/tmp`. Never `rm -rf`;
  delete by exact path.

## Tools and the gate

Every tool is pinned by mise: exact versions in `mise.toml`, resolved in the committed
`mise.lock` (`mise lock` after any change). The Rust toolchain is pinned in both `mise.toml` and
`rust-toolchain.toml`; they move together. CI installs tools with `jdx/mise-action` pinned to a
commit SHA, with mise's own version pinned. Never use a tool that isn't in `mise.toml`.

The gate is `mise run ci`; every commit passes it and CI runs it. It is composed of groups, which
CI's jobs (`.github/workflows/ci.yml`) run in parallel: `ci:lint` (the `lint` job: rustfmt and
every linter that builds no Rust), `audit` (the `audit` job), `ci:clippy` (the `clippy` job:
`lint` and `lint:features`) and `test` (the `test` job); beside them the `servers` job runs
`ci:servers`, the CI-only suites against real servers (`test:s3`, `test:pg`, `test:acme`), and
the `insn` job the instruction counts. A new gate task goes into one of the groups, so local and CI stay the same. The job
named `ci` needs every gate job and passes only when each passed or was skipped because the
change's scope (`scripts/ci-scope.sh`: documentation alone) does not need it; the ruleset
requires `ci` alone, so a new gate job is added to its `needs` and to its table of scopes. It
covers `fmt:check`
(rustfmt), `lint` (clippy, workspace lints in `Cargo.toml`), `lint:features` (clippy for no features,
each plugin feature alone and the default set), `test` (cargo test), the
workflow linters `lint:actions` (actionlint, with shellcheck), `lint:zizmor` and `lint:pinact`
(every action pinned to a commit SHA), `lint:lock` (`mise lock --check`, offline: `mise.lock` holds
every tool's version in `mise.toml` with a URL and checksum for each platform), `lint:lock-hosts` (`scripts/lock-hosts.sh`,
tested by `test:lock-hosts`: every URL in `mise.lock` is on an allowlist of official download hosts
and no tool carries a mirror option; a lock written with a mirror variable set fails), `lint:k8s` (kubeconform and `helm lint` over the
Kubernetes manifests in `docs/examples` and the Helm chart), `lint:docker` (hadolint over the
`Dockerfile`), `lint:openapi` (vacuum over the generated OpenAPI golden files), `lint:e2e-ports` (no two `tests/e2e` scripts default to one port,
`scripts/e2e-ports.sh`), `test:e2e-helpers` (the unit tests of the e2e scripts' Python helper
servers, `tests/e2e/helpers_test.py`, run by uv, which mise pins, on the Python that
`tests/e2e/.python-version` pins; standard library only), `lint:loc` (file
size, below), `docs:lint` (the docs site built, `nimbus-docs lint` over its pages with
internal links checked, and `vp check` over its own code), and `audit` (cargo audit over `Cargo.lock`: a known vulnerability or warning fails,
ignores go in `.cargo/audit.toml` with their reason and a revisit date; it fetches the advisory
database, falling back to a copy updated within three days). `mise run audit:bin <path>` checks a
built binary's embedded dependency list (cargo auditable); the image and release workflows run
it as their release gate (`scripts/verify-auditable.sh`).
**Releases** ([RELEASING.md](RELEASING.md)): CalVer tags `vYYYY.M.N` (UTC year, month without a
leading zero, N from 0 within the month), pushed by the owner alone; never push a tag.
`mise run release:next` prints the next tag and the commands, and pushes nothing. A pushed tag
starts `release.yml`: it checks the tag (`scripts/release-version.sh`: the form, this month, the
next number; `mise run test:release` tests it, in `ci:lint`), runs the gate (ci.yml, called),
builds the x86_64 and aarch64 binaries and the image with the version stamped from the tag
(never committed; other builds say `0.0.0-dev`), deploys the docs site built from the tag to
https://docs.cachedaddy.dev (built by `docs-deploy.yml`, called; deployed by release.yml's own
`docs-deploy` job; Cloudflare, `docs/cloudflare.config.ts`, with credentials only in the `docs`
environment, which admits tags `v*` and `main`), and drafts a GitHub Release with checksums, an
SBOM and attestations for a person to publish. Try it with `mise run release:dry-run [<branch>]`,
which publishes nothing. A release's docs site is deployed again without a new release by
`mise run docs:publish [<tag>]` (`docs-deploy.yml` on `main`; the latest release by default), and
checked without deploying by `mise run docs:publish:check [<branch>] [<tag>]`.
**File size** (`lint:loc`, `scripts/loc-gate.sh`): no `.rs` file may exceed 1000 lines, counted raw
(`wc -l`: blank and comment lines count, since a reader scrolls through them and they cannot be used
to game the count). Other files (docs, golden files, lockfiles) are exempt. There are no exceptions
and no allowlist: a change that would take a file past the limit splits it first. Split by
responsibility into well-named modules, each with a doc comment saying what it owns (never arbitrary
chunks or `part2.rs`), as pure moves with the fewest visibility changes, and keep
`cargo test -- --list` identical before and after.
Miri is not part of the gate (it is slow): `mise run test:miri` runs the pure unit tests under
Miri on a date-pinned nightly (`mise.toml`, carrying `miri` and `rust-src`; stable stays the
default for everything else). CI runs it on every pull request and push that can move what it
runs (ci.yml's `miri` job, required through `ci`: a covered crate, the manifests and lockfiles,
the toolchain pins; `scripts/ci-scope.sh` decides). Interpreting the tests takes about 17
minutes in all, which no cache shortens, so CI runs the set as four shards of about equal time in
parallel jobs (`mise run test:miri <shard>`: `proto-a`, `proto-b`, `core`, `bin`; with no shard,
all four). A new protocol crate joins the lighter protocol shard. There is no scheduled Miri
run: the nightly is date-pinned, so an unchanged main has nothing new to find, and a new nightly
arrives only through a pin change, which runs Miri in its pull request. `.github/workflows/miri.yml`
runs every shard by hand on any branch: `gh workflow run miri.yml --ref <branch>`, or run it
locally. No gate workflow runs on a schedule (CodeQL's weekly scan is the one schedule), so a
failure shows on the pull request or push that caused it. Miri covers the `--lib`
tests of `cachedaddy-api` and of the protocol crates the task lists (a new protocol crate is
added there), plus an allow-list of pure modules of `cachedaddy-core` and of the binary's
configuration tests; Miri cannot run sockets, files, C libraries or the clock. A test that
cannot run under Miri in a covered module gets `#[cfg_attr(miri, ignore = "why")]`; a new pure
module of core is added to the filter list in the task. A test too slow under Miri builds its
fixtures once or shrinks its input under `cfg!(miri)`. Run it one run at a time, like the gate.
**Fuzzing** (cargo fuzz, libFuzzer; the docs, *Testing*). The targets are in `fuzz/` (a
workspace member, so the gate's clippy checks them on stable; only building them for fuzzing
needs the nightly): `mise run fuzz:build` builds them all, `mise run fuzz:run <target>
[seconds]` runs one (10 s by default), and `mise run fuzz:all [seconds]` runs every target two
at a time and fails if any crashes. Seeds are in `fuzz/seeds/<target>/` (written for the purpose,
never third-party data). **The corpus** (only inputs libFuzzer derived from the seeds) is
committed as one deterministic archive, `fuzz/corpus.tar.zst` (about 1.5 MB, some 27,000 inputs):
the tasks unpack it into `fuzz/corpus/<target>/` when that is missing, and runs grow it there
(delete `fuzz/corpus` to start again from the archive). `mise run fuzz:corpus:pack` packs it again,
the same bytes for the same corpus. **In CI** (ci.yml's `fuzz` job, required through `ci`) a
change that can reach a target (`scripts/ci-scope.sh`: a protocol crate its own target and
`config`, a shared crate the targets of the crates using it, core, the plugin API, `fuzz/`, the
lockfiles or the pins every target) runs `mise run fuzz:check`: every target replays the
committed corpus and seeds, adding no input, so a crash there is a regression; then the targets
reached are fuzzed for 60 s each, two at a time, within a budget of 600 target-seconds (at
least 10 s each). The corpus grows only by hand: a long run on a test machine, or `gh workflow run
fuzz.yml --ref <branch> -f seconds=<n>` (`fuzz:all`), which uploads its repacked corpus as the
`fuzz-corpus` artifact when it differs, with the command that takes it in the run's summary. A
maintainer commits a new archive only now and then: when coverage has grown a lot (a long run, a
new target) or a run found a crash. Each refresh adds about 1.5 MB to
the history. **A crash** is written to `fuzz/artifacts/<target>/`, and libFuzzer
prints the panic. Replay it with `target/x86_64-unknown-linux-gnu/release/<target> <file>`, fix
it, and add the input as a unit test in the crate it broke, seen to fail first. On the
development machine run a target for a few seconds at most, to see that it works. The build is
large (several GB in `target/x86_64-unknown-linux-gnu`), so `cargo clean` afterwards. Longer
runs (10 to 30 minutes per target) go on a test machine. A crash in CI or in `fuzz.yml` fails
the run and uploads the inputs as the `fuzz-artifacts` artifact. A protocol plugin gets a target as `fuzz_targets/proto_<name>.rs`,
with the hosts its configuration may send requests to; a new parser of untrusted input gets one
too.
The binary crate's in-process tests are one test binary, `crates/cachedaddy/tests/it/` (linking
one binary per file dominated the test job): a new file there is a module with a `mod` line in its
`main.rs`, gated by its own `#![cfg(...)]` on the features it needs; `--test it <module>::` runs one.
Warnings fail the gate. Every new test is seen to fail first (break the behaviour on a
throwaway `<branch>-failfirst` branch, watch it fail, delete the branch).

Line endings are LF everywhere, enforced by `.gitattributes`.

## Performance

cachedaddy must be fast: a cache that slows its clients is a bug. These are requirements, not aspirations,
for any change that touches the serve, fetch or store paths:

1. **Lean hits.** Verify once at write; on the hit path nothing re-hashes or re-verifies, and nothing
   allocates, locks, counts or logs per chunk (per response only). Use zero-copy paths (`sendfile`, kernel
   TLS) where the platform has them. Warm hits are compared per CPU-second with nginx as a caching proxy
   (warm HITs, an access line per request) by `tests/load/ab.sh` on the reference setup
   (tests/load/README.md); the results are published in the README's chart and the docs' *Performance*
   page.
2. **Under CI-shaped load on 4 vCPU:** at 60 concurrent jobs the median job stays within 1.2× of its time
   alone, the process stays under 70% CPU, throughput still rises past 60, nothing fails, and p99 latency for
   small files stays under 50 ms (`tests/load/ci-load.sh`).
3. **Writes at line rate.** Cold fills and uploads hash once while streaming and keep up with the link.
4. **No regressions.** The hit- and write-path instruction-count benchmarks run on every PR and fail on a
   regression: CI's `insn` job counts a warm 10 KiB and 4 MiB hit and a cold 1 MiB fill under Cachegrind,
   for the PR and for its base built in the same job, and fails when a count rises more than 2%
   (`mise run bench:insn [<base>]` on a build machine; `crates/cachedaddy-bench`). An intended rise is
   explained in the PR and labelled `insn-regression-accepted`. The load run passes before every release.
5. **Numbers, not adjectives.** A performance-relevant PR states before/after throughput per core and shows
   the profile it was based on.

## Changes

- Branch from the latest `origin/main`, open a PR, merge with a merge commit only when CI is
  green. Never push to `main`; never `--no-verify`.
- Greenfield: no compatibility shims or deprecation windows until the first release.
- No model identifiers in code, docs or PR text; a commit's `Co-Authored-By` trailer is the one place an
  assistant's name appears.
- Docs and examples describe the general case. Never use a particular deployment's names, hosts, numbers or
  history ("the platform's …", "an earlier cache's name") in code, defaults, docs, examples, tests or commits; use
  `example.org`-style names and general guidance. Deployment specifics live in that deployment's own repository.
- A change in behaviour updates the docs' pages on it in the same PR: the concept page in
  `docs/src/content/docs/concepts`, the ecosystem's page in `ecosystems/`, the key in
  `reference/configuration`, a metric in `reference/metrics`, a flag in `reference/cli` (the admin API's
  reference is generated from its OpenAPI golden file), and the README where it describes the behaviour.
