#!/usr/bin/env bash
# Warm-hit serving cost against nginx: how many bytes each serves per CPU-second of the server,
# on the same host, file and certificate. No internet: the origin is the nginx it starts.
#   setup    a test CA and certificate, a 1 GB and a 10 KiB file, nginx (origin on loopback,
#            plain and TLS listeners serving the same files) and cachedaddy on its own unit in
#            front of the origin; the files fetched once through it and checked by SHA-256
#   matrix   nginx, then cachedaddy: the large file over plain HTTP, TLS with AES-256-GCM, TLS
#            with ChaCha20-Poly1305 (HTTP/1.1) and TLS by default over HTTP/2, one stream and N
#            at once (default 32); the small file N at once over plain HTTP and TLS. Per run: MB/s,
#            requests/s, the server process's cores, MB and requests per CPU-second; and the
#            suite each negotiates by default
#   latency  the small file's p50/p99/max, four clients kept alive, alone and while N large
#            downloads run, over TLS and plain HTTP, for both servers
#   profile  perf record of cachedaddy (`perf`, frame pointers in the binary give whole stacks)
#            for N large TLS downloads, N large plain ones and the small file; flame graphs when
#            `inferno-flamegraph` and `inferno-collapse-perf` are on the server's PATH
#   stop     stop nginx, remove the unit, its data and the client's files
# Usage: serve.sh setup matrix latency profile stop
#
# The server (E2E_SERVER) needs nginx (Ubuntu's nginx-light is enough; tests/lab's server role
# installs it), openssl and curl, perf for `profile` and passwordless sudo; the client
# (E2E_CLIENT) curl and openssl. It binds the ports below on the server and writes only its unit's
# /etc/<unit> and /var/lib/<unit>, and a directory on the client. The CPU is the server's: read
# where the client is stronger than the server, or the client's own TLS caps what is measured
# (with no carry-less multiply, OpenSSL decrypts AES-GCM at about 450 MB/s per core). design.md,
# *Serving a hit*, has the numbers this was written to produce.
# Variables: lib.sh's (E2E_SERVER, E2E_CLIENT, E2E_SERVER_ADDR, the run directory) and
# E2E_BINARY (the cachedaddy binary on the server, relative to the SSH user's home; a release
# build, with frame pointers for whole stacks in `profile`), and the LOAD_SERVE_* below. The run
# directory (lib.sh) gets meta.json, config.toml, checks.txt, results.txt, results.jsonl and the
# profiles (serve-<name>.top and .svg).
# results.jsonl: one object per `matrix` run {"phase": "matrix", "server", "label", "parallel",
# "requests", "bytes", "seconds", "cores", "mb_per_s", "req_per_s", "mb_per_cpu_s",
# "req_per_cpu_s", "not_200"}, per server {"phase": "suite", "server", "negotiated"}, and per
# `latency` line {"phase": "latency", "label", "p50_ms", "p99_ms", "max_ms"}.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016

# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

SERVER_ADDR=$E2E_SERVER_ADDR
BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
UNIT=${LOAD_SERVE_UNIT:-cachedaddy-serve}
PORT=${LOAD_SERVE_PORT:-18160}
TLS_PORT=${LOAD_SERVE_TLS_PORT:-18161}
ADMIN=${LOAD_SERVE_ADMIN:-127.0.0.1:28160}
ORIGIN_PORT=${LOAD_SERVE_ORIGIN_PORT:-18170}
NGINX_PORT=${LOAD_SERVE_NGINX_PORT:-18180}
NGINX_TLS_PORT=${LOAD_SERVE_NGINX_TLS_PORT:-18181}
DATA=${LOAD_SERVE_DATA:-/var/lib/$UNIT}
CONF=${LOAD_SERVE_CONF:-/etc/$UNIT}
NAME=${LOAD_SERVE_NAME:-serve.load.test}
BIG_MB=${LOAD_SERVE_BIG_MB:-1000}
N=${LOAD_SERVE_CLIENTS:-32}
SMALL_REQUESTS=${LOAD_SERVE_SMALL_REQUESTS:-1000}
CLIENT_DIR=${LOAD_SERVE_CLIENT_DIR:-load-serve}

setup() {
  on_server "$UNIT" "$DATA" "$CONF" "$BINARY" "$NAME" "$BIG_MB" "$PORT" "$TLS_PORT" "$ADMIN" \
    "$ORIGIN_PORT" "$NGINX_PORT" "$NGINX_TLS_PORT" <<'EOF'
set -eu
unit=$1 data=$2 conf=$3 binary=$4 name=$5 big=$6 port=$7 tls=$8 admin=$9 origin=${10}
nport=${11} ntls=${12}
command -v nginx >/dev/null || { echo "nginx is not installed on the server" >&2; exit 1; }
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if [ -f "$data/nginx.pid" ]; then sudo nginx -c "$conf/nginx.conf" -s stop || true; fi
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" -m 0755 "$data" "$data/origin" "$data/spool" "$conf"
cd "$conf"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 -subj /CN=serve-ca \
  -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$name" \
  -keyout key.pem -out cert.csr 2>/dev/null
printf 'subjectAltName=DNS:%s\n' "$name" > san.ext
openssl x509 -req -in cert.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 7 \
  -extfile san.ext -out cert.pem 2>/dev/null
chmod 0644 key.pem
head -c "${big}000000" /dev/urandom > "$data/origin/big.bin"
head -c 10240 /dev/urandom > "$data/origin/small.bin"
cat > nginx.conf <<NGINX
worker_processes auto;
pid $data/nginx.pid;
error_log $data/nginx-error.log;
events { worker_connections 4096; }
http {
    access_log off;
    sendfile on;
    tcp_nopush on;
    keepalive_requests 100000;
    types { }
    default_type application/octet-stream;
    server {
        listen 127.0.0.1:$origin;
        listen $nport;
        listen $ntls ssl;
        http2 on;
        ssl_certificate $conf/cert.pem;
        ssl_certificate_key $conf/key.pem;
        location /files/ { alias $data/origin/; }
    }
}
NGINX
sudo nginx -c "$conf/nginx.conf"
cat > config.toml <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
name = "http"
address = "[::]:$port"

[[listener]]
name = "https"
address = "[::]:$tls"
tls = { cert = "$conf/cert.pem", key = "$conf/key.pem" }

[[cache]]
name = "files"
type = "http"
hosts = ["$name"]
path_prefix = "/files"
upstream = "http://127.0.0.1:$origin/files"
paths = ["/**"]
class = "immutable"

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p LimitNOFILE=65536 \
  "$HOME/$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
EOF
  on_server "$CONF" <<<'cat "$1/config.toml"' >"$LOAD_RUN/config.toml"
  local ca
  ca=$(on_server "$CONF" <<<'cat "$1/ca.pem"')
  on_client "$CLIENT_DIR" "$ca" <<<'mkdir -p "$HOME/$1"; printf "%s\n" "$2" > "$HOME/$1/ca.pem"'
  for file in big.bin small.bin; do
    local want got
    want=$(on_server "$DATA" "$file" <<<'sha256sum "$1/origin/$2" | cut -d" " -f1')
    got=$(client_curl "http://$NAME:$PORT/files/$file" <<<'sha256sum | cut -d" " -f1')
    check "$(holds [ "$got" = "$want" ])" "serve: $file through cachedaddy has the origin's SHA-256"
  done
}

holds() { if "$@"; then echo 0; else echo 1; fi; }

# curl on the client for `url`, the name resolved to the server, the test CA trusted, its body
# piped to the command on standard input (run on the client).
client_curl() { # <url>
  local cmd
  cmd=$(cat)
  on_client "$1" "$NAME" "$SERVER_ADDR" "$CLIENT_DIR" "$PORT $TLS_PORT $NGINX_PORT $NGINX_TLS_PORT" "$cmd" <<'EOF'
resolve=""; for p in $5; do resolve="$resolve --resolve $2:$p:$3"; done
# shellcheck disable=SC2086
curl -sS $resolve --cacert "$HOME/$4/ca.pem" "$1" | bash -c "$6"
EOF
}

# The server's CPU ticks (1/100 s) for `cachedaddy` (the unit's process) or `nginx` (master and
# workers).
ticks() { # <server>
  on_server "$1" "$UNIT" "$DATA" <<'EOF'
case $1 in
  cachedaddy) pids=$(systemctl show -p MainPID --value "$2") ;;
  nginx) master=$(cat "$3/nginx.pid"); pids="$master $(pgrep -P "$master" | tr '\n' ' ')" ;;
esac
t=0; for p in $pids; do set -- $(cut -d' ' -f14,15 "/proc/$p/stat"); t=$((t + $1 + $2)); done
echo $t
EOF
}

# `parallel` clients each fetching `url` `requests` times over one kept-alive connection, with
# curl options `opts`; logs throughput and the server's CPU.
run() { # <label> <server> <url> <parallel> <requests> [curl options]
  local label=$1 server=$2 url=$3 par=$4 reqs=$5 opts=${6:-} before after result
  before=$(ticks "$server")
  result=$(on_client "$url" "$par" "$reqs" "$opts" "$NAME" "$SERVER_ADDR" "$CLIENT_DIR" \
    "$PORT $TLS_PORT $NGINX_PORT $NGINX_TLS_PORT" <<'EOF'
cd "$HOME/$7"
resolve=""; for p in $8; do resolve="$resolve --resolve $5:$p:$6"; done
for _ in $(seq "$3"); do printf 'url = "%s"\noutput = "/dev/null"\n' "$1"; done > urls.cfg
rm -f out.*
start=$(date +%s.%N)
# shellcheck disable=SC2086
for w in $(seq "$2"); do curl -sS $resolve --cacert ca.pem $4 -w '%{size_download} %{http_code}\n' -K urls.cfg > "out.$w" & done
wait
end=$(date +%s.%N)
cat out.* | awk -v s="$start" -v e="$end" '{ b += $1; n++; if ($2 != 200) bad++ } END { printf "%d %d %.3f %d\n", b, n, e - s, bad }'
EOF
  )
  after=$(ticks "$server")
  read -r bytes n secs bad <<<"$result"
  result "$(awk -v srv="$server" -v l="$label" -v b="$bytes" -v n="$n" -v s="$secs" -v t=$((after - before)) -v bad="$bad" -v p="$par" 'BEGIN {
    c = t / 100; if (c <= 0) c = 0.01
    printf "{\"phase\":\"matrix\",\"server\":\"%s\",\"label\":\"%s\",\"parallel\":%d,\"requests\":%d,\"bytes\":%d,\"seconds\":%s,\"cores\":%.2f,", srv, l, p, n, b, s, c / s
    printf "\"mb_per_s\":%.0f,\"req_per_s\":%.0f,\"mb_per_cpu_s\":%.0f,\"req_per_cpu_s\":%.0f,\"not_200\":%d}", b / s / 1e6, n / s, b / 1e6 / c, n / c, bad }')"
  log "$(awk -v l="$server $label" -v b="$bytes" -v n="$n" -v s="$secs" -v t=$((after - before)) -v bad="$bad" -v p="$par" 'BEGIN {
    c = t / 100; if (c <= 0) c = 0.01
    printf "%-34s x%-3d %6.0f MB/s %7.0f req/s  %4.2f cores  %6.0f MB/cpu-s %7.0f req/cpu-s%s", l, p, b / s / 1e6, n / s, c / s, b / 1e6 / c, n / c, (bad ? "  " bad " not 200" : "") }')"
  check "$(holds [ "$bad" = 0 ])" "serve: $server $label: every answer 200"
}

ports() { # <server>: plain and TLS port
  if [ "$1" = nginx ]; then echo "$NGINX_PORT $NGINX_TLS_PORT"; else echo "$PORT $TLS_PORT"; fi
}

matrix() {
  local aes="--http1.1 --tls13-ciphers TLS_AES_256_GCM_SHA384"
  local chacha="--http1.1 --tls13-ciphers TLS_CHACHA20_POLY1305_SHA256"
  for server in nginx cachedaddy; do
    read -r plain tls <<<"$(ports $server)"
    local big="http://$NAME:$plain/files/big.bin" bigs="https://$NAME:$tls/files/big.bin"
    # Warm the page cache and the TLS session machinery before measuring.
    run "warm-up" "$server" "$big" 1 1 >/dev/null
    run "plain 1x" "$server" "$big" 1 3
    run "plain ${N}x" "$server" "$big" "$N" 1
    run "tls aes-256-gcm 1x" "$server" "$bigs" 1 3 "$aes"
    run "tls aes-256-gcm ${N}x" "$server" "$bigs" "$N" 1 "$aes"
    run "tls chacha20 1x" "$server" "$bigs" 1 2 "$chacha"
    run "tls chacha20 ${N}x" "$server" "$bigs" "$N" 1 "$chacha"
    run "tls default h2 ${N}x" "$server" "$bigs" "$N" 1 --http2
    run "plain 10KiB ${N}x" "$server" "http://$NAME:$plain/files/small.bin" "$N" "$SMALL_REQUESTS"
    run "tls 10KiB ${N}x" "$server" "https://$NAME:$tls/files/small.bin" "$N" "$SMALL_REQUESTS" --http1.1
    local suite
    suite=$(on_client "$SERVER_ADDR:$tls" "$NAME" <<<'echo | openssl s_client -connect "$1" -servername "$2" 2>/dev/null | grep -o "Cipher is .*"')
    result "$(jq -nc --arg s "$server" --arg n "$suite" '{phase: "suite", server: $s, negotiated: $n}')"
    log "$server negotiates by default: $suite"
  done
}

# p50, p99 and max of 4 x 500 small requests, alone or while `streams` large downloads run.
latency_of() { # <label> <small url> <big url> <streams> [curl options]
  local line
  line=$(on_client "$1" "$2" "$3" "$4" "${5:-}" "$NAME" "$SERVER_ADDR" "$CLIENT_DIR" \
    "$PORT $TLS_PORT $NGINX_PORT $NGINX_TLS_PORT" <<'EOF'
cd "$HOME/$8"
resolve=""; for p in $9; do resolve="$resolve --resolve $6:$p:$7"; done
for _ in $(seq 500); do printf 'url = "%s"\noutput = "/dev/null"\n' "$2"; done > small.cfg
rm -f lat.*
big=()
if [ "$4" -gt 0 ]; then
  end=$(($(date +%s) + 30))
  # shellcheck disable=SC2086
  for _ in $(seq "$4"); do (while [ "$(date +%s)" -lt "$end" ]; do curl -s $resolve --cacert ca.pem $5 -o /dev/null "$3"; done) 2>/dev/null & big+=($!); done
  sleep 3
fi
# shellcheck disable=SC2086
for c in 1 2 3 4; do curl -s $resolve --cacert ca.pem $5 -K small.cfg -w '%{time_total}\n' > "lat.$c" & done
wait -n "${big[@]}" 2>/dev/null || true
while [ "$(cat lat.* | wc -l)" -lt 2000 ]; do sleep 0.2; done
sort -n lat.* | awk -v l="$1" '{ a[NR] = $1 } END { printf "%-44s p50 %5.1f ms  p99 %5.1f ms  max %6.1f ms", l, a[int(NR * 0.5)] * 1000, a[int(NR * 0.99)] * 1000, a[NR] * 1000 }'
exec 2>/dev/null
for pid in "${big[@]}"; do pkill -P "$pid" curl; kill "$pid"; done
wait || true
EOF
  )
  log "$line"
  result "$(awk -v l="$1" '{ printf "{\"phase\":\"latency\",\"label\":\"%s\",\"p50_ms\":%s,\"p99_ms\":%s,\"max_ms\":%s}", l, $(NF - 7), $(NF - 4), $(NF - 1) }' <<<"$line")"
}

latency() {
  for server in nginx cachedaddy; do
    read -r plain tls <<<"$(ports $server)"
    latency_of "$server tls small alone" "https://$NAME:$tls/files/small.bin" "" 0 --http1.1
    latency_of "$server tls small + ${N} tls large" "https://$NAME:$tls/files/small.bin" \
      "https://$NAME:$tls/files/big.bin" "$N" --http1.1
    latency_of "$server plain small alone" "http://$NAME:$plain/files/small.bin" "" 0
    latency_of "$server plain small + ${N} plain large" "http://$NAME:$plain/files/small.bin" \
      "http://$NAME:$plain/files/big.bin" "$N"
  done
}

profile_of() { # <name> <url> <parallel> <requests> [curl options]
  local name=$1
  on_server "$UNIT" "$name" <<'EOF' &
cd "$HOME"
sudo perf record -F 999 -g -p "$(systemctl show -p MainPID --value "$1")" -o "e2e-serve-$2.perf" -- sleep 12 >/dev/null 2>&1
EOF
  local recording=$!
  sleep 1
  on_client "$2" "$3" "$4" "${5:-}" "$NAME" "$SERVER_ADDR" "$CLIENT_DIR" "$PORT $TLS_PORT" <<'EOF'
cd "$HOME/$7"
resolve=""; for p in $8; do resolve="$resolve --resolve $5:$p:$6"; done
for _ in $(seq "$3"); do printf 'url = "%s"\noutput = "/dev/null"\n' "$1"; done > prof.cfg
end=$(($(date +%s) + 10))
# shellcheck disable=SC2086
for _ in $(seq "$2"); do (while [ "$(date +%s)" -lt "$end" ]; do curl -s $resolve --cacert ca.pem $4 -K prof.cfg; done) & done
wait
EOF
  wait "$recording"
  on_server "$name" <<'EOF' >"$LOAD_RUN/serve-$name.top"
cd "$HOME"
sudo perf report -i "e2e-serve-$1.perf" --no-children --sort symbol --stdio 2>/dev/null | grep -E '^ +[0-9]' | head -30
if command -v inferno-flamegraph >/dev/null && command -v inferno-collapse-perf >/dev/null; then
  sudo perf script -i "e2e-serve-$1.perf" 2>/dev/null | inferno-collapse-perf | inferno-flamegraph --title "$1" > "e2e-serve-$1.svg"
fi
sudo rm -f "e2e-serve-$1.perf"
EOF
  scp -q "$E2E_SERVER:e2e-serve-$name.svg" "$LOAD_RUN/serve-$name.svg" 2>/dev/null && on_server "$name" <<<'rm -f "$HOME/e2e-serve-$1.svg"' || true
  log "profile $name: $LOAD_RUN/serve-$name.top$([ -f "$LOAD_RUN/serve-$name.svg" ] && echo " and .svg")"
}

profile() {
  profile_of tls-large "https://$NAME:$TLS_PORT/files/big.bin" "$N" 1 --http1.1
  profile_of plain-large "http://$NAME:$PORT/files/big.bin" "$N" 1
  profile_of plain-small "http://$NAME:$PORT/files/small.bin" "$N" "$SMALL_REQUESTS"
}

stop() {
  on_server "$UNIT" "$CONF" "$DATA" <<'EOF'
set -eu
unit=$1 conf=$2 data=$3
case $unit in
  cachedaddy-?*) ;;
  *) echo "refusing to remove $unit: not a cachedaddy-* unit" >&2; exit 1 ;;
esac
if [ -f "$data/nginx.pid" ]; then sudo nginx -c "$conf/nginx.conf" -s stop || true; fi
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
for dir in "$conf" "$data"; do
  if sudo test -d "$dir"; then sudo rm -r --one-file-system -- "$dir"; fi
done
echo "  $unit, $conf and $data removed"
EOF
  on_client "$CLIENT_DIR" <<<'rm -f "$HOME/$1"/ca.pem "$HOME/$1"/urls.cfg "$HOME/$1"/small.cfg "$HOME/$1"/prof.cfg "$HOME/$1"/out.* "$HOME/$1"/lat.*; rmdir "$HOME/$1" 2>/dev/null || true'
}

[ -f "$LOAD_RUN/meta.json" ] || record_run "$@"
for step in "$@"; do
  case $step in
    setup | matrix | latency | profile | stop)
      log "== serve $step"
      "$step"
      ;;
    *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
