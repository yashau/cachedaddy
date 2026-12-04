#!/usr/bin/env bash
# The size gate (proof only) (`mise run lint:loc`): no Rust source file may grow past a limit, so that files
# stay small enough to read and review, and parallel branches rarely edit the same one.
#
#   scripts/loc-gate.sh [<allowlist>]      (default: .loc-allowlist at the repository root)
#
# It counts raw lines (`wc -l`), blank lines and comments included: a reader scrolls through all
# of them, and moving code into a comment cannot game the count. Every `.rs` file git knows of
# counts: tracked ones, and new ones not yet added unless `.gitignore` excludes them. Other files
# (documentation, golden files, lockfiles, images, the fuzz corpus) are exempt.
#
# It fails when:
#   - a file not on the allowlist has more than LIMIT lines;
#   - a file on the allowlist has more lines than its entry says (it grew);
#   - a file on the allowlist has LIMIT lines or fewer (remove its entry: the list only shrinks);
#   - an entry names a file that does not exist, or the allowlist is malformed.
# An allowlisted file that shrank but is still over the limit passes; lower its entry to lock in
# the gain.
#
# The allowlist holds one `<lines> <path>` per line; `#` starts a comment.
#
#   scripts/loc-gate.sh --reseed [<allowlist>]
#
# rewrites the allowlist from the tree as it is: each entry gets its file's current count, and
# entries for files now within the limit (or gone) are dropped. It never adds a file, so a new
# file over the limit still fails. For the lead, when a merge that grew a listed file was accepted.
set -euo pipefail

LIMIT=1000
reseed=
if [ "${1:-}" = --reseed ]; then reseed=1; shift; fi
cd "$(git rev-parse --show-toplevel)"
allowlist=${1:-.loc-allowlist}
[ -f "$allowlist" ] || { echo "lint:loc: $allowlist is missing" >&2; exit 1; }

if [ -n "$reseed" ]; then
  new="$allowlist.new"
  while IFS= read -r line; do
    case "$line" in
      '' | '#'*) printf '%s\n' "$line"; continue ;;
    esac
    path=${line#* }
    [ -f "$path" ] || { echo "lint:loc: dropped $path: gone" >&2; continue; }
    lines=$(wc -l < "$path")
    if [ "$lines" -le "$LIMIT" ]; then
      echo "lint:loc: dropped $path: $lines lines, within the limit" >&2
      continue
    fi
    [ "$line" = "$lines $path" ] || echo "lint:loc: $path: ${line%% *} -> $lines" >&2
    printf '%s %s\n' "$lines" "$path"
  done < "$allowlist" > "$new"
  mv "$new" "$allowlist"
  exec scripts/loc-gate.sh "$allowlist"
fi

git ls-files -z --cached --others --exclude-standard -- '*.rs' \
  | xargs -0 -r wc -l \
  | awk -v limit="$LIMIT" -v list="$allowlist" '
    BEGIN {
      while ((getline line < list) > 0) {
        n++
        sub(/#.*/, "", line)
        if (line ~ /^[[:space:]]*$/) continue
        if (split(line, f, " ") != 2 || f[1] !~ /^[0-9]+$/) {
          printf "lint:loc: %s:%d: expected `<lines> <path>`, got: %s\n", list, n, line
          bad = 1; continue
        }
        if (f[2] in allowed) {
          printf "lint:loc: %s:%d: %s is listed twice\n", list, n, f[2]
          bad = 1
        }
        allowed[f[2]] = f[1] + 0
      }
      close(list)
    }
    # wc prints "<lines> <path>" per file and a "<lines> total" line (no Rust file is named
    # "total"); a path keeps any spaces it has (the count is the first field, the path the rest).
    {
      lines = $1 + 0
      path = $0; sub(/^[[:space:]]*[0-9]+[[:space:]]/, "", path)
      if (path == "total") next
      seen[path] = 1
      if (path in allowed) {
        if (lines <= limit) {
          printf "lint:loc: %s has %d lines, within the limit of %d: remove it from %s\n", path, lines, limit, list
          bad = 1
        } else if (lines > allowed[path]) {
          printf "lint:loc: %s grew to %d lines; %s allows %d. Split what you are adding into its own module (see AGENTS.md), or have the lead raise the entry with a reason\n", path, lines, list, allowed[path]
          bad = 1
        } else if (lines < allowed[path]) {
          printf "lint:loc: note: %s shrank to %d lines (listed at %d); lower its entry to keep the gain\n", path, lines, allowed[path]
        }
      } else if (lines > limit) {
        printf "lint:loc: %s has %d lines, over the limit of %d. Split it by responsibility into modules (see AGENTS.md)\n", path, lines, limit
        bad = 1
      }
    }
    END {
      for (path in allowed) if (!(path in seen)) {
        printf "lint:loc: %s lists %s, which is not a Rust file in the repository: remove its entry\n", list, path
        bad = 1
      }
      exit (bad ? 1 : 0)
    }'
