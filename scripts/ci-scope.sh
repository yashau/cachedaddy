#!/usr/bin/env bash
# Decides what CI runs for a change, from the files it touches between two commits. Prints each
# file with what it needs, then `miri=<true|false>` and `scope=<full|docs|none>` as its last two
# lines (for $GITHUB_OUTPUT):
#
#   none  every file is documentation nothing builds, tests or lints: Markdown at the top level or
#         in docs/ or tests/e2e/. README.md, the docs site's pages and its images are not among them.
#   docs  as none, but README.md, a page of the docs site (docs/src/content/docs) or an image in
#         docs/assets/ too: crates/cachedaddy/tests/it/docs.rs reads README.md and the pages (each
#         protocol's documentation must have its page), and the site is built and linted, so
#         `mise run test:docs` runs.
#   full  anything else, or a change that cannot be told: the whole gate and the server tests.
#
#   miri  true when the change can move what `mise run test:miri` runs: the library code of any
#         crate (the binary crate's configuration tests link every plugin, so every crate is in
#         reach, but not the bench crate or a crate's integration tests or benches, which
#         `--lib` never builds), the workspace manifest and lockfile, the toolchain pins
#         (rust-toolchain.toml, mise.toml with its tasks, mise.lock), .cargo/, the CI workflow and
#         the scripts that decide it. Then CI's miri job runs.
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

miri_of() {
  case "$1" in
    crates/cachedaddy-bench/* | crates/*/tests/* | crates/*/benches/*) echo false ;;
    crates/*) echo true ;;
    Cargo.toml | Cargo.lock | rust-toolchain.toml | mise.toml | mise.lock | .cargo/*) echo true ;;
    .github/workflows/ci.yml | scripts/ci-scope.sh | scripts/ci-rust-toolchains.sh) echo true ;;
    *) echo false ;;
  esac
}

if [ -z "$base" ] || ! files=$(git diff --name-only --no-renames "$base" "$head" --); then
  echo "no base to compare with: the whole gate, Miri too"
  echo "miri=true"
  echo "scope=full"
  exit 0
fi
scope=none
miri=false
while IFS= read -r file; do
  [ -n "$file" ] || continue
  this=$(scope_of "$file")
  under_miri=$(miri_of "$file")
  echo "$this$([ "$under_miri" = true ] && echo ', miri'): $file"
  case "$this" in
    full) scope=full ;;
    docs) [ "$scope" = full ] || scope=docs ;;
  esac
  [ "$under_miri" = false ] || miri=true
done <<< "$files"
echo "miri=$miri"
echo "scope=$scope"
