#!/usr/bin/env bash
# The fuzz check CI runs on a change that can reach a fuzz target (ci.yml's `fuzz` job; AGENTS.md,
# Fuzzing). Run it as `mise run fuzz:check`, after `mise run fuzz:build`: the task unpacks the
# committed corpus (fuzz/corpus.tar.zst) into fuzz/corpus first.
#
#   1. Replay: every target runs over its committed corpus and its seeds once, adding no input
#      (`-runs=0`). An input that crashes now is a regression.
#   2. Fuzz: the targets named run for a short while each, two at a time as `fuzz:all` does: 60 s
#      each, or less when there are many, within a budget of 600 target-seconds and never under
#      10 s (all 36 targets get 16 s each, about five minutes). New inputs go into fuzz/corpus,
#      which CI throws away; growing the committed corpus is a long run by hand.
#
#   scripts/fuzz-check.sh all|<target>...
#
# The limits are fuzz:run's: an allocation over 512 MiB, 2 GiB resident or an input over 10 s is
# a crash. A crash is written to fuzz/artifacts/<target>/, its log's end is printed, and the
# script fails naming it.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: scripts/fuzz-check.sh all|<target>..." >&2
  exit 2
fi
bin=target/x86_64-unknown-linux-gnu/release
known=$(sed -n 's/^name = "\(.*\)"$/\1/p' fuzz/Cargo.toml | grep -v '^cachedaddy-fuzz$')
if [ "$*" = all ]; then
  fuzz=$known
else
  fuzz=""
  for target in "$@"; do
    if ! grep -qx -- "$target" <<< "$known"; then
      echo "fuzz-check: no fuzz target named $target" >&2
      exit 2
    fi
    fuzz="$fuzz $target"
  done
fi
count=$(wc -w <<< "$fuzz")
seconds=$(( 600 / count ))
[ "$seconds" -le 60 ] || seconds=60
[ "$seconds" -ge 10 ] || seconds=10

logs=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/var/tmp}}/fuzz-check.XXXXXX")
trap 'rm -r -- "$logs"' EXIT
for target in $known; do mkdir -p "fuzz/corpus/$target" "fuzz/artifacts/$target"; done

# `run <phase> <jobs> "<targets>" <libFuzzer arguments>...` runs each target, <jobs> at a time,
# and reports each: its last coverage line, and the end of its log when it crashed. Fails if any
# crashed.
run() {
  local phase=$1 jobs=$2 targets=$3 failed="" target status summary
  shift 3
  printf '%s\n' $targets | xargs -P "$jobs" -I '{}' sh -c '
    logs=$1; shift
    seeds=""; [ -d "fuzz/seeds/{}" ] && seeds="fuzz/seeds/{}"
    "$0/{}" "fuzz/corpus/{}" $seeds -malloc_limit_mb=512 -rss_limit_mb=2048 -timeout=10 \
      -max_len=65536 -artifact_prefix="fuzz/artifacts/{}/" -print_final_stats=1 "$@" \
      > "$logs/{}.log" 2>&1 && echo ok > "$logs/{}.status" || echo crashed > "$logs/{}.status"
  ' "$bin" "$logs" "$@"
  for target in $targets; do
    status=$(cat "$logs/$target.status")
    # The last coverage line libFuzzer printed: `#N DONE cov: C ft: F corp: K/S ...`.
    summary=$(grep -E '^#[0-9]+[[:space:]]+(DONE|pulse|NEW|REDUCE|INITED)' "$logs/$target.log" | tail -n 1 || true)
    echo "$phase $target: $status: $summary"
    if [ "$status" != ok ]; then
      failed="$failed $target"
      echo "::group::$target log (the end)"; tail -n 60 "$logs/$target.log"; echo "::endgroup::"
    fi
  done
  if [ -n "$failed" ]; then
    echo "fuzz-check: $phase crashed:$failed (inputs in fuzz/artifacts/)" >&2
    return 1
  fi
}

# Every target over its committed inputs, as many at a time as there are processors: each takes
# seconds.
start=$(date +%s)
run replay "$(nproc)" "$known" -runs=0
echo "replay: $(wc -w <<< "$known") targets in $(( $(date +%s) - start )) s"

start=$(date +%s)
run fuzz 2 "$fuzz" -max_total_time="$seconds"
echo "fuzz: $count targets at $seconds s each in $(( $(date +%s) - start )) s"
