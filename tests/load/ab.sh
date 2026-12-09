#!/usr/bin/env bash
# Warm hits of several cachedaddy builds and nginx as a caching proxy side by side on one host,
# rounds alternating: MB and requests per CPU-second of each server, requests/s and the p99 of
# small responses, per case (plain HTTP or TLS, cipher suite, key exchange, one stream or many,
# large files, small ones or a mix shaped like CI traffic). For an A/B of builds (a regression, a
# fix) and for the comparison with nginx as a caching proxy (the README's chart; tests/load/
# README.md, *Reference setup for the nginx comparison*), on the same files, certificate and CPUs.
#   setup    nginx unpacked from the distribution's packages into the host's run directory
#            (`apt-get download`, `dpkg -x`; nothing installed), a test CA and certificate, the
#            files (LOAD_AB_BIG_MB of one large file, the mix's sizes, the pull's), nginx (the origin on
#            loopback, and plain and TLS listeners serving the files itself), the nginx caching
#            proxies (LOAD_AB_NGINX_CACHE) and one transient unit per build, each pinned
#            to LOAD_AB_SERVER_CPUS with plain and TLS listeners of its own, its own data; every
#            file fetched once through each build and checked by SHA-256
#   compare  LOAD_AB_ROUNDS rounds; in each, every case, and in each case every server in turn
#            (the order rotates by round, so drift weighs on all alike), after one unmeasured
#            pass per server and case. Per run: MB/s, requests/s, the server's cores (its unit's
#            cgroup CPU time), MB and requests per CPU-second, the host's steal, the client's CPU,
#            p50 and p99 of the responses under 1 MiB; then the medians per server and case
#   tls      what each server's TLS listener agrees with the client, as the client sees it: the
#            protocol, cipher suite and key exchange group of the client's default offer (openssl
#            s_client) and of the chart's TLS cases (curl, offering TLS_AES_256_GCM_SHA384
#            alone), the session tickets each sends and whether a ticket resumes; and the kernel's
#            TLS counters on the host (`/proc/net/tls_stat`, the `tls` module loaded so they
#            exist), which compare prints again at its end
#   stop     stop every unit and remove the host's run directory and the client's files
# Usage: ab.sh setup tls compare stop
#
# Cases (LOAD_AB_CASES, space-separated), each <files>-<transport>[-<option>]-<streams>:
#   big-plain-1, big-plain-N       the large file over plain HTTP, 1 stream (3 times) or N at once
#   big-aes128-1, big-aes128-N     ... over TLS 1.3 with TLS_AES_128_GCM_SHA256 (HTTP/1.1)
#   big-aes256-*, big-chacha-*     ... TLS_AES_256_GCM_SHA384, TLS_CHACHA20_POLY1305_SHA256
#                                  (any case's files take aes128, aes256 or chacha: small-aes256-1,
#                                  mix-aes256-N, the README chart's TLS cases)
#   big-tls-N                      ... TLS with the client's default offer (the server's choice)
#   small-plain-N, small-tls-N     a 10 KiB file, N clients each LOAD_AB_SMALL_REQUESTS times over
#                                  one kept-alive connection (small-*-1: one client)
#   hs-pq-N, hs-x25519-N           the 10 KiB file over a new TLS connection per request, the
#                                  client offering X25519MLKEM768 alone or X25519 alone
#   <files>-<transport>-h2-<n>     ... over HTTP/2 (TLS's ALPN, or prior knowledge in plain HTTP):
#                                  n clients (1 or N), each one connection carrying
#                                  LOAD_AB_H2_STREAMS (32) streams at once (big: as many copies
#                                  of the large file), e.g. small-aes256-h2-1, big-aes256-h2-1.
#                                  Over TLS every answer must be HTTP/2: a build picks h2 for a
#                                  client offering both only with
#                                  LOAD_AB_TLS_<label>='http_version = "http2"'
#   <files>-<transport>-alpn-<n>   ... the client offering h2 and http/1.1 by ALPN, as most do:
#                                  the server's offer decides (a build's http_version)
#   <files>-<transport>-mux-<n>    ... the same offer, each client's transfers LOAD_AB_MUX (8) at
#                                  once: one connection's streams under HTTP/2, a connection each
#                                  under HTTP/1.1 (curl waits for its first connection's answer
#                                  before opening more there, which shows in its p99)
#   <files>-<transport>-muxh1-<n>  ... as mux, the client offering http/1.1 alone: a connection
#                                  per transfer in flight from the start, as Go's net/http does
#                                  once ALPN has said HTTP/1.1
#   pull-<transport>-<option>-<n>  an image pull: blobs of 500, 200, 50 and 10 MB, then
#                                  LOAD_AB_PULL_SMALL (100) small requests (2 and 14 KiB), each
#                                  client walking them in order; with mux or muxh1, LOAD_AB_MUX at once
#   mix-tls-N, mix-plain-N         N clients each walking a list of the mix's files in a shuffled
#                                  order over one kept-alive connection: by count 26 % 2 KiB, 52 %
#                                  14 KiB, 15 % 300 KiB, 5.5 % 5 MiB, 1.2 % 100 MiB and a rare
#                                  large file, which is how CI traffic's responses fall (bytes
#                                  dominated by the large ones, requests by the small)
# N is LOAD_AB_STREAMS (32).
#
# Builds (LOAD_AB_BUILDS): space-separated `label=path`, the path a cachedaddy binary on the host
# relative to the SSH user's home. Build i listens on LOAD_AB_PORT + 2i (plain) and + 2i + 1
# (TLS), its admin on 127.0.0.1:LOAD_AB_ADMIN_PORT + i; nginx on LOAD_AB_NGINX_PORT and + 1, its
# origin on LOAD_AB_ORIGIN_PORT.
# LOAD_AB_KX, when set, is every build's listener `key_exchange` (builds that predate the setting
# refuse it). LOAD_AB_ENV_<label> (the label with any character but letters, digits and `_` as
# `_`), when set, is space-separated NAME=value pairs in that build's environment, to compare one
# binary with a setting and without. LOAD_AB_TLS_<label>, when set, is added to that build's TLS
# listener's inline table (e.g. `kernel = false`, to keep its connections in user space).
# LOAD_AB_STDOUT, when set, is every build's unit's
# `StandardOutput=` (`null`, or `append:<file>`): by default the units log to the journal, whose
# work per access line can cap a fast host's requests/s (the docs, *When stdout's reader falls
# behind*), so set it when the server rather than the journal is to be measured.
# LOAD_AB_NGINX_CACHE, space-separated (`nginx-cache` by default; empty for none), is nginx as a
# caching reverse proxy in front of the same origin, the comparison, each its own unit on the same
# CPUs: `nginx-cache` (LOAD_AB_NGINX_PORT + 2 and + 3) logs a JSON line per request to the
# journal through syslog, as cachedaddy's units log theirs to the journal through stdout;
# `nginx-cache-nolog` (+ 4 and + 5) is the same with the access log off; `nginx-cache-ktls`
# (+ 6 and + 7) is nginx-cache with kernel TLS (below); `nginx-cache-h2` (+ 8 and + 9) is
# nginx-cache with `http2 on` (ALPN offers h2 first) and `nginx-cache-h2ktls` (+ 10 and + 11) the
# same with kernel TLS, which OpenSSL applies to HTTP/2's connections too. Their cache (proxy_cache_path, sendfile, the lock and revalidation on, 200s fresh
# for a week, so every warm request is a hit) is on the same disk as the builds' stores, warmed by
# setup's fetch like theirs, and every measured response must say HIT (X-Cache-Status, counted by
# the clients; the journal's own rate limit may drop log lines, so the log cannot be counted).
# Their TLS listener is the builds' listener's, so that both do the same TLS work: TLS 1.3 alone
# with X25519MLKEM768 alone (`ssl_ecdh_curve`; the builds' default `pq-only`), or under
# LOAD_AB_KX=pq-first TLS 1.2 too and X25519MLKEM768, X25519, P-256 and P-384; the TLS 1.3 suites
# the builds offer, in their order (`ssl_conf_command Ciphersuites`: AES-256-GCM, AES-128-GCM,
# ChaCha20-Poly1305), the client's order choosing on both; the same certificate; session tickets
# at their defaults on both (each sends two per TLS 1.3 connection, which a client that kept one
# could resume with: the clients here never do, every measured connection being a new curl
# process's one connection, so every handshake is a full one); and kernel TLS only where asked for
# (nginx encrypts in user space without `ssl_conf_command Options KTLS`; a build hands a
# TLS 1.3 HTTP/1.1 connection to the kernel when the `tls` module is loaded, unless its listener
# says `kernel = false`, and builds that predate kernel TLS never do). The `tls` step shows what
# is agreed. Without kernel TLS nginx reads a cached file into `output_buffers`
# and encrypts from them: 4 x 256k (rather than the default 2 x 32k) and `ssl_buffer_size 64k`
# (rather than 16k) were its best on the large file over TLS (about a tenth more MB per
# CPU-second than the defaults). `nginx-cache-ktls` adds `ssl_conf_command Options KTLS` to its
# TLS listener: OpenSSL hands the records' encryption to the kernel after the handshake, and
# `sendfile` serves TLS too: nginx's best case for TLS, as kernel TLS is cachedaddy's. Each run
# counts the connections the kernel took over (`ktls_conns`, from TlsTxSw in /proc/net/tls_stat),
# which must be more than 0 over TLS for the servers in LOAD_AB_KTLS (space-separated labels;
# `nginx-cache-ktls` by default) and 0 for every other server and over plain HTTP. A cachedaddy
# build moves a connection into the kernel only before a file response of 64 KiB or more, so
# its 10 KiB and new-connection cases must have none, unless a warm background of TLS
# downloads runs (a cold fill streams, and moves nothing).
# compare ends by reporting, per unit, the access lines the journal kept against the requests
# answered: its rate limit (journald.conf's RateLimitBurst, 10,000 lines per 30 s per unit by
# default) discards the rest after the unit has written them, the builds' and nginx-cache's alike.
# LOAD_AB_NGINX=true adds nginx serving the files itself, its access log off (`nginx`), as a
# contestant: a ceiling, since it does none of a cache's work; off by default. Its unit runs either
# way, as the origin.
#
# Clients (LOAD_AB_CLIENTS): space-separated SSH targets that each run every case's
# LOAD_AB_STREAMS streams at once, for a server one client host cannot saturate; E2E_CLIENT
# alone by default. A run's requests and bytes are summed over them, its seconds and client CPU
# the highest, its p50 the median of theirs and its p99 the highest. LOAD_AB_BG_CLIENT, when set,
# is an SSH target that during every measured run downloads the large file over TLS from the
# server measured in LOAD_AB_BG_STREAMS (4) streams again and again: long, CPU-heavy responses
# beside the case's own, to see how small requests fare next to them (its p99 and requests/s; the
# server's CPU then counts the background's work too), over LOAD_AB_BG_HTTP: `http1.1` (the
# default) or `http2` (curl offering h2 and http/1.1, the server's offer deciding). LOAD_AB_BG_COLD, when
# set, is a file those streams fetch instead, each time with a query no request asked before:
# cold fills, hashed while streamed and written (LOAD_AB_CACHE_EXTRA keeps the store's size in
# bounds). Each run's result counts the background's downloads finished while it ran
# (`bg_done`) and their rate (`bg_per_s`), so that a build's small requests are compared at the
# background work it got through. LOAD_AB_CACHE_EXTRA, when set, is TOML added to every
# build's cache (e.g. `max_size = "8GiB"`). Everything runs as the SSH user; the host needs systemd, passwordless sudo, curl,
# openssl, apt-get and dpkg; the client curl (with OpenSSL 3.5 or later for the hs-pq case) and
# mise (tests/e2e/lib.sh: the mix's URL list).
# results.jsonl, one object per run: round, case, server, requests, bytes, seconds, cpu_seconds,
# mb_per_cpu_s, req_per_cpu_s, steal_pct, client_cpu_pct, p50_ms, p99_ms (responses under 1 MiB),
# not_200, cs_per_req (the server's context switches per request, voluntary and not, from its
# unit's threads), log_dropped (the JSON lines a build's stdout writer dropped during the run,
# `[log] overflow = "drop"`, the default; 0 for nginx), ktls_conns (connections the host handed to
# kernel TLS during the run), cache_hits (responses whose X-Cache-Status was HIT: every one of
# nginx-cache's), bg_done and bg_per_s (the background's downloads finished, and per second),
# conns (the connections the clients opened) and h2_responses (the answers over HTTP/2).
# Remote snippets are single-quoted on purpose: they expand on the hosts.
# shellcheck disable=SC2016

set -euo pipefail
: "${E2E_SERVER:?set E2E_SERVER to the SSH target of the server host}"
: "${E2E_CLIENT:?set E2E_CLIENT to the SSH target of the client host}"
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BUILDS=${LOAD_AB_BUILDS:?set LOAD_AB_BUILDS to label=path pairs of cachedaddy binaries on the host}
UNIT=${LOAD_AB_UNIT:-cachedaddy-ab}
DIR=${LOAD_AB_DIR:-load-ab}
PORT=${LOAD_AB_PORT:-18300}
ADMIN_PORT=${LOAD_AB_ADMIN_PORT:-28300}
NGINX=${LOAD_AB_NGINX:-false}
NGINX_PORT=${LOAD_AB_NGINX_PORT:-18290}
ORIGIN_PORT=${LOAD_AB_ORIGIN_PORT:-18299}
NGINX_CACHE=${LOAD_AB_NGINX_CACHE-nginx-cache}
for v in $NGINX_CACHE; do
  case $v in nginx-cache | nginx-cache-nolog | nginx-cache-ktls | nginx-cache-h2 | nginx-cache-h2ktls) ;; *) echo "LOAD_AB_NGINX_CACHE: unknown $v (nginx-cache, nginx-cache-nolog, nginx-cache-ktls, nginx-cache-h2, nginx-cache-h2ktls)" >&2; exit 1 ;; esac
done
SERVER_CPUS=${LOAD_AB_SERVER_CPUS:-0-3}
STREAMS=${LOAD_AB_STREAMS:-32}
ROUNDS=${LOAD_AB_ROUNDS:-3}
BIG_MB=${LOAD_AB_BIG_MB:-1000}
SMALL_REQUESTS=${LOAD_AB_SMALL_REQUESTS:-500}
HS_REQUESTS=${LOAD_AB_HS_REQUESTS:-100}
MIX_REQUESTS=${LOAD_AB_MIX_REQUESTS:-300}
KX=${LOAD_AB_KX:-}
KTLS=${LOAD_AB_KTLS-nginx-cache-ktls}
CASES=${LOAD_AB_CASES:-big-plain-1 big-plain-N big-aes128-1 big-aes128-N big-aes256-1 big-aes256-N big-chacha-N small-plain-N small-tls-N mix-tls-N}
NAME=${LOAD_AB_NAME:-ab.load.test}
# Every client host the load runs from at once (each runs LOAD_AB_STREAMS streams).
CLIENTS=${LOAD_AB_CLIENTS:-$E2E_CLIENT}
BG_CLIENT=${LOAD_AB_BG_CLIENT:-}
BG_STREAMS=${LOAD_AB_BG_STREAMS:-4}
BG_COLD=${LOAD_AB_BG_COLD:-}
H2_STREAMS=${LOAD_AB_H2_STREAMS:-32}
MUX=${LOAD_AB_MUX:-8}
PULL_SMALL=${LOAD_AB_PULL_SMALL:-100}
BG_HTTP=${LOAD_AB_BG_HTTP:-http1.1}
case $BG_HTTP in http1.1 | http2) ;; *) echo "LOAD_AB_BG_HTTP: http1.1 or http2, not $BG_HTTP" >&2; exit 1 ;; esac
CLIENT_DIR=${LOAD_AB_CLIENT_DIR:-load-ab}

# The servers measured, as `label plain-port tls-port unit`.
servers() {
  local i=0 entry
  if [ "$NGINX" = true ]; then echo "nginx $NGINX_PORT $((NGINX_PORT + 1)) $UNIT-nginx"; fi
  for entry in $NGINX_CACHE; do
    case $entry in
      nginx-cache) echo "nginx-cache $((NGINX_PORT + 2)) $((NGINX_PORT + 3)) $UNIT-nginx-cache" ;;
      nginx-cache-nolog) echo "nginx-cache-nolog $((NGINX_PORT + 4)) $((NGINX_PORT + 5)) $UNIT-nginx-cache-nolog" ;;
      nginx-cache-ktls) echo "nginx-cache-ktls $((NGINX_PORT + 6)) $((NGINX_PORT + 7)) $UNIT-nginx-cache-ktls" ;;
      nginx-cache-h2) echo "nginx-cache-h2 $((NGINX_PORT + 8)) $((NGINX_PORT + 9)) $UNIT-nginx-cache-h2" ;;
      nginx-cache-h2ktls) echo "nginx-cache-h2ktls $((NGINX_PORT + 10)) $((NGINX_PORT + 11)) $UNIT-nginx-cache-h2ktls" ;;
    esac
  done
  for entry in $BUILDS; do
    echo "${entry%%=*} $((PORT + 2 * i)) $((PORT + 2 * i + 1)) $UNIT-${entry%%=*}"
    i=$((i + 1))
  done
}

setup() {
  record_run "$@"
  on_server "$UNIT" "$DIR" "$NAME" "$BIG_MB" "$NGINX_PORT" "$ORIGIN_PORT" "$SERVER_CPUS" <<'EOF' | tee "$LOAD_RUN/setup.txt"
set -eu
unit=$1 dir=$HOME/$2 name=$3 big=$4 nport=$5 origin=$6 cpus=$7
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in $(systemctl list-units --plain --no-legend "$unit-*" | awk '{ print $1 }'); do
  sudo systemctl stop "$u" || true
  sudo systemctl reset-failed "$u" 2>/dev/null || true
done
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
mkdir -p "$dir/files" "$dir/nginx/temp" "$dir/tls"
cd "$dir"
mkdir debs
(cd debs && apt-get download nginx nginx-common >/dev/null)
for deb in debs/*.deb; do dpkg -x "$deb" nginx/root; done
nginx=$dir/nginx/root/usr/sbin/nginx
echo "nginx: $("$nginx" -v 2>&1)"
echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //'), $(nproc) CPUs, servers on $cpus"
echo "kernel: $(uname -r)"
# Kernel TLS needs the tls module, which the servers (without CAP_NET_ADMIN) cannot load: load it
# before they start, since a build probes for it at startup.
sudo modprobe tls 2>/dev/null || echo "the tls module cannot be loaded: no kernel TLS for anyone"
cd tls
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 -subj /CN=ab-ca \
  -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$name" \
  -keyout key.pem -out cert.csr 2>/dev/null
printf 'subjectAltName=DNS:%s\n' "$name" > san.ext
openssl x509 -req -in cert.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 7 \
  -extfile san.ext -out cert.pem 2>/dev/null
cd ../files
head -c "${big}000000" /dev/urandom > big.bin
head -c 10240 /dev/urandom > small.bin
for size in 2048 14336 307200 5242880 104857600; do head -c "$size" /dev/urandom > "mix-$size.bin"; done
for mb in 10 50 200 500; do head -c "${mb}000000" /dev/urandom > "pull-$mb.bin"; done
cd ..
workers=$(taskset -c "$cpus" nproc)
cat > nginx/nginx.conf <<NGINX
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
    client_body_temp_path $dir/nginx/temp/body;
    proxy_temp_path $dir/nginx/temp/proxy;
    fastcgi_temp_path $dir/nginx/temp/fastcgi;
    uwsgi_temp_path $dir/nginx/temp/uwsgi;
    scgi_temp_path $dir/nginx/temp/scgi;
    server {
        listen 127.0.0.1:$origin;
        listen $nport;
        listen $((nport + 1)) ssl;
        ssl_protocols TLSv1.2 TLSv1.3;
        ssl_certificate $dir/tls/cert.pem;
        ssl_certificate_key $dir/tls/key.pem;
        location /files/ { alias $dir/files/; }
    }
}
NGINX
sudo systemd-run --quiet --unit="$unit-nginx" -p User="$(id -un)" -p LimitNOFILE=65536 \
  -p CPUAffinity="$cpus" "$nginx" -p "$dir/nginx" -e "$dir/nginx/error.log" -c "$dir/nginx/nginx.conf"
EOF
  local variant plain tls
  for variant in $NGINX_CACHE; do
    read -r _ plain tls _ < <(servers | grep "^$variant ")
    on_server "$UNIT" "$DIR" "$variant" "$plain" "$tls" "$ORIGIN_PORT" "$SERVER_CPUS" "$KX" <<'EOF' | tee -a "$LOAD_RUN/setup.txt"
set -eu
unit=$1 dir=$HOME/$2 variant=$3 plain=$4 tls=$5 origin=$6 cpus=$7 kx=$8
# A server's ssl_conf_command lines replace the http block's (an http-level `Options KTLS` is
# ignored there), so kernel TLS goes beside the suites.
ktls=''; case $variant in nginx-cache-ktls | nginx-cache-h2ktls) ktls='ssl_conf_command Options KTLS;' ;; esac
# nginx-cache-h2*: HTTP/2 on (ALPN h2 first), as many deployments have it.
h2=''; case $variant in nginx-cache-h2*) h2='http2 on;' ;; esac
case $kx in
  "" | pq-only) tls_policy='ssl_protocols TLSv1.3;
        ssl_ecdh_curve X25519MLKEM768;' ;;
  pq-first) tls_policy='ssl_protocols TLSv1.2 TLSv1.3;
        ssl_ecdh_curve X25519MLKEM768:X25519:prime256v1:secp384r1;' ;;
  *) echo "LOAD_AB_KX: unknown $kx (pq-only, pq-first)" >&2; exit 1 ;;
esac
nginx=$dir/nginx/root/usr/sbin/nginx
p=$dir/$variant
mkdir -p "$p/temp" "$p/cache"
# One JSON line per request to the journal (syslog on /dev/log, which journald reads), with the
# fields of cachedaddy's access line that nginx has; or none.
if [ "$variant" != nginx-cache-nolog ]; then
  log='log_format json escape=json '"'"'{"time":"$time_iso8601","method":"$request_method","host":"$host","path":"$uri","status":$status,"bytes":$body_bytes_sent,"request_time":$request_time,"upstream_cache_status":"$upstream_cache_status","upstream_status":"$upstream_status","upstream_response_time":"$upstream_response_time","remote_addr":"$remote_addr"}'"'"';
    access_log syslog:server=unix:/dev/log,tag=nginx_cache,nohostname json;'
else
  log='access_log off;'
fi
cat > "$p/nginx.conf" <<NGINX
worker_processes $(taskset -c "$cpus" nproc);
pid $p/nginx.pid;
error_log $p/error.log;
daemon off;
events { worker_connections 4096; }
http {
    $log
    sendfile on;
    tcp_nopush on;
    keepalive_requests 100000;
    types { }
    default_type application/octet-stream;
    client_body_temp_path $p/temp/body;
    proxy_temp_path $p/temp/proxy;
    fastcgi_temp_path $p/temp/fastcgi;
    uwsgi_temp_path $p/temp/uwsgi;
    scgi_temp_path $p/temp/scgi;
    # TLS reads the cached file through these buffers (sendfile serves plain HTTP alone): larger
    # ones than the default 2 x 32k cost less per byte (the header).
    output_buffers 4 256k;
    proxy_cache_path $p/cache levels=1:2 keys_zone=ab:16m max_size=20g inactive=7d use_temp_path=off;
    upstream origin { server 127.0.0.1:$origin; keepalive 16; }
    server {
        listen $plain;
        listen $tls ssl;
        # The builds' TLS (the header): protocols, groups and suites as their listener's.
        $tls_policy
        ssl_conf_command Ciphersuites TLS_AES_256_GCM_SHA384:TLS_AES_128_GCM_SHA256:TLS_CHACHA20_POLY1305_SHA256;
        $ktls
        $h2
        ssl_buffer_size 64k;
        ssl_certificate $dir/tls/cert.pem;
        ssl_certificate_key $dir/tls/key.pem;
        location /files/ {
            proxy_pass http://origin;
            proxy_http_version 1.1;
            proxy_set_header Connection "";
            proxy_cache ab;
            proxy_cache_valid 200 7d;
            proxy_cache_lock on;
            proxy_cache_revalidate on;
            add_header X-Cache-Status \$upstream_cache_status always;
        }
    }
}
NGINX
sudo systemd-run --quiet --unit="$unit-$variant" -p User="$(id -un)" -p LimitNOFILE=65536 \
  -p CPUAffinity="$cpus" "$nginx" -p "$p" -e "$p/error.log" -c "$p/nginx.conf"
echo "$unit-$variant: nginx caching proxy on $plain and $tls"
EOF
  done
  local entry label plain tls admin i=0
  for entry in $BUILDS; do
    label=${entry%%=*}
    plain=$((PORT + 2 * i)) tls=$((PORT + 2 * i + 1)) admin=127.0.0.1:$((ADMIN_PORT + i))
    i=$((i + 1))
    on_server "$UNIT-$label" "$DIR" "${entry#*=}" "$NAME" "$plain" "$tls" "$admin" "$ORIGIN_PORT" \
      "$SERVER_CPUS" "$KX" "$(v=LOAD_AB_ENV_${label//[^A-Za-z0-9_]/_}; echo "${!v:-}")" "${LOAD_AB_STDOUT:-}" \
      "$(v=LOAD_AB_TLS_${label//[^A-Za-z0-9_]/_}; echo "${!v:-}")" "${LOAD_AB_CACHE_EXTRA:-}" <<'EOF' | tee -a "$LOAD_RUN/setup.txt"
set -eu
unit=$1 dir=$HOME/$2 binary=$HOME/$3 name=$4 plain=$5 tls=$6 admin=$7 origin=$8 cpus=$9 kx=${10} envs=${11} stdout=${12} extra=${13} cache_extra=${14}
setenv=(); for e in $envs; do setenv+=(--setenv="$e"); done
data=$dir/$unit
mkdir -p "$data/spool"
kx_line=""; if [ -n "$kx" ]; then kx_line=", key_exchange = \"$kx\""; fi
if [ -n "$extra" ]; then kx_line="$kx_line, $extra"; fi
cat > "$data/config.toml" <<TOML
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
address = "[::]:$plain"

[[listener]]
name = "https"
address = "[::]:$tls"
tls = { cert = "$dir/tls/cert.pem", key = "$dir/tls/key.pem"$kx_line }

[[cache]]
name = "files"
type = "http"
hosts = ["$name"]
path_prefix = "/files"
upstream = "http://127.0.0.1:$origin/files"
paths = ["/**"]
class = "immutable"
$cache_extra

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
echo "$unit: $("$binary" version 2>&1 | head -1)"
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p LimitNOFILE=65536 "${setenv[@]}" ${stdout:+-p StandardOutput=$stdout} \
  -p CPUAffinity="$cpus" "$binary" serve --config "$data/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
EOF
  done
  local ca
  ca=$(on_server "$DIR" <<<'cat "$HOME/$1/tls/ca.pem"')
  local c
  for c in $CLIENTS $BG_CLIENT; do
    E2E_CLIENT=$c on_client "$CLIENT_DIR" "$ca" <<<'mkdir -p "$HOME/$1"; printf "%s\n" "$2" > "$HOME/$1/ca.pem"'
  done
  local want got label plain tls unit
  want=$(on_server "$DIR" <<<'cd "$HOME/$1/files" && sha256sum -- *.bin | sort -k2')
  while read -r label plain tls unit; do
    got=$(on_client "$CLIENT_DIR" "$NAME" "$E2E_SERVER_ADDR" "$plain" <<'EOF'
cd "$HOME/$1"
for f in big.bin small.bin mix-2048.bin mix-14336.bin mix-307200.bin mix-5242880.bin mix-104857600.bin pull-10.bin pull-50.bin pull-200.bin pull-500.bin; do
  printf '%s  %s\n' "$(curl -fsS --resolve "$2:$4:$3" "http://$2:$4/files/$f" | sha256sum | cut -d' ' -f1)" "$f"
done | sort -k2
EOF
    )
    check "$(if [ "$got" = "$want" ]; then echo 0; else echo 1; fi)" "ab: $label serves every file whole"
  done < <(servers)
}

# One measured run of `case` against a server's ports; prints
# "<requests> <bytes> <seconds> <client cpu %> <p50 ms> <p99 ms> <not 200> <X-Cache-Status HIT>".
client_run() { # <case> <plain port> <tls port>: every client at once, combined
  local c i=0 pids=()
  for c in $CLIENTS; do
    E2E_CLIENT=$c client_run1 "$@" >"$LOAD_RUN/client.$i" &
    pids+=($!); i=$((i + 1))
  done
  wait "${pids[@]}"
  # requests and bytes summed, seconds the longest, client CPU the busiest, p50 the median and p99
  # the highest of the clients', not-200 and hits summed.
  cat "$LOAD_RUN"/client.* | sort -k5 -n | awk '{ n += $1; b += $2; if ($3 > s) s = $3; if ($4 > c) c = $4; p50[NR] = $5 + 0; if ($6 > p99) p99 = $6; bad += $7; hits += $8; conns += $9; h2 += $10 }
    END { printf "%d %d %.3f %s %s %s %d %d %d %d\n", n, b, s, c + 0, p50[int((NR + 1) / 2)] + 0, p99 + 0, bad, hits, conns, h2 }'
  rm -f "$LOAD_RUN"/client.*
}
client_run1() {
  on_client "$1" "$2" "$3" "$CLIENT_DIR" "$NAME" "$E2E_SERVER_ADDR" "$STREAMS" "$SMALL_REQUESTS" \
    "$HS_REQUESTS" "$MIX_REQUESTS" "$H2_STREAMS" "$MUX" "$PULL_SMALL" <<'EOF'
set -eu
case=$1 plain=$2 tls=$3 dir=$HOME/$4 name=$5 addr=$6 n=$7 small=$8 hs=$9 mixn=${10} h2n=${11} mux=${12} pulln=${13}
cd "$dir"
rm -f out.* urls.*
opts=(--resolve "$name:$plain:$addr" --resolve "$name:$tls:$addr" --cacert ca.pem)
streams=$n; [ "${case##*-}" = 1 ] && streams=1
set -- ${case//-/ }
files=$1 transport=$2 option=""; [ "$#" = 4 ] && option=$3
h2=""; [ "$option" = h2 ] && h2=1
case $option in "" | h2 | alpn | mux | muxh1) ;; *) echo "unknown option $option in case $case" >&2; exit 1 ;; esac
# Over TLS the client offers by ALPN: h2 and alpn, mux h2 and http/1.1 (curl's default; the
# server's order picks), muxh1 and no option http/1.1 alone.
case $transport in
  plain) base=http://$name:$plain/files; [ -z "$h2" ] || opts+=(--http2-prior-knowledge) ;;
  *) base=https://$name:$tls/files
    case $option in h2 | alpn | mux) opts+=(--http2) ;; *) opts+=(--http1.1) ;; esac ;;
esac
# h2: each client's transfers at once, as streams of its one connection. mux, muxh1: LOAD_AB_MUX
# at once, as streams of one connection under HTTP/2 or a connection each under HTTP/1.1.
case $option in
  h2) opts+=(--parallel --parallel-max "$h2n") ;;
  mux | muxh1) opts+=(--parallel --parallel-max "$mux") ;;
esac
case $transport in
  aes128) opts+=(--tls13-ciphers TLS_AES_128_GCM_SHA256) ;;
  aes256) opts+=(--tls13-ciphers TLS_AES_256_GCM_SHA384) ;;
  chacha) opts+=(--tls13-ciphers TLS_CHACHA20_POLY1305_SHA256) ;;
  pq) opts+=(--curves X25519MLKEM768) ;;
  x25519) opts+=(--curves X25519) ;;
esac
list() { # <worker>: the URLs one worker fetches, one per line
  case $files in
    big) for _ in $(seq $([ -n "$h2" ] && echo "$h2n" || { [ "$streams" = 1 ] && echo 3 || echo 1; })); do echo "$base/big.bin"; done ;;
    pull) # an image pull: its blobs first, then many small (manifest-sized) requests beside them
      for mb in 500 200 50 10; do echo "$base/pull-$mb.bin"; done
      for i in $(seq "$pulln"); do if [ $((i % 3)) = 0 ]; then echo "$base/mix-14336.bin"; else echo "$base/mix-2048.bin"; fi; done ;;
    small | hs) for _ in $(seq "$([ "$files" = hs ] && echo "$hs" || echo "$small")"); do echo "$base/small.bin"; done ;;
    mix) mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -I -c '
import random, sys
r = random.Random(int(sys.argv[2]))
sizes = [(2048, 262), (14336, 519), (307200, 151), (5242880, 55), (104857600, 12), (0, 1)]
names = [f"mix-{s}.bin" if s else "big.bin" for s, _ in sizes]
for name in r.choices(names, weights=[w for _, w in sizes], k=int(sys.argv[3])):
    print(f"{sys.argv[1]}/{name}")' "$base" "$1" "$mixn" ;;
  esac
}
for w in $(seq "$streams"); do
  list "$w" | if [ "$files" = hs ]; then cat; else awk '{ printf "url = \"%s\"\noutput = \"/dev/null\"\n", $0 }'; fi > "urls.$w"
done
cpu() { awk '/^cpu / { print $2 + $3 + $4 + $7 + $8, $2 + $3 + $4 + $5 + $6 + $7 + $8 + $9 }' /proc/stat; }
read -r busy0 all0 < <(cpu)
start=$(date +%s.%N)
for w in $(seq "$streams"); do
  if [ "$files" = hs ]; then
    # A new connection (and handshake) per request: one curl per URL.
    (while read -r url; do curl -sS "${opts[@]}" -o /dev/null -w '%{size_download} %{http_code} %{time_total} %header{x-cache-status} %{num_connects} %{http_version}\n' "$url"; done < "urls.$w") > "out.$w" &
  else
    curl -sS "${opts[@]}" -w '%{size_download} %{http_code} %{time_total} %header{x-cache-status} %{num_connects} %{http_version}\n' -K "urls.$w" > "out.$w" &
  fi
done
wait
end=$(date +%s.%N)
read -r busy1 all1 < <(cpu)
cpu=$(awk -v a="$busy1" -v b="$busy0" -v c="$all1" -v d="$all0" 'BEGIN { printf "%.1f", 100 * (a - b) / (c - d) }')
cat out.* | awk '$1 < 1048576 { print $3 }' | sort -n > times
m=$(wc -l < times)
pct() { if [ "$m" = 0 ]; then echo 0; else sed -n "$(((m * $1 + 99) / 100))p" times | awk '{ printf "%.2f", $1 * 1000 }'; fi; }
cat out.* | awk -v s="$start" -v e="$end" -v cpu="$cpu" -v p50="$(pct 50)" -v p99="$(pct 99)" '
  { bytes += $1; n++; if ($2 != 200) bad++; if ($4 == "HIT") hits++; conns += $(NF - 1); if ($NF == "2") h2++ }
  END { printf "%d %d %.3f %s %s %s %d %d %d %d\n", n, bytes, e - s, cpu, p50, p99, bad + 0, hits + 0, conns + 0, h2 + 0 }'
rm -f out.* urls.* times
EOF
}

# The unit's cgroup CPU in µs, the host's steal and total jiffies, the unit's context switches
# and, for a cachedaddy build, the JSON lines its stdout writer has dropped so far
# (`cachedaddy_log_dropped_total` from its admin listener; 0 for nginx), and the host's
# connections handed to kernel TLS so far (TlsTxSw).
server_cpu() { # <unit>
  on_server "$1" "$DIR" <<'EOF'
cg=/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$1")
cs=$(for p in $(cat "$cg/cgroup.procs"); do cat /proc/"$p"/task/*/status 2>/dev/null; done | awk '/ctxt_switches/ { n += $2 } END { print n + 0 }')
dropped=0 config=$HOME/$2/$1/config.toml
if [ -f "$config" ]; then
  admin=$(sed -n 's/^address = "\(127\.0\.0\.1:[0-9]*\)"$/\1/p' "$config")
  dropped=$(curl -fsS "http://$admin/metrics" | awk '/^cachedaddy_log_dropped_total[{ ]/ { n += $NF } END { print n + 0 }')
fi
ktls=$(awk '$1 == "TlsTxSw" { print $2 }' /proc/net/tls_stat 2>/dev/null)
echo "$(awk '/^usage_usec/ { print $2 }' "$cg/cpu.stat") $(awk '/^cpu / { print $9, $2 + $3 + $4 + $5 + $6 + $7 + $8 + $9 }' /proc/stat) $cs $dropped ${ktls:-0}"
EOF
}

# During every run, LOAD_AB_BG_STREAMS streams on LOAD_AB_BG_CLIENT download the large file over
# TLS again and again from the server measured (see the header).
background() { # start|stop <tls port>
  [ -n "$BG_CLIENT" ] || return 0
  E2E_CLIENT=$BG_CLIENT on_client "$1" "$2" "$CLIENT_DIR" "$NAME" "$E2E_SERVER_ADDR" "$BG_STREAMS" "$BG_COLD" "$BG_HTTP" <<'EOF'
set -eu
what=$1 tls=$2 dir=$HOME/$3 name=$4 addr=$5 n=$6 cold=${7:-} bghttp=$8
cd "$dir"
if [ "$what" = stop ]; then
  touch bg.stop; while pgrep -f bg-loop >/dev/null; do sleep 0.1; done
  # The downloads finished while it ran, and for how many seconds it ran.
  echo "$(cat bg.done 2>/dev/null | wc -l) $(echo "$(date +%s.%N) - $(cat bg.t0)" | bc)"
  rm -f bg.stop bg.done bg.t0; exit 0
fi
rm -f bg.stop bg.done; date +%s.%N > bg.t0
for _ in $(seq "$n"); do
  nohup bash -c 'while [ ! -e bg.stop ]; do
    if [ -n "$4" ]; then path="$4?cold=$(date +%s%N)-$$"; else path=big.bin; fi
    curl -sS "--$5" --cacert ca.pem --resolve "$1:$2:$3" -o /dev/null "https://$1:$2/files/$path" && echo >> bg.done
  done' bg-loop "$name" "$tls" "$addr" "$cold" "$bghttp" >/dev/null 2>&1 &
done
sleep 1
EOF
}

measure() { # <round> <case> <label> <plain> <tls> <unit>
  local round=$1 case=$2 label=$3 plain=$4 tls=$5 unit=$6 before after line
  background start "$tls"
  client_run "$case" "$plain" "$tls" >/dev/null # unmeasured: page cache, sessions, allocator
  before=$(server_cpu "$unit")
  line=$(client_run "$case" "$plain" "$tls")
  after=$(server_cpu "$unit")
  local extra
  extra=$(cut -d' ' -f9- <<<"$line"); line=$(cut -d' ' -f1-8 <<<"$line")
  local bg
  bg=$(background stop "$tls")
  echo "$round $case $label $line $before $after" >>"$LOAD_RUN/runs.txt"
  result "$(awk '{
    n = $4; b = $5; s = $6; cpu = ($18 - $12) / 1e6; if (cpu <= 0) cpu = 1e-6
    steal = ($20 - $14) > 0 ? 100 * ($19 - $13) / ($20 - $14) : 0; cs = n > 0 ? ($21 - $15) / n : 0
    printf "{\"round\":%d,\"case\":\"%s\",\"server\":\"%s\",\"requests\":%d,\"bytes\":%d,\"seconds\":%s,\"cpu_seconds\":%.3f,", $1, $2, $3, n, b, s, cpu
    printf "\"mb_per_cpu_s\":%.1f,\"req_per_cpu_s\":%.0f,\"steal_pct\":%.2f,\"client_cpu_pct\":%s,\"p50_ms\":%s,\"p99_ms\":%s,\"not_200\":%d,\"cs_per_req\":%.3f,", b / 1e6 / cpu, n / cpu, steal, $7, $8, $9, $10, cs
    printf "\"log_dropped\":%d,\"cache_hits\":%d,\"ktls_conns\":%d,", $22 - $16, $11, $23 - $17
    printf "\"bg_done\":%d,\"bg_per_s\":%.2f,\"conns\":%d,\"h2_responses\":%d}", $24, ($25 > 0 ? $24 / $25 : 0), $26, $27
  }' <<<"$round $case $label $line $before $after ${bg:-0 0} $extra")"
  log "$(jq -r '"round \(.round) \(.case | . + " " * (14 - length)) \(.server | . + " " * (10 - length)) \(.bytes / 1e6 / .seconds | floor | tostring | " " * (6 - length) + .) MB/s \(.requests / .seconds | floor | tostring | " " * (6 - length) + .) req/s \(.cpu_seconds / .seconds * 100 | floor / 100) cores \(.mb_per_cpu_s | floor | tostring | " " * (6 - length) + .) MB/cpu-s \(.req_per_cpu_s | tostring | " " * (7 - length) + .) req/cpu-s  p99 \(.p99_ms) ms  steal \(.steal_pct) %  client \(.client_cpu_pct) %\(if .not_200 > 0 then "  \(.not_200) not 200" else "" end)\(if .log_dropped > 0 then "  \(.log_dropped) log lines dropped" else "" end)"' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")"
  check "$(jq -r 'if .not_200 == 0 then 0 else 1 end' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")" "ab: round $round $case $label: every answer 200"
  local want_ktls=0 files transport h2_responses
  files=$(cut -d- -f1 <<<"$case")
  transport=$(cut -d- -f2 <<<"$case")
  h2_responses=$(jq -r '.h2_responses' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")
  if [[ " $KTLS " == *" $label "* ]]; then
    if [[ $label == nginx* ]]; then
      # nginx hands every TLS connection to the kernel, HTTP/2's too.
      if [ "$transport" != plain ] || [ -n "$BG_CLIENT" ]; then want_ktls=1; fi
    else
      # A build moves an HTTP/1.1 connection before its first file of 64 KiB or more (small.bin
      # is not); HTTP/2 stays in user space.
      if [ "$transport" != plain ] && [ "$h2_responses" = 0 ] &&
        { [ "$files" = big ] || [ "$files" = mix ] || [ "$files" = pull ]; }; then
        want_ktls=1
      fi
      # The background's large downloads are over TLS whatever the case; a cold fill streams
      # rather than sending a file, and HTTP/2 stays in user space, so neither moves.
      if [ -n "$BG_CLIENT" ] && [ -z "$BG_COLD" ] && ! { [ "$BG_HTTP" = http2 ] && build_h2 "$label"; }; then
        want_ktls=1
      fi
    fi
  fi
  check "$(jq -r --argjson w "$want_ktls" 'if (.ktls_conns > 0) == ($w == 1) then 0 else 1 end' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")" \
    "ab: round $round $case $label: kernel TLS $([ "$want_ktls" = 1 ] && echo used || echo unused)"
  case $label in
    nginx-cache*) check "$(jq -r 'if .cache_hits == .requests then 0 else 1 end' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")" \
      "ab: round $round $case $label: every answer a cache HIT" ;;
  esac
  # An h2 case over TLS measures HTTP/2 only where the server picks it for a client offering both:
  # the nginx contestants without `http2 on` never do, and a build only with
  # http_version = "http2" in LOAD_AB_TLS_<label>.
  if [[ $case == *-h2-* ]] && [ "$transport" != plain ] &&
    ! [[ $label =~ ^nginx(-cache(-nolog|-ktls)?)?$ ]]; then
    check "$(jq -r 'if .h2_responses == .requests then 0 else 1 end' <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")" \
      "ab: round $round $case $label: every answer HTTP/2"
  fi
}

# Whether build <label>'s TLS listener prefers h2: LOAD_AB_TLS_<label> sets http_version = "http2"
# (by default a listener offers http/1.1 first, so a client offering both gets HTTP/1.1).
build_h2() { # <label>
  local v=LOAD_AB_TLS_${1//[^A-Za-z0-9_]/_}
  [[ ${!v:-} =~ http_version[[:space:]]*=[[:space:]]*\"http2\" ]]
}

# The kernel's TLS counters on the host (TlsCurrTxSw and the like: sockets and totals in kernel
# TLS, which stay 0 while no server uses it).
ktls_stat() {
  on_server <<<'if [ -r /proc/net/tls_stat ]; then tr -s " \t" " " < /proc/net/tls_stat | paste -sd " "; else echo "no /proc/net/tls_stat (the tls module is not loaded)"; fi'
}

tls() {
  # setup loaded it; loaded here too for a host set up before it did.
  on_server <<<'sudo modprobe tls 2>/dev/null || echo "the tls module cannot be loaded: no kernel TLS for anyone"' | tee -a "$LOAD_RUN/tls.txt"
  log "kernel TLS counters before compare: $(ktls_stat)" | tee -a "$LOAD_RUN/tls.txt"
  local label plain tls unit
  while read -r label plain tls unit; do
    log "== $label, TLS on $tls" | tee -a "$LOAD_RUN/tls.txt"
    on_client "$CLIENT_DIR" "$NAME" "$E2E_SERVER_ADDR" "$tls" <<'EOF' | tee -a "$LOAD_RUN/tls.txt"
set -eu
cd "$HOME/$1"; name=$2 addr=$3 port=$4
s_client() { # a HEAD request, so that the output is text; the server closes after it
  printf 'HEAD /files/small.bin HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n' "$name" |
    openssl s_client -connect "$addr:$port" -servername "$name" -CAfile ca.pem -verify_return_error -ign_eof "$@" 2>&1; }
# The client's default offer; the tickets the server sends; then one of them offered back.
out=$(s_client -sess_out sess.pem)
printf '%s\n' "$out" | grep -a -E '^(Protocol|Negotiated TLS1.3 group|Verify return code): |^New, ' | sed 's/^/  s_client default offer: /'
echo "  s_client: $(printf '%s\n' "$out" | grep -a -c 'Post-Handshake New Session Ticket arrived') session tickets sent"
echo "  s_client offering a ticket back: $(s_client -sess_in sess.pem | grep -a -E '^(Reused|New), ' | head -1)"
rm -f sess.pem
# The chart's TLS cases' offer (curl's, AES-256-GCM alone).
curl -sS -v --http1.1 --tls13-ciphers TLS_AES_256_GCM_SHA384 --cacert ca.pem --resolve "$name:$port:$addr" \
  -o /dev/null "https://$name:$port/files/small.bin" 2>&1 | grep -E 'SSL connection using|ALPN: server' | sed 's/^\* /  curl aes256: /'
EOF
  done < <(servers)
}

compare() {
  local round case all count k label plain tls unit
  local c
  for c in $CLIENTS; do sync_repo "$c"; done # the mix's URL list is the repository's Python (lib.sh)
  mapfile -t all < <(servers)
  count=${#all[@]}
  : >"$LOAD_RUN/runs.txt"
  local since
  since=$(on_server <<<'date +%s')
  for round in $(seq "$ROUNDS"); do
    for case in $CASES; do
      for k in $(seq 0 $((count - 1))); do
        read -r label plain tls unit <<<"${all[$(((k + round - 1) % count))]}"
        measure "$round" "$case" "$label" "$plain" "$tls" "$unit"
      done
    done
  done
  log "== medians over $ROUNDS rounds"
  log "$(jq -rs '
    def median: sort | if length % 2 == 1 then .[length / 2 | floor] else (.[length / 2 - 1] + .[length / 2]) / 2 end;
    group_by([.case, .server]) | map({case: .[0].case, server: .[0].server,
      mbs: (map(.bytes / 1e6 / .seconds) | median), rps: (map(.requests / .seconds) | median),
      mbc: (map(.mb_per_cpu_s) | median), rpc: (map(.req_per_cpu_s) | median),
      p99: (map(.p99_ms) | median), steal: (map(.steal_pct) | median),
      dropped: (map(.log_dropped // 0) | add)})
    | .[] | "\(.case | . + " " * (14 - length)) \(.server | . + " " * (10 - length)) \(.mbs | floor | tostring | " " * (6 - length) + .) MB/s \(.rps | floor | tostring | " " * (6 - length) + .) req/s \(.mbc | floor | tostring | " " * (6 - length) + .) MB/cpu-s \(.rpc | floor | tostring | " " * (7 - length) + .) req/cpu-s  p99 \(.p99) ms  steal \(.steal * 100 | floor / 100) %\(if .dropped > 0 then "  \(.dropped) log lines dropped in all" else "" end)"' "$LOAD_RUN/results.jsonl")"
  # The journal's rate limit (RateLimitIntervalSec and RateLimitBurst in journald.conf) discards a
  # unit's lines past its burst, after the unit has written them: the lines each unit's journal
  # kept, against the requests it answered (the measured runs and as many unmeasured).
  log "kernel TLS counters after compare: $(ktls_stat)"
  log "== access lines the journal kept, per unit, during compare"
  local served
  while read -r label plain tls unit; do
    served=$(jq -s --arg s "$label" '[.[] | select(.server == $s) | .requests] | add * 2' "$LOAD_RUN/results.jsonl")
    log "$(on_server "$since" "$unit" "$served" <<'EOF'
kept=$(sudo journalctl -u "$2" --since "@$1" -o cat --no-pager | grep -c -e '"message":"request"' -e '^{"time"' || true)
printf '%-28s %9d of about %9d requests (%s %%)\n' "$2" "$kept" "$3" "$(awk -v k="$kept" -v n="$3" 'BEGIN { printf "%.1f", (n > 0 ? 100 * k / n : 0) }')"
EOF
    )"
  done < <(servers)
}

stop() {
  on_server "$UNIT" "$DIR" <<'EOF'
set -eu
unit=$1 dir=$HOME/$2
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
for u in $(systemctl list-units --all --plain --no-legend "$unit-*" | awk '{ print $1 }'); do
  sudo systemctl stop "$u" 2>/dev/null || true
  sudo systemctl reset-failed "$u" 2>/dev/null || true
done
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
echo "  $unit-* and $dir removed"
EOF
  on_client "$CLIENT_DIR" <<<'rm -f "$HOME/$1"/ca.pem "$HOME/$1"/out.* "$HOME/$1"/urls.*; rmdir "$HOME/$1" 2>/dev/null || true'
}

for step in "$@"; do
  case $step in
    setup | tls | compare | stop)
      log "== ab $step"
      "$step"
      ;;
    *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
