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
#   <name>     names the files: <name>.top (perf report, self time by thread, library and symbol),
#              <name>.folded (collapsed stacks) and <name>.svg (the flame graph), in the run
#              directory
#   [command]  optional: a command run on the client while perf records (the load); without
#              it, start the load yourself first (another script's step, from another shell)
# E2E_UNIT names the unit (default cachedaddy), LOAD_PROFILE_SECONDS the length (default 15),
# LOAD_PROFILE_HZ the sampling rate (default 999). perf_event_paranoid must allow it or sudo is
# used (tests/lab's server role sets it to 1).
# LOAD_PROFILE_CPUS (a perf CPU list, e.g. 0-3): record every process on those CPUs instead of the
# unit's, the kernel's work on them included (softirqs, other tasks), so two servers pinned to the
# same CPUs (tests/load/ab.sh's LOAD_AB_SERVER_CPUS) compare whole; E2E_UNIT then only says the
# unit must be running. A second load is then counted with perf stat over the same CPUs into
# <name>.stat: user and kernel cycles and instructions, system calls and context switches, to
# divide by the requests the load made (cycles and instructions need a PMU, which a VM may not
# offer). It needs the command (the load) and runs it twice.
# LOAD_PROFILE_EXPECT: frames (substrings of a function's name, space-separated) that must be in
# the profile, or the run fails: a guard that the path meant to be measured was the one taken.
# A plain-HTTP warm hit is served by the listener's own HTTP/1.1 path with sendfile, so its
# profile must have `h1::serve` and `sendfile`; without them the binary predates that path or
# the request took another one, and the profile says nothing about the hit path.
#   profile.sh --check <file.folded> <frame>...   checks a saved profile alone (no hosts)
# Example, the warm-hit profile of big.sh:
#   E2E_BINARY=cachedaddy/target/profiling/cachedaddy ./big.sh setup fill
#   LOAD_PROFILE_EXPECT="h1::serve sendfile" E2E_UNIT=cachedaddy-big ./profile.sh big-hit-16x \
#     'for i in $(seq 16); do curl -s -o /dev/null -H "Host: big.load.example.test" http://server.lab.example:18221/files/big-1.bin & done; wait'
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016

# Whether each frame given is in the folded stacks; prints a PASS or FAIL line per frame.
expect_frames() { # <file.folded> <frame>...
  local file=$1 frame n missing=0
  shift
  for frame in "$@"; do
    n=$(grep -cF -- "$frame" "$file" || true)
    if [ "$n" -gt 0 ]; then
      echo "PASS profile $(basename "$file" .folded): $n stacks with $frame"
    else
      echo "FAIL profile $(basename "$file" .folded): no stack has $frame: not the path meant to be measured (an older binary, or another path taken)"
      missing=1
    fi
  done
  return "$missing"
}
if [ "${1:-}" = --check ]; then
  [ $# -ge 3 ] || { echo "usage: profile.sh --check <file.folded> <frame>..." >&2; exit 2; }
  shift
  expect_frames "$@"
  exit
fi

# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

name=${1:?usage: profile.sh <name> [command run on the client meanwhile]}
command=${2:-}
SECONDS_=${LOAD_PROFILE_SECONDS:-15}
HZ=${LOAD_PROFILE_HZ:-999}
case $name in *[!A-Za-z0-9._-]*) echo "name: letters, digits, . _ - only" >&2; exit 2 ;; esac

record_run "$@"
CPUS=${LOAD_PROFILE_CPUS:-}
case $CPUS in *[!0-9,-]*) echo "LOAD_PROFILE_CPUS: a CPU list such as 0-3 or 0,2" >&2; exit 2 ;; esac
[ -z "$CPUS" ] || [ -n "$command" ] || { echo "LOAD_PROFILE_CPUS needs the command (the load)" >&2; exit 2; }
# Runs the load on the client while <what> (perf record or perf stat) runs on the server.
measure() { # <what>
  on_server "$E2E_UNIT" "$name" "$SECONDS_" "$HZ" "$CPUS" "$1" <<'EOF' &
set -eu
pid=$(systemctl show -p MainPID --value "$1")
[ "$pid" != 0 ] || { echo "$1 is not running" >&2; exit 1; }
sudo=""; [ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo=sudo
[ -z "$5" ] || sudo=sudo
mkdir -p ~/load-profile
if [ "$6" = stat ]; then
  $sudo perf stat -a -C "$5" -x, -o ~/load-profile/"$2".stat \
    -e cycles:u,cycles:k,instructions:u,instructions:k,raw_syscalls:sys_enter,context-switches \
    -- sleep "$3" >/dev/null 2>&1
elif [ -n "$5" ]; then
  $sudo perf record -F "$4" -g -a -C "$5" -o ~/load-profile/"$2".data -- sleep "$3" >/dev/null 2>&1
else
  $sudo perf record -F "$4" -g -p "$pid" -o ~/load-profile/"$2".data -- sleep "$3" >/dev/null 2>&1
fi
EOF
  local recording=$!
  if [ -n "$command" ]; then
    sleep 1
    on_client "$command" "$SECONDS_" <<<'timeout "$2" bash -c "$1" >/dev/null 2>&1 || true'
  fi
  wait "$recording"
}
measure record
if [ -n "$CPUS" ]; then
  measure stat
  on_server "$name" <<'EOF' >"$LOAD_RUN/$name.stat"
cd ~/load-profile
sudo=""; [ -O "$1.stat" ] || sudo=sudo
$sudo cat "$1.stat"; $sudo rm -f "$1.stat"
EOF
fi
on_server "$name" <<'EOF' >"$LOAD_RUN/$1.top"
cd ~/load-profile
sudo=""; [ -O "$1.data" ] || sudo=sudo
$sudo perf report -i "$1.data" --no-children -g none --sort comm,dso,symbol --stdio 2>/dev/null | grep -E '^ +[0-9]' | head -40 | sed -E 's/ +- +- *$//; s/ +$//'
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
if [ -n "${LOAD_PROFILE_EXPECT:-}" ]; then
  # shellcheck disable=SC2086 # the frames are space-separated on purpose
  ok=0; lines=$(expect_frames "$LOAD_RUN/$name.folded" $LOAD_PROFILE_EXPECT) || ok=$?
  printf '%s\n' "$lines" | tee -a "$E2E_OUT/checks.txt"
  [ "$ok" = 0 ] || exit 1
fi
