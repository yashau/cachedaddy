#!/usr/bin/env bash
# The size gate (proof only) (`mise run lint:loc`): no Rust source file may have more than LIMIT lines, so that
# files stay small enough to read and review, and parallel branches rarely edit the same one.
#
#   scripts/loc-gate.sh
#
# It counts raw lines (`wc -l`), blank lines and comments included: a reader scrolls through all
# of them, and moving code into a comment cannot game the count. Every `.rs` file git knows of
# counts: tracked ones, and new ones not yet added unless `.gitignore` excludes them. Other files
# (documentation, golden files, lockfiles, images, the fuzz corpus) are exempt. There are no
# exceptions: a file that would grow past the limit is split by responsibility first (AGENTS.md).
set -euo pipefail

LIMIT=1000
cd "$(git rev-parse --show-toplevel)"

git ls-files -z --cached --others --exclude-standard -- '*.rs' \
  | xargs -0 -r wc -l \
  | awk -v limit="$LIMIT" '
    # wc prints "<lines> <path>" per file and a "<lines> total" line (no Rust file is named
    # "total"); a path keeps any spaces it has (the count is the first field, the path the rest).
    {
      lines = $1 + 0
      path = $0; sub(/^[[:space:]]*[0-9]+[[:space:]]/, "", path)
      if (path == "total") next
      if (lines > limit) {
        printf "lint:loc: %s has %d lines, over the limit of %d. Split it by responsibility into modules (see AGENTS.md)\n", path, lines, limit
        bad = 1
      }
    }
    END { exit (bad ? 1 : 0) }'
