#!/usr/bin/env bash
# The release gate on shipped binaries: each must carry a readable embedded dependency list
# (cargo auditable) and no crate in it may have a known vulnerability (`mise run audit:bin`).
# The image workflow runs it on the binaries taken out of the image, the release workflow on the
# release binaries.
#
#   scripts/verify-auditable.sh <binary>...
#
# A binary without the list is worse than a failed check, because `cargo audit bin` still passes
# it: on a plain `cargo build` binary it guesses crates from panic messages, warns "was not built
# with 'cargo auditable', the report will be incomplete (101 dependencies recovered)" and exits
# 0, reading like a clean result. So the check is keyed on the line that attests the list was
# found, as `cargo audit bin` (0.23) prints it:
#
#   Found 'cargo auditable' data in .../cachedaddy (279 dependencies)
#
# and not on any count in brackets: the line above has one too, as does `cargo audit` on a
# Cargo.lock ("(N crate dependencies)"), and a check written against that wording never matches a
# binary. If cargo-audit changes the wording, this fails closed and the pattern moves with the pin.
# Ignores live in .cargo/audit.toml, each with its reason; vulnerabilities and warnings
# (unmaintained, unsound, yanked) both fail.
set -euo pipefail

# The binary links a few hundred crates; anything below this means the list was lost, not that
# the tree shrank.
min=${MIN_EMBEDDED_CRATES:-100}
[ "$#" -gt 0 ] || { echo "usage: $0 <binary>..." >&2; exit 2; }
failed=0
for bin in "$@"; do
  if [ ! -f "$bin" ]; then
    echo "::error::No binary at ${bin}."
    failed=1
    continue
  fi
  echo "::group::cargo audit bin ${bin}"
  status=0
  # `mise run` would otherwise install every tool in mise.toml first, though the task needs only
  # cargo-audit.
  out="$(MISE_TASK_RUN_AUTO_INSTALL=false mise run audit:bin "$bin" 2>&1)" || status=$?
  printf '%s\n' "$out"
  echo "::endgroup::"
  # Colour codes stripped first: with CARGO_TERM_COLOR=always, `Found` is coloured apart from the
  # rest of its line.
  count="$(
    printf '%s\n' "$out" \
      | sed 's/\x1b\[[0-9;]*m//g' \
      | sed -n "s/.*Found 'cargo auditable' data in .*(\([0-9][0-9]*\) dependencies).*/\1/p" \
      | head -n 1
  )"
  if [ -z "$count" ] || [ "$count" -lt "$min" ]; then
    echo "::error::${bin} carries no readable embedded dependency list (found '${count:-none}', need >= ${min}). Was it built with cargo auditable?"
    failed=1
    continue
  fi
  if [ "$status" -ne 0 ]; then
    echo "::error::cargo audit bin reported findings for ${bin} (exit ${status})."
    failed=1
    continue
  fi
  echo "${bin}: ${count} embedded crates, no known vulnerabilities"
done
[ "$failed" -eq 0 ]
