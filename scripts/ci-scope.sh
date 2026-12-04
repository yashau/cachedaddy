#!/usr/bin/env bash
# Decides what CI runs for a change, from the files it touches between two commits. Prints each
# file with what it needs, then `scope=<full|docs|none>` as its last line (for $GITHUB_OUTPUT):
#
#   none  every file is documentation nothing builds, tests or lints: Markdown at the top level or
#         in docs/ or tests/e2e/. README.md, the docs site's pages and its images are not among them.
#   docs  as none, but README.md, a page of the docs site (docs/src/content/docs) or an image in
#         docs/assets/ too: crates/cachedaddy/tests/docs.rs reads README.md and the pages (each
#         protocol's documentation must have its page), and the site is built and linted, so
#         `mise run test:docs` runs.
#   full  anything else, or a change that cannot be told: the whole gate and the server tests.
#
#   scripts/ci-scope.sh <base> [<head>]
#
# With no base (an empty argument) or one that is not in the clone, the scope is full.
set -euo pipefail

base=${1:-}
head=${2:-HEAD}
scope_of() {
  case "$1" in
    README.md | docs/src/content/docs/* | docs/assets/*) echo docs ;;
    */*.md) case "$1" in docs/*/* | tests/e2e/*/*) echo full ;; docs/* | tests/e2e/*) echo none ;; *) echo full ;; esac ;;
    *.md) echo none ;;
    *) echo full ;;
  esac
}

if [ -z "$base" ] || ! files=$(git diff --name-only --no-renames "$base" "$head" --); then
  echo "no base to compare with: the whole gate"
  echo "scope=full"
  exit 0
fi
scope=none
while IFS= read -r file; do
  [ -n "$file" ] || continue
  this=$(scope_of "$file")
  echo "$this: $file"
  case "$this" in
    full) scope=full ;;
    docs) [ "$scope" = full ] || scope=docs ;;
  esac
done <<< "$files"
echo "scope=$scope"
