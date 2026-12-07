#!/usr/bin/env bash
# The CI-shaped load (AGENTS.md, *Performance*, target 2): concurrent "jobs" of a CI system
# (npm ci, pnpm install, pip downloads, a PyTorch wheel, image pulls, apt downloads, release
# archives, Actions cache saves and restores) against one cachedaddy, in steps of more jobs at
# once, measuring each job's time against its time alone, the server's CPU, memory and
# connections, and the access log's throughput, hits and latency. Real upstreams (the internet):
# a cold pass fills the cache first, so the steps measure a warm cache, as CI sees it.
#
#   setup    the server: its own unit (E2E_UNIT, default cachedaddy-load) on ports LOAD_PORT
#            (HTTP, apt) and LOAD_TLS_PORT (HTTPS, a test CA made here), limited to LOAD_CPUS;
#            ci-load/config.toml with the names under LOAD_DOMAIN; a test issuer for the Actions
#            cache's job tokens (ci-load/mint.py: a new RSA key in LOAD_STATE, never committed),
#            its key set pinned on the server. Each client: the CA trusted, the names in
#            /etc/hosts, the harness and tokens in ~/ci-load, an apt lists directory
#   cold     every job type once on each client: fills the cache (recorded as step "cold")
#   steps    for each N in LOAD_STEPS (default 1 15 30 45 60 80 100): N jobs at once, split over
#            the clients, for LOAD_STEP_SECONDS (default 600), with samplers on every host
#   collect  the clients' job lines, every host's samples and the step's access log into the
#            run directory (tests/load/lib.sh)
#   analyse  ci-load/analyse.py: one row per step (results.txt, results.jsonl) and the targets
#            judged at LOAD_TARGET_STEP (default 60): the median job within LOAD_FACTOR (1.2) of
#            its time alone, cachedaddy under LOAD_CPU_PCT (70) % of its CPUs, small responses'
#            p99 under LOAD_P99_MS (50) ms, throughput still rising at the next step, no job
#            failed, no 5xx
#   clean    stops and removes the unit, the clients' files, CA and /etc/hosts line, LOAD_STATE
#   purge    with LOAD_STORES or LOAD_BLOB: deletes the [blob] prefix's objects and uploads and drops
#            the [metadata] schema (from the first instance's host, with LOAD_UNIT_ENV_FILE's keys)
# Usage: ci-load.sh setup cold steps collect analyse clean   (a short run: LOAD_STEPS="1 4 8"
#        LOAD_STEP_SECONDS=60 LOAD_TARGET_STEP=4)
#
# Another blob store: LOAD_BLOB names a file on this machine holding a [blob] table (e.g. an S3
# store under a prefix of its own), used in place of the filesystem one, and LOAD_UNIT_ENV_FILE
# a file on the server given to the unit as its EnvironmentFile (the store's keys: never in the
# table). `clean` leaves the objects: `purge` deletes them.
# More client hosts: LOAD_CLIENTS="admin@client1.lab.example admin@client2.lab.example" (default
# E2E_CLIENT alone). The targets are set for a 4-CPU server: LOAD_CPUS pins the unit to those CPUs
# of a bigger host. The clients must not be the bottleneck: the table shows their CPU.
#
# Replicas: LOAD_REPLICAS="admin@a.lab.example admin@b.lab.example ..." runs LOAD_REPLICA_COUNT
# replicas (default one a host) placed round-robin on those hosts in place of the one unit on
# E2E_SERVER: replica n is the unit <E2E_UNIT>-r<n> on ports LOAD_PORT, LOAD_TLS_PORT and the
# internal LOAD_INTERNAL_PORT (default 18212) each plus 100(n - 1), admin on LOAD_ADMIN's port plus
# n - 1, pinned to the CPUs of LOAD_REPLICA_CPUS (default "0-3 4-7"), the first list for a host's
# first replica, the next for its second; LOAD_REPLICA_ADDRS are the addresses the hosts are
# reached at (default the SSH targets' host parts). LOAD_STORES names a file on this machine with
# the tables they share, which replace the configuration's [blob] and [metadata]: [blob] (S3),
# [metadata] and [coordination] (PostgreSQL), and [internal] (its secret_file and TLS files on
# every host; its address and advertise are set per replica from the environment). The test CA,
# certificate and Actions signing key are made on the first replica and copied to the others.
# Each client runs a balancer of its own (nginx's stream module, Ubuntu's libnginx-mod-stream):
# its names point at 127.0.0.1, which spreads connections over the replicas round-robin. The
# table's server columns are then per replica (CPU and RSS the busiest's, connections summed).
# LOAD_BACKENDS (an SSH target, e.g. E2E_BACKENDS) is sampled too, as the host `backends`.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-load}
LOAD_ADMIN=${LOAD_ADMIN:-127.0.0.1:28210}
export E2E_ADMIN=$LOAD_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${LOAD_PORT:-18210}
TLS_PORT=${LOAD_TLS_PORT:-18211}
CPUS=${LOAD_CPUS:-0-3}
DOMAIN=${LOAD_DOMAIN:-load.example.test}
CLIENTS=${LOAD_CLIENTS:-$E2E_CLIENT}
STEPS=${LOAD_STEPS:-1 15 30 45 60 80 100}
STEP_SECONDS=${LOAD_STEP_SECONDS:-600}
PAUSE=${LOAD_PAUSE_SECONDS:-20}
TARGET=${LOAD_TARGET_STEP:-60}
FACTOR=${LOAD_FACTOR:-1.2}
CPU_PCT=${LOAD_CPU_PCT:-70}
P99_MS=${LOAD_P99_MS:-50}
SMALL_BYTES=${LOAD_SMALL_BYTES:-1048576}
MEMORY=${LOAD_MEMORY:-2GiB}
MAX_SIZE=${LOAD_MAX_SIZE:-40GiB}
ACTIONS_MAX_SIZE=${LOAD_ACTIONS_MAX_SIZE:-30GiB}
ISSUER=${LOAD_ISSUER:-https://issuer.$DOMAIN}
OWNER=${LOAD_OWNER_ID:-9000000}
STATE=${LOAD_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/cachedaddy-load/$E2E_UNIT}
CLIENT_DIR=ci-load
# What the jobs fetch (immutable releases and long-lived tags; override to suit).
IMAGES=${LOAD_IMAGES:-library/postgres:17 library/alpine:3.22 ghcr.io/jqlang/jq:1.8.1}
APT_PACKAGES=${LOAD_APT_PACKAGES:-git git-man vim-runtime tzdata}
https() { echo "https://$1.$DOMAIN:$TLS_PORT"; }
HTTP_FILES=${LOAD_HTTP_FILES:-$(https nodejs)/dist/v24.11.0/node-v24.11.0-linux-x64.tar.gz $(https github)/astral-sh/uv/releases/download/0.9.30/uv-x86_64-unknown-linux-gnu.tar.gz $(https github)/rustsec/rustsec/releases/download/cargo-audit/v0.23.0/cargo-audit-x86_64-unknown-linux-gnu-v0.23.0.tgz $(https hashicorp)/terraform/1.14.9/terraform_1.14.9_linux_amd64.zip}
NAMES="oci apt npm pypi pytorch actions github nodejs hashicorp"
holds() { if "$@"; then echo 0; else echo 1; fi; }

# The instances: the one unit on E2E_SERVER, or the replicas. Per instance: SSH target, address,
# unit, CPUs, ports, admin address, internal port (- for none) and its samples' name.
I_TARGET=() I_ADDR=() I_UNIT=() I_CPUS=() I_PORT=() I_TLS=() I_ADMIN=() I_IPORT=() I_NAME=()
if [ -z "${LOAD_REPLICAS:-}" ]; then
  I_TARGET=("$E2E_SERVER") I_ADDR=("$E2E_SERVER_ADDR") I_UNIT=("$E2E_UNIT") I_CPUS=("$CPUS") I_PORT=("$PORT")
  I_TLS=("$TLS_PORT") I_ADMIN=("$LOAD_ADMIN") I_IPORT=(-) I_NAME=(server)
else
  read -r -a rhosts <<<"$LOAD_REPLICAS"
  read -r -a raddrs <<<"${LOAD_REPLICA_ADDRS:-$(for h in "${rhosts[@]}"; do printf '%s ' "${h#*@}"; done)}"
  read -r -a rcpus <<<"${LOAD_REPLICA_CPUS:-0-3 4-7}"
  for ((k = 0; k < ${LOAD_REPLICA_COUNT:-${#rhosts[@]}}; k++)); do
    I_TARGET+=("${rhosts[$((k % ${#rhosts[@]}))]}") I_ADDR+=("${raddrs[$((k % ${#rhosts[@]}))]}")
    I_UNIT+=("$E2E_UNIT-r$((k + 1))") I_CPUS+=("${rcpus[$((k / ${#rhosts[@]} % ${#rcpus[@]}))]}")
    I_PORT+=($((PORT + 100 * k))) I_TLS+=($((TLS_PORT + 100 * k))) I_ADMIN+=("${LOAD_ADMIN%:*}:$((${LOAD_ADMIN##*:} + k))")
    I_IPORT+=($((${LOAD_INTERNAL_PORT:-18212} + 100 * k))) I_NAME+=("server-r$((k + 1))")
  done
fi
on_inst() { local k=$1; shift; remote "${I_TARGET[$k]}" "$@"; }
each_client() { # <script> [args]: the script on standard input on every client, in parallel
  local script i=0 pids=() c
  script=$(cat)
  for c in $CLIENTS; do
    remote "$c" "$i" "$@" <<<"$script" | sed "s/^/[client $i] /" &
    pids+=($!)
    i=$((i + 1))
  done
  local rc=0 p
  for p in "${pids[@]}"; do wait "$p" || rc=1; done
  return $rc
}

setup() {
  install -d -m 0700 "$STATE"
  local_task load:ci-load-mint "$STATE" "$ISSUER" "$OWNER" 12 "${LOAD_TOKEN_HOURS:-12}"
  local k conf
  for k in "${!I_UNIT[@]}"; do
    conf=$LOAD_RUN/config.toml; [ "${#I_UNIT[@]}" = 1 ] || conf=$LOAD_RUN/config-r$((k + 1)).toml
    sed -e "s|@DOMAIN@|$DOMAIN|g" -e "s|@PORT@|${I_PORT[$k]}|g" -e "s|@TLS_PORT@|${I_TLS[$k]}|g" \
      -e "s|@ADMIN@|${I_ADMIN[$k]}|g" -e "s|@DATA@|/var/lib/${I_UNIT[$k]}|g" -e "s|@CONF@|/etc/${I_UNIT[$k]}|g" \
      -e "s|@MEMORY@|$MEMORY|g" -e "s|@MAX_SIZE@|$MAX_SIZE|g" -e "s|@ACTIONS_MAX_SIZE@|$ACTIONS_MAX_SIZE|g" \
      -e "s|@ISSUER@|$ISSUER|g" -e "s|@OWNER@|$OWNER|g" "$LOAD_DIR/ci-load/config.toml" >"$conf"
    if [ -n "${LOAD_BLOB:-}" ] || [ -n "${LOAD_STORES:-}" ]; then
      # Other stores: the file's tables in place of the filesystem blobs (LOAD_BLOB), or of the
      # blobs and the metadata (LOAD_STORES, which may add [coordination] and [internal]).
      awk -v file="${LOAD_STORES:-${LOAD_BLOB:-}}" -v both="${LOAD_STORES:+1}" '
        /^\[blob\]$/ || (both && /^\[metadata\]$/) {
          if (!done) { while ((getline line < file) > 0) print line; done = 1 }
          skip = 1; next }
        skip && /^\[/ { skip = 0; print ""; }
        !skip' "$conf" >"$conf.new"
      mv "$conf.new" "$conf"
    fi
    setup_instance "$k" "$conf"
  done
  setup_clients
}

# Writes instance k's configuration and starts it. The first makes the test CA, certificate and
# Actions signing key in its configuration directory; the others get copies.
setup_instance() { # <k> <config file>
  local k=$1 f
  ssh -o BatchMode=yes "${I_TARGET[$k]}" "mkdir -p ci-load-setup ci-load-samples"
  scp -q -o BatchMode=yes "$2" "${I_TARGET[$k]}:ci-load-setup/config.toml"
  scp -q -o BatchMode=yes "$STATE/jwks.json" "${I_TARGET[$k]}:ci-load-setup/"
  scp -q -o BatchMode=yes "$LOAD_DIR/ci-load/sample.sh" "${I_TARGET[$k]}:ci-load-samples/"
  if [ "$k" -gt 0 ]; then
    on_inst "$k" "${I_UNIT[$k]}" <<<'sudo install -d -o "$(id -un)" -m 0750 "/etc/$1"'
    for f in ca.pem cert.pem key.pem actions-signing-key; do
      ssh -o BatchMode=yes "${I_TARGET[0]}" "cat /etc/${I_UNIT[0]}/$f" |
        ssh -o BatchMode=yes "${I_TARGET[$k]}" "umask 077; cat > /etc/${I_UNIT[$k]}/$f"
    done
  fi
  on_inst "$k" "${I_UNIT[$k]}" "$BINARY" "$DOMAIN" "${I_CPUS[$k]}" "${I_ADMIN[$k]}" "${LOAD_UNIT_ENV_FILE:--}" \
    "${I_IPORT[$k]}" "${I_ADDR[$k]}" <<'EOF'
set -eu
unit=$1 binary=$HOME/$2 domain=$3 cpus=$4 admin=$5 env=$6 conf=/etc/$1 data=/var/lib/$1 iport=$7 addr=$8
# The internal listener's address and advertised address, per replica.
internal=()
[ "$iport" = - ] || internal=(CACHEDADDY_INTERNAL__ADDRESS="0.0.0.0:$iport" CACHEDADDY_INTERNAL__ADVERTISE="$addr:$iport")
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" -m 0750 "$conf" "$data"
cd "$conf"
if [ ! -f ca.pem ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
    -subj "/CN=cachedaddy load test CA" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout ca.key -out ca.pem 2>/dev/null
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$domain" \
    -keyout key.pem -out leaf.csr 2>/dev/null
  printf 'subjectAltName=DNS:%s,DNS:*.%s\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n' \
    "$domain" "$domain" >leaf.ext
  openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -extfile leaf.ext \
    -out cert.pem 2>/dev/null
  rm -f ca.key leaf.csr leaf.ext ca.srl
fi
[ -f actions-signing-key ] || (umask 077; openssl rand -hex 32 >actions-signing-key)
install -m 0644 ~/ci-load-setup/jwks.json jwks.json
install -m 0640 ~/ci-load-setup/config.toml config.toml
rm -f ~/ci-load-setup/jwks.json ~/ci-load-setup/config.toml; rmdir ~/ci-load-setup
envfile=(); [ "$env" = - ] || envfile=(-p EnvironmentFile="$env")
if [ "$env" = - ]; then env "${internal[@]}" "$binary" check-config --config config.toml >/dev/null
else (set -a; . "$env"; set +a; env "${internal[@]}" "$binary" check-config --config config.toml >/dev/null); fi
setenv=(); for e in "${internal[@]}"; do setenv+=(-E "$e"); done
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p AllowedCPUs="$cpus" -p LimitNOFILE=1048576 \
  "${envfile[@]}" "${setenv[@]}" "$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
echo "server: $unit ready on $(hostname), CPUs $cpus"
EOF
}

# The clients: the CA trusted, the names in /etc/hosts (the server, or the balancer on the
# client), the harness, the apt lists.
setup_clients() {
  local ca env c addr=$E2E_SERVER_ADDR k backends=""
  ca=$(on_inst 0 "${I_UNIT[0]}" <<<'cat "/etc/$1/ca.pem"')
  env=$(cache_env)
  if [ -n "${LOAD_REPLICAS:-}" ]; then
    addr=127.0.0.1
    for k in "${!I_UNIT[@]}"; do backends+="${I_ADDR[$k]}:${I_PORT[$k]}/${I_ADDR[$k]}:${I_TLS[$k]} "; done
    each_client "$CLIENT_DIR" "$PORT" "$TLS_PORT" "$backends" <<'EOF'
set -eu
dir=$HOME/$2 port=$3 tls=$4
mkdir -p "$dir/lb"
{
  echo "load_module /usr/lib/nginx/modules/ngx_stream_module.so;"
  echo "worker_processes auto; worker_rlimit_nofile 65536; pid $dir/lb/nginx.pid; error_log $dir/lb/error.log;"
  echo "events { worker_connections 16384; }"
  echo "stream {"
  echo "  upstream plain {"; for b in $5; do echo "    server ${b%/*};"; done; echo "  }"
  echo "  upstream tls {"; for b in $5; do echo "    server ${b#*/};"; done; echo "  }"
  echo "  server { listen 127.0.0.1:$port; proxy_pass plain; }"
  echo "  server { listen 127.0.0.1:$tls; proxy_pass tls; }"
  echo "}"
} > "$dir/lb/nginx.conf"
sudo systemctl stop ci-load-lb 2>/dev/null || true; sudo systemctl reset-failed ci-load-lb 2>/dev/null || true
sudo systemd-run --quiet --unit=ci-load-lb -p User="$(id -un)" -p LimitNOFILE=65536 nginx -c "$dir/lb/nginx.conf" -g "daemon off;"
sleep 1; systemctl is-active --quiet ci-load-lb
echo "balancer on 127.0.0.1:$port and :$tls over $(wc -w <<<"$5") replicas"
EOF
  fi
  for c in $CLIENTS; do
    ssh -o BatchMode=yes "$c" "mkdir -p $CLIENT_DIR/apt"
    scp -q -o BatchMode=yes "$LOAD_DIR"/ci-load/{actions.py,ocipull.py,sample.sh,package.json,package-lock.json,pnpm-package.json} \
      "$c:$CLIENT_DIR/"
    (umask 077; scp -q -o BatchMode=yes "$STATE/tokens.json" "$c:$CLIENT_DIR/")
  done
  each_client "$CLIENT_DIR" "$addr" "$DOMAIN" "$NAMES" "$ca" "$env" "$PORT" <<'EOF'
set -eu
dir=$HOME/$2 addr=$3 domain=$4 names=$5 port=$8
chmod 0600 "$dir/tokens.json"
printf '%s\n' "$6" | sudo tee /usr/local/share/ca-certificates/cachedaddy-load.crt >/dev/null
sudo update-ca-certificates >/dev/null 2>&1
line="$addr"; for n in $names; do line="$line $n.$domain"; done
sudo sed -i "/# cachedaddy-load$/d" /etc/hosts
echo "$line # cachedaddy-load" | sudo tee -a /etc/hosts >/dev/null
printf '%s\n' "$7" >"$dir/cache.env"
. /etc/os-release
for pocket in "" -updates -security; do
  echo "deb http://apt.$domain:$port/ubuntu $VERSION_CODENAME$pocket main"
done >"$dir/apt/sources.list"
mkdir -p "$dir/apt/state/lists/partial" "$dir/apt/cache/archives/partial"
. "$dir/cache.env"
apt-get -q $LOAD_APT_OPTS update >/dev/null
echo "client ready: $(grep -c . "$dir/apt/sources.list") apt sources, $(ls "$dir/apt/state/lists" | grep -c Packages) package lists"
EOF
}

# The clients' environment for the jobs: every tool pointed at its cache.
cache_env() {
  cat <<ENV
export LOAD_DIR=\$HOME/$CLIENT_DIR
export PATH=\$HOME/.local/share/mise/shims:\$PATH
export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt
export REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt PIP_CERT=/etc/ssl/certs/ca-certificates.crt
export npm_config_registry=$(https npm)/ pnpm_config_registry=$(https npm)/ npm_config_update_notifier=false
export PIP_INDEX_URL=$(https pypi)/simple/ PIP_DISABLE_PIP_VERSION_CHECK=1
export LOAD_PYTORCH_INDEX=$(https pytorch)/whl/cpu/simple/
export LOAD_OCI_URL=$(https oci)/ LOAD_ACTIONS_URL=$(https actions)/
export LOAD_IMAGES="$IMAGES"
export LOAD_HTTP_FILES="$HTTP_FILES"
export LOAD_APT_PACKAGES="$APT_PACKAGES"
export LOAD_APT_OPTS="-o Dir::State=\$LOAD_DIR/apt/state -o Dir::State::status=/var/lib/dpkg/status -o Dir::Cache=\$LOAD_DIR/apt/cache -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache= -o Dir::Etc::SourceList=\$LOAD_DIR/apt/sources.list -o Dir::Etc::SourceParts=/dev/null -o Debug::NoLocking=1 -o APT::Sandbox::User=\$(id -un)"
ENV
}

# Runs the driver on every client: <label> <workers in all> <seconds> [jobs...]
run_step() {
  local label=$1 workers=$2 secs=$3 n k i=0 c pids=() a b
  shift 3
  # shellcheck disable=SC2086 # a list of SSH targets
  sync_repo $CLIENTS # the driver is the repository's Python (lib.sh)
  n=$(wc -w <<<"$CLIENTS")
  a=$(on_server <<<'date +%s.%N')
  for k in "${!I_UNIT[@]}"; do
    on_inst "$k" "${I_UNIT[$k]}" "$label" "${I_PORT[$k]}" "${I_TLS[$k]}" "${I_NAME[$k]}" <<'EOF'
nohup bash ~/ci-load-samples/sample.sh ~/ci-load-samples/"$5"-"$2".txt "$1" "$3" "$4" >/dev/null 2>&1 &
echo $! > ~/ci-load-samples/sampler-"$5".pid
EOF
  done
  if [ -n "${LOAD_BACKENDS:-}" ]; then
    scp -q -o BatchMode=yes "$LOAD_DIR/ci-load/sample.sh" "$LOAD_BACKENDS:ci-load-sample.sh"
    remote "$LOAD_BACKENDS" "$label" <<'EOF'
nohup bash ~/ci-load-sample.sh ~/ci-load-backends-"$1".txt >/dev/null 2>&1 &
echo $! > ~/ci-load-backends.pid
EOF
  fi
  for c in $CLIENTS; do
    local w=$((workers / n + (i < workers % n ? 1 : 0)))
    remote "$c" "$CLIENT_DIR" "$w" "$secs" "$label" "$i" "$@" <<'EOF' &
dir=$HOME/$1 w=$2 secs=$3 label=$4 k=$5; shift 5
nohup bash "$dir/sample.sh" "$dir/samples-$label.txt" >/dev/null 2>&1 &
sampler=$!
if [ "$w" -gt 0 ]; then mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q load:ci-load-driver -- "$dir" "$w" "$secs" "$label" "$k" "$@"; fi
kill "$sampler"
EOF
    pids+=($!)
    i=$((i + 1))
  done
  for c in "${pids[@]}"; do wait "$c" || true; done
  for k in "${!I_UNIT[@]}"; do
    on_inst "$k" "${I_NAME[$k]}" <<<'kill "$(cat ~/ci-load-samples/sampler-"$1".pid)"; rm -f ~/ci-load-samples/sampler-"$1".pid'
  done
  [ -z "${LOAD_BACKENDS:-}" ] || remote "$LOAD_BACKENDS" <<<'kill "$(cat ~/ci-load-backends.pid)"; rm -f ~/ci-load-backends.pid'
  b=$(on_server <<<'date +%s.%N')
  echo "$label $a $b $workers" >>"$LOAD_RUN/steps.txt"
  log "step $label: $workers jobs at once for $(awk -v a="$a" -v b="$b" 'BEGIN { printf "%.0f", b - a }') s"
}

cold() {
  record_run "$@"
  run_step cold "$(wc -w <<<"$CLIENTS")" 0 npm pnpm pip torch oci apt http act
}

steps() {
  local n
  [ -f "$LOAD_RUN/meta.json" ] || record_run "$@"
  for n in $STEPS; do
    run_step "$n" "$n" "$STEP_SECONDS"
    sleep "$PAUSE"
  done
}

collect() {
  local c i=0
  mkdir -p "$LOAD_RUN/jobs/failed"
  for c in $CLIENTS; do
    scp -q -o BatchMode=yes "$c:$CLIENT_DIR/jobs-*.csv" "$LOAD_RUN/jobs/" 2>/dev/null || true
    scp -q -o BatchMode=yes "$c:$CLIENT_DIR/failed/*" "$LOAD_RUN/jobs/failed/" 2>/dev/null || true
    for f in $(ssh -o BatchMode=yes "$c" "cd $CLIENT_DIR && ls samples-*.txt 2>/dev/null"); do
      ssh -o BatchMode=yes "$c" "cat $CLIENT_DIR/$f" >>"$LOAD_RUN/samples-client$i.txt"
    done
    i=$((i + 1))
  done
  for k in "${!I_UNIT[@]}"; do
    on_inst "$k" "${I_NAME[$k]}" <<<'cat ~/ci-load-samples/"$1"-*.txt' >"$LOAD_RUN/samples-${I_NAME[$k]}.txt"
  done
  [ -z "${LOAD_BACKENDS:-}" ] || remote "$LOAD_BACKENDS" <<<'cat ~/ci-load-backends-*.txt' >"$LOAD_RUN/samples-backends.txt"
  local first last
  first=$(awk 'NR == 1 { printf "%d", $2 }' "$LOAD_RUN/steps.txt")
  last=$(awk 'END { printf "%d", $3 + 1 }' "$LOAD_RUN/steps.txt")
  : >"$LOAD_RUN/access.tsv"; : >"$LOAD_RUN/server-warnings.txt"
  for k in "${!I_UNIT[@]}"; do
    collect_instance "$k" "$first" "$last"
  done
  log "collected: $(cat "$LOAD_RUN"/jobs/*.csv 2>/dev/null | wc -l) jobs, $(wc -l <"$LOAD_RUN/access.tsv") requests, $(wc -l <"$LOAD_RUN/server-warnings.txt") warnings (server-warnings.txt)"
}

# Instance k's access lines and warnings between two times, appended to the run's.
collect_instance() { # <k> <first> <last>
  on_inst "$1" "${I_UNIT[$1]}" "$2" "$3" <<'EOF' >>"$LOAD_RUN/access.tsv"
journalctl -u "$1" --since "@$2" --until "@$3" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy::access") | [(.timestamp | sub("\\.[0-9]+Z$"; "Z") | fromdate) + ((.timestamp | capture("\\.(?<f>[0-9]+)Z$").f // "0") | ("0." + .) | tonumber),
    .fields.status, .fields.bytes, .fields.result, .fields.cache, .fields.duration_ms] | @tsv' 2>/dev/null || true
EOF
  on_inst "$1" "${I_UNIT[$1]}" "$2" "$3" <<'EOF' >>"$LOAD_RUN/server-warnings.txt"
journalctl -u "$1" --since "@$2" --until "@$3" -o cat --no-pager | grep '^{' |
  jq -c --arg u "$1" 'select(.level == "WARN" or .level == "ERROR") | {unit: $u, timestamp, level, target, message: .fields.message}' 2>/dev/null | head -200 || true
EOF
}

analyse() {
  local cpus
  cpus=$(on_inst 0 "${I_CPUS[0]}" <<<'n=0; IFS=,; for r in $1; do a=${r%-*}; b=${r#*-}; n=$((n + b - a + 1)); done; echo $n')
  local_task load:ci-load-analyse "$LOAD_RUN" "$TARGET" "$cpus" "$FACTOR" "$CPU_PCT" "$P99_MS" "$SMALL_BYTES" |
    tee -a "$LOAD_RUN/results.txt"
}

clean() {
  local k
  for k in "${!I_UNIT[@]}"; do
    E2E_SERVER=${I_TARGET[$k]} uninstall_unit "${I_UNIT[$k]}"
    on_inst "$k" <<<'for f in ~/ci-load-samples/*.txt; do [ -e "$f" ] && rm -f -- "$f"; done; rmdir ~/ci-load-samples 2>/dev/null || true'
  done
  [ -z "${LOAD_BACKENDS:-}" ] || remote "$LOAD_BACKENDS" <<<'for f in ~/ci-load-backends-*.txt ~/ci-load-sample.sh; do [ -e "$f" ] && rm -f -- "$f"; done; true'
  each_client "$CLIENT_DIR" <<'EOF'
dir=$HOME/$2
sudo systemctl stop ci-load-lb 2>/dev/null || true; sudo systemctl reset-failed ci-load-lb 2>/dev/null || true
sudo rm -f /usr/local/share/ca-certificates/cachedaddy-load.crt
sudo update-ca-certificates --fresh >/dev/null 2>&1
sudo sed -i "/# cachedaddy-load$/d" /etc/hosts
if [ -d "$dir" ]; then rm -r --one-file-system -- "$dir"; fi
echo "client cleaned"
EOF
  for f in issuer.key jwks.json tokens.json; do rm -f -- "$STATE/$f"; done
  rmdir "$STATE" 2>/dev/null || true
  log "clean: unit removed, clients cleaned, test issuer deleted"
}

# Deletes what a run left in shared stores (LOAD_STORES or LOAD_BLOB): every object and multipart
# upload under the [blob] table's prefix, and the [metadata] table's PostgreSQL schema. Run from
# the first instance's host with the unit's credentials (LOAD_UNIT_ENV_FILE: AWS_ACCESS_KEY_ID
# and AWS_SECRET_ACCESS_KEY for S3, libpq's PG* for PostgreSQL).
purge() {
  local file=${LOAD_STORES:-${LOAD_BLOB:-}}
  [ -n "$file" ] || { log "purge: no LOAD_STORES or LOAD_BLOB: nothing shared"; return 0; }
  [ -n "${LOAD_UNIT_ENV_FILE:-}" ] || { echo "purge needs LOAD_UNIT_ENV_FILE (the stores' credentials)" >&2; return 1; }
  # A key of a table in the file, unquoted: <table> <key>.
  value() { awk -v t="[$1]" -v k="$2" '/^\[/ { in_t = ($0 == t) } in_t && $1 == k { sub(/^[^=]*=[ \t]*/, ""); sub(/[ \t]+#.*$/, ""); gsub(/"/, ""); print; exit }' "$file"; }
  on_inst 0 "$LOAD_UNIT_ENV_FILE" "$(value blob type)" "$(value blob endpoint)" "$(value blob bucket)" \
    "$(value blob region)" "$(value blob prefix)" "$(value metadata type)" "$(value metadata schema)" \
    "$(value metadata host)" "$(value metadata hostaddr)" "$(value metadata ca_file)" <<'EOF'
set -eu
env_file=$1 btype=$2 endpoint=$3 bucket=$4 region=${5:-us-east-1} prefix=$6 mtype=$7 schema=$8 host=$9 hostaddr=${10} ca=${11}
creds=$(sudo cat "$env_file") || { echo "cannot read $env_file" >&2; exit 1; }
set -a; eval "$creds"; set +a; unset creds
if [ "$btype" = s3 ] && [ -n "$prefix" ]; then
  s3() { printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
    curl -sfS -K - -X "$1" --aws-sigv4 "aws:amz:$region:s3" "$endpoint/$bucket/$2"; }
  n=0
  while :; do
    keys=$(s3 GET "?list-type=2&max-keys=1000&prefix=$(jq -rn --arg p "$prefix" '$p | @uri')" |
      grep -o '<Key>[^<]*</Key>' | sed -e 's/<Key>//' -e 's#</Key>##' || true)
    [ -n "$keys" ] || break
    while read -r key; do s3 DELETE "$key" >/dev/null; n=$((n + 1)); done <<<"$keys"
  done
  u=0
  while read -r key id; do
    [ -n "$key" ] || continue
    s3 DELETE "$key?uploadId=$(jq -rn --arg v "$id" '$v | @uri')" >/dev/null; u=$((u + 1))
  done < <(s3 GET "?uploads=&prefix=$(jq -rn --arg p "$prefix" '$p | @uri')" | sed 's#</Upload>#\n#g' |
    sed -n 's#.*<Key>\([^<]*\)</Key>.*<UploadId>\([^<]*\)</UploadId>.*#\1 \2#p')
  echo "purge: deleted $n objects and $u multipart uploads under $prefix"
fi
if [ "$mtype" = postgres ] && [ -n "$schema" ]; then
  case $schema in *[!a-z0-9_]*) echo "refusing schema $schema" >&2; exit 1 ;; esac
  [ -z "$host" ] || export PGHOST=$host
  [ -z "$hostaddr" ] || export PGHOSTADDR=$hostaddr
  [ -z "$ca" ] || export PGSSLMODE=verify-full PGSSLROOTCERT=$ca
  psql -X -At -q -v ON_ERROR_STOP=1 -c "set client_min_messages = warning; drop schema if exists $schema cascade"
  echo "purge: dropped the schema $schema"
fi
EOF
}

for step in "$@"; do
  case $step in
    setup | cold | steps | collect | analyse | clean | purge) log "== ci-load $step"; "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
