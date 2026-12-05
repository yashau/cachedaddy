#!/usr/bin/env bash
# The stats history (/stats on the admin listener) with real clients: npm and pip through their
# own caches on one unit, the history's totals checked against /metrics, the access lines and the
# clients' own counts, then across a restart, a kill and bucket ends.
#   setup     installs the binary as unit E2E_STATS_UNIT with its own user, configuration (an npm
#             cache at /npm and a PyPI cache at /pypi; [stats] with a short interval and bucket,
#             the client's address as the named client `client`) and data directory; plain HTTP
#             on E2E_STATS_PORT; starts it on an empty store.
#   traffic   `npm install` of E2E_STATS_NPM and `pip download` of E2E_STATS_PIP through the
#             caches, cold then warm, each into empty client caches; prints what each client
#             fetched.
#   totals    once flushed: /stats per cache against /metrics (requests, hits, misses, coalesced,
#             bytes served and fetched upstream), against the access lines (requests by result),
#             and the groups /stats/top lists against the packages the clients fetched; the named
#             client's totals against the cache's.
#   restart   SIGTERM and start: the history is unchanged (the last counts flushed at shutdown).
#   kill9     traffic, a wait past the flush interval, SIGKILL and start: nothing flushed is lost.
#   rollover  traffic in one bucket and in the next: the series has a point for each with their
#             counts, and the day sums them.
#   storage   what /stats and /stats/top say the caches and groups hold, against the bytes on
#             disk: the unit stopped, its metadata exported (`cachedaddy meta export`), each
#             group's distinct blobs and each cache's measured in the blob directory; the
#             upstream bytes per group add up to the cache's.
#   dump      a dump v2 round trip: the unit stopped, its store exported, imported into a new
#             store and exported again (the same bytes, stats rows included); started on the
#             new store, /stats and /stats/top answer as before.
#   adminauth with E2E_STATS_ADMIN_TOKEN (setup then puts `[admin] auth` on the unit, a static
#             scheme whose principal `prometheus` has that token): the probes answer without
#             credentials, /metrics and /stats refuse none or a wrong one (401 with a Basic
#             challenge) and take the token as Bearer and as Basic.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; npm, pip and curl on the client. Usage: stats.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_STATS_UNIT:-cachedaddy-stats}
E2E_ADMIN=${E2E_STATS_ADMIN:-127.0.0.1:28266}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_STATS_PORT:-18266}
HOST=${E2E_STATS_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
# The client's address as the server sees it, the named client `client`.
CLIENT_ADDR=${E2E_STATS_CLIENT_ADDR:-${E2E_CLIENT#*@}}
DIR=${E2E_STATS_CLIENT_DIR:-e2e-stats} # on the client, under its home
NPM_PACKAGES=${E2E_STATS_NPM:-express@4.21.2 lodash@4.17.21}
PIP_PACKAGES=${E2E_STATS_PIP:-requests==2.32.3}
# A short flush interval and bucket, so a test sees flushes and bucket ends within minutes.
INTERVAL=${E2E_STATS_INTERVAL:-5}
BUCKET=${E2E_STATS_BUCKET:-1m}
DATA=/var/lib/$E2E_UNIT
# The admin listener's token, if it needs one (R43): `[admin] auth` with a static principal.
TOKEN=${E2E_STATS_ADMIN_TOKEN:-}

# The curl options that authenticate to the admin listener, quoted for the remote shell.
admin_auth() {
  if [ -n "$TOKEN" ]; then printf -- '-H %q' "Authorization: Bearer $TOKEN"; fi
}

stats() { # <path and query>: the admin listener's answer, from the server
  # Quoted for the remote shell, which would take each `&` of the query for its own.
  ssh -o BatchMode=yes "$E2E_SERVER" "curl -fsS $(admin_auth) $(printf %q "http://$E2E_ADMIN$1")"
}

# lib.sh's, with the token.
metrics() { stats /metrics; }

flushed() { sleep $((INTERVAL + 2)); }

fresh_store() {
  on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl stop "$unit"
for path in "$data/blobs" "$data/spool" "$data/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
EOF
  wait_ready
}

# The access lines of the unit's current run, as JSON objects (their `fields`), one per line.
access_lines() {
  on_server "$E2E_UNIT" <<'EOF'
id=$(systemctl show -p InvocationID --value "$1")
journalctl _SYSTEMD_INVOCATION_ID="$id" -o cat --no-pager | grep '^{' |
  jq -c 'select(.target? == "cachedaddy::access") | .fields' || true
EOF
}

# One client run: `npm` or `pip`, into empty client caches. Prints what the client fetched.
client_run() { # <npm|pip> <run name>
  on_client "$DIR" "$1" "$2" "$BASE" "$HOST" "$NPM_PACKAGES" "$PIP_PACKAGES" <<'EOF'
set -euo pipefail
base=$HOME/$1 tool=$2 run=$3 cache=$4 host=$5 npm_packages=$6 pip_packages=$7
mkdir -p "$base" && cd "$base"
work=$base/$tool-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work/project" "$work/cache" "$work/files"
case $tool in
npm)
  cd "$work/project"
  printf '{"name":"e2e-stats","version":"0.0.0","private":true}\n' >package.json
  # shellcheck disable=SC2086 # one argument per package
  npm install --no-audit --no-fund --loglevel=error --cache "$work/cache" \
    --registry "$cache/npm/" $npm_packages >"$work/log" 2>&1 || { tail "$work/log"; exit 1; }
  # Every package installed, once each: what npm fetched a tarball of.
  jq -r '.packages | to_entries[] | select(.key != "") | .key | sub(".*node_modules/"; "")' \
    package-lock.json | sort -u >"$base/$tool-$run.packages"
  ;;
pip)
  # shellcheck disable=SC2086 # one argument per requirement
  pip download --no-cache-dir --quiet -d "$work/files" --index-url "$cache/pypi/simple/" \
    --trusted-host "$host" $pip_packages >"$work/log" 2>&1 || { tail "$work/log"; exit 1; }
  # Each file's project, as PyPI normalises names (PEP 503).
  for file in "$work/files"/*; do
    basename "$file" | sed -E 's/-[0-9].*//' | tr 'A-Z_.' 'a-z--'
  done | sort -u >"$base/$tool-$run.packages"
  ;;
esac
echo "  $tool $run: $(wc -l <"$base/$tool-$run.packages") packages"
EOF
}

# The packages every client run fetched, one per line: `npm lodash`, `pip requests`.
client_packages() {
  on_client "$DIR" <<'EOF'
cd "$HOME/$1" && for f in npm-*.packages pip-*.packages; do
  [ -e "$f" ] && sed "s/^/${f%%-*} /" "$f"
done | sort -u
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$CLIENT_ADDR" "$INTERVAL" "$BUCKET" "$TOKEN" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 client=$6 interval=$7 bucket=$8 token=$9
admin_auth=
if [ -n "$token" ]; then
  admin_auth=$(printf 'auth = ["ops"]\n\n[[auth]]\nname = "ops"\ntype = "static"\n\n[[auth.principals]]\nname = "prometheus"\ntoken = "%s"' "$token")
fi
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"
$admin_auth

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

[stats]
interval = "${interval}s"
bucket = "$bucket"
clients = { client = ["$client/32"] }

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$user" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo -u "$user" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy stats end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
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
    fresh_store
    check $? "stats: $E2E_UNIT serves on $BASE"
    ;;

  traffic)
    ok=0
    for run in cold warm; do
      client_run npm "$run" || ok=1
      client_run pip "$run" || ok=1
    done
    check "$ok" "stats: npm and pip through the caches, cold then warm"
    ;;

  totals)
    flushed
    summary=$(stats /stats)
    m=$(metrics)
    lines=$(access_lines)
    ok=0
    for cache in npm pypi; do
      s=$(jq -c --arg c "$cache" '.caches[] | select(.cache == $c) | .["24h"]' <<<"$summary")
      echo "  /stats $cache 24h: $s"
      for pair in requests:http_server_request_duration_seconds_count hits:cachedaddy_hits_total \
        misses:cachedaddy_misses_total coalesced:cachedaddy_coalesced_total \
        bytes_served:cachedaddy_bytes_served_bytes_total \
        upstream_bytes:cachedaddy_upstream_bytes_bytes_total; do
        field=${pair%%:*} name=${pair#*:}
        ours=$(jq -r ".$field" <<<"$s")
        theirs=$(metric_sum "$name" "cache=\"$cache\"" <<<"$m")
        if [ "$ours" = "$theirs" ]; then
          echo "    $field $ours = /metrics $name"
        else
          echo "    $field $ours != /metrics $name $theirs"; ok=1
        fi
      done
      logged=$(jq -c --arg c "$cache" 'select(.cache == $c)' <<<"$lines")
      for pair in hit:hits miss:misses revalidated:revalidated coalesced:coalesced; do
        result=${pair%%:*} field=${pair#*:}
        ours=$(jq -r ".$field" <<<"$s")
        theirs=$(jq -r --arg r "$result" 'select(.result == $r) | .result' <<<"$logged" | grep -c .)
        if [ "$ours" = "$theirs" ]; then
          echo "    $result: $ours = access lines"
        else
          echo "    $result: $ours != access lines $theirs"; ok=1
        fi
      done
      total=$(grep -c . <<<"$logged")
      ours=$(jq -r '.requests' <<<"$s")
      if [ "$ours" = "$total" ]; then
        echo "    requests $ours = access lines"
      else
        echo "    requests $ours != access lines $total"; ok=1
      fi
    done
    check "$ok" "stats: /stats totals equal /metrics and the access lines"

    ok=0
    for pair in npm:npm pip:pypi; do
      tool=${pair%%:*} cache=${pair#*:}
      fetched=$(client_packages | awk -v t="$tool" '$1 == t { print $2 }' | sort -u)
      listed=$(stats "/stats/top?by=group&cache=$cache&limit=1000" | jq -r '.items[].name')
      # PyPI's projects compare normalised (PEP 503); npm's names exactly.
      if [ "$tool" = pip ]; then listed=$(tr 'A-Z_.' 'a-z--' <<<"$listed"); fi
      listed=$(sort -u <<<"$listed")
      missing=$(comm -23 <(echo "$fetched") <(echo "$listed"))
      echo "  $tool fetched $(grep -c . <<<"$fetched") packages; /stats/top lists $(grep -c . <<<"$listed") groups of $cache"
      if [ -n "$missing" ]; then echo "    not listed: $missing"; ok=1; fi
      stats "/stats/top?by=group&cache=$cache&limit=3" |
        jq -r '.items[] | "    top: \({name, requests, hits, misses} | tojson)"'
    done
    check "$ok" "stats: every package the clients fetched is a group in /stats/top"

    client=$(stats "/stats/top?by=client" | jq -c '[.items[] | {cache, name, requests}]')
    echo "  named clients: $client"
    for cache in npm pypi; do
      a=$(jq -r --arg c "$cache" '.[] | select(.cache == $c and .name == "client") | .requests' <<<"$client")
      b=$(jq -r --arg c "$cache" '.caches[] | select(.cache == $c) | .["24h"].requests' <<<"$summary")
      [ "$a" = "$b" ]
      check $? "stats: the named client made all of $cache's requests ($a of $b)"
    done
    stats /stats | jq -c '{total: .total["24h"], storage: .total.storage_bytes}' |
      sed 's/^/  total: /'
    stats "/stats?period=hour" | jq -c '[.points[] | select(.requests > 0) | {start, requests, storage_bytes}]' |
      sed 's/^/  series: /'
    ;;

  restart)
    before=$(stats /stats | jq -c '[.caches[] | {cache, c: .["24h"]}]')
    on_server "$E2E_UNIT" <<'EOF'
sudo systemctl restart "$1"
EOF
    wait_ready
    after=$(stats /stats | jq -c '[.caches[] | {cache, c: .["24h"]}]')
    echo "  before: $before"
    echo "  after:  $after"
    [ "$before" = "$after" ]
    check $? "stats: the history is the same after a restart"
    ;;

  kill9)
    before=$(stats /stats | jq '[.caches[] | .["24h"].requests] | add')
    client_run npm kill9
    flushed
    counted=$(stats /stats | jq '[.caches[] | .["24h"].requests] | add')
    on_server "$E2E_UNIT" <<'EOF'
sudo systemctl kill -s SIGKILL "$1"
for _ in $(seq 1 50); do systemctl is-active -q "$1" || break; sleep 0.1; done
sudo systemctl start "$1"
EOF
    wait_ready
    after=$(stats /stats | jq '[.caches[] | .["24h"].requests] | add')
    echo "  requests: $before before, $counted once flushed, $after after SIGKILL and start"
    [ "$after" = "$counted" ] && [ "$counted" -gt "$before" ]
    check $? "stats: SIGKILL loses nothing flushed"
    ;;

  rollover)
    # Wait for the start of a bucket, then traffic in it and in the next one.
    seconds=$(stats /stats | jq -r '.bucket_seconds')
    now=$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)
    sleep $((seconds - now % seconds + 2))
    first=$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)
    client_run pip rollover-1
    now=$(ssh -o BatchMode=yes "$E2E_SERVER" date +%s)
    sleep $((seconds - now % seconds + 2))
    client_run pip rollover-2
    flushed
    from=$((first - first % seconds))
    series=$(stats "/stats?period=hour&cache=pypi&from=$from")
    points=$(jq -c '[.points[] | {start, requests}]' <<<"$series")
    echo "  pypi, $seconds-second buckets from $from: $points"
    n=$(jq '[.points[] | select(.requests > 0)] | length' <<<"$series")
    ok=1
    if [ "$n" -ge 2 ]; then ok=0; fi
    check "$ok" "stats: traffic in two buckets is two points of the series"
    days=$(stats "/stats?period=day&cache=pypi" | jq -c '[.points[] | select(.requests > 0) | {start, requests}]')
    echo "  pypi days of 24 buckets: $days"
    sum_points=$(jq '[.points[].requests] | add' <<<"$series")
    day_from=$((from - from % (seconds * 24)))
    sum_days=$(stats "/stats?period=day&cache=pypi&from=$day_from" | jq '[.points[].requests] | add')
    [ "$sum_days" -ge "$sum_points" ]
    check $? "stats: the days hold the buckets' counts ($sum_days >= $sum_points)"
    ;;

  storage)
    flushed
    summary=$(stats /stats)
    held=$(for cache in npm pypi; do
      stats "/stats/top?by=group&cache=$cache&sort=storage_bytes&limit=1000" |
        jq -c '.items[] | {key: "\(.cache)/\(.name)", bytes: .storage_bytes, objects, upstream: .upstream_bytes}'
    done | jq -sc 'map({(.key): .}) | add')
    # What the disk holds, from the store's own entries: each group's distinct blobs, measured.
    disk=$(on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl stop "$unit"
dump=$(mktemp -p "$HOME")
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" meta export --config "/etc/$unit/config.toml" >"$dump"
sudo systemctl start "$unit"
size() { sudo stat -c %s "$data/blobs/sha256/${1:0:2}/${1:2:2}/$1"; }
declare -A seen bytes objects cache_bytes cache_objects
while IFS=$'\t' read -r cache group digest; do
  cache_objects[$cache]=$((${cache_objects[$cache]:-0} + 1))
  if [ -z "${seen[$cache $digest]:-}" ]; then
    seen[$cache $digest]=1
    cache_bytes[$cache]=$((${cache_bytes[$cache]:-0} + $(size "$digest")))
  fi
  [ "$group" = - ] && continue
  objects[$cache/$group]=$((${objects[$cache/$group]:-0} + 1))
  if [ -z "${seen[$cache/$group $digest]:-}" ]; then
    seen[$cache/$group $digest]=1
    bytes[$cache/$group]=$((${bytes[$cache/$group]:-0} + $(size "$digest")))
  fi
done < <(jq -r 'select(.entry) | .entry | [.cache, (.group // "-"), .digest] | @tsv' "$dump")
rm -- "$dump"
{
  for key in "${!bytes[@]}"; do printf '{"key":"%s","bytes":%s,"objects":%s}\n' "$key" "${bytes[$key]}" "${objects[$key]}"; done
  for cache in "${!cache_bytes[@]}"; do printf '{"key":"%s","bytes":%s,"objects":%s}\n' "cache:$cache" "${cache_bytes[$cache]}" "${cache_objects[$cache]}"; done
  printf '{"key":"total","bytes":%s}\n' "$(sudo find "$data/blobs/sha256" -type f -printf '%s\n' | awk '{ s += $1 } END { print s + 0 }')"
} | jq -sc 'map({(.key): .}) | add'
EOF
)
    wait_ready
    ok=0
    groups=$(jq -r 'keys[] | select(contains("/"))' <<<"$disk")
    for key in $groups; do
      ours=$(jq -c --arg k "$key" '.[$k] | {bytes, objects}' <<<"$held")
      theirs=$(jq -c --arg k "$key" '.[$k] | {bytes, objects}' <<<"$disk")
      if [ "$ours" != "$theirs" ]; then echo "  $key: /stats/top $ours, disk $theirs"; ok=1; fi
    done
    extra=$(jq -r --argjson d "$disk" 'keys[] | select($d[.] == null)' <<<"$held")
    if [ -n "$extra" ]; then echo "  listed but holding nothing on disk: $extra"; ok=1; fi
    echo "  $(grep -c . <<<"$groups") groups; the largest: $(jq -c 'to_entries | max_by(.value.bytes) | {(.key): .value}' <<<"$held")"
    check "$ok" "stats: each group's storage and objects equal its distinct blobs and entries on disk"
    ok=0
    for cache in npm pypi; do
      ours=$(jq -c --arg c "$cache" '.caches[] | select(.cache == $c) | {bytes: .storage_bytes, objects}' <<<"$summary")
      theirs=$(jq -c --arg c "cache:$cache" '.[$c] | {bytes, objects}' <<<"$disk")
      echo "  $cache: /stats $ours, disk $theirs"
      if [ "$ours" != "$theirs" ]; then ok=1; fi
      up_groups=$(jq --arg c "$cache/" '[to_entries[] | select(.key | startswith($c)) | .value.upstream] | add // 0' <<<"$held")
      up_cache=$(jq --arg c "$cache" '.caches[] | select(.cache == $c) | .["24h"].upstream_bytes' <<<"$summary")
      echo "    upstream bytes: groups $up_groups, cache $up_cache"
      if [ "$up_groups" -gt "$up_cache" ]; then ok=1; fi
    done
    ours=$(jq '.total.storage_bytes' <<<"$summary")
    theirs=$(jq '.total.bytes' <<<"$disk")
    echo "  total: /stats $ours, disk $theirs"
    if [ "$ours" != "$theirs" ]; then ok=1; fi
    check "$ok" "stats: each cache's storage and objects, and the total, equal the disk"
    ;;

  dump)
    before=$(stats /stats | jq -c '[.caches[] | {cache, storage_bytes, objects, c: .["24h"]}]')
    top_before=$(stats "/stats/top?by=group&sort=objects&limit=1000" | jq -c '.items')
    result=$(on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
bin=/usr/local/lib/$unit/cachedaddy config=/etc/$unit/config.toml
sudo systemctl stop "$unit"
first=$(sudo -u "$unit" mktemp -p "$data")
second=$(sudo -u "$unit" mktemp -p "$data")
# Exported from the store, which is then moved aside for a new one the dump is imported into.
sudo -u "$unit" sh -c "'$bin' meta export --config '$config' >'$first'" 2>&1 | sed 's/^/  export: /'
sudo mv -- "$data/metadata.redb" "$data/metadata.redb.before-import"
sudo -u "$unit" sh -c "'$bin' meta import --config '$config' --input '$first'" 2>&1 | sed 's/^/  import: /'
sudo -u "$unit" sh -c "'$bin' meta export --config '$config' >'$second'" 2>&1 | sed 's/^/  again: /'
if sudo cmp -s "$first" "$second"; then echo "  same bytes"; else echo "  DIFFERENT"; fi
sudo tail -n 1 "$first" | sed 's/^/  end: /'
sudo jq -c 'select(.stats) | .stats' "$first" | head -n 2 | sed 's/^/  stats row: /'
sudo rm -- "$first" "$second" "$data/metadata.redb.before-import"
sudo systemctl start "$unit"
EOF
)
    echo "$result"
    wait_ready
    after=$(stats /stats | jq -c '[.caches[] | {cache, storage_bytes, objects, c: .["24h"]}]')
    top_after=$(stats "/stats/top?by=group&sort=objects&limit=1000" | jq -c '.items')
    ok=0
    grep -q '  same bytes' <<<"$result" || ok=1
    grep -q '"stats":[1-9]' <<<"$result" || ok=1
    if [ "$before" != "$after" ]; then echo "  /stats before: $before"; echo "  /stats after:  $after"; ok=1; fi
    if [ "$top_before" != "$top_after" ]; then echo "  /stats/top changed"; ok=1; fi
    check "$ok" "stats: a dump v2 round trip keeps the entries, groups and history, byte for byte"
    ;;

  adminauth)
    if [ -z "$TOKEN" ]; then
      echo "  skipped: set E2E_STATS_ADMIN_TOKEN (16 characters or more) before setup"
      continue
    fi
    # Each request made on the server: the status expected, the path, the status and challenge.
    results=$(on_server "$E2E_ADMIN" "$TOKEN" <<'EOF'
admin=$1 token=$2
try() {
  local want=$1 path=$2 got
  shift 2
  got=$(curl -sS -o /dev/null -D - "$@" "http://$admin$path" | tr -d '\r' |
    awk 'NR == 1 { s = $2 } tolower($1) == "www-authenticate:" { $1 = ""; c = $0 }
         END { print s c }')
  echo "$want $path $got"
}
for probe in /livez /readyz /startupz; do try 200 "$probe"; done
try 401 /metrics
try 401 /stats
try 401 /metrics -H "Authorization: Bearer wrong-token-0123456789"
try 200 /metrics -H "Authorization: Bearer $token"
try 200 /metrics -u "prometheus:$token"
try 200 /stats -H "Authorization: Bearer $token"
try 200 "/stats/top?by=group" -H "Authorization: Bearer $token"
EOF
)
    ok=0
    while read -r want path got challenge; do
      echo "  $path: $got $challenge (expected $want)"
      if [ "$got" != "$want" ]; then ok=1; fi
      if [ "$want" = 401 ] && [ "$challenge" != 'Basic realm="cachedaddy-admin", charset="UTF-8"' ]; then
        ok=1
      fi
    done <<<"$results"
    check "$ok" "stats: [admin] auth refuses missing and wrong credentials, takes the token, leaves the probes open"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
EOF
    check $? "stats: $E2E_UNIT stopped and its data deleted"
    uninstall_unit "$E2E_UNIT"
    check $? "stats: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
