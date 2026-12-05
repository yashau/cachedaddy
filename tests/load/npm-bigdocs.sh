#!/usr/bin/env bash
# Very large npm packuments beside many small requests: whether a few huge documents (20 to 40
# MB, thousands of versions, as the most published packages have) slow everything else down.
# A made-up registry on the client (npm-bigdocs/upstream.py: synthetic packuments, an upstream's
# latency, gzip, ETags) is the npm cache's upstream; the load is LOAD_NPMBIG_RATE small packument
# GETs a second (npm-bigdocs/load.py, open loop, timed to the last byte) while
# LOAD_NPMBIG_BIG clients loop over the big ones with curl, both forms, gzip or not. No internet.
#
# Its own instance: unit E2E_UNIT (default cachedaddy-npmbig), configuration /etc/<unit>, data
# /var/lib/<unit>, plain HTTP on LOAD_NPMBIG_PORT, limited to the CPUs in LOAD_NPMBIG_CPUS (four
# by default, the size of machine the targets are set for). Steps, each runnable alone:
#   origin    copies the made-up registry to the client and starts it (it takes a minute to
#             generate its documents)
#   server    writes the configuration and starts the unit on an empty store: one cache with
#             the default metadata_ttl, and one (npm-churn) with LOAD_NPMBIG_CHURN_TTL in front of
#             the same registry, for the churn phase
#   prime     every small packument, both forms, fetched once (cold), so the phases below hit
#   baseline  the small requests alone, warm: the reference latency
#   cold      the small requests while the big clients start on big packuments nobody has
#             fetched yet: every big one fetched, rewritten and coded while they run
#   warm      the same with every big packument cached: big hits, served at line rate
#   churn     the small requests while the big clients go to npm-churn, whose big packuments
#             expire every LOAD_NPMBIG_CHURN_TTL and change upstream (the registry is started
#             with --churn), so each revalidation brings a new 40 MB document to rewrite
#   judge     the checks below, over the phases run
#   profile-<phase>  that phase with the server profiled (perf record; needs perf on the server)
#   clean     stops the unit and the registry, uninstalls the unit, deletes the client's files
# Usage: npm-bigdocs.sh origin server prime baseline cold warm churn judge clean
#
# Each phase prints the small requests' latency as the client saw it (p50/p99/max, to the last
# byte) and as the server logged it (`duration_ms` of their access lines), the big ones' count and
# throughput, and the server's CPU (results.txt). Checks: no small request fails;
# the small requests' p99 stays under LOAD_NPMBIG_P99_MS; and, server side, within
# LOAD_NPMBIG_P99_FACTOR (or 2 ms) of a reference: for warm the baseline's, and for cold and churn
# warm's, which has the same big traffic with nothing to fetch, rewrite or code, so the comparison
# isolates that work. (Client side, warm's own latency is mostly the link: 3 GB/s of big answers
# queue the small ones behind them in the network, which ping shows as well.)
#
# The run directory is lib.sh's: meta.json, config.toml, checks.txt, results.txt, the profiles
# (<phase>.perf.txt) and results.jsonl, one object per phase: {"phase", "small": {load.py's
# "sent", "done", "errors", "statuses", "p50_ms", "p99_ms", "max_ms", ...}, "big": {"count",
# "not_ok", "bytes", "mb_per_s", "p50_s", "max_s", "overrun_s"}, "lock_wait_s", "server_small":
# {"count", "p50_ms", "p99_ms", "max_ms"}, "server_cpu_pct"}. `judge` reads the phases of the same
# run: run the steps in one invocation, or set LOAD_RUN to the run directory to add to it. Phases
# hold LOAD_CLIENT_LOCK on the client when it is set (lib.sh).
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-npmbig}
LOAD_NPMBIG_ADMIN=${LOAD_NPMBIG_ADMIN:-127.0.0.1:28195}
export E2E_ADMIN=$LOAD_NPMBIG_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

CLIENT_DIR=${LOAD_NPMBIG_CLIENT_DIR:-load-npmbig}
BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${LOAD_NPMBIG_PORT:-18195}
CPUS=${LOAD_NPMBIG_CPUS:-4-7}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${LOAD_NPMBIG_ORIGIN_PORT:-18196}
# Upstream latency (ms, ±30 %), the big packuments' sizes (MB) and how many small ones.
LATENCY=${LOAD_NPMBIG_LATENCY_MS:-100}
BIG_SIZES=${LOAD_NPMBIG_SIZES:-40 40 40 37 36 23 21 20}
SMALL=${LOAD_NPMBIG_SMALL:-1000}
RATE=${LOAD_NPMBIG_RATE:-300}
DURATION=${LOAD_NPMBIG_DURATION:-30}
BIG=${LOAD_NPMBIG_BIG:-20}
CHURN=${LOAD_NPMBIG_CHURN:-20}         # seconds between the registry's changes of a big packument
CHURN_TTL=${LOAD_NPMBIG_CHURN_TTL:-10s} # npm-churn's metadata_ttl
MIN_AGE=${LOAD_NPMBIG_MIN_AGE:-}        # e.g. 3d: both caches filter by release age
MAX_SIZE=${LOAD_NPMBIG_MAX_SIZE:-4GiB} # the store's budget: the churn phase writes a GB a minute
# CPUs on the client for the small requests and for the big clients (taskset lists), each its
# own when the client has enough; empty for no pinning.
SMALL_CPUS=${LOAD_NPMBIG_SMALL_CPUS:-0}
BIG_CPUS=${LOAD_NPMBIG_BIG_CPUS:-2-7}
ORIGIN_CPUS=${LOAD_NPMBIG_ORIGIN_CPUS:-1}
P99_FACTOR=${LOAD_NPMBIG_P99_FACTOR:-1.2}
P99_MS=${LOAD_NPMBIG_P99_MS:-50}
NAME=npm.npmbig.example.test
CHURN_NAME=npm-churn.npmbig.example.test

origin() {
  local nbig
  nbig=$(wc -w <<<"$BIG_SIZES")
  log "origin: $nbig big packuments ($BIG_SIZES MB), $SMALL small, ${LATENCY} ms, churn every ${CHURN} s"
  on_client "$CLIENT_DIR" <<<'mkdir -p "$HOME/$1"'
  sync_repo "$E2E_CLIENT" # the upstream and the load are the repository's Python (lib.sh)
  on_client "$CLIENT_DIR" "$ORIGIN_PORT" "http://$CLIENT_ADDR:$ORIGIN_PORT" "$LATENCY" "$CHURN" \
    "$SMALL" "$BIG_SIZES" "$ORIGIN_CPUS" <<'EOF'
set -eu
dir=$HOME/$1
# The upstream in a session of its own: the pid is its process group's, which stops all of it.
if [ -f "$dir/origin.pid" ] && kill -- -"$(cat "$dir/origin.pid")" 2>/dev/null; then sleep 1; fi
pin=""
if [ -n "$8" ]; then pin="taskset -c $8"; fi
# shellcheck disable=SC2086 # the sizes are words, and so is pin
nohup setsid $pin mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q load:npm-bigdocs-upstream -- --port "$2" --base "$3" --latency-ms "$4" --churn "$5" \
  --small "$6" --big-sizes $7 >"$dir/origin.log" 2>&1 &
echo $! >"$dir/origin.pid"
for _ in $(seq 1 600); do
  if grep -q '^ready' "$dir/origin.log"; then cat "$dir/origin.log"; exit 0; fi
  sleep 1
done
echo "the made-up registry did not start" >&2; cat "$dir/origin.log" >&2; exit 1
EOF
}

server() {
  local min_age=""
  [ -z "$MIN_AGE" ] || min_age="min_age = { age = \"$MIN_AGE\" }"
  on_server "$E2E_UNIT" "$PORT" "$LOAD_NPMBIG_ADMIN" "$BINARY" "$CPUS" "http://$CLIENT_ADDR:$ORIGIN_PORT" \
    "$NAME" "$CHURN_NAME" "$CHURN_TTL" "$min_age" "$MAX_SIZE" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 binary=$4 cpus=$5 upstream=$6 name=$7 churn_name=$8 churn_ttl=$9
min_age=${10} max_size=${11}
data=/var/lib/$unit conf=/etc/$unit
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" "$data" "$conf"
cat >"$conf/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[limits]
max_size = "$max_size"

[spool]
path = "$data/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$name"]
upstream = "$upstream"
$min_age

[[cache]]
name = "npm-churn"
type = "npm"
hosts = ["$churn_name"]
upstream = "$upstream"
metadata_ttl = "$churn_ttl"
$min_age

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p AllowedCPUs="$cpus" \
  -p LimitNOFILE=65536 "$HOME/$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
  on_server "$E2E_UNIT" <<<'cat "/etc/$1/config.toml"' >"$LOAD_RUN/config.toml"
  log "server: $E2E_UNIT on :$PORT, CPUs $CPUS${MIN_AGE:+, min_age $MIN_AGE}"
}

prime() {
  local t0=$SECONDS
  on_client "$E2E_SERVER_ADDR" "$PORT" "$NAME" "$SMALL" <<'EOF'
set -eu
for i in $(seq 0 $(($4 - 1))); do
  echo "application/json small-$i"
  echo "application/vnd.npm.install-v1+json small-$i"
done | xargs -P 32 -n 2 sh -c \
  'curl -sS -o /dev/null --fail -H "Host: $3" -H "Accept: $4" --compressed "http://$1:$2/$5" || echo "prime failed: $5 $4"' \
  _ "$1" "$2" "$3" | sort | uniq -c | tail -5
EOF
  log "prime: $SMALL small packuments, both forms, in $((SECONDS - t0)) s"
}

# The server's clock to the microsecond, as the access lines write it.
server_clock() { ssh -o BatchMode=yes "$E2E_SERVER" date -u +%Y-%m-%dT%H:%M:%S.%6NZ; }

# The small requests' server-side durations between two server_clock times, as JSON.
server_latency() { # <from> <to>
  on_server "$E2E_UNIT" "$1" "$2" "$NAME" <<'EOF'
journalctl -u "$1" --since "-1h" -o cat --no-pager | grep '^{' |
  jq -r --arg from "$2" --arg to "$3" --arg host "$4" 'select(.target? == "cachedaddy::access"
    and .timestamp >= $from and .timestamp < $to and .fields.host == $host
    and (.fields.path | startswith("/small-"))) | .fields.duration_ms' |
  sort -g | awk '{ d[NR] = $1 } END {
    if (NR == 0) { print "{}"; exit }
    printf "{\"count\":%d,\"p50_ms\":%.2f,\"p99_ms\":%.2f,\"max_ms\":%.2f}\n",
      NR, d[int(NR * 0.5) + 1], d[int(NR * 0.99) + 1], d[NR] }'
EOF
}

# The server's CPU time so far, in seconds, and its clock: `<cpu> <now>`.
cpu_now() {
  on_server "$E2E_UNIT" <<'EOF'
pid=$(systemctl show -p MainPID --value "$1")
awk -v hz="$(getconf CLK_TCK)" -v now="$(date +%s.%N)" '{ printf "%.2f %s\n", ($14 + $15) / hz, now }' "/proc/$pid/stat"
EOF
}

# One phase: the small requests for DURATION seconds, with <big host> (or none) taking the big
# clients. Prints and records the result as `<label>`.
phase() { # <label> <host for the big clients, or "">
  local label=$1 big_host=$2 result before after cpu from to server
  before=$(cpu_now)
  from=$(server_clock)
  result=$(on_client "$CLIENT_DIR" "$E2E_SERVER_ADDR" "$PORT" "$NAME" "$RATE" "$DURATION" \
    "$SMALL" "$big_host" "$BIG" "$(wc -w <<<"$BIG_SIZES")" "$LOAD_CLIENT_LOCK" "$SMALL_CPUS" "$BIG_CPUS" <<'EOF'
set -eu
dir=$HOME/$1 addr=$2 port=$3 name=$4 rate=$5 duration=$6 small=$7 big_host=$8 big=$9 nbig=${10}
small_cpus=${12} big_cpus=${13}
waited=$(date +%s.%N)
if [ -n "${11}" ]; then exec 9>"${11}"; flock 9; fi
waited=$(echo "$(date +%s.%N) - $waited" | bc)
# Each side on CPUs of its own, if given, so the big clients' reads do not delay the small ones'.
pin() { if [ -n "$1" ]; then echo taskset -c "$1"; fi; }
rm -f "$dir"/big.*.txt
pids=""
if [ -n "$big_host" ]; then
  for w in $(seq 1 "$big"); do
    (
      end=$((SECONDS + duration)) i=$w
      while [ $SECONDS -lt $end ]; do
        pkg=big-$((i % nbig))
        case $((i % 4)) in
          0) accept=application/json enc=gzip ;;
          1) accept=application/vnd.npm.install-v1+json enc=gzip ;;
          2) accept=application/json enc=identity ;;
          3) accept=application/vnd.npm.install-v1+json enc=identity ;;
        esac
        $(pin "$big_cpus") curl -sS -o /dev/null --max-time 300 -H "Host: $big_host" -H "Accept: $accept" \
          -H "Accept-Encoding: $enc" -w '%{http_code} %{size_download} %{time_total}\n' \
          "http://$addr:$port/$pkg" >>"$dir/big.$w.txt" || echo "000 0 0" >>"$dir/big.$w.txt"
        i=$((i + big))
      done
    ) &
    pids="$pids $!"
  done
fi
small=$($(pin "$small_cpus") mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q load:npm-bigdocs-load -- --host "$addr" --port "$port" --name "$name" --rate "$rate" \
  --duration "$duration" --packages "$small")
t0=$SECONDS
# shellcheck disable=SC2086 # a list of process ids
[ -z "$pids" ] || wait $pids
tail=$((SECONDS - t0))
big_stats=$(cat "$dir"/big.*.txt 2>/dev/null | awk -v d="$duration" -v tail="$tail" '
  { n++; if ($1 != 200) bad++; b += $2; t[n] = $3 }
  END {
    if (n == 0) { print "{}"; exit }
    asort(t)
    printf "{\"count\":%d,\"not_ok\":%d,\"bytes\":%d,\"mb_per_s\":%.0f,\"p50_s\":%.3f,\"max_s\":%.3f,\"overrun_s\":%d}\n",
      n, bad, b, b / 1e6 / (d + tail), t[int(n / 2) + 1], t[n], tail
  }')
printf '{"small":%s,"big":%s,"lock_wait_s":%s}\n' "$small" "$big_stats" "$waited"
EOF
  )
  after=$(cpu_now)
  to=$(server_clock)
  server=$(server_latency "$from" "$to")
  # Server CPU over the phase, the client's wait for its lock left out.
  cpu=$(awk -v b="$before" -v a="$after" -v w="$(jq '.lock_wait_s' <<<"$result")" 'BEGIN {
    split(b, x, " "); split(a, y, " "); printf "%.0f", 100 * (y[1] - x[1]) / (y[2] - x[2] - w) }')
  result=$(jq -c --argjson cpu "$cpu" --argjson server "$server" \
    '. + {server_small: $server, server_cpu_pct: $cpu}' <<<"$result")
  log "$label: $result"
  result "$(jq -c --arg p "$label" '{phase: $p} + .' <<<"$result")"
}

# A value of the latest result of a phase in this run: `value <label> <jq path>`; empty if none.
value() {
  [ -f "$LOAD_RUN/results.jsonl" ] || return 0
  jq -c --arg p "$1" 'select(.phase == $p)' "$LOAD_RUN/results.jsonl" | tail -1 | jq -r "$2 // empty"
}

judge() {
  local label ref errors p99 sp99 sref
  for label in cold warm churn; do
    [ -n "$(value "$label" .small.p99_ms)" ] || continue
    errors=$(value "$label" '.small.errors + (.small.sent - .small.done) + ([.small.statuses | to_entries[] | select(.key != "200") | .value] | add // 0)')
    check "$([ "$errors" = 0 ] && echo 0 || echo 1)" "npm-bigdocs $label: every small request answered 200 ($errors not)"
    p99=$(value "$label" .small.p99_ms)
    check "$(awk -v p="$p99" -v m="$P99_MS" 'BEGIN { exit !(p < m) }' && echo 0 || echo 1)" \
      "npm-bigdocs $label: small p99 ${p99} ms (client side) under ${P99_MS} ms"
    ref=baseline
    if [ "$label" != warm ] && [ -n "$(value warm .server_small.p99_ms)" ]; then ref=warm; fi
    sp99=$(value "$label" .server_small.p99_ms)
    sref=$(value "$ref" .server_small.p99_ms)
    [ -n "$sref" ] || continue
    check "$(awk -v p="$sp99" -v b="$sref" -v f="$P99_FACTOR" 'BEGIN { exit !(p <= b * f || p <= b + 2) }' &&
      echo 0 || echo 1)" \
      "npm-bigdocs $label: small p99 ${sp99} ms (server side) within ${P99_FACTOR}x (or 2 ms) of $ref's ${sref} ms"
  done
}

# A phase (cold, warm or churn) with the server profiled (perf record, every thread, for the
# phase's duration): the symbols with the most samples, into <phase>.perf.txt in the run directory.
profile() { # <phase>
  on_server "$E2E_UNIT" "$DURATION" <<'EOF'
pid=$(systemctl show -p MainPID --value "$1")
nohup sudo perf record -F 499 -p "$pid" -o "/var/tmp/$1-perf.data" -- sleep "$2" >/dev/null 2>&1 &
EOF
  case $1 in
    cold) phase profiled-cold "$NAME" ;;
    warm) phase profiled-warm "$NAME" ;;
    churn) phase profiled-churn "$CHURN_NAME" ;;
  esac
  on_server "$E2E_UNIT" <<'EOF' | tee "$LOAD_RUN/$1.perf.txt"
sleep 3
sudo perf report -i "/var/tmp/$1-perf.data" --no-children --stdio --percent-limit 1 \
  --sort dso,symbol 2>/dev/null | grep -v '^#' | grep -v '^$' | sed 's/  *$//' | head -40
EOF
}

clean() {
  uninstall_unit "$E2E_UNIT"
  on_server "$E2E_UNIT" <<<'sudo rm -f "/var/tmp/$1-perf.data"'
  on_client "$CLIENT_DIR" <<'EOF'
dir=$HOME/$1
if [ -f "$dir/origin.pid" ]; then kill -- -"$(cat "$dir/origin.pid")" 2>/dev/null || true; fi
for f in origin.log origin.pid; do rm -f "$dir/$f"; done
rm -f "$dir"/big.*.txt
rmdir "$dir" 2>/dev/null || true
EOF
  log "clean: unit uninstalled, registry stopped"
}

[ -f "$LOAD_RUN/meta.json" ] || record_run "$@"
for step in "$@"; do
  log "== npm-bigdocs $step"
  case $step in
    origin | server | prime | judge | clean) "$step" ;;
    profile-cold | profile-warm | profile-churn) profile "${step#profile-}" ;;
    baseline) phase baseline "" ;;
    cold) phase cold "$NAME" ;;
    warm) phase warm "$NAME" ;;
    churn) phase churn "$CHURN_NAME" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
