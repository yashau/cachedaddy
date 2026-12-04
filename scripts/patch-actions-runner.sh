#!/usr/bin/env bash
# Patches a self-hosted GitHub Actions runner so the Actions cache it uses is the one its own
# environment names: the stock runner writes ACTIONS_RESULTS_URL from the job into every action's
# environment, after the step's own, so nothing else can point it at cachedaddy. This renames that
# one string (UTF-16, as .NET stores it) in bin/Runner.Worker.dll to ACTIONS_RESULTS_ORL, an
# unused name; the variable then comes from the runner's environment.
#
# Usage: patch-actions-runner.sh <runner directory> [cache URL]
#   With a cache URL (e.g. https://actions-cache.example.org/), also sets ACTIONS_RESULTS_URL in
#   the runner's .env, which the runner loads at start.
# Then register (or keep) the runner with `./config.sh --disableupdate ...`: a self-update brings
# back the stock binary. Run it again after installing a new runner release: GitHub stops giving
# jobs to a runner not updated within 30 days of a release (design.md, "How long a runner may go
# without updating"). Checked against
# actions/runner v2.338.2. Idempotent: an already patched runner is left as it is.
set -euo pipefail

dir=${1:?usage: patch-actions-runner.sh <runner directory> [cache URL]}
url=${2:-}
dll="$dir/bin/Runner.Worker.dll"
[ -f "$dll" ] || { echo "no $dll: not a runner directory" >&2; exit 1; }

# The UTF-16LE bytes of a string, as a perl regex of escapes.
utf16() { printf '%s' "$1" | perl -ne 'print join("", map { sprintf("\\x%02x\\x00", ord) } split //)'; }
from=$(utf16 ACTIONS_RESULTS_URL)
to=$(utf16 ACTIONS_RESULTS_ORL)

count() { perl -0777 -ne "\$n = () = /$1/g; print \$n" "$dll"; }
before=$(count "$from")
already=$(count "$to")
if [ "$before" = 0 ] && [ "$already" != 0 ]; then
  echo "already patched: $dll"
elif [ "$before" = 0 ]; then
  echo "ACTIONS_RESULTS_URL is not in $dll: this runner release is not one the patch knows" >&2
  exit 1
else
  cp -p "$dll" "$dll.orig"
  perl -0777 -pi -e "s/$from/$to/g" "$dll"
  after=$(count "$from")
  [ "$after" = 0 ] || { echo "the patch left $after occurrences" >&2; exit 1; }
  echo "patched $before occurrence(s) in $dll (the original kept as $dll.orig)"
fi

if [ -n "$url" ]; then
  env="$dir/.env"
  touch "$env"
  grep -v '^ACTIONS_RESULTS_URL=' "$env" > "$env.new" || true
  printf 'ACTIONS_RESULTS_URL=%s\n' "$url" >> "$env.new"
  mv "$env.new" "$env"
  echo "ACTIONS_RESULTS_URL=$url in $env"
fi
