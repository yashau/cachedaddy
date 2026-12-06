#!/usr/bin/env bash
# Starts the release and docs workflows by hand, for the mise tasks release:dry-run,
# docs:publish and docs:publish:check (RELEASING.md), and prints each run's URL:
#
#   scripts/workflow-dispatch.sh release-dry-run [--version <version>] [<ref>]
#       release.yml on <ref> (default: the current branch) as a dry run: builds and checks
#       everything, publishes nothing; checks and stamps <version> (2026.12.0; default: the next)
#   scripts/workflow-dispatch.sh docs-publish [--watch] [<tag>]
#       docs-deploy.yml on main with <tag> (default: the latest published release): builds that
#       tag's site and deploys it to https://docs.cachedaddy.dev, with no new release
#   scripts/workflow-dispatch.sh docs-publish-check [<ref>] [<tag>]
#       docs-deploy.yml on <ref> (default: the current branch; not main when a tag is given,
#       which would deploy) as a dry run: builds <ref>'s site, or <tag>'s, and checks its deploy
#
# A tag is checked against the CalVer form `vYYYY.M.N` (RELEASING.md) before anything is sent.
# The workflow runs the ref as GitHub has it, so push a branch first. gh is mise's (mise.toml);
# it authenticates with GH_TOKEN or GITHUB_TOKEN, or its own login (`gh auth login`).
set -euo pipefail

die() { echo "workflow-dispatch: $*" >&2; exit 1; }
gh() { mise exec aqua:cli/cli -- gh "$@"; }

check_tag() {
  [[ "$1" =~ ^v20[0-9]{2}\.(1[0-2]|[1-9])\.(0|[1-9][0-9]{0,3})$ ]] ||
    die "not a release tag (vYYYY.M.N, no leading zeros): $1"
}

current_branch() {
  local branch
  branch=$(git symbolic-ref --quiet --short HEAD) || die "HEAD is detached: name a ref"
  echo "$branch"
}

# dispatch <workflow> <ref> [-f key=value...]: starts the run, prints its URL, and leaves its ID
# in $run_id. gh prints the URL when GitHub returns it; otherwise the newest dispatch of that
# workflow on that ref since just before is the run.
dispatch() {
  local workflow=$1 ref=$2 since out url
  shift 2
  since=$(date -u -d '-5 seconds' +%Y-%m-%dT%H:%M:%SZ)
  out=$(gh workflow run "$workflow" --ref "$ref" "$@" 2>&1) || { echo "$out" >&2; exit 1; }
  url=$(grep -Eo 'https://[^ ]+/actions/runs/[0-9]+' <<<"$out" | head -n 1 || true)
  local tries=0
  while [ -z "$url" ] && [ "$tries" -lt 15 ]; do
    sleep 2
    tries=$((tries + 1))
    url=$(gh run list --workflow "$workflow" --branch "$ref" --event workflow_dispatch \
      --limit 5 --json url,createdAt \
      --jq "[.[] | select(.createdAt >= \"$since\")] | first | .url // empty")
  done
  [ -n "$url" ] || die "started $workflow on $ref, but could not find the run: see gh run list --workflow $workflow"
  run_id=${url##*/}
  echo "$url"
}

cmd=${1:-}
shift || true
case "$cmd" in
  release-dry-run)
    version=
    if [ "${1:-}" = --version ]; then
      [ "$#" -ge 2 ] || die "--version needs a value"
      version=$2
      shift 2
    fi
    [ "$#" -le 1 ] || die "usage: release-dry-run [--version <version>] [<ref>]"
    ref=${1:-$(current_branch)}
    if [ -n "$version" ]; then
      check_tag "v$version"
      echo "release.yml on $ref, a dry run of $version (publishes nothing):"
      dispatch release.yml "$ref" -f dry_run=true -f version="$version"
    else
      echo "release.yml on $ref, a dry run of the next version (publishes nothing):"
      dispatch release.yml "$ref" -f dry_run=true
    fi
    ;;
  docs-publish)
    watch=false
    if [ "${1:-}" = --watch ]; then watch=true; shift; fi
    [ "$#" -le 1 ] || die "usage: docs-publish [--watch] [<tag>]"
    tag=${1:-}
    if [ -z "$tag" ]; then
      tag=$(gh release view --json tagName --jq .tagName) || die "no published release to deploy"
      echo "The latest published release is $tag."
    fi
    check_tag "$tag"
    echo "docs-deploy.yml on main, deploying $tag's site to https://docs.cachedaddy.dev:"
    dispatch docs-deploy.yml main -f tag="$tag"
    if [ "$watch" = true ]; then gh run watch "$run_id" --exit-status; fi
    ;;
  docs-publish-check)
    [ "$#" -le 2 ] || die "usage: docs-publish-check [<ref>] [<tag>]"
    ref=${1:-}
    [ -n "$ref" ] || ref=$(current_branch)
    tag=${2:-}
    if [ -n "$tag" ]; then
      check_tag "$tag"
      [ "$ref" != main ] || die "a tag on main deploys; that is docs:publish, not a check"
      echo "docs-deploy.yml on $ref, a dry run of $tag's site (deploys nothing):"
      dispatch docs-deploy.yml "$ref" -f tag="$tag"
    else
      echo "docs-deploy.yml on $ref, a dry run of $ref's site (deploys nothing):"
      dispatch docs-deploy.yml "$ref"
    fi
    ;;
  *) die "usage: $0 release-dry-run [--version <version>] [<ref>] | docs-publish [--watch] [<tag>] | docs-publish-check [<ref>] [<tag>]" ;;
esac
