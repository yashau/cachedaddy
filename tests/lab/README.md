# The test lab

The end-to-end and load tests ([tests/README.md](../README.md)) run on a few Linux hosts that
nothing else depends on, never on a development machine. [lab.sh](lab.sh) sets them up over SSH
from a checkout of this repository, with every tool at a pinned version, so anyone with the
repository and a few virtual machines or cloud instances can run every test we run.

## Roles

| Role | Runs | Installs |
|---|---|---|
| server | cachedaddy (each test's own systemd unit), origins and the nginx comparison | nginx (stopped; tests start their own), perf, the PostgreSQL client, inferno (flame graphs) |
| client | the clients and the load | podman, Maven, a JDK, nginx (for origins), and [client/mise.toml](client/mise.toml): Node.js, Python, pnpm, uv, ORAS, crane |
| backends | PostgreSQL and the S3 store, for the tests of those stores | [backends/mise.toml](backends/mise.toml): PostgreSQL and RustFS, the releases CI tests against, as systemd services |
| build | builds cachedaddy (the server, unless named) | the C toolchain the crates' build scripts use, sccache as a service, the repository's own mise tools (Rust) |

One host may hold several roles; the load tests want the client(s) apart from the server, so the
server's CPU is the server's alone.

## What a lab host needs

- Ubuntu 26.04 LTS on x86-64 (another recent Debian-family release may work; this is the one
  tested). Any hypervisor or cloud; the CPU model must pass the host's AES-NI and PCLMULQDQ (and
  VAES/VPCLMULQDQ where the hardware has them) through, or TLS numbers mean nothing
  ([tests/load/README.md](../load/README.md#cpu-features)). `lab.sh check` prints them.
- A user with SSH key access and passwordless sudo (a cloud image's default user, or one made by
  cloud-init).
- Internet access (packages, releases, and the real upstreams the end-to-end tests use). No
  particular mirror, registry or proxy: the scripts use the public sources. Behind a proxy or
  mirror, set the usual variables (`https_proxy`, `MISE_URL_REPLACEMENTS`) on the hosts.
- Addresses the hosts reach each other at, IPv4 or IPv6.
- Sizes we use:

  | Role | vCPUs | Memory | Disk |
  |---|---|---|---|
  | server (and build) | 8 | 16 GB | 100 GB |
  | client | 8 | 16 GB | 60 GB |
  | backends | 4 | 8 GB | 60 GB |

  The load tests pin cachedaddy to 4 of the server's CPUs (`LOAD_CPUS`), the size the
  performance targets are set for; the rest is for nginx, the build and the samplers.

## Running

```sh
cp tests/lab/lab.env.example tests/lab/lab.env   # name your hosts (ignored by git)
tests/lab/lab.sh all                              # every step below, in order
eval "$(tests/lab/lab.sh env)"                    # E2E_SERVER, E2E_CLIENT, ... for the tests
```

`lab.sh` with no arguments lists the steps: `check`, `base`, `server`, `build`, `client`,
`secrets`, `backends`, `connect`, `source`, `cachedaddy`, `tools`, `env`. Each is idempotent and
can be run alone, for example `lab.sh source cachedaddy` after a new commit. `source` sends a
commit (`LAB_REF`, default `HEAD`; never uncommitted changes) as an archive, so the hosts need no
access to the repository; the build writes `~/cachedaddy/COMMIT` beside the binaries, and every
load run records it.

From bare Ubuntu cloud images on 8-vCPU hosts, `lab.sh all` took about 13 minutes: 6 to 7 for the
base packages and cloud-init, 4 for the first release and profiling builds (see
[tests/README.md](../README.md#reproduction)).

## Secrets

`secrets` makes the lab's credentials on the machine running `lab.sh` (`LAB_STATE`, default
`~/.local/state/cachedaddy-lab`, mode 0700): the PostgreSQL password, the S3 keys and a test CA
whose certificate PostgreSQL serves (the clients check it, `verify-full`, as
`LAB_BACKENDS_NAME`). They reach the hosts on SSH's standard input, never on a command line, and
land in root-only files (`/etc/rustfs`, PostgreSQL's data directory) and, for the tests, in
`/etc/cachedaddy-test/secrets.env` (mode 0600) and `/etc/cachedaddy-test/pg-ca.pem` on the server,
the files the end-to-end scripts read by default. Nothing secret is in this repository; delete
`LAB_STATE` and run `secrets backends connect` to start again with new ones.

## Pinned versions

| Tool | Version | Pinned in |
|---|---|---|
| mise | 2026.11.14 (= CI's) | [versions.sh](versions.sh), SHA-256 checked |
| Rust, and every gate tool | as the repository's [mise.toml](../../mise.toml) | its `mise.lock` |
| sccache | 0.19.0 | [versions.sh](versions.sh), SHA-256 checked |
| inferno | 0.12.7 | [versions.sh](versions.sh), built with its lockfile |
| PostgreSQL | 18.7.0 | [backends/mise.toml](backends/mise.toml) and its lock (= CI's) |
| RustFS | 1.0.6 | [backends/mise.toml](backends/mise.toml) and its lock (= CI's) |
| Node.js, Python, pnpm, uv, ORAS, crane | 26.13.1, 3.15.1, 12.25.0, 0.13.11, 1.4.0, 0.22.0 | [client/mise.toml](client/mise.toml) and its lock |
| nginx, perf, podman, Maven, curl, OpenSSL | Ubuntu 26.04's archive | the run's `meta.json` records them |

The OS packages come from Ubuntu's archive and its security updates, so they move within the
release; each load run records the versions it used. Run `mise lock` in `client/` or `backends/`
after changing a pin there (with no mirror settings in the environment: the lock records URLs).

## Not here

Making the machines themselves (a hypervisor's or cloud's API) is left to you: any way of getting
hosts as above will do. Optional pieces some end-to-end scripts use (Pebble with BIND or unbound
for ACME's DNS-01, a single-stack IPv6 k3s, NAT64) are not set up by `lab.sh` yet; the scripts
that need them say what they expect.
