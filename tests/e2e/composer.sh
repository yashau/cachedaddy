#!/usr/bin/env bash
# The composer cache with real clients: Composer resolving and installing a small project's
# dependency tree (laravel/framework and friends) from Packagist through its own unit on the
# server, so it can run beside the other e2e caches.
#   setup     installs the binary as unit E2E_COMPOSER_UNIT with its own user, configuration (two
#             caches: Packagist at /composer, and at /composer-offline with the online endpoints
#             refused) and data directory; plain HTTP on E2E_COMPOSER_PORT; starts it on an
#             empty store.
#   client    installs PHP's CLI from the distribution's archive and Composer's versioned phar,
#             its sha256 checked, in a client directory, and writes the project.
#   direct    `composer update` straight from Packagist with an empty COMPOSER_HOME and cache:
#             the composer.lock it writes and the sha256 of every archive are what the cached
#             runs must equal.
#   fresh     restarts the unit on an empty store.
#   install   through the cache, each with an empty COMPOSER_HOME and cache: cold (`composer
#             update`, resolving: its lock must equal the direct run's but for the URLs that name
#             the cache), then warm (`composer install` from that lock, nothing fetched upstream).
#   parallel  on an empty store, E2E_COMPOSER_PARALLEL `composer update` runs at once, each with
#             its own COMPOSER_HOME and cache: upstream fetches counted against the objects.
#   revalidate one COMPOSER_HOME resolving twice: the second revalidates every metadata file
#             with If-Modified-Since, answered 304 by the cache.
#   extras    `composer search`, `composer audit` (the advisory API's POST), the offline cache
#             (resolving with the online endpoints refused), a missing package, and which hosts
#             the locks name.
#   stop      stops and disables the unit and deletes its data directory.
# Needs sudo on the server and the client; curl and jq on both. Usage: composer.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_COMPOSER_UNIT:-cachedaddy-composer}
E2E_ADMIN=${E2E_COMPOSER_ADMIN:-127.0.0.1:28108}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_COMPOSER_PORT:-18108}
HOST=${E2E_COMPOSER_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/composer"
OFFLINE="http://$HOST:$PORT/composer-offline"
DIR=${E2E_COMPOSER_CLIENT_DIR:-e2e-composer} # on the client, under its home
COMPOSER_VERSION=${E2E_COMPOSER_VERSION:-2.11.3}
COMPOSER_SHA256=${E2E_COMPOSER_SHA256:-04f8b003da4e3a2459056591fbfebd02b4dc3e5adeb158616b90cf55a65113ec}
# The project's requirements, as composer.json's `require`.
REQUIRE=${E2E_COMPOSER_REQUIRE:-'{"laravel/framework": "^12.0", "guzzlehttp/guzzle": "^7.9", "monolog/monolog": "^3.9"}'}
PARALLEL=${E2E_COMPOSER_PARALLEL:-16}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="composer"'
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

# Runs Composer in the client directory with an empty COMPOSER_HOME and cache of its own and
# prints its time; compares the lock and the archives with the direct run's. Arguments: the
# run's name, the repository (`direct` for Packagist itself, else the cache's URL), and `update`
# (resolve, writing a lock) or `install:<lock>` (install from the run <lock>'s lock).
composer_run() {
  on_client "$DIR" "$1" "$2" "$3" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 repo=$3 mode=$4
cd "$base"
home=$base/home-$run work=$base/work-$run
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp project/composer.json "$work/"
export COMPOSER_HOME=$home COMPOSER_CACHE_DIR=$home/cache COMPOSER_NO_INTERACTION=1
if [ "$repo" != direct ]; then
  php composer.phar config -g secure-http false
  php composer.phar config -g repos.packagist composer "$repo"
fi
args=(--no-scripts --no-plugins --no-autoloader --no-progress --ignore-platform-reqs)
case $mode in
update) command=update ;;
install:*) command=install; cp "${mode#install:}.lock" "$work/composer.lock" ;;
esac
start=$(date +%s.%N)
(cd "$work" && php "$base/composer.phar" "$command" "${args[@]}" 2>"$base/$run.err" >/dev/null) ||
  { tail -20 "$base/$run.err"; exit 1; }
end=$(date +%s.%N)
# The archives Composer downloaded, by package: its cache names each file by the sha1 of its URL.
(cd "$home/cache/files" && find . -type f -exec sha256sum {} + |
  sed -E 's| \./([^/]+/[^/]+)/[^/]+$| \1|' | sort -k2) >"$run.sha256"
cp "$work/composer.lock" "$run.lock"
printf '  %s: %.1f s, %s packages, %s archives, %s MB\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(jq '.packages | length' "$run.lock")" "$(wc -l <"$run.sha256")" "$(du -sm "$home/cache/files" | cut -f1)"
grep -i 'warning\|failed' "$base/$run.err" | sort | uniq -c | head -5 | sed 's/^ */  composer: /' || true
if [ "$repo" != direct ]; then
  if cmp -s direct.sha256 "$run.sha256"; then
    echo "  every archive's sha256 equals the direct run's"
  else
    echo "  archives differ from the direct run's:"; diff direct.sha256 "$run.sha256" | head; exit 1
  fi
  # The lock with the URLs that name the cache (dist.url, notification-url) taken out.
  norm='del(.packages[].dist.url, .packages[]."notification-url", ."packages-dev"[]?.dist.url, ."packages-dev"[]?."notification-url")'
  if diff <(jq -S "$norm" direct.lock) <(jq -S "$norm" "$run.lock") >/dev/null; then
    echo "  composer.lock equals the direct run's but for the dist URLs and notification-url"
  else
    echo "  composer.lock differs from the direct run's:"
    diff <(jq -S "$norm" direct.lock) <(jq -S "$norm" "$run.lock") | head -20; exit 1
  fi
  echo "  dist hosts in the lock: $(jq -r '.packages[].dist.url' "$run.lock" | cut -d/ -f3 | sort | uniq -c | tr '\n' ' ')"
fi
rm -r -- "$home" "$work"
EOF
}

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before since after lines ok
  shift 2
  before=$(upstream_fetches)
  since=$(server_now)
  "$@"
  ok=$?
  after=$(upstream_fetches)
  lines=$(access_since "$since" | jq -c 'select(.cache == "composer")')
  FETCHED=$((after - before))
  # Fetches of metadata and archives, not counting the online endpoints passed through (each
  # run's install notification) or the filter list's summary, which only `install` reads.
  STORED=$(jq -r 'select(.result == "miss" and (.path | test("^/composer/(p2|dists)/"))) | .path' <<<"$lines" | grep -c .)
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED; by kind and result:"
  jq -r '(.path | split("/")[2]) + " " + .result + " " + (.status | tostring)' \
    <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5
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

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"
max_connections = 1024

[[cache]]
name = "composer"
type = "composer"
hosts = ["$host"]
path_prefix = "/composer"

[[cache]]
name = "composer-offline"
type = "composer"
hosts = ["$host"]
path_prefix = "/composer-offline"
online = "refuse"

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
Description=cachedaddy composer end-to-end cache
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
    check $? "composer: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$COMPOSER_VERSION" "$COMPOSER_SHA256" "$REQUIRE" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 sha=$3 require=$4
mkdir -p "$base/project"
cd "$base"
# PHP's CLI with the extensions Composer uses (curl for parallel downloads, zip to unpack).
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q php-cli php-curl php-zip php-mbstring php-xml unzip >/dev/null
php --version | head -1
if ! echo "$sha  composer.phar" | sha256sum -c --status >/dev/null 2>&1; then
  curl -fsSL -o composer.phar "https://getcomposer.org/download/$version/composer.phar"
  echo "$sha  composer.phar" | sha256sum -c --quiet
fi
php composer.phar --version 2>/dev/null
jq -n --argjson require "$require" \
  '{name: "e2e/composer", type: "project", require: $require, config: {"audit": {"block-insecure": false}}}' \
  >project/composer.json
echo "  project written: $(jq '.require | length' project/composer.json) requirements"
EOF
    check $? "composer: PHP and Composer $COMPOSER_VERSION (sha256 checked) installed, project written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.lock direct.sha256
EOF
    composer_run direct direct update
    check $? "composer: the project resolved and installed directly from Packagist"
    ;;

  fresh)
    fresh_store
    check $? "composer: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- composer_run cold "$BASE" update
    check $? "composer: cold update through the cache, lock and archives equal to the direct run's"
    cold=$FETCHED
    measured warm -- composer_run warm "$BASE" install:cold
    check $? "composer: warm install from the cache's lock, archives equal to the direct run's"
    [ "$STORED" = 0 ]
    check $? "composer: the warm install fetched no metadata or archive upstream ($STORED; all upstream $FETCHED; cold $cold)"
    measured rewarm -- composer_run rewarm "$BASE" update
    check $? "composer: warm update (resolving again) through the cache"
    [ "$STORED" = 0 ]
    check $? "composer: the warm update inside the metadata TTL fetched no metadata or archive upstream ($STORED; all upstream $FETCHED)"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 repo=$3
cd "$base"
for i in $(seq 1 "$n"); do
  for path in "home-par-$i" "work-par-$i"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
  mkdir -p "home-par-$i" "work-par-$i"
  cp project/composer.json "work-par-$i/"
  COMPOSER_HOME=$base/home-par-$i php composer.phar config -g secure-http false 2>/dev/null
  COMPOSER_HOME=$base/home-par-$i php composer.phar config -g repos.packagist composer "$repo" 2>/dev/null
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  (cd "work-par-$i" && COMPOSER_HOME="$base/home-par-$i" COMPOSER_CACHE_DIR="$base/home-par-$i/cache" \
    COMPOSER_NO_INTERACTION=1 php "$base/composer.phar" update --no-scripts --no-plugins \
    --no-autoloader --no-progress --ignore-platform-reqs) >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold composer update runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
norm='del(.packages[].dist.url, .packages[]."notification-url", ."packages-dev"[]?.dist.url, ."packages-dev"[]?."notification-url")'
for i in $(seq 1 "$n"); do
  (cd "home-par-$i/cache/files" 2>/dev/null && find . -type f -exec sha256sum {} + |
    sed -E 's| \./([^/]+/[^/]+)/[^/]+$| \1|' | sort -k2) >"par-$i.sha256" || true
  cmp -s direct.sha256 "par-$i.sha256" || { echo "  run $i: archives differ"; tail -5 "par-$i.log"; fail=1; }
  diff <(jq -S "$norm" direct.lock) <(jq -S "$norm" "work-par-$i/composer.lock") >/dev/null ||
    { echo "  run $i: lock differs"; fail=1; }
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "home-par-$i" "work-par-$i"
done
exit "$fail"
EOF
    check $? "composer: $PARALLEL parallel cold composer update runs succeeded, each equal to the direct run"
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "composer")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    notfound=$(jq -r 'select(.status == 404) | .path' <<<"$lines" | sort -u | wc -l)
    passed=$(jq -r 'select(.result == "pass") | .path' <<<"$lines" | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)), distinct objects fetched $distinct, misses $misses, distinct 404s $notfound, passed through $passed"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] &&
      [ "$((after - before))" -le "$((distinct + notfound + passed))" ]
    check $? "composer: one upstream fetch per object under $PARALLEL parallel runs"
    ;;

  revalidate)
    resolve_twice() {
      on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 repo=$2
cd "$base"
home=$base/home-revalidate work=$base/work-revalidate
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp project/composer.json "$work/"
export COMPOSER_HOME=$home COMPOSER_CACHE_DIR=$home/cache COMPOSER_NO_INTERACTION=1
php composer.phar config -g secure-http false 2>/dev/null
php composer.phar config -g repos.packagist composer "$repo" 2>/dev/null
for run in 1 2; do
  start=$(date +%s.%N)
  (cd "$work" && php "$base/composer.phar" update --no-install --no-scripts --no-plugins \
    --ignore-platform-reqs >/dev/null 2>&1)
  printf '  resolution %s: %.1f s\n' "$run" "$(echo "$(date +%s.%N) - $start" | bc)"
done
rm -r -- "$home" "$work"
EOF
    }
    measured revalidate -- resolve_twice
    check $? "composer: two resolutions with one COMPOSER_HOME"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" "$OFFLINE" <<'EOF'
set -euo pipefail
base=$HOME/$1 repo=$2 offline=$3
cd "$base"
fail=0
root=$(curl -fsS "$repo/packages.json")
echo "  packages.json: $(jq -c '{"metadata-url", search, "notify-batch", "providers-api", "security-advisories", filter}' <<<"$root")"
[ "$(jq -r '."metadata-url"' <<<"$root")" = "$repo/p2/%package%.json" ] || fail=1
grep -q 'packagist\.org' <<<"$root" && { echo "  packages.json still names packagist.org"; fail=1; }
home=$base/home-extras work=$base/work-extras
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp project/composer.json "$work/"
cp cold.lock "$work/composer.lock"
export COMPOSER_HOME=$home COMPOSER_CACHE_DIR=$home/cache COMPOSER_NO_INTERACTION=1
php composer.phar config -g secure-http false 2>/dev/null
php composer.phar config -g repos.packagist composer "$repo" 2>/dev/null
php composer.phar search --only-name monolog 2>/dev/null | head -2 | sed 's/^/  search: /' || fail=1
(cd "$work" && php "$base/composer.phar" audit --locked --format=plain 2>&1 | tail -3 | sed 's/^/  audit: /')
code=$(curl -sS -o /dev/null -w '%{http_code}' "$repo/p2/e2e-nobody/no-such-package.json")
echo "  a missing package: $code"; [ "$code" = 404 ] || fail=1
code=$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$repo/p2/monolog/monolog.json")
echo "  a POST to metadata: $code"; [ "$code" = 405 ] || fail=1
# The offline cache: no online endpoint in packages.json, and Composer still resolves and audits.
root=$(curl -fsS "$offline/packages.json")
echo "  offline packages.json: $(jq -c . <<<"$root" | head -c 400)"
php composer.phar config -g repos.packagist composer "$offline" 2>/dev/null
rm -r -- "$home/cache"
(cd "$work" && rm composer.lock && php "$base/composer.phar" update --no-install --no-scripts \
  --no-plugins --ignore-platform-reqs 2>&1 | tail -2 | sed 's/^/  offline update: /') || fail=1
(cd "$work" && php "$base/composer.phar" audit --locked 2>&1 | tail -2 | sed 's/^/  offline audit: /')
php composer.phar search monolog 2>&1 | tail -1 | sed 's/^/  offline search: /'
for lock in direct cold; do
  echo "  $lock.lock dist hosts: $(jq -r '.packages[].dist.url' "$lock.lock" | cut -d/ -f3 | sort | uniq -c | tr '\n' ' ')"
done
rm -r -- "$home" "$work"
exit "$fail"
EOF
    check $? "composer: packages.json, search, audit, a missing package, the offline cache"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
