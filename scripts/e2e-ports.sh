#!/usr/bin/env bash
# The e2e port gate (`mise run lint:e2e-ports`): no two end-to-end scripts (tests/e2e/*.sh) may
# default to the same port, so each runs on the shared test server beside the others with no
# variable set. A port is any default of a variable whose name holds PORT or ADMIN, written
# `${E2E_<NAME>:-<port>}` or `${E2E_<NAME>:-<address>:<port>}`.
#
#   scripts/e2e-ports.sh
#
# Scripts that drive one unit (the same default `E2E_UNIT`) share its ports on purpose and count
# as one. There are no other exceptions. lib.sh is sourced by the others, not a test of its own.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)/tests/e2e"

# "<port> <group> <script> <variable>" per default; a group is the script's default unit.
defaults() {
  local script unit
  for script in *.sh; do
    [ "$script" = lib.sh ] && continue
    unit=$(sed -nE 's/^E2E_UNIT=\$\{[A-Z0-9_]+:-([^}]+)\}.*/\1/p' "$script" | head -1)
    { grep -oE '\$\{E2E_[A-Z0-9_]*(PORT|ADMIN)[A-Z0-9_]*:-[^}]*\}' "$script" || true; } |
      sed -nE 's/^\$\{([A-Z0-9_]+):-([^}]*:)?([0-9]+)\}$/\3 \1/p' |
      while read -r port variable; do
        printf '%s %s %s %s\n' "$port" "${unit:-$script}" "$script" "$variable"
      done
  done
}

sort -u -k1,1n -k2,2 -k3,3 <(defaults) | awk '
  {
    port = $1; group = $2
    if (!((port, group) in seen)) { seen[port, group] = 1; groups[port]++ }
    users[port] = users[port] " " $3 " (" $4 ")"
  }
  END {
    for (port in groups) {
      if (groups[port] < 2) continue
      printf "lint:e2e-ports: port %s is the default of more than one script:%s. Give one of them a free port\n", port, users[port]
      bad = 1
    }
    exit bad
  }'
