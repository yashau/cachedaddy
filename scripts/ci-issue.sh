#!/usr/bin/env bash
# Keeps one GitHub issue per scheduled workflow in step with its runs on main: a failed run opens
# the issue titled $2 (or comments on it while it is open), a passing run closes it. Run by the
# `report` job of miri.yml and fuzz.yml, which alone holds `issues: write`.
#
#   scripts/ci-issue.sh failure|success "<title>"
#
# From the environment: GH_TOKEN, REPOSITORY (owner/name), RUN_ID, SHA, SERVER_URL, API_URL; for a
# failure FAILED_JOB, the name of the job that failed (its log is quoted), and
# FAILURE_ISSUE_ASSIGNEE, the account the issue is assigned to (none if empty).
set -euo pipefail

outcome=$1
export TITLE=$2
label=ci-failure
run_url="$SERVER_URL/$REPOSITORY/actions/runs/$RUN_ID"

# The open issue with exactly this title, if any (the search is by words; the title must match).
open=$(gh issue list --repo "$REPOSITORY" --state open --label "$label" --limit 100 \
  --json number,title --jq '[.[] | select(.title == env.TITLE)][0].number // empty')

case "$outcome" in
  failure)
    # Idempotent: creates the label, or updates it to these settings.
    gh label create "$label" --repo "$REPOSITORY" --force --color B60205 \
      --description "A scheduled CI workflow failed on main" > /dev/null
    body=$(mktemp "${RUNNER_TEMP:-${TMPDIR:-/var/tmp}}/ci-issue.XXXXXX")
    trap 'rm -f -- "$body"' EXIT
    # The failed jobs' own logs: `gh run view --log-failed` refuses a run still in progress, as
    # this one is while its report job runs. Each line is `<time> <text>`; the text alone,
    # without colours or the runner's group markers.
    log=$(gh api "repos/$REPOSITORY/actions/runs/$RUN_ID/jobs" \
        --jq '.jobs[] | select(.conclusion == "failure") | .id' \
      | while read -r job; do
          # curl, not `gh api`: newer gh refuses to print a log's colour codes without a flag
          # older ones lack. The answer is a redirect to storage elsewhere, which curl follows
          # without the token.
          curl -sSfL -H "Authorization: Bearer $GH_TOKEN" \
            "${API_URL:-https://api.github.com}/repos/$REPOSITORY/actions/jobs/$job/logs"
        done \
      | sed -e 's/^[0-9TZ:.-]* //' -e 's/\x1b\[[0-9;]*m//g' \
      | grep -v -E '^##\[(group|endgroup)\]') || log=
    # The first lines that read as errors; else the end of the log.
    excerpt=$(printf '%s\n' "$log" \
      | grep -E -i 'error|panicked|failed|undefined behavio|unsupported operation' \
      | head -n 40 || true)
    if [ -z "$excerpt" ]; then
      excerpt=$(printf '%s\n' "$log" | tail -n 40)
    fi
    # The backticks are Markdown, not command substitution.
    # shellcheck disable=SC2016
    {
      printf 'The `%s` job failed on main.\n\n' "${FAILED_JOB:-}"
      printf -- '- Run: %s\n- Commit: %s\n\n' "$run_url" "$SHA"
      printf 'First error lines of the failed job:\n\n````text\n%s\n````\n' \
        "${excerpt:-(the log could not be read)}"
    } > "$body"
    if [ -z "$open" ]; then
      open=$(gh issue create --repo "$REPOSITORY" --title "$TITLE" --label "$label" \
        --body-file "$body")
      open=${open##*/}
      echo "opened #$open"
    else
      gh issue comment "$open" --repo "$REPOSITORY" --body-file "$body" > /dev/null
      echo "commented on #$open"
    fi
    # Assigned apart from the creation, so an account that cannot be assigned still leaves the
    # issue open, with a warning. Adding an assignee the issue already has changes nothing.
    if [ -n "${FAILURE_ISSUE_ASSIGNEE:-}" ] \
      && ! gh issue edit "$open" --repo "$REPOSITORY" --add-assignee "$FAILURE_ISSUE_ASSIGNEE" > /dev/null; then
      echo "::warning::could not assign #$open to $FAILURE_ISSUE_ASSIGNEE"
    fi
    ;;
  success)
    if [ -z "$open" ]; then
      echo "no open issue titled \"$TITLE\""
      exit 0
    fi
    gh issue close "$open" --repo "$REPOSITORY" \
      --comment "Passed on main again: $run_url (commit $SHA)." > /dev/null
    echo "closed #$open"
    ;;
  *)
    echo "usage: $0 failure|success <title>" >&2
    exit 2
    ;;
esac
