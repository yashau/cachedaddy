#!/usr/bin/env bash
# Two replicas sharing an S3 bucket (a key prefix), PostgreSQL metadata and the PostgreSQL
# coordinator (a schema), each a unit of its own on the server, in front of an origin on the
# client (design.md, *Eviction*, *Across replicas*).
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
#            when each client gets its first byte and its last (the baseline for streaming across
#            replicas, which is not built: replica 2 waits for replica 1's commit)
#   clean    stop the units, delete their data and configuration, drop the schema, empty the
#            prefix, stop the origin
# Usage: replicas.sh origin start evict crash wait clean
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
PORT1=${E2E_REP_PORT1:-18150}
PORT2=${E2E_REP_PORT2:-18151}
ADMIN1=${E2E_REP_ADMIN1:-127.0.0.1:19150}
ADMIN2=${E2E_REP_ADMIN2:-127.0.0.1:19151}
DATA=${E2E_REP_DATA:-/var/lib/cachedaddy-rep}
CONF=${E2E_REP_CONF:-/etc/cachedaddy-rep}
CA=$CONF/pg-ca.pem
SCHEMA=${E2E_REP_SCHEMA:-replicas_e2e}
PREFIX=${E2E_REP_S3_PREFIX:-replicas-e2e/}
BINARY=${E2E_REP_BINARY:-src-replicas/target/release/cachedaddy}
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

# Writes one replica's configuration and (re)starts it: `start_one <n> <port> <admin> <budget>`
# (budget "" for none).
start_one() {
  on_server "$UNIT$1" "$2" "$3" "$DATA$1" "$4" "$SCHEMA" "$CONF" "$BINARY" "$ENV_FILE" "$TLS_NAME" \
    "$CA" "$PREFIX" "$CLIENT_ADDR" "$ORIGIN_PORT" "$HOST" "$GRACE" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 data=$4 budget=$5 schema=$6 conf=$7 binary=$8 env=$9 name=${10} ca=${11}
prefix=${12} client=${13} origin=${14} host=${15} grace=${16}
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

[[cache]]
name = "origin"
type = "http"
hosts = ["$host"]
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
owner = "$(hostname):$port"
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
      on_client "$ORIGIN_DIR" "$CLIENT_ADDR" "$ORIGIN_PORT" "$N" "$SIZE_MB" "$SLOW_RATE" <<'EOF'
set -eu
mkdir -p "$HOME/$1/www"; cd "$HOME/$1"
for i in $(seq 1 "$4"); do
  for f in "read-$i" "push-$i"; do [ -f "www/$f.bin" ] || head -c "$5M" /dev/urandom > "www/$f.bin"; done
done
[ -f www/crash.bin ] || head -c 1024M /dev/urandom > www/crash.bin
[ -f www/wait.bin ] || head -c 512M /dev/urandom > www/wait.bin
cat > origin.py <<'PY'
# A threaded file server; /slow/<file> trickles at the rate given.
import http.server, os, sys, time
root, rate = sys.argv[3], int(sys.argv[4])
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        slow = self.path.startswith("/slow/")
        path = os.path.join(root, os.path.basename(self.path))
        if not os.path.isfile(path):
            self.send_error(404); return
        self.send_response(200)
        self.send_header("Content-Length", str(os.path.getsize(path)))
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
nohup python3 origin.py "$2" "$3" "$HOME/$1/www" "$6" > origin.log 2>&1 < /dev/null &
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
      start_one 1 "$PORT1" "$ADMIN1" "$BUDGET"
      start_one 2 "$PORT2" "$ADMIN2" ""
      log "replicas up: $PORT1 (budget $BUDGET) and $PORT2, orphan grace $GRACE"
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
      start_one 1 "$PORT1" "$ADMIN1" "$BUDGET"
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
      log "wait: a 512 MiB object from an origin at $SLOW_RATE bytes/s:"
      log "$result"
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
rm -f "$HOME/$1"/www/*.bin "$HOME/$1/origin.py" "$HOME/$1/origin.log"
rmdir "$HOME/$1/www" "$HOME/$1" 2>/dev/null || true
EOF
      ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
