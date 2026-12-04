#!/usr/bin/env bash
# Warm small hits against nginx on one host, each server pinned to the same CPUs: requests per
# CPU-second, and user and kernel instructions and cycles per request. The fastest way to see
# where a change to the hit path stands against nginx: one machine, no certificates, nothing
# installed.
#   setup    nginx unpacked from the distribution's packages into the run directory (`apt-get
#            download` and `dpkg -x`; an nginx already on the PATH is used as it is), a 10 KiB
#            file, nginx (the origin on loopback and a listener serving the file) and cachedaddy
#            in front of the origin, each a transient unit pinned to PINNED_SERVER_CPUS; the
#            file fetched through cachedaddy once and checked by SHA-256
#   compare  PINNED_ROUNDS rounds of nginx then cachedaddy, each PINNED_CLIENTS curl clients on
#            PINNED_CLIENT_CPUS fetching the file PINNED_REQUESTS times over one kept-alive
#            connection, after one unmeasured run. Per run: requests/s, the unit's cores (its
#            cgroup's CPU time), requests per CPU-second, and per request the user and kernel
#            instructions and cycles (`perf stat` on the unit's processes); then the medians
#            and cachedaddy's share of nginx's requests per CPU-second
#   stop     stop both units and remove the host's run directory
# Usage: pinned.sh setup compare stop
#
# Everything runs on E2E_SERVER, the clients too (E2E_CLIENT defaults to it and is only described
# in meta.json). The host needs curl, perf, systemd and passwordless sudo, and for the unpacking
# apt-get and dpkg. Rounds alternate the servers so that what else the host runs weighs on both
# alike; on a shared host, read the medians and the instruction counts (which other load barely
# moves) rather than one run. nginx logs nothing (serve.sh's configuration); cachedaddy writes its
# JSON access lines unless LOAD_PINNED_ACCESS=false.
# Variables: E2E_BINARY (the cachedaddy binary on the host, relative to the SSH user's home) and
# the LOAD_PINNED_* below; the run directory is lib.sh's.
# results.jsonl, one object per run: server, round, requests, seconds, cpu_seconds,
# req_per_cpu_s, and per request instructions_user, instructions_kernel, cycles_user,
# cycles_kernel; not_200.
# Remote snippets are single-quoted on purpose: they expand on the host.
# shellcheck disable=SC2016

set -euo pipefail
: "${E2E_SERVER:?set E2E_SERVER to the SSH target of the host}"
export E2E_CLIENT=${E2E_CLIENT:-$E2E_SERVER}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
UNIT=${LOAD_PINNED_UNIT:-cachedaddy-pinned}
DIR=${LOAD_PINNED_DIR:-load-pinned}
PORT=${LOAD_PINNED_PORT:-18260}
ADMIN=${LOAD_PINNED_ADMIN:-127.0.0.1:28260}
ORIGIN_PORT=${LOAD_PINNED_ORIGIN_PORT:-18270}
NGINX_PORT=${LOAD_PINNED_NGINX_PORT:-18280}
SERVER_CPUS=${LOAD_PINNED_SERVER_CPUS:-0-3}
CLIENT_CPUS=${LOAD_PINNED_CLIENT_CPUS:-4-15}
CLIENTS=${LOAD_PINNED_CLIENTS:-32}
REQUESTS=${LOAD_PINNED_REQUESTS:-1000}
ROUNDS=${LOAD_PINNED_ROUNDS:-3}
ACCESS=${LOAD_PINNED_ACCESS:-true}

setup() {
  record_run "$@"
  on_server "$UNIT" "$DIR" "$BINARY" "$PORT" "$ADMIN" "$ORIGIN_PORT" "$NGINX_PORT" \
    "$SERVER_CPUS" "$ACCESS" <<'EOF' | tee "$LOAD_RUN/setup.txt"
set -eu
unit=$1 dir=$HOME/$2 binary=$HOME/$3 port=$4 admin=$5 origin=$6 nport=$7 cpus=$8 access=$9
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in "$unit" "$unit-nginx"; do
  sudo systemctl stop "$u" 2>/dev/null || true
  sudo systemctl reset-failed "$u" 2>/dev/null || true
done
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
mkdir -p "$dir/files" "$dir/nginx" "$dir/data/spool"
cd "$dir"
if command -v nginx >/dev/null; then
  nginx=$(command -v nginx)
else
  mkdir debs
  (cd debs && apt-get download nginx nginx-common >/dev/null)
  for deb in debs/*.deb; do dpkg -x "$deb" nginx/root; done
  nginx=$dir/nginx/root/usr/sbin/nginx
fi
echo "nginx: $("$nginx" -v 2>&1)"
echo "cachedaddy: $("$binary" version 2>&1 | head -1)"
echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //'), $(nproc) CPUs"
echo "kernel: $(uname -r)"
head -c 10240 /dev/urandom > files/small.bin
workers=$(taskset -c "$cpus" nproc)
temp=$dir/nginx
cat > nginx/nginx.conf <<NGINX
worker_processes $workers;
pid $temp/nginx.pid;
error_log $temp/error.log;
daemon off;
events { worker_connections 4096; }
http {
    access_log off;
    sendfile on;
    tcp_nopush on;
    keepalive_requests 100000;
    types { }
    default_type application/octet-stream;
    client_body_temp_path $temp/body;
    proxy_temp_path $temp/proxy;
    fastcgi_temp_path $temp/fastcgi;
    uwsgi_temp_path $temp/uwsgi;
    scgi_temp_path $temp/scgi;
    server {
        listen 127.0.0.1:$origin;
        listen 127.0.0.1:$nport;
        location /files/ { alias $dir/files/; }
    }
}
NGINX
cat > config.toml <<TOML
[log]
format = "json"
access = $access

[limits]
memory = "1GiB"

[admin]
address = "$admin"

[spool]
path = "$dir/data/spool"

[[listener]]
name = "http"
address = "127.0.0.1:$port"

[[cache]]
name = "files"
type = "http"
hosts = ["127.0.0.1"]
path_prefix = "/files"
upstream = "http://127.0.0.1:$origin/files"
paths = ["/**"]
class = "immutable"

[blob]
type = "fs"
path = "$dir/data/blobs"

[metadata]
type = "redb"
path = "$dir/data/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit-nginx" -p User="$(id -un)" -p LimitNOFILE=65536 \
  -p CPUAffinity="$cpus" "$nginx" -p "$temp" -e "$temp/error.log" -c "$temp/nginx.conf"
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p LimitNOFILE=65536 \
  -p CPUAffinity="$cpus" "$binary" serve --config "$dir/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
for p in "$nport" "$port"; do
  got=$(curl -fsS "http://127.0.0.1:$p/files/small.bin" | sha256sum | cut -d' ' -f1)
  want=$(sha256sum < files/small.bin | cut -d' ' -f1)
  if [ "$got" = "$want" ]; then echo "PASS port $p serves the file"; else echo "FAIL port $p"; fi
done
EOF
  on_server "$DIR" <<<'cat "$HOME/$1/config.toml"' >"$LOAD_RUN/config.toml"
  check "$(if grep -q '^FAIL port' "$LOAD_RUN/setup.txt"; then echo 1; else echo 0; fi)" \
    "pinned: both servers serve the file whole"
}

# One measured run, after an unmeasured one; prints
# "<requests> <seconds> <cpu µs> <instr:u> <instr:k> <cycles:u> <cycles:k> <not 200>".
measure() { # <unit> <port>
  on_server "$1" "$2" "$DIR" "$CLIENT_CPUS" "$CLIENTS" "$REQUESTS" <<'EOF'
set -eu
unit=$1 port=$2 dir=$HOME/$3 cpus=$4 clients=$5 requests=$6
cd "$dir"
cg=/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$unit")
pids=$(paste -sd, "$cg/cgroup.procs")
url=http://127.0.0.1:$port/files/small.bin
for _ in $(seq "$requests"); do printf 'url = "%s"\noutput = "/dev/null"\n' "$url"; done > urls.cfg
cat > load.sh <<'LOAD'
for w in $(seq "$2"); do taskset -c "$1" curl -sS -K urls.cfg -w '%{http_code}\n' > "out.$w" & done
wait
LOAD
used() { awk '/^usage_usec/ { print $2 }' "$cg/cpu.stat"; }
bash load.sh "$cpus" "$clients"
u0=$(used); s0=$(date +%s.%N)
sudo perf stat -x, -e instructions:u,instructions:k,cycles:u,cycles:k -p "$pids" -o stat \
  -- sudo -u "$(id -un)" bash load.sh "$cpus" "$clients"
s1=$(date +%s.%N); u1=$(used)
n=$(cat out.* | wc -l); bad=$(cat out.* | grep -vc '^200$' || true)
counts=$(awk -F, '$3 ~ /^(instructions|cycles):[uk]$/ { c[$3] = $1 } END {
  print c["instructions:u"] + 0, c["instructions:k"] + 0, c["cycles:u"] + 0, c["cycles:k"] + 0 }' stat)
echo "$n $(awk -v a="$s0" -v b="$s1" 'BEGIN { print b - a }') $((u1 - u0)) $counts $bad"
rm -f out.* stat
EOF
}

compare() {
  local round server unit port line
  : >"$LOAD_RUN/runs.txt"
  for round in $(seq "$ROUNDS"); do
    for server in nginx cachedaddy; do
      if [ "$server" = nginx ]; then unit=$UNIT-nginx port=$NGINX_PORT; else unit=$UNIT port=$PORT; fi
      line=$(measure "$unit" "$port")
      echo "$server $line" >>"$LOAD_RUN/runs.txt"
      result "$(awk -v r="$round" '{
        n = $2; cpu = $4 / 1e6
        printf "{\"server\":\"%s\",\"round\":%d,\"requests\":%d,\"seconds\":%s,\"cpu_seconds\":%.6f,\"req_per_cpu_s\":%.0f,", $1, r, n, $3, cpu, n / cpu
        printf "\"instructions_user\":%.0f,\"instructions_kernel\":%.0f,\"cycles_user\":%.0f,\"cycles_kernel\":%.0f,\"not_200\":%d}", $5 / n, $6 / n, $7 / n, $8 / n, $9
      }' <<<"$server $line")"
      log "$(awk -v r="$round" '{
        n = $2; s = $3; cpu = $4 / 1e6
        printf "round %d %-10s %7.0f req/s %4.2f cores %7.0f req/cpu-s  per request: %6.0f + %6.0f instr (user + kernel)  %6.0f + %6.0f cycles%s",
          r, $1, n / s, cpu / s, n / cpu, $5 / n, $6 / n, $7 / n, $8 / n, ($9 ? "  " $9 " not 200" : "") }' <<<"$server $line")"
      check "$(awk '{ print ($9 == 0 ? 0 : 1) }' <<<"$server $line")" "pinned: $server round $round: every answer 200"
    done
  done
  # Medians per server, and the share.
  log "$(awk '
    { n = $2; cpu = $4 / 1e6; k = $1; c[k]++; r[k, c[k]] = n / cpu; cy[k, c[k]] = ($7 + $8) / n; iu[k, c[k]] = $5 / n }
    function median(k, a,   i, j, t, v, m) {
      m = c[k]; for (i = 1; i <= m; i++) v[i] = a[k, i]
      for (i = 1; i <= m; i++) for (j = i + 1; j <= m; j++) if (v[j] < v[i]) { t = v[i]; v[i] = v[j]; v[j] = t }
      return m % 2 ? v[(m + 1) / 2] : (v[m / 2] + v[m / 2 + 1]) / 2
    }
    END {
      for (k in c) printf "median %-10s %7.0f req/cpu-s  %6.0f cycles/request  %6.0f user instr/request\n", k, median(k, r), median(k, cy), median(k, iu)
      printf "cachedaddy at %.0f%% of nginx'"'"'s requests per CPU-second", 100 * median("cachedaddy", r) / median("nginx", r)
    }' "$LOAD_RUN/runs.txt")"
}

stop() {
  on_server "$UNIT" "$DIR" <<'EOF'
set -eu
unit=$1 dir=$HOME/$2
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in "$unit" "$unit-nginx"; do
  sudo systemctl stop "$u" 2>/dev/null || true
  sudo systemctl reset-failed "$u" 2>/dev/null || true
done
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
echo "  $unit, $unit-nginx and $dir removed"
EOF
}

for step in "$@"; do
  case $step in
    setup | compare | stop)
      log "== pinned $step"
      "$step"
      ;;
    *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
