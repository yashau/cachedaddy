# The test lab

The end-to-end and load tests ([tests/README.md](../README.md)) run on a few Linux hosts that
nothing else depends on, never on a development machine. [lab.sh](lab.sh) sets them up over SSH
from a checkout of this repository, with every tool at a pinned version, so anyone with the
repository and a few virtual machines or cloud instances can run every test we run.

## Roles

| Role | Runs | Installs |
|---|---|---|
| server | cachedaddy (each test's own systemd unit), origins and the nginx comparison | nginx (stopped; tests start their own), perf, the PostgreSQL client, inferno (flame graphs) |
| replicas (optional, `LAB_REPLICAS`) | more servers, for replicas on separate hosts ([tests/e2e/replicas-hosts.sh](../e2e/replicas-hosts.sh), [tests/load/ci-load.sh](../load/ci-load.sh)'s replica mode) | as the server; `cachedaddy` copies the build host's binaries to each, and `connect` gives each the PostgreSQL client's certificate and checks it reaches PostgreSQL and S3 |
| client | the clients and the load | podman, Docker (the Actions runner's container jobs), Maven, a JDK, nginx with its stream module (for origins, and the balancer in front of replicas), and [client/mise.toml](client/mise.toml): Node.js, Python, pnpm, uv, ORAS, crane |
| clients (optional, `LAB_CLIENTS`) | more clients, for a load one client cannot drive ([tests/load/ci-load.sh](../load/ci-load.sh): `lab.sh env` prints them as `LOAD_CLIENTS`) | as the client, and the backends' access |
| backends | PostgreSQL and the S3 store, for the tests of those stores | [backends/mise.toml](backends/mise.toml): PostgreSQL and RustFS, the releases CI tests against, as systemd services; with `LAB_RUSTFS_TRASH_MINUTES`, a timer emptying RustFS's trash (RustFS 1.0.6 keeps a deleted object's bytes there for long, which a load that writes and evicts tens of GB fills a disk with) |
| build | builds cachedaddy (the server, unless named) | the C toolchain the crates' build scripts use, sccache as a service, the repository's own mise tools (Rust) |
| acme (optional, on the backends host) | an ACME CA with DNS-01, for [tests/e2e/acme.sh](../e2e/acme.sh) | [roles/acme.sh](roles/acme.sh): BIND 9 authoritative for `LAB_ACME_ZONE` (default `example.test`; `cache.<zone>` and `*.cache.<zone>` point at the server), whose `_acme-challenge.cache` is a CNAME into the zone `acme.<zone>`, which takes RFC 2136 updates of TXT records signed with the TSIG key `lab-acme` and nothing else; unbound on port 5300 resolving through BIND; Pebble ([acme/mise.toml](acme/mise.toml)) as the service `lab-pebble` on ports 14000 (ACME) and 15000 (its roots), over TLS with the backends host's lab certificate, validating through unbound and issuing certificates that last `LAB_ACME_VALIDITY` seconds (default 300, so renewals come within a test) |
| ipv6 (optional, on the backends host) | what [tests/e2e/ipv6.sh](../e2e/ipv6.sh)'s `nat64` and `k3s` steps use | tayga (its own service off: the test runs it with its own configuration); in `~/ipv6-e2e`, the k3s installer of the release [versions.sh](versions.sh) pins (SHA-256 checked), the release binary, and an image of it (the binary in the [Dockerfile](../../Dockerfile)'s runtime stage of `LAB_REF`, built with podman on the client) as an OCI archive for k3s to import |

One host may hold several roles; the load tests want the client(s) apart from the server, so the
server's CPU is the server's alone. The backends host's PostgreSQL reads every file in its data
directory's `conf.d/`: the lab's settings are `conf.d/00-lab.conf`, and a test that changes a
setting for its run (ipv6.sh's listen addresses) adds a file of its own there and removes it after.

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

The optional roles are not in `all`; run them after it for the scripts that need them:

```sh
tests/lab/lab.sh acme ipv6     # then acme.sh and ipv6.sh read their hosts from `lab.sh env`
```

`ipv6` copies the build host's release binary, so run it again after `cachedaddy` to test a new
commit.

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
the files the end-to-end scripts read by default. The ACME role's TSIG secret is made there too
(`LAB_ACME_TSIG_SECRET`); `acme` puts it in BIND's key file (root and BIND only) and, for
cachedaddy's `rfc2136` provider, in `/etc/cachedaddy-test/acme-tsig.secret` (mode 0600) on the
server, beside the lab CA as `/etc/cachedaddy-test/lab-ca.pem` (Pebble's TLS certificate is signed
by it). Nothing secret is in this repository; delete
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
| Node.js, Python, pnpm, uv, ORAS, crane | 26.13.1, 3.15.2, 12.25.0, 0.13.13, 1.4.0, 0.22.0 | [client/mise.toml](client/mise.toml) and its lock |
| The scripts' own Python, and the uv that runs it | as the repository's [tests/e2e/.python-version](../e2e/.python-version) and [mise.toml](../../mise.toml) | uv's checksums and `mise.lock`, fetched on a host's first run ([tests/e2e/README.md](../e2e/README.md#python-helpers)) |
| Pebble | 2.10.3 | [acme/mise.toml](acme/mise.toml) and its lock (= CI's `test:acme`) |
| k3s | v1.34.13+k3s1 | [versions.sh](versions.sh), the installer by SHA-256 (it checks the binary against the release's checksums) |
| nginx, perf, podman, Docker, Maven, curl, OpenSSL, BIND 9, unbound, tayga | Ubuntu 26.04's archive | the run's `meta.json` records them (the roles print BIND's and unbound's) |

The OS packages come from Ubuntu's archive and its security updates, so they move within the
release; each load run records the versions it used. Run `mise lock` in `client/`, `backends/` or
`acme/` after changing a pin there (with no mirror settings in the environment: the lock records
URLs).

## Not here

Making the machines themselves (a hypervisor's or cloud's API) is left to you: any way of getting
hosts as above will do.
