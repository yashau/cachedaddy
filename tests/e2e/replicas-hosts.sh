#!/usr/bin/env bash
# Replicas on several hosts (the docs, *Coalescing and replicas*, *Eviction across replicas*):
# E2E_RH_REPLICAS replicas (default 5) placed round-robin on the hosts E2E_RH_HOSTS (with three
# hosts: 2 + 2 + 1), sharing one S3 bucket (a key prefix), PostgreSQL metadata and the PostgreSQL
# coordinator (a schema), each streaming in-flight fetches to the others over its internal
# listener, with TLS between hosts (a test CA made on the first host at run time), in front of an
# origin on the client (no internet) and, for `clients`, the public registries.
#
#   setup     the internal listener's CA and certificates, the shared secret, the admin token, an
#             empty schema and prefix; the origin (replicas-origin.py) and the budget fake
#             (ratelimit-upstream.py) on the client; every replica started
#   clients   npm, pip, cargo, crane (an image) and curl through different replicas: each cold on
#             one and warm on another, the bytes equal to a direct download, the warm run hits
#   hit       a file fetched through replica 1 is a hit on every other, the same entry
#   coalesce  one cold object asked of every replica at once: the origin asked once, the others
#             streaming from the holder (cachedaddy.replica.streams), every body whole and right
#   stream    one holder streaming to every other replica, E2E_RH_CLIENTS clients on each, from a
#             slow origin and a fast one: first byte, last byte and MB/s per client against the
#             origin directly; the holder's CPU and network while it serves the streams
#   baseline  `stream` again with the internal listeners off (waiting for the commit); then on
#   many      E2E_RH_MANY objects (small and large) at once, each held by one replica and streamed
#             to the others: no wrong byte, streams and fallbacks as expected
#   fallback  a waiting replica that cannot stream from the holder (its internal port dropped,
#             then rejected, by nftables; a wrong secret; a TLS name the certificate lacks) waits
#             for the commit instead: right bytes, cachedaddy.replica.fallbacks by reason, the
#             holder's refusals by reason, the logs
#   kill      the holder killed (SIGKILL) while it streams to the others: their clients' bodies cut,
#             never wrong; a retry is whole; the holder started again
#   finish    the holder's stream paced by a proxy (peer-proxy.py) so the holder commits while the
#             others are still mid-stream: every body whole
#   verify    the proxy flips one byte of the stream: the waiting replicas refuse the body
#             (cachedaddy.verification_failures), their clients never get it whole; a retry is whole;
#             and an origin naming a wrong digest: no client gets the body whole, nothing committed
#   evict     slow reads on every replica but the first while the first, past its budget, evicts
#             what they read: every download whole, the bytes deleted only after the reads end
#   chaos     E2E_RH_CHAOS_SECONDS of traffic (random files, random replicas, a budget small
#             enough to evict throughout) while replicas are killed (SIGKILL; holders first) and
#             started again: no wrong byte, every failed request whole on a retry
#   rotate    the internal secret rotated by the documented three steps, each a rolling restart,
#             while objects stream between replicas: no refusal, no failed client
#   budgets   a request budget the replicas count together: exactly the budget fetched
#   purge     a purge on one replica: every replica serves the purged entry no longer than the hot
#             index's bound after it
#   outage    PostgreSQL, then S3, stopped for E2E_RH_OUTAGE_SECONDS on the backends host
#             (E2E_BACKENDS) while clients ask for warm and cold files: what each answered, and
#             recovery with no restart
#   audit     the bucket against the metadata: no object without a record past the grace, no
#             record or entry without its object, no multipart upload left; PostgreSQL's
#             connections per replica
#   clean     the units stopped, data, configuration and certificates deleted, the schema dropped,
#             the prefix emptied, the client's origin, fake and files removed
# Usage: replicas-hosts.sh setup clients hit coalesce stream baseline many fallback kill finish
#        verify evict chaos rotate budgets purge outage audit clean
#
# The stores are named by an environment file on every replica host (E2E_RH_ENV, as replicas.sh's
# E2E_REP_ENV: libpq's PGHOST as the address, PGPORT, PGUSER, PGPASSWORD, PGDATABASE, and
# S3_ENDPOINT, S3_BUCKET, S3_REGION, AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY), read only by the
# units, psql and curl; TLS to PostgreSQL is verify-full against E2E_RH_TLS_NAME with the CA in
# E2E_RH_PG_CA. `tests/lab/lab.sh` with LAB_REPLICAS sets the hosts up (tests/lab/README.md).
# Each replica host needs sudo, curl, jq, openssl, nftables and mise (the proxy is the repository's
# Python, lib.sh); the client curl, jq, mise, node (npm), python (pip), crane, and rust through mise
# for `clients`. Secrets (the internal secret, the admin token, the CA's key) are made on the
# first host and copied host to host through this machine's SSH pipes, never on a command line.
# Remote snippets are single-quoted on purpose: they expand on the hosts.
# shellcheck disable=SC2016
# The run's logs name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-replicas-hosts}
HOSTS=${E2E_RH_HOSTS:-${E2E_SERVER:?set E2E_RH_HOSTS to the replica hosts SSH targets}}
E2E_SERVER=${E2E_SERVER:-${HOSTS%% *}}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

read -r -a H <<<"$HOSTS"
read -r -a A <<<"${E2E_RH_ADDRS:-$(for h in "${H[@]}"; do printf '%s ' "${h#*@}"; done)}"
N=${E2E_RH_REPLICAS:-5}
PORT=${E2E_RH_PORT:-18300}    # replica i listens on PORT + i
IPORT=${E2E_RH_IPORT:-18320}  # its internal listener on IPORT + i
ADMIN=${E2E_RH_ADMIN:-28300}  # its admin listener on 127.0.0.1:ADMIN + i
ORIGIN_PORT=${E2E_RH_ORIGIN_PORT:-18340}
FAKE_PORT=${E2E_RH_FAKE_PORT:-18341}
PROXY_PORT=${E2E_RH_PROXY_PORT:-18342}
ENV_FILE=${E2E_RH_ENV:-/etc/cachedaddy-test/secrets.env}
PG_CA=${E2E_RH_PG_CA:-${E2E_PG_CA:-/etc/cachedaddy-test/pg-ca.pem}}
TLS_NAME=${E2E_RH_TLS_NAME:-${E2E_REP_TLS_NAME:?set E2E_RH_TLS_NAME to the name on the PostgreSQL server certificate}}
BINARY=${E2E_RH_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
UNIT=${E2E_RH_UNIT:-cachedaddy-rh}
DATA=/var/lib/$UNIT
CONF=/etc/$UNIT
SCHEMA=${E2E_RH_SCHEMA:-replicas_hosts}
PREFIX=${E2E_RH_S3_PREFIX:-replicas-hosts/}
INTERNAL=${E2E_RH_INTERNAL:-1}
TLS=${E2E_RH_TLS:-1}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
DIR=${E2E_RH_CLIENT_DIR:-e2e-replicas-hosts} # on the client, under its home
SLOW_RATE=${E2E_RH_SLOW_RATE:-25000000}
CLIENTS=${E2E_RH_CLIENTS:-4}
STREAM_MB=${E2E_RH_STREAM_MB:-512}
MANY=${E2E_RH_MANY:-40}
GRACE=${E2E_RH_GRACE:-20s}
# How long after the holder starts a waiting client of the fallback step may wait for its first byte.
FALLBACK_BOUND=${E2E_RH_FALLBACK_BOUND:-6}
# A tag for this run's keys, so a step run again fetches cold objects (the origin serves the last path segment).
RUN=${E2E_RH_RUN:-$(date +%s)}
EVICT_BUDGET=${E2E_RH_EVICT_BUDGET:-2GiB}
EVICT_MB=${E2E_RH_EVICT_MB:-256}
READ_RATE=${E2E_RH_READ_RATE:-4M}
CHAOS_SECONDS=${E2E_RH_CHAOS_SECONDS:-300}
CHAOS_FILES=${E2E_RH_CHAOS_FILES:-120}
CHAOS_WORKERS=${E2E_RH_CHAOS_WORKERS:-16}
CHAOS_BUDGET=${E2E_RH_CHAOS_BUDGET:-1GiB}
SMALL=${E2E_RH_BUDGET:-20}
OUTAGE=${E2E_RH_OUTAGE_SECONDS:-20}
BACKENDS=${E2E_BACKENDS:-}
PG_UNIT=${E2E_RH_PG_UNIT:-lab-postgresql}
S3_UNIT=${E2E_RH_S3_UNIT:-lab-rustfs}
SERVER_NAME=${E2E_RH_SERVER_NAME:-internal.replicas.test}
out=$E2E_OUT/replicas-hosts.txt
log() { echo "$*" | tee -a "$out"; }
holds() { if "$@"; then echo 0; else echo 1; fi; }

# Replica i's host, address, unit and URLs.
host() { echo "${H[$(( ($1 - 1) % ${#H[@]} ))]}"; }
addr() { echo "${A[$(( ($1 - 1) % ${#A[@]} ))]}"; }
unit() { echo "$UNIT$1"; }
url() { printf 'http://%s:%s/%s\n' "$(addr "$1")" $((PORT + $1)) "$2"; }
others() { local i; for i in $(seq 1 "$N"); do [ "$i" = "$1" ] || printf '%s ' "$i"; done; }
on() { local target; target=$(host "$1"); shift; remote "$target" "$@"; }
first_host() { remote "${H[0]}" "$@"; }

# Copies a file from the first host to every other (mode 0400), through this machine's pipes.
spread() { # <path>
  local h
  for h in "${H[@]:1}"; do
    ssh -o BatchMode=yes "${H[0]}" "cat $(printf %q "$1")" |
      ssh -o BatchMode=yes "$h" "umask 077; cat > $(printf %q "$1").new && chmod 0400 $(printf %q "$1").new && mv -f $(printf %q "$1").new $(printf %q "$1")"
  done
}

psql_db() { # <sql>
  first_host "$ENV_FILE" "$TLS_NAME" "$CONF/pg-ca.pem" "$1" <<'EOF'
set -a; . "$1"; set +a
PGHOSTADDR=$PGHOST PGHOST=$2 PGSSLMODE=verify-full PGSSLROOTCERT=$3 PGOPTIONS="-c client_min_messages=warning" \
  psql -X -At -v ON_ERROR_STOP=1 -c "$4"
EOF
}

s3() { # <method> <path and query>
  first_host "$ENV_FILE" "$1" "$2" <<'EOF'
set -a; . "$1"; set +a
printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
  curl -sfS -K - -X "$2" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET/$3"
EOF
}
s3_keys() { # every key under the prefix, following continuation tokens
  local token="" page
  while :; do
    page=$(s3 GET "?list-type=2&prefix=${PREFIX//\//%2F}${token:+&continuation-token=$(jq -rn --arg t "$token" '$t | @uri')}")
    grep -o '<Key>[^<]*</Key>' <<<"$page" | sed -e 's/<Key>//' -e 's#</Key>##' || true
    token=$(grep -o '<NextContinuationToken>[^<]*' <<<"$page" | sed 's/<NextContinuationToken>//' || true)
    [ -n "$token" ] || break
  done
}
uploads() { s3 GET "?uploads=&prefix=${PREFIX//\//%2F}" | { grep -o '<UploadId>[^<]*</UploadId>' || true; } | wc -l; }
empty_prefix() {
  local key
  for key in $(s3_keys); do s3 DELETE "$key" >/dev/null; done
  s3 GET "?uploads=&prefix=${PREFIX//\//%2F}" | sed 's#</Upload>#\n#g' |
    sed -n 's#.*<Key>\([^<]*\)</Key>.*<UploadId>\([^<]*\)</UploadId>.*#\1 \2#p' |
    while read -r key id; do s3 DELETE "$key?uploadId=$id" >/dev/null; done
}

# The admin listener of replica i, with the token (a header file on the host, never an argument).
admin_get() { # <i> <path>
  on "$1" "$CONF" $((ADMIN + $1)) "$2" <<<'curl -fsS -H @"$1/admin.header" "http://127.0.0.1:$2$3"'
}
metric() { # <i> <name> [label regex]
  admin_get "$1" /metrics | metric_sum "$2" "${3:-}"
}
metric_all() { # <name> [label regex]: the sum over every replica
  local i s=0
  for i in $(seq 1 "$N"); do s=$((s + $(metric "$i" "$1" "${2:-}"))); done
  echo "$s"
}
# Per replica: `name value` of several counters, as `i=value` pairs.
per_replica() { # <name> [label regex]
  local i
  for i in $(seq 1 "$N"); do printf 'r%s=%s ' "$i" "$(metric "$i" "$1" "${2:-}")"; done
}
counts() { on_client_origin '_counts'; }
on_client_origin() { on_client "$CLIENT_ADDR" "$ORIGIN_PORT" "$1" <<<'curl -fsS "http://$1:$2/$3"'; }
# How often the origin was asked for a file by the replicas (not the direct downloads, /direct/...).
asked() { counts | jq --arg p "$1" '[to_entries[] | select((.key | endswith($p)) and (.key | startswith("/direct/") | not)) | .value] | add // 0'; }
origin_sha() { on_client "$DIR" "$1" <<<'sha256sum "$HOME/$1/www/$2" | cut -c1-64'; }
journal() { # <i> <since> <jq filter>
  on "$1" "$(unit "$1")" "$2" "$3" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' | jq -c "$3" 2>/dev/null || true
EOF
}
host_now() { echo "@$(ssh -o BatchMode=yes "${H[0]}" date +%s)"; }

# The [internal] table of replica i, from R_* overrides: R_INTERNAL, R_TLS, R_SECRET (a file under
# the configuration directory), R_ROTATING (another, or empty), R_SERVER_NAME (the name this replica
# checks others' certificates for), R_ADVERTISE (host:port others dial).
internal_toml() { # <i>
  local i=$1
  [ "${R_INTERNAL:-$INTERNAL}" = 1 ] || return 0
  printf '[internal]\naddress = "0.0.0.0:%s"\nadvertise = "%s"\nsecret_file = "%s/%s"\n' \
    $((IPORT + i)) "${R_ADVERTISE:-$(addr "$i"):$((IPORT + i))}" "$CONF" "${R_SECRET:-internal.secret}"
  [ -z "${R_ROTATING:-}" ] || printf 'rotating_secret_file = "%s/%s"\n' "$CONF" "$R_ROTATING"
  if [ "${R_TLS:-$TLS}" = 1 ]; then
    printf '[internal.tls]\ncert = "%s/tls/cert.pem"\nkey = "%s/tls/key.pem"\nca_file = "%s/tls/ca.pem"\n' "$CONF" "$CONF" "$CONF"
    [ -z "${R_SERVER_NAME:-}" ] || printf 'server_name = "%s"\n' "$R_SERVER_NAME"
  fi
}

# Replica i's configuration. @...@ fields are filled on the host from the environment file.
config() { # <i>
  local i=$1 hosts h
  hosts=$(for h in "${A[@]}"; do printf '"%s", ' "$h"; done)
  hosts="[${hosts%, }]"
  local coord_owner=""
  [ "${R_INTERNAL:-$INTERNAL}" = 1 ] || coord_owner="owner = \"r$i@$(addr "$i")\""
  cat <<TOML
[log]
format = "json"

[admin]
address = "127.0.0.1:$((ADMIN + i))"
auth = ["ops"]

[[auth]]
name = "ops"
type = "static"

[[auth.principals]]
name = "ops"
token_sha256 = "@TOKEN_SHA256@"

[spool]
path = "$DATA/r$i/spool"

[limits]
memory = "1GiB"
${R_MAX_SIZE:+max_size = \"$R_MAX_SIZE\"}

[eviction]
interval = "2s"
orphan_grace = "$GRACE"

[[listener]]
address = "0.0.0.0:$((PORT + i))"
max_connections = 4096

$(internal_toml "$i")

[[cache]]
name = "origin"
type = "http"
hosts = $hosts
path_prefix = "/origin"
upstream = "http://$CLIENT_ADDR:$ORIGIN_PORT"
paths = ["/**"]
class = "immutable"
fetch = { read_timeout = "5m" }

[[cache]]
name = "maven"
type = "maven"
hosts = $hosts
path_prefix = "/maven"
upstream = "http://$CLIENT_ADDR:$ORIGIN_PORT"

[[cache]]
name = "fake"
type = "http"
hosts = $hosts
path_prefix = "/fake"
upstream = "http://$CLIENT_ADDR:$FAKE_PORT"
paths = ["/**"]
class = "immutable"
fetch = { budget_wait = "0s", upstreams = { "http://$CLIENT_ADDR:$FAKE_PORT/small/" = { budget = { requests = $SMALL, window = "1h" } } } }

[[cache]]
name = "npm"
type = "npm"
hosts = $hosts
path_prefix = "/npm"

[[cache]]
name = "pypi"
type = "pypi"
hosts = $hosts
path_prefix = "/pypi"

[[cache]]
name = "crates"
type = "crates"
hosts = $hosts
path_prefix = "/crates"

[[cache]]
name = "oci"
type = "oci"
hosts = $hosts
[cache.registries."docker.io"]

[blob]
type = "s3"
endpoint = "@S3_ENDPOINT@"
region = "@S3_REGION@"
bucket = "@S3_BUCKET@"
prefix = "$PREFIX"
abort_uploads_after = "1m"

[metadata]
type = "postgres"
host = "$TLS_NAME"
hostaddr = "@PGADDR@"
schema = "$SCHEMA"
ca_file = "$CONF/pg-ca.pem"

[coordination]
type = "postgres"
$coord_owner
host = "$TLS_NAME"
hostaddr = "@PGADDR@"
schema = "$SCHEMA"
ca_file = "$CONF/pg-ca.pem"
TOML
}

# (Re)starts replica i with its configuration (R_* overrides apply) and waits until it is ready.
start() { # <i>
  local i=$1
  on "$i" "$(unit "$i")" "$(config "$i")" "$DATA/r$i" "$CONF" "$ENV_FILE" "$BINARY" $((ADMIN + i)) <<'EOF'
set -eu
unit=$1 toml=$2 data=$3 conf=$4 env=$5 binary=$HOME/$6 admin=$7
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
sudo install -d -o "$(id -un)" "$data"
pgaddr=$(set -a; . "$env"; echo "$PGHOST")
s3e=$(set -a; . "$env"; echo "$S3_ENDPOINT"); s3b=$(set -a; . "$env"; echo "$S3_BUCKET"); s3r=$(set -a; . "$env"; echo "$S3_REGION")
(umask 077; printf '%s\n' "$toml" | sed -e "s|@PGADDR@|$pgaddr|g" -e "s|@S3_ENDPOINT@|$s3e|g" -e "s|@S3_BUCKET@|$s3b|g" \
  -e "s|@S3_REGION@|$s3r|g" -e "s|@TOKEN_SHA256@|$(cat "$conf/admin.sha256")|g" > "$conf/$unit.toml")
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p EnvironmentFile="$env" -p LimitNOFILE=1048576 \
  "$binary" serve --config "$conf/$unit.toml"
for _ in $(seq 1 150); do curl -fsS -H @"$conf/admin.header" "http://127.0.0.1:$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
}
start_all() { local i; for i in $(seq 1 "$N"); do start "$i"; done; }
# Undoes what an interrupted step may have left (the proxy, a firewall rule, a replica configured
# otherwise) and starts every replica as configured: once, before the first step that runs them.
normal() {
  local h
  for h in "${H[@]}"; do
    remote "$h" "$UNIT" <<<'sudo systemctl stop "$1-proxy" 2>/dev/null || true; sudo systemctl reset-failed "$1-proxy" 2>/dev/null || true; sudo nft delete table inet rh_fallback 2>/dev/null || true'
  done
  start_all
}
NORMAL=0
kill9() { on "$1" "$(unit "$1")" <<<'sudo systemctl kill -s KILL "$1"; sleep 0.5; sudo systemctl reset-failed "$1" 2>/dev/null || true'; }

# Runs requests on the client at once and prints one line per request:
#   <label> <http code> <bytes> <first byte s> <total s> <curl exit> <sha256>
# Each request line is `<label> <delay s> <url> [<rate>]`; a label's sha256 is of the body.
fetch() { # <request lines>
  on_client "$1" <<'EOF'
set -u
out=$(mktemp -d -p "$HOME")
n=0
while read -r label delay url rate; do
  [ -n "$label" ] || continue
  n=$((n + 1))
  ( sleep "$delay"
    sha=$(curl -sS --max-time 600 ${rate:+--limit-rate "$rate"} -w '%{stderr}%{http_code} %{size_download} %{time_starttransfer} %{time_total}' "$url" 2>"$out/$n.w" | sha256sum | cut -c1-64
      echo "${PIPESTATUS[0]}" > "$out/$n.rc")
    code=$(cat "$out/$n.rc")
    printf '%s %s %s %s\n' "$label" "$(tail -c 200 "$out/$n.w" | grep -oE '[0-9]{3} [0-9]+ [0-9.]+ [0-9.]+$' || echo '000 0 0 0')" "$code" "$sha" > "$out/$n.res" ) &
done <<<"$1"
wait
cat "$out"/*.res 2>/dev/null | sort
rm -f -- "$out"/*.res "$out"/*.w "$out"/*.rc; rmdir "$out"
EOF
}
# Summarises `fetch` lines against a digest and size: whole, cut (short), wrong (full length,
# other bytes), failed (no 200), and the first-byte and total times' median and max.
summary() { # <want sha> <want bytes>
  awk -v sha="$1" -v size="$2" '
    { n++; if ($2 != 200) failed++; else if ($3 < size) cut++; else if ($7 != sha) wrong++; else whole++
      fb[n] = $4; tt[n] = $5 }
    END {
      asort(fb); asort(tt)
      printf "%d requests: %d whole, %d cut, %d wrong, %d failed; first byte median %.2f s max %.2f s; total median %.2f s max %.2f s",
        n, whole, cut, wrong, failed, fb[int((n + 1) / 2)], fb[n], tt[int((n + 1) / 2)], tt[n] }'
}
# A count from a summary line: `field whole`, `field wrong`, ...
field() { grep -oE "[0-9]+ $1" | head -1 | cut -d' ' -f1; }
count_of() { field "$@"; }

# Samples a replica's CPU (its unit's cgroup) and its host's network every second, in the
# background on its host: `sampler <i> start|stop` (stop prints the CPU % of one CPU, and the
# host's transmit and receive MB/s, averaged and at their peak).
sampler() { # <i> start|stop
  on "$1" "$(unit "$1")" "$2" "$DATA" <<'EOF'
unit=$1 what=$2 file=$3/sampler.txt
dev=$(ip -o route get 8.8.8.8 | sed -n 's/.* dev \([^ ]*\).*/\1/p')
if [ "$what" = start ]; then
  sudo rm -f "$file"
  sudo -b sh -c "while :; do echo \$(date +%s.%N) \$(systemctl show -p CPUUsageNSec --value $unit) \$(awk '\$1 == \"$dev:\" { print \$2, \$10 }' /proc/net/dev); sleep 1; done > $file" > /dev/null 2>&1 < /dev/null
  exit 0
fi
sudo pkill -f "while :; do echo .* $unit" || true
awk 'NR > 1 && $2 ~ /^[0-9]+$/ { dt = $1 - t; cpu = ($2 - c) / dt / 1e7; rx = ($3 - r) / dt / 1e6; tx = ($4 - x) / dt / 1e6
       n++; sc += cpu; srx += rx; stx += tx; if (cpu > mc) mc = cpu; if (tx > mtx) mtx = tx; if (rx > mrx) mrx = rx }
     { t = $1; c = $2; r = $3; x = $4 }
     END { if (n) printf "CPU %.0f%% of a CPU on average, %.0f%% at peak; network out %.0f MB/s on average, %.0f at peak; in %.0f MB/s, %.0f at peak (%d s)", sc / n, mc, stx / n, mtx, srx / n, mrx, n }' "$file"
EOF
}

# One holder and every other replica's clients: replica <holder> is asked first, the rest
# E2E_RH_CLIENTS clients on each other replica a second later. Prints the summary per group.
holder_and_waiters() { # <holder> <path> <file> <label>
  local holder=$1 path=$2 file=$3 label=$4 reqs w c want size res
  want=$(origin_sha "$file"); size=$(on_client "$DIR" "$file" <<<'stat -c %s "$HOME/$1/www/$2"')
  reqs="holder 0 $(url "$holder" "$path")"$'\n'
  for w in $(others "$holder"); do
    for c in $(seq 1 "$CLIENTS"); do reqs+="r$w-$c 1 $(url "$w" "$path")"$'\n'; done
  done
  sampler "$holder" start
  res=$(fetch "$reqs")
  log "$label: holder replica $holder: $(sampler "$holder" stop)"
  printf '%s\n' "$res" >>"$E2E_OUT/fetch-$label.txt"
  log "  holder's client: $(grep '^holder ' <<<"$res" | summary "$want" "$size")"
  log "  waiting replicas' clients: $(grep -v '^holder ' <<<"$res" | summary "$want" "$size")"
  log "  waiting clients' MB/s: $(grep -v '^holder ' <<<"$res" | awk '$5 > 0 { s += $3 / $5 / 1e6; n++ } END { if (n) printf "%.0f each on average, %.0f in all", s / n, s }')"
  for w in $(others "$holder"); do
    log "    r$w: $(grep "^r$w-" <<<"$res" | summary "$want" "$size")"
  done
  RESULT=$res WANT=$want SIZE=$size
}

for step in "$@"; do
  log "== $step"
  case "$step" in setup | clean) ;; *) [ "$NORMAL" = 1 ] || { normal; NORMAL=1; } ;; esac
  case "$step" in
    setup)
      sync_repo "$E2E_CLIENT" "${H[@]}"
      # The configuration directory, the PostgreSQL CA (the server refuses a ca_file others can
      # read), the internal CA (first host), each host's key and certificate (the key made on its
      # host, the certificate signed on the first), the shared secret and the admin token.
      for h in "${H[@]}"; do
        remote "$h" "$CONF" "$PG_CA" "$DATA" <<'EOF'
set -eu
sudo install -d -o "$(id -un)" -m 0700 "$1" "$1/tls"
sudo install -d -o "$(id -un)" "$3"
install -m 0400 "$2" "$1/pg-ca.pem.new" && mv -f "$1/pg-ca.pem.new" "$1/pg-ca.pem"
EOF
      done
      first_host "$CONF" <<'EOF'
set -eu
cd "$1/tls"
if [ ! -s ca.key ]; then
  (umask 077; openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 7 \
    -subj "/CN=cachedaddy replicas test CA" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout ca.key -out ca.pem 2>/dev/null)
fi
cd "$1"
for f in internal.secret internal.secret.next internal.secret.wrong; do
  [ -s "$f" ] || (umask 077; openssl rand -hex 32 > "$f"); chmod 0400 "$f"
done
if [ ! -s admin.token ]; then
  (umask 077; openssl rand -hex 24 > admin.token)
fi
chmod 0400 admin.token
(umask 077; printf 'Authorization: Bearer %s\n' "$(cat admin.token)" > admin.header.new); mv -f admin.header.new admin.header
printf '%s' "$(cat admin.token)" | sha256sum | cut -c1-64 > admin.sha256
EOF
      for f in internal.secret internal.secret.next internal.secret.wrong admin.token admin.header admin.sha256; do spread "$CONF/$f"; done
      cacert=$(first_host "$CONF" <<<'cat "$1/tls/ca.pem"')
      for k in "${!H[@]}"; do
        csr=$(remote "${H[$k]}" "$CONF" "${A[$k]}" "$SERVER_NAME" "$cacert" <<'EOF'
set -eu
cd "$1/tls"
printf '%s\n' "$4" > ca.pem
[ -s key.pem ] || (umask 077; openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out key.pem 2>/dev/null)
chmod 0400 key.pem
openssl req -new -key key.pem -subj "/CN=$2" 2>/dev/null
EOF
        )
        cert=$(first_host "$CONF" "$csr" "${A[$k]}" "$SERVER_NAME" <<'EOF'
set -eu
cd "$1/tls"
san="DNS:$4"; case $3 in *:* | [0-9]*) san="$san,IP:$3" ;; *) san="$san,DNS:$3" ;; esac
printf 'subjectAltName=%s\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth,clientAuth\n' "$san" > leaf.ext
printf '%s\n' "$2" > leaf.csr
openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 7 -extfile leaf.ext 2>/dev/null
rm -f leaf.csr leaf.ext
EOF
        )
        remote "${H[$k]}" "$CONF" "$cert" <<<'printf "%s\n" "$2" > "$1/tls/cert.pem"; openssl x509 -in "$1/tls/cert.pem" -noout -subject -ext subjectAltName | tr "\n" " "; echo'
      done
      # The origin's files and the origin and the budget fake, each a transient unit on the client.
      on_client "$DIR" "$STREAM_MB" "$EVICT_MB" "$MANY" "$CHAOS_FILES" <<'EOF'
set -eu
mkdir -p "$HOME/$1/www"; cd "$HOME/$1/www"
mk() { [ -f "$1" ] || { head -c "$2" /dev/urandom > "$1.part" && mv -- "$1.part" "$1"; }; }
mk small.bin 100000
for n in coalesce stream-slow stream-fast stream-base-slow stream-base-fast kill finish verify baddigest rotate-a; do mk "$n.bin" "$2M"; done
for i in 1 2 3 4 5 6 7 8; do mk "fallback-$i.bin" 64M; done
for i in $(seq 1 64); do mk "rotate-$i.bin" 8M; done
for i in $(seq 1 16); do mk "read-$i.bin" "$3M"; mk "push-$i.bin" "$3M"; done
for i in $(seq 1 "$4"); do if [ $((i % 4)) = 0 ]; then mk "many-$i.bin" 128M; else mk "many-$i.bin" $((i * 37))K; fi; done
for i in $(seq 1 "$5"); do
  case $((i % 6)) in 0) s=64M ;; 1) s=1K ;; 2) s=100K ;; 3) s=1M ;; 4) s=8M ;; 5) s=24M ;; esac
  mk "chaos-$i.bin" "$s"
done
mk purge.bin 1M; mk outage-warm.bin 4M
for i in $(seq 1 200); do mk "outage-cold-$i.bin" 1M; done
echo "origin files: $(ls | wc -l), $(du -sh . | cut -f1)"
EOF
      on_client "$UNIT" "$DIR" "$CLIENT_ADDR" "$ORIGIN_PORT" "$SLOW_RATE" "$FAKE_PORT" <<'EOF'
set -eu
for u in "$1-origin" "$1-fake"; do sudo systemctl stop "$u" 2>/dev/null || true; sudo systemctl reset-failed "$u" 2>/dev/null || true; done
repo=$HOME/.cache/cachedaddy-e2e/repo
sudo systemd-run --quiet --unit="$1-origin" -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$repo" \
  run --raw -q e2e:replicas-origin -- "$3" "$4" "$HOME/$2/www" "$5"
sudo systemd-run --quiet --unit="$1-fake" -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$repo" \
  run --raw -q e2e:ratelimit-upstream -- "$6" "$3"
for _ in $(seq 1 100); do curl -fsS "http://$3:$4/_counts" >/dev/null 2>&1 && curl -fsS "http://$3:$6/_counts" >/dev/null 2>&1 && exit 0; sleep 0.2; done
echo "origin or fake not up" >&2; exit 1
EOF
      for i in $(seq 1 "$N"); do on "$i" "$(unit "$i")" "$DATA/r$i" <<<'sudo systemctl stop "$1" 2>/dev/null || true; sudo systemctl reset-failed "$1" 2>/dev/null || true; if [ -d "$2" ]; then sudo rm -r --one-file-system -- "$2"; fi; true'; done
      psql_db "drop schema if exists $SCHEMA cascade" >/dev/null
      empty_prefix
      start_all
      placement=$(for i in $(seq 1 "$N"); do printf 'r%s on %s (:%s, internal :%s); ' "$i" "$(addr "$i")" $((PORT + i)) $((IPORT + i)); done)
      log "setup: $N replicas on ${#H[@]} hosts: $placement internal listeners $([ "$INTERNAL" = 1 ] && echo on || echo off), TLS between replicas $([ "$TLS" = 1 ] && echo on || echo off)"
      check 0 "setup: $N replicas ready on ${#H[@]} hosts"
      ;;

    clients)
      # Each client cold through one replica and warm through another, against a direct download.
      cold=1 warm=$((N > 2 ? 3 : 2))
      before=$(metric "$warm" cachedaddy_misses_total)
      res=$(on_client "$DIR" "$(url "$cold" '')" "$(url "$warm" '')" "$(addr "$cold")" "$(addr "$warm")" "$((PORT + cold))" "$((PORT + warm))" <<'EOF'
set -u
base=$HOME/$1/clients; cold=$2 warm=$3 cold_addr=$4 warm_addr=$5 cold_port=$6 warm_port=$7
export PATH=$HOME/.local/share/mise/shims:$PATH
mkdir -p "$base"; cd "$base"
for d in npm-* pip-* cargo-* oci-*; do [ -e "$d" ] && rm -r --one-file-system -- "$d"; done
rc=0
# npm: a small tree, each run with an empty npm cache.
printf '{"name":"rh","version":"1.0.0","dependencies":{"express":"4.21.2","lodash":"4.17.21"}}\n' > package.json
for run in direct cold warm; do
  mkdir "npm-$run"; cp package.json "npm-$run/"
  case $run in direct) reg=https://registry.npmjs.org/ ;; cold) reg=${cold}npm/ ;; warm) reg=${warm}npm/ ;; esac
  (cd "npm-$run" && npm install --no-audit --no-fund --cache "$base/npm-$run/.cache" --registry "$reg" >log 2>&1) || { echo "npm $run failed"; tail -5 "npm-$run/log"; rc=1; }
  (cd "npm-$run/node_modules" && find . -type f -not -path './.package-lock.json' -exec sha256sum {} + | sort -k2 | sha256sum | cut -c1-16) > "npm-$run.sum"
done
echo "npm: node_modules digests direct $(cat npm-direct.sum) cold $(cat npm-cold.sum) warm $(cat npm-warm.sum)"
[ "$(cat npm-direct.sum)" = "$(cat npm-cold.sum)" ] && [ "$(cat npm-cold.sum)" = "$(cat npm-warm.sum)" ] || { echo "npm: trees differ"; rc=1; }
# pip: wheels with their dependencies.
for run in direct cold warm; do
  case $run in direct) idx=https://pypi.org/simple/; th=pypi.org ;; cold) idx=${cold}pypi/simple/; th=$cold_addr ;; warm) idx=${warm}pypi/simple/; th=$warm_addr ;; esac
  python3 -m pip download -q --no-cache-dir --disable-pip-version-check -d "pip-$run" --index-url "$idx" --trusted-host "$th" \
    requests==2.32.3 numpy==2.2.6 >"pip-$run.log" 2>&1 || { echo "pip $run failed"; tail -5 "pip-$run.log"; rc=1; }
  (cd "pip-$run" && sha256sum -- * | sort -k2 | sha256sum | cut -c1-16) > "pip-$run.sum"
done
echo "pip: $(ls pip-cold | wc -l) files; digests direct $(cat pip-direct.sum) cold $(cat pip-cold.sum) warm $(cat pip-warm.sum)"
[ "$(cat pip-direct.sum)" = "$(cat pip-cold.sum)" ] && [ "$(cat pip-cold.sum)" = "$(cat pip-warm.sum)" ] || { echo "pip: files differ"; rc=1; }
# cargo: the toolchain pinned with mise, a project's dependencies fetched into empty CARGO_HOMEs.
mkdir -p cargo-project/src
printf '[tools]\nrust = { version = "1.100.0", profile = "minimal" }\n' > cargo-project/mise.toml
printf '[package]\nname = "rh"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\nserde = { version = "1", features = ["derive"] }\nitoa = "1"\nmemchr = "2"\n' > cargo-project/Cargo.toml
echo 'fn main() {}' > cargo-project/src/main.rs
(cd cargo-project && mise trust -q mise.toml && mise install -q >/dev/null 2>&1)
cargo=$(cd cargo-project && mise exec -- rustup which cargo)
for run in direct cold warm; do
  mkdir "cargo-$run"; cp -r cargo-project/Cargo.toml cargo-project/src "cargo-$run/"
  [ "$run" = direct ] || cp cargo-direct/Cargo.lock "cargo-$run/"
  case $run in cold) printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%scrates/index/"\n' "$cold" > "cargo-$run/home.toml" ;;
    warm) printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%scrates/index/"\n' "$warm" > "cargo-$run/home.toml" ;; esac
  mkdir "cargo-$run/home"; [ -f "cargo-$run/home.toml" ] && mv "cargo-$run/home.toml" "cargo-$run/home/config.toml"
  (cd "cargo-$run" && PATH=$(dirname "$cargo"):$PATH CARGO_HOME=$PWD/home "$cargo" fetch --target x86_64-unknown-linux-gnu >log 2>&1) || { echo "cargo $run failed"; tail -5 "cargo-$run/log"; rc=1; }
  (cd "cargo-$run/home/registry/cache" && find . -name '*.crate' -exec sha256sum {} + | sed 's| \./[^/]*/| |' | sort -k2 | sha256sum | cut -c1-16) > "cargo-$run.sum"
done
echo "cargo: $(find cargo-cold/home/registry/cache -name '*.crate' | wc -l) crates; digests direct $(cat cargo-direct.sum) cold $(cat cargo-cold.sum) warm $(cat cargo-warm.sum)"
[ "$(cat cargo-direct.sum)" = "$(cat cargo-cold.sum)" ] && [ "$(cat cargo-cold.sum)" = "$(cat cargo-warm.sum)" ] || { echo "cargo: crates differ"; rc=1; }
# An image: crane pulls an image through each replica and from Docker Hub.
for run in direct cold warm; do
  case $run in direct) ref=index.docker.io/library/alpine:3.22; ins="" ;; cold) ref=$cold_addr:$cold_port/library/alpine:3.22; ins=--insecure ;; warm) ref=$warm_addr:$warm_port/library/alpine:3.22; ins=--insecure ;; esac
  mkdir "oci-$run"
  crane pull $ins --platform linux/amd64 --format oci "$ref" "oci-$run" >"oci-$run.log" 2>&1 || { echo "crane $run failed"; tail -3 "oci-$run.log"; rc=1; }
  (cd "oci-$run/blobs" && find . -type f -exec sha256sum {} + | sort -k2 | sha256sum | cut -c1-16) > "oci-$run.sum"
done
echo "oci: $(find oci-cold/blobs -type f | wc -l) blobs; digests direct $(cat oci-direct.sum) cold $(cat oci-cold.sum) warm $(cat oci-warm.sum)"
[ "$(cat oci-direct.sum)" = "$(cat oci-cold.sum)" ] && [ "$(cat oci-cold.sum)" = "$(cat oci-warm.sum)" ] || { echo "oci: blobs differ"; rc=1; }
cd "$HOME/$1"; for d in clients; do rm -r --one-file-system -- "$d"; done
exit $rc
EOF
      )
      rc=$?
      log "$res"
      check "$rc" "clients: npm, pip, cargo and crane cold through replica $cold and warm through replica $warm, the same bytes as directly"
      misses=$(( $(metric "$warm" cachedaddy_misses_total) - before ))
      # npm's and PyPI's documents are rewritten to name the cache as the client reached it, and
      # stored per base URL: through another replica's address they are misses (behind one name, hits).
      log "clients: replica $warm missed $misses times in the warm runs, the rewritten documents of its own base URL ($(per_replica cachedaddy_hits_total)hits per replica)"
      # A plain file: cold on replica 1, then a hit on each other, the same entry.
      ;;

    hit)
      since=$(host_now)
      want=$(origin_sha small.bin)
      reqs="r1 0 $(url 1 origin/small.bin)"$'\n'
      res1=$(fetch "$reqs")
      reqs=""; for i in $(others 1); do reqs+="r$i 0 $(url "$i" origin/small.bin)"$'\n'; done
      res=$(fetch "$reqs")
      log "hit: $(printf '%s\n%s\n' "$res1" "$res" | summary "$want" 100000)"
      sleep 1
      results=$(for i in $(seq 1 "$N"); do journal "$i" "$since" 'select(.target == "cachedaddy::access" and .fields.cache == "origin") | "\(.fields.result) \(.fields.fetched_at_ms)"'; done | sort | uniq -c | tr '\n' ' ')
      log "hit: access lines (count result fetched_at_ms): $results"
      check "$(holds [ "$(printf '%s\n%s\n' "$res1" "$res" | summary "$want" 100000 | field whole)" = "$N" ])" "hit: every replica served the file whole"
      hits=$(for i in $(others 1); do journal "$i" "$since" 'select(.target == "cachedaddy::access" and .fields.cache == "origin" and .fields.result == "hit") | .fields.fetched_at_ms'; done)
      check "$(holds [ "$(grep -c . <<<"$hits")" = $((N - 1)) ] && [ "$(sort -u <<<"$hits" | wc -l)" = 1 ])" "hit: replica 1 missed, the others hit the same entry (one fetched_at_ms)"
      check "$(holds [ "$(asked small.bin)" = 1 ])" "hit: the origin was asked once"
      ;;

    coalesce)
      before_streams=$(metric_all cachedaddy_replica_streams_total)
      reqs=""; for i in $(seq 1 "$N"); do for c in 1 2; do reqs+="r$i-$c 0 $(url "$i" origin/slow/coalesce.bin)"$'\n'; done; done
      want=$(origin_sha coalesce.bin)
      res=$(fetch "$reqs")
      log "coalesce: $N replicas x 2 clients at once for a cold ${STREAM_MB} MiB object at $SLOW_RATE B/s: $(summary "$want" $((STREAM_MB << 20)) <<<"$res")"
      log "coalesce: origin asked $(asked coalesce.bin) times; streams between replicas $(( $(metric_all cachedaddy_replica_streams_total) - before_streams )) ($(per_replica cachedaddy_replica_streams_total)); fallbacks $(metric_all cachedaddy_replica_fallbacks_total)"
      check "$(holds [ "$(asked coalesce.bin)" = 1 ])" "coalesce: the origin was asked once"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = $((N * 2)) ])" "coalesce: every client whole and right"
      check "$(holds [ $(( $(metric_all cachedaddy_replica_streams_total) - before_streams )) = $((N - 1)) ])" "coalesce: each other replica streamed it from the holder once"
      ;;

    stream | baseline)
      if [ "$step" = baseline ]; then
        R_INTERNAL=0 start_all
        sfx=base-
      else
        sfx=""
      fi
      # The origin directly, for comparison.
      direct=$(fetch "direct 0 http://$CLIENT_ADDR:$ORIGIN_PORT/direct/slow/stream-${sfx}slow.bin")
      log "$step: the origin directly, slow: $(summary "$(origin_sha "stream-${sfx}slow.bin")" $((STREAM_MB << 20)) <<<"$direct")"
      direct=$(fetch "direct 0 http://$CLIENT_ADDR:$ORIGIN_PORT/direct/stream-${sfx}fast.bin")
      log "$step: the origin directly, fast: $(summary "$(origin_sha "stream-${sfx}fast.bin")" $((STREAM_MB << 20)) <<<"$direct") ($(awk '{ printf "%.0f MB/s", $3 / $5 / 1e6 }' <<<"$direct"))"
      for speed in slow fast; do
        path=origin/stream-${sfx}$speed.bin; [ "$speed" = slow ] && path=origin/slow/stream-${sfx}$speed.bin
        before=$(metric_all cachedaddy_replica_streams_total)
        holder_and_waiters 1 "$path" "stream-${sfx}$speed.bin" "$step-$speed"
        log "  streams $(( $(metric_all cachedaddy_replica_streams_total) - before )), fallbacks $(metric_all cachedaddy_replica_fallbacks_total), origin asked $(asked "stream-${sfx}$speed.bin")"
        check "$(holds [ "$(summary "$WANT" "$SIZE" <<<"$RESULT" | field whole)" = $(( (N - 1) * CLIENTS + 1 )) ])" "$step-$speed: every client whole and right"
        check "$(holds [ "$(asked "stream-${sfx}$speed.bin")" = 1 ])" "$step-$speed: the origin was asked once"
      done
      [ "$step" = baseline ] && start_all
      ;;

    many)
      before=$(metric_all cachedaddy_replica_streams_total); fb=$(metric_all cachedaddy_replica_fallbacks_total)
      reqs=""
      for k in $(seq 1 "$MANY"); do
        holder=$(( (k - 1) % N + 1 ))
        reqs+="m$k-h$holder 0 $(url "$holder" "origin/slow/many-$k.bin")"$'\n'
        for w in $(others "$holder"); do reqs+="m$k-r$w 1 $(url "$w" "origin/slow/many-$k.bin")"$'\n'; done
      done
      shas=$(on_client "$DIR" "$MANY" <<<'cd "$HOME/$1/www"; for k in $(seq 1 "$2"); do echo "m$k $(sha256sum "many-$k.bin" | cut -c1-64) $(stat -c %s "many-$k.bin")"; done')
      res=$(fetch "$reqs")
      printf '%s\n' "$res" >"$E2E_OUT/fetch-many.txt"
      verdict=$(awk 'NR == FNR { sha[$1] = $2; size[$1] = $3; next }
        { split($1, p, "-"); k = p[1]; n++
          if ($2 != 200) failed++; else if ($3 < size[k]) cut++; else if ($7 != sha[k]) wrong++; else whole++ }
        END { printf "%d requests: %d whole, %d cut, %d wrong, %d failed", n, whole, cut, wrong, failed }' <(echo "$shas") - <<<"$res")
      streams=$(( $(metric_all cachedaddy_replica_streams_total) - before )); fallbacks=$(( $(metric_all cachedaddy_replica_fallbacks_total) - fb ))
      asked_all=$(counts | jq '[to_entries[] | select(.key | test("many-")) | .value] | add // 0')
      log "many: $MANY objects (3 of 4 small, 1 of 4 128 MiB) each held by one replica and asked of the others a second later: $verdict"
      log "many: streams $streams (complete $(metric_all cachedaddy_replica_streams_total 'result="complete"'), cut $(metric_all cachedaddy_replica_streams_total 'result="cut"')), fallbacks $fallbacks ($(for i in $(seq 1 "$N"); do admin_get "$i" /metrics | grep '^cachedaddy_replica_fallbacks_total' | sed 's/.*reason="\([^"]*\)".* \([0-9]*\)$/\1=\2/'; done | sort | uniq -c | tr '\n' ' ')), origin asked $asked_all times"
      check "$(holds [ "$(count_of wrong <<<"$verdict")" = 0 ] && [ "$(count_of whole <<<"$verdict")" = $((MANY * N)) ])" "many: every body whole and right"
      check "$(holds [ "$asked_all" = "$MANY" ])" "many: the origin asked once per object"
      log "many: streams + fallbacks = $((streams + fallbacks)) for $((MANY * (N - 1))) waiting replica-objects (a small object can be committed before another replica asks: then it is a hit)"
      ;;

    fallback)
      # Each case: replica 1 holds a 64 MiB object from the slow origin; replica 2 is the
      # waiting one, configured or cut off as the case says; its clients must get it whole.
      fbcase() { # <n> <label> <reason>
        local n=$1 label=$2 reason=$3 want before_fb before_ref since res
        want=$(origin_sha "fallback-$n.bin")
        before_fb=$(metric 2 cachedaddy_replica_fallbacks_total "reason=\"$reason\"")
        before_ref=$(metric 1 cachedaddy_replica_refusals_total)
        since=$(host_now)
        res=$(fetch "h 0 $(url 1 "origin/slow/$RUN/fallback-$n.bin")
w1 1 $(url 2 "origin/slow/$RUN/fallback-$n.bin")
w2 1 $(url 2 "origin/slow/$RUN/fallback-$n.bin")")
        log "fallback $label: $(summary "$want" $((64 << 20)) <<<"$res")"
        log "  waiting clients: $(grep '^w' <<<"$res" | awk '{ printf "first byte %.1f s, total %.1f s; ", $4, $5 }')"
        log "  replica 2 fallbacks: $(admin_get 2 /metrics | grep '^cachedaddy_replica_fallbacks_total' | sed 's/.*reason="\([^"]*\)".* \([0-9]*\)$/\1=\2/' | tr '\n' ' '); replica 1 refusals: $(admin_get 1 /metrics | grep '^cachedaddy_replica_refusals_total' | sed 's/.*reason="\([^"]*\)".* \([0-9]*\)$/\1=\2/' | tr '\n' ' ')"
        log "  replica 2 said: $(journal 2 "$since" 'select(.level == "WARN" or .level == "ERROR" or (.fields.message | test("replica|stream|internal"; "i"))) | "\(.level) \(.fields.message) \(.fields.reason // .fields.error // "")"' | sort | uniq -c | head -5 | tr '\n' ' ')"
        log "  replica 1 said: $(journal 1 "$since" 'select(.level == "WARN" or .level == "ERROR") | "\(.level) \(.fields.message) \(.fields.reason // .fields.peer // "")"' | sort | uniq -c | head -5 | tr '\n' ' ')"
        check "$(holds [ "$(summary "$want" $((64 << 20)) <<<"$res" | field whole)" = 3 ])" "fallback $label: every client whole and right"
        [ "$reason" = - ] ||
          check "$(holds [ "$(metric 2 cachedaddy_replica_fallbacks_total "reason=\"$reason\"")" -gt "$before_fb" ])" "fallback $label: counted as reason $reason"
        check "$(holds [ "$(asked "$RUN/fallback-$n.bin")" = 1 ])" "fallback $label: the origin asked once"
        # The holder commits in about 64 MiB / the slow rate (2.7 s at 25 MB/s): a waiting client
        # should have its first byte soon after, whatever went wrong with the stream.
        check "$(holds awk -v bound="$FALLBACK_BOUND" '$1 ~ /^w/ && $4 > bound { bad = 1 } END { exit bad }' <<<"$res")" "fallback $label: the waiting clients' first byte within ${FALLBACK_BOUND} s"
        LAST_REFUSALS=$(( $(metric 1 cachedaddy_replica_refusals_total) - before_ref ))
      }
      # Control: the same with nothing wrong streams (and leaves replica 2 a pooled connection to 1).
      before=$(metric 2 cachedaddy_replica_streams_total)
      fbcase 5 "control (nothing wrong)" -
      check "$(holds [ "$(metric 2 cachedaddy_replica_streams_total)" -gt "$before" ])" "fallback control: replica 2 streamed"
      port1=$((IPORT + 1))
      on 1 "$port1" <<<'sudo nft add table inet rh_fallback; sudo nft add chain inet rh_fallback input "{ type filter hook input priority -10; }"; sudo nft add rule inet rh_fallback input tcp dport "$1" drop'
      fbcase 1 "dropped (the holder's internal port firewalled; replica 2 may hold a pooled connection to it)" unreachable
      # The same with no pooled connection: replica 2 restarted, so it must connect afresh,
      # which the internal client bounds at 2 s.
      start 2
      fbcase 6 "dropped, replica 2 just restarted (no pooled connection)" unreachable
      on 1 <<<'sudo nft delete table inet rh_fallback'
      on 1 "$port1" <<<'sudo nft add table inet rh_fallback; sudo nft add chain inet rh_fallback input "{ type filter hook input priority -10; }"; sudo nft add rule inet rh_fallback input tcp dport "$1" reject with tcp reset'
      fbcase 2 "rejected (nothing listening: connection refused)" unreachable
      on 1 <<<'sudo nft delete table inet rh_fallback'
      R_SECRET=internal.secret.wrong start 2
      fbcase 3 "a wrong secret" refused
      log "  replica 1 refused $LAST_REFUSALS requests"
      check "$(holds [ "$LAST_REFUSALS" -ge 1 ])" "fallback a wrong secret: the holder refused it (cachedaddy.replica.refusals)"
      if [ "$TLS" = 1 ]; then
        R_SERVER_NAME=wrong-name.replicas.test start 2
        fbcase 4 "a TLS name the holder's certificate lacks" unreachable
      fi
      start 2
      ;;

    kill)
      want=$(origin_sha kill.bin)
      since=$(host_now)
      reqs="holder 0 $(url 1 origin/slow/"$RUN"/kill.bin)"$'\n'
      for w in $(others 1); do reqs+="r$w 1 $(url "$w" origin/slow/"$RUN"/kill.bin)"$'\n'; done
      ( sleep 8; kill9 1 ) &
      res=$(fetch "$reqs")
      wait
      log "kill: replica 1 (the holder) killed 8 s into its fetch, 7 s into the others' streams: $(summary "$want" $((STREAM_MB << 20)) <<<"$res")"
      log "  $(awk '{ printf "%s %s bytes (curl exit %s); ", $1, $3, $6 }' <<<"$res")"
      log "  streams cut: $(per_replica cachedaddy_replica_streams_total 'result="cut"' 2>/dev/null)"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field wrong)" = 0 ])" "kill: no client got wrong bytes"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = 0 ])" "kill: every client's body was cut short (none whole)"
      reqs=""; for w in $(others 1); do reqs+="r$w 0 $(url "$w" origin/"$RUN"/kill.bin)"$'\n'; done
      res=$(fetch "$reqs")
      log "kill: retries on the others at once (the lease released or lapsed): $(summary "$want" $((STREAM_MB << 20)) <<<"$res")"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = $((N - 1)) ])" "kill: every retry whole and right"
      start 1
      ;;

    finish)
      # Replica 1 advertises the proxy, which paces its streams to a fifth of the origin's rate:
      # replica 1 has the whole object and commits long before the others have it.
      on 1 "$UNIT" "$PROXY_PORT" $((IPORT + 1)) $((SLOW_RATE / 5)) -1 <<'EOF'
sudo systemctl stop "$1-proxy" 2>/dev/null || true; sudo systemctl reset-failed "$1-proxy" 2>/dev/null || true
sudo systemd-run --quiet --unit="$1-proxy" -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:peer-proxy -- "$2" 127.0.0.1 "$3" "$4" "$5"
sleep 2
EOF
      # A replica with [internal.tls] streams only from https:// endpoints: every replica runs
      # without TLS for this step, so the others stream through the plain-HTTP proxy.
      for i in $(others 1); do R_TLS=0 start "$i"; done
      R_TLS=0 R_ADVERTISE="$(addr 1):$PROXY_PORT" start 1
      want=$(origin_sha finish.bin)
      before=$(metric_all cachedaddy_replica_streams_total 'result="complete"')
      reqs="holder 0 $(url 1 origin/slow/"$RUN"/finish.bin)"$'\n'
      for w in $(others 1); do reqs+="r$w 1 $(url "$w" origin/slow/"$RUN"/finish.bin)"$'\n'; done
      res=$(fetch "$reqs")
      log "finish: the holder's streams paced at $((SLOW_RATE / 5)) B/s: $(summary "$want" $((STREAM_MB << 20)) <<<"$res")"
      log "  $(awk '{ printf "%s total %.1f s; ", $1, $5 }' <<<"$res")"
      log "  streams complete $(( $(metric_all cachedaddy_replica_streams_total 'result="complete"') - before )); proxy: $(on 1 "$UNIT" <<<'journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value "$1-proxy")" -o cat --no-pager | grep -c "flipped False" || true') answers relayed whole"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = "$N" ])" "finish: every client whole after the holder committed mid-stream"
      check "$(holds [ "$(grep '^holder ' <<<"$res" | awk '{print int($5)}')" -lt "$(grep -v '^holder ' <<<"$res" | awk 'BEGIN { m = 1e9 } { if ($5 < m) m = $5 } END { print int(m) }')" ])" "finish: the holder's client finished before every waiting client"
      on 1 "$UNIT" <<<'sudo systemctl stop "$1-proxy"; sudo systemctl reset-failed "$1-proxy" 2>/dev/null || true'
      start_all
      ;;

    verify)
      # The proxy flips one byte 100 MiB into each stream: the waiting replicas must refuse it.
      on 1 "$UNIT" "$PROXY_PORT" $((IPORT + 1)) 0 $((100 << 20)) <<'EOF'
sudo systemctl stop "$1-proxy" 2>/dev/null || true; sudo systemctl reset-failed "$1-proxy" 2>/dev/null || true
sudo systemd-run --quiet --unit="$1-proxy" -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:peer-proxy -- "$2" 127.0.0.1 "$3" "$4" "$5"
sleep 2
EOF
      for i in $(others 1); do R_TLS=0 start "$i"; done
      R_TLS=0 R_ADVERTISE="$(addr 1):$PROXY_PORT" start 1
      want=$(origin_sha verify.bin)
      vf_before=$(per_replica cachedaddy_verification_failures_total)
      since=$(host_now)
      reqs="holder 0 $(url 1 origin/slow/"$RUN"/verify.bin)"$'\n'
      for w in $(others 1); do reqs+="r$w 1 $(url "$w" origin/slow/"$RUN"/verify.bin)"$'\n'; done
      res=$(fetch "$reqs")
      flipped=$(on 1 "$UNIT" <<<'journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value "$1-proxy")" -o cat --no-pager | grep -c "flipped True" || true')
      log "verify: one byte flipped in $flipped streams: $(summary "$want" $((STREAM_MB << 20)) <<<"$res")"
      log "  $(awk '{ printf "%s %s bytes (curl exit %s); ", $1, $3, $6 }' <<<"$res")"
      log "  verification failures before: $vf_before after: $(per_replica cachedaddy_verification_failures_total)"
      log "  the waiting replicas said: $(for w in $(others 1); do journal "$w" "$since" 'select(.level == "WARN" or .level == "ERROR") | .fields.message'; done | sort | uniq -c | head -5 | tr '\n' ' ')"
      check "$(holds [ "$flipped" -ge $((N - 1)) ])" "verify: the proxy flipped a byte in every stream"
      check "$(holds [ "$(grep -v '^holder ' <<<"$res" | summary "$want" $((STREAM_MB << 20)) | field whole)" = 0 ] && [ "$(grep -v '^holder ' <<<"$res" | summary "$want" $((STREAM_MB << 20)) | field wrong)" = 0 ])" "verify: no waiting client got the body whole, none got it wrong"
      check "$(holds [ "$(grep '^holder ' <<<"$res" | summary "$want" $((STREAM_MB << 20)) | field whole)" = 1 ])" "verify: the holder's own client got it whole"
      vf=0; for w in $(others 1); do vf=$((vf + $(metric "$w" cachedaddy_verification_failures_total))); done
      check "$(holds [ "$vf" -ge $((N - 1)) ])" "verify: each waiting replica counted a verification failure ($vf)"
      res=$(fetch "$(for w in $(others 1); do echo "r$w 0 $(url "$w" origin/slow/"$RUN"/verify.bin)"; done)")
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = $((N - 1)) ])" "verify: a retry on each is whole (the holder's commit)"
      on 1 "$UNIT" <<<'sudo systemctl stop "$1-proxy"; sudo systemctl reset-failed "$1-proxy" 2>/dev/null || true'
      start_all
      # An upstream naming a digest its body does not have (a Maven checksum field).
      vf_all=$(metric_all cachedaddy_verification_failures_total)
      # A release jar named as Maven lays it out (a hard link to the origin's file for this run's
      # version), under the group com.example.slow, so the origin trickles it and names a wrong digest.
      jar=baddigest-1.0-$RUN.jar
      on_client "$DIR" "$jar" <<<'cd "$HOME/$1/www" && ln -f baddigest.bin "$2"'
      path=maven/com/example/slow/baddigest/1.0-$RUN/$jar
      reqs="holder 0 $(url 1 "$path")"$'\n'
      for w in $(others 1); do reqs+="r$w 1 $(url "$w" "$path")"$'\n'; done
      res=$(fetch "$reqs")
      on_client "$DIR" "$jar" <<<'rm -f -- "$HOME/$1/www/$2"'
      log "  $(awk '{ printf "%s %s %s bytes (curl exit %s); ", $1, $2, $3, $6 }' <<<"$res")"
      want=$(origin_sha baddigest.bin)
      log "verify: an origin naming a wrong SHA-256: $(summary "$want" $((STREAM_MB << 20)) <<<"$res"); verification failures +$(( $(metric_all cachedaddy_verification_failures_total) - vf_all )); entries for it: $(psql_db "select count(*) from $SCHEMA.entries where key like '%baddigest%'")"
      check "$(holds [ "$(summary "$want" $((STREAM_MB << 20)) <<<"$res" | field whole)" = 0 ])" "verify: with a wrong upstream digest no client got the body whole"
      check "$(holds [ "$(psql_db "select count(*) from $SCHEMA.entries where key like '%baddigest%'")" = 0 ])" "verify: nothing committed"
      ;;

    evict)
      R_MAX_SIZE=$EVICT_BUDGET start 1
      n=$(( (N - 1) * 2 ))
      reqs=""; for k in $(seq 1 "$n"); do w=$(( (k - 1) % (N - 1) + 2 )); reqs+="warm$k 0 $(url "$w" "origin/read-$k.bin")"$'\n'; done
      fetch "$reqs" >/dev/null
      log "evict: $n files of $EVICT_MB MiB warm through replicas 2 to $N; $(s3_keys | wc -l) objects in the bucket"
      deleted_before=$(metric 1 cachedaddy_orphans_deleted_total)
      reqs=""; for k in $(seq 1 "$n"); do w=$(( (k - 1) % (N - 1) + 2 )); reqs+="read$k-r$w 0 $(url "$w" "origin/read-$k.bin") $READ_RATE"$'\n'; done
      shas=$(on_client "$DIR" "$n" <<<'cd "$HOME/$1/www"; for k in $(seq 1 "$2"); do echo "read$k $(sha256sum "read-$k.bin" | cut -c1-64)"; done')
      fetch "$reqs" >"$E2E_OUT/evict-reads.txt" &
      reader=$!
      started=$(date +%s)
      for k in $(seq 1 "$n"); do fetch "push$k 0 $(url 1 "origin/push-$k.bin")" >/dev/null; done
      log "evict: pushed $n more files through replica 1 (budget $EVICT_BUDGET) in $(( $(date +%s) - started )) s"
      while kill -0 "$reader" 2>/dev/null; do
        log "  t+$(( $(date +%s) - started ))s: read leases $(psql_db "select count(*) from $SCHEMA.leases where cache = '' and key like 'read/%' and expires_at > clock_timestamp()"), orphans $(psql_db "select count(*) from $SCHEMA.blobs where orphaned_at is not null"), deleted $(( $(metric 1 cachedaddy_orphans_deleted_total) - deleted_before )), objects $(s3_keys | wc -l)"
        sleep 10
      done
      wait "$reader"
      verdict=$(awk 'NR == FNR { sha[$1] = $2; next } { split($1, p, "-"); n++; if ($2 == 200 && $3 == '$((EVICT_MB << 20))' && $7 == sha[p[1]]) ok++ } END { printf "%d of %d whole and right", ok, n }' <(echo "$shas") "$E2E_OUT/evict-reads.txt")
      log "evict: slow reads on replicas 2 to $N: $verdict; replica 1 evicted $(metric 1 cachedaddy_evictions_total)"
      check "$(holds [ "$verdict" = "$n of $n whole and right" ])" "evict: every slow read whole and right while replica 1 evicted"
      check "$(holds [ "$(metric 1 cachedaddy_evictions_total)" -gt 0 ])" "evict: replica 1 evicted while they read"
      for _ in $(seq 1 30); do [ "$(psql_db "select count(*) from $SCHEMA.blobs where orphaned_at is not null")" = 0 ] && break; sleep 2; done
      log "evict: after the reads: orphans $(psql_db "select count(*) from $SCHEMA.blobs where orphaned_at is not null"), deleted $(( $(metric 1 cachedaddy_orphans_deleted_total) - deleted_before )), objects $(s3_keys | wc -l)"
      start 1
      ;;

    chaos)
      for i in $(seq 1 "$N"); do R_MAX_SIZE=$CHAOS_BUDGET start "$i"; done
      urls=$(for i in $(seq 1 "$N"); do url "$i" origin/; done | tr '\n' ' ')
      # The traffic on the client: workers each asking a random file of a random replica, every
      # answer judged against the file; a request that is not whole is retried on another
      # replica until whole (up to 10 times, a second apart), each retry recorded.
      on_client "$DIR" "$CHAOS_SECONDS" "$CHAOS_FILES" "$CHAOS_WORKERS" "$urls" <<'EOF'
set -u
base=$HOME/$1; secs=$2 files=$3 workers=$4; read -r -a urls <<<"$5"
cd "$base"; rm -f chaos-*.log
(cd www; for k in $(seq 1 "$files"); do echo "chaos-$k.bin $(sha256sum "chaos-$k.bin" | cut -c1-64) $(stat -c %s "chaos-$k.bin")"; done) > chaos.want
worker() {
  local w=$1 end=$(( $(date +%s) + secs )) k r p url line sha size try
  while [ "$(date +%s)" -lt "$end" ]; do
    k=$(( RANDOM % files + 1 )); read -r _ sha size < <(sed -n "${k}p" chaos.want)
    for try in $(seq 0 10); do
      r=$(( RANDOM % ${#urls[@]} )); p=chaos-$k.bin; [ "$size" -ge 8000000 ] && p=slow/chaos-$k.bin
      url=${urls[$r]}$p
      line=$( { curl -sS --max-time 300 -w '%{stderr}%{http_code} %{size_download}' "$url" 2>"w$w.err" | sha256sum | cut -c1-64; echo "${PIPESTATUS[0]}"; } | tr '\n' ' ')
      got_sha=${line%% *}; rc=${line#* }; rc=${rc% }
      read -r code got < <(tail -c 100 "w$w.err" | grep -oE '[0-9]{3} [0-9]+$' || echo "000 0")
      if [ "$code" = 200 ] && [ "$got" = "$size" ] && [ "$got_sha" = "$sha" ]; then v=whole
      elif [ "$code" = 200 ] && [ "$got" = "$size" ]; then v=WRONG
      elif [ "$code" = 200 ]; then v=cut
      else v=failed; fi
      echo "$(date +%s) $w $k $((r + 1)) $try $code $got $size $rc $v" >> "chaos-$w.log"
      [ "$v" = whole ] && break
      [ "$v" = WRONG ] && break
      sleep 1
    done
  done
}
for w in $(seq 1 "$workers"); do worker "$w" > /dev/null 2>&1 < /dev/null & done
echo $! > chaos.pid
EOF
      started=$(date +%s); kills=""; nk=0
      while [ $(( $(date +%s) - started )) -lt "$CHAOS_SECONDS" ]; do
        sleep $(( 10 + RANDOM % 15 ))
        # A holder (a replica named by a live fetch lease) when there is one, else any replica.
        owner=$(psql_db "select owner from $SCHEMA.leases where cache <> '' and expires_at > clock_timestamp() order by random() limit 1" 2>/dev/null || true)
        victim=""
        if [ -n "$owner" ]; then
          for i in $(seq 1 "$N"); do case $owner in *":$((IPORT + i))"*) victim=$i ;; esac; done
        fi
        kind=holder; [ -n "$victim" ] || { victim=$(( RANDOM % N + 1 )); kind=random; }
        kill9 "$victim"; nk=$((nk + 1)); kills+="r$victim($kind,t+$(( $(date +%s) - started ))s) "
        sleep $(( 2 + RANDOM % 6 ))
        R_MAX_SIZE=$CHAOS_BUDGET start "$victim"
      done
      # The traffic ends by itself; wait for its last requests.
      for _ in $(seq 1 120); do on_client "$DIR" <<<'pgrep -f "chaos.want" >/dev/null || pgrep -u "$(id -un)" -f "max-time 300" >/dev/null' || break; sleep 5; done
      log "chaos: $nk kills over $CHAOS_SECONDS s: $kills"
      on_client "$DIR" <<<'cat "$HOME/$1"/chaos-*.log' >"$E2E_OUT/chaos.log"
      summary_line=$(awk '{ v[$10]++; if ($5 > 0) retries++; if ($5 > 0 && $10 == "whole") rwhole++ }
        END { printf "%d requests: %d whole, %d cut, %d failed, %d WRONG; %d retries, %d of them whole", NR, v["whole"], v["cut"], v["failed"], v["WRONG"], retries, rwhole }' "$E2E_OUT/chaos.log")
      log "chaos: $summary_line"
      # Every request that was not whole: was it whole in the end (its last try)?
      unresolved=$(awk '{ key = $2 " " $3 " " $1 - $5 } $5 == 0 { first[$2 " " $3 " " NR] = 1 } { print }' "$E2E_OUT/chaos.log" |
        awk '{ if ($5 == 0) { if (open) bad++; open = ($10 != "whole") } else if ($10 == "whole") open = 0 } END { print bad + open }')
      log "chaos: results by replica: $(awk '{ c["r" $4 " " $10]++ } END { for (k in c) print k, c[k] }' "$E2E_OUT/chaos.log" | sort | awk '$1 != r { if (r) printf "; "; printf "%s:", $1; r = $1 } { printf " %s %s", $2, $3 }')"
      log "chaos: streams $(metric_all cachedaddy_replica_streams_total) (cut $(metric_all cachedaddy_replica_streams_total 'result="cut"')), fallbacks $(metric_all cachedaddy_replica_fallbacks_total), evictions $(metric_all cachedaddy_evictions_total), verification failures $(metric_all cachedaddy_verification_failures_total)"
      check "$(holds [ "$(grep -c ' WRONG$' "$E2E_OUT/chaos.log" || true)" = 0 ])" "chaos: no wrong body"
      check "$(holds [ "$(awk '$5 == 10 && $10 != "whole"' "$E2E_OUT/chaos.log" | wc -l)" = 0 ])" "chaos: every request whole within 10 retries"
      log "chaos: requests that never got whole: $unresolved (per worker sequence)"
      for i in $(seq 1 "$N"); do start "$i"; done
      ;;

    rotate)
      # Traffic during the rotation: a new 8 MiB object every 2 s, held by one replica and asked
      # of two others; a replica being restarted is out of the rotation (as a load balancer
      # draining it would have it).
      want_list=$(on_client "$DIR" <<<'cd "$HOME/$1/www"; for k in $(seq 1 64); do echo "rotate-$k $(sha256sum "rotate-$k.bin" | cut -c1-64)"; done')
      # A replica's counters start again at each restart: each is read just before it, and summed.
      ref_acc=$((-$(metric_all cachedaddy_replica_refusals_total))); fb_acc=$((-$(metric_all cachedaddy_replica_fallbacks_total)))
      st_acc=$((-$(metric_all cachedaddy_replica_streams_total)))
      so_far() { # <metric>: since the step began, the restarted replicas' counts included
        local acc=$ref_acc
        case $1 in *fallbacks*) acc=$fb_acc ;; *streams*) acc=$st_acc ;; esac
        echo $((acc + $(metric_all "$1")))
      }
      echo "" >"$E2E_OUT/rotate-out.txt"
      k=0; out_now=""
      traffic() { # <k>: the object
        local k=$1 live=() i h res
        for i in $(seq 1 "$N"); do [ "$i" = "$out_now" ] || live+=("$i"); done
        [ "$k" -le 64 ] || return 0
        h=${live[$(( k % ${#live[@]} ))]}
        res=$(fetch "h$h 0 $(url "$h" "origin/slow/$RUN/rotate-$k.bin")
w${live[$(( (k + 1) % ${#live[@]} ))]} 0.1 $(url "${live[$(( (k + 1) % ${#live[@]} ))]}" "origin/slow/$RUN/rotate-$k.bin")
w${live[$(( (k + 2) % ${#live[@]} ))]} 0.1 $(url "${live[$(( (k + 2) % ${#live[@]} ))]}" "origin/slow/$RUN/rotate-$k.bin")")
        printf '%s\n' "$res" | sed "s/^/rotate-$k /" >>"$E2E_OUT/rotate-out.txt"
      }
      phase() { # <label> <secret> <rotating>
        local i
        for i in $(seq 1 "$N"); do
          out_now=$i
          k=$((k + 1)); traffic "$k" &
          ref_acc=$((ref_acc + $(metric "$i" cachedaddy_replica_refusals_total)))
          fb_acc=$((fb_acc + $(metric "$i" cachedaddy_replica_fallbacks_total)))
          st_acc=$((st_acc + $(metric "$i" cachedaddy_replica_streams_total)))
          R_SECRET=$2 R_ROTATING=$3 start "$i"
          wait
          out_now=""
          k=$((k + 1)); traffic "$k"
        done
        log "rotate: $1 done: so far refusals $(so_far cachedaddy_replica_refusals_total), fallbacks $(so_far cachedaddy_replica_fallbacks_total), streams $(so_far cachedaddy_replica_streams_total)"
      }
      phase "1/3 the new secret accepted everywhere (secret old, rotating new)" internal.secret internal.secret.next
      phase "2/3 swapped (secret new, rotating old)" internal.secret.next internal.secret
      phase "3/3 the old secret removed (secret new)" internal.secret.next ""
      verdict=$(awk 'NR == FNR { sha[$1] = $2; next } NF >= 8 { n++; if ($3 == 200 && $8 == sha[$1]) ok++; else bad++ } END { printf "%d requests: %d whole, %d not", n, ok, bad }' <(echo "$want_list") "$E2E_OUT/rotate-out.txt")
      log "rotate: $verdict; streams $(so_far cachedaddy_replica_streams_total), refusals $(so_far cachedaddy_replica_refusals_total), fallbacks $(so_far cachedaddy_replica_fallbacks_total)"
      check "$(holds [ "$(count_of not <<<"$verdict")" = 0 ])" "rotate: every client whole through the three rolling restarts"
      check "$(holds [ "$(so_far cachedaddy_replica_refusals_total)" = 0 ])" "rotate: no replica refused another"
      check "$(holds [ "$(so_far cachedaddy_replica_streams_total)" -gt 0 ])" "rotate: replicas streamed to each other through the rotation"
      # Back to the first secret for the steps after.
      start_all
      ;;

    budgets)
      on_client "$FAKE_PORT" "$CLIENT_ADDR" <<<'curl -fsS "http://$2:$1/_reset" >/dev/null'
      reqs=""; for k in $(seq 1 $((SMALL * 3))); do i=$(( (k - 1) % N + 1 )); reqs+="b$k 0 $(url "$i" "fake/small/plain/0/0/$RUN-$k")"$'\n'; done
      res=$(fetch "$reqs")
      fetched=$(on_client "$FAKE_PORT" "$CLIENT_ADDR" <<<'curl -fsS "http://$2:$1/_counts"' | jq '[to_entries[] | select(.key | startswith("/small/")) | .value] | add // 0')
      log "budgets: $((SMALL * 3)) misses over $N replicas at once against a budget of $SMALL an hour: upstream asked $fetched times; answers $(awk '{ print $2 }' <<<"$res" | sort | uniq -c | tr '\n' ' ')"
      check "$(holds [ "$fetched" = "$SMALL" ])" "budgets: $N replicas fetched exactly the budget between them"
      check "$(holds [ "$(awk '$2 == 200' <<<"$res" | wc -l)" = "$SMALL" ])" "budgets: the budget's worth answered 200, the rest not"
      ;;

    purge)
      want=$(origin_sha purge.bin)
      fetch "$(for i in $(seq 1 "$N"); do echo "r$i 0 $(url "$i" origin/purge.bin)"; done)" >/dev/null
      fetch "$(for i in $(seq 1 "$N"); do echo "r$i 0 $(url "$i" origin/purge.bin)"; done)" >/dev/null
      key=$(journal 1 "@0" 'select(.target == "cachedaddy::access" and (.fields.path | endswith("purge.bin"))) | .fields.key' | tail -1 | jq -r .)
      old=$(psql_db "select fetched_at from $SCHEMA.entries where cache = 'origin' and key = '$key'")
      t0=$(date +%s%3N)
      reply=$(on 1 "$CONF" $((ADMIN + 1)) "$(jq -rn --arg k "$key" '$k | @uri')" <<<'curl -sS -X POST -H @"$1/admin.header" "http://127.0.0.1:$2/purge?cache=origin&prefix=$3"')
      log "purge: replica 1 purged $key: $reply"
      # Ask every other replica each half second until each served a copy fetched after the purge.
      declare -A seen=()
      for _ in $(seq 1 180); do
        for i in $(others 1); do
          [ -n "${seen[$i]:-}" ] && continue
          fetch "r$i 0 $(url "$i" origin/purge.bin)" >/dev/null
          fa=$(journal "$i" "@$((t0 / 1000 - 1))" 'select(.target == "cachedaddy::access" and (.fields.path | endswith("purge.bin"))) | (.fields.fetched_at_ms // (if .fields.result == "miss" then 9999999999999 else empty end))' | tail -1)
          [ -n "$fa" ] && [ "$fa" -gt "$t0" ] && seen[$i]=$(( $(date +%s%3N) - t0 ))
        done
        [ "${#seen[@]}" = $((N - 1)) ] && break
        sleep 0.5
      done
      log "purge: ms after the purge until each replica served a fresh copy: $(for i in $(others 1); do printf 'r%s=%s ' "$i" "${seen[$i]:-never}"; done) (bound: a quarter of the orphan grace $GRACE, at most a minute; old fetched_at $old ns)"
      worst=$(for i in $(others 1); do echo "${seen[$i]:-999999}"; done | sort -n | tail -1)
      check "$(holds [ "$worst" -le $(( ${GRACE%s} * 1000 / 4 + 3000 )) ])" "purge: every replica stopped serving the purged copy within the hot index's bound (worst ${worst} ms)"
      check "$(holds [ "$(asked purge.bin)" -le 2 ])" "purge: the origin asked at most once more ($(asked purge.bin) in all)"
      ;;

    outage)
      [ -n "$BACKENDS" ] || { log "outage: no E2E_BACKENDS: skipped"; continue; }
      fetch "$(for i in $(seq 1 "$N"); do echo "r$i 0 $(url "$i" origin/outage-warm.bin)"; done)" >/dev/null
      cold=0
      for svc in "$PG_UNIT" "$S3_UNIT"; do
        since=$(host_now)
        outage_out=$E2E_OUT/outage-$svc.txt; : >"$outage_out"
        ssh -o BatchMode=yes "$BACKENDS" "sudo systemctl stop $(printf %q "$svc")"
        t0=$(date +%s); stopped=1
        # Every second: a warm file and a cold one through every replica, and each replica's readyz.
        while :; do
          now=$(( $(date +%s) - t0 ))
          if [ "$stopped" = 1 ] && [ "$now" -ge "$OUTAGE" ]; then
            ssh -o BatchMode=yes "$BACKENDS" "sudo systemctl start $(printf %q "$svc")"; stopped=0; log "outage $svc: started again at t+${now}s"
          fi
          [ "$now" -ge $((OUTAGE * 3)) ] && break
          reqs=""
          for i in $(seq 1 "$N"); do cold=$((cold + 1)); reqs+="t$now-r$i-warm 0 $(url "$i" origin/outage-warm.bin)"$'\n'"t$now-r$i-cold 0 $(url "$i" "origin/outage-cold-$(( (cold - 1) % 200 + 1 )).bin")"$'\n'; done
          fetch "$reqs" | awk '{ print $1, $2, $3 }' >>"$outage_out"
          ready=$(for i in $(seq 1 "$N"); do on "$i" "$CONF" $((ADMIN + i)) <<<'curl -s -o /dev/null -w "%{http_code}" -H @"$1/admin.header" "http://127.0.0.1:$2/readyz"'; printf ' '; done)
          echo "t$now readyz $ready" >>"$outage_out"
          sleep 1
        done
        log "outage $svc: per phase (down: t < ${OUTAGE}s; after: t >= ${OUTAGE}s), answers by kind:"
        log "$(awk -v o="$OUTAGE" '$2 == "readyz" { next } { t = substr($1, 2) + 0; split($1, p, "-"); phase = (t < o) ? "down" : ((t < o + 10) ? "start+10s" : "recovered"); c[phase " " p[3] " " $2]++ } END { for (k in c) print "  " k ": " c[k] }' "$outage_out" | sort)"
        log "  readyz: $(awk '$2 == "readyz" { $2 = ""; print }' "$outage_out" | uniq -c -f1 | tr '\n' ';')"
        log "  the replicas said: $(for i in $(seq 1 "$N"); do journal "$i" "$since" 'select(.level == "WARN" or .level == "ERROR") | .fields.message'; done | cut -c1-120 | sort | uniq -c | sort -rn | head -8 | tr '\n' ' ')"
        bad_after=$(awk -v o="$OUTAGE" '$2 != "readyz" { t = substr($1, 2) + 0; if (t >= o + 15 && $2 != 200) n++ } END { print n + 0 }' "$outage_out")
        check "$(holds [ "$bad_after" = 0 ])" "outage $svc: every request answered 200 from 15 s after the service came back, no replica restarted"
        # Readiness drops while a storage backend is unreachable (R40), from 5 s into the outage
        # until it is back, and is up again once the requests are.
        unready=$(awk -v o="$OUTAGE" '$2 == "readyz" { t = substr($1, 2) + 0; if (t >= 5 && t < o) { n++; for (i = 3; i <= NF; i++) if ($i == 200) up++ } } END { print up + 0 }' "$outage_out")
        ready_after=$(awk -v o="$OUTAGE" '$2 == "readyz" { t = substr($1, 2) + 0; if (t >= o + 15) for (i = 3; i <= NF; i++) if ($i != 200) n++ } END { print n + 0 }' "$outage_out")
        check "$(holds [ "$unready" = 0 ])" "outage $svc: every replica not ready while it was down ($unready ready answers from t+5s)"
        check "$(holds [ "$ready_after" = 0 ])" "outage $svc: every replica ready again from 15 s after it came back"
        sleep 5
      done
      log "outage: metadata outages counted: $(per_replica cachedaddy_metadata_outages_total)"
      ;;

    audit)
      sleep "${GRACE%s}"; sleep 10
      keys=$(s3_keys | sed 's#.*/##' | sort)
      rows=$(psql_db "select encode(digest, 'hex') from $SCHEMA.blobs" | sort)
      entries=$(psql_db "select distinct encode(digest, 'hex') from $SCHEMA.entries" | sort)
      orphan_rows=$(psql_db "select count(*) from $SCHEMA.blobs where orphaned_at is not null")
      strays=$(comm -23 <(echo "$keys") <(echo "$rows") | grep -c . || true)
      missing=$(comm -13 <(echo "$keys") <(echo "$rows") | grep -c . || true)
      missing_entries=$(comm -13 <(echo "$keys") <(echo "$entries") | grep -c . || true)
      log "audit: $(grep -c . <<<"$keys") objects, $(grep -c . <<<"$rows") blob records ($orphan_rows orphaned), $(grep -c . <<<"$entries") digests entries refer to; objects without a record $strays; records without their object $missing (of them referred to by an entry $missing_entries); multipart uploads $(uploads)"
      check "$(holds [ "$missing_entries" = 0 ])" "audit: every entry's object is in the bucket"
      check "$(holds [ "$strays" = 0 ])" "audit: no object without a record (past the grace)"
      check "$(holds [ "$(uploads)" = 0 ])" "audit: no multipart upload left"
      log "audit: PostgreSQL connections by client address: $(psql_db "select coalesce(host(client_addr), 'local') || '=' || count(*) from pg_stat_activity where datname = current_database() group by coalesce(host(client_addr), 'local') order by 1" | tr '\n' ' ')"
      log "audit: leases left: $(psql_db "select count(*) from $SCHEMA.leases where expires_at > clock_timestamp()") live, $(psql_db "select count(*) from $SCHEMA.leases") rows"
      ;;

    clean)
      for i in $(seq 1 "$N"); do on "$i" "$(unit "$i")" <<<'sudo systemctl stop "$1" 2>/dev/null || true; sudo systemctl reset-failed "$1" 2>/dev/null || true'; done
      psql_db "drop schema if exists $SCHEMA cascade" >/dev/null
      empty_prefix
      check "$(holds [ -z "$(s3_keys)" ])" "clean: the key prefix is empty"
      for h in "${H[@]}"; do
        remote "$h" "$DATA" "$CONF" "$UNIT" <<'EOF'
sudo systemctl stop "$3-proxy" 2>/dev/null || true; sudo systemctl reset-failed "$3-proxy" 2>/dev/null || true
sudo nft delete table inet rh_fallback 2>/dev/null || true
for dir in "$1" "$2"; do if sudo test -d "$dir"; then sudo rm -r --one-file-system -- "$dir"; fi; done
true
EOF
      done
      on_client "$UNIT" "$DIR" <<'EOF'
for u in "$1-origin" "$1-fake"; do sudo systemctl stop "$u" 2>/dev/null || true; sudo systemctl reset-failed "$u" 2>/dev/null || true; done
if [ -d "$HOME/$2" ]; then rm -r --one-file-system -- "$HOME/$2"; fi
true
EOF
      log "clean: done"
      ;;

    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
