#!/usr/bin/env bash
# Test 8: warm throughput from the server to the client, against iperf3 between them as the
# ceiling, and the server's memory and CPU meanwhile.
#   iperf3 from the server to the client (one stream and 8), then one large cached file
#   (best of 3) and N parallel downloads of it (default 32), over plain HTTP and over HTTPS,
#   bodies to /dev/null. The server is sampled with pidstat, the client with mpstat.
# Needs iperf3 on both hosts and sysstat (pidstat, mpstat). Usage: 08-throughput.sh
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

FILE=${E2E_THROUGHPUT_PATH:-/electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-x64.zip}
N=${E2E_THROUGHPUT_CLIENTS:-32}
out=$E2E_OUT/08-throughput.txt
log() { echo "$*" | tee -a "$out"; }

iperf() { # <parallel streams>
  on_server <<<'iperf3 -s -1 -D; sleep 0.5'
  on_client "$E2E_SERVER_ADDR" "$1" <<<'iperf3 -c "$1" -R -P "$2" -t 10 -J | jq -r ".end.sum_received.bits_per_second / 1e9 | \"\(. * 1000 | round / 1000) Gbit/s\""'
}
sample_start() {
  # The unit's own process: `pidof cachedaddy` names every script's unit running beside it too.
  on_server "$E2E_UNIT" <<<'nohup pidstat -h -r -u -p "$(systemctl show -p MainPID --value "$1")" 1 >e2e-pidstat-08.txt 2>&1 </dev/null &'
  on_client <<<'nohup mpstat 1 >e2e-mpstat-08.txt 2>&1 </dev/null &'
}
sample_stop() {
  on_server <<'EOF'
pkill -INT -x pidstat; sleep 0.3
awk '/^#/ { for (i = 1; i <= NF; i++) { if ($i == "RSS") r = i - 1; if ($i == "%CPU") c = i - 1; if ($i == "%usr") u = i - 1; if ($i == "%system") y = i - 1 } next }
  r && NF > r && $c > 5 { if ($r > mr) mr = $r; s += $c; su += $u; sy += $y; n++; if ($c > mc) mc = $c }
  END { if (n) printf "server: peak RSS %.1f MiB, CPU (busy seconds) mean %.0f%% (usr %.0f%%, sys %.0f%%), peak %.0f%% of 400%%", mr / 1024, s / n, su / n, sy / n, mc }' e2e-pidstat-08.txt
EOF
  on_client <<'EOF'
pkill -INT -x mpstat; sleep 0.3
awk '/%idle/ { for (i = 1; i <= NF; i++) if ($i == "%idle") c = i; next } c && $0 !~ /Average/ && NF >= c && $c < 90 { s += 100 - $c; n++ } END { if (n) printf "; client: busy %.0f%% of its CPUs over %d s\n", s / n, n; else print "" }' e2e-mpstat-08.txt
EOF
}

log "iperf3 server -> client: 1 stream $(iperf 1), 8 streams $(iperf 8)"
for scheme in http https; do
  u=$(E2E_SCHEME=$scheme url github "$FILE")
  # Warm it (the first run of this test fetches it once from upstream).
  on_client "$u" <<<'curl -sS -o /dev/null "$1"'
  single=$(on_client "$u" <<'EOF'
for _ in 1 2 3; do curl -sS -o /dev/null -w '%{speed_download} %{time_total}\n' "$1"; done | sort -n | tail -1
EOF
  )
  read -r bps secs <<<"$single"
  log "$scheme single: best of 3 $(awk -v b="$bps" 'BEGIN { printf "%.0f MB/s (%.2f Gbit/s)", b / 1e6, b * 8 / 1e9 }') in $secs s"
  sample_start
  par=$(on_client "$u" "$N" <<'EOF'
start=$(date +%s.%N)
for _ in $(seq 1 "$2"); do curl -sS -o /dev/null -w '%{size_download} %{http_code}\n' "$1" & done | sort | uniq -c
wait
echo "wall $(echo "$(date +%s.%N) - $start" | bc)"
EOF
  )
  bytes=$(awk '$3 == 200 { s += $1 * $2 } END { print s }' <<<"$par")
  wall=$(awk '/^wall/ { print $2 }' <<<"$par")
  log "$scheme $N parallel: $(awk -v b="$bytes" -v w="$wall" 'BEGIN { printf "%.2f GB in %.2f s = %.0f MB/s (%.2f Gbit/s)", b / 1e9, w, b / w / 1e6, b * 8 / w / 1e9 }'); answers: $(grep -v wall <<<"$par" | tr '\n' ' ')"
  log "  $(sample_stop)"
done
log "memory cap ([limits] memory): $(on_server <<<'sudo grep -A3 "^\[limits\]" /etc/cachedaddy/config.toml | grep memory')"
