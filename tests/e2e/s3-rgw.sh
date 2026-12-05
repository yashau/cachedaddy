#!/usr/bin/env bash
# The S3 blob store on a real S3 service (written for Ceph RGW, works on any S3-compatible one),
# end to end with real clients: cachedaddy on the server with `[blob] type = "s3"` and redb
# metadata, an npm cache (registry.npmjs.org), an OCI cache (Docker Hub) and a generic HTTP cache
# in front of an origin the script starts on the client (made-up files, no internet).
#   setup      installs the binary as its own unit (E2E_RGW_UNIT, its own user, plain HTTP on
#              E2E_RGW_PORT, admin on E2E_RGW_ADMIN, data in /var/lib/<unit>), the S3 keys
#              through the unit's EnvironmentFile; on the client: node and crane pinned by mise,
#              the caches' names in /etc/hosts, the origin and its files
#   npm        on an empty store: `npm install` of npm/package.json cold, then `npm ci` warm from
#              a fresh npm cache (nothing upstream); timings, upstream requests, objects stored
#   oci        `crane pull` of E2E_RGW_IMAGES cold, then warm (nothing upstream); digests
#              through the cache equal the registry's
#   parallel   on an empty store, E2E_RGW_PARALLEL cold `crane pull`s of one image at once: one
#              upstream fetch per blob, identical images
#   large      a file over the part size (E2E_RGW_BIG_MIB, default 1024 MiB): cold and warm,
#              SHA-256 against the origin, its object's ETag naming the multipart part count
#   restart    restarts the unit: npm, OCI and the large file again, warm, nothing upstream, the
#              same objects in the bucket
#   interrupt  kills the server (SIGKILL) while it uploads a large object: what the bucket keeps
#              (incomplete multipart uploads, listed with ListMultipartUploads), that the entry
#              is fetched again after the restart
#   evict      a budget (E2E_RGW_EVICT_MAX) below what is stored: the sweep deletes the evicted
#              blobs' objects, counted by listing the bucket before and after; some stay
#   lifecycle  the bucket's lifecycle configuration; with E2E_RGW_LIFECYCLE_PUT=1 and none set,
#              puts a rule aborting incomplete multipart uploads under the prefix after a day,
#              reads it back and deletes the configuration again
#   clean      stops and disables the unit, deletes it, its user, configuration and data; aborts
#              every multipart upload and deletes every object under the prefix (checked empty);
#              stops the origin and removes the client's files and hosts line
# Usage: s3-rgw.sh setup parallel npm oci large restart interrupt evict lifecycle clean
# (parallel and npm each start from an empty store, so restart needs npm, oci and large after
# the last of them).
#
# The S3 store is named by an environment file on the server (E2E_S3_ENV, mode 600) with
# S3_ENDPOINT, S3_BUCKET, S3_REGION (or AWS_REGION), AWS_ACCESS_KEY_ID and
# AWS_SECRET_ACCESS_KEY. The keys reach cachedaddy through its unit's EnvironmentFile (the
# store's AWS credential chain) and curl through a config on its standard input: never a
# command line, a log or the configuration file. Everything goes under the key prefix
# E2E_S3_PREFIX, which `clean` empties. About 1 GB from the internet.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_RGW_UNIT:-cachedaddy-rgw}
E2E_ADMIN=${E2E_RGW_ADMIN:-127.0.0.1:28261}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed check is recorded as a FAIL, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
S3_ENV=${E2E_S3_ENV:-/etc/cachedaddy-test/s3.env}
S3_PREFIX=${E2E_S3_PREFIX:-s3-rgw-test/}
PORT=${E2E_RGW_PORT:-18261}
PART_SIZE=${E2E_RGW_PART_SIZE:-16MiB}
DIR=${E2E_RGW_CLIENT_DIR:-e2e-rgw} # on the client, under its home
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_RGW_ORIGIN_PORT:-18262}
BIG_MIB=${E2E_RGW_BIG_MIB:-1024}
NPM_HOST=${E2E_RGW_NPM_HOST:-npm.rgw.test}
OCI_HOST=${E2E_RGW_OCI_HOST:-oci.rgw.test}
ORIGIN_HOST=${E2E_RGW_ORIGIN_HOST:-origin.rgw.test}
NODE=${E2E_NODE:-26.13.1}
CRANE=${E2E_OCI_CRANE:-0.22.1}
NPM_PACKAGE_JSON=${E2E_NPM_PACKAGE_JSON:-$E2E_DIR/npm/package.json}
IMAGES=${E2E_RGW_IMAGES:-docker.io/library/nginx:1.27-alpine docker.io/library/python:3.13-slim}
PARALLEL_IMAGE=${E2E_RGW_PARALLEL_IMAGE:-docker.io/library/python:3.13-slim}
PARALLEL=${E2E_RGW_PARALLEL:-16}
# Above the largest object, or the budget drains everything: the last file fetched (1 GiB) is the
# most recently used blob, and the least recently used go first.
EVICT_MAX=${E2E_RGW_EVICT_MAX:-1500MiB}
out=$E2E_OUT/s3-rgw.txt
log() { echo "$*" | tee -a "$out"; }

# The S3 helpers every server-side snippet that talks to the bucket starts with: the
# environment file's variables, `s3req <method> <path after the bucket> [curl args]`, `s3ls`
# (every object under the prefix, `key size`), `s3uploads` (every multipart upload under it,
# `key upload-id initiated`) and `s3empty` (aborts those and deletes those).
read -r -d '' S3_LIB <<'EOF'
set -a; . "$S3_ENV"; set +a
S3_REGION=${S3_REGION:-${AWS_REGION:-us-east-1}}
enc() { jq -rn --arg v "$1" '$v | @uri'; }
s3req() {
  local method=$1 path=$2; shift 2
  printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
    curl -sS -K - -X "$method" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET$path" "$@"
}
# Prints a listing page's entries, then `NEXT <marker...>` or `END`.
s3page() { # objects|uploads
  local_task e2e:py -I -c '
import sys, xml.etree.ElementTree as E
n = {"s": "http://s3.amazonaws.com/doc/2006-03-01/"}
r = E.fromstring(sys.stdin.read())
t = lambda e, k: (e.find("s:" + k, n).text or "") if e.find("s:" + k, n) is not None else ""
if sys.argv[1] == "objects":
    for c in r.findall("s:Contents", n): print(t(c, "Key"), t(c, "Size"))
    more = [t(r, "NextContinuationToken")]
else:
    for u in r.findall("s:Upload", n): print(t(u, "Key"), t(u, "UploadId"), t(u, "Initiated"))
    more = [t(r, "NextKeyMarker"), t(r, "NextUploadIdMarker")]
print("NEXT", *more) if t(r, "IsTruncated") == "true" else print("END")' "$1"
}
s3ls() {
  local token="" page next
  while :; do
    page=$(s3req GET "?list-type=2&prefix=$(enc "$S3_PREFIX")${token:+&continuation-token=$(enc "$token")}" -f | s3page objects) || return 1
    grep -v -e '^NEXT ' -e '^END$' <<<"$page" || true
    next=$(tail -1 <<<"$page"); [ "${next%% *}" = NEXT ] || return 0; token=${next#NEXT }
  done
}
s3uploads() {
  local markers="" page next key id
  while :; do
    page=$(s3req GET "?uploads&prefix=$(enc "$S3_PREFIX")$markers" -f | s3page uploads) || return 1
    grep -v -e '^NEXT ' -e '^END$' <<<"$page" || true
    next=$(tail -1 <<<"$page"); [ "${next%% *}" = NEXT ] || return 0
    read -r _ key id <<<"$next"; markers="&key-marker=$(enc "$key")&upload-id-marker=$(enc "$id")"
  done
}
s3empty() {
  local key id size
  s3uploads | while read -r key id _; do s3req DELETE "/$key?uploadId=$(enc "$id")" -f; done
  s3ls | while read -r key size; do s3req DELETE "/$key" -f; done
}
EOF

# Runs a snippet on the server after the S3 helpers: `on_s3 <snippet> [args]`, the args as $3...
on_s3() {
  local body=$1; shift
  on_server "$S3_ENV" "$S3_PREFIX" "$@" <<<"S3_ENV=\$1 S3_PREFIX=\$2
$S3_LIB
$body"
}
# `objects bytes` under the prefix.
s3_usage() { on_s3 's3ls | awk "{ n++; s += \$2 } END { print n + 0, s + 0 }"'; }
s3_uploads() { on_s3 's3uploads'; }

# Writes the configuration and restarts the unit: extra lines for [limits], extra TOML after it.
configure() { # <limits lines> <extra toml>
  on_server "$1" "$2" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$S3_ENV" "$S3_PREFIX" "$PART_SIZE" \
    "$NPM_HOST" "$OCI_HOST" "$ORIGIN_HOST" "$CLIENT_ADDR" "$ORIGIN_PORT" <<'EOF'
set -eu
limits=$1 extra=$2 unit=$3 port=$4 admin=$5 env=$6 prefix=$7 part=$8 npm=$9 oci=${10}
origin=${11} client=${12} origin_port=${13}
store=$(set -a; . "$env"; printf '%s %s %s' "$S3_ENDPOINT" "$S3_BUCKET" "${S3_REGION:-${AWS_REGION:-us-east-1}}")
read -r endpoint bucket region <<<"$store"
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"
$limits

[admin]
address = "$admin"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

$extra

[[listener]]
address = "0.0.0.0:$port"
max_connections = 512

[[cache]]
name = "npm"
type = "npm"
hosts = ["$npm"]
upstream = "https://registry.npmjs.org"

[[cache]]
name = "oci"
type = "oci"
hosts = ["$oci"]
ttl = "1h"
fetch = { redirect_hosts = ["production.cloudfront.docker.com"] }

[[cache]]
name = "origin"
type = "http"
hosts = ["$origin"]
upstream = "http://$client:$origin_port"
paths = ["/**"]
class = "immutable"

[blob]
type = "s3"
endpoint = "$endpoint"
region = "$region"
bucket = "$bucket"
prefix = "$prefix"
part_size = "$part"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$unit" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo systemctl restart "$unit"
EOF
  wait_ready
}

# Stops the unit, deletes its metadata and spool and everything under the prefix, starts it.
fresh_store() {
  on_s3 '
set -eu
sudo systemctl stop "$3"
for path in "/var/lib/$3/spool" "/var/lib/$3/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
s3empty
sudo systemctl start "$3"' "$E2E_UNIT"
  wait_ready
}

# Upstream requests of one cache in the metrics: `upstream <cache>`.
upstream() { metrics | metric_sum http_client_request_duration_seconds_count "cache=\"$1\""; }
holds() { if "$@"; then echo 0; else echo 1; fi; }

# The npm install on the client: <cold|warm> <run name>. Prints its seconds.
npm_run() {
  on_client "$DIR" "$1" "$2" "$NPM_HOST" "$PORT" <<'EOF'
set -eu
base=$HOME/$1 mode=$2 run=$3 host=$4 port=$5
dir=$base/npm/$run
for old in "$dir" "$base/npm-cache/$run"; do if [ -d "$old" ]; then rm -r --one-file-system "$old"; fi; done
mkdir -p "$dir" && cd "$dir"
cp "$base/package.json" .
printf 'registry=http://%s:%s/\n' "$host" "$port" >.npmrc
[ "$mode" = cold ] || cp "$base/npm/cold/package-lock.json" .
cd "$base" # the node pin
start=$(date +%s.%N)
if [ "$mode" = cold ]; then cmd=install; else cmd=ci; fi
mise exec -- npm "$cmd" --prefix "$dir" --registry "http://$host:$port/" --no-audit --no-fund --cache "$base/npm-cache/$run" \
  >"$dir.log" 2>&1 </dev/null || { echo "npm $cmd failed:" >&2; tail -20 "$dir.log" >&2; exit 1; }
echo "$(date +%s.%N) - $start" | bc
EOF
}

# crane pulls of every image through the cache: prints `ref seconds tarball-sha256` per image.
oci_pulls() {
  on_client "$DIR" "$OCI_HOST:$PORT" "$IMAGES" <<'EOF'
set -eu
base=$HOME/$1 cache=$2
cd "$base"
for ref in $3; do
  start=$(date +%s.%N)
  mise exec -- crane pull --insecure --platform linux/amd64 "$cache/$ref" image.tar >pull.log 2>&1 ||
    { echo "pull of $ref failed:" >&2; tail -5 pull.log >&2; exit 1; }
  printf '%s %.2f %s\n' "$ref" "$(echo "$(date +%s.%N) - $start" | bc)" "$(sha256sum image.tar | cut -d' ' -f1)"
  rm -f image.tar pull.log
done
EOF
}

# The digest of each image (`ref digest`), through the cache or straight from its registry.
oci_digests() { # cache|direct
  on_client "$DIR" "$OCI_HOST:$PORT" "$IMAGES" "$1" <<'EOF'
set -eu
base=$HOME/$1 cache=$2
cd "$base"
for ref in $3; do
  if [ "$4" = cache ]; then name="$cache/$ref"; flags=--insecure; else name=$ref; flags=; fi
  # shellcheck disable=SC2086
  echo "$ref $(mise exec -- crane digest $flags --platform linux/amd64 "$name")"
done
EOF
}

origin_sha() { on_client "$DIR" "$1" <<<'sha256sum "$HOME/$1/www/$2" | cut -d" " -f1'; }

# Downloads a file of the origin through the cache: prints `sha256 bytes/s seconds status`.
origin_get() {
  on_client "$DIR" "http://$E2E_SERVER_ADDR:$PORT/$1" "$ORIGIN_HOST" <<'EOF'
set -eu
got=$HOME/$1/got.bin
w=$(curl -sS -H "Host: $3" -o "$got" -w '%{speed_download} %{time_total} %{http_code}' "$2")
echo "$(sha256sum "$got" | cut -d' ' -f1) $w"
rm -f "$got"
EOF
}

# Waits for an object (the put to the store starts once the client has every byte) and prints
# its ETag, size and part count; nothing after two minutes.
wait_object() { # <key>
  local head
  for _ in $(seq 1 120); do
    # curl prints a 404's headers too: the object is there once it has an ETag.
    head=$(on_s3 's3req HEAD "/$3" -I 2>/dev/null | tr -d "\r" | grep -i -E "^(etag|content-length|x-amz-mp-parts-count):"' "$1")
    if grep -q -i '^etag:' <<<"$head"; then echo "$head"; return 0; fi
    sleep 1
  done
  return 1
}

# The object key of a file of the origin.
key_of() { local hex; hex=$(origin_sha "$1"); echo "${S3_PREFIX}sha256/${hex:0:2}/${hex:2:2}/$hex"; }

for step in "$@"; do
  echo "== $step" | tee -a "$out"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$S3_ENV" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 env=$3
test -r "$env" || { echo "no S3 environment file at $env" >&2; exit 1; }
id "$unit" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$unit"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$unit" "/etc/$unit"
# systemd reads the EnvironmentFile as root, before it drops to the unit's user.
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy S3 end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$unit
Group=$unit
EnvironmentFile=$env
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
Restart=on-failure
RestartSec=2
LimitNOFILE=65536
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/var/lib/$unit
StateDirectory=$unit
StateDirectoryMode=0750

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemctl enable -q "$unit"
EOF
    check $? "s3-rgw: $E2E_UNIT installed"
    ssh -o BatchMode=yes "$E2E_CLIENT" mkdir -p "$DIR"
    scp -q -o BatchMode=yes "$NPM_PACKAGE_JSON" "$E2E_CLIENT:$DIR/package.json"
    sync_repo "$E2E_CLIENT" # the origin is the repository's Python (lib.sh)
    on_client "$DIR" "$NODE" "$CRANE" "$E2E_SERVER_ADDR" "$NPM_HOST $OCI_HOST $ORIGIN_HOST" \
      "$CLIENT_ADDR" "$ORIGIN_PORT" "$BIG_MIB" <<'EOF'
set -eu
base=$HOME/$1 node=$2 crane=$3 server=$4 names=$5 addr=$6 port=$7 big=$8
cd "$base"
printf '[tools]\nnode = "%s"\n"aqua:google/go-containerregistry" = "%s"\n' "$node" "$crane" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
echo "node $(mise exec -- node --version), npm $(mise exec -- npm --version), crane $(mise exec -- crane version)"
sudo sed -i '/# cachedaddy-e2e-rgw$/d' /etc/hosts
echo "$server $names # cachedaddy-e2e-rgw" | sudo tee -a /etc/hosts >/dev/null
mkdir -p www
for f in big:$big cut:$big; do
  [ -f "www/${f%%:*}.bin" ] || head -c "${f##*:}M" /dev/urandom >"www/${f%%:*}.bin"
done
pkill -f "http.server $port" || true
cd www
nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:http-server -- "$port" --bind "$addr" >../origin.log 2>&1 </dev/null &
sleep 1
curl -fsS -o /dev/null -r 0-0 "http://$addr:$port/big.bin"
EOF
    check $? "s3-rgw: client tools, names and origin"
    configure "" ""
    check $? "s3-rgw: $E2E_UNIT serves on :$PORT"
    ;;

  npm)
    fresh_store
    before=$(upstream npm)
    cold=$(npm_run cold cold)
    check $? "s3-rgw: npm install, cold"
    mid=$(upstream npm)
    sleep 3 # the last commits finish after the client has every byte
    read -r objects bytes < <(s3_usage)
    warm=$(npm_run warm warm)
    check $? "s3-rgw: npm ci, warm, from a fresh npm cache"
    after=$(upstream npm)
    packages=$(on_client "$DIR" <<<'jq "[.packages | keys[] | select(. != \"\")] | length" "$HOME/$1/npm/cold/package-lock.json"')
    log "npm: $packages packages; cold $cold s ($((mid - before)) upstream requests), warm $warm s ($((after - mid)) upstream); bucket: $objects objects, $bytes bytes"
    check "$(holds [ "$((after - mid))" = 0 ])" "s3-rgw: the warm npm ci fetched nothing upstream"
    ;;

  oci)
    oci_digests direct >"$E2E_OUT/rgw-oci-direct.txt"
    before=$(upstream oci)
    oci_pulls >"$E2E_OUT/rgw-oci-cold.txt"
    check $? "s3-rgw: crane pulls, cold"
    mid=$(upstream oci)
    sleep 3
    oci_pulls >"$E2E_OUT/rgw-oci-warm.txt"
    check $? "s3-rgw: crane pulls, warm"
    oci_digests cache >"$E2E_OUT/rgw-oci-cache.txt"
    after=$(upstream oci)
    log "oci cold (ref seconds tar-sha256):"; sed 's/^/  /' "$E2E_OUT/rgw-oci-cold.txt" | tee -a "$out"
    log "oci warm:"; sed 's/^/  /' "$E2E_OUT/rgw-oci-warm.txt" | tee -a "$out"
    log "oci: cold $((mid - before)) upstream requests, warm $((after - mid))"
    check "$(holds diff -q "$E2E_OUT/rgw-oci-direct.txt" "$E2E_OUT/rgw-oci-cache.txt")" "s3-rgw: image digests through the cache equal the registry's"
    check "$(holds diff -q <(cut -d' ' -f1,3 "$E2E_OUT/rgw-oci-cold.txt") <(cut -d' ' -f1,3 "$E2E_OUT/rgw-oci-warm.txt"))" "s3-rgw: warm images equal the cold ones"
    check "$(holds [ "$((after - mid))" = 0 ])" "s3-rgw: the warm pulls fetched nothing upstream"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream oci)
    on_client "$DIR" "$OCI_HOST:$PORT" "$PARALLEL_IMAGE" "$PARALLEL" <<'EOF' | tee -a "$out"
set -uo pipefail
base=$HOME/$1 cache=$2 ref=$3 n=$4
cd "$base"
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  mise exec -- crane pull --insecure --platform linux/amd64 "$cache/$ref" "par-$i.tar" >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
printf 'parallel: %s cold pulls of %s in %.1f s\n' "$n" "$ref" "$(echo "$(date +%s.%N) - $start" | bc)"
sums=$(for i in $(seq 1 "$n"); do sha256sum "par-$i.tar" | cut -d' ' -f1; done | sort -u | wc -l)
echo "parallel: distinct tarballs $sums"
[ "$sums" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  if [ -s "par-$i.log" ]; then echo "pull $i:"; tail -3 "par-$i.log"; fi
  rm -f -- "par-$i.log" "par-$i.tar"
done
exit "$fail"
EOF
    check "${PIPESTATUS[0]}" "s3-rgw: $PARALLEL parallel cold pulls succeeded with identical images"
    after=$(upstream oci)
    lines=$(access_since "$since" | jq -c 'select(.cache == "oci")')
    blobs=$(jq -r 'select(.path | test("/blobs/")) | .path' <<<"$lines" | sort -u | wc -l)
    missed=$(jq -r 'select(.result == "miss" and (.path | test("/blobs/"))) | .path' <<<"$lines" | wc -l)
    log "parallel: access lines by result: $(by_result <<<"$lines" | tr '\n' ' ')"
    log "parallel: $((after - before)) upstream requests in all; distinct blobs $blobs, blob misses $missed"
    check "$(holds [ "$missed" = "$blobs" ])" "s3-rgw: one upstream fetch per blob under $PARALLEL parallel pulls"
    ;;

  large)
    want=$(origin_sha big.bin)
    before=$(upstream origin)
    read -r got bps secs code < <(origin_get big.bin)
    log "large cold: $code $(awk -v b="$bps" 'BEGIN { printf "%.0f MB/s", b / 1e6 }') in $secs s"
    check "$(holds [ "$got" = "$want" ])" "s3-rgw: the large file, cold, has the origin's SHA-256"
    key=$(key_of big.bin)
    head=$(wait_object "$key")
    log "large object: $(tr '\n' ' ' <<<"$head")"
    parts=$(awk -v mib="$BIG_MIB" -v part="$PART_SIZE" 'BEGIN { sub(/MiB$/, "", part); print int((mib + part - 1) / part) }')
    check "$(holds grep -q -i "^etag: \"[0-9a-f]*-$parts\"" <<<"$head")" "s3-rgw: the large object is a multipart upload of $parts parts"
    read -r got bps secs code < <(origin_get big.bin)
    log "large warm: $code $(awk -v b="$bps" 'BEGIN { printf "%.0f MB/s", b / 1e6 }') in $secs s"
    check "$(holds [ "$got" = "$want" ])" "s3-rgw: the large file, warm, has the origin's SHA-256"
    check "$(holds [ "$(($(upstream origin) - before))" = 1 ])" "s3-rgw: the large file was fetched upstream once"
    ;;

  restart)
    read -r objects bytes < <(s3_usage)
    on_server "$E2E_UNIT" <<<'sudo systemctl restart "$1"'
    wait_ready
    check $? "s3-rgw: ready after a restart"
    before=$(metrics | metric_sum http_client_request_duration_seconds_count)
    npm=$(npm_run warm restart)
    check $? "s3-rgw: npm ci after the restart"
    oci_pulls >"$E2E_OUT/rgw-oci-restart.txt"
    check $? "s3-rgw: crane pulls after the restart"
    read -r got _ secs code < <(origin_get big.bin)
    check "$(holds [ "$got" = "$(origin_sha big.bin)" ])" "s3-rgw: the large file after the restart"
    fetched=$(( $(metrics | metric_sum http_client_request_duration_seconds_count) - before ))
    read -r objects2 bytes2 < <(s3_usage)
    log "restart: npm ci $npm s, large file $secs s, $fetched upstream requests; bucket $objects -> $objects2 objects, $bytes -> $bytes2 bytes"
    check "$(holds [ "$fetched" = 0 ])" "s3-rgw: nothing fetched upstream after the restart"
    check "$(holds [ "$objects" = "$objects2" ])" "s3-rgw: the bucket holds the same objects"
    ;;

  interrupt)
    key=$(key_of cut.bin)
    on_client "$DIR" "http://$E2E_SERVER_ADDR:$PORT/cut.bin" "$ORIGIN_HOST" <<'EOF'
nohup curl -sS -H "Host: $3" -o "$HOME/$1/cut.got" "$2" >/dev/null 2>&1 </dev/null &
EOF
    # Kill the server as soon as the object's multipart upload has begun.
    seen=""
    for _ in $(seq 1 600); do
      seen=$(s3_uploads | grep -F "$key") && break
      sleep 0.2
    done
    on_server "$E2E_UNIT" <<<'sudo systemctl kill -s SIGKILL "$1"'
    log "interrupt: killed during the upload of $key: ${seen:-no upload seen}"
    check "$(holds [ -n "$seen" ])" "s3-rgw: the server was killed during a multipart upload"
    sleep 4 # Restart=on-failure brings it back after 2 s
    wait_ready
    sleep 5 # startup reconciliation
    left=$(s3_uploads)
    log "interrupt: multipart uploads under the prefix after the restart:"; log "${left:-  none}"
    log "interrupt: the object is $(on_s3 's3req HEAD "/$3" -I -o /dev/null -w "%{http_code}"' "$key")"
    got=$(on_client "$DIR" <<<'sha256sum "$HOME/$1/cut.got" | cut -d" " -f1; rm -f "$HOME/$1/cut.got"')
    check "$(holds [ "$got" = "$(origin_sha cut.bin)" ])" "s3-rgw: the client got the whole file before the kill"
    before=$(upstream origin)
    read -r got _ _ code < <(origin_get cut.bin)
    check "$(holds [ "$(($(upstream origin) - before))" = 1 ])" "s3-rgw: the interrupted entry is fetched again"
    wait_object "$key" >/dev/null
    check $? "s3-rgw: the interrupted entry's object is stored after the refetch"
    ;;

  evict)
    # The last commit (a large put) may still be going: wait until the listing stops changing.
    usage=$(s3_usage)
    for _ in $(seq 1 60); do
      sleep 3
      now=$(s3_usage)
      [ "$now" = "$usage" ] && break
      usage=$now
    done
    read -r objects bytes <<<"$usage"
    configure "max_size = \"$EVICT_MAX\"" "[eviction]
interval = \"1s\"
orphan_grace = \"5s\""
    sleep 20
    m=$(metrics)
    evicted=$(metric_sum cachedaddy_evictions_total 'reason="budget"' <<<"$m")
    deleted=$(metric_sum cachedaddy_orphans_deleted_total <<<"$m")
    read -r objects2 bytes2 < <(s3_usage)
    log "evict: budget $EVICT_MAX; bucket $objects objects $bytes bytes -> $objects2 objects $bytes2 bytes; $evicted entries evicted, $deleted orphans deleted"
    max=$(numfmt --from=iec-i "${EVICT_MAX%B}")
    check "$(holds [ "$bytes2" -le "$max" ])" "s3-rgw: the bucket holds no more than the budget"
    check "$(holds [ "$((objects - objects2))" = "$deleted" ])" "s3-rgw: every orphan deleted is an object gone from the bucket"
    check "$(holds [ "$((deleted > 0 && objects2 > 0))" = 1 ])" "s3-rgw: the sweep deleted objects and kept some"
    ;;

  lifecycle)
    on_s3 '
current=$(s3req GET "?lifecycle" -w "\n%{http_code}")
code=$(tail -1 <<<"$current")
echo "lifecycle: GET ?lifecycle answers $code: $(sed "\$d" <<<"$current")"
if [ "$3" != 1 ]; then exit 0; fi
if [ "$code" != 404 ]; then echo "lifecycle: the bucket has a configuration; not replacing it"; exit 0; fi
rule=$(mktemp -p "$HOME")
printf "<LifecycleConfiguration><Rule><ID>cachedaddy-e2e-abort-uploads</ID><Filter><Prefix>%s</Prefix></Filter><Status>Enabled</Status><AbortIncompleteMultipartUpload><DaysAfterInitiation>1</DaysAfterInitiation></AbortIncompleteMultipartUpload></Rule></LifecycleConfiguration>" "$S3_PREFIX" >"$rule"
echo "lifecycle: PUT a rule: $(s3req PUT "?lifecycle" --data-binary "@$rule" -H "Content-MD5: $(openssl md5 -binary "$rule" | base64)" -o /dev/null -w "%{http_code}")"
rm -- "$rule"
echo "lifecycle: read back: $(s3req GET "?lifecycle")"
echo "lifecycle: DELETE: $(s3req DELETE "?lifecycle" -o /dev/null -w "%{http_code}")"
echo "lifecycle: GET again: $(s3req GET "?lifecycle" -o /dev/null -w "%{http_code}")"' "${E2E_RGW_LIFECYCLE_PUT:-0}" | tee -a "$out"
    ;;

  clean)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now -q "$unit" 2>/dev/null
sudo systemctl reset-failed "$unit" 2>/dev/null
sudo rm -f "/etc/systemd/system/$unit.service"
sudo systemctl daemon-reload
for dir in "/var/lib/$unit" "/etc/$unit" "/usr/local/lib/$unit"; do
  if sudo test -d "$dir"; then sudo rm -r --one-file-system -- "$dir"; fi
done
if id "$unit" >/dev/null 2>&1; then sudo userdel "$unit"; fi
EOF
    on_s3 's3empty'
    read -r objects _ < <(s3_usage)
    uploads=$(s3_uploads | wc -l)
    check "$(holds [ "$objects:$uploads" = 0:0 ])" "s3-rgw: the prefix holds no object and no upload"
    on_client "$DIR" "$ORIGIN_PORT" <<'EOF'
base=$HOME/$1
pkill -f "http.server $2"
sudo sed -i '/# cachedaddy-e2e-rgw$/d' /etc/hosts
for d in "$base/npm" "$base/npm-cache" "$base/www"; do if [ -d "$d" ]; then rm -r --one-file-system -- "$d"; fi; done
rm -f -- "$base/package.json" "$base/mise.toml" "$base/origin.log"
rmdir -- "$base"
EOF
    check $? "s3-rgw: the client cleaned"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
