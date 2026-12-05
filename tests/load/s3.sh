#!/usr/bin/env bash
# The S3 blob store against the filesystem store and nginx (AGENTS.md, *Performance*, targets 1
# and 3): warm hits, cold fills and writes, with the S3 service's own time to first byte and
# throughput measured directly beside them, so what cachedaddy adds is told from what the store
# costs. Written for a Ceph RGW (direct, or behind an HTTP proxy); works with any S3-compatible
# service. Each S3 service is a "route": an environment file on the server, measured side by
# side with the others.
#
#   setup    on E2E_SERVER: a 10 KiB, a LOAD_S3_MID_MIB and a LOAD_S3_BIG_MIB file of random
#            bytes; nginx (from the distribution's packages, unpacked as pinned.sh does: nothing
#            installed) as the origin on loopback and as the reference, plain and TLS, serving
#            the same files; a test CA and certificate; cachedaddy units in front of the origin,
#            one on the filesystem store and one per route on the S3 store (under
#            LOAD_S3_PREFIX<route>/), each a transient unit pinned to LOAD_S3_SERVER_CPUS, plain
#            and TLS listeners, the route's keys through the unit's EnvironmentFile
#   fill     per store, the three files cold one at a time (plain HTTP): the client's time and
#            MB/s, then the time until the object is in the store (a HEAD of its key on S3, its
#            file on the filesystem): the write's MB/s, and the unit's CPU from the request to
#            the object's arrival, per GB. Per route, the S3 service's own rate: the big file
#            sent with one PutObject and read back with one GetObject by curl (`raw`)
#   fills    per store, LOAD_S3_FILLS new files of LOAD_S3_FILL_KIB each (default 2000 of 10 KiB,
#            each up to part_size: one PutObject each) fetched cold by LOAD_S3_FILL_CLIENTS clients
#            at once (32), plain HTTP: the time until every object is in the store (counted with
#            a listing, or the filesystem store's files), fills per second and the unit's CPU per
#            fill. It reads what each small cold fill costs the store, which one fill cannot
#            show. Run after `setup`; it can run again (each run makes new files)
#   hit      warm hits, every file, LOAD_S3_STREAMS clients at once (default "1 32"), each over
#            one kept-alive connection, from curl pinned to LOAD_S3_CLIENT_CPUS on the same host:
#            nginx, the filesystem store and each route, plain HTTP and TLS; and each route's
#            objects (the very ones cachedaddy stored) fetched straight from the S3 service
#            with signed curl requests (`raw`). Per run: requests/s, MB/s, time to first byte
#            and total time (p50, p99), the unit's CPU per request and per GB; for S3 units, the
#            service's addresses their connections went to (a name over several gateways)
#   profile  perf record of the first route's unit (LOAD_S3_PROFILE_ROUTE) under 32 small hits
#            at once, 8 big ones at once and one cold fill of a new big file: the hottest
#            functions (.top) and, with inferno on the server's PATH or in ~/.local/bin, the
#            folded stacks and flame graphs; and how many samples the fill spent in SHA-256
#   restart  starts nginx and the units again on what they hold (after the host restarted), so
#            `hit` and `profile` can run again without `setup` and `fill`
#   clean    stops the units, deletes the host's directory, aborts every multipart upload and
#            deletes every object under LOAD_S3_PREFIX on each route (listed first, then
#            checked empty); nothing else in the bucket is touched
# Usage: s3.sh setup fill fills hit profile clean   (`restart` between them after a host restart)
#
# A route is `name=/path/on/the/server/to/route.env`, LOAD_S3_ROUTES holds them space-separated
# (required). The file (mode 0600, read with sudo) sets S3_ENDPOINT (`https://host[:port]`),
# S3_BUCKET, S3_REGION or AWS_REGION, AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and optionally
# S3_CA_FILE (a PEM file on the server trusted for that endpoint only: the store's `ca_file` and
# curl's --cacert, never the system's roots). The keys reach cachedaddy through its unit's
# EnvironmentFile and curl through a config on its standard input: never a command line, a log,
# the run directory or a configuration file; the configuration kept in the run directory has the
# endpoint and bucket blanked.
#
# Everything runs on E2E_SERVER, the clients too (E2E_CLIENT defaults to it): the S3 service is
# the only thing over the network, so a route's numbers are the store's and the link's. The host
# needs curl, perf, mise (tests/e2e/lib.sh: the listings, the statistics), jq, openssl, systemd
# and passwordless sudo, and apt-get and dpkg for nginx.
# No step runs on a shared client, so none takes LOAD_CLIENT_LOCK (lib.sh); the run directory,
# meta.json and checks are lib.sh's, as for every script here.
# Variables: E2E_BINARY (the cachedaddy binary on the host, relative to the SSH user's home; the
# profiling build for `profile`), LOAD_S3_SERVER_CPUS (default 0-3), LOAD_S3_CLIENT_CPUS (4-7),
# LOAD_S3_STREAMS ("1 32"); `hit`'s rows: LOAD_S3_FILES ("small.bin mid.bin big.bin"),
# LOAD_S3_SCHEMES ("http https"), LOAD_S3_TARGETS (default every one: "nginx fs <route>...
# raw-<route>..."); LOAD_S3_SMALL_REQUESTS (requests per client for the small file, 200),
# LOAD_S3_LARGE_GIB (bytes per large run, about 4 GiB, split over the clients, each at least one
# request), LOAD_S3_MID_MIB (100), LOAD_S3_BIG_MIB (1024), LOAD_S3_PREFIX (default
# bench/<UTC date>/), LOAD_S3_PORT (the first of the ports used, 18300; LOAD_S3_ADMIN_PORT 28300),
# LOAD_PROFILE_SECONDS (each profile's longest, 20); `fills`: LOAD_S3_FILLS (2000),
# LOAD_S3_FILL_KIB (10), LOAD_S3_FILL_CLIENTS (32), and LOAD_S3_TARGETS chooses the stores;
# LOAD_S3_BLOB_EXTRA: lines added to every S3 unit's `[blob]` table (`upload_memory = "256MiB"`,
# say), as a `setup` or `restart` starts it; LOAD_S3_MALLOC_ARENA_MAX: every unit's
# MALLOC_ARENA_MAX (2, as the shipped units set it; empty for glibc's default, eight per core).
# results.jsonl: {"step":"hit","target","scheme","file","streams","requests","seconds","req_s",
# "mb_s","ttfb_p50_ms","ttfb_p99_ms","total_p50_ms","total_p99_ms","cpu_s","cpu_ms_per_req",
# "cpu_s_per_gb","not_200","peers","http","s3_handshakes"}; {"step":"fill","target","file","bytes",
# "fetch_s","fetch_mb_s","ttfb_ms","store_s","store_mb_s","cpu_s","cpu_s_per_gb"};
# {"step":"fills","target","files","kib","clients","ok","stored","fetch_s","store_s","fills_s",
# "cpu_s","cpu_ms_per_fill"}; {"step":"raw",
# "route","op","http","bytes","seconds","mb_s","ttfb_ms","peer"}; {"step":"profile","name","weight",
# "sha256_weight","sha256_pct"}. Every client request is HTTP/1.1 (the store's client speaks
# nothing else); `fill` also sends the raw PUT and GET with the version curl negotiates.
# Remote snippets are single-quoted on purpose: they expand on the host.
# shellcheck disable=SC2016

set -euo pipefail
: "${E2E_SERVER:?set E2E_SERVER to the SSH target of the host}"
export E2E_CLIENT=${E2E_CLIENT:-$E2E_SERVER}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

: "${LOAD_S3_ROUTES:?set LOAD_S3_ROUTES to name=/path/to/route.env pairs on the server}"
BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
UNIT=${LOAD_S3_UNIT:-cachedaddy-s3bench}
DIR=${LOAD_S3_DIR:-load-s3}
PORT=${LOAD_S3_PORT:-18300}
ADMIN_PORT=${LOAD_S3_ADMIN_PORT:-28300}
SERVER_CPUS=${LOAD_S3_SERVER_CPUS:-0-3}
CLIENT_CPUS=${LOAD_S3_CLIENT_CPUS:-4-7}
STREAMS=${LOAD_S3_STREAMS:-1 32}
FILES=${LOAD_S3_FILES:-small.bin mid.bin big.bin}
SCHEMES=${LOAD_S3_SCHEMES:-http https}
SMALL_REQUESTS=${LOAD_S3_SMALL_REQUESTS:-200}
LARGE_GIB=${LOAD_S3_LARGE_GIB:-4}
MID_MIB=${LOAD_S3_MID_MIB:-100}
BIG_MIB=${LOAD_S3_BIG_MIB:-1024}
PREFIX=${LOAD_S3_PREFIX:-bench/$(date -u +%Y%m%d)/}
PROFILE_SECONDS=${LOAD_PROFILE_SECONDS:-20}
FILLS=${LOAD_S3_FILLS:-2000}
FILL_KIB=${LOAD_S3_FILL_KIB:-10}
FILL_CLIENTS=${LOAD_S3_FILL_CLIENTS:-32}
BLOB_EXTRA=${LOAD_S3_BLOB_EXTRA:-}
ARENA_MAX=${LOAD_S3_MALLOC_ARENA_MAX-2}
case $ARENA_MAX in "" | [1-9] | [1-9][0-9]) ;; *) echo "LOAD_S3_MALLOC_ARENA_MAX must be empty or 1 to 99" >&2; exit 2 ;; esac
NAME=s3.load.example.test
case $PREFIX in */) ;; *) PREFIX=$PREFIX/ ;; esac
case $PREFIX in /* | *..* | "") echo "LOAD_S3_PREFIX must be a relative key prefix" >&2; exit 2 ;; esac
ROUTE_NAMES=()
for r in $LOAD_S3_ROUTES; do
  case ${r%%=*} in *[!a-z0-9-]* | "") echo "route name ${r%%=*}: a-z, 0-9 and - only" >&2; exit 2 ;; esac
  ROUTE_NAMES+=("${r%%=*}")
done
PROFILE_ROUTE=${LOAD_S3_PROFILE_ROUTE:-${ROUTE_NAMES[0]}}
TARGETS=${LOAD_S3_TARGETS:-nginx fs ${ROUTE_NAMES[*]} $(printf 'raw-%s ' "${ROUTE_NAMES[@]}")}
# Ports: nginx's origin, plain and TLS at PORT..+2; the filesystem unit at +10, +11; route i at
# +20+10i, +21+10i. Admin listeners likewise from ADMIN_PORT.
store_names() { echo fs "${ROUTE_NAMES[@]}"; }
store_index() { # <store>: 0 for fs, 1.. for the routes
  local i=1 r
  [ "$1" = fs ] && { echo 0; return; }
  for r in "${ROUTE_NAMES[@]}"; do [ "$r" = "$1" ] && { echo "$i"; return; }; i=$((i + 1)); done
  return 1
}
port_of() { echo $((PORT + 10 + 10 * $(store_index "$1") + ${2:-0})); }
admin_of() { echo "127.0.0.1:$((ADMIN_PORT + 10 + 10 * $(store_index "$1")))"; }
env_of() { local r; for r in $LOAD_S3_ROUTES; do if [ "${r%%=*}" = "$1" ]; then echo "${r#*=}"; return; fi; done; return 1; }

# The helper the host runs (written to <dir>/helper.sh by setup).
# helper.sh s3 <env> <method> <key> [curl args]   a signed request for <key> in the bucket
# helper.sh ls <env> <prefix>       every object under the prefix: `key size`
# helper.sh uploads <env> <prefix>  every multipart upload under it: `key upload-id`
# helper.sh present <store-dir|env> <key>   exits 0 once the object is there
# helper.sh load <unit|-> <clients> <per client> <url> <env|-> <ca|-> <resolve|-> <mainpid|->
#   the requests, then one JSON object: requests, seconds, latency percentiles, the unit's CPU
#   seconds, and the remote addresses of <mainpid>'s connections (`addr:n ...`)
read -r -d '' HELPER <<'HELPER' || true
#!/usr/bin/env bash
set -euo pipefail
dir=$(cd "$(dirname "$0")" && pwd)
route_env() { # <env>: the route's variables into this shell
  local text; text=$(sudo cat "$1")
  set -a; eval "$text"; set +a
  S3_REGION=${S3_REGION:-${AWS_REGION:-us-east-1}}
}
auth() { printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY"; }
ca_args() { if [ -n "${S3_CA_FILE:-}" ]; then echo "--cacert $S3_CA_FILE"; fi; }
enc() { jq -rn --arg v "$1" '$v | @uri'; }
# The repository's Python (tests/e2e/README.md, *Python helpers*): setup syncs its copy here.
py() { mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- "$@"; }
s3() { # <env> <method> <key or ?query> [curl args]
  local env=$1 method=$2 path=$3; shift 3
  route_env "$env"
  # shellcheck disable=SC2046
  # HEAD with -X would wait for a body that never comes.
  local how=(-X "$method"); [ "$method" != HEAD ] || how=(-I)
  auth | curl -sS -K - $(ca_args) "${how[@]}" --aws-sigv4 "aws:amz:$S3_REGION:s3" \
    "$S3_ENDPOINT/$S3_BUCKET/${path#/}" "$@"
}
page() { # objects|uploads: a listing page's entries, then `NEXT <marker...>` or `END`
  py -I -c '
import sys, xml.etree.ElementTree as E
n = {"s": "http://s3.amazonaws.com/doc/2006-03-01/"}
r = E.fromstring(sys.stdin.read())
t = lambda e, k: (e.find("s:" + k, n).text or "") if e.find("s:" + k, n) is not None else ""
if sys.argv[1] == "objects":
    for c in r.findall("s:Contents", n): print(t(c, "Key"), t(c, "Size"))
    more = [t(r, "NextContinuationToken")]
else:
    for u in r.findall("s:Upload", n): print(t(u, "Key"), t(u, "UploadId"))
    more = [t(r, "NextKeyMarker"), t(r, "NextUploadIdMarker")]
print("NEXT", *more) if t(r, "IsTruncated") == "true" else print("END")' "$1"
}
cmd=$1; shift
case $cmd in
  s3) s3 "$@" ;;
  ls)
    token=""
    while :; do
      p=$(s3 "$1" GET "?list-type=2&prefix=$(enc "$2")${token:+&continuation-token=$(enc "$token")}" -f | page objects)
      grep -v -e '^NEXT ' -e '^END$' <<<"$p" || true
      next=$(tail -1 <<<"$p"); [ "${next%% *}" = NEXT ] || break; token=${next#NEXT }
    done ;;
  uploads)
    markers=""
    while :; do
      p=$(s3 "$1" GET "?uploads&prefix=$(enc "$2")$markers" -f | page uploads)
      grep -v -e '^NEXT ' -e '^END$' <<<"$p" || true
      next=$(tail -1 <<<"$p"); [ "${next%% *}" = NEXT ] || break
      read -r _ k i <<<"$next"; markers="&key-marker=$(enc "$k")&upload-id-marker=$(enc "$i")"
    done ;;
  present)
    if [ -d "$1" ]; then test -f "$1/$2"; else s3 "$1" HEAD "$2" -f -o /dev/null; fi ;;
  load)
    unit=$1 clients=$2 per=$3 url=$4 env=$5 ca=$6 resolve=$7 pid=$8 cpus=$9
    out=$dir/out; mkdir -p "$out"; rm -f "$out"/c.*
    opts=(-s -w '%{http_code} %{time_starttransfer} %{time_total} %{size_download} %{http_version}\n')
    # HTTP/1.1 everywhere: what the store's client speaks to S3, and nginx's TLS listener here
    # offers no h2, so cachedaddy's must not be measured over another version.
    opts+=(--http1.1)
    [ "$ca" = - ] || opts+=(--cacert "$ca")
    [ "$resolve" = - ] || opts+=(--resolve "$resolve")
    creds=""
    if [ "$env" != - ]; then
      route_env "$env"; creds=$(auth); opts+=(--aws-sigv4 "aws:amz:$S3_REGION:s3")
      [ -z "${S3_CA_FILE:-}" ] || opts+=(--cacert "$S3_CA_FILE")
    fi
    urls=$(for _ in $(seq "$per"); do printf 'url = "%s"\noutput = "/dev/null"\n' "$url"; done)
    used() { if [ "$unit" = - ]; then echo 0; else awk '/^usage_usec/ { print $2 }' "/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$unit")/cpu.stat"; fi; }
    u0=$(used); s0=$(date +%s.%N)
    for w in $(seq "$clients"); do
      printf '%s\n%s\n' "$creds" "$urls" | taskset -c "$cpus" curl "${opts[@]}" -K - >"$out/c.$w" &
    done
    wait
    s1=$(date +%s.%N); u1=$(used)
    peers=-
    if [ "$pid" != - ]; then
      peers=$(sudo ss -Htnp state established 2>/dev/null | grep "pid=$pid," | awk '{ print $4 }' |
        sed 's/:[0-9]*$//; s/^\[//; s/\]$//' | sort | uniq -c | awk '{ printf "%s%s:%d", (NR > 1 ? " " : ""), $2, $1 }')
      peers=${peers:--}
    fi
    cat "$out"/c.* | py -I -c '
import json, sys
s0, s1, cpu, peers = float(sys.argv[1]), float(sys.argv[2]), int(sys.argv[3]) / 1e6, sys.argv[4]
rows = [l.split() for l in sys.stdin if l.strip()]
ok = [r for r in rows if r[0] in ("200", "206")]
ttfb = sorted(float(r[1]) for r in ok); total = sorted(float(r[2]) for r in ok)
q = lambda a, p: round(a[min(len(a) - 1, int(len(a) * p))] * 1000, 2) if a else None
secs = s1 - s0; size = sum(int(r[3]) for r in ok); n = len(rows)
print(json.dumps({"requests": n, "seconds": round(secs, 3), "req_s": round(len(ok) / secs, 1),
  "mb_s": round(size / 1e6 / secs, 1), "bytes": size,
  "ttfb_p50_ms": q(ttfb, 0.5), "ttfb_p99_ms": q(ttfb, 0.99), "total_p50_ms": q(total, 0.5),
  "total_p99_ms": q(total, 0.99), "cpu_s": round(cpu, 3),
  "cpu_ms_per_req": round(cpu * 1000 / n, 3) if n else None,
  "cpu_s_per_gb": round(cpu / (size / 1e9), 3) if size else None,
  "not_200": n - len(ok), "peers": peers,
  "http": " ".join(sorted({r[4] for r in rows if len(r) > 4}))}))' "$s0" "$s1" "$((u1 - u0))" "$peers"
    rm -f "$out"/c.* ;;
  *) echo "unknown helper command $cmd" >&2; exit 2 ;;
esac
HELPER

helper() { on_server "$DIR" "$@" <<<'d=$HOME/$1; shift; bash "$d/helper.sh" "$@"'; }
key_of() { local hex=$1; echo "${PREFIX}$2/sha256/${hex:0:2}/${hex:2:2}/$hex"; }
sha_of() { awk -v f="$1" '$2 == f { print $1 }' "$LOAD_RUN/files.sha256"; }
size_of() { awk -v f="$1" '$1 == f { print $2 }' "$LOAD_RUN/files.size"; }
mainpid() { on_server "$UNIT-$1" <<<'systemctl show -p MainPID --value "$1"'; }
cpu_us() { on_server "$1" <<<'awk "/^usage_usec/ { print \$2 }" "/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$1")/cpu.stat"'; }
holds() { if "$@"; then echo 0; else echo 1; fi; }
# The S3 store's outbound TLS handshakes so far (cachedaddy.tls.client.handshakes, client "s3").
s3_handshakes() { # <route>
  on_server "$(admin_of "$1")" <<'EOF'
curl -fsS "http://$1/metrics" | awk '/^cachedaddy_tls_client_handshakes_total\{.*client="s3"/ { n += $NF } END { print n + 0 }'
EOF
}

setup() {
  record_run "$@"
  sync_repo "$E2E_SERVER"
  ssh -o BatchMode=yes "$E2E_SERVER" "mkdir -p $(printf %q "$DIR") && cat > $(printf %q "$DIR")/helper.sh" <<<"$HELPER"
  on_server "$UNIT" "$DIR" "$PORT" "$SERVER_CPUS" "$NAME" "$MID_MIB" "$BIG_MIB" <<'EOF' | tee "$LOAD_RUN/setup.txt"
set -eu
unit=$1 dir=$HOME/$2 port=$3 cpus=$4 name=$5 mid=$6 big=$7
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in $(systemctl list-units --plain --no-legend "$unit*" | awk '{ print $1 }'); do
  sudo systemctl stop "$u" 2>/dev/null || true; sudo systemctl reset-failed "$u" 2>/dev/null || true
done
cd "$dir"
for d in files nginx data; do if [ -d "$d" ]; then rm -r --one-file-system -- "$d"; fi; done
mkdir -p files nginx/tmp tls data
if command -v nginx >/dev/null; then nginx=$(command -v nginx); else
  mkdir -p debs; (cd debs && apt-get download nginx nginx-common >/dev/null)
  for deb in debs/*.deb; do dpkg -x "$deb" nginx/root; done
  nginx=$dir/nginx/root/usr/sbin/nginx
fi
echo "nginx: $("$nginx" -v 2>&1)"
head -c 10240 /dev/urandom >files/small.bin
for f in mid:$mid big:$big; do
  head -c $((${f#*:} * 1024 * 1024)) /dev/zero |
    openssl enc -aes-128-ctr -nosalt -pass "pass:${f%%:*}$(date +%s%N)" -pbkdf2 >"files/${f%%:*}.bin"
done
(cd tls
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 -subj /CN=s3-bench-ca \
  -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$name" -keyout key.pem -out cert.csr 2>/dev/null
printf 'subjectAltName=DNS:%s\n' "$name" >san.ext
openssl x509 -req -in cert.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 7 -extfile san.ext -out cert.pem 2>/dev/null
rm -f ca.key cert.csr san.ext ca.srl)
workers=$(taskset -c "$cpus" nproc)
cat >nginx/nginx.conf <<NGINX
worker_processes $workers;
pid $dir/nginx/nginx.pid;
error_log $dir/nginx/error.log;
daemon off;
events { worker_connections 4096; }
http {
    access_log off;
    sendfile on;
    tcp_nopush on;
    keepalive_requests 100000;
    types { }
    default_type application/octet-stream;
    client_body_temp_path $dir/nginx/tmp;
    proxy_temp_path $dir/nginx/tmp;
    fastcgi_temp_path $dir/nginx/tmp;
    uwsgi_temp_path $dir/nginx/tmp;
    scgi_temp_path $dir/nginx/tmp;
    server {
        listen 127.0.0.1:$port;
        listen 127.0.0.1:$((port + 1));
        listen 127.0.0.1:$((port + 2)) ssl;
        ssl_certificate $dir/tls/cert.pem;
        ssl_certificate_key $dir/tls/key.pem;
        location /files/ { alias $dir/files/; }
    }
}
NGINX
# Kept for `restart`.
printf 'sudo systemd-run --quiet --unit=%q -p User=%q -p LimitNOFILE=65536 -p CPUAffinity=%q %q -p %q -e %q -c %q\n' \
  "$unit-nginx" "$(id -un)" "$cpus" "$nginx" "$dir/nginx" "$dir/nginx/error.log" "$dir/nginx/nginx.conf" >nginx/start.sh
bash nginx/start.sh
(cd files && sha256sum ./*.bin | sed 's| \./| |') >files.sha256
for f in files/*.bin; do echo "$(basename "$f") $(stat -c %s "$f")"; done >files.size
EOF
  on_server "$DIR" <<<'cat "$HOME/$1/files.sha256"' >"$LOAD_RUN/files.sha256"
  on_server "$DIR" <<<'cat "$HOME/$1/files.size"' >"$LOAD_RUN/files.size"
  local store
  for store in $(store_names); do start_unit "$store" 1; done
  on_server "$DIR" <<<'cat "$HOME/$1/config-"*.toml' |
    sed -E 's/^(endpoint|bucket) = .*/\1 = "<from the route'"'"'s environment file>"/' >"$LOAD_RUN/config.toml"
  log "setup: files $(tr '\n' ' ' <"$LOAD_RUN/files.size"); stores $(store_names); prefix $PREFIX"
}

# Writes a store's configuration and starts its unit: on an empty store (fresh = 1), or on what
# it holds (0, for `restart`).
start_unit() { # <store> <fresh>
  local store=$1 env=-
  [ "$store" = fs ] || env=$(env_of "$store")
  on_server "$UNIT-$store" "$DIR" "$BINARY" "$store" "$(port_of "$store")" "$(admin_of "$store")" \
    "$PORT" "$SERVER_CPUS" "$NAME" "$env" "$PREFIX$store/" "$2" "$BLOB_EXTRA" "$ARENA_MAX" <<'EOF'
set -eu
unit=$1 dir=$HOME/$2 binary=$HOME/$3 store=$4 port=$5 admin=$6 origin=$7 cpus=$8 name=$9 env=${10} prefix=${11}
fresh=${12} extra=${13} arena=${14}
sudo systemctl stop "$unit" 2>/dev/null || true; sudo systemctl reset-failed "$unit" 2>/dev/null || true
data=$dir/data/$store
if [ "$fresh" = 1 ] && [ -d "$data" ]; then rm -r --one-file-system -- "$data"; fi
mkdir -p "$data/spool"
if [ "$store" = fs ]; then
  blob=$(printf '[blob]\ntype = "fs"\npath = "%s/blobs"\n' "$data")
else
  blob=$(sudo cat "$env" | (set -a; eval "$(cat)"; set +a
    printf '[blob]\ntype = "s3"\nendpoint = "%s"\nregion = "%s"\nbucket = "%s"\nprefix = "%s"\n' \
      "$S3_ENDPOINT" "${S3_REGION:-${AWS_REGION:-us-east-1}}" "$S3_BUCKET" "$prefix"
    if [ -n "${S3_CA_FILE:-}" ]; then printf 'ca_file = "%s"\n' "$S3_CA_FILE"; fi
    if [ -n "$extra" ]; then printf '%s\n' "$extra"; fi))
fi
cat >"$dir/config-$store.toml" <<TOML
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
address = "127.0.0.1:$port"

[[listener]]
name = "https"
address = "127.0.0.1:$((port + 1))"
tls = { cert = "$dir/tls/cert.pem", key = "$dir/tls/key.pem" }

[[cache]]
name = "files"
type = "http"
hosts = ["$name"]
path_prefix = "/files"
upstream = "http://127.0.0.1:$origin/files"
paths = ["/**"]
class = "immutable"

$blob

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
"$binary" check-config --config "$dir/config-$store.toml" >/dev/null
envfile=(); [ "$env" = - ] || envfile=(-p EnvironmentFile="$env")
arenas=(); [ -z "$arena" ] || arenas=(-p Environment=MALLOC_ARENA_MAX="$arena")
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p LimitNOFILE=65536 -p CPUAffinity="$cpus" \
  "${arenas[@]}" "${envfile[@]}" "$binary" serve --config "$dir/config-$store.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
echo "$unit ready on 127.0.0.1:$port (plain) and :$((port + 1)) (TLS)"
EOF
}

# The URL and curl options of a file on a target: prints "<url> <ca|-> <resolve|->".
target_url() { # <target> <scheme> <file>
  local p
  case $1 in
    nginx) if [ "$2" = http ]; then p=$((PORT + 1)); else p=$((PORT + 2)); fi ;;
    *) if [ "$2" = http ]; then p=$(port_of "$1"); else p=$(port_of "$1" 1); fi ;;
  esac
  echo "$2://$NAME:$p/files/$3 \$HOME/$DIR/tls/ca.pem $NAME:$p:127.0.0.1"
}

fill() {
  local store file hex key where t0 t1 t2 c0 c2 out size ttfb got
  for store in $(store_names); do
    for file in small.bin mid.bin big.bin; do
      hex=$(sha_of "$file"); size=$(size_of "$file")
      if [ "$store" = fs ]; then
        key=sha256/${hex:0:2}/${hex:2:2}/$hex; where="\$HOME/$DIR/data/fs/blobs"
      else
        key=$(key_of "$hex" "$store"); where=$(env_of "$store")
      fi
      read -r url _ resolve <<<"$(target_url "$store" http "$file")"
      c0=$(cpu_us "$UNIT-$store")
      out=$(on_server "$url" "$resolve" "$DIR" "$where" "$key" <<'EOF'
set -eu
url=$1 resolve=$2 dir=$HOME/$3 where=${4/\$HOME/$HOME} key=$5
t0=$(date +%s.%N)
r=$(curl -fsS --resolve "$resolve" -o /dev/null -w '%{time_starttransfer} %{size_download}' "$url")
t1=$(date +%s.%N)
for _ in $(seq 6000); do bash "$dir/helper.sh" present "$where" "$key" 2>/dev/null && break; sleep 0.1; done
t2=$(date +%s.%N)
bash "$dir/helper.sh" present "$where" "$key" || { echo "not stored after 600 s" >&2; exit 1; }
echo "$t0 $t1 $t2 $r"
EOF
      )
      c2=$(cpu_us "$UNIT-$store")
      read -r t0 t1 t2 ttfb got <<<"$out"
      check "$(holds [ "$got" = "$size" ])" "s3 fill $store $file: $got of $size bytes"
      out=$(jq -nc --arg t "$store" --arg f "$file" --argjson b "$size" --argjson t0 "$t0" --argjson t1 "$t1" \
        --argjson t2 "$t2" --argjson ttfb "$ttfb" --argjson cpu "$((c2 - c0))" '
        {step: "fill", target: $t, file: $f, bytes: $b, fetch_s: (($t1 - $t0) * 1000 | round / 1000),
         fetch_mb_s: ($b / 1e6 / ($t1 - $t0) | round), ttfb_ms: ($ttfb * 1000 | round),
         store_s: (($t2 - $t1) * 1000 | round / 1000),
         store_mb_s: (if $t2 > $t1 then ($b / 1e6 / ($t2 - $t1) | round) else null end),
         cpu_s: ($cpu / 1e6 * 1000 | round / 1000), cpu_s_per_gb: ($cpu / 1e6 / ($b / 1e9) * 1000 | round / 1000)}')
      result "$out"
      log "$(jq -r '"fill \(.target) \(.file): fetched in \(.fetch_s) s (\(.fetch_mb_s) MB/s, first byte \(.ttfb_ms) ms), in the store \(.store_s) s later (\(.store_mb_s) MB/s), CPU \(.cpu_s) s (\(.cpu_s_per_gb) s/GB)"' <<<"$out")"
    done
  done
  for store in "${ROUTE_NAMES[@]}"; do raw_rate "$store"; done
}

# The S3 service's own rate for the big file: one PutObject and one GetObject, each with the
# HTTP version curl negotiates (h2 where the endpoint offers it) and with HTTP/1.1, the version
# the store's client speaks.
raw_rate() { # <route>
  local env key out op http code ttfb total ip up down version bytes
  env=$(env_of "$1"); key=${PREFIX}$1/raw/big.bin
  for http in negotiated http1.1; do
    for op in put get; do
      out=$(on_server "$DIR" "$env" "$key" "$op" "$http" <<'EOF'
set -eu
dir=$HOME/$1 env=$2 key=$3 op=$4 http=$5
w='%{http_code} %{time_starttransfer} %{time_total} %{remote_ip} %{size_upload} %{size_download} %{http_version}'
v=(); [ "$http" = negotiated ] || v=(--http1.1)
if [ "$op" = put ]; then
  bash "$dir/helper.sh" s3 "$env" PUT "$key" "${v[@]}" -f -T "$dir/files/big.bin" -H 'x-amz-content-sha256: UNSIGNED-PAYLOAD' -o /dev/null -w "$w"
else
  bash "$dir/helper.sh" s3 "$env" GET "$key" "${v[@]}" -f -o /dev/null -w "$w"
fi
EOF
      )
      read -r code ttfb total ip up down version <<<"$out"
      bytes=$((up > down ? up : down))
      check "$(holds [ "$code" = 200 ])" "s3 raw $1 $op ($http): HTTP $code"
      out=$(jq -nc --arg r "$1" --arg op "$op" --argjson b "$bytes" --argjson s "$total" --argjson f "$ttfb" --arg ip "$ip" \
        --arg v "$version" '{step: "raw", route: $r, op: $op, http: $v, bytes: $b, seconds: $s,
          mb_s: ($b / 1e6 / $s | round), ttfb_ms: ($f * 1000 | round), peer: $ip}')
      result "$out"
      log "$(jq -r '"raw \(.route) \(.op) HTTP/\(.http): \(.bytes / 1048576 | round) MiB in \(.seconds | . * 100 | round / 100) s, \(.mb_s) MB/s, first byte \(.ttfb_ms) ms (\(.peer))"' <<<"$out")"
    done
  done
}

# A burst of small cold fills per store: FILLS new files, FILL_CLIENTS clients at once, and the
# time until all of them are in the store.
fills() {
  local tag store where prefix base resolve c0 c2 out t0 t1 t2 ok stored
  tag=$(date -u +%Y%m%dT%H%M%S)
  on_server "$DIR" "$tag" "$FILLS" "$FILL_KIB" <<'EOF'
set -eu
d=$HOME/$1/files/fills/$2; mkdir -p "$d"
for i in $(seq "$3"); do head -c $(($4 * 1024)) /dev/urandom >"$d/f$i.bin"; done
EOF
  for store in $(store_names); do
    wanted "$store" || continue
    if [ "$store" = fs ]; then
      where="\$HOME/$DIR/data/fs/blobs" prefix=-
    else
      where=$(env_of "$store") prefix=${PREFIX}$store/sha256/
    fi
    read -r base _ resolve <<<"$(target_url "$store" http "fills/$tag")"
    c0=$(cpu_us "$UNIT-$store")
    out=$(on_server "$DIR" "$where" "$prefix" "$base" "$resolve" "$FILLS" "$FILL_CLIENTS" "$CLIENT_CPUS" <<'EOF'
set -eu
dir=$HOME/$1 where=${2/\$HOME/$HOME} prefix=$3 base=$4 resolve=$5 n=$6 clients=$7 cpus=$8
count() {
  if [ "$prefix" = - ]; then find "$where" -type f 2>/dev/null | wc -l
  else bash "$dir/helper.sh" ls "$where" "$prefix" | wc -l; fi
}
before=$(count)
t0=$(date +%s.%N)
for w in $(seq "$clients"); do
  for i in $(seq "$w" "$clients" "$n"); do printf 'url = "%s/f%d.bin"\noutput = "/dev/null"\n' "$base" "$i"; done |
    taskset -c "$cpus" curl -s --http1.1 --resolve "$resolve" -w '%{http_code}\n' -K - >"$dir/fills.$w" &
done
wait
t1=$(date +%s.%N)
ok=$(cat "$dir"/fills.* | grep -c '^200$' || true)
rm -f "$dir"/fills.*
stored=0
for _ in $(seq 3000); do
  stored=$(($(count) - before)); [ "$stored" -lt "$n" ] || break; sleep 0.1
done
t2=$(date +%s.%N)
echo "$t0 $t1 $t2 $ok $stored"
EOF
    )
    c2=$(cpu_us "$UNIT-$store")
    read -r t0 t1 t2 ok stored <<<"$out"
    check "$(holds [ "$ok" = "$FILLS" ])" "s3 fills $store: $ok of $FILLS answered 200"
    check "$(holds [ "$stored" -ge "$FILLS" ])" "s3 fills $store: $stored of $FILLS in the store"
    out=$(jq -nc --arg t "$store" --argjson n "$FILLS" --argjson k "$FILL_KIB" --argjson c "$FILL_CLIENTS" \
      --argjson ok "$ok" --argjson st "$stored" --argjson t0 "$t0" --argjson t1 "$t1" --argjson t2 "$t2" \
      --argjson cpu "$((c2 - c0))" '
      {step: "fills", target: $t, files: $n, kib: $k, clients: $c, ok: $ok, stored: $st,
       fetch_s: (($t1 - $t0) * 1000 | round / 1000), store_s: (($t2 - $t0) * 1000 | round / 1000),
       fills_s: ($n / ($t2 - $t0) | round), cpu_s: ($cpu / 1e6 * 1000 | round / 1000),
       cpu_ms_per_fill: ($cpu / 1e3 / $n * 1000 | round / 1000)}')
    result "$out"
    log "$(jq -r '"fills \(.target): \(.files) of \(.kib) KiB, \(.clients) clients: fetched in \(.fetch_s) s, all in the store after \(.store_s) s (\(.fills_s) fills/s), CPU \(.cpu_ms_per_fill) ms/fill"' <<<"$out")"
  done
}

# One measured run; logs and records it.
run() { # <target> <scheme> <file> <streams>
  local target=$1 scheme=$2 file=$3 streams=$4 size per url ca resolve unit=- env=- pid=- out h0 h1
  size=$(size_of "$file")
  if [ "$file" = small.bin ]; then per=$SMALL_REQUESTS; else
    per=$(((LARGE_GIB * 1073741824 / size + streams - 1) / streams)); [ "$per" -ge 1 ] || per=1
  fi
  case $target in
    raw-*)
      env=$(env_of "${target#raw-}")
      url=$(on_server "$env" <<<'sudo cat "$1" | (set -a; eval "$(cat)"; echo "$S3_ENDPOINT/$S3_BUCKET")')/$(key_of "$(sha_of "$file")" "${target#raw-}")
      ca=- resolve=- ;;
    *)
      read -r url ca resolve <<<"$(target_url "$target" "$scheme" "$file")"
      if [ "$target" = nginx ]; then unit=$UNIT-nginx; else unit=$UNIT-$target; fi
      [ "$target" = nginx ] || [ "$target" = fs ] || pid=$(mainpid "$target") ;;
  esac
  if [ "$pid" != - ]; then h0=$(s3_handshakes "$target"); else h0=0; fi
  out=$(on_server "$DIR" "$unit" "$streams" "$per" "$url" "$env" "$ca" "$resolve" "$pid" "$CLIENT_CPUS" <<'EOF'
d=$HOME/$1; shift; ca=${6/\$HOME/$HOME}
bash "$d/helper.sh" load "$1" "$2" "$3" "$4" "$5" "$ca" "$7" "$8" "$9"
EOF
  )
  if [ "$pid" != - ]; then h1=$(s3_handshakes "$target"); else h1=0; fi
  out=$(jq -c --arg t "$target" --arg s "$scheme" --arg f "$file" --argjson n "$streams" --argjson h "$((h1 - h0))" \
    '{step: "hit", target: $t, scheme: $s, file: $f, streams: $n} + . + {s3_handshakes: $h}' <<<"$out")
  result "$out"
  log "$(jq -r '"hit \(.file) \(.streams)x \(.scheme) \(.target) HTTP/\(.http): \(.req_s) req/s \(.mb_s) MB/s, first byte p50 \(.ttfb_p50_ms) p99 \(.ttfb_p99_ms) ms, total p50 \(.total_p50_ms) p99 \(.total_p99_ms) ms, CPU \(.cpu_ms_per_req) ms/req \(.cpu_s_per_gb) s/GB\(if .s3_handshakes > 0 then ", \(.s3_handshakes) S3 TLS handshakes" else "" end)\(if .peers != "-" then ", peers " + .peers else "" end)\(if .not_200 > 0 then ", \(.not_200) not 200" else "" end)"' <<<"$out")"
  check "$(jq -e '.not_200 == 0' <<<"$out" >/dev/null && echo 0 || echo 1)" "s3 hit $file ${streams}x $scheme $target: every answer 200"
}

hit() {
  local file streams scheme target route
  for file in $FILES; do
    for streams in $STREAMS; do
      for scheme in $SCHEMES; do
        for target in nginx $(store_names); do
          if wanted "$target"; then run "$target" "$scheme" "$file" "$streams"; fi
        done
      done
      for route in "${ROUTE_NAMES[@]}"; do
        if wanted "raw-$route"; then run "raw-$route" s3 "$file" "$streams"; fi
      done
    done
  done
}
wanted() { case " $TARGETS " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

# Starts nginx and the units again on what they hold (after the host restarted, say).
restart() {
  local store
  on_server "$DIR" <<<'sudo systemctl reset-failed '"$UNIT"'-nginx 2>/dev/null || true; bash "$HOME/$1/nginx/start.sh"'
  for store in $(store_names); do start_unit "$store" 0; done
}

# perf record of the profiled route's unit while a snippet runs on the host.
perf_during() { # <name> <snippet>
  local name=$1 snippet=$2 pid
  pid=$(mainpid "$PROFILE_ROUTE")
  on_server "$DIR" "$name" "$pid" "$PROFILE_SECONDS" "$snippet" <<'EOF' >"$LOAD_RUN/$name.top"
set -eu
dir=$HOME/$1 name=$2 pid=$3 secs=$4
mkdir -p "$dir/profile"; cd "$dir/profile"
sudo perf record -F 999 -g -p "$pid" -o "$name.data" -- sleep "$secs" >/dev/null 2>&1 &
perf=$!
sleep 1
timeout "$((secs - 2))" bash -c "$5" >/dev/null 2>&1 || true
wait "$perf" || true
sudo perf report -i "$name.data" --no-children -g none --sort dso,symbol --stdio 2>/dev/null | grep -E '^ +[0-9]' | head -40 | sed -E 's/ +$//; s/ {2,}/  /g'
EOF
  on_server "$DIR" "$name" <<'EOF' >"$LOAD_RUN/$name.folded"
cd "$HOME/$1/profile"
PATH=$HOME/.local/bin:$PATH
if command -v inferno-collapse-perf >/dev/null; then sudo perf script -i "$2.data" 2>/dev/null | inferno-collapse-perf; fi
EOF
  if [ -s "$LOAD_RUN/$name.folded" ]; then
    ssh -o BatchMode=yes "$E2E_SERVER" "PATH=\$HOME/.local/bin:\$PATH inferno-flamegraph --title $(printf %q "$name")" \
      <"$LOAD_RUN/$name.folded" >"$LOAD_RUN/$name.svg" || true
  fi
  on_server "$DIR" "$name" <<<'sudo rm -f "$HOME/$1/profile/$2.data"'
  # Each stack's weight (its share of the cycles), whole and in SHA-256 frames.
  local weight sha
  weight=$(awk '{ n += $NF } END { print n + 0 }' "$LOAD_RUN/$name.folded")
  sha=$(awk 'tolower($0) ~ /sha256|sha2::/ { n += $NF } END { print n + 0 }' "$LOAD_RUN/$name.folded")
  result "$(jq -nc --arg n "$name" --argjson s "$weight" --argjson h "$sha" \
    '{step: "profile", name: $n, weight: $s, sha256_weight: $h, sha256_pct: (if $s > 0 then ($h * 1000 / $s | round / 10) else null end)}')"
  log "profile $name: $(awk -v s="$weight" -v h="$sha" 'BEGIN { printf "%.1f", (s > 0 ? 100 * h / s : 0) }')% of the cycles in SHA-256; top in $name.top"
  head -12 "$LOAD_RUN/$name.top"
}

profile() {
  local small big port
  port=$(port_of "$PROFILE_ROUTE")
  small="cd \$HOME/$DIR && for w in \$(seq 32); do for i in \$(seq 2000); do printf 'url = \"http://$NAME:$port/files/small.bin\"\noutput = \"/dev/null\"\n'; done | taskset -c $CLIENT_CPUS curl -s --resolve $NAME:$port:127.0.0.1 -K - & done; wait"
  big="for w in \$(seq 8); do taskset -c $CLIENT_CPUS curl -s --resolve $NAME:$port:127.0.0.1 -o /dev/null http://$NAME:$port/files/big.bin & done; wait"
  perf_during "s3-$PROFILE_ROUTE-hit-small-32x" "$small"
  perf_during "s3-$PROFILE_ROUTE-hit-big-8x" "$big"
  # A new file, so the fill is cold; the profile covers the fetch and the put after it.
  on_server "$DIR" "$BIG_MIB" <<<'head -c $(($2 * 1048576)) /dev/zero | openssl enc -aes-128-ctr -nosalt -pass "pass:p$(date +%s%N)" -pbkdf2 >"$HOME/$1/files/profile.bin"'
  perf_during "s3-$PROFILE_ROUTE-fill-1x" "curl -s --resolve $NAME:$port:127.0.0.1 -o /dev/null http://$NAME:$port/files/profile.bin; sleep 60"
}

clean() {
  local route env n left
  on_server "$UNIT" "$DIR" <<'EOF'
set -eu
unit=$1 dir=$HOME/$2
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in $(systemctl list-units --all --plain --no-legend "$unit*" | awk '{ print $1 }'); do
  sudo systemctl stop "$u" 2>/dev/null || true; sudo systemctl reset-failed "$u" 2>/dev/null || true
done
echo "  units stopped"
EOF
  for route in "${ROUTE_NAMES[@]}"; do
    env=$(env_of "$route")
    on_server "$DIR" "$env" "$PREFIX" <<'EOF' >"$LOAD_RUN/clean-$route.txt"
set -eu
h="bash $HOME/$1/helper.sh"
$h uploads "$2" "$3" | while read -r key id; do
  $h s3 "$2" DELETE "$key?uploadId=$(jq -rn --arg v "$id" '$v | @uri')" -f && echo "aborted $key"
done
$h ls "$2" "$3" >"$HOME/$1/listing"
echo "listed $(wc -l <"$HOME/$1/listing") objects under $3"
while read -r key _; do $h s3 "$2" DELETE "$key" -f && echo "deleted $key"; done <"$HOME/$1/listing"
echo "left: $($h ls "$2" "$3" | wc -l) objects, $($h uploads "$2" "$3" | wc -l) uploads"
EOF
    n=$(grep -m1 '^listed' "$LOAD_RUN/clean-$route.txt")
    left=$(tail -1 "$LOAD_RUN/clean-$route.txt")
    log "clean $route: $n; $left"
    check "$(holds [ "$left" = "left: 0 objects, 0 uploads" ])" "s3 clean $route: nothing left under $PREFIX"
  done
  on_server "$DIR" <<<'if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "$HOME/$1"; fi; echo "  $HOME/$1 removed"'
}

for step in "$@"; do
  case $step in
    setup | fill | fills | hit | profile | restart | clean) log "== s3 $step"; "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
