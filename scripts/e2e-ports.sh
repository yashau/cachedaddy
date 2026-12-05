#!/usr/bin/env bash
# The e2e port gate (`mise run lint:e2e-ports`): no two end-to-end scripts (tests/e2e/*.sh) may
# default to the same port, so each runs on the shared test server beside the others with no
# variable set. A port is any default of a variable whose name holds PORT or ADMIN, written
# `${E2E_<NAME>:-<port>}` or `${E2E_<NAME>:-<address>:<port>}`.
#
#   scripts/e2e-ports.sh
#
# Scripts that drive one unit (the same default `E2E_UNIT`) share its ports on purpose and count
# as one. A clash that predates this check is listed in tests/e2e/ports-allowlist as
# `<port> <script>...`, the scripts allowed to share it; the list only shrinks: an entry that no
# longer clashes, or a script it does not name, fails too. lib.sh is sourced by the others, not a
# test of its own.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)/tests/e2e"
ALLOW=ports-allowlist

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

sort -u -k1,1n -k2,2 -k3,3 <(defaults) | awk -v allow="$ALLOW" '
  BEGIN {
    while ((getline line < allow) > 0) {
      if (line ~ /^[[:space:]]*(#|$)/) continue
      n = split(line, f, /[[:space:]]+/)
      allowed[f[1]] = 1
      for (i = 2; i <= n; i++) ok[f[1], f[i]] = 1
    }
  }
  {
    port = $1; group = $2
    if (!((port, group) in seen)) { seen[port, group] = 1; groups[port]++ }
    users[port] = users[port] " " $3 " (" $4 ")"
    scripts[port, $3] = 1
  }
  END {
    for (port in groups) {
      if (groups[port] < 2) continue
      if (!(port in allowed)) {
        printf "lint:e2e-ports: port %s is the default of more than one script:%s. Give one of them a free port\n", port, users[port]
        bad = 1
        continue
      }
      for (key in scripts) {
        split(key, k, SUBSEP)
        if (k[1] == port && !((port, k[2]) in ok)) {
          printf "lint:e2e-ports: %s defaults to port %s, which %s allows only to others. Give it a free port\n", k[2], port, allow
          bad = 1
        }
      }
    }
    for (port in allowed) {
      if (groups[port] < 2) {
        printf "lint:e2e-ports: %s lists port %s, which no longer clashes: remove the line\n", allow, port
        bad = 1
      }
    }
    exit bad
  }'
