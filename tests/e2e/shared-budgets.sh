#!/usr/bin/env bash
# Request budgets two replicas count together through their PostgreSQL metadata store
# (the docs, *Budgets across replicas*), against the fake upstream (ratelimit-upstream.py) on the
# server's loopback, with the requests sent from the client.
#   setup   starts a throwaway PostgreSQL on the server (its own data directory, loopback, a
#           password made on the server), the fake upstream, and two replicas sharing a schema
#           of it, each a transient unit with its own blob directory: one `fake` cache with a
#           budget of E2E_SB_SMALL requests an hour on /small/, E2E_SB_BIG on /big/ and
#           E2E_SB_FAILING on /failing/ and one more on /back/ (other figures: another budget)
#   share   E2E_SB_SMALL × 3 misses under /small/ from the client, alternating replicas, 8 at a
#           time: exactly E2E_SB_SMALL are fetched between the two (each alone would fetch that
#           many), the rest answered 503 with a Retry-After without asking the upstream
#   lease   E2E_SB_BIG × 3/2 misses under /big/, 32 at a time: the upstream is asked at most
#           E2E_SB_BIG times, no fewer than that less a lease's leftovers per replica, in far
#           fewer calls of budget_take than requests (pg_stat_user_functions)
#   failing budget_take failing while the rest of the store answers (the function renamed
#           away): each replica warns once that it counts alone, and the upstream is asked more
#           than E2E_SB_FAILING times and at most that per replica (fail open); with it back, the
#           replicas count together again on /back/ (exactly E2E_SB_FAILING + 1)
#   stopped PostgreSQL stopped: misses are answered 503 without asking the upstream (no entry can
#           be looked up); PostgreSQL started again
#   clean   stops the units, PostgreSQL and the fake, and deletes their data and configuration
# The client holds E2E_CLIENT_LOCK while it sends. Needs sudo, curl, jq, mise (lib.sh: the fake
# upstream) and PostgreSQL's server binaries (E2E_SB_PGBIN) on the server; curl and flock on the
# client.
# Usage: shared-budgets.sh setup share lease failing stopped clean
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# The run's logs name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-shared-budgets}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

BINARY=${E2E_SB_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}} # from the server's home
UNIT=${E2E_SB_UNIT:-cachedaddy-sb}
PORT1=${E2E_SB_PORT1:-18231}
PORT2=${E2E_SB_PORT2:-18232}
ADMIN1=${E2E_SB_ADMIN1:-127.0.0.1:28231}
ADMIN2=${E2E_SB_ADMIN2:-127.0.0.1:28232}
FAKE_PORT=${E2E_SB_FAKE_PORT:-18233}
PG_PORT=${E2E_SB_PG_PORT:-18234}
PGBIN=${E2E_SB_PGBIN:-/usr/lib/postgresql/18/bin}
SMALL=${E2E_SB_SMALL:-20}
BIG=${E2E_SB_BIG:-1280}
FAILING=${E2E_SB_FAILING:-5}
LOCK=${E2E_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$UNIT
CONF=/etc/$UNIT
DIR=e2e-shared-budgets # on the server, under its home: the fake upstream

# How often the fake upstream was asked for paths under /<prefix>/.
asked() {
  on_server "$FAKE_PORT" "$1" <<'EOF'
curl -fsS "http://127.0.0.1:$1/_counts" | jq --arg p "/$2/" '[to_entries[] | select(.key | startswith($p)) | .value] | add // 0'
EOF
}

# Sends <n> misses under /<prefix>/ from the client, alternating replicas, <parallel> at a time,
# holding the client lock: prints `<status> <count>` per status.
send() { # <prefix> <n> <parallel>
  on_client "$LOCK" "$E2E_SERVER_ADDR" "$PORT1" "$PORT2" "$1" "$2" "$3" <<'EOF'
lock=$1 addr=$2 p1=$3 p2=$4 prefix=$5 n=$6 par=$7
flock "$lock" sh -c '
  seq 1 "$5" | xargs -P "$6" -I{} sh -c "
    i={}; if [ \$((i % 2)) = 0 ]; then port=$2; else port=$3; fi
    curl -s -o /dev/null -w \"%{http_code}\n\" http://$1:\$port/$4/plain/0/0/\$i
  " | sort | uniq -c | awk "{ print \$2, \$1 }"
' sh "$addr" "$p1" "$p2" "$prefix" "$n" "$par"
EOF
}

# The count of one status in `send`'s output.
status() { awk -v s="$1" '$1 == s { n = $2 } END { print n + 0 }'; }

psql_server() {
  on_server "$DATA" "$PG_PORT" "$1" <<'EOF'
data=$1 port=$2
PGPASSWORD=$(sudo cat "$data/pg.password") psql -X -At -h 127.0.0.1 -p "$port" -U cachedaddy -d postgres -c "$3"
EOF
}

# Starts (or restarts) one replica: <n> <port> <admin>.
replica() {
  on_server "$UNIT" "$1" "$2" "$3" "$DATA" "$CONF" "$BINARY" "$FAKE_PORT" "$PG_PORT" "$SMALL" \
    "$BIG" "$FAILING" "$E2E_SERVER_ADDR" <<'EOF'
set -eu
unit=$1$2 port=$3 admin=$4 data=$5 conf=$6 binary=$7 fake=$8 pg=$9 small=${10} big=${11}
failing=${12} server=${13}
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
sudo install -d -o "$(id -un)" "$data/$unit"
budget() { printf '"http://127.0.0.1:%s/%s/" = { budget = { requests = %s, window = "1h" } }' "$fake" "$1" "$2"; }
sudo tee "$conf/$unit.toml" >/dev/null <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "$data/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "fake"
type = "http"
hosts = ["$server"]
upstream = "http://127.0.0.1:$fake"
paths = ["/**"]
class = "immutable"
fetch = { budget_wait = "0s", upstreams = { $(budget small "$small"), $(budget big "$big"), $(budget failing "$failing"), $(budget back $((failing + 1))), $(budget stopped 100) } }

[blob]
type = "fs"
path = "$data/$unit/blobs"

[metadata]
type = "postgres"
host = "127.0.0.1"
port = $pg
user = "cachedaddy"
database = "postgres"
schema = "shared_budgets"
tls = "disable"

[coordination]
type = "postgres"
owner = "$unit"
host = "127.0.0.1"
port = $pg
user = "cachedaddy"
database = "postgres"
schema = "shared_budgets"
tls = "disable"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p EnvironmentFile="$conf/pg.env" \
  "$HOME/$binary" serve --config "$conf/$unit.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
}

pg_start() {
  on_server "$UNIT" "$DATA" "$PG_PORT" "$PGBIN" <<'EOF'
set -eu
unit=$1-pg data=$2 port=$3 bin=$4
systemctl is-active --quiet "$unit" && exit 0
sudo systemctl reset-failed "$unit" 2>/dev/null || true
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" "$bin/postgres" -D "$data/pg" \
  -c listen_addresses=127.0.0.1 -c port="$port" -c unix_socket_directories="$data/pg" \
  -c fsync=off -c track_functions=all -c max_connections=100
for _ in $(seq 1 100); do "$bin/pg_isready" -q -h 127.0.0.1 -p "$port" && exit 0; sleep 0.1; done
echo "PostgreSQL is not ready" >&2; exit 1
EOF
}

warned() { # <unit> <since>
  on_server "$1" "$2" <<'EOF'
sudo journalctl -u "$1" --since "$2" -o cat --no-pager | grep -c "cannot count the upstream request budgets with the other replicas" || true
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$DIR" <<'EOF'
mkdir -p "$HOME/$1"
EOF
    sync_repo "$E2E_SERVER" # the fake upstream is the repository's Python (lib.sh)
    on_server "$UNIT" "$DATA" "$CONF" "$PGBIN" "$FAKE_PORT" "$DIR" <<'EOF'
set -eu
unit=$1 data=$2 conf=$3 bin=$4 fake=$5 dir=$6
me=$(id -un)
sudo install -d -o "$me" -m 0700 "$data"
sudo install -d -o "$me" -m 0700 "$conf"
if [ ! -s "$data/pg.password" ]; then
  (umask 077; openssl rand -hex 24 > "$data/pg.password")
  "$bin/initdb" -D "$data/pg" -U cachedaddy --pwfile="$data/pg.password" \
    --auth=scram-sha-256 -E UTF8 --no-sync > "$data/initdb.log"
fi
(umask 077; printf 'PGPASSWORD=%s\n' "$(cat "$data/pg.password")" > "$conf/pg.env")
sudo systemctl stop "$unit-fake" 2>/dev/null || true
sudo systemctl reset-failed "$unit-fake" 2>/dev/null || true
sudo systemd-run --quiet --unit="$unit-fake" -p User="$me" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:ratelimit-upstream -- "$fake"
EOF
    pg_start
    replica 1 "$PORT1" "$ADMIN1" && replica 2 "$PORT2" "$ADMIN2"
    test $? = 0
    check $? "two replicas on one PostgreSQL schema"
    ;;
  share)
    sent=$(send small $((SMALL * 3)) 8)
    echo "$sent"
    fetched=$(asked small)
    echo "  the upstream was asked $fetched times, the budget is $SMALL an hour"
    test "$fetched" = "$SMALL"
    check $? "two replicas fetched exactly the budget between them"
    test "$(status 200 <<<"$sent")" = "$SMALL"
    check $? "and answered the budget's worth of misses 200"
    test "$(status 503 <<<"$sent")" = $((SMALL * 2))
    check $? "and the rest 503"
    ;;
  lease)
    before=$(psql_server "select coalesce(sum(calls), 0) from pg_stat_user_functions where funcname = 'budget_take'")
    sent=$(send big $((BIG * 3 / 2)) 32)
    echo "$sent"
    fetched=$(asked big)
    calls=$(( $(psql_server "select coalesce(sum(calls), 0) from pg_stat_user_functions where funcname = 'budget_take'") - before ))
    echo "  the upstream was asked $fetched times (budget $BIG), budget_take was called $calls times"
    test "$fetched" -le "$BIG"
    check $? "never more than the budget"
    test "$fetched" -ge $((BIG - 2 * 15))
    check $? "at most a lease's leftovers short per replica"
    test "$calls" -lt $((fetched / 4))
    check $? "in leases: fewer than a quarter as many store calls as requests"
    ;;
  failing)
    # The budget calls fail while the rest of the store answers: the function is renamed away.
    fn="shared_budgets.budget_take(text, bigint, bigint, bigint)"
    since=$(on_server <<<'date "+%Y-%m-%d %H:%M:%S"')
    psql_server "alter function $fn rename to budget_take_off" >/dev/null
    sent=$(send failing $((FAILING * 4)) 4)
    echo "$sent"
    fetched=$(asked failing)
    echo "  with budget_take failing the upstream was asked $fetched times (budget $FAILING, each replica counting alone)"
    test "$fetched" -gt "$FAILING" && test "$fetched" -le $((FAILING * 2))
    check $? "fail open: more than the budget, at most the budget per replica"
    w1=$(warned "${UNIT}1" "$since") w2=$(warned "${UNIT}2" "$since")
    echo "  warned: replica 1 $w1, replica 2 $w2"
    test "$w1" = 1 && test "$w2" = 1
    check $? "each replica warned once that it counts alone"
    psql_server "alter function shared_budgets.budget_take_off(text, bigint, bigint, bigint) rename to budget_take" >/dev/null
    # Past the 5 s a replica leaves a failed store alone.
    sleep 6
    sent=$(send back $(((FAILING + 1) * 4)) 4)
    echo "$sent"
    fetched=$(asked back)
    echo "  with budget_take back the upstream was asked $fetched times (budget $((FAILING + 1)))"
    test "$fetched" = $((FAILING + 1))
    check $? "with the store back, they count together again"
    ;;
  stopped)
    # The whole store stopped: a miss cannot be looked up, so it is answered 503 before any
    # budget is taken, and the upstream is not asked.
    on_server "$UNIT" <<<'sudo systemctl stop "$1-pg"'
    sent=$(send stopped 8 4)
    echo "$sent"
    fetched=$(asked stopped)
    echo "  with PostgreSQL stopped the upstream was asked $fetched times"
    test "$fetched" = 0 && test "$(status 503 <<<"$sent")" = 8
    check $? "a replica without its store answers misses 503 without asking the upstream"
    pg_start
    ;;
  clean)
    on_server "$UNIT" "$DATA" "$CONF" "$DIR" <<'EOF'
unit=$1 data=$2 conf=$3 dir=$4
for u in "${unit}1" "${unit}2" "$unit-fake" "$unit-pg"; do
  sudo systemctl stop "$u" 2>/dev/null; sudo systemctl reset-failed "$u" 2>/dev/null
done
for path in "$data" "$conf" "$HOME/$dir"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
EOF
    test $? = 0
    check $? "cleaned"
    ;;
  *)
    echo "unknown step: $step" >&2
    exit 2
    ;;
  esac
done
