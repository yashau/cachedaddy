#!/usr/bin/env bash
# Assigns every open, unassigned alert of one kind on a repository's default branch to one user
# (alerts.yml runs it; the docs, *Testing*). GitHub assigns no alert by
# itself, and no alert event can start a workflow, so this runs after each code scanning analysis
# and on every push to main, and catches up whatever earlier runs missed.
#
#   scripts/assign-alerts.sh <owner/repo> <code-scanning|dependabot> <login>
#
# Needs `gh` with a token in GH_TOKEN that may update that kind of alert: a workflow's
# GITHUB_TOKEN with `security-events: write` can for code scanning; for Dependabot alerts no
# GITHUB_TOKEN permission can (`vulnerability-alerts` is read-only), so that kind needs a user's
# or an app's token. Lists with the API's own filter for alerts with no assignee, so an alert a
# person has assigned (or unassigned and assigned to someone else) is never touched. Prints what
# it assigned; fails if listing fails or any alert could not be assigned. GH overrides `gh` (the
# tests use a fake).
set -euo pipefail

gh=${GH:-gh}

if [ $# -ne 3 ]; then
  echo "usage: $0 <owner/repo> <code-scanning|dependabot> <login>" >&2
  exit 2
fi
repo=$1 kind=$2 login=$3
case "$repo" in
  */*) ;;
  *) echo "assign-alerts: repository must be owner/repo, not '$repo'" >&2; exit 2 ;;
esac
[ -n "$login" ] || { echo "assign-alerts: no login to assign" >&2; exit 2; }

# The two list endpoints name their filter differently (REST API: code scanning alerts take
# `assignees`, Dependabot alerts `assignee`); `none` means alerts with no assignee.
case "$kind" in
  code-scanning) filter=assignees ;;
  dependabot) filter=assignee ;;
  *) echo "assign-alerts: unknown kind '$kind' (code-scanning or dependabot)" >&2; exit 2 ;;
esac

if ! numbers=$("$gh" api --paginate "repos/$repo/$kind/alerts?state=open&$filter=none&per_page=100" --jq '.[].number'); then
  echo "assign-alerts: could not list the open $kind alerts of $repo" >&2
  exit 1
fi

assigned=0 failed=0
for n in $numbers; do
  case "$n" in
    '' | *[!0-9]*) echo "assign-alerts: unexpected alert number '$n'" >&2; failed=$((failed + 1)); continue ;;
  esac
  # PATCH with `assignees` replaces the set, which is empty for every alert listed here.
  if "$gh" api --method PATCH "repos/$repo/$kind/alerts/$n" -f "assignees[]=$login" > /dev/null; then
    echo "assigned $kind alert $n to $login"
    assigned=$((assigned + 1))
  else
    echo "assign-alerts: could not assign $kind alert $n to $login" >&2
    failed=$((failed + 1))
  fi
done

echo "assign-alerts: $kind: $assigned assigned, $failed failed"
[ "$failed" -eq 0 ]
