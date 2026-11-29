#!/usr/bin/env bash
# Test 6: restarts and crashes, on the github cache. Each mode needs its own cold file
# (E2E_RESTART_PATH_<MODE>, paths on the github cache; defaults are ~130 MB Electron assets).
#   restart   `systemctl restart` 5 s into a cold download the client reads slowly (2 MB/s, so
#             it outlasts the grace period): what the client sees, and whether the file is
#             cached after the restart.
#   orphan    a cold download whose only client leaves at once, then `systemctl restart` while
#             the fetch still runs: is it finished (committed) before the process exits?
#   kill9     `kill -9` while the blob is being written (a file appears in the blob store's
#             tmp/), then systemd restarts it: reconciliation cleans up, the next fetch works.
#   drain     SIGTERM (`systemctl stop`) with 3 cold and 2 cached downloads in flight, read at
#             10 MB/s: they complete within the grace period, and the cold file is cached after.
#   socket    restart under socket activation (cachedaddy.socket) with a client requesting a
#             cached file in a loop: no refused connection. Run it once before installing the
#             socket unit too, as the control (setup-server.sh --socket installs it).
# Needs sudo on the server. Usage: 06-restart.sh <mode>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

declare -A PATHS=(
  [restart]=${E2E_RESTART_PATH_RESTART:-/electron/electron/releases/download/v46.0.0-alpha.14/electron-v46.0.0-alpha.14-linux-x64.zip}
  [orphan]=${E2E_RESTART_PATH_ORPHAN:-/electron/electron/releases/download/v46.0.0-alpha.13/electron-v46.0.0-alpha.13-linux-arm64.zip}
  [kill9]=${E2E_RESTART_PATH_KILL9:-/electron/electron/releases/download/v46.0.0-alpha.14/electron-v46.0.0-alpha.14-linux-arm64.zip}
  [drain]=${E2E_RESTART_PATH_DRAIN:-/electron/electron/releases/download/v46.0.0-alpha.13/electron-v46.0.0-alpha.13-linux-x64.zip}
)
HOT=${E2E_RESTART_HOT:-/electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-x64.zip}
SMALL=${E2E_RESTART_SMALL:-/jqlang/jq/releases/latest/download/jq-linux-amd64}
out=$E2E_OUT/06-restart.txt
log() { echo "$*" | tee -a "$out"; }

# Starts a download on the client in the background: <name> <url> [curl options...].
start_download() {
  on_client "$E2E_CLIENT_DIR/06" "$@" <<'EOF'
dir=$HOME/$1 name=$2 u=$3; shift 3
mkdir -p "$dir"; rm -f "$dir/$name".*
nohup bash -c 'o=$0 u=$1; shift; start=$(date +%s.%N)
  curl -sS "$@" -o "$o.body" -w "%{http_code} %{size_download}" "$u" >"$o.res" 2>"$o.err"; echo $? >"$o.rc"
  echo "$(date +%s.%N) - $start" | bc >"$o.secs"' "$dir/$name" "$u" "$@" </dev/null >/dev/null 2>&1 &
echo $! >"$dir/$name.pid"
EOF
}
# Waits for downloads and prints `name rc status bytes seconds sha256 [error]` for each.
finish_downloads() {
  on_client "$E2E_CLIENT_DIR/06" "$@" <<'EOF'
dir=$HOME/$1; shift
for name in "$@"; do
  while [ ! -f "$dir/$name.secs" ]; do sleep 0.2; done
  printf '%s rc=%s %s %.2fs %s %s\n' "$name" "$(cat "$dir/$name.rc")" "$(cat "$dir/$name.res")" \
    "$(cat "$dir/$name.secs")" "$(sha256sum "$dir/$name.body" | cut -c1-16)" "$(tr '\n' ' ' <"$dir/$name.err")"
  rm -f "$dir/$name.body"
done
EOF
}
# One request: `status bytes sha256-prefix` and the access result.
probe() {
  local since r
  since=$(server_now)
  # shellcheck disable=SC2016 # expanded on the client
  r=$(on_client "$1" <<<'f=$(mktemp); curl -sS -o "$f" -w "%{http_code} %{size_download} " "$1"; sha256sum "$f" | cut -c1-16; rm -f "$f"')
  local result=""
  for _ in 1 2 3 4 5; do # the access line can take a moment to reach the journal
    sleep 1; result=$(access_since "$since" | jq -r '.result' | tail -1); [ -n "$result" ] && break
  done
  echo "$r $result"
}
unit_state() {
  on_server "$E2E_UNIT" <<'EOF'
systemctl show "$1" -p MainPID -p ActiveState -p NRestarts -p ExecMainStatus | paste -sd' ' -
EOF
}
journal_since() { # <since>: the server's log lines other than access lines
  on_server "$E2E_UNIT" "$1" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep -v '"cachedaddy::access"' | cut -c1-400
EOF
}
store_state() {
  on_server <<'EOF'
sudo bash -c 'cd /var/lib/cachedaddy && echo "blobs tmp: $(find blobs/tmp -mindepth 1 2>/dev/null | wc -l) entries ($(find blobs/tmp -mindepth 1 -printf "%P " 2>/dev/null | cut -c1-200)); spool: $(find spool -mindepth 1 | wc -l) files; blobs: $(find blobs/sha256 -type f | wc -l) files, $(du -sb blobs/sha256 | cut -f1) bytes"'
EOF
}

for mode in "$@"; do
  log "== $mode"
  since=$(server_now)
  case $mode in
  restart)
    u=$(url github "${PATHS[restart]}")
    start_download restart "$u" --limit-rate 2M
    sleep 5
    t0=$(date +%s.%N)
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    log "systemctl restart took $(echo "$(date +%s.%N) - $t0" | bc) s; $(unit_state)"
    wait_ready
    log "client: $(finish_downloads restart)"
    log "after restart: $(store_state)"
    log "GET after restart: $(probe "$u")"
    ;;
  orphan)
    u=$(url github "${PATHS[orphan]}")
    # shellcheck disable=SC2016 # expanded on the client
    on_client "$u" <<<'curl -sS -m 1.5 -o /dev/null "$1" 2>/dev/null; true'
    log "client left after 1.5 s; restarting while the fetch runs"
    t0=$(date +%s.%N)
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    log "systemctl restart took $(echo "$(date +%s.%N) - $t0" | bc) s"
    wait_ready
    log "after restart: $(store_state)"
    r=$(probe "$u"); log "GET after restart: $r"
    check "$([[ $r == *" hit" ]]; echo $?)" "orphan: a fetch with no client is finished before exit (next GET: $r)"
    ;;
  kill9)
    u=$(url github "${PATHS[kill9]}")
    start_download kill9 "$u"
    # Kill the moment the blob store starts writing the object (its temporary file appears).
    on_server "$E2E_UNIT" <<'EOF' | tee -a "$out"
pid=$(systemctl show -p MainPID --value "$1")
for _ in $(seq 1 6000); do
  f=$(sudo find /var/lib/cachedaddy/blobs/tmp -mindepth 2 -type f 2>/dev/null | head -1)
  if [ -n "$f" ]; then
    sudo kill -9 "$pid"
    echo "kill -9 $pid while writing $(sudo stat -c '%n %s bytes' "$f")"
    exit 0
  fi
  sleep 0.01
done
echo "no blob write seen in 60 s"
EOF
    sleep 0.5
    log "right after the kill: $(store_state)"
    log "client: $(finish_downloads kill9)"
    sleep 3
    wait_ready
    log "after systemd restarted it: $(unit_state); $(store_state)"
    sleep 2
    r1=$(probe "$u"); log "GET after restart: $r1"
    sleep 2
    r2=$(probe "$u"); log "GET again: $r2"
    log "after: $(store_state)"
    check "$([[ $r1 == 200* ]] && [[ $r2 == *" hit" ]]; echo $?)" "kill9: next fetch [$r1], then [$r2]"
    ;;
  drain)
    u=$(url github "${PATHS[drain]}") hot=$(url github "$HOT")
    for i in 1 2 3; do start_download "cold$i" "$u" --limit-rate 10M; done
    for i in 1 2; do start_download "hot$i" "$hot" --limit-rate 10M; done
    sleep 2
    t0=$(date +%s.%N)
    on_server "$E2E_UNIT" <<<'sudo systemctl stop "$1"'
    took=$(echo "$(date +%s.%N) - $t0" | bc)
    res=$(finish_downloads cold1 cold2 cold3 hot1 hot2)
    log "systemctl stop took $took s"
    log "$res"
    on_server "$E2E_UNIT" <<<'sudo systemctl start "$1"'
    wait_ready
    log "after start: $(store_state)"
    r=$(probe "$u"); log "GET of the cold file after start: $r"
    bad=$(grep -vc 'rc=0 200 ' <<<"$res" || true)
    ok=1; [ "$bad" = 0 ] && ok=0
    check "$ok" "drain: 5 downloads in flight at SIGTERM, $bad failed; stop took $took s; cold file after start: $r"
    check "$([[ $r == *" hit" ]]; echo $?)" "drain: the cold file fetched during the drain is cached after the restart ($r)"
    ;;
  socket)
    small=$(url github "$SMALL")
    probe "$small" >/dev/null
    # shellcheck disable=SC2016 # expanded on the client
    on_client "$E2E_CLIENT_DIR/06" "$small" <<'EOF'
dir=$HOME/$1; mkdir -p "$dir"; rm -f "$dir/loop.txt"
nohup bash -c 'end=$(($(date +%s) + 20)); while [ $(date +%s) -lt $end ]; do curl -sS -o /dev/null -m 10 -w "%{http_code} %{time_total}\n" "$1" 2>&1; sleep 0.02; done >"$0"' "$dir/loop.txt" "$2" </dev/null >/dev/null 2>&1 &
EOF
    sleep 5
    t0=$(date +%s.%N)
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    log "restart took $(echo "$(date +%s.%N) - $t0" | bc) s ($(on_server <<<'systemctl is-active cachedaddy.socket 2>/dev/null || true') socket unit)"
    sleep 17
    res=$(on_client "$E2E_CLIENT_DIR/06" <<<'cat "$HOME/$1/loop.txt"')
    total=$(wc -l <<<"$res"); good=$(grep -c '^200 ' <<<"$res" || true)
    slow=$(awk '$1 == 200 && $2 > 0.5' <<<"$res" | sort -k2 -n | tail -1)
    log "requests: $total, 200: $good, others: $(grep -v '^200 ' <<<"$res" | sort | uniq -c | head -5 | tr '\n' ';'); slowest 200: ${slow:-none}"
    check "$([ "$good" = "$total" ]; echo $?)" "socket: $good/$total requests answered 200 across a restart"
    ;;
  esac
  log "server log ($mode):"
  journal_since "$since" | sed 's/^/  /' | tee -a "$out"
done
