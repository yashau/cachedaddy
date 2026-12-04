#!/usr/bin/env bash
# A CPU profile of a running cachedaddy unit under whatever load is on it: perf record of the
# unit's process (every thread, call stacks by frame pointer) for LOAD_PROFILE_SECONDS, then the
# hottest functions and, with inferno on the server (tests/lab's `tools` step), a flame graph.
#
# The binary should be the profiling build (tests/lab's `cachedaddy` step makes it:
# `cargo build --profile profiling` with frame pointers, the release code with line tables), so
# run the load script with E2E_BINARY=cachedaddy/target/profiling/cachedaddy. The release build
# profiles too, with shallower stacks.
#
# Usage: profile.sh <name> [command]
#   <name>     names the files: <name>.top (perf report, self time by library and symbol),
#              <name>.folded (collapsed stacks) and <name>.svg (the flame graph), in the run
#              directory
#   [command]  optional: a command run on the client while perf records (the load); without
#              it, start the load yourself first (another script's step, from another shell)
# E2E_UNIT names the unit (default cachedaddy), LOAD_PROFILE_SECONDS the length (default 15),
# LOAD_PROFILE_HZ the sampling rate (default 999). perf_event_paranoid must allow it or sudo is
# used (tests/lab's server role sets it to 1).
# Example, the warm-hit profile of big.sh:
#   E2E_BINARY=cachedaddy/target/profiling/cachedaddy ./big.sh setup fill
#   E2E_UNIT=cachedaddy-big ./profile.sh big-hit-16x \
#     'for i in $(seq 16); do curl -s -o /dev/null -H "Host: big.load.example.test" http://server.lab.example:18221/files/big-1.bin & done; wait'
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

name=${1:?usage: profile.sh <name> [command run on the client meanwhile]}
command=${2:-}
SECONDS_=${LOAD_PROFILE_SECONDS:-15}
HZ=${LOAD_PROFILE_HZ:-999}
case $name in *[!A-Za-z0-9._-]*) echo "name: letters, digits, . _ - only" >&2; exit 2 ;; esac

record_run "$@"
on_server "$E2E_UNIT" "$name" "$SECONDS_" "$HZ" <<'EOF' &
set -eu
pid=$(systemctl show -p MainPID --value "$1")
[ "$pid" != 0 ] || { echo "$1 is not running" >&2; exit 1; }
sudo=""; [ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo=sudo
mkdir -p ~/load-profile
$sudo perf record -F "$4" -g -p "$pid" -o ~/load-profile/"$2".data -- sleep "$3" >/dev/null 2>&1
EOF
recording=$!
if [ -n "$command" ]; then
  sleep 1
  on_client "$command" "$SECONDS_" <<<'timeout "$2" bash -c "$1" >/dev/null 2>&1 || true'
fi
wait "$recording"
on_server "$name" <<'EOF' >"$LOAD_RUN/$1.top"
cd ~/load-profile
sudo=""; [ -O "$1.data" ] || sudo=sudo
$sudo perf report -i "$1.data" --no-children -g none --sort dso,symbol --stdio 2>/dev/null | grep -E '^ +[0-9]' | head -40
EOF
on_server "$name" <<'EOF' >"$LOAD_RUN/$name.folded"
cd ~/load-profile
sudo=""; [ -O "$1.data" ] || sudo=sudo
collapse=$(command -v inferno-collapse-perf || echo "$HOME/.local/bin/inferno-collapse-perf")
if [ -x "$collapse" ]; then $sudo perf script -i "$1.data" 2>/dev/null | "$collapse"; fi
$sudo rm -f "$1.data"
EOF
graph=$(on_server <<<'command -v inferno-flamegraph || echo "$HOME/.local/bin/inferno-flamegraph"')
if [ -s "$LOAD_RUN/$name.folded" ]; then
  ssh -o BatchMode=yes "$E2E_SERVER" "$(printf '%q --title %q' "$graph" "$name")" <"$LOAD_RUN/$name.folded" >"$LOAD_RUN/$name.svg"
fi
log "profile $name: $(wc -l <"$LOAD_RUN/$name.folded") distinct stacks; top in $LOAD_RUN/$name.top$([ -s "$LOAD_RUN/$name.svg" ] && echo ", flame graph $name.svg")"
head -15 "$LOAD_RUN/$name.top"
