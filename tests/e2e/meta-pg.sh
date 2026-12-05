#!/usr/bin/env bash
# The PostgreSQL metadata store and coordinator end to end: cachedaddy on the server with a generic
# HTTP cache in front of an origin on the client, `[metadata] type = "postgres"` and
# `[coordination] type = "postgres"` on a PostgreSQL server.
#   origin   start a plain HTTP origin on the client serving made-up files (no internet)
#   single   one instance, filesystem blobs: a file cold, then warm (best of 3), checked by
#            SHA-256 against the origin; then N parallel cold downloads of another file (default
#            64), every one whole and right, with the upstream fetches counted
#   pair     two instances on two ports sharing PostgreSQL and, for this step only, an S3 blob
#            store under E2E_PG_S3_PREFIX: M clients on each instance (default 32) for one cold
#            file, at once; the upstream fetches across both are counted, every client's status,
#            size and SHA-256 are compared, and what each instance answered is listed
#   clean    stop the units, delete their data, drop the schemas, empty the key prefix, stop the
#            origin
# Usage: meta-pg.sh origin single pair clean
#
# The server is named by an environment file on the server (E2E_PG_ENV) with libpq's PGHOST (the
# address), PGPORT, PGUSER, PGPASSWORD and PGDATABASE, and for `pair` the S3 store's S3_ENDPOINT,
# S3_BUCKET, S3_REGION, AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY. They reach cachedaddy through
# its unit's EnvironmentFile (libpq's variables fill the connection keys left out) and psql the
# same way: never a command line, a log or the configuration file. TLS is verify-full against
# E2E_PG_TLS_NAME (the name the server's certificate has; the address is PGHOST's) with the CA in
# E2E_PG_CA on the server, fetched from the server once if absent (trust on first use).
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

PG_ENV=${E2E_PG_ENV:-/etc/cachedaddy-test/secrets.env}
TLS_NAME=${E2E_PG_TLS_NAME:?set E2E_PG_TLS_NAME to the name on the PostgreSQL server certificate}
UNIT=${E2E_PG_UNIT:-cachedaddy-meta-pg}
PORT=${E2E_PG_PORT:-18121}
PORT2=${E2E_PG_PORT2:-18122}
ADMIN=${E2E_PG_ADMIN:-127.0.0.1:19121}
ADMIN2=${E2E_PG_ADMIN2:-127.0.0.1:19122}
DATA=${E2E_PG_DATA:-/var/lib/cachedaddy-meta-pg}
CONF=${E2E_PG_CONF:-/etc/cachedaddy-meta-pg}
CA=${E2E_PG_CA:-$CONF/pg-ca.pem}
SCHEMA=${E2E_PG_SCHEMA:-meta_pg_e2e}
S3_PREFIX=${E2E_PG_S3_PREFIX:-meta-pg-test/}
BINARY=${E2E_PG_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_PG_ORIGIN_PORT:-18191}
ORIGIN_DIR=${E2E_PG_ORIGIN_DIR:-e2e-meta-pg}
N=${E2E_PG_PARALLEL:-64}
M=${E2E_PG_PAIR_CLIENTS:-32}
HOST=origin.meta-pg.test
out=$E2E_OUT/meta-pg.txt
log() { echo "$*" | tee -a "$out"; }
holds() { if "$@"; then echo 0; else echo 1; fi; }

# psql on the server, connection from the environment file, TLS checked as cachedaddy does.
psql_server() { # <sql>
  on_server "$PG_ENV" "$TLS_NAME" "$CA" "$1" <<'EOF'
set -a; . "$1"; set +a
PGHOSTADDR=$PGHOST PGHOST=$2 PGSSLMODE=verify-full PGSSLROOTCERT=$3 PGOPTIONS="-c client_min_messages=warning" \
  psql -X -At -v ON_ERROR_STOP=1 -c "$4"
EOF
}

# A signed S3 request on the server, keys from the environment file.
s3() {
  on_server "$PG_ENV" "$1" "$2" <<'EOF'
set -a; . "$1"; set +a
printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
  curl -sfS -K - -X "$2" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET/$3"
EOF
}
s3_keys() {
  s3 GET "?list-type=2&prefix=${S3_PREFIX//\//%2F}" | grep -o '<Key>[^<]*</Key>' |
    sed -e 's/<Key>//' -e 's#</Key>##' -e "s#^$S3_PREFIX##" || true
}
empty_prefix() { for key in $(s3_keys); do s3 DELETE "$S3_PREFIX$key" >/dev/null; done; }

# Writes the configuration of one instance and (re)starts it on a fresh data directory:
# `start <unit> <port> <admin> <data> <blob: fs|s3> <schema>`.
start() {
  on_server "$1" "$2" "$3" "$4" "$5" "$6" "$CONF" "$BINARY" "$PG_ENV" "$TLS_NAME" "$CA" \
    "$S3_PREFIX" "$CLIENT_ADDR" "$ORIGIN_PORT" "$HOST" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 data=$4 blob=$5 schema=$6 conf=$7 binary=$8 env=$9 name=${10} ca=${11}
prefix=${12} client=${13} origin=${14} host=${15}
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if [ -d "$data" ]; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" "$data" "$conf"
# The server's address is the environment file's; only the certificate's name is written here.
address=$(set -a; . "$env"; echo "$PGHOST")
if [ "$blob" = s3 ]; then
  endpoint=$(set -a; . "$env"; echo "$S3_ENDPOINT"); bucket=$(set -a; . "$env"; echo "$S3_BUCKET")
  region=$(set -a; . "$env"; echo "$S3_REGION")
  store="type = \"s3\"
endpoint = \"$endpoint\"
region = \"$region\"
bucket = \"$bucket\"
prefix = \"$prefix\""
else
  store="type = \"fs\"
path = \"$data/blobs\""
fi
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

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "origin"
type = "http"
hosts = ["$host"]
upstream = "http://$client:$origin"
paths = ["/**"]
class = "immutable"

[blob]
$store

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
fetches() { # <admin>
  ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://$1/metrics" |
    metric_sum http_client_request_duration_seconds_count
}
url() { printf 'http://%s:%s/%s\n' "$E2E_SERVER_ADDR" "$1" "$2"; }
origin_sha() { on_client "$ORIGIN_DIR" "$1" <<<'sha256sum "$HOME/$1/www/$2" | cut -d" " -f1'; }
# What each instance answered since a time: `count result status` lines.
answers() { # <unit> <since>
  on_server "$1" "$2" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy::access") | .fields | "\(.result) \(.status // "-")"' |
  sort | uniq -c | sed 's/^ */  /' || true
EOF
}

# Many downloads of one file at once, from the client: `<count> <url>` pairs as arguments; prints
# one `status size sha256 port` line per download.
downloads() {
  on_client "$HOST" "$ORIGIN_DIR" "$@" <<'EOF'
host=$1 dir=$HOME/$2/par; shift 2
mkdir -p "$dir"; rm -f "$dir"/*
i=0
while [ $# -gt 0 ]; do
  count=$1 url=$2; shift 2
  port=${url##*:}; port=${port%%/*}
  for _ in $(seq 1 "$count"); do
    i=$((i + 1))
    # Hashed as it arrives, so nothing is kept on the client's disk.
    ( code=$(curl -sS -H "Host: $host" -o >(sha256sum | cut -d' ' -f1 > "$dir/$i.sha") \
        -w '%{http_code} %{size_download}' "$url")
      while [ ! -s "$dir/$i.sha" ]; do sleep 0.1; done
      echo "$code $(cat "$dir/$i.sha") $port" > "$dir/$i.out"
      rm -f "$dir/$i.sha" ) &
  done
done
wait
cat "$dir"/*.out; rm -f "$dir"/*.out; rmdir "$dir"
EOF
}

for step in "$@"; do
  case "$step" in
    origin)
      sync_repo "$E2E_CLIENT"
      on_client "$ORIGIN_DIR" "$CLIENT_ADDR" "$ORIGIN_PORT" <<'EOF'
mkdir -p "$HOME/$1/www"; cd "$HOME/$1/www"
for f in warm:256 par:256 pair:256; do
  [ -f "${f%%:*}.bin" ] || head -c "${f##*:}M" /dev/urandom > "${f%%:*}.bin"
done
pkill -f "http.server $3" || true
nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:http-server -- "$3" --bind "$2" \
  > ../origin.log 2>&1 < /dev/null &
sleep 1; curl -fsS -o /dev/null "http://$2:$3/warm.bin"
EOF
      # The CA of the server's certificate, once, from the server itself.
      on_server "$PG_ENV" "$CA" "$CONF" <<'EOF'
set -a; . "$1"; set +a
sudo install -d -o "$(id -un)" "$3"
[ -s "$2" ] || echo | openssl s_client -starttls postgres -connect "$PGHOST:${PGPORT:-5432}" 2>/dev/null |
  openssl x509 > "$2"
openssl x509 -in "$2" -noout -subject
EOF
      ;;
    single)
      start "$UNIT" "$PORT" "$ADMIN" "$DATA" fs "$SCHEMA"
      log "schema version $(psql_server "select value from $SCHEMA.meta where name = 'schema'")"
      want=$(origin_sha warm.bin)
      before=$(fetches "$ADMIN")
      cold=$(on_client "$(url "$PORT" warm.bin)" "$HOST" <<'EOF'
curl -sS -H "Host: $2" -o /dev/null -w '%{time_total} %{http_code}' "$1"
EOF
      )
      log "single cold: $cold (seconds, status)"
      sleep 2 # the commit (blob put, then entry) ends after the client has every byte
      warm=$(on_client "$(url "$PORT" warm.bin)" "$HOST" <<'EOF'
for _ in 1 2 3; do curl -sS -H "Host: $2" -o /dev/null -w '%{time_total}\n' "$1"; done | sort -n | head -1
EOF
      )
      log "single warm: best of 3 $warm s"
      got=$(downloads 1 "$(url "$PORT" warm.bin)")
      check "$(holds [ "$(cut -d' ' -f3 <<<"$got")" = "$want" ])" "single warm download has the origin's SHA-256"
      check "$(holds [ $(( $(fetches "$ADMIN") - before )) = 1 ])" "single cold and warm fetched upstream once"
      log "entries in PostgreSQL: $(psql_server "select count(*) from $SCHEMA.entries")"

      want=$(origin_sha par.bin)
      before=$(fetches "$ADMIN")
      started=$(date +%s.%N)
      results=$(downloads "$N" "$(url "$PORT" par.bin)")
      log "single $N parallel cold: $(echo "$(date +%s.%N) - $started" | bc) s wall"
      log "$(awk '{ print $1, $2 }' <<<"$results" | sort | uniq -c | sed 's/^ */  /')"
      check "$(holds [ "$(awk -v w="$want" '$1 == 200 && $2 == 268435456 && $3 == w' <<<"$results" | wc -l)" = "$N" ])" \
        "single $N parallel cold downloads are all whole and right"
      fetched=$(( $(fetches "$ADMIN") - before ))
      check "$(holds [ "$fetched" = 1 ])" "single $N parallel cold downloads fetched upstream once ($fetched)"
      ;;
    pair)
      empty_prefix
      psql_server "drop schema if exists ${SCHEMA}_pair cascade" >/dev/null
      start "$UNIT" "$PORT" "$ADMIN" "$DATA" s3 "${SCHEMA}_pair"
      start "$UNIT-2" "$PORT2" "$ADMIN2" "$DATA-2" s3 "${SCHEMA}_pair"
      want=$(origin_sha pair.bin)
      before=$(( $(fetches "$ADMIN") + $(fetches "$ADMIN2") ))
      since="@$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)"
      started=$(date +%s.%N)
      results=$(downloads "$M" "$(url "$PORT" pair.bin)" "$M" "$(url "$PORT2" pair.bin)")
      log "pair $M + $M clients, one cold file: $(echo "$(date +%s.%N) - $started" | bc) s wall"
      log "  count status size sha256-matches port"
      log "$(awk -v w="$want" '{ print $1, $2, ($3 == w ? "same" : "differs"), $4 }' <<<"$results" | sort | uniq -c | sed 's/^ */  /')"
      sleep 2
      a=$(fetches "$ADMIN") b=$(fetches "$ADMIN2")
      fetched=$(( a + b - before ))
      log "upstream fetches: $a on $PORT, $b on $PORT2"
      log "answers of $PORT:"; log "$(answers "$UNIT" "$since")"
      log "answers of $PORT2:"; log "$(answers "$UNIT-2" "$since")"
      check "$(holds [ "$fetched" = 1 ])" "pair: one upstream fetch across both instances ($fetched)"
      check "$(holds [ "$(awk -v w="$want" '$1 == 200 && $2 == 268435456 && $3 == w' <<<"$results" | wc -l)" = $((2 * M)) ])" \
        "pair: all $((2 * M)) clients got the whole file, the same bytes"
      log "leases left: $(psql_server "select count(*) from ${SCHEMA}_pair.leases")"
      log "objects under the prefix: $(s3_keys | wc -l)"
      ;;
    clean)
      on_server "$UNIT" <<'EOF'
for unit in "$1" "$1-2"; do
  sudo systemctl stop "$unit" 2>/dev/null || true
  sudo systemctl reset-failed "$unit" 2>/dev/null || true
done
EOF
      # Before the configuration directory goes: it holds the CA psql checks the server with.
      psql_server "drop schema if exists $SCHEMA cascade; drop schema if exists ${SCHEMA}_pair cascade" >/dev/null
      check "$(holds [ -z "$(psql_server "select nspname from pg_namespace where nspname in ('$SCHEMA', '${SCHEMA}_pair')")" ])" \
        "clean: the schemas are dropped"
      on_server "$DATA" "$CONF" <<'EOF'
for dir in "$1" "$1-2" "$2"; do [ -d "$dir" ] && sudo rm -r --one-file-system -- "$dir"; done
EOF
      empty_prefix
      check "$(holds [ -z "$(s3_keys)" ])" "clean: the key prefix is empty"
      on_client "$ORIGIN_DIR" "$ORIGIN_PORT" <<'EOF'
pkill -f "http.server $2" || true
rm -f "$HOME/$1"/www/*.bin "$HOME/$1/origin.log"; rmdir "$HOME/$1/www" "$HOME/$1" 2>/dev/null || true
EOF
      ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
