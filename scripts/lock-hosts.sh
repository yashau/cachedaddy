#!/usr/bin/env bash
# The lock's download hosts gate (`mise run lint:lock-hosts`, part of the gate's ci:lint): every
# URL in mise.lock must name a host on the allowlist below, the official source of the tools it
# pins, and no tool may carry a mirror option or any other option that names a host.
#
#   scripts/lock-hosts.sh [<lock file>]     (default: the repository's mise.lock)
#
# Why: a mise command run with a mirror variable set (MISE_NODE_MIRROR_URL,
# MISE_GO_DOWNLOAD_MIRROR, ...) rewrites the lock's URLs to that mirror, and `mise lock --check`
# (lint:lock) still passes, so a private host could reach the public repository. Offline: it reads
# the lock and nothing else.
set -euo pipefail

lock=${1:-"$(git rev-parse --show-toplevel)/mise.lock"}
[ -r "$lock" ] || { echo "lint:lock-hosts: cannot read $lock" >&2; exit 2; }

# The hosts mise.lock may name, one per line with the reason. Add one only when it is a tool's
# official download source, never a mirror.
allowed='
github.com                   GitHub release assets (aqua:, github: and core tools)
api.github.com               GitHub API asset URLs (url_api) of the same releases
nodejs.org                   Node.js official release downloads
unofficial-builds.nodejs.org Node.js project builds for platforms nodejs.org lacks (musl)
get.helm.sh                  Helm official release downloads
conda.anaconda.org           conda-forge channel packages (conda: tools and their deps)
'

awk -v allowed="$allowed" -v lock="$lock" '
  function fail(what) {
    printf "lint:lock-hosts: %s: %s\n", where(), what
    bad = 1
  }
  # "tool <name>, platform <platform>" from the current table header.
  function where(   s, tool, platform, n, parts) {
    s = section
    gsub(/^\[+|\]+$/, "", s)
    gsub(/"/, "", s)
    if (s ~ /^tools\./) {
      sub(/^tools\./, "", s)
      platform = "(all)"
      if (match(s, /\.platforms\.[^.]+$/)) {
        platform = substr(s, RSTART + 11); s = substr(s, 1, RSTART - 1)
      } else if (s ~ /\.options$/) {
        sub(/\.options$/, "", s); platform = "(options)"
      }
      return "tool " s ", platform " platform
    }
    if (s ~ /^conda-packages\./) {
      sub(/^conda-packages\./, "", s)
      n = index(s, ".")
      return "conda package " substr(s, n + 1) ", platform " substr(s, 1, n - 1)
    }
    return (s == "" ? "top level" : "table " s)
  }
  BEGIN {
    n = split(allowed, lines, "\n")
    for (i = 1; i <= n; i++) if (split(lines[i], f, " ") > 0) ok[f[1]] = 1
  }
  /^[ \t]*#/ { next }   # a comment: mise writes one linking its documentation
  /^[ \t]*\[/ { section = $0; sub(/[ \t]+$/, "", section); next }
  {
    line = $0
    # A mirror option, anywhere and in any form (a table key or an inline table).
    if (tolower(line) ~ /(^|[^a-z0-9_])[a-z0-9_]*mirror[a-z0-9_]*[ \t]*=/)
      fail("mirror option (" line ")")
    # Every URL, whatever its key: the host must be on the allowlist.
    rest = line
    while (match(rest, /[A-Za-z][A-Za-z0-9+.-]*:\/\/[^"\/?#[:space:]]*/)) {
      url = substr(rest, RSTART, RLENGTH); rest = substr(rest, RSTART + RLENGTH)
      scheme = tolower(substr(url, 1, index(url, ":") - 1))
      host = substr(url, index(url, "://") + 3)
      sub(/^.*@/, "", host); sub(/:[0-9]*$/, "", host); host = tolower(host)
      if (scheme != "https") fail("URL scheme " scheme " is not https (host " host ")")
      else if (!(host in ok)) fail("host " host " is not on the allowlist")
    }
    # An option naming a host without a scheme: a value that looks like a domain name.
    if (section ~ /\.options\]$/ && match(line, /=[ \t]*"[^"]*"/)) {
      value = substr(line, RSTART, RLENGTH); sub(/^=[ \t]*"/, "", value); sub(/"$/, "", value)
      if (value ~ /^([A-Za-z0-9-]+\.)+[A-Za-z][A-Za-z0-9-]*(:[0-9]+)?(\/|$)/)
        fail("option names a host (" line ")")
    }
  }
  END {
    if (bad) {
      print "lint:lock-hosts: " lock " names a download host outside the allowlist in scripts/lock-hosts.sh, or a mirror option."
      print "lint:lock-hosts: if a mirror variable was set when it was written, write it again without them:"
      print "lint:lock-hosts:   env -u MISE_NODE_MIRROR_URL -u MISE_GO_DOWNLOAD_MIRROR mise lock"
      print "lint:lock-hosts: if the host really is a tool'"'"'s official source, add it to the allowlist with its reason."
      exit 1
    }
  }
' "$lock"
