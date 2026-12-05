#!/usr/bin/env bash
# Two replicas sharing an S3 bucket (a key prefix), PostgreSQL metadata and the PostgreSQL
# coordinator (a schema), each a unit of its own on the server, in front of an origin on the
# client (the docs, *Eviction*, *Across replicas*).
#   origin   start an HTTP origin on the client serving made-up files (no internet); paths under
#            /slow/ trickle at E2E_REP_SLOW_RATE bytes a second
#   start    (re)start both replicas on fresh data directories, an empty schema and prefix
#   evict    warm N files through replica 2, start N slow downloads of them from replica 2, then
#            push replica 1 past its budget with more files, so replica 1 evicts the files being
#            read and its sweep comes for their bytes: every download must be whole and right, and
#            the bytes are deleted only after the reads end (read leases, sampled while it runs)
#   crash    kill replica 1 (SIGKILL) while its commit of a large object is a multipart upload,
#            show the upload left in the bucket, restart replica 1 once the upload is older than
#            abort_uploads_after, and show the replica abort it
#   wait     a client on replica 2 asks for an object replica 1 is fetching from a slow origin:
#            when each client gets its first byte and its last, and replica 2's streams and
#            fallbacks. With E2E_REP_INTERNAL=1 (internal listeners) replica 2 streams the object
#            from replica 1 as it arrives; with 0, the baseline, it waits for replica 1's commit
#   pip      pip downloads a large wheel (E2E_REP_WHEEL_MB) through replica 2, cold, while
#            replica 1 fetches it from the slow origin: its time, whether it timed out, the
#            file's digest
#   kill     replica 1 is killed (SIGKILL) while replica 2's client streams an object from it:
#            the client's body is cut short; a retry on replica 2 then succeeds whole (once
#            replica 1's lease lapses); replica 1 is started again
#   clean    stop the units, delete their data and configuration, drop the schema, empty the
#            prefix, stop the origin
# Usage: replicas.sh origin start evict crash wait pip kill clean
#
# E2E_REP_INTERNAL=1 gives each replica an internal listener (E2E_REP_IPORT1, E2E_REP_IPORT2;
# 18160 and 18161) advertised on the server's address, with a shared secret made on the server
# once (openssl rand) in a file of the configuration directory (0400); then the leases name
# http://<server>:<port>.
#
# The PostgreSQL server and the S3 store are named by an environment file on the server
# (E2E_REP_ENV) with libpq's PGHOST (the address), PGPORT, PGUSER, PGPASSWORD and PGDATABASE, and
# S3_ENDPOINT, S3_BUCKET, S3_REGION, AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY; they reach
# cachedaddy through its unit's EnvironmentFile and never a command line, log or configuration
# file. TLS to PostgreSQL is verify-full against E2E_REP_TLS_NAME with the server's certificate,
# fetched from it once (trust on first use), as meta-pg.sh does.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

ENV_FILE=${E2E_REP_ENV:-/etc/cachedaddy-test/secrets.env}
TLS_NAME=${E2E_REP_TLS_NAME:?set E2E_REP_TLS_NAME to the name on the PostgreSQL server certificate}
UNIT=${E2E_REP_UNIT:-cachedaddy-rep}
PORT1=${E2E_REP_PORT1:-18264}
PORT2=${E2E_REP_PORT2:-18265}
INTERNAL=${E2E_REP_INTERNAL:-0}
IPORT1=${E2E_REP_IPORT1:-18160}
IPORT2=${E2E_REP_IPORT2:-18161}
WHEEL_MB=${E2E_REP_WHEEL_MB:-512}
ADMIN1=${E2E_REP_ADMIN1:-127.0.0.1:19150}
ADMIN2=${E2E_REP_ADMIN2:-127.0.0.1:19151}
DATA=${E2E_REP_DATA:-/var/lib/cachedaddy-rep}
CONF=${E2E_REP_CONF:-/etc/cachedaddy-rep}
CA=$CONF/pg-ca.pem
SCHEMA=${E2E_REP_SCHEMA:-replicas_e2e}
PREFIX=${E2E_REP_S3_PREFIX:-replicas-e2e/}
BINARY=${E2E_REP_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_REP_ORIGIN_PORT:-18192}
ORIGIN_DIR=${E2E_REP_ORIGIN_DIR:-e2e-replicas}
N=${E2E_REP_FILES:-6}
SIZE_MB=${E2E_REP_SIZE_MB:-256}
RATE=${E2E_REP_READ_RATE:-4M}
SLOW_RATE=${E2E_REP_SLOW_RATE:-25000000}
GRACE=${E2E_REP_GRACE:-20s}
BUDGET=${E2E_REP_BUDGET:-2GiB}
HOST=origin.replicas.test
out=$E2E_OUT/replicas.txt
log() { echo "$*" | tee -a "$out"; }
holds() { if "$@"; then echo 0; else echo 1; fi; }

psql_server() { # <sql>
  on_server "$ENV_FILE" "$TLS_NAME" "$CA" "$1" <<'EOF'
set -a; . "$1"; set +a
PGHOSTADDR=$PGHOST PGHOST=$2 PGSSLMODE=verify-full PGSSLROOTCERT=$3 PGOPTIONS="-c client_min_messages=warning" \
  psql -X -At -v ON_ERROR_STOP=1 -c "$4"
EOF
}

s3() { # <method> <path and query>
  on_server "$ENV_FILE" "$1" "$2" <<'EOF'
set -a; . "$1"; set +a
printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
  curl -sfS -K - -X "$2" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET/$3"
EOF
}
s3_keys() {
  s3 GET "?list-type=2&prefix=${PREFIX//\//%2F}" | grep -o '<Key>[^<]*</Key>' |
    sed -e 's/<Key>//' -e 's#</Key>##' || true
}
uploads() {
  s3 GET "?uploads=&prefix=${PREFIX//\//%2F}" | { grep -o '<UploadId>[^<]*</UploadId>' || true; } | wc -l
}
empty_prefix() {
  for key in $(s3_keys); do s3 DELETE "$key" >/dev/null; done
  s3 GET "?uploads=&prefix=${PREFIX//\//%2F}" |
    sed 's#</Upload>#\n#g' |
    sed -n 's#.*<Key>\([^<]*\)</Key>.*<UploadId>\([^<]*\)</UploadId>.*#\1 \2#p' |
    while read -r key id; do s3 DELETE "$key?uploadId=$id" >/dev/null; done
}

# Writes one replica's configuration and (re)starts it: `start_one <n> <port> <admin> <budget>
# <internal port>` (budget "" for none; the internal port used with E2E_REP_INTERNAL=1).
start_one() {
  on_server "$UNIT$1" "$2" "$3" "$DATA$1" "$4" "$SCHEMA" "$CONF" "$BINARY" "$ENV_FILE" "$TLS_NAME" \
    "$CA" "$PREFIX" "$CLIENT_ADDR" "$ORIGIN_PORT" "$HOST" "$GRACE" "$INTERNAL" "$5" \
    "$E2E_SERVER_ADDR" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 data=$4 budget=$5 schema=$6 conf=$7 binary=$8 env=$9 name=${10} ca=${11}
prefix=${12} client=${13} origin=${14} host=${15} grace=${16} internal=${17} iport=${18}
server=${19}
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
sudo install -d -o "$(id -un)" "$data" "$conf"
address=$(set -a; . "$env"; echo "$PGHOST")
endpoint=$(set -a; . "$env"; echo "$S3_ENDPOINT"); bucket=$(set -a; . "$env"; echo "$S3_BUCKET")
region=$(set -a; . "$env"; echo "$S3_REGION")
limit=""; [ -n "$budget" ] && limit="max_size = \"$budget\""
connection="host = \"$name\"
hostaddr = \"$address\"
schema = \"$schema\"
ca_file = \"$ca\""
# Without an internal listener the leases name the replica for the logs; with one, [internal]
# names its endpoint.
owner="owner = \"$(hostname):$port\""
streaming=""
if [ "$internal" = 1 ]; then
  owner=""
  secret=$conf/internal.secret
  [ -s "$secret" ] || (umask 077; openssl rand -hex 32 > "$secret")
  chmod 0400 "$secret"
  streaming="[internal]
address = \"0.0.0.0:$iport\"
advertise = \"$server:$iport\"
secret_file = \"$secret\""
fi
cat > "$conf/$unit.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[limits]
memory = "1GiB"
$limit

[eviction]
interval = "2s"
orphan_grace = "$grace"

[[listener]]
address = "0.0.0.0:$port"

$streaming

[[cache]]
name = "origin"
type = "http"
# The server's address too, for clients (pip) that cannot set a Host header.
hosts = ["$host", "$server"]
upstream = "http://$client:$origin"
paths = ["/**"]
class = "immutable"
fetch = { read_timeout = "5m" }

[blob]
type = "s3"
endpoint = "$endpoint"
region = "$region"
bucket = "$bucket"
prefix = "$prefix"
abort_uploads_after = "1m"

[metadata]
type = "postgres"
$connection

[coordination]
type = "postgres"
$owner
$connection
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p EnvironmentFile="$env" \
  "$HOME/$binary" serve --config "$conf/$unit.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
}
url() { printf 'http://%s:%s/%s\n' "$E2E_SERVER_ADDR" "$1" "$2"; }
metric() { # <admin> <name>
  ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://$1/metrics" | metric_sum "$2"
}
origin_sha() { on_client "$ORIGIN_DIR" "$1" <<<'sha256sum "$HOME/$1/www/$2" | cut -d" " -f1'; }
journal() { # <unit> <since> <jq filter on the message>
  on_server "$1" "$2" "$3" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' | jq -c "$3" || true
EOF
}

for step in "$@"; do
  case "$step" in
    origin)
      sync_repo "$E2E_CLIENT" # the origin is the repository's Python (lib.sh)
      on_client "$ORIGIN_DIR" "$CLIENT_ADDR" "$ORIGIN_PORT" "$N" "$SIZE_MB" "$SLOW_RATE" "$WHEEL_MB" <<'EOF'
set -eu
mkdir -p "$HOME/$1/www"; cd "$HOME/$1"
for i in $(seq 1 "$4"); do
  for f in "read-$i" "push-$i"; do [ -f "www/$f.bin" ] || head -c "$5M" /dev/urandom > "www/$f.bin"; done
done
[ -f www/crash.bin ] || head -c 1024M /dev/urandom > www/crash.bin
[ -f www/wait.bin ] || { head -c 512M /dev/urandom > www/wait.bin.part && mv -- www/wait.bin.part www/wait.bin; }
# A wheel pip accepts: a zip with the dist-info it reads, and a large random file, stored.
wheel=bigpkg-1.0-py3-none-any.whl
# Written beside and renamed, so a run that fails half way (a full disk) leaves no partial wheel
# for the next run to take as made.
if [ ! -f "www/$wheel" ]; then
  mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- - "www/$wheel.part" "$7" <<'PY'
import base64, hashlib, os, sys, zipfile
path, mb = sys.argv[1], int(sys.argv[2])
files = {
    "bigpkg/__init__.py": b"",
    "bigpkg/blob.bin": os.urandom(mb << 20),
    "bigpkg-1.0.dist-info/METADATA": b"Metadata-Version: 2.1\nName: bigpkg\nVersion: 1.0\n",
    "bigpkg-1.0.dist-info/WHEEL": b"Wheel-Version: 1.0\nGenerator: e2e\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
}
record = []
with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as z:
    for name, data in files.items():
        z.writestr(name, data)
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
        record.append(f"{name},sha256={digest},{len(data)}")
    record.append("bigpkg-1.0.dist-info/RECORD,,")
    z.writestr("bigpkg-1.0.dist-info/RECORD", "\n".join(record) + "\n")
PY
  mv -- "www/$wheel.part" "www/$wheel"
fi
sha=$(sha256sum "www/$wheel" | cut -d' ' -f1)
# The simple index pip reads: the wheel under /slow/, so replica 1's fetch of it trickles.
printf '<!DOCTYPE html><html><body><a href="/slow/%s#sha256=%s">%s</a></body></html>\n' \
  "$wheel" "$sha" "$wheel" > www/index-bigpkg.html
cat > origin.py <<'PY'
# A threaded file server; /slow/<file> trickles at the rate given.
import http.server, os, sys, time
root, rate = sys.argv[3], int(sys.argv[4])
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        slow = self.path.startswith("/slow/")
        if self.path.rstrip("/") == "/simple/bigpkg":
            path = os.path.join(root, "index-bigpkg.html")
        else:
            path = os.path.join(root, os.path.basename(self.path))
        if not os.path.isfile(path):
            self.send_error(404); return
        self.send_response(200)
        self.send_header("Content-Length", str(os.path.getsize(path)))
        if path.endswith(".html"):
            self.send_header("Content-Type", "text/html")
        self.end_headers()
        with open(path, "rb") as f:
            start = time.monotonic(); sent = 0
            while chunk := f.read(1 << 18):
                self.wfile.write(chunk); sent += len(chunk)
                if slow:
                    ahead = sent / rate - (time.monotonic() - start)
                    if ahead > 0: time.sleep(ahead)
    def log_message(self, *args): pass
http.server.ThreadingHTTPServer((sys.argv[1], int(sys.argv[2])), Handler).serve_forever()
PY
pkill -f "origin.py $2 $3" || true
nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- origin.py "$2" "$3" "$HOME/$1/www" "$6" > origin.log 2>&1 < /dev/null &
sleep 1; curl -fsS -o /dev/null "http://$2:$3/crash.bin"
EOF
      on_server "$ENV_FILE" "$CA" "$CONF" <<'EOF'
set -a; . "$1"; set +a
sudo install -d -o "$(id -un)" "$3"
[ -s "$2" ] || echo | openssl s_client -starttls postgres -connect "$PGHOST:${PGPORT:-5432}" 2>/dev/null |
  openssl x509 > "$2"
# The server refuses a ca_file others can read.
chmod 0400 "$2"
openssl x509 -in "$2" -noout -subject
EOF
      log "origin up on the client"
      ;;
    start)
      on_server "$UNIT" "$DATA" <<'EOF'
for n in 1 2; do
  sudo systemctl stop "$1$n" 2>/dev/null || true; sudo systemctl reset-failed "$1$n" 2>/dev/null || true
  [ -d "$2$n" ] && sudo rm -r --one-file-system -- "$2$n"
done
true
EOF
      psql_server "drop schema if exists $SCHEMA cascade" >/dev/null
      empty_prefix
      start_one 1 "$PORT1" "$ADMIN1" "$BUDGET" "$IPORT1"
      start_one 2 "$PORT2" "$ADMIN2" "" "$IPORT2"
      log "replicas up: $PORT1 (budget $BUDGET) and $PORT2, orphan grace $GRACE, internal listeners $([ "$INTERNAL" = 1 ] && echo "on $IPORT1 and $IPORT2" || echo off)"
      ;;
    evict)
      for i in $(seq 1 "$N"); do
        on_client "$(url "$PORT2" "read-$i.bin")" "$HOST" <<<'curl -fsS -H "Host: $2" -o /dev/null "$1"'
      done
      sleep 3
      objects=$(s3_keys | wc -l)
      log "evict: $N files of ${SIZE_MB} MiB warm through replica 2; $objects objects in the bucket"
      deleted_before=$(metric "$ADMIN1" cachedaddy_orphans_deleted_total)
      since="@$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)"
      # N slow downloads from replica 2, hashed as they arrive.
      on_client "$ORIGIN_DIR" "$HOST" "$RATE" "$N" "$(url "$PORT2" '')" <<'EOF'
dir=$HOME/$1/reads; mkdir -p "$dir"; rm -f "$dir"/*
for i in $(seq 1 "$4"); do
  ( code=$(curl -sS --limit-rate "$3" -H "Host: $2" -o >(sha256sum | cut -d' ' -f1 > "$dir/$i.sha") \
      -w '%{http_code} %{size_download}' "${5}read-$i.bin"); echo "$code" > "$dir/$i.code" ) \
    > /dev/null 2>&1 < /dev/null &
done
EOF
      started=$(date +%s)
      # Push replica 1 past its budget while they read.
      for i in $(seq 1 "$N"); do
        on_client "$(url "$PORT1" "push-$i.bin")" "$HOST" <<<'curl -fsS -H "Host: $2" -o /dev/null "$1"'
      done
      log "evict: pushed $N more files through replica 1 in $(( $(date +%s) - started )) s"
      # Sample while the reads go on: read leases, orphans waiting, deletions on replica 1.
      while on_client "$ORIGIN_DIR" "$N" <<<'[ "$(ls "$HOME/$1/reads"/*.code 2>/dev/null | wc -l)" -lt "$2" ]'; do
        log "  t+$(( $(date +%s) - started ))s: read leases $(psql_server "select count(*) from $SCHEMA.leases where cache = '' and key like 'read/%' and expires_at > clock_timestamp()"), orphans $(psql_server "select count(*) from $SCHEMA.blobs where orphaned_at is not null"), deleted by replica 1 $(( $(metric "$ADMIN1" cachedaddy_orphans_deleted_total) - deleted_before )), objects $(s3_keys | wc -l)"
        sleep 5
      done
      evicted=$(metric "$ADMIN1" cachedaddy_evictions_total)
      log "evict: replica 1 evicted $evicted entries in all"
      ok=0
      for i in $(seq 1 "$N"); do
        want=$(origin_sha "read-$i.bin")
        got=$(on_client "$ORIGIN_DIR" "$i" <<<'cat "$HOME/$1/reads/$2.code"; cat "$HOME/$1/reads/$2.sha"' | tr '\n' ' ')
        log "  read-$i: $got"
        [ "$got" = "200 $((SIZE_MB << 20)) $want " ] && ok=$((ok + 1))
      done
      check "$(holds [ "$ok" = "$N" ])" "evict: all $N slow downloads from replica 2 whole and right ($ok)"
      check "$(holds [ "$evicted" -gt 0 ])" "evict: replica 1 evicted while they read"
      # Their bytes go once the reads are over: within a grace and a pass.
      for _ in $(seq 1 30); do
        [ "$(psql_server "select count(*) from $SCHEMA.blobs where orphaned_at is not null")" = 0 ] && break
        sleep 2
      done
      log "evict: after the reads: orphans $(psql_server "select count(*) from $SCHEMA.blobs where orphaned_at is not null"), deleted by replica 1 $(( $(metric "$ADMIN1" cachedaddy_orphans_deleted_total) - deleted_before )), objects $(s3_keys | wc -l)"
      log "evict: warnings and errors: $(journal "${UNIT}1" "$since" 'select(.level == "WARN" or .level == "ERROR") | .fields.message' | sort | uniq -c | tr '\n' ' ')$(journal "${UNIT}2" "$since" 'select(.level == "WARN" or .level == "ERROR") | .fields.message' | sort | uniq -c | tr '\n' ' ')"
      on_client "$ORIGIN_DIR" <<<'rm -f "$HOME/$1/reads"/*; rmdir "$HOME/$1/reads"'
      ;;
    crash)
      before=$(uploads)
      on_client "$(url "$PORT1" crash.bin)" "$HOST" <<<'curl -sS -H "Host: $2" -o /dev/null "$1" > /dev/null 2>&1 < /dev/null &'
      killed=""
      for _ in $(seq 1 600); do
        if [ "$(uploads)" -gt "$before" ]; then
          on_server "${UNIT}1" <<<'sudo systemctl kill -s KILL "$1"'
          killed=$(date -u +%T); break
        fi
        sleep 0.1
      done
      check "$(holds [ -n "$killed" ])" "crash: replica 1 killed during its multipart upload (at $killed)"
      sleep 2
      left=$(uploads)
      log "crash: uploads left under the prefix: $left; objects in the bucket: $(s3_keys | grep -c . || true)"
      check "$(holds [ "$left" -gt "$before" ])" "crash: the killed upload is left in the bucket"
      log "crash: waiting 65 s for the upload to be older than abort_uploads_after (1m)"
      sleep 65
      since="@$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)"
      start_one 1 "$PORT1" "$ADMIN1" "$BUDGET" "$IPORT1"
      for _ in $(seq 1 30); do [ "$(uploads)" = 0 ] && break; sleep 2; done
      log "crash: after the restart: uploads $(uploads)"
      log "crash: replica 1 said: $(journal "${UNIT}1" "$since" 'select(.fields.message | test("multipart|interrupted")) | .fields' | tr '\n' ' ')"
      check "$(holds [ "$(uploads)" = 0 ])" "crash: the restarted replica aborted the interrupted upload"
      ;;
    wait)
      result=$(on_client "$HOST" "$(url "$PORT1" slow/wait.bin)" "$(url "$PORT2" slow/wait.bin)" <<'EOF'
fmt='%{http_code} %{size_download} first-byte %{time_starttransfer} s, last %{time_total} s'
( curl -sS -H "Host: $1" -o /dev/null -w "replica 1: $fmt\n" "$2" ) &
sleep 1
curl -sS -H "Host: $1" -o /dev/null -w "replica 2 (asked 1 s later): $fmt\n" "$3"
wait
EOF
      )
      log "wait: a 512 MiB object from an origin at $SLOW_RATE bytes/s, internal listeners $([ "$INTERNAL" = 1 ] && echo on || echo off):"
      log "$result"
      log "wait: replica 2: streams $(metric "$ADMIN2" cachedaddy_replica_streams_total), fallbacks $(metric "$ADMIN2" cachedaddy_replica_fallbacks_total); upstream bytes replica 1 $(metric "$ADMIN1" cachedaddy_upstream_bytes_bytes_total), replica 2 $(metric "$ADMIN2" cachedaddy_upstream_bytes_bytes_total)"
      want=$(origin_sha wait.bin)
      got=$(on_client "$HOST" "$(url "$PORT2" slow/wait.bin)" <<<'curl -sS -H "Host: $1" "$2" | sha256sum | cut -d" " -f1')
      check "$(holds [ "$got" = "$want" ])" "wait: replica 2 serves the committed object whole afterwards"
      ;;
    pip)
      wheel=bigpkg-1.0-py3-none-any.whl
      result=$(on_client "$ORIGIN_DIR" "$HOST" "$(url "$PORT1" "slow/$wheel")" "$E2E_SERVER_ADDR" "$PORT2" <<'EOF'
dir=$HOME/$1/pip; mkdir -p "$dir"; rm -f "$dir"/*
# Replica 1 starts the fetch; pip asks replica 2 a second later, cold, with its defaults (15 s
# timeout, 5 retries).
curl -sS -H "Host: $2" -o /dev/null "$3" > /dev/null 2>&1 < /dev/null &
sleep 1
start=$(date +%s.%N)
python3 -m pip download --no-deps --no-cache-dir --disable-pip-version-check -d "$dir" \
  --index-url "http://$4:$5/simple/" --trusted-host "$4" bigpkg==1.0 > "$dir.log" 2>&1
code=$?
end=$(date +%s.%N)
wait
printf 'pip exit %s after %s s; timeouts %s; ' "$code" "$(awk "BEGIN {printf \"%.1f\", $end - $start}")" \
  "$(grep -ci 'timed out' "$dir.log")"
sha256sum "$dir"/*.whl 2>/dev/null | cut -d' ' -f1 || echo none
EOF
      )
      log "pip: a ${WHEEL_MB} MiB wheel through replica 2 while replica 1 fetches it (internal listeners $([ "$INTERNAL" = 1 ] && echo on || echo off)): $result"
      log "pip: pip said: $(on_client "$ORIGIN_DIR" <<<'grep -iE "timed out|retry|error" "$HOME/$1/pip.log" | head -5 | tr "\n" " "')"
      want=$(origin_sha "$wheel")
      check "$(holds [ "${result##* }" = "$want" ])" "pip: the wheel arrived whole"
      on_client "$ORIGIN_DIR" <<<'rm -f "$HOME/$1/pip"/* "$HOME/$1/pip.log"; rmdir "$HOME/$1/pip"'
      ;;
    kill)
      want=$(origin_sha wait.bin)
      since="@$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)"
      on_client "$ORIGIN_DIR" "$HOST" "$(url "$PORT1" slow/kill/wait.bin)" "$(url "$PORT2" slow/kill/wait.bin)" <<'EOF'
out=$HOME/$1/kill.out; rm -f "$out"
( curl -sS -H "Host: $2" -o /dev/null "$3" > /dev/null 2>&1 &
  sleep 1
  curl -sS -H "Host: $2" -o /dev/null -w '%{http_code} %{size_download} bytes after %{time_total} s' "$4" > "$out.tmp" 2>&1
  echo " (curl exit $?)" >> "$out.tmp"; mv "$out.tmp" "$out" ) > /dev/null 2>&1 < /dev/null &
EOF
      sleep 7
      on_server "${UNIT}1" <<<'sudo systemctl kill -s KILL "$1"'
      log "kill: replica 1 killed 7 s into its fetch, about 6 s into replica 2's stream"
      for _ in $(seq 1 120); do
        on_client "$ORIGIN_DIR" <<<'[ -f "$HOME/$1/kill.out" ]' && break
        sleep 1
      done
      cut=$(on_client "$ORIGIN_DIR" <<<'cat "$HOME/$1/kill.out"; rm -f "$HOME/$1/kill.out"' | tr '\n' ' ')
      log "kill: replica 2's client: $cut"
      log "kill: replica 2 said: $(journal "${UNIT}2" "$since" 'select(.level == "WARN" or .level == "ERROR") | .fields.message' | sort | uniq -c | tr '\n' ' ')"
      log "kill: replica 2: streams cut $(ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://$ADMIN2/metrics" | grep '^cachedaddy_replica_streams_total' | grep 'result="cut"' | awk '{s += $NF} END {print s + 0}')"
      size=$(echo "$cut" | grep -o '[0-9]* bytes after' | cut -d' ' -f1)
      check "$(holds [ "${size:-0}" -lt $((512 << 20)) ])" "kill: replica 2's client got a cut body ($size bytes), not a whole one"
      retry=$(on_client "$HOST" "$(url "$PORT2" slow/kill/wait.bin)" <<<'curl -sS -H "Host: $1" -o >(sha256sum | cut -d" " -f1 > "$HOME/kill.sha") -w "%{http_code} %{size_download} bytes after %{time_total} s" "$2"; sleep 1; echo " $(cat "$HOME/kill.sha")"; rm -f "$HOME/kill.sha"')
      log "kill: retry on replica 2: $retry"
      check "$(holds [ "${retry##* }" = "$want" ])" "kill: the retry on replica 2 is whole and right"
      start_one 1 "$PORT1" "$ADMIN1" "$BUDGET" "$IPORT1"
      log "kill: replica 1 started again"
      ;;
    clean)
      on_server "$UNIT" <<'EOF'
for n in 1 2; do sudo systemctl stop "$1$n" 2>/dev/null || true; sudo systemctl reset-failed "$1$n" 2>/dev/null || true; done
EOF
      psql_server "drop schema if exists $SCHEMA cascade" >/dev/null
      empty_prefix
      check "$(holds [ -z "$(s3_keys)" ])" "clean: the key prefix is empty"
      on_server "$DATA" "$CONF" <<'EOF'
for dir in "${1}1" "${1}2" "$2"; do [ -d "$dir" ] && sudo rm -r --one-file-system -- "$dir"; done
true
EOF
      on_client "$ORIGIN_DIR" "$ORIGIN_PORT" <<'EOF'
pkill -f "origin.py .* $2" || true
rm -f "$HOME/$1"/www/*.bin "$HOME/$1"/www/*.whl "$HOME/$1"/www/*.html "$HOME/$1/origin.py" "$HOME/$1/origin.log"
rmdir "$HOME/$1/www" "$HOME/$1" 2>/dev/null || true
EOF
      ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
