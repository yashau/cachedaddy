#!/usr/bin/env bash
# Release versions: CalVer tags `vYYYY.M.N` (RELEASING.md). YYYY is the year and M the month,
# without a leading zero, both UTC; N counts the month's releases from 0. `2026.12.0` is valid
# semver, so Cargo takes it as the workspace version.
#
#   scripts/release-version.sh next              the next tag for this month, from the tags
#   scripts/release-version.sh check <tag>       fails unless <tag> is the next one for this
#                                                month (its own tag, if pushed, aside: the
#                                                release of a pushed tag); prints its version
#                                                (the tag without the `v`)
#   scripts/release-version.sh check --new <tag> the same, and <tag> must not exist yet (a dry
#                                                run, or before tagging)
#   scripts/release-version.sh stamp <version> [<dir>]
#                                                sets the workspace version in <dir>/Cargo.toml
#                                                and the workspace crates' entries in
#                                                <dir>/Cargo.lock (default: the current
#                                                directory), for a release build; never committed
#
# The tags are the remote's (`git ls-remote --tags origin`), which every release is pushed to,
# read once. Three tries, a short pause between them (RELEASE_RETRY_DELAY seconds, doubled each
# time; default 2): a runner's network can drop out for a moment. If every try fails, `next` and
# `check` fail with no verdict: an empty list would give a wrong next tag and pass a taken one.
# RELEASE_TAGS (whitespace-separated, set even if empty) replaces them, and RELEASE_MONTH
# (`YYYY.M`) the current UTC month, for scripts/release-version.test.sh. Nothing here pushes,
# tags or commits.
set -euo pipefail

die() { echo "release-version: $*" >&2; exit 1; }

month() {
  if [ -n "${RELEASE_MONTH:-}" ]; then echo "$RELEASE_MONTH"; else date -u +%Y.%-m; fi
}

# Sets `tags` to the tags, one per line. Not in a pipe or a process substitution, where
# `set -e` would not see ls-remote fail.
read_tags() {
  if [ -n "${RELEASE_TAGS+set}" ]; then
    tags=$(printf '%s\n' $RELEASE_TAGS)
    return
  fi
  local try refs delay=${RELEASE_RETRY_DELAY:-2}
  for try in 1 2 3; do
    if refs=$(git ls-remote --tags --refs origin 'v*'); then
      tags=$(sed 's|.*refs/tags/||' <<< "$refs")
      return
    fi
    if [ "$try" -lt 3 ]; then
      echo "release-version: git ls-remote failed (try $try of 3); trying again in ${delay}s" >&2
      sleep "$delay"
      delay=$((delay * 2))
    fi
  done
  die "cannot list the tags of origin (git ls-remote failed 3 times): no verdict without them"
}

# The highest N among the tags of month $1 other than $2, or -1 if there is none.
highest() {
  local prefix="v$1." skip=${2:-} best=-1 tag n
  while IFS= read -r tag; do
    [ -n "$tag" ] && [ "$tag" != "$skip" ] || continue
    case "$tag" in "$prefix"*) ;; *) continue ;; esac
    n=${tag#"$prefix"}
    case "$n" in '' | *[!0-9]*) continue ;; esac
    n=$((10#$n))
    [ "$n" -gt "$best" ] && best=$n
  done <<< "$tags"
  echo "$best"
}

case "${1:-}" in
  next)
    read_tags
    m=$(month)
    echo "v$m.$(( $(highest "$m") + 1 ))"
    ;;
  check)
    new=false
    if [ "${2:-}" = --new ]; then new=true; shift; fi
    tag=${2:-}
    read_tags
    if [ "$new" = true ] && grep -qxF -- "$tag" <<< "$tags"; then
      die "$tag exists already"
    fi
    [[ "$tag" =~ ^v([0-9]{4})\.([1-9]|1[0-2])\.(0|[1-9][0-9]*)$ ]] \
      || die "$tag is not a release tag: vYYYY.M.N, the month without a leading zero (v2026.12.0)"
    m=$(month)
    [ "${BASH_REMATCH[1]}.${BASH_REMATCH[2]}" = "$m" ] \
      || die "$tag is not of this month (UTC): the next tag is v$m.$(( $(highest "$m") + 1 ))"
    want=$(( $(highest "$m" "$tag") + 1 ))
    [ "${BASH_REMATCH[3]}" = "$want" ] || die "$tag is not the next tag of $m: that is v$m.$want"
    echo "${tag#v}"
    ;;
  stamp)
    version=${2:-}
    dir=${3:-.}
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "$version is not a version"
    # The workspace version: the first `version = "..."` after [workspace.package].
    old=$(awk '/^\[workspace\.package\]/{p=1; next} /^\[/{p=0} p && /^version = "/{print; exit}' \
      "$dir/Cargo.toml" | sed 's/^version = "\(.*\)"$/\1/')
    [ -n "$old" ] || die "no version in [workspace.package] of $dir/Cargo.toml"
    awk -v new="$version" '
      /^\[workspace\.package\]/{p=1; print; next}
      /^\[/{p=0}
      p && !done && /^version = "/{print "version = \"" new "\""; done=1; next}
      {print}' "$dir/Cargo.toml" > "$dir/Cargo.toml.stamp"
    mv "$dir/Cargo.toml.stamp" "$dir/Cargo.toml"
    # In Cargo.lock, the packages with the old version and no `source` are the workspace's own
    # (every member takes the workspace version); registry and git packages all have a source.
    awk -v old="$old" -v new="$version" '
      function flush() { if (n) { for (i = 1; i <= n; i++) {
          line = buf[i]
          if (!src && line == "version = \"" old "\"") line = "version = \"" new "\""
          print line } } n = 0; src = 0 }
      /^\[\[package\]\]/ { flush() }
      { buf[++n] = $0; if ($0 ~ /^source = /) src = 1 }
      END { flush() }' "$dir/Cargo.lock" > "$dir/Cargo.lock.stamp"
    mv "$dir/Cargo.lock.stamp" "$dir/Cargo.lock"
    echo "stamped $version (was $old)"
    ;;
  *)
    echo "usage: $0 next | check [--new] <tag> | stamp <version> [<dir>]" >&2
    exit 2
    ;;
esac
