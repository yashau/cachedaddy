#!/usr/bin/env bash
# Big transfers (AGENTS.md, *Performance*, targets 1 and 3): multi-gigabyte files filled cold and
# served warm, with a probe of small requests running beside them, whose latency must not suffer.
# No internet: the origin is an nginx this script starts on the origin host (E2E_ORIGIN, default
# the client) serving random files it makes.
#
#   setup    the origin: LOAD_BIG_FILES files of LOAD_BIG_GB GB and a 10 KiB one, nginx on
#            LOAD_BIG_ORIGIN_PORT; the server: its own unit (E2E_UNIT, default cachedaddy-big) on
#            LOAD_BIG_PORT, one generic cache in front of the origin, on an empty store; the small
#            file fetched once, so the probe hits
#   ceiling  the server downloading a big file straight from the origin (curl to /dev/null): what
#            the link and the origin allow, the bar for a fill
#   fill     the first big file cold through the cache alone, then the others cold at once, while
#            the probe runs: MB/s, the server's CPU per MB, and the probe's p50/p99/max
#   hit      the same files warm, one stream and LOAD_BIG_STREAMS at once, with the probe; every
#            body checked by SHA-256 against the origin's
#   clean    stops nginx and the unit, deletes the files on both hosts
# Usage: big.sh setup ceiling fill hit clean
#
# Every line is also a JSON object in results.jsonl: {"phase", "label", "streams", "bytes",
# "seconds", "mb_per_s", "server_cpu_s", "mb_per_cpu_s", "probe": {"p50_ms", "p99_ms",
# "max_ms", "n"}}. Checks: every transfer whole and right, and the probe's p99 during each
# phase under LOAD_P99_MS (default 50).
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-big}
LOAD_BIG_ADMIN=${LOAD_BIG_ADMIN:-127.0.0.1:28220}
export E2E_ADMIN=$LOAD_BIG_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
ORIGIN=${E2E_ORIGIN:-$E2E_CLIENT}
ORIGIN_ADDR=${E2E_ORIGIN_ADDR:-${ORIGIN#*@}}
ORIGIN_PORT=${LOAD_BIG_ORIGIN_PORT:-18220}
PORT=${LOAD_BIG_PORT:-18221}
GB=${LOAD_BIG_GB:-4}
FILES=${LOAD_BIG_FILES:-4}
STREAMS=${LOAD_BIG_STREAMS:-16}
P99_MS=${LOAD_P99_MS:-50}
NAME=big.load.example.test
ORIGIN_DIR=load-big-origin
CLIENT_DIR=load-big
holds() { if "$@"; then echo 0; else echo 1; fi; }
on_origin() { remote "$ORIGIN" "$@"; }

setup() {
  record_run "$@"
  on_origin "$ORIGIN_DIR" "$GB" "$FILES" "$ORIGIN_PORT" <<'EOF'
set -eu
dir=$HOME/$1 gb=$2 files=$3 port=$4
mkdir -p "$dir/files"
if [ -f "$dir/nginx.pid" ]; then nginx -p "$dir" -c "$dir/nginx.conf" -s stop 2>/dev/null || true; sleep 1; fi
# Random bytes (incompressible), made once and kept: AES-CTR over zeros is faster than urandom.
for i in $(seq 1 "$files"); do
  f=$dir/files/big-$i.bin
  if [ "$(stat -c %s "$f" 2>/dev/null || echo 0)" != $((gb * 1024 * 1024 * 1024)) ]; then
    head -c $((gb * 1024 * 1024 * 1024)) /dev/zero |
      openssl enc -aes-128-ctr -nosalt -pass "pass:$i$(date +%s%N)" -pbkdf2 >"$f.new"
    mv "$f.new" "$f"
  fi
done
head -c 10240 /dev/urandom >"$dir/files/small.bin"
(cd "$dir/files" && sha256sum ./*.bin >"$dir/SHA256SUMS")
cat >"$dir/nginx.conf" <<NGINX
worker_processes 4;
pid $dir/nginx.pid;
error_log $dir/error.log;
events { worker_connections 4096; }
http {
    access_log off;
    sendfile on;
    tcp_nopush on;
    keepalive_requests 100000;
    types { }
    default_type application/octet-stream;
    client_body_temp_path $dir/tmp;
    server {
        listen $port;
        location /files/ { alias $dir/files/; }
    }
}
NGINX
mkdir -p "$dir/tmp"
nginx -p "$dir" -c "$dir/nginx.conf" 2>&1 | grep -v 'could not open error log' || true
echo "origin: $files x $gb GB and small.bin on :$port"
EOF
  on_server "$E2E_UNIT" "$BINARY" "$PORT" "$LOAD_BIG_ADMIN" "http://$ORIGIN_ADDR:$ORIGIN_PORT/files" "$NAME" <<'EOF'
set -eu
unit=$1 binary=$HOME/$2 port=$3 admin=$4 upstream=$5 name=$6 conf=/etc/$1 data=/var/lib/$1
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" -m 0750 "$conf" "$data"
cat >"$conf/config.toml" <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
address = "[::]:$port"

[[cache]]
name = "files"
type = "http"
hosts = ["$name"]
path_prefix = "/files"
upstream = "$upstream"
paths = ["/**"]
class = "immutable"

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
"$binary" check-config --config "$conf/config.toml" >/dev/null
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p LimitNOFILE=65536 \
  "$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
EOF
  on_server "$E2E_UNIT" <<<'cat "/etc/$1/config.toml"' >"$LOAD_RUN/config.toml"
  on_client "$CLIENT_DIR" <<<'mkdir -p "$HOME/$1"'
  on_client "http://$E2E_SERVER_ADDR:$PORT/files/small.bin" "$NAME" <<<'curl -fsS -o /dev/null -H "Host: $2" "$1"'
  log "setup: origin $ORIGIN_ADDR:$ORIGIN_PORT ($FILES x $GB GB), $E2E_UNIT on :$PORT"
}

cpu_s() { on_server "$E2E_UNIT" <<<'awk -v hz="$(getconf CLK_TCK)" "{ printf \"%.2f\n\", (\$14 + \$15) / hz }" "/proc/$(systemctl show -p MainPID --value "$1")/stat"'; }

# Downloads <urls> on the client at once with a probe of small requests running; prints a JSON
# object. The probe: 4 keep-alive clients fetching the small file in a loop until the downloads end.
transfer() { # <label> <host header> <checksums: 1|0> <url>...
  local label=$1 host=$2 verify=$3; shift 3
  on_client "$CLIENT_DIR" "http://$E2E_SERVER_ADDR:$PORT/files/small.bin" "$host" "$verify" "$@" <<'EOF'
set -eu
dir=$HOME/$1 small=$2 host=$3 verify=$4; shift 4
cd "$dir"; rm -f probe.* big.* small.cfg stop
# Rounds of 100 keep-alive requests until `stop` appears: never killed mid-request, so a
# failed request is a real one.
for _ in $(seq 100); do printf 'url = "%s"\noutput = "/dev/null"\n' "$small"; done >small.cfg
probe=()
for c in 1 2 3 4; do
  (while [ ! -e stop ]; do curl -s -H "Host: $host" -K small.cfg -w '%{time_total} %{http_code}\n' >>"probe.$c" || break; done) &
  probe+=($!)
done
sleep 1
start=$(date +%s.%N); i=0; pids=()
for u in "$@"; do
  i=$((i + 1))
  if [ "$verify" = 1 ]; then
    (curl -fsS -H "Host: $host" "$u" | sha256sum | cut -d' ' -f1 >"big.$i.sum"; echo "$u" >"big.$i.url") &
  else
    (curl -fsS -H "Host: $host" -o /dev/null -w '%{size_download}\n' "$u" >"big.$i.size") &
  fi
  pids+=($!)
done
rc=0; for p in "${pids[@]}"; do wait "$p" || rc=1; done
end=$(date +%s.%N)
touch stop
for p in "${probe[@]}"; do wait "$p" || true; done
lat=$(cat probe.* | awk '$2 == 200 { print $1 }' | sort -n | awk '{ a[NR] = $1 } END { if (NR == 0) { print "{}"; exit } printf "{\"n\":%d,\"p50_ms\":%.1f,\"p99_ms\":%.1f,\"max_ms\":%.1f}", NR, a[int(NR * 0.5) + 1] * 1000, a[int(NR * 0.99) + 1] * 1000, a[NR] * 1000 }')
bad=$(cat probe.* | awk '$2 != 200' | wc -l)
sums=""; for f in big.*.sum; do [ -e "$f" ] && sums="$sums$(cat "${f%.sum}.url" | sed 's|.*/||') $(cat "$f");"; done
printf '{"rc":%d,"seconds":%.3f,"probe":%s,"probe_failed":%d,"sums":"%s"}\n' "$rc" "$(echo "$end - $start" | bc)" "$lat" "$bad" "$sums"
EOF
}

# One measured transfer: logs, records and checks it.
measure() { # <phase> <label> <verify> <url>...
  local phase=$1 label=$2 verify=$3 before after out bytes n
  shift 3
  n=$#
  bytes=$((n * GB * 1024 * 1024 * 1024))
  before=$(cpu_s)
  out=$(transfer "$label" "$NAME" "$verify" "$@")
  after=$(cpu_s)
  out=$(jq -c --arg phase "$phase" --arg label "$label" --argjson streams "$n" --argjson bytes "$bytes" \
    --argjson cpu "$(echo "$after - $before" | bc)" \
    '{phase: $phase, label: $label, streams: $streams, bytes: $bytes, seconds, mb_per_s: (($bytes / 1e6 / .seconds) | floor),
      server_cpu_s: $cpu, mb_per_cpu_s: (if $cpu > 0 then ($bytes / 1e6 / $cpu | floor) else null end), probe, probe_failed, rc, sums}' <<<"$out")
  result "$(jq -c 'del(.sums)' <<<"$out")"
  log "$(jq -r '"\(.phase) \(.label): \(.streams) x \(.bytes / .streams / 1073741824) GiB in \(.seconds | . * 10 | floor / 10) s, \(.mb_per_s) MB/s, \(.mb_per_cpu_s) MB per CPU-s; probe p50 \(.probe.p50_ms) p99 \(.probe.p99_ms) max \(.probe.max_ms) ms (n=\(.probe.n), \(.probe_failed) failed)"' <<<"$out")"
  check "$(holds [ "$(jq .rc <<<"$out")" = 0 ])" "big $phase $label: every transfer completed"
  check "$(jq -e --argjson m "$P99_MS" '.probe.p99_ms < $m and .probe_failed == 0' <<<"$out" >/dev/null && echo 0 || echo 1)" \
    "big $phase $label: small requests' p99 under $P99_MS ms beside it ($(jq .probe.p99_ms <<<"$out") ms)"
  if [ "$verify" = 1 ]; then
    local want got f
    for f in $(jq -r '.sums' <<<"$out" | tr ';' '\n' | cut -d' ' -f1 | sort -u); do
      want=$(on_origin "$ORIGIN_DIR" "$f" <<<'grep " ./$2$" "$HOME/$1/SHA256SUMS" | cut -d" " -f1')
      got=$(jq -r '.sums' <<<"$out" | tr ';' '\n' | awk -v f="$f" '$1 == f { print $2 }' | sort -u)
      check "$(holds [ "$got" = "$want" ])" "big $phase $label: $f has the origin's SHA-256"
    done
  fi
}

ceiling() {
  local out
  out=$(on_server "http://$ORIGIN_ADDR:$ORIGIN_PORT/files/big-1.bin" <<<'curl -fsS -o /dev/null -w "%{size_download} %{time_total}\n" "$1"')
  read -r bytes secs <<<"$out"
  result "{\"phase\":\"ceiling\",\"label\":\"origin to server, direct\",\"streams\":1,\"bytes\":$bytes,\"seconds\":$secs,\"mb_per_s\":$(echo "$bytes / 1000000 / $secs" | bc)}"
  log "ceiling: origin to server directly, $(echo "$bytes / 1000000 / $secs" | bc) MB/s (the bar for a fill)"
}

fill() {
  measure fill "1x cold" 0 "http://$E2E_SERVER_ADDR:$PORT/files/big-1.bin"
  [ "$FILES" -gt 1 ] || return 0
  local list=() i
  for i in $(seq 2 "$FILES"); do list+=("http://$E2E_SERVER_ADDR:$PORT/files/big-$i.bin"); done
  measure fill "$((FILES - 1))x cold" 0 "${list[@]}"
}

hit() {
  measure hit "1x warm" 1 "http://$E2E_SERVER_ADDR:$PORT/files/big-1.bin"
  local list=() i
  for i in $(seq 1 "$STREAMS"); do list+=("http://$E2E_SERVER_ADDR:$PORT/files/big-$(((i - 1) % FILES + 1)).bin"); done
  measure hit "${STREAMS}x warm" 1 "${list[@]}"
}

clean() {
  uninstall_unit "$E2E_UNIT"
  on_origin "$ORIGIN_DIR" <<'EOF'
dir=$HOME/$1
if [ -f "$dir/nginx.pid" ]; then nginx -p "$dir" -c "$dir/nginx.conf" -s stop 2>/dev/null || true; fi
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
EOF
  on_client "$CLIENT_DIR" <<<'if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "$HOME/$1"; fi'
  log "clean: unit removed, origin stopped, files deleted"
}

for step in "$@"; do
  case $step in
    setup | ceiling | fill | hit | clean) log "== big $step"; "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
