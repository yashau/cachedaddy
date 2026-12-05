# shellcheck shell=bash
# Shared by every end-to-end script. Sourced, never run. The scripts run on an orchestrating
# machine and do all their work on two hosts over SSH: the server (cachedaddy, its admin
# listener, its journal) and the client (curl, mise, npx, the load). See README.md.

set -euo pipefail

: "${E2E_SERVER:?set E2E_SERVER to the SSH target of the server host, e.g. admin@server.example.test}"
: "${E2E_CLIENT:?set E2E_CLIENT to the SSH target of the client host, e.g. admin@client.example.test}"
# The address the client reaches the server at (put in the client's /etc/hosts).
E2E_SERVER_ADDR=${E2E_SERVER_ADDR:-${E2E_SERVER#*@}}
# The caches' names. Each cache has its own name below E2E_DOMAIN, except HashiCorp, which sits
# under /hashicorp on E2E_DOMAIN itself (a path prefix on a shared name).
E2E_DOMAIN=${E2E_DOMAIN:-cache.example.test}
E2E_HOST_GITHUB=${E2E_HOST_GITHUB:-github.$E2E_DOMAIN}
E2E_HOST_CODELOAD=${E2E_HOST_CODELOAD:-codeload.$E2E_DOMAIN}
E2E_HOST_MISE=${E2E_HOST_MISE:-mise-versions.$E2E_DOMAIN}
E2E_HOST_PLAYWRIGHT=${E2E_HOST_PLAYWRIGHT:-playwright.$E2E_DOMAIN}
E2E_HOST_SHARED=${E2E_HOST_SHARED:-$E2E_DOMAIN}
# https (the TLS listener, a certificate the client trusts) or http (the plain listener).
E2E_SCHEME=${E2E_SCHEME:-https}
# The admin listener, as seen on the server itself.
E2E_ADMIN=${E2E_ADMIN:-127.0.0.1:9464}
# The systemd unit cachedaddy runs as.
E2E_UNIT=${E2E_UNIT:-cachedaddy}
# Where results and downloads go on the client (under its home directory).
E2E_CLIENT_DIR=${E2E_CLIENT_DIR:-e2e}
# Logs of this run, on the orchestrating machine.
E2E_OUT=${E2E_OUT:-./e2e-out}
mkdir -p "$E2E_OUT"

# shellcheck disable=SC2034 # used by the scripts that source this
E2E_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

# The URL of `path` on a cache host: `url github /o/r/releases/download/t/f`.
url() {
  local host
  case "$1" in
    github) host=$E2E_HOST_GITHUB ;;
    codeload) host=$E2E_HOST_CODELOAD ;;
    mise) host=$E2E_HOST_MISE ;;
    playwright) host=$E2E_HOST_PLAYWRIGHT ;;
    hashicorp) host="$E2E_HOST_SHARED/hashicorp" ;;
    *) echo "unknown cache $1" >&2; return 1 ;;
  esac
  printf '%s://%s%s\n' "$E2E_SCHEME" "$host" "$2"
}

# Runs the script on standard input on the server or the client, with the arguments given.
# Every variable the remote side needs is passed as an argument. SSH joins its arguments into
# one command line, so each is quoted for the remote shell first.
remote() {
  local target=$1; shift
  ssh -o BatchMode=yes "$target" "bash -s --$(printf ' %q' "$@")"
}
on_server() { remote "$E2E_SERVER" "$@"; }
on_client() { remote "$E2E_CLIENT" "$@"; }

# The Python helpers the scripts start (README.md, *Python helpers*) are mise tasks of this
# repository, run by uv on the Python tests/e2e/.python-version pins, never the host's python3.
# On a host they run from a copy of this checkout's mise.toml, mise.lock and tests/ (the files git
# tracks, as they are in the working tree) in ~/.cache/cachedaddy-e2e/repo, which sync_repo brings
# up to date on each run; the hosts need only mise (tests/lab). On a host, from any directory:
#
#   mise -C ~/.cache/cachedaddy-e2e/repo run --raw -q e2e:<helper> -- <arguments>
#
# `--raw` passes standard input and output through untouched, `-q` adds nothing to them, the exit
# code is the helper's, and the helper runs in the directory mise was started in. The copy's
# mise.local.toml stops `mise run` installing the repository's other tools there (Rust and the
# rest): only uv, which sync_repo installs.
synced_hosts=" "
sync_repo() { # <target>...
  local target
  for target; do
    case $synced_hosts in *" $target "*) continue ;; esac
    git -C "$E2E_DIR/../.." ls-files -z -- mise.toml mise.lock tests |
      tar -C "$E2E_DIR/../.." --null -T - -cf - | zstd -q |
      ssh -o BatchMode=yes "$target" 'set -e
repo=$HOME/.cache/cachedaddy-e2e/repo
mkdir -p "$repo"
if [ -e "$repo.new" ]; then rm -r --one-file-system -- "$repo.new"; fi
mkdir "$repo.new" && zstd -dq | tar -x -C "$repo.new"
rsync -rlc --delete --exclude=/mise.local.toml "$repo.new/" "$repo/"
rm -r --one-file-system -- "$repo.new"
printf "[settings.task]\nrun_auto_install = false\n" > "$repo/mise.local.toml"
cd "$repo"
mise trust -q mise.toml && mise trust -q mise.local.toml
MISE_LOCKED=1 mise install -q aqua:astral-sh/uv
mise run --raw -q e2e:py -- -c "import sys" >/dev/null' || return 1
    synced_hosts+="$target "
  done
}

# Runs a task of this checkout here, on the orchestrating machine (the analysis steps): mise
# installs uv for it if missing, and nothing else.
local_uv=
local_task() { # <task> [arguments]
  local repo
  repo=$(cd "$E2E_DIR/../.." && pwd)
  if [ -z "$local_uv" ]; then MISE_LOCKED=1 mise -C "$repo" install -q aqua:astral-sh/uv && local_uv=1 || return 1; fi
  MISE_TASK_RUN_AUTO_INSTALL=false mise -C "$repo" run --raw -q "$1" -- "${@:2}"
}

# Removes everything a script's own unit installed on the server: the unit (stopped, disabled,
# its file deleted), its configuration /etc/<unit>, binary /usr/local/lib/<unit>, data
# /var/lib/<unit> and system user <unit>, each skipped when missing. Only a `cachedaddy-*` unit:
# the generic tests' `cachedaddy` is 00-setup.sh's, kept between runs.
uninstall_unit() { # <unit>
  on_server "$1" <<'EOF'
set -eu
unit=$1
case $unit in
  cachedaddy-?*) ;;
  *) echo "  refusing to uninstall $unit: not a cachedaddy-* unit" >&2; exit 1 ;;
esac
sudo systemctl disable --now -q "$unit" 2>/dev/null || true
sudo rm -f -- "/etc/systemd/system/$unit.service"
sudo systemctl daemon-reload
for dir in "/etc/$unit" "/usr/local/lib/$unit" "/var/lib/$unit"; do
  if sudo test -d "$dir"; then sudo rm -r --one-file-system -- "$dir"; fi
done
if id "$unit" >/dev/null 2>&1; then sudo userdel "$unit"; fi
echo "  $unit uninstalled"
EOF
}

# Prints the server's /metrics, scraped on the server.
metrics() { ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://$E2E_ADMIN/metrics"; }

# The sum of every series of a metric whose labels match a regex: `metric_sum
# cachedaddy_misses_total 'cache="github"'`.
metric_sum() {
  local name=$1 labels=${2:-}
  awk -v n="$name" -v l="$labels" '
    $1 ~ ("^" n "({|$)") && (l == "" || $1 ~ l) { s += $NF }
    END { printf "%.0f\n", s }'
}

# A snapshot of the counters a test compares before and after: one `name value` per line.
snapshot() {
  local m
  m=$(metrics)
  for name in cachedaddy_hits_total cachedaddy_misses_total cachedaddy_coalesced_total \
    cachedaddy_revalidations_total cachedaddy_not_modified_total cachedaddy_stale_total \
    cachedaddy_negative_hits_total cachedaddy_upstream_bytes_bytes_total \
    cachedaddy_bytes_served_bytes_total cachedaddy_evictions_total \
    cachedaddy_orphans_deleted_total http_client_request_duration_seconds_count; do
    printf '%s %s\n' "$name" "$(metric_sum "$name" "${1:-}" <<<"$m")"
  done
}

# The difference between two snapshots, for the counters that moved.
delta() {
  join <(sort "$1") <(sort "$2") | awk '$3 != $2 { printf "  %s +%.0f\n", $1, $3 - $2 }'
}

# The access lines since a time (`@<epoch>`, from server_now), as JSON, one per line:
# the `fields` object of each.
access_since() {
  on_server "$E2E_UNIT" "$1" <<'EOF'
# systemd's own lines ("Started ...") are not JSON: only the JSON lines go to jq.
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' |
  jq -c 'select(.target? == "cachedaddy::access") | .fields' || true
EOF
}

# Counts access lines (from access_since on stdin) by `result`, e.g. `3 hit`.
by_result() { jq -r '.result' | sort | uniq -c | sed 's/^ *//'; }

# The server's clock, to bracket a test's access lines.
server_now() { echo "@$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)"; }

# Prints PASS or FAIL with a message and records it.
check() {
  local ok=$1; shift
  if [ "$ok" = 0 ]; then echo "PASS $*"; else echo "FAIL $*"; fi | tee -a "$E2E_OUT/checks.txt"
}

# Waits until cachedaddy's admin listener answers /readyz.
wait_ready() {
  on_server "$E2E_ADMIN" <<'EOF'
for _ in $(seq 1 100); do curl -fsS "http://$1/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "cachedaddy is not ready" >&2; exit 1
EOF
}
