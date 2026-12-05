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
# Usage: ci-load.sh setup cold steps collect analyse clean   (a short run: LOAD_STEPS="1 4 8"
#        LOAD_STEP_SECONDS=60 LOAD_TARGET_STEP=4)
#
# Another blob store: LOAD_BLOB names a file on this machine holding a [blob] table (e.g. an S3
# store under a prefix of its own), used in place of the filesystem one, and LOAD_UNIT_ENV_FILE
# a file on the server given to the unit as its EnvironmentFile (the store's keys: never in the
# table). `clean` leaves the objects: delete the prefix afterwards (s3.sh's `clean` does).
# More client hosts: LOAD_CLIENTS="admin@client1.lab.example admin@client2.lab.example" (default
# E2E_CLIENT alone). The targets are set for a 4-CPU server: LOAD_CPUS pins the unit to those CPUs
# of a bigger host. The clients must not be the bottleneck: the table shows their CPU.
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
  sed -e "s|@DOMAIN@|$DOMAIN|g" -e "s|@PORT@|$PORT|g" -e "s|@TLS_PORT@|$TLS_PORT|g" \
    -e "s|@ADMIN@|$LOAD_ADMIN|g" -e "s|@DATA@|/var/lib/$E2E_UNIT|g" -e "s|@CONF@|/etc/$E2E_UNIT|g" \
    -e "s|@MEMORY@|$MEMORY|g" -e "s|@MAX_SIZE@|$MAX_SIZE|g" -e "s|@ACTIONS_MAX_SIZE@|$ACTIONS_MAX_SIZE|g" \
    -e "s|@ISSUER@|$ISSUER|g" -e "s|@OWNER@|$OWNER|g" "$LOAD_DIR/ci-load/config.toml" >"$LOAD_RUN/config.toml"
  if [ -n "${LOAD_BLOB:-}" ]; then
    # Another blob store: the file's [blob] table in place of the filesystem one.
    awk -v blob="$LOAD_BLOB" '
      /^\[blob\]$/ { while ((getline line < blob) > 0) print line; skip = 1; next }
      skip && /^\[/ { skip = 0; print ""; }
      !skip' "$LOAD_RUN/config.toml" >"$LOAD_RUN/config.toml.new"
    mv "$LOAD_RUN/config.toml.new" "$LOAD_RUN/config.toml"
  fi
  ssh -o BatchMode=yes "$E2E_SERVER" "mkdir -p ci-load-setup ci-load-samples"
  scp -q -o BatchMode=yes "$LOAD_RUN/config.toml" "$STATE/jwks.json" "$E2E_SERVER:ci-load-setup/"
  scp -q -o BatchMode=yes "$LOAD_DIR/ci-load/sample.sh" "$E2E_SERVER:ci-load-samples/"
  on_server "$E2E_UNIT" "$BINARY" "$DOMAIN" "$CPUS" "$LOAD_ADMIN" "${LOAD_UNIT_ENV_FILE:--}" <<'EOF'
set -eu
unit=$1 binary=$HOME/$2 domain=$3 cpus=$4 admin=$5 env=$6 conf=/etc/$1 data=/var/lib/$1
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
"$binary" check-config --config config.toml >/dev/null
envfile=(); [ "$env" = - ] || envfile=(-p EnvironmentFile="$env")
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p AllowedCPUs="$cpus" -p LimitNOFILE=1048576 \
  "${envfile[@]}" "$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -fsS "http://$admin/readyz" >/dev/null
echo "server: $unit ready, CPUs $cpus"
EOF
  local ca env c
  ca=$(on_server "$E2E_UNIT" <<<'cat "/etc/$1/ca.pem"')
  env=$(cache_env)
  for c in $CLIENTS; do
    ssh -o BatchMode=yes "$c" "mkdir -p $CLIENT_DIR/apt"
    scp -q -o BatchMode=yes "$LOAD_DIR"/ci-load/{actions.py,ocipull.py,sample.sh,package.json,package-lock.json,pnpm-package.json} \
      "$c:$CLIENT_DIR/"
    (umask 077; scp -q -o BatchMode=yes "$STATE/tokens.json" "$c:$CLIENT_DIR/")
  done
  each_client "$CLIENT_DIR" "$E2E_SERVER_ADDR" "$DOMAIN" "$NAMES" "$ca" "$env" "$PORT" <<'EOF'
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
  local label=$1 workers=$2 secs=$3 n k=0 c pids=() a b
  shift 3
  # shellcheck disable=SC2086 # a list of SSH targets
  sync_repo $CLIENTS # the driver is the repository's Python (lib.sh)
  n=$(wc -w <<<"$CLIENTS")
  a=$(on_server <<<'date +%s.%N')
  on_server "$E2E_UNIT" "$label" "$PORT" "$TLS_PORT" <<'EOF'
nohup bash ~/ci-load-samples/sample.sh ~/ci-load-samples/server-"$2".txt "$1" "$3" "$4" >/dev/null 2>&1 &
echo $! > ~/ci-load-samples/sampler.pid
EOF
  for c in $CLIENTS; do
    local w=$((workers / n + (k < workers % n ? 1 : 0)))
    remote "$c" "$CLIENT_DIR" "$w" "$secs" "$label" "$k" "$@" <<'EOF' &
dir=$HOME/$1 w=$2 secs=$3 label=$4 k=$5; shift 5
nohup bash "$dir/sample.sh" "$dir/samples-$label.txt" >/dev/null 2>&1 &
sampler=$!
if [ "$w" -gt 0 ]; then mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q load:ci-load-driver -- "$dir" "$w" "$secs" "$label" "$k" "$@"; fi
kill "$sampler"
EOF
    pids+=($!)
    k=$((k + 1))
  done
  for c in "${pids[@]}"; do wait "$c" || true; done
  on_server <<<'kill "$(cat ~/ci-load-samples/sampler.pid)"; rm -f ~/ci-load-samples/sampler.pid'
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
  on_server <<<'cat ~/ci-load-samples/server-*.txt' >"$LOAD_RUN/samples-server.txt"
  local first last
  first=$(awk 'NR == 1 { printf "%d", $2 }' "$LOAD_RUN/steps.txt")
  last=$(awk 'END { printf "%d", $3 + 1 }' "$LOAD_RUN/steps.txt")
  on_server "$E2E_UNIT" "$first" "$last" <<'EOF' >"$LOAD_RUN/access.tsv"
journalctl -u "$1" --since "@$2" --until "@$3" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy::access") | [(.timestamp | sub("\\.[0-9]+Z$"; "Z") | fromdate) + ((.timestamp | capture("\\.(?<f>[0-9]+)Z$").f // "0") | ("0." + .) | tonumber),
    .fields.status, .fields.bytes, .fields.result, .fields.cache, .fields.duration_ms] | @tsv' 2>/dev/null || true
EOF
  on_server "$E2E_UNIT" "$first" "$last" <<'EOF' >"$LOAD_RUN/server-warnings.txt"
journalctl -u "$1" --since "@$2" --until "@$3" -o cat --no-pager | grep '^{' |
  jq -c 'select(.level == "WARN" or .level == "ERROR") | {timestamp, level, target, message: .fields.message}' 2>/dev/null | head -200 || true
EOF
  log "collected: $(cat "$LOAD_RUN"/jobs/*.csv 2>/dev/null | wc -l) jobs, $(wc -l <"$LOAD_RUN/access.tsv") requests, $(wc -l <"$LOAD_RUN/server-warnings.txt") warnings (server-warnings.txt)"
}

analyse() {
  local cpus
  cpus=$(on_server "$CPUS" <<<'n=0; IFS=,; for r in $1; do a=${r%-*}; b=${r#*-}; n=$((n + b - a + 1)); done; echo $n')
  local_task load:ci-load-analyse "$LOAD_RUN" "$TARGET" "$cpus" "$FACTOR" "$CPU_PCT" "$P99_MS" "$SMALL_BYTES" |
    tee -a "$LOAD_RUN/results.txt"
}

clean() {
  uninstall_unit "$E2E_UNIT"
  on_server <<<'for f in ~/ci-load-samples/*.txt; do [ -e "$f" ] && rm -f -- "$f"; done; rmdir ~/ci-load-samples 2>/dev/null || true'
  each_client "$CLIENT_DIR" <<'EOF'
dir=$HOME/$2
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

for step in "$@"; do
  case $step in
    setup | cold | steps | collect | analyse | clean) log "== ci-load $step"; "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
