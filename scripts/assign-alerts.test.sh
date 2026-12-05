#!/usr/bin/env bash
# Tests of scripts/assign-alerts.sh (`mise run test:assign-alerts`, part of the gate's ci:lint):
# against a fake `gh` that records each call, it lists only open code scanning alerts with no
# assignee, assigns each listed alert to the login, and fails when listing or any assignment
# fails. Needs nothing but bash, grep and a scratch directory.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/assign-alerts.sh"
scratch=$(mktemp -d "${TMPDIR:-/var/tmp}/assign-alerts-test.XXXXXX")
trap 'rm -r -- "$scratch"' EXIT
failures=0

fail() {
  echo "FAIL: $*"
  failures=$((failures + 1))
}

# The fake: logs its argv (one call per line), prints $FAKE_LIST for a list call (the numbers,
# as `--jq '.[].number'` would) and fails a list when FAKE_LIST_FAIL is set and an update of
# the alert numbered FAKE_PATCH_FAIL.
cat > "$scratch/gh" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$FAKE_LOG"
case " $* " in
  *" --method PATCH "*)
    [ -n "${FAKE_PATCH_FAIL:-}" ] && [[ " $* " == *"/alerts/$FAKE_PATCH_FAIL "* ]] && exit 1
    echo '{}' ;;
  *)
    [ -n "${FAKE_LIST_FAIL:-}" ] && exit 1
    printf '%s' "${FAKE_LIST:-}" ;;
esac
EOF
chmod +x "$scratch/gh"
export GH="$scratch/gh" FAKE_LOG="$scratch/log"

# run [env...]: runs the script for owner/repo and login octocat; sets out, rc and calls.
run() {
  : > "$FAKE_LOG"
  rc=0
  out=$(env "$@" "$script" owner/repo octocat 2>&1) || rc=$?
  calls=$(cat "$FAKE_LOG")
}
has_call() { grep -q -F -x -- "$1" <<< "$calls"; }

# The list asks for open alerts with no assignee (`assignees=none`), and each listed alert is
# assigned, nothing else touched.
run FAKE_LIST=$'3\n7\n'
[ "$rc" -eq 0 ] || fail "code-scanning: exit $rc: $out"
has_call "api --paginate repos/owner/repo/code-scanning/alerts?state=open&assignees=none&per_page=100 --jq .[].number" \
  || fail "code-scanning: not listed with state=open&assignees=none: $calls"
for n in 3 7; do
  has_call "api --method PATCH repos/owner/repo/code-scanning/alerts/$n -f assignees[]=octocat" \
    || fail "code-scanning: alert $n not assigned to octocat: $calls"
done
[ "$(grep -c -e '--method PATCH' <<< "$calls")" -eq 2 ] || fail "code-scanning: not exactly two updates: $calls"
grep -q -F "2 assigned, 0 failed" <<< "$out" || fail "code-scanning: no summary: $out"

# Nothing to assign: no update, success.
run FAKE_LIST=
[ "$rc" -eq 0 ] || fail "no alerts: exit $rc: $out"
grep -q -e '--method PATCH' <<< "$calls" && fail "no alerts: an update was sent: $calls"

# A list that fails fails the run, and nothing is updated.
run FAKE_LIST=$'3\n' FAKE_LIST_FAIL=1
[ "$rc" -ne 0 ] || fail "a failed list passed"
grep -q -e '--method PATCH' <<< "$calls" && fail "a failed list still updated: $calls"

# One update that fails: the others are still assigned, and the run fails.
run FAKE_LIST=$'3\n7\n9\n' FAKE_PATCH_FAIL=7
[ "$rc" -ne 0 ] || fail "a failed update passed"
for n in 3 9; do
  has_call "api --method PATCH repos/owner/repo/code-scanning/alerts/$n -f assignees[]=octocat" \
    || fail "after a failed update, alert $n was not assigned: $calls"
done
grep -q -F "2 assigned, 1 failed" <<< "$out" || fail "a failed update is not counted: $out"

# Anything but a number in the list is refused, not sent on.
run FAKE_LIST=$'3\n../x\n'
[ "$rc" -ne 0 ] || fail "a malformed alert number passed"
grep -q -F "alerts/../x" <<< "$calls" && fail "a malformed alert number was sent: $calls"

# Bad arguments are refused before any call.
for args in "repo octocat" "owner/repo" "owner/repo octocat extra"; do
  : > "$FAKE_LOG"
  # shellcheck disable=SC2086 # the words are the arguments
  if "$script" $args > /dev/null 2>&1; then fail "accepted: $args"; fi
  [ -s "$FAKE_LOG" ] && fail "called gh for: $args"
done

if [ "$failures" -ne 0 ]; then
  echo "assign-alerts.test.sh: $failures failed"
  exit 1
fi
echo "assign-alerts.test.sh: ok"
