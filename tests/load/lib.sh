# shellcheck shell=bash
# Shared by the load and performance scripts. Sourced, never run. It sources the end-to-end
# tests' lib.sh (on_server, on_client, check, uninstall_unit, ...: tests/e2e/README.md) and gives
# each run a directory of its own with what is needed to compare it with another:
#
#   tests/load/runs/<UTC time>-<script>-<commit>/   (LOAD_RUN overrides)
#     meta.json     the commit of this checkout and of the server's binary, the script and its
#                   arguments, every E2E_* and LOAD_* variable, and per host: CPU model, count and
#                   flags, memory, kernel, OS and the versions of the tools the script uses
#     checks.txt    every PASS and FAIL
#     results.txt   the script's table, as it printed it
#     results.jsonl one JSON object per measurement (the script documents its fields)
#     ...           the configuration used and the raw samples, as each script says
#
# Secrets never go in it: tokens, keys and passwords stay on the hosts or in LOAD_STATE.
# Remote snippets are single-quoted on purpose: they expand on the hosts.
# shellcheck disable=SC2016
set -euo pipefail
LOAD_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
LOAD_SCRIPT=$(basename "$0" .sh)
LOAD_COMMIT=$(git -C "$LOAD_DIR" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)
if [ -z "${LOAD_RUN:-}" ]; then
  LOAD_RUN=$LOAD_DIR/runs/$(date -u +%Y%m%dT%H%M%SZ)-$LOAD_SCRIPT-$LOAD_COMMIT
fi
export E2E_OUT=$LOAD_RUN
mkdir -p "$LOAD_RUN"
# A lock file on the client that a script's heavy client steps hold (`flock`), for a client other
# runs share; none by default. Each script's header says which steps take it.
LOAD_CLIENT_LOCK=${LOAD_CLIENT_LOCK:-}
# shellcheck source=../e2e/lib.sh
. "$LOAD_DIR/../e2e/lib.sh"

# Prints a host's facts as one JSON object (run on the host). `python` is the one the scripts'
# helpers run on (the e2e:py task of the host's copy of this repository, tests/e2e/README.md,
# *Python helpers*): its version and executable, not the host's python3.
# shellcheck disable=SC2016 # expands on the host
HOST_FACTS='
. /etc/os-release
flags=$(grep -m1 "^flags" /proc/cpuinfo | tr " " "\n" | grep -xE "aes|pclmulqdq|vaes|vpclmulqdq|avx|avx2|avx512f|sha_ni|bmi2|adx" | sort | tr "\n" " ")
v() { "$@" 2>&1 | head -1 | tr -d "\"\\\\" || true; }
printf "{\"hostname\":\"%s\",\"os\":\"%s\",\"kernel\":\"%s\",\"cpu\":\"%s\",\"cpus\":%s,\"cpu_flags\":\"%s\",\"mem_kib\":%s,\"tools\":{\"curl\":\"%s\",\"nginx\":\"%s\",\"python\":\"%s\",\"node\":\"%s\",\"openssl\":\"%s\"}}\n" \
  "$(hostname)" "$PRETTY_NAME" "$(uname -r)" "$(sed -n "s/^model name\t: //p" /proc/cpuinfo | head -1)" "$(nproc)" "${flags% }" \
  "$(awk "/^MemTotal:/ {print \$2}" /proc/meminfo)" "$(v curl --version)" "$(v nginx -v)" "$(v mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -c "import platform, sys; print(platform.python_version(), sys.executable)")" \
  "$(PATH=$HOME/.local/share/mise/shims:$PATH v node --version)" "$(v openssl version)"
'

# Writes meta.json. The server's binary commit is a COMMIT file beside the binary, else
# ~/cachedaddy/COMMIT (tests/lab's `source` step writes it), and the binary's own --version.
# Arguments: the script's arguments.
record_run() {
  local server client binary
  sync_repo "$E2E_SERVER" "$E2E_CLIENT" || return 1 # the helpers' Python, for HOST_FACTS
  server=$(on_server <<<"$HOST_FACTS")
  client=$(on_client <<<"$HOST_FACTS")
  binary=$(on_server "${E2E_BINARY:-cachedaddy/target/release/cachedaddy}" <<<'
printf "{\"version\":\"%s\",\"commit\":\"%s\"}\n" "$("$HOME/$1" version 2>/dev/null | head -1)" "$(cat "$(dirname "$HOME/$1")/COMMIT" 2>/dev/null || cat "$HOME/cachedaddy/COMMIT" 2>/dev/null)"')
  {
    printf '{"script":"%s","args":%s,"started":"%s","checkout_commit":"%s",' "$LOAD_SCRIPT" \
      "$(printf '%s\n' "$@" | jq -R . | jq -cs .)" "$(date -u +%FT%TZ)" "$(git -C "$LOAD_DIR" rev-parse HEAD 2>/dev/null)"
    printf '"dirty":%s,"binary":%s,"server":%s,"client":%s,"env":%s}\n' \
      "$(git -C "$LOAD_DIR" diff --quiet HEAD -- 2>/dev/null && echo false || echo true)" "$binary" "$server" "$client" \
      "$(env | grep -E '^(E2E|LOAD)_' | grep -vE 'TOKEN|SECRET|PASSWORD|KEY=' | sort | jq -R 'capture("^(?<k>[^=]*)=(?<v>.*)$")' | jq -cs 'map({(.k): .v}) | add // {}')"
  } | jq . >"$LOAD_RUN/meta.json"
  echo "run directory: $LOAD_RUN"
}

# Appends one measurement to results.jsonl: `result <json object>`.
result() { jq -c . <<<"$1" >>"$LOAD_RUN/results.jsonl"; }

# Prints and keeps a line of the results table.
log() { echo "$*" | tee -a "$LOAD_RUN/results.txt"; }
