#!/usr/bin/env bash
# The cpan cache with real clients: cpanm (from the client's distribution) and cpm (installed
# through the cache) installing modules and their dependencies from CPAN through its own unit on
# the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_CPAN_UNIT with its own user, configuration (CPAN at
#             /cpan, every default) and data directory; plain HTTP on E2E_CPAN_PORT; starts it on
#             an empty store.
#   client    installs cpanminus, Module::Signature (for cpanm --verify) and a compiler from the
#             client's distribution (E2E_CPAN_APT), under the client lock.
#   direct    cpanm --from E2E_CPAN_UPSTREAM of E2E_CPAN_MODULES into an empty local::lib,
#             saving every distribution: the sha256 of each is what the cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   install   cpanm --from the cache --verify (every distribution checked by cpanm against its
#             author's CHECKSUMS, read through the cache), with http_proxy and https_proxy at a
#             closed port so cpanm reaches nothing but the cache: cold, then warm (nothing
#             fetched upstream); the distributions equal to the direct run's; every module loads.
#   parallel  on an empty store, E2E_CPAN_PARALLEL cpanm --verify runs at once, each into its own
#             local::lib: every object fetched upstream once.
#   cpm       on an empty store, cpm installed through the cache (cpanm, no --verify), then
#             `cpm install --resolver 02packages,<cache>` of the set into an empty local::lib,
#             reaching only the cache; its distributions equal to the direct run's. Neither client
#             asked for a CHECKSUMS, yet E2E_CPAN_AUTHOR's is then a hit: the cache fetched it
#             itself to verify that author's distributions.
#   extras    indexes and CHECKSUMS byte for byte equal to upstream's; 404 for paths outside the
#             layout and 405 for a write, without asking upstream.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server and the client, curl and jq on the client.
# Usage: cpan.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CPAN_UNIT:-cachedaddy-cpan}
E2E_ADMIN=${E2E_CPAN_ADMIN:-127.0.0.1:28254}
# The run's logs and checks name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-cpan}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CPAN_PORT:-18254}
HOST=${E2E_CPAN_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/cpan"
UPSTREAM=${E2E_CPAN_UPSTREAM:-https://www.cpan.org}
DIR=${E2E_CPAN_CLIENT_DIR:-e2e-cpan} # on the client, under its home
APT=${E2E_CPAN_APT:-cpanminus libmodule-signature-perl make gcc}
# The modules installed; their dependencies come along. Pure Perl, so the runs are about fetching.
MODULES=${E2E_CPAN_MODULES:-Moo Path::Tiny Try::Tiny JSON::MaybeXS Type::Tiny Getopt::Long::Descriptive}
# The author directory whose CHECKSUMS `extras` reads (one of the set's distributions').
AUTHOR=${E2E_CPAN_AUTHOR:-H/HA/HAARG}
PARALLEL=${E2E_CPAN_PARALLEL:-16}
# A lock on the client that memory-heavy steps (client, install, parallel, cpm) hold, when shared.
CLIENT_LOCK=${E2E_CPAN_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { metrics | metric_sum http_client_request_duration_seconds_count 'cache="cpan"'; }
upstream_bytes() { metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="cpan"'; }

# Writes the unit's configuration and (re)starts it on its store.
configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 upstream=$5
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
name = "cpan"
type = "cpan"
hosts = ["$host"]

[[cache.repository]]
path = "/cpan"
upstream = "$upstream"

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

# One cpanm run on the client in a fresh work directory below the client dir, under the client
# lock: the set into an empty local::lib with an empty cpanm home, every distribution saved and
# its sha256 listed in <run>.sha256, then each module loaded. Through the cache, cpanm reaches
# nothing else (its proxies point at a closed port). Arguments: the run's name, `direct` or the
# cache's URL, extra cpanm options.
cpanm_run() {
  on_client "$DIR" "$1" "$2" "$UPSTREAM" "$MODULES" "$3" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 via=$3 upstream=$4 modules=$5 options=$6 lock=$7
mkdir -p "$base" && cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
mirror=$upstream
if [ "$via" != direct ]; then
  mirror=$via
  host=${via#*://} && host=${host%%[:/]*}
  export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host
fi
export PERL_CPANM_HOME=$work/home
start=$(date +%s.%N)
# shellcheck disable=SC2086 # the option and module lists split on purpose
flock "$lock" cpanm --from "$mirror" $options -L "$work/local" --save-dists "$work/dists" $modules \
  >"$base/$run.log" 2>&1 || { tail -30 "$base/$run.log"; tail -40 "$work"/home/build.log; exit 1; }
end=$(date +%s.%N)
for module in $modules; do
  perl -I"$work/local/lib/perl5" -M"$module" -e 1 || { echo "  $module does not load"; exit 1; }
done
(cd "$work/dists" && find . -type f -printf '%P\n' | sort | xargs -r sha256sum) >"$base/$run.sha256"
printf '  %s: %.1f s, %s distributions, %s KB; %s\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$base/$run.sha256")" "$(du -sk "$work/dists" | cut -f1)" "$(tail -1 "$base/$run.log")"
verified=$(grep -c 'Checksum for .* Verified' "$work/home/build.log" || true)
[ "$verified" -gt 0 ] && echo "  cpanm verified $verified distributions against their CHECKSUMS"
rm -r -- "$work"
EOF
}

# Compares a run's sha256 list with another's on the client.
same_files() { # <run> <reference run>
  on_client "$DIR" "$1" "$2" <<'EOF'
set -eu
cd "$HOME/$1"
if cmp -s "$3.sha256" "$2.sha256"; then echo "  every distribution's sha256 equals the $3 run's"; else
  echo "  distributions differ from the $3 run's:"; diff "$3.sha256" "$2.sha256" | head; exit 1
fi
EOF
}

# cpm installed through the cache with cpanm, then the set installed with cpm from the cache
# alone; each archive it shares with the direct run must be the same bytes.
cpm_run() {
  on_client "$DIR" "$BASE" "$MODULES" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 modules=$3 lock=$4
host=${cache#*://} && host=${host%%[:/]*}
export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host
cd "$base"
for d in tools work-cpm; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
export PERL_CPANM_HOME=$base/tools/home
flock "$lock" cpanm --from "$cache" --notest -L "$base/tools" App::cpm >cpm-install.log 2>&1 ||
  { tail -30 cpm-install.log; exit 1; }
export PERL5LIB=$base/tools/lib/perl5 HOME=$base/work-cpm/home
mkdir -p "$HOME"
echo "  $("$base/tools/bin/cpm" --version | head -1)"
start=$(date +%s.%N)
# shellcheck disable=SC2086 # the module list splits on purpose
flock "$lock" "$base/tools/bin/cpm" install --no-test -L "$base/work-cpm/local" \
  --resolver "02packages,$cache" $modules >cpm.log 2>&1 || { tail -30 cpm.log; exit 1; }
end=$(date +%s.%N)
printf '  cpm install: %.1f s; %s\n' "$(echo "$end - $start" | bc)" "$(tail -1 cpm.log)"
for module in $modules; do
  perl -I"$base/work-cpm/local/lib/perl5" -M"$module" -e 1 || { echo "  $module does not load"; exit 1; }
done
# cpm keeps each archive it fetched in its work directory, by file name.
(cd "$HOME"/.perl-cpm/work/* && find . -maxdepth 1 -type f -name '*.tar.gz' -printf '%P\n' | sort |
  xargs -r sha256sum) >cpm.sha256
same=0 other=0 missing=0
while read -r sum file; do
  if grep -q "/$file\$" direct.sha256; then
    if grep -q "^$sum  .*/$file\$" direct.sha256; then same=$((same + 1)); else
      echo "  $file differs from the direct run's"; missing=1
    fi
  else
    other=$((other + 1))
  fi
done <cpm.sha256
echo "  archives cpm fetched: $same equal to the direct run's, $other the direct run did not need"
[ "$same" -gt 0 ] || missing=1
rm -r -- "$base/work-cpm"
exit "$missing"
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
  lines=$(access_since "$since" | jq -c 'select(.cache == "cpan")')
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1024 )) KB); by kind, result and status:"
  jq -r '(.path | if test("/modules/") then "index" elif test("/CHECKSUMS$") then "checksums"
      elif test("/authors/id/") then "distribution" else . end)
      + " " + .result + " " + (.status | tostring)' <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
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
Description=cachedaddy cpan end-to-end cache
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
    check $? "cpan: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$APT" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 apt=$2 lock=$3
# shellcheck disable=SC2086 # the package list splits on purpose
flock "$lock" sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $apt curl jq bc >/dev/null
mkdir -p "$base"
echo "  $(cpanm --version | head -1); $(perl -e 'print "perl $^V"')"
EOF
    check $? "cpan: cpanminus installed on the client"
    ;;

  direct)
    cpanm_run direct direct "--notest"
    check $? "cpan: the set installed directly from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "cpan: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- cpanm_run cold "$BASE" "--notest --verify"
    check $? "cpan: cold cpanm --verify through the cache, every module loaded"
    cold=$FETCHED
    same_files cold direct
    check $? "cpan: the cold run's distributions equal the direct run's"
    measured warm -- cpanm_run warm "$BASE" "--notest --verify"
    warm=$?
    check "$warm" "cpan: warm cpanm --verify through the cache"
    same_files warm direct
    check $? "cpan: the warm run's distributions equal the direct run's"
    [ "$warm" = 0 ] && [ "$FETCHED" = 0 ]
    check $? "cpan: the warm run fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$MODULES" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 modules=$4 lock=$5
host=${cache#*://} && host=${host%%[:/]*}
cd "$base"
exec 9>"$lock"
flock 9
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  # shellcheck disable=SC2086 # the module list splits on purpose
  (export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host PERL_CPANM_HOME=$work/home &&
    cpanm --from "$cache" --notest --verify -L "$work/local" --save-dists "$work/dists" $modules) >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
flock -u 9
printf '  %s parallel cold cpanm --verify: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/dists" && find . -type f -printf '%P\n' | sort | xargs -r sha256sum) >"par-$i.sha256"
  if cmp -s direct.sha256 "par-$i.sha256"; then :; else
    echo "  run $i: distributions differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
[ "$fail" = 0 ] && echo "  every run's distributions equal the direct run's"
exit "$fail"
EOF
    check $? "cpan: $PARALLEL parallel cold cpanm --verify succeeded, each with distributions equal to the direct run's"
    lines=$(access_since "$since" | jq -c 'select(.cache == "cpan")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    fetched=$(($(upstream_fetches) - before))
    echo "  requests $(wc -l <<<"$lines"), upstream $fetched ($(( ($(upstream_bytes) - bytes) / 1024 )) KB), distinct paths $distinct"
    # Every path (indexes, distributions, the CHECKSUMS cpanm and the cache both read) once.
    [ "$distinct" -gt 0 ] && [ "$fetched" = "$distinct" ]
    check $? "cpan: one upstream fetch per object under $PARALLEL parallel cpanm runs"
    ;;

  cpm)
    fresh_store
    measured cpm -- cpm_run
    check $? "cpan: cpm --resolver 02packages through the cache installed the set; its distributions equal the direct run's"
    after=$(upstream_fetches)
    on_client "$BASE" "$AUTHOR" <<'EOF'
curl -fsS -o /dev/null "$1/authors/id/$2/CHECKSUMS"
EOF
    ok=$?
    [ "$ok" = 0 ] && [ "$(upstream_fetches)" = "$after" ]
    check $? "cpan: $AUTHOR's CHECKSUMS, which no client asked for, is a hit: the cache read it to verify that author's distributions"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$BASE" "$UPSTREAM" "$AUTHOR" <<'EOF'
set -euo pipefail
cache=$1 upstream=$2 author=$3
fail=0
for path in modules/02packages.details.txt.gz modules/03modlist.data.gz authors/01mailrc.txt.gz "authors/id/$author/CHECKSUMS"; do
  mine=$(curl -fsS "$cache/$path" | sha256sum | cut -d' ' -f1)
  theirs=$(curl -fsS "$upstream/$path" | sha256sum | cut -d' ' -f1)
  [ "$mine" = "$theirs" ] && echo "  $path: equal to upstream's" || { echo "  $path differs"; fail=1; }
done
exit "$fail"
EOF
    check $? "cpan: indexes and CHECKSUMS byte for byte equal to upstream's"
    after=$(upstream_fetches)
    on_client "$BASE" <<'EOF'
set -u
cache=$1
listing=$(curl -s -o /dev/null -w '%{http_code}' "$cache/authors/id/M/MI/")
source=$(curl -s -o /dev/null -w '%{http_code}' "$cache/src/5.0/perl-5.40.1.tar.gz")
write=$(curl -s -o /dev/null -w '%{http_code}' -X PUT --data x "$cache/modules/02packages.details.txt.gz")
echo "  a directory: $listing, src/: $source, PUT: $write"
[ "$listing" = 404 ] && [ "$source" = 404 ] && [ "$write" = 405 ]
EOF
    ok=$?
    [ "$ok" = 0 ] && [ "$(upstream_fetches)" = "$after" ]
    check $? "cpan: 404 outside the layout and 405 for a write, without asking upstream"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "cpan: $E2E_UNIT uninstalled"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
