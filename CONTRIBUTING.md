# Contributing to cachedaddy

Thank you for helping. [AGENTS.md](AGENTS.md) holds the same rules for coding agents; where the two
disagree, AGENTS.md applies. Read the docs' [Concepts and design](docs/src/content/docs/concepts/overview.mdx)
pages before changing the architecture.

## Setting up

Every tool is pinned by [mise](https://mise.jdx.dev): exact versions in `mise.toml`, resolved with
checksums in `mise.lock`. The Rust toolchain is pinned in `mise.toml` and `rust-toolchain.toml`,
which move together. Install mise, then:

```sh
mise install
mise run ci       # the gate
```

Use only tools in `mise.toml`; a new one gets an exact version there and `mise lock`. On a small or
shared machine, limit build jobs (`CARGO_BUILD_JOBS`) and run one heavy build at a time. Line
endings are LF.

## The gate

`mise run ci` runs on every pull request, and every commit passes it. Warnings fail it. It runs
rustfmt (`fmt:check`), clippy over the workspace and over each feature set (`lint`,
`lint:features`), `cargo test`, the workflow linters (`lint:actions`, `lint:zizmor`, `lint:pinact`:
every action pinned to a commit SHA), `lint:lock` (`mise.lock` matches `mise.toml`), `lint:lock-hosts` (every
download URL in `mise.lock` is on an allowlist of official hosts, no mirror), the Kubernetes,
Dockerfile and OpenAPI linters (`lint:k8s`, `lint:docker`, `lint:openapi`), the file-size rule
(`lint:loc`) and `cargo audit` (an advisory that cannot be fixed yet is ignored in
`.cargo/audit.toml` with its reason and a date to revisit).

**In CI** the same tasks run as parallel jobs, one per group of the gate: `lint` (`mise run
ci:lint`: rustfmt and the linters, no build), `audit`, `clippy` (`mise run ci:clippy`), `test`
(`mise run test`) and `servers` (`mise run ci:servers`: the S3, PostgreSQL and ACME suites against
real servers, which run only in CI), beside `insn` (Performance, below). A failing job names what failed; run
its task locally to reproduce it. The check that must pass is the one named `ci`, which waits for
the others. A change to documentation alone skips the Rust jobs, and `ci` still reports.

**File size.** No `.rs` file may exceed 1000 lines (`wc -l`), with no exceptions. A change that
would take a file past it splits the file first: into modules by responsibility, each with a doc
comment saying what it owns (never `part2.rs`), as a pure move that keeps `cargo test -- --list`
identical.

## Tests

- **Every new test is seen to fail first:** break the behaviour on a throwaway
  `<branch>-failfirst` branch, watch the test fail, delete the branch. Say how it failed in the PR.
- Your development machine runs editing, git, the gate and small in-process tests. **Never run the
  server, Docker or any container, VMs, or integration, end-to-end, download or load tests there.**
  They run on disposable test machines set up by [tests/lab](tests/lab/README.md);
  [tests/README.md](tests/README.md) lists every level of test and how to run it.
- Every harness, rig, fake upstream and load script lives in `tests/e2e`, `tests/load` or
  `tests/lab`, generic and parameterised, with pinned versions and secrets made at run time.
  Scratch files stay out of the repository and out of a RAM-backed `/tmp`.
- **Miri** is not in the local gate: `mise run test:miri` runs the pure unit tests. CI runs it on
  every pull request and push to main that touches library code, the manifests or the toolchain
  pins (a required part of `ci`, as four parallel shards: `mise run test:miri <shard>` runs one),
  and `gh workflow run miri.yml --ref <branch>` runs it by hand. A test that cannot run under Miri gets
  `#[cfg_attr(miri, ignore = "why")]`.
- **Fuzzing:** every parser of untrusted input has a target in `fuzz/` (a protocol plugin as
  `fuzz_targets/proto_<name>.rs`). `mise run fuzz:run <target> [seconds]` runs one; locally, run a
  few seconds at most and `cargo clean` afterwards. Seeds are written for the purpose, never
  third-party data. CI's `fuzz` job replays every target's committed corpus and fuzzes the
  targets a change reaches briefly (`mise run fuzz:check`). A crash in `fuzz/artifacts/<target>/`
  becomes a unit test in the crate it broke, seen to fail first.

## Performance

A cache that slows its clients is a bug. For changes to the serve, fetch or store paths:

1. Nothing on the hit path re-hashes or re-verifies, or allocates, locks, counts or logs per
   chunk; use `sendfile` and kernel TLS where available. Warm hits are compared per CPU-second with
   nginx as a caching proxy (`tests/load/ab.sh` on its reference setup); the README's chart and
   the docs' *Performance* page publish the results.
2. Under CI-shaped load on 4 vCPUs, at 60 concurrent jobs: the median job within 1.2× of its time
   alone, the process under 70% CPU, throughput still rising past 60, nothing failing, small-file
   p99 under 50 ms (`tests/load/ci-load.sh`).
3. Cold fills and uploads hash once while streaming and keep up with the link.
4. CI's `insn` job counts a warm 10 KiB and 4 MiB hit and a cold 1 MiB fill under Cachegrind, for
   the PR and its base, and fails on a rise over 2% (`mise run bench:insn [<base>]`). An intended
   rise is explained and labelled `insn-regression-accepted`. The load run passes before every
   release.
5. A performance PR states throughput per core before and after, and shows the profile behind it.

## Releases

Releases use CalVer tags (`v2026.12.0`), which only the owner pushes. The release workflow builds,
checks and drafts each release. [RELEASING.md](RELEASING.md) has the steps, the version rules and
the dry run.

## Pull requests

- Branch from the latest `main` (from a fork if you cannot push) and open a PR. Never push to
  `main`; never `--no-verify`. PRs are merged with a merge commit, only when CI is green.
- No compatibility shims or deprecation windows until the first release.
- A change in behaviour updates the documentation's pages on it (in `docs/src/content/docs/`: the
  concept, the ecosystem, the configuration key, metric or flag in `reference/`) and the README, where it
  describes the behaviour, in the same PR. `mise run docs:dev` serves the site as you edit.
- Docs and examples describe the general case: never a particular deployment's names, hosts,
  numbers or history. Use `example.org`-style names.

## Licence

MIT ([LICENSE](LICENSE)). By contributing, you agree your contributions are licensed under it.
