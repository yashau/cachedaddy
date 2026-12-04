# shellcheck shell=bash
# The lab's pinned versions: each tool installed outside mise, by exact version and SHA-256 (the
# release's published digest). Sourced by lab.sh and sent ahead of each role script. Tools that
# mise installs are pinned in the mise.toml files beside the roles (client/, backends/) and the
# repository's own mise.toml, with their checksums in the matching mise.lock.
# shellcheck disable=SC2034 # read by the role scripts

# The OS the lab is written for (other Debian-family releases may work; this is what is tested).
LAB_OS_ID=ubuntu
LAB_OS_VERSION=26.04

# mise, the same release as CI's PINNED_MISE_VERSION (.github/workflows/*.yml). The pin is the
# point: no nagging about newer releases.
export MISE_HIDE_UPDATE_WARNING=1 NEEDRESTART_SUSPEND=1
MISE_VERSION=2026.11.14
MISE_SHA256=42a3ff51c24b4315d679a07bbc598e299dda12fea0dfc0d6f90a543495834831

# sccache on the build host.
SCCACHE_VERSION=0.19.0
SCCACHE_SHA256=aa73c7270c997894038c0d8f0d297865f57569e1687883322bc431713d4bb9dd

# inferno (flame graphs from `perf script`), built from crates.io with its own lockfile by the
# repository's pinned Rust toolchain.
INFERNO_VERSION=0.12.7

# k3s for tests/e2e/ipv6.sh's k3s step (which reads K3S_VERSION from here): the installer script
# of that release's tag, by SHA-256; it fetches the release's binary and checks it against the
# release's own checksum file.
K3S_VERSION=v1.34.13+k3s1
K3S_INSTALL_SHA256=40b487f0d8ef4f5d1bf422e7bb6228cc7789c40ecc66c5ab067d396bbee9816e
