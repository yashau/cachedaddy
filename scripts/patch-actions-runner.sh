#!/usr/bin/env bash
# Patches a self-hosted GitHub Actions runner so the Actions cache it uses is the one its own
# environment names: the stock runner writes ACTIONS_RESULTS_URL from the job into every action's
# environment, after the step's own, so nothing else can point it at cachedaddy. This renames that
# one string (UTF-16, as .NET stores it) in bin/Runner.Worker.dll to ACTIONS_RESULTS_ORL, an
# unused name; the variable then comes from the runner's environment.
#
# Usage: patch-actions-runner.sh <runner directory> [cache URL]
#   With a cache URL (e.g. https://actions-cache.example.org/), also sets ACTIONS_RESULTS_URL in
#   the runner's .env, which the runner loads at start, and installs a job started hook
#   (cachedaddy-job-started.sh, ACTIONS_RUNNER_HOOK_JOB_STARTED in .env) that passes the URL to
#   jobs with `container:` and to container actions, which otherwise lose the cache; a hook the
#   runner already has is kept, and the script says what to add to it.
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

  # Containers get only the job's variables, not the runner's own: a job started hook makes the
  # URL one of the job's (through GITHUB_ENV), for jobs with `container:` and container actions.
  hook="$dir/cachedaddy-job-started.sh"
  cat > "$hook" <<'HOOK'
#!/bin/sh
# Installed by cachedaddy's patch-actions-runner.sh as the runner's job started hook: hands the
# cache's URL (the runner's own ACTIONS_RESULTS_URL) to every step of the job through GITHUB_ENV,
# so steps in a job container and container actions, which get only the job's variables, reach
# the cache too.
if [ -n "${ACTIONS_RESULTS_URL:-}" ] && [ -n "${GITHUB_ENV:-}" ]; then
  printf 'ACTIONS_RESULTS_URL=%s\n' "$ACTIONS_RESULTS_URL" >> "$GITHUB_ENV"
fi
HOOK
  chmod 0755 "$hook"
  current=$(sed -n 's/^ACTIONS_RUNNER_HOOK_JOB_STARTED=//p' "$env" | tail -n 1)
  if [ -z "$current" ]; then
    printf 'ACTIONS_RUNNER_HOOK_JOB_STARTED=%s\n' "$hook" >> "$env"
    echo "ACTIONS_RUNNER_HOOK_JOB_STARTED=$hook in $env"
  elif [ "$current" != "$hook" ]; then
    echo "the runner already has a job started hook ($current), left as it is: for container" >&2
    echo "jobs and container actions to reach the cache, have it run $hook too" >&2
  fi
fi
