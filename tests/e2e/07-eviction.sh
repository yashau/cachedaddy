#!/usr/bin/env bash
# Test 7: eviction, with small limits set on purpose, on a store already holding a few GB from
# the earlier tests.
#   limits  restart with a global budget, per-cache max_size limits, low_water 80, a 30 s pass
#           interval and a 1 m orphan grace (environment overrides in a systemd drop-in, and the
#           github cache's max_size in the configuration file); watch each policy drain to its
#           low-water mark, then the orphans deleted after the grace, and compare the disk with
#           the metrics.
#   budget  fill the HashiCorp cache (no limit of its own) past the global budget: the budget
#           policy evicts the least recently used blobs, in any cache, down to its low-water mark.
#   pinned  a slow download of a github entry, then a reload (SIGHUP) shrinking the github cache
#           below that entry: the streamed entry is left alone while it streams and evicted after;
#           the download completes with the right bytes.
#   clear   remove the drop-in and the github max_size again, and restart.
# Needs sudo on the server; the configuration at E2E_CONFIG on the server. Usage: 07-eviction.sh <mode>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

E2E_CONFIG=${E2E_CONFIG:-/etc/cachedaddy/config.toml}
DATA=${E2E_DATA:-/var/lib/cachedaddy}
BUDGET=${E2E_EVICT_BUDGET:-1200MiB}
GITHUB_MAX=${E2E_EVICT_GITHUB_MAX:-1000MiB}
PLAYWRIGHT_MAX=${E2E_EVICT_PLAYWRIGHT_MAX:-400MiB}
GITHUB_SHRINK=${E2E_EVICT_GITHUB_SHRINK:-100MiB}
STREAM=${E2E_EVICT_STREAM:-}
FILL=${E2E_EVICT_FILL:-/vault/1.18.0/vault_1.18.0_linux_amd64.zip /nomad/1.9.0/nomad_1.9.0_linux_amd64.zip}
out=$E2E_OUT/07-eviction.txt
log() { echo "$*" | tee -a "$out"; }

usage() { # storage per cache from /metrics, the orphans pending, and the disk
  local m
  m=$(metrics)
  printf 'metrics: total %s, orphans %s; ' "$(metric_sum cachedaddy_storage_used_bytes '_bytes.otel' <<<"$m")" \
    "$(metric_sum cachedaddy_orphans_pending_bytes <<<"$m")"
  for c in github playwright hashicorp codeload mise-versions; do
    printf '%s %s; ' "$c" "$(metric_sum cachedaddy_storage_used_bytes "cache=\"$c\"" <<<"$m")"
  done
  printf 'evictions: '
  grep '^cachedaddy_evictions_total' <<<"$m" | sed -E 's/.*cache="([^"]*)".*reason="([^"]*)".*} /\1\/\2=/' | tr '\n' ' '
  printf '; deleted orphans %s; ' "$(metric_sum cachedaddy_orphans_deleted_total <<<"$m")"
  on_server "$DATA" <<<'printf "disk: %s bytes in %s files\n" "$(sudo du -sb "$1/blobs/sha256" | cut -f1)" "$(sudo find "$1/blobs/sha256" -type f | wc -l)"'
}
set_github_max() { # <size or none>: the github cache's max_size in the configuration file
  on_server "$E2E_CONFIG" "$1" <<'EOF'
# The line after `name = "github"` becomes `max_size = "<size>"` (or goes, for none); the file is
# rewritten in place, so it keeps its owner and mode.
new=$(sudo awk -v size="$2" '
skip { skip = 0; if (/^max_size = "[^"]*"$/) next }
{ print }
$0 == "name = \"github\"" { skip = 1; if (size != "none") printf "max_size = \"%s\"\n", size }' "$1")
printf '%s\n' "$new" | sudo tee "$1" >/dev/null
sudo grep -A1 'name = "github"' "$1"
EOF
}

for mode in "$@"; do
  log "== $mode"
  prev=0 # each mode's samples count from its own start
  case $mode in
  limits)
    log "before: $(usage)"
    on_server "$E2E_UNIT" "$BUDGET" "$PLAYWRIGHT_MAX" <<'EOF'
sudo install -d "/etc/systemd/system/$1.service.d"
printf '[Service]\nEnvironment=CACHEDADDY_LIMITS__MAX_SIZE=%s\nEnvironment=CACHEDADDY_CACHE__PLAYWRIGHT__MAX_SIZE=%s\nEnvironment=CACHEDADDY_EVICTION__LOW_WATER=80\nEnvironment=CACHEDADDY_EVICTION__INTERVAL=30s\nEnvironment=CACHEDADDY_EVICTION__ORPHAN_GRACE=1m\n' "$2" "$3" |
  sudo tee "/etc/systemd/system/$1.service.d/eviction.conf" >/dev/null
sudo systemctl daemon-reload
EOF
    set_github_max "$GITHUB_MAX" | tee -a "$out"
    since=$(server_now)
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    wait_ready
    for t in 5 35 70 100; do
      sleep $((t - prev)); prev=$t
      log "t=${t}s: $(usage)"
    done
    log "server log:"
    on_server "$E2E_UNIT" "$since" <<<'journalctl -u "$1" --since "$2" -o cat --no-pager | grep -v "cachedaddy::access" | grep -iv "^Start\|^Stop\|Deactivated\|Consumed" | cut -c1-300' | sed 's/^/  /' | tee -a "$out"
    ;;
  budget)
    log "before: $(usage)"
    since=$(server_now)
    for p in $FILL; do
      log "fill $p: $(on_client "$(url hashicorp "$p")" <<<'curl -sS -o /dev/null -w "%{http_code} %{size_download}" "$1"')"
    done
    for t in 5 35 70 100; do
      sleep $((t - prev)); prev=$t
      log "t=${t}s after the fill: $(usage)"
    done
    ;;
  pinned)
    # The streamed entry: the given path, else the github cache's most recently used entry.
    stream=${STREAM:-/electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-x64.zip}
    u=$(url github "$stream")
    log "streaming $u at 2 MB/s, then shrinking the github cache to $GITHUB_SHRINK"
    on_client "$E2E_CLIENT_DIR/07" "$u" <<'EOF'
dir=$HOME/$1; mkdir -p "$dir"; rm -f "$dir"/pinned.*
nohup bash -c 'curl -sS --limit-rate 2M -o "$0.body" -w "%{http_code} %{size_download} %{time_total}" "$1" >"$0.res" 2>&1; sha256sum "$0.body" | cut -c1-16 >"$0.sum"; rm -f "$0.body"' "$dir/pinned" "$2" </dev/null >/dev/null 2>&1 &
EOF
    sleep 3
    since=$(server_now)
    set_github_max "$GITHUB_SHRINK" | tee -a "$out"
    on_server "$E2E_UNIT" <<<'sudo systemctl reload "$1"'
    for t in 10 40 70; do
      sleep $((t - prev)); prev=$t
      log "t=${t}s after the reload: $(usage)"
    done
    # shellcheck disable=SC2016
    while ! on_client "$E2E_CLIENT_DIR/07" <<<'test -f "$HOME/$1/pinned.sum"'; do sleep 5; done
    res=$(on_client "$E2E_CLIENT_DIR/07" <<<'echo "$(cat "$HOME/$1/pinned.res") sha256 $(cat "$HOME/$1/pinned.sum")"')
    log "streamed download: $res"
    sleep 40
    log "40 s after it ended: $(usage)"
    log "server log:"
    on_server "$E2E_UNIT" "$since" <<<'journalctl -u "$1" --since "$2" -o cat --no-pager | grep -v "cachedaddy::access" | cut -c1-300' | sed 's/^/  /' | tee -a "$out"
    log "access lines for the streamed path:"
    access_since "$since" | jq -c --arg p "$stream" 'select(.path == $p) | {result, status, bytes, complete, duration_ms}' | tee -a "$out"
    ;;
  clear)
    on_server "$E2E_UNIT" <<<'sudo rm -f "/etc/systemd/system/$1.service.d/eviction.conf"; sudo systemctl daemon-reload'
    set_github_max none | tee -a "$out"
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    wait_ready
    log "cleared: $(usage)"
    ;;
  esac
done
