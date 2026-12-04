#!/usr/bin/env bash
# The instruction-count benchmarks of the hit and write paths (AGENTS.md, Performance, target 4):
# crates/cachedaddy-bench/benches/insn.rs under Cachegrind, which counts every instruction the
# process executes in every thread on a simulated CPU: the same count on a busy machine as on an
# idle one, and with no performance counters needed (GitHub's hosted runners have none).
#
#   insn-bench.sh run [<base>]       build the bench (release) and count; with a base commit, build
#                                    and count it too, in a worktree, and compare. Exits 1 when a
#                                    count rose more than INSN_THRESHOLD percent (default 2)
#   insn-bench.sh measure <bin> <out.tsv>   count one built bench binary
#   insn-bench.sh compare <base.tsv> <head.tsv>   the table, and the exit status, of run
#   insn-bench.sh affects <base>     relevant=true when a file changed since <base> is in a crate
#                                    the bench links, a lockfile, the toolchain pin or this job
#
# Each scenario runs twice in a process of its own, with two iteration counts; the difference is
# the instructions of the extra iterations alone (setup is the same in both, and a counted run
# exits without its teardown), and divided by their number it is the count per iteration. The table goes to stdout and, in GitHub
# Actions, to the job's summary. Files go under INSN_OUT (default target/insn). INSN_RUNS (default
# 1) repeats each count, for measuring the noise: the table then shows the lowest and the highest.
# The base is built with the same toolchain as the head (the one this script runs with), so a
# change of the pin itself shows no difference here.
set -euo pipefail

OUT=${INSN_OUT:-target/insn}
THRESHOLD=${INSN_THRESHOLD:-2}
RUNS=${INSN_RUNS:-1}
# <scenario> <iterations of the short run> <of the long run>: the runs differ by 4e7 to 6e8
# instructions. A setup's count still varies a little with the kernel's timing (how many
# readiness events a fill of the entry takes), tens of thousands of instructions in the large
# hit's, so its long run is a thousand iterations longer too: a hit is cheap beside its setup
# (ten runs of each on a shared build VM: docs/design.md, Testing). The short run's iterations
# also warm what the first ones fill (the hot index, the pools).
PLAN="hit-small 20 1020
hit-fields 20 1020
hit-large 10 1010
fill 2 12"

die() { echo "insn-bench: $*" >&2; exit 2; }

# Builds the bench in source tree <dir> into <binary>, in this tree's target directory.
build() { # <dir> <binary>
  local dir=$1 binary=$2 target exe
  target=$(pwd)/target
  (cd "$dir" && CARGO_TARGET_DIR=$target cargo bench --locked -p cachedaddy-bench --bench insn \
    --no-run --message-format=json-render-diagnostics) > "$OUT/build.json"
  exe=$(sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' "$OUT/build.json" | tail -n 1)
  [ -n "$exe" ] || die "the build named no executable"
  cp -- "$exe" "$binary"
}

# The instructions of one run of <binary> <scenario> <iterations>, every thread's, then those of
# them in SHA-256's functions (by name, in Cachegrind's per-function counts).
count() { # <binary> <scenario> <iterations>
  local out=$OUT/cachegrind.out log=$OUT/cachegrind.log scratch=$OUT/scratch
  # The stores' scratch directory, on the disk OUT is on (the bench refuses a tmpfs); a run
  # exits without its teardown, so this deletes what it left.
  mkdir -p "$scratch"
  # The C library's allocator, with a thread cache that keeps up to 65,535 freed blocks of each
  # small size (the default keeps 7) for the thread that freed them. Past seven, a block went
  # back to the arena and the next allocation of its size searched the arena's bins, whose
  # contents depend on how the process's threads (the log writer, the redb writer, the blocking
  # pool) happened to interleave their allocations and frees: tens of thousands of instructions
  # more or less in a run, for the same code. Kept in the cache, an allocation is the cache's few
  # instructions whatever the threads did. (A tunable since glibc 2.26, its bound since 2.30.)
  if ! GLIBC_TUNABLES=glibc.malloc.tcache_count=65535 INSN_SCRATCH=$scratch valgrind --tool=cachegrind --cache-sim=no --cachegrind-out-file="$out" \
      --log-file="$log" "$1" "$2" "$3" > /dev/null; then
    cat -- "$log" >&2
    die "$2 x $3 failed under Cachegrind"
  fi
  rm -r -- "$scratch"
  awk '/^fn=/ { sha = /sha2::sha256/ } /^[0-9]/ && sha { n += $2 } /^summary:/ { total = $2 }
    END { if (total == "") exit 1; printf "%d %d\n", total, n }' "$out" \
    || die "no summary in $out"
}

# Lines of <scenario> <lowest> <highest> per iteration into <out.tsv>; a scenario that hashes
# (the fill) has a second line without SHA-256, whose software code under Cachegrind (which has
# no SHA instructions) is most of a fill's count and would hide a rise in the rest of the path.
# A scenario the binary does not have (one a pull request adds, counted in its base) is left out:
# the table then shows it for the head alone.
measure() { # <binary> <out.tsv>
  local binary=$1 tsv=$2 scenario short long run a b per rest low high rlow rhigh known
  : > "$tsv"
  # The bench names its scenarios in its usage line, which any argument it does not take prints.
  known=$("$binary" scenarios 2>&1 | sed -n 's/.*scenarios: //p' || true)
  [ -n "$known" ] || die "$binary named no scenarios"
  while read -r scenario short long; do
    case ", $known, " in
      *", $scenario, "*) ;;
      *) echo "$scenario: not in $binary; left out" >&2; continue ;;
    esac
    low="" high="" rlow="" rhigh=""
    for run in $(seq "$RUNS"); do
      read -r -a a <<< "$(count "$binary" "$scenario" "$short")"
      read -r -a b <<< "$(count "$binary" "$scenario" "$long")"
      per=$(( (b[0] - a[0]) / (long - short) ))
      rest=$(( (b[0] - b[1] - a[0] + a[1]) / (long - short) ))
      echo "$scenario: run $run: ${a[0]} at $short, ${b[0]} at $long: $per per iteration, $rest beside SHA-256" >&2
      if [ -z "$low" ] || [ "$per" -lt "$low" ]; then low=$per; fi
      if [ -z "$high" ] || [ "$per" -gt "$high" ]; then high=$per; fi
      if [ -z "$rlow" ] || [ "$rest" -lt "$rlow" ]; then rlow=$rest; fi
      if [ -z "$rhigh" ] || [ "$rest" -gt "$rhigh" ]; then rhigh=$rest; fi
    done
    printf '%s\t%s\t%s\n' "$scenario" "$low" "$high" >> "$tsv"
    # Only where SHA-256 is more than a hundredth of the count (an iteration that hashes).
    if [ $(( (high - rhigh) * 100 )) -gt "$high" ]; then
      printf '%s\t%s\t%s\n' "$scenario beside SHA-256" "$rlow" "$rhigh" >> "$tsv"
    fi
  done <<< "$PLAN"
}

# The table of <head.tsv> alone, or against <base.tsv>; exits 1 if any count rose past the
# threshold. Ranges (INSN_RUNS > 1) compare the base's highest with the head's lowest.
compare() { # <base.tsv, or /dev/null for none> <head.tsv>
  awk -F '\t' -v threshold="$THRESHOLD" -v base="$1" '
    function group(n,    s) {
      s = sprintf("%d", n)
      while (s ~ /[0-9][0-9][0-9][0-9]/) sub(/[0-9][0-9][0-9]($|,)/, ",&", s)
      return s
    }
    function show(low, high) { return low == high ? group(low) : group(low) " to " group(high) }
    BEGIN {
      while ((getline line < base) > 0) {
        split(line, f, "\t"); base_low[f[1]] = f[2]; base_high[f[1]] = f[3]
      }
    }
    {
      name = $1; low = $2; high = $3
      if (!(name in base_low)) {
        rows = rows sprintf("| %s | | %s | |\n", name, show(low, high))
        next
      }
      change = (low - base_high[name]) * 100 / base_high[name]
      mark = ""
      if (change > threshold) { mark = " **regression**"; failed = failed " " name }
      rows = rows sprintf("| %s | %s | %s | %+.2f%%%s |\n", name, show(base_low[name], base_high[name]), show(low, high), change, mark)
    }
    END {
      print "### Instructions per iteration (Cachegrind)\n"
      print "| scenario | base | head | change |"
      print "|---|---|---|---|"
      printf "%s", rows
      print ""
      if (failed != "") {
        printf "Over the %s%% threshold:%s.\n", threshold, failed
        exit 1
      }
      printf "Threshold: %s%% (a rise past it fails).\n", threshold
    }
  ' "$2"
}

summary() { # <text file>: also to the job summary in GitHub Actions
  cat -- "$1"
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then cat -- "$1" >> "$GITHUB_STEP_SUMMARY"; fi
}

case "${1:-}" in
run)
  base=${2:-}
  mkdir -p "$OUT"
  build . "$OUT/insn-head"
  measure "$OUT/insn-head" "$OUT/head.tsv"
  basetsv=/dev/null
  if [ -n "$base" ]; then
    if git cat-file -e "$base:crates/cachedaddy-bench/benches/insn.rs" 2> /dev/null; then
      src=$OUT/base-src
      if [ -e "$src" ]; then git worktree remove --force "$src"; fi
      git worktree add --detach "$src" "$base" > /dev/null
      build "$src" "$OUT/insn-base"
      git worktree remove --force "$src"
      measure "$OUT/insn-base" "$OUT/base.tsv"
      basetsv=$OUT/base.tsv
    else
      echo "The base ($base) has no bench to compare with." > "$OUT/note.md"
      summary "$OUT/note.md"
    fi
  fi
  status=0
  compare "$basetsv" "$OUT/head.tsv" > "$OUT/table.md" || status=$?
  summary "$OUT/table.md"
  exit "$status"
  ;;
measure)
  [ $# -eq 3 ] || die "usage: insn-bench.sh measure <binary> <out.tsv>"
  mkdir -p "$OUT"
  measure "$2" "$3"
  ;;
compare)
  [ $# -eq 3 ] || die "usage: insn-bench.sh compare <base.tsv> <head.tsv>"
  compare "$2" "$3"
  ;;
affects)
  [ $# -eq 2 ] || die "usage: insn-bench.sh affects <base>"
  if ! files=$(git diff --name-only --no-renames "$2" HEAD --); then
    echo "no base to compare with: measuring"
    echo "relevant=true"
    exit 0
  fi
  root=$(pwd)
  # The workspace crates the bench links (cargo tree prints their paths, and ` (*)` after one
  # already shown), relative to the root.
  crates=$(cargo tree --locked -p cachedaddy-bench -e normal,build --prefix none --format '{p}' \
    | sed -e 's| (\*)$||' | sed -n "s|.* ($root/\(.*\))\$|\1/|p" | sort -u)
  relevant=false
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    case "$file" in
      Cargo.toml | Cargo.lock | mise.lock | rust-toolchain.toml | scripts/insn-bench.sh | .github/workflows/ci.yml)
        echo "measuring for $file"; relevant=true ;;
      *)
        while IFS= read -r crate; do
          case "$file" in "$crate"*) echo "measuring for $file"; relevant=true ;; esac
        done <<< "$crates"
        ;;
    esac
  done <<< "$files"
  [ "$relevant" = true ] || echo "nothing the bench links changed: not measuring"
  echo "relevant=$relevant"
  ;;
*)
  die "usage: insn-bench.sh run [<base>] | measure <binary> <out.tsv> | compare <base.tsv> <head.tsv> | affects <base>"
  ;;
esac
