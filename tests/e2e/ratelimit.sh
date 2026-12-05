#!/usr/bin/env bash
# Upstream rate limits end to end: the fields an upstream reports its limit in, a 403 that is a
# rate limit, a request budget and the User-Agent suffix, against a fake upstream on the server
# (ratelimit-upstream.py), and the real GitHub REST API's fields read through a `github-api` cache.
# Its own unit on the server, so it runs beside the other e2e caches.
#   setup      installs the binary as unit E2E_RATELIMIT_UNIT with its own user, configuration
#              and data directory, plain HTTP on E2E_RATELIMIT_PORT, and starts the fake upstream
#              on the server's loopback (E2E_RATELIMIT_FAKE_PORT): a `fake` cache in front of it
#              at /fake (rate_limit_hold 5 s, user_agent_suffix set, a budget of
#              E2E_RATELIMIT_BUDGET requests an hour on its /budget/ paths) and an anonymous
#              `github-api` cache at /gh.
#   budget     E2E_RATELIMIT_BUDGET misses under /budget/ are fetched, the next one is answered
#              503 with a Retry-After without asking the upstream, and a hit is still served;
#              cachedaddy_upstream_budget_spent_total counts it. The User-Agent the fake saw
#              ends with the suffix.
#   spent      for each family of fields (GitHub's, GitLab's, the IETF draft's, Docker Hub's), an
#              answer saying no request is left is served, the next miss is answered 503 without
#              asking the upstream (the origin held until the reset, 5 s; Docker Hub's, which
#              names no reset, for rate_limit_hold), counted with cause="headers" and warned of
#              once; after the reset the upstream is asked again.
#   forbidden  a 403 with x-ratelimit-remaining 0 is answered 503 with a Retry-After (a hold,
#              cause="status"), and asked again after the hold rather than remembered; a 403
#              with requests left is answered as the protocol answers it (502 for generic HTTP),
#              and holds nothing.
#   github     a release listing from api.github.com through /gh: the requests left that GitHub's
#              x-ratelimit-remaining reports go to cachedaddy_upstream_rate_limit_remaining
#              (source="headers"), beside the protocol's budget of 60 an hour (source="budget").
#              Costs one or two of the server address's 60 anonymous requests an hour.
#   stop       stops the fake upstream and the unit, and uninstalls it.
# Needs sudo, mise (lib.sh: the fake upstream), curl and jq on the server. The client is not used.
# Usage: ratelimit.sh setup budget spent forbidden github stop
# Remote snippets are single-quoted on purpose: they expand on the server.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_RATELIMIT_UNIT:-cachedaddy-ratelimit}
E2E_ADMIN=${E2E_RATELIMIT_ADMIN:-127.0.0.1:28210}
export E2E_CLIENT=${E2E_CLIENT:-$E2E_SERVER}
# The run's logs and checks name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-ratelimit}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_RATELIMIT_PORT:-18210}
FAKE_PORT=${E2E_RATELIMIT_FAKE_PORT:-18211}
BUDGET=${E2E_RATELIMIT_BUDGET:-3}
# A public repository whose release listing the github step reads.
REPO=${E2E_RATELIMIT_REPO:-cli/cli}
SUFFIX='(+https://example.org/e2e; mailto=ops@example.org)'
BASE="http://127.0.0.1:$PORT"
DIR=e2e-ratelimit # on the server, under its home: the fake upstream and its log
DATA=/var/lib/$E2E_UNIT

# GET through the cache on the server: prints `<status> <retry-after>`.
get() {
  on_server "$BASE$1" <<'EOF'
curl -sS -o /dev/null -D - "$1" | tr -d '\r' |
  awk 'NR == 1 { s = $2 } tolower($1) == "retry-after:" { r = $2 } END { print s, (r == "" ? "-" : r) }'
EOF
}

# How often the fake upstream was asked for a path.
asked() {
  on_server "$FAKE_PORT" "$1" <<'EOF'
curl -fsS "http://127.0.0.1:$1/_counts" | jq -r --arg p "$2" '.[$p] // 0'
EOF
}

metric() { metrics | metric_sum "$1" "${2:-}"; }

configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$FAKE_PORT" "$BUDGET" "$SUFFIX" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 fake=$4 budget=$5 suffix=$6
user=$unit
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "127.0.0.1:$port"

[[cache]]
name = "fake"
type = "http"
hosts = ["127.0.0.1"]
path_prefix = "/fake"
upstream = "http://127.0.0.1:$fake"
paths = ["/**"]
class = "immutable"
fetch = { rate_limit_hold = "5s", user_agent_suffix = '$suffix', upstreams = { "http://127.0.0.1:$fake/budget/" = { budget = { requests = $budget, window = "1h" } } } }

[[cache]]
name = "gh"
type = "http"
hosts = ["127.0.0.1"]
path_prefix = "/gh"
preset = "github-api"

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
EOF
}

# Restarts the unit on an empty store (no holds, no budgets spent) and the fake's counts.
fresh() {
  on_server "$E2E_UNIT" "$DATA" "$FAKE_PORT" <<'EOF'
set -eu
unit=$1 data=$2 fake=$3
sudo systemctl stop "$unit"
for path in "$data/blobs" "$data/spool" "$data/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
curl -fsS "http://127.0.0.1:$fake/_reset" >/dev/null
EOF
  wait_ready
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    sync_repo "$E2E_SERVER" # the fake upstream is the repository's Python (lib.sh)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$DIR" "$FAKE_PORT" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 dir=$HOME/$3 fake=$4
user=$unit
mkdir -p "$dir"
pkill -f "ratelimit-upstream.py $fake" || true
setsid mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:ratelimit-upstream -- "$fake" >"$dir/upstream.log" 2>&1 </dev/null &
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy rate-limit end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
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
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$fake/_counts" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "the fake upstream did not start" >&2; exit 1
EOF
    configure && fresh
    check $? "ratelimit: $E2E_UNIT serves on $BASE, the fake upstream on port $FAKE_PORT"
    ;;

  budget)
    fresh
    fail=0
    for i in $(seq 1 "$BUDGET"); do
      got=$(get "/fake/budget/plain/9/0/$i")
      echo "  miss $i: $got"
      [ "${got%% *}" = 200 ] || fail=1
    done
    over=$(get "/fake/budget/plain/9/0/over")
    echo "  miss $((BUDGET + 1)): $over (asked upstream $(asked /budget/plain/9/0/over) times)"
    [ "${over%% *}" = 503 ] && [ "${over#* }" != - ] && [ "$(asked /budget/plain/9/0/over)" = 0 ] || fail=1
    hit=$(get "/fake/budget/plain/9/0/1")
    echo "  a hit of miss 1: $hit"
    [ "${hit%% *}" = 200 ] || fail=1
    other=$(get "/fake/free/plain/9/0/1")
    echo "  a path outside the budget: $other"
    [ "${other%% *}" = 200 ] || fail=1
    spent=$(metric cachedaddy_upstream_budget_spent_total 'cache="fake"')
    left=$(metrics | grep '^cachedaddy_upstream_rate_limit_remaining{' | grep 'source="budget"' | grep 'cache="fake"')
    echo "  cachedaddy_upstream_budget_spent_total $spent; $left"
    [ "$spent" -ge 1 ] || fail=1
    check "$fail" "ratelimit: a budget of $BUDGET an hour sends $BUDGET, then answers 503 with Retry-After without asking; hits and other paths unaffected"
    agent=$(on_server "$FAKE_PORT" <<'EOF'
curl -fsS "http://127.0.0.1:$1/_seen" | jq -r '."user-agent"'
EOF
)
    echo "  User-Agent upstream: $agent"
    if [[ $agent == "cachedaddy/"*" $SUFFIX" ]]; then ok=0; else ok=1; fi
    check "$ok" "ratelimit: the User-Agent carries fetch.user_agent_suffix"
    ;;

  spent)
    for family in gh gitlab ietf docker; do
      fresh
      since=$(server_now)
      first=$(get "/fake/spent/$family/0/5/1")
      next=$(get "/fake/spent/plain/9/0/2")
      asked_next=$(asked /spent/plain/9/0/2)
      holds=$(metric cachedaddy_upstream_holds_total 'cause="headers"')
      sleep 6
      after=$(get "/fake/spent/plain/9/0/3")
      warned=$(on_server "$E2E_UNIT" "$since" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' |
  jq -r 'select(.level == "WARN") | .fields.message' | grep -c 'rate limit is spent' || true
EOF
)
      echo "  $family: answer $first; next miss $next (asked $asked_next); holds cause=headers $holds; WARN lines $warned; after the reset $after"
      if [ "${first%% *}" = 200 ] && [ "${next%% *}" = 503 ] && [ "$asked_next" = 0 ] &&
        [ "$holds" = 1 ] && [ "$warned" = 1 ] && [ "${after%% *}" = 200 ]; then ok=0; else ok=1; fi
      check "$ok" "ratelimit: $family fields saying nothing is left hold the origin until the reset, warned of once"
    done
    ;;

  forbidden)
    fresh
    limited=$(get "/fake/forbidden/gh/0/5/1?status=403")
    holds=$(metric cachedaddy_upstream_holds_total 'cause="status"')
    echo "  403 with x-ratelimit-remaining 0: $limited; holds cause=status $holds"
    sleep 6
    again=$(get "/fake/forbidden/gh/0/5/1?status=403")
    times=$(asked /forbidden/gh/0/5/1)
    echo "  after the hold: $again; the upstream asked $times times"
    if [ "${limited%% *}" = 503 ] && [ "${limited#* }" != - ] && [ "$holds" = 1 ] &&
      [ "${again%% *}" = 503 ] && [ "$times" = 2 ]; then ok=0; else ok=1; fi
    check "$ok" "ratelimit: a 403 that is a rate limit holds (503, Retry-After) and is asked again after, never remembered"
    sleep 6
    refused=$(get "/fake/forbidden/gh/5/5/2?status=403")
    next=$(get "/fake/forbidden/plain/9/0/3")
    echo "  403 with requests left: $refused (the generic protocol's answer); the next miss: $next"
    if [ "${refused%% *}" != 503 ] && [ "${next%% *}" = 200 ]; then ok=0; else ok=1; fi
    check "$ok" "ratelimit: a 403 with requests left is the protocol's to answer, and holds nothing"
    ;;

  github)
    fresh
    listing=$(get "/gh/repos/$REPO/releases?per_page=1")
    direct=$(on_server <<'EOF'
curl -sS -o /dev/null -D - https://api.github.com/rate_limit | tr -d '\r' | grep -i '^x-ratelimit-'
EOF
)
    m=$(metrics)
    gauge=$(grep '^cachedaddy_upstream_rate_limit_remaining{' <<<"$m" | grep 'cache="gh"')
    holds=$(metric_sum cachedaddy_upstream_holds_total 'cache="gh"' <<<"$m")
    echo "  GET /repos/$REPO/releases?per_page=1 through the cache: $listing"
    echo "  api.github.com/rate_limit asked directly from the server:"
    awk '{ print "    " $0 }' <<<"$direct"
    echo "  the cache's gauge:"
    awk '{ print "    " $0 }' <<<"$gauge"
    echo "  holds of the gh cache: $holds"
    # Either the listing was served and the fields read, or the address's 60 were already spent
    # and the 403 held the API.
    ok=1
    if [ "${listing%% *}" = 200 ]; then
      if grep -q 'source="headers"' <<<"$gauge" && grep -q 'source="budget"' <<<"$gauge"; then ok=0; fi
    elif [ "${listing%% *}" = 503 ] && [ "$holds" -ge 1 ]; then
      ok=0
    fi
    check "$ok" "ratelimit: api.github.com's x-ratelimit-remaining read into the gauge, beside the budget"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" "$DIR" "$FAKE_PORT" <<'EOF'
set -eu
unit=$1 data=$2 dir=$HOME/$3 fake=$4
pkill -f "ratelimit-upstream.py $fake" || true
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
if [ -d "$dir" ]; then rm -r -- "$dir"; fi
echo "  stopped the fake upstream and $unit, deleted $data and $dir"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "ratelimit: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
