#!/usr/bin/env bash
# Test 9: the server's own log and its health endpoints.
#   log     every WARN and ERROR line in the unit's journal since a time (E2E_LOG_SINCE, any
#           `journalctl --since` value; default: the unit's whole journal), counted by message,
#           and every line that is not JSON (systemd's own aside). Each must be traced to a cause.
#   health  /livez, /startupz, /readyz and the key /metrics series; then a drain: a slow cached
#           download in flight, SIGTERM, and /readyz and /livez polled until the process exits
#           (readiness must drop at once, liveness stay up while it drains). Restarts it after.
# Usage: 09-logs.sh [log|health]...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

SINCE=${E2E_LOG_SINCE:-}
SLOW=${E2E_HEALTH_PATH:-/vault/1.18.0/vault_1.18.0_linux_amd64.zip}
out=$E2E_OUT/09-logs.txt
log() { echo "$*" | tee -a "$out"; }

for mode in "${@:-log health}"; do for m in $mode; do
  log "== $m"
  case $m in
  log)
    on_server "$E2E_UNIT" "$SINCE" <<'EOF' | tee -a "$out"
since=(); [ -n "$2" ] && since=(--since "$2")
j=$(journalctl -u "$1" "${since[@]}" -o cat --no-pager)
echo "JSON lines by level:"; grep '^{' <<<"$j" | jq -r '.level' | sort | uniq -c
echo "WARN and ERROR lines:"
grep '^{' <<<"$j" | jq -r 'select(.level == "WARN" or .level == "ERROR") |
  "\(.timestamp[0:19]) \(.level) \(.target): \(.fields.message) \(.fields | del(.message) | tostring | .[0:240])"'
echo "WARN and ERROR by message:"
grep '^{' <<<"$j" | jq -r 'select(.level == "WARN" or .level == "ERROR") | "\(.level) \(.fields.message)"' | sort | uniq -c
echo "Non-JSON lines (systemd's, or stray output), by text:"
grep -v '^{' <<<"$j" | sed -E 's/[0-9]+(\.[0-9]+)?(s|min|ms|M|G)\b/N/g; s/[0-9]+/N/g' | sort | uniq -c | sort -rn | head -25
EOF
    ;;
  health)
    on_server "$E2E_ADMIN" <<'EOF' | tee -a "$out"
for p in livez startupz readyz; do echo "/$p: $(curl -sS -o /dev/null -w '%{http_code}' "http://$1/$p") $(curl -sS "http://$1/$p")"; done
curl -sS "http://$1/metrics" | grep -E '^(process_resident_memory_bytes|process_open_fds|process_threads|cachedaddy_storage_used_bytes\{otel|cachedaddy_orphans_pending_bytes|target_info)' | sed 's/^/  /'
echo "  series: $(curl -sS "http://$1/metrics" | grep -vc '^#'), metric names: $(curl -sS "http://$1/metrics" | grep '^# TYPE' | wc -l)"
EOF
    u=$(url hashicorp "$SLOW")
    on_client "$u" <<<'curl -sS -o /dev/null "$1"; nohup curl -sS --limit-rate 10M -o /dev/null "$1" </dev/null >/dev/null 2>&1 &'
    sleep 2
    on_server "$E2E_UNIT" "$E2E_ADMIN" <<'EOF' | tee -a "$out"
sudo systemctl stop --no-block "$1"
start=$(date +%s.%N)
while pid=$(systemctl show -p MainPID --value "$1"); [ "$pid" != 0 ]; do
  printf '%5.1fs readyz %s livez %s\n' "$(echo "$(date +%s.%N) - $start" | bc)" \
    "$(curl -sS -m 1 -o /dev/null -w '%{http_code}' "http://$2/readyz" 2>/dev/null)" \
    "$(curl -sS -m 1 -o /dev/null -w '%{http_code}' "http://$2/livez" 2>/dev/null)"
  sleep 1
done | awk '{ k = $3 " " $5; if (k != last) { if (prev) print prev; print; prev = "" } else prev = $0; last = k }
  END { if (prev) print prev; print "  (exited)" }'
EOF
    on_server "$E2E_UNIT" <<<'sudo systemctl start "$1"'
    wait_ready
    log "restarted: /readyz $(on_server "$E2E_ADMIN" <<<'curl -sS -w " %{http_code}" "http://$1/readyz"')"
    ;;
  esac
done; done
