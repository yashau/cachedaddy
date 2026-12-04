#!/usr/bin/env bash
# The hex cache with real clients: Mix fetching a Phoenix project's packages and rebar3 an Erlang
# project's from Hex.pm through its own unit on the server, so it runs beside the other e2e
# caches.
#   setup     installs the binary as unit E2E_HEX_UNIT with its own user, configuration (Hex.pm
#             at /hex, every default but package_ttl, E2E_HEX_PACKAGE_TTL; the same at /hex-held
#             with min_age = E2E_HEX_MIN_AGE) and data directory; plain HTTP on E2E_HEX_PORT;
#             starts it on an empty store.
#   client    installs Erlang, Elixir and rebar3 with mise at the pinned versions E2E_HEX_ERLANG,
#             E2E_HEX_ELIXIR and E2E_HEX_REBAR (Erlang is built from source: build-essential,
#             libncurses-dev and libssl-dev from apt), and writes the Mix and rebar3 projects.
#   direct    `mix local.hex` and `mix deps.get` straight from Hex.pm, each with an empty Hex
#             and Mix home: the mix.lock and the sha256 of every tarball are what the cached runs
#             must equal.
#   fresh     restarts the unit on an empty store.
#   install   `mix local.hex` and `mix deps.get` through the cache (HEX_MIRROR), each with an
#             empty Hex and Mix home and HTTPS_PROXY at a closed port, so Mix reaches nothing but
#             the cache: cold (resolving without a lockfile: its mix.lock must equal the direct
#             run's), then warm (the direct run's lock; nothing fetched upstream).
#   rebar     rebar3 resolving and fetching the Erlang project's packages, directly and through
#             the cache (HEX_CDN), each with an empty rebar3 cache: the same rebar.lock and
#             tarballs.
#   parallel  on an empty store, E2E_HEX_PARALLEL `mix deps.get` at once with the direct run's
#             lock, each with its own Hex home: every object fetched upstream once.
#   rootkeys  Hex built from E2E_HEX_MAIN_REF (a commit of Hex that verifies the registry with
#             Hex.pm's root keys, its key lists and the signed x-hex-freshness header) fetching
#             the project through the cache.
#   extras    registry files, key lists and a tarball byte for byte equal to Hex.pm's, with
#             x-hex-freshness; a build of Hex verified against its list; 404 for an
#             organization's repository and 405 for a write, without asking upstream.
#   minage    through /hex-held: a locked package released within E2E_HEX_MIN_AGE is refused
#             (404) and an older one served; `mix deps.get` of the lock fails at that tarball.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server and the client, curl, jq and git on the client.
# Usage: hex.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_HEX_UNIT:-cachedaddy-hex}
E2E_ADMIN=${E2E_HEX_ADMIN:-127.0.0.1:28201}
# The run's logs and checks name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-hex}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_HEX_PORT:-18201}
HOST=${E2E_HEX_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/hex"
HELD="http://$HOST:$PORT/hex-held"
DIR=${E2E_HEX_CLIENT_DIR:-e2e-hex} # on the client, under its home
ERLANG=${E2E_HEX_ERLANG:-28.5.0.9}
ELIXIR=${E2E_HEX_ELIXIR:-1.19.7-otp-28}
REBAR=${E2E_HEX_REBAR:-3.28.0}
# A commit of Hex's main branch that verifies with root keys (Hex 2.8.0-dev).
MAIN_REF=${E2E_HEX_MAIN_REF:-b4382ed5aa4a6dd86b2e28fbb14335084d25b334}
# The Mix project's dependencies, as mix.exs lists them.
DEPS=${E2E_HEX_DEPS:-'{:phoenix, "~> 1.8"},
      {:phoenix_live_view, "~> 1.1"},
      {:phoenix_ecto, "~> 4.6"},
      {:ecto_sql, "~> 3.13"},
      {:postgrex, ">= 0.0.0"},
      {:bandit, "~> 1.5"},
      {:swoosh, "~> 1.16"},
      {:req, "~> 0.5"},
      {:jason, "~> 1.4"}'}
# The rebar3 project's dependencies, as rebar.config lists them.
REBAR_DEPS=${E2E_HEX_REBAR_DEPS:-'cowboy, jsx, hackney, recon'}
PARALLEL=${E2E_HEX_PARALLEL:-16}
PACKAGE_TTL=${E2E_HEX_PACKAGE_TTL:-15m}
MIN_AGE=${E2E_HEX_MIN_AGE:-30d}
# A lock on the client that memory-heavy steps (client, parallel) hold, when it is shared.
CLIENT_LOCK=${E2E_HEX_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { metrics | metric_sum http_client_request_duration_seconds_count 'cache="hex'; }
upstream_bodies() {
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="hex.*http_response_status_code="200"'
}
upstream_bytes() { metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="hex'; }

# Writes the unit's configuration and (re)starts it on its store.
configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$PACKAGE_TTL" "$MIN_AGE" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 ttl=$5 age=$6
user=$unit
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"
max_connections = 1024

[[cache]]
name = "hex"
type = "hex"
hosts = ["$host"]
path_prefix = "/hex"
package_ttl = "$ttl"

[[cache]]
name = "hex-held"
type = "hex"
hosts = ["$host"]
path_prefix = "/hex-held"
min_age = { age = "$age" }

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
sudo systemctl restart "$unit"
EOF
  wait_ready
}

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

# Runs `mix local.hex` and `mix deps.get` in a copy of the Mix project with an empty Hex and Mix
# home and prints its time; checks the tarballs and the mix.lock against the direct run's.
# Arguments: the run's name, `direct` or the cache's URL, and `resolve` (no lockfile) or
# `frozen` (the direct run's lock).
deps_get() {
  on_client "$DIR" "$1" "$2" "$3" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 via=$3 mode=$4
cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp mix.exs "$work/"
[ "$mode" = frozen ] && cp direct.lock "$work/mix.lock"
# mise sets MIX_HOME and MIX_ARCHIVES to the Elixir install; each run has its own.
export HEX_HOME=$work/hex-home MIX_HOME=$work/mix-home MIX_ARCHIVES=$work/mix-home/archives
if [ "$via" != direct ]; then
  # Mix reaches nothing but the cache: Hex.pm and the builds host are behind a closed proxy.
  export HEX_MIRROR=$via HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
fi
cd "$work"
start=$(date +%s.%N)
{ mise exec -- mix local.hex --force && mise exec -- mix deps.get; } >"$base/$run.log" 2>&1 ||
  { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
(cd "$HEX_HOME/packages/hexpm" && sha256sum -- *.tar | sort -k2) >"$base/$run.sha256"
cp mix.lock "$base/$run.lock"
printf '  %s: %.1f s, %s tarballs, %s KB; Hex %s\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$base/$run.sha256")" "$(du -sk "$HEX_HOME/packages/hexpm" | cut -f1)" \
  "$(ls "$MIX_HOME/archives" | tr '\n' ' ')"
cd "$base"
if [ "$via" != direct ]; then
  if cmp -s direct.sha256 "$run.sha256"; then echo "  every tarball's sha256 equals the direct run's"; else
    echo "  tarballs differ from the direct run's:"; diff direct.sha256 "$run.sha256" | head; exit 1
  fi
  if cmp -s direct.lock "$run.lock"; then echo "  mix.lock equals the direct run's"; else
    echo "  mix.lock differs from the direct run's:"; diff direct.lock "$run.lock" | head -20; exit 1
  fi
fi
# The Mix home is kept for the parallel runs, which install no Hex of their own.
if [ "$run" = cold ]; then
  if [ -d "$base/mix-home" ]; then rm -r -- "$base/mix-home"; fi
  mv "$MIX_HOME" "$base/mix-home"
fi
rm -r -- "$work"
EOF
}

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before bytes since lines ok
  shift 2
  before=$(upstream_fetches)
  bytes=$(upstream_bytes)
  since=$(server_now)
  "$@"
  ok=$?
  FETCHED=$(($(upstream_fetches) - before))
  lines=$(access_since "$since" | jq -c 'select(.cache == "hex")')
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1024 )) KB); by kind, result and status:"
  jq -r '(.path | sub("^/hex"; "") | if startswith("/tarballs/") then "tarball"
      elif startswith("/packages/") then "package" else . end) + " " + .result + " " + (.status | tostring)' \
    <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy hex end-to-end cache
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
    configure && fresh_store
    check $? "hex: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$ERLANG" "$ELIXIR" "$REBAR" "$DEPS" "$REBAR_DEPS" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 erlang=$2 elixir=$3 rebar=$4 deps=$5 rebar_deps=$6 lock=$7
# What kerl builds Erlang with, and git for `mix archive.install github`.
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential autoconf m4 \
  libncurses-dev libssl-dev unzip git jq bc >/dev/null
mkdir -p "$base" && cd "$base"
printf '[tools]\nerlang = "%s"\nelixir = "%s"\nrebar = "%s"\n' "$erlang" "$elixir" "$rebar" >mise.toml
mise trust -q mise.toml
# Erlang is built from source (kerl): no prebuilt Erlang for every distribution.
flock "$lock" env KERL_BUILD_DOCS=no MAKEFLAGS=-j"$(nproc)" \
  KERL_CONFIGURE_OPTIONS="--without-javac --without-wx --without-odbc" mise install -q
echo "  $(mise exec -- elixir --version | tail -1); $(mise exec -- rebar3 version)"
cat >mix.exs <<MIX
defmodule E2e.MixProject do
  use Mix.Project

  def project, do: [app: :e2e, version: "0.1.0", elixir: "~> 1.15", deps: deps()]

  def application, do: [extra_applications: [:logger]]

  defp deps do
    [
      $deps
    ]
  end
end
MIX
mkdir -p rebar && printf '{deps, [%s]}.\n' "$rebar_deps" >rebar/rebar.config
mkdir -p rebar/src && printf '{application, e2e, [{vsn, "0.1.0"}, {applications, [kernel, stdlib]}]}.\n' \
  >rebar/src/e2e.app.src
echo "  mix.exs and rebar.config written"
EOF
    check $? "hex: Erlang $ERLANG, Elixir $ELIXIR and rebar3 $REBAR installed, projects written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.lock direct.sha256
EOF
    deps_get direct direct resolve
    check $? "hex: the project fetched directly from Hex.pm"
    ;;

  fresh)
    fresh_store
    check $? "hex: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- deps_get cold "$BASE" resolve
    check $? "hex: cold mix local.hex and deps.get through the mirror, mix.lock and tarballs equal to the direct run's"
    cold=$FETCHED
    measured warm -- deps_get warm "$BASE" frozen
    check $? "hex: warm mix local.hex and deps.get through the mirror, tarballs equal to the direct run's"
    [ "$FETCHED" = 0 ]
    check $? "hex: the warm run fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  rebar)
    rebar_run() { # <run> <direct or the cache's URL>
      on_client "$DIR" "$1" "$2" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 via=$3
work=$base/work-rebar-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
cp -r "$base/rebar" "$work"
cd "$work"
export REBAR_CACHE_DIR=$work/cache REBAR_GLOBAL_CONFIG_DIR=$work/config
if [ "$via" != direct ]; then
  export HEX_CDN=$via HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
fi
start=$(date +%s.%N)
mise exec -- rebar3 get-deps >"$base/rebar-$run.log" 2>&1 || { tail -30 "$base/rebar-$run.log"; exit 1; }
end=$(date +%s.%N)
(cd "$REBAR_CACHE_DIR/hex/hexpm/packages" && sha256sum -- *.tar | sort -k2) >"$base/rebar-$run.sha256"
cp rebar.lock "$base/rebar-$run.lock"
printf '  rebar3 %s: %.1f s, %s tarballs\n' "$run" "$(echo "$end - $start" | bc)" "$(wc -l <"$base/rebar-$run.sha256")"
cd "$base" && rm -r -- "$work"
if [ "$via" != direct ]; then
  cmp -s rebar-direct.sha256 "rebar-$run.sha256" || { echo "  tarballs differ"; diff rebar-direct.sha256 "rebar-$run.sha256" | head; exit 1; }
  cmp -s rebar-direct.lock "rebar-$run.lock" || { echo "  rebar.lock differs"; diff rebar-direct.lock "rebar-$run.lock" | head; exit 1; }
  echo "  rebar.lock and every tarball equal to the direct run's"
fi
EOF
    }
    rebar_run direct direct
    check $? "hex: rebar3 get-deps directly from Hex.pm"
    measured rebar3 -- rebar_run cache "$BASE"
    check $? "hex: rebar3 get-deps through the cache (HEX_CDN), rebar.lock and tarballs equal to the direct run's"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    bodies=$(upstream_bodies)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 lock=$4
cd "$base"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work" && cp mix.exs "$work/" && cp direct.lock "$work/mix.lock"
done
exec 9>"$lock"
flock 9
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work" && export HEX_HOME=$work/hex-home MIX_HOME=$base/mix-home \
      MIX_ARCHIVES=$base/mix-home/archives HEX_MIRROR=$cache \
      HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 && mise exec -- mix deps.get) \
    >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
flock -u 9
printf '  %s parallel cold mix deps.get: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/hex-home/packages/hexpm" 2>/dev/null && sha256sum -- *.tar | sort -k2) >"par-$i.sha256" || true
  if cmp -s direct.sha256 "par-$i.sha256"; then :; else
    echo "  run $i: tarballs differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
[ "$fail" = 0 ] && echo "  every run's tarballs equal the direct run's"
exit "$fail"
EOF
    check $? "hex: $PARALLEL parallel cold mix deps.get succeeded, each with tarballs equal to the direct run's"
    lines=$(access_since "$since" | jq -c 'select(.cache == "hex")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    fetched=$(($(upstream_fetches) - before))
    echo "  requests $(wc -l <<<"$lines"), upstream $fetched (bodies $(($(upstream_bodies) - bodies)), $(( ($(upstream_bytes) - bytes) / 1024 )) KB), distinct objects missed $distinct, misses $misses"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$fetched" = "$distinct" ]
    check $? "hex: one upstream fetch per object under $PARALLEL parallel deps.get"
    ;;

  rootkeys)
    before=$(upstream_fetches)
    since=$(server_now)
    on_client "$DIR" "$BASE" "$MAIN_REF" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 ref=$3
work=$base/work-rootkeys
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cp "$base/mix.exs" "$base/direct.lock" "$work/" && mv "$work/direct.lock" "$work/mix.lock"
cd "$work"
export HEX_HOME=$work/hex-home MIX_HOME=$work/mix-home MIX_ARCHIVES=$work/mix-home/archives
# Built from its source on GitHub, directly; then only the cache.
mise exec -- mix archive.install github hexpm/hex ref "$ref" --force >"$base/rootkeys-install.log" 2>&1 ||
  { tail -20 "$base/rootkeys-install.log"; exit 1; }
export HEX_MIRROR=$cache HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
mise exec -- mix hex.info >"$base/rootkeys-info.log" 2>&1
echo "  $(head -1 "$base/rootkeys-info.log")"
mise exec -- mix deps.get >"$base/rootkeys.log" 2>&1 || { tail -30 "$base/rootkeys.log"; exit 1; }
(cd "$HEX_HOME/packages/hexpm" && sha256sum -- *.tar | sort -k2) >"$base/rootkeys.sha256"
cmp -s "$base/direct.sha256" "$base/rootkeys.sha256" || { echo "  tarballs differ"; exit 1; }
echo "  deps.get verified with root keys through the cache; tarballs equal to the direct run's"
cd "$base" && rm -r -- "$work"
EOF
    check $? "hex: Hex $MAIN_REF (root keys, key lists, freshness header) fetched the project through the cache"
    keys=$(access_since "$since" | jq -r 'select(.cache == "hex" and (.path | startswith("/hex/keys/"))) | .path + " " + (.status | tostring)' | sort | uniq -c)
    echo "  key lists:"; printf '%s\n' "$keys" | sed 's/^ */    /'
    grep -q "/hex/keys/signing 200" <<<"$keys" && grep -q "/hex/keys/intermediate 200" <<<"$keys"
    check $? "hex: the key lists were served through the cache"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
fail=0
for path in /packages/jason /keys/signing /keys/intermediate /public_key /tarballs/jason-1.4.4.tar /names; do
  mine=$(curl -fsS "$cache$path" | sha256sum | cut -d' ' -f1)
  theirs=$(curl -fsS "https://repo.hex.pm$path" | sha256sum | cut -d' ' -f1)
  [ "$mine" = "$theirs" ] && echo "  $path: equal to Hex.pm's" || { echo "  $path differs"; fail=1; }
done
fresh=$(curl -fsS -o /dev/null -D - "$cache/packages/jason" | grep -i '^x-hex-freshness:' || true)
echo "  /packages/jason ${fresh:0:60}..."; [ -n "$fresh" ] || fail=1
etag=$(curl -fsS -o /dev/null -D - "$cache/packages/jason" | sed -n 's/^etag: *//Ip' | tr -d '\r')
code=$(curl -sS -o /dev/null -w '%{http_code}' -H "if-none-match: $etag" "$cache/packages/jason")
echo "  /packages/jason with its ETag: $code"; [ "$code" = 304 ] || fail=1
line=$(curl -fsS "$cache/installs/hex.csv" | tail -1)
IFS=, read -r version sum elixir otp <<<"$line"
got=$(curl -fsS "$cache/installs/$elixir/hex-$version-otp-$otp.ez" | sha512sum | cut -d' ' -f1)
echo "  hex-$version-otp-$otp.ez for Elixir $elixir: sha512 as hex.csv names"; [ "$got" = "$sum" ] || fail=1
for path in /repos/acme/packages/secret /registry.ets.gz /packages/no_such_package_e2e; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache$path")
  echo "  $path: $code"; [ "$code" = 404 ] || fail=1
done
code=$(curl -sS -o /dev/null -w '%{http_code}' -X POST --data-binary x "$cache/packages/jason")
echo "  POST /packages/jason: $code"; [ "$code" = 405 ] || fail=1
exit "$fail"
EOF
    check $? "hex: registry files, key lists and tarballs byte for byte; freshness kept; builds verified; refusals"
    echo "  upstream requests: $(($(upstream_fetches) - before))"
    ;;

  minage)
    on_client "$DIR" "$HELD" "$MIN_AGE" <<'EOF'
set -euo pipefail
base=$HOME/$1 held=$2 age=$3
cd "$base"
days=${age%d}
now=$(date +%s)
young="" old=""
# Each locked package's release time, from the Hex API.
while read -r name version; do
  at=$(curl -fsS "https://hex.pm/api/packages/$name/releases/$version" | jq -r '.inserted_at')
  s=$(date -d "$at" +%s)
  if [ $((now - s)) -lt $((days * 86400)) ]; then young="$young $name-$version"; else old="$name-$version"; fi
done < <(grep -o '"[a-z0-9_]*": {:hex, :[a-z0-9_]*, "[^"]*"' direct.lock | sed 's/^"\([^"]*\)": {:hex, :[^,]*, "\([^"]*\)"/\1 \2/')
fail=0
code=$(curl -sS -o /dev/null -w '%{http_code}' "$held/tarballs/$old.tar")
echo "  $old (older than $age): $code"; [ "$code" = 200 ] || fail=1
if [ -z "$young" ]; then echo "  no locked release is younger than $age: nothing to hold"; exit "$fail"; fi
for file in $young; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$held/tarballs/$file.tar")
  echo "  $file (younger than $age): $code"; [ "$code" = 404 ] || fail=1
done
work=$base/work-minage
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cp mix.exs "$work/" && cp direct.lock "$work/mix.lock" && cd "$work"
if HEX_HOME=$work/hex-home MIX_HOME=$base/mix-home MIX_ARCHIVES=$base/mix-home/archives HEX_MIRROR=$held mise exec -- mix deps.get >minage.log 2>&1; then
  echo "  deps.get through /hex-held succeeded"; fail=1
else
  echo "  deps.get through /hex-held: $(grep -m1 -i 'fail\|error\|404' minage.log)"
fi
cd "$base" && rm -r -- "$work"
exit "$fail"
EOF
    check $? "hex: with min_age, a young release's tarball refused, an old one served"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "hex: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
