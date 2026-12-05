#!/usr/bin/env bash
# Tests of scripts/fuzz-check.sh's crash report (`mise run test:fuzz-check`, part of the gate's
# ci:lint): from a crashed target's log, the panic (its `panicked at` line and the message after
# it) and the crashing input's path come before the log's end, which a long backtrace fills.
# Needs nothing but bash, grep, sed and a scratch directory.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/fuzz-check.sh"
scratch=$(mktemp -d "${TMPDIR:-/var/tmp}/fuzz-check-test.XXXXXX")
trap 'rm -r -- "$scratch"' EXIT
failures=0

fail() {
  echo "FAIL: $*"
  failures=$((failures + 1))
}

# A libFuzzer log as a Rust target's panic leaves it: the panic, a backtrace longer than the
# report's tail, libFuzzer's own report and the input it wrote.
panicked="thread '<unnamed>' panicked at fuzz/src/protocol.rs:120:13:"
message='upstream URL "https://elsewhere.example.org/x" names host "elsewhere.example.org", which the configuration does not'
input=fuzz/artifacts/proto_example/crash-0123456789abcdef0123456789abcdef01234567
{
  echo "INFO: Running with entropic power schedule (0xFF, 100)."
  echo "#53474	NEW    cov: 5466 ft: 16709 corp: 2173/724Kb lim: 932 exec/s: 5347 rss: 524Mb"
  echo "$panicked"
  echo "$message"
  echo "stack backtrace:"
  for frame in $(seq 0 80); do
    echo "  $frame: frame_$frame"
    echo "             at src/frame_$frame.rs:1:1"
  done
  echo "==4340== ERROR: libFuzzer: deadly signal"
  echo "SUMMARY: libFuzzer: deadly signal"
  echo "MS: 2 ChangeASCIIInt-CopyPart-; base unit: a381f165e2377448a0308967187efa2a673dfbd4"
  echo "artifact_prefix='fuzz/artifacts/proto_example/'; Test unit written to $input"
} > "$scratch/panic.log"

out=$("$script" --report proto_example "$scratch/panic.log")
# The line of `needle` in the report (fixed string), or 0.
line_of() { grep -n -m 1 -F -- "$1" <<< "$out" | cut -d: -f1 || true; }
group=$(line_of "::group::proto_example log (the end)")
[ -n "$group" ] || fail "the report has no folded log end"
[ "$(line_of "frame_80.rs")" -gt "${group:-0}" ] 2> /dev/null || fail "the log's end is not in the fold"
for needle in "$panicked" "$message" "input: $input"; do
  at=$(line_of "$needle")
  if [ -z "$at" ]; then
    fail "the report lacks: $needle"
  elif [ -n "$group" ] && [ "$at" -ge "$group" ]; then
    fail "the report has it only after the log's end: $needle"
  fi
done
[ "$(line_of "$message")" = "$(( $(line_of "$panicked") + 1 ))" ] \
  || fail "the message does not follow the panicked line"

# A timeout: no panic, an input written. The report says so instead of printing nothing.
{
  echo "==77== ERROR: libFuzzer: timeout after 10 seconds"
  echo "SUMMARY: libFuzzer: timeout"
  echo "artifact_prefix='fuzz/artifacts/proto_example/'; Test unit written to fuzz/artifacts/proto_example/timeout-ab"
} > "$scratch/timeout.log"
out=$("$script" --report proto_example "$scratch/timeout.log")
[ -n "$(line_of "(no panic in the log")" ] || fail "a timeout's report does not say it has no panic"
[ -n "$(line_of "input: fuzz/artifacts/proto_example/timeout-ab")" ] || fail "a timeout's input is not named"

# A log with neither (the target did not start).
echo "error while loading shared libraries" > "$scratch/start.log"
out=$("$script" --report proto_example "$scratch/start.log")
[ -n "$(line_of "input: (none written)")" ] || fail "a log without an input does not say so"

if "$script" --report proto_example > /dev/null 2>&1; then
  fail "--report without a log is accepted"
fi

if [ "$failures" -ne 0 ]; then
  echo "fuzz-check.test.sh: $failures failed"
  exit 1
fi
echo "fuzz-check.test.sh: ok"
