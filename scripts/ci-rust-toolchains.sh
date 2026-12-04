#!/usr/bin/env bash
# Leaves rustup with only the Rust toolchains mise.toml pins: removes the runner image's own (its
# `stable`). CI runs it after mise has installed the pins and before rust-cache works out its key.
#
# rust-cache's key hashes `rustc -vV` of every toolchain `rustup toolchain list` shows, and the
# image's stable is one of them. GitHub moves that stable with each Rust release: the ubuntu24
# image of 2026-11-22 had 1.100.0 (the pinned version, so it added nothing), the one of 2026-11-29
# has 1.100.1. On the new image every key changed and no cache was found: the gate ran cold
# (2026-12-04, 12 to 14 minutes instead of 7 to 9), as would the daily Miri and the weekly fuzz
# build. Without the image's toolchains the key depends on the pins alone.
#
#   scripts/ci-rust-toolchains.sh
set -euo pipefail

# The pinned versions, as mise names them (`1.100.0`, `nightly-2026-09-29`); rustup names each
# toolchain `<version>-<host>`.
pins=$(mise ls --current --json rust | jq -r '.[].version')
if [ -z "$pins" ]; then
  echo "ci-rust-toolchains: mise lists no pinned Rust toolchain; removing none" >&2
  exit 1
fi
for toolchain in $(rustup toolchain list --quiet); do
  keep=false
  for pin in $pins; do
    case "$toolchain" in "$pin"-*) keep=true ;; esac
  done
  if [ "$keep" = false ]; then
    echo "removing $toolchain, which mise.toml does not pin"
    rustup toolchain uninstall "$toolchain"
  fi
done
echo "Rust toolchains left:"
rustup toolchain list --quiet
