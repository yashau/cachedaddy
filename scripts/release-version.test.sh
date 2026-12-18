#!/usr/bin/env bash
# Tests of scripts/release-version.sh (`mise run test:release`, part of the gate's ci:lint): the
# next tag, the tag check and the version stamp, against fixed tags and a fixed month, and the
# remote's tags read through a stub `git`, also when it cannot be reached. Needs nothing but bash,
# awk and a scratch directory: no network.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/release-version.sh"
failures=0

# expect <status ok|fail> <expected output or ""> <tags> <month> <args...>
expect() {
  local want=$1 output=$2 tags=$3 month=$4 got status=0
  shift 4
  got=$(RELEASE_TAGS="$tags" RELEASE_MONTH="$month" "$script" "$@" 2>/dev/null) || status=$?
  if { [ "$want" = ok ] && [ "$status" -ne 0 ]; } || { [ "$want" = fail ] && [ "$status" -eq 0 ]; } \
    || { [ -n "$output" ] && [ "$got" != "$output" ]; }; then
    echo "FAIL: $* (tags '$tags', month $month): wanted $want '$output', got status $status '$got'"
    failures=$((failures + 1))
  fi
}

old="v2026.11.0 v2026.11.1 v2025.12.4"
# next: the first of a month, the one after the highest, and N past 9 compared as numbers.
expect ok v2026.12.0 "" 2026.12 next
expect ok v2026.12.0 "$old" 2026.12 next
expect ok v2026.11.2 "$old" 2026.11 next
expect ok v2026.11.11 "v2026.11.9 v2026.11.10 v2026.11.2" 2026.11 next
expect ok v2027.1.0 "$old v2026.12.3" 2027.1 next
# Tags that are not releases are ignored.
expect ok v2026.12.1 "v2026.12.0 v2026.12.x v2026.12.0-rc1 v1.2.3 other" 2026.12 next

# check: the next tag passes and prints its version, also once it is pushed (among the tags).
expect ok 2026.12.0 "$old" 2026.12 check v2026.12.0
expect ok 2026.11.2 "$old" 2026.11 check v2026.11.2
expect ok 2026.11.2 "$old v2026.11.2" 2026.11 check v2026.11.2
expect ok 2026.11.10 "v2026.11.9" 2026.11 check v2026.11.10
# A skipped or repeated number, another month or year, or a malformed tag fails.
expect fail "" "$old" 2026.11 check v2026.11.3
# A pushed tag passes only if it is the month's newest: the release of an older one fails.
expect ok 2026.11.1 "$old" 2026.11 check v2026.11.1
expect fail "" "$old" 2026.11 check v2026.11.0
# --new: the tag must not exist yet, so a version that is taken fails.
expect ok 2026.11.2 "$old" 2026.11 check --new v2026.11.2
expect fail "" "$old" 2026.11 check --new v2026.11.1
expect fail "" "$old" 2026.11 check --new v2026.11.3
expect fail "" "" 2026.12 check v2026.11.0
expect fail "" "" 2026.12 check v2027.12.0
expect fail "" "" 2026.12 check v2025.12.0
expect fail "" "" 2026.12 check v2026.12.1
expect fail "" "" 2026.2 check v2026.02.0
expect fail "" "" 2026.12 check v2026.13.0
expect fail "" "" 2026.12 check v2026.0.0
expect fail "" "" 2026.12 check v2026.12.00
expect fail "" "" 2026.12 check 2026.12.0
expect fail "" "" 2026.12 check v26.12.0
expect fail "" "" 2026.12 check v2026.12.0-rc1
expect fail "" "" 2026.12 check "v2026.12.0 "
expect fail "" "" 2026.12 check

scratch=$(mktemp -d "${TMPDIR:-/var/tmp}/release-version-test.XXXXXX")
trap 'rm -r -- "$scratch"' EXIT

# The remote's tags: RELEASE_TAGS unset, a stub `git` first on PATH stands for the remote. Its
# first $fail_first calls fail as git does without network; after that it lists $remote_tags.
# Every call is counted in $scratch/calls. No network is used.
mkdir "$scratch/bin"
cat > "$scratch/bin/git" <<'EOF'
#!/usr/bin/env bash
[ "$*" = "ls-remote --tags --refs origin v*" ] || { echo "stub git: unexpected: $*" >&2; exit 2; }
echo x >> "$STUB_DIR/calls"
if [ "$(wc -l < "$STUB_DIR/calls")" -le "$STUB_FAIL_FIRST" ]; then
  echo "fatal: unable to access 'https://example.org/repo.git/': Could not connect to server" >&2
  exit 128
fi
for tag in $STUB_TAGS; do printf '%040d\trefs/tags/%s\n' 0 "$tag"; done
EOF
chmod +x "$scratch/bin/git"

# remote <ok|fail> <expected stdout or ""> <stderr must hold, or ""> <calls> <fail_first>
#   <remote tags> <args...>
remote() {
  local want=$1 output=$2 needle=$3 calls=$4 fail_first=$5 remote_tags=$6 got err status=0 n
  shift 6
  : > "$scratch/calls"
  got=$(env -u RELEASE_TAGS PATH="$scratch/bin:$PATH" STUB_DIR="$scratch" \
    STUB_FAIL_FIRST="$fail_first" STUB_TAGS="$remote_tags" RELEASE_MONTH=2026.12 \
    RELEASE_RETRY_DELAY=0 "$script" "$@" 2> "$scratch/err") || status=$?
  err=$(cat "$scratch/err")
  n=$(wc -l < "$scratch/calls")
  if { [ "$want" = ok ] && [ "$status" -ne 0 ]; } || { [ "$want" = fail ] && [ "$status" -eq 0 ]; } \
    || [ "$got" != "$output" ] || { [ -n "$needle" ] && [[ $err != *"$needle"* ]]; } \
    || [ "$n" -ne "$calls" ]; then
    echo "FAIL: remote $* (remote tags '$remote_tags', first $fail_first calls fail): wanted" \
      "$want '$output' with '$needle' after $calls calls; got status $status '$got', $n calls," \
      "stderr: $err"
    failures=$((failures + 1))
  fi
}

taken="v2026.12.0 v2026.12.1 v2026.12.2 v2026.12.3 v2026.12.4 v2026.12.5 v2026.12.6 v2026.12.7 v2026.12.8"
down="cannot list the tags of origin"
# The remote read once per run: the next tag, the check of a pushed tag, an existing tag refused.
remote ok v2026.12.9 "" 1 0 "$taken" next
remote ok 2026.12.8 "" 1 0 "$taken" check v2026.12.8
remote fail "" "v2026.12.8 exists already" 1 0 "$taken" check --new v2026.12.8
remote ok 2026.12.9 "" 1 0 "$taken" check --new v2026.12.9
# A remote that cannot be reached: no verdict, no output, after three tries. Neither the month's
# first tag as the next one, nor a refusal that names it, nor a taken tag passed as new.
remote fail "" "$down" 3 9 "$taken" next
remote fail "" "$down" 3 9 "$taken" check v2026.12.8
remote fail "" "$down" 3 9 "$taken" check v2026.12.0
remote fail "" "$down" 3 9 "$taken" check --new v2026.12.0
remote fail "" "$down" 3 9 "$taken" check --new v2026.12.9
# A brief outage: the third try reads the tags and the verdicts are the usual ones.
remote ok v2026.12.9 "try 2 of 3" 3 2 "$taken" next
remote ok 2026.12.8 "try 1 of 3" 2 1 "$taken" check v2026.12.8
remote fail "" "v2026.12.8 exists already" 3 2 "$taken" check --new v2026.12.8

# stamp: the workspace version and the workspace crates' lock entries, nothing else.
cat > "$scratch/Cargo.toml" <<'EOF'
[workspace]
members = ["crates/*"]

[workspace.package]
version = "0.0.0-dev"
edition = "2024"

[workspace.dependencies]
serde = { version = "0.0.0-dev" }
EOF
cat > "$scratch/Cargo.lock" <<'EOF'
version = 4

[[package]]
name = "cachedaddy"
version = "0.0.0-dev"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "0.0.0-dev"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "00"

[[package]]
name = "cachedaddy-core"
version = "0.0.0-dev"
EOF
RELEASE_TAGS="" "$script" stamp 2026.12.0 "$scratch" > /dev/null
want_toml=$(sed '5s/.*/version = "2026.12.0"/' <<'EOF'
[workspace]
members = ["crates/*"]

[workspace.package]
version = "0.0.0-dev"
edition = "2024"

[workspace.dependencies]
serde = { version = "0.0.0-dev" }
EOF
)
if [ "$(cat "$scratch/Cargo.toml")" != "$want_toml" ]; then
  echo "FAIL: stamp: Cargo.toml is"; cat "$scratch/Cargo.toml"; failures=$((failures + 1))
fi
lock=$(grep -n '^version = ' "$scratch/Cargo.lock" | tr '\n' ' ')
want_lock='1:version = 4 5:version = "2026.12.0" 12:version = "0.0.0-dev" 18:version = "2026.12.0" '
if [ "$lock" != "$want_lock" ]; then
  echo "FAIL: stamp: Cargo.lock's versions are $lock, not $want_lock"; failures=$((failures + 1))
fi
expect fail "" "" 2026.12 stamp v2026.12.0 "$scratch"
expect fail "" "" 2026.12 stamp "" "$scratch"

if [ "$failures" -gt 0 ]; then
  echo "release-version.test.sh: $failures failed" >&2
  exit 1
fi
echo "release-version.test.sh: all passed"
