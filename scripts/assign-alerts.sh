#!/usr/bin/env bash
# Assigns every open, unassigned code scanning alert on a repository's default branch to one user
# (alerts.yml runs it; the docs, *Testing*). GitHub assigns no alert by itself, and no alert event
# can start a workflow, so this runs after each code scanning analysis and on every push to main,
# and catches up whatever earlier runs missed. Dependabot alerts are not assigned: each comes with
# a security-update pull request, which .github/dependabot.yml assigns.
#
#   scripts/assign-alerts.sh <owner/repo> <login>
#
# Needs `gh` with a token in GH_TOKEN that may update code scanning alerts (a workflow's
# GITHUB_TOKEN with `security-events: write`). Lists with the API's own filter for alerts with no
# assignee, so an alert a person has assigned is never touched. Prints what it assigned; fails if
# listing fails or any alert could not be assigned. GH overrides `gh` (the tests use a fake).
set -euo pipefail

gh=${GH:-gh}

if [ $# -ne 2 ]; then
  echo "usage: $0 <owner/repo> <login>" >&2
  exit 2
fi
repo=$1 login=$2
case "$repo" in
  */*) ;;
  *) echo "assign-alerts: repository must be owner/repo, not '$repo'" >&2; exit 2 ;;
esac
[ -n "$login" ] || { echo "assign-alerts: no login to assign" >&2; exit 2; }

# `assignees=none`: alerts with no assignee.
if ! numbers=$("$gh" api --paginate "repos/$repo/code-scanning/alerts?state=open&assignees=none&per_page=100" --jq '.[].number'); then
  echo "assign-alerts: could not list the open code scanning alerts of $repo" >&2
  exit 1
fi

assigned=0 failed=0
for n in $numbers; do
  case "$n" in
    '' | *[!0-9]*) echo "assign-alerts: unexpected alert number '$n'" >&2; failed=$((failed + 1)); continue ;;
  esac
  # PATCH with `assignees` replaces the set, which is empty for every alert listed here.
  if "$gh" api --method PATCH "repos/$repo/code-scanning/alerts/$n" -f "assignees[]=$login" > /dev/null; then
    echo "assigned code scanning alert $n to $login"
    assigned=$((assigned + 1))
  else
    echo "assign-alerts: could not assign code scanning alert $n to $login" >&2
    failed=$((failed + 1))
  fi
done

echo "assign-alerts: $assigned assigned, $failed failed"
[ "$failed" -eq 0 ]
