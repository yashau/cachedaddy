#!/usr/bin/env bash
# The rubygems cache with real clients: Bundler installing a Rails project's gems from
# RubyGems.org through its own unit on the server, so it can run beside the other e2e caches.
#   setup     installs the binary as unit E2E_RUBYGEMS_UNIT with its own user, configuration (one
#             cache, RubyGems.org at /rubygems) and data directory; plain HTTP on
#             E2E_RUBYGEMS_PORT; starts it on an empty store.
#   client    installs Ruby and Bundler from the client's own distribution (apt), with what the
#             gems' native extensions build with, and writes the project's Gemfile.
#   direct    `bundle install` straight from RubyGems.org into an empty Bundler home and path:
#             the Gemfile.lock it writes and the sha256 of every .gem are what the cached runs
#             must equal.
#   fresh     restarts the unit on an empty store.
#   install   `bundle install` through the cache (`mirror.https://rubygems.org`), each into an
#             empty Bundler home and path: cold (resolving without a lockfile: its Gemfile.lock
#             must equal the direct run's), then warm (frozen to the direct run's lock, nothing
#             fetched upstream inside the index TTLs).
#   source    a warm `bundle install` with the cache as the Gemfile's `source`.
#   parallel  on an empty store, E2E_RUBYGEMS_PARALLEL frozen `bundle cache --no-install` at once (every
#             gem resolved and downloaded as `bundle install` does, no extension built), each with
#             its own Bundler home and path: upstream fetches counted against the objects fetched.
#   revalidate one Bundler home installing twice: the second asks /versions from its copy's size
#             with its ETag (a range or 304), and its info files only where their MD5 changed.
#   append    the unit restarted with a short full_index_ttl (E2E_RUBYGEMS_APPEND_TTL): /versions
#             fetched whole, then, once RubyGems.org's has grown, revalidated by what was appended
#             to it: the access line's result `appended`, a few KB from upstream instead of the
#             whole file, the new copy starting with the old and matching its own Repr-Digest.
#             The unit is then restarted with the defaults.
#   gem       RubyGems itself: `gem sources --add` with the cache, then `gem install` of a gem
#             through it, equal to the gem RubyGems.org serves.
#   extras    /versions by range with the whole file's Repr-Digest, a gem against its info file's
#             checksum, a missing gem's 404, and `gem push` and a yank refused without asking
#             upstream.
#   minage    the unit restarted with a 3-day `[min_age]`: a gem released in the last days
#             (E2E_RUBYGEMS_YOUNG) resolves through the cache to the newest version older than
#             that, and directly to the newest; the newest's .gem is refused (404). The unit is
#             then restarted without it.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server and the client, curl and jq on the client. Usage: rubygems.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_RUBYGEMS_UNIT:-cachedaddy-rubygems}
E2E_ADMIN=${E2E_RUBYGEMS_ADMIN:-127.0.0.1:28151}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_RUBYGEMS_PORT:-18151}
HOST=${E2E_RUBYGEMS_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/rubygems"
DIR=${E2E_RUBYGEMS_CLIENT_DIR:-e2e-rubygems} # on the client, under its home
# The project's gems, one Gemfile line each: Rails and a few more, with platform gems
# (nokogiri, sqlite3) among their dependencies.
GEMS=${E2E_RUBYGEMS_GEMS:-'gem "rails", "~> 8.0"
gem "puma"
gem "sqlite3"
gem "sidekiq"
gem "rspec-rails"'}
PARALLEL=${E2E_RUBYGEMS_PARALLEL:-16}
JOBS=${E2E_RUBYGEMS_JOBS:-4} # bundle install --jobs
# A gem released often, for `minage`: its newest version is likely younger than three days.
YOUNG=${E2E_RUBYGEMS_YOUNG:-aws-sdk-core}
APPEND_TTL=${E2E_RUBYGEMS_APPEND_TTL:-10s}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="rubygems"'
}
upstream_bodies() { # upstream answers with a body (200) so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="rubygems".*http_response_status_code="200"'
}
upstream_not_modified() { # upstream 304s so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="rubygems".*http_response_status_code="304"'
}
upstream_bytes() { # upstream bytes so far
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="rubygems"'
}

# Writes the unit's configuration, with `[min_age]` when the first argument is an age and the
# second's settings in the cache, and (re)starts it on its store.
configure() { # [<age>] [<cache settings>]
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "${1:-}" "${2:-}" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 age=$5 extra=$6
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
name = "rubygems"
type = "rubygems"
hosts = ["$host"]
path_prefix = "/rubygems"
$extra

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
if [ -n "$age" ]; then printf '\n[min_age]\nage = "%s"\n' "$age" >>"$config"; fi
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

# Runs `bundle install` in the client directory with an empty Bundler home and path of its own
# and prints its time; checks the gems it downloaded and its Gemfile.lock against the direct
# run's. Arguments: the run's name, how it reaches the cache (`mirror`, `source` or `direct`),
# and `frozen` (the direct run's lock) or `resolve` (no lockfile).
bundle_install() {
  on_client "$DIR" "$1" "$2" "$3" "$BASE" "$JOBS" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 form=$3 mode=$4 cache=$5 jobs=$6
cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp Gemfile "$work/Gemfile"
export BUNDLE_USER_HOME=$work/bundle-home BUNDLE_APP_CONFIG=$work/.bundle BUNDLE_PATH=$work/vendor
cd "$work"
case $form in
direct) ;;
mirror) bundle config set --local mirror.https://rubygems.org "$cache/" >/dev/null ;;
source) sed -i "s|^source .*|source \"$cache/\"|" Gemfile ;;
esac
if [ "$mode" = frozen ]; then
  cp "$base/direct.lock" Gemfile.lock
  [ "$form" = source ] && sed -i "s|remote: https://rubygems.org/|remote: $cache/|" Gemfile.lock
  bundle config set --local frozen true >/dev/null
fi
start=$(date +%s.%N)
bundle install --jobs "$jobs" >"$base/$run.log" 2>&1 || { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
(cd "$work/vendor/ruby"/*/cache && sha256sum -- *.gem | sort -k2) >"$base/$run.sha256"
cp Gemfile.lock "$base/$run.lock"
printf '  %s: %.1f s, %s gems, %s MB of .gem files\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$base/$run.sha256")" "$(du -sm "$work/vendor/ruby"/*/cache | cut -f1)"
cd "$base"
if [ "$form" != direct ]; then
  if cmp -s direct.sha256 "$run.sha256"; then
    echo "  every .gem's sha256 equals the direct run's"
  else
    echo "  gems differ from the direct run's:"; diff direct.sha256 "$run.sha256" | head; exit 1
  fi
  lock=$run.lock
  if [ "$form" = source ]; then sed "s|remote: $cache/|remote: https://rubygems.org/|" "$run.lock" >"$run.lock.cmp"; lock=$run.lock.cmp; fi
  if cmp -s direct.lock "$lock"; then
    echo "  Gemfile.lock equals the direct run's"
  else
    echo "  Gemfile.lock differs from the direct run's:"; diff direct.lock "$lock" | head -20; exit 1
  fi
fi
rm -r -- "$work"
EOF
}

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before bytes since after lines ok
  shift 2
  before=$(upstream_fetches)
  bytes=$(upstream_bytes)
  since=$(server_now)
  "$@"
  ok=$?
  after=$(upstream_fetches)
  lines=$(access_since "$since" | jq -c 'select(.cache == "rubygems")')
  FETCHED=$((after - before))
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB); by kind, result and status:"
  jq -r '(.path | sub("^/rubygems"; "") | if startswith("/gems/") then "gem" elif startswith("/info/") then "info" else . end) + " " + .result + " " + (.status | tostring)' \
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
Description=cachedaddy rubygems end-to-end cache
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
    check $? "rubygems: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$GEMS" <<'EOF'
set -euo pipefail
base=$HOME/$1 gems=$2
# Ruby and Bundler as the distribution ships them; what native extensions build with.
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ruby-full ruby-bundler build-essential \
  libyaml-dev zlib1g-dev libffi-dev >/dev/null
echo "  $(ruby --version); Bundler $(bundle --version | awk '{print $NF}'); RubyGems $(gem --version)"
mkdir -p "$base"
printf 'source "https://rubygems.org"\n\n%s\n' "$gems" >"$base/Gemfile"
echo "  Gemfile written: $(grep -c '^gem ' "$base/Gemfile") gems"
EOF
    check $? "rubygems: Ruby and Bundler installed, Gemfile written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.lock direct.sha256
EOF
    bundle_install direct direct resolve
    check $? "rubygems: the project installed directly from RubyGems.org"
    ;;

  fresh)
    fresh_store
    check $? "rubygems: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- bundle_install cold mirror resolve
    check $? "rubygems: cold bundle install through the mirror, Gemfile.lock and gems equal to the direct run's"
    cold=$FETCHED
    measured warm -- bundle_install warm mirror frozen
    check $? "rubygems: warm bundle install through the mirror, gems equal to the direct run's"
    [ "$FETCHED" = 0 ]
    check $? "rubygems: the warm run inside the TTLs fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  source)
    measured source -- bundle_install source source frozen
    check $? "rubygems: bundle install with the cache as the Gemfile's source, gems equal to the direct run's"
    ;;

  parallel)
    # Each run resolves and downloads every gem as `bundle install` does, without building
    # native extensions: sixteen builds at once do not fit a small client (they were killed for
    # memory on a 2-vCPU, 4 GB one), and the build is the client's, not the cache's.
    fresh_store
    since=$(server_now)
    before=$(upstream_bodies)
    revalidated=$(upstream_not_modified)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$JOBS" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 jobs=$4
cd "$base"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  cp Gemfile "$work/"
  cp direct.lock "$work/Gemfile.lock"
  (cd "$work" && export BUNDLE_APP_CONFIG=$work/.bundle &&
    bundle config set --local mirror.https://rubygems.org "$cache/" >/dev/null &&
    bundle config set --local frozen true >/dev/null)
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  # Each Bundler holds the parsed /versions (about 265 MB resident): fewer malloc arenas and
  # one download thread keep sixteen of them nearer a small client's memory.
  (cd "$work" && export MALLOC_ARENA_MAX=2 BUNDLE_JOBS=1 BUNDLE_USER_HOME=$work/bundle-home \
      BUNDLE_APP_CONFIG=$work/.bundle BUNDLE_PATH=$work/vendor && bundle cache --no-install) \
    >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0 killed=0 i=0
for pid in "${pids[@]}"; do
  i=$((i + 1))
  wait "$pid" && continue
  # 137: the client's OOM killer (dmesg), not an answer of the cache; judged by its gems below.
  if [ $? = 137 ]; then killed=$((killed + 1)); echo "  run $i killed (SIGKILL)"; else fail=1; fi
done
end=$(date +%s.%N)
printf '  %s parallel cold bundle runs (bundle cache --no-install, frozen): %.1f s, %s killed by the client\n' \
  "$n" "$(echo "$end - $start" | bc)" "$killed"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/vendor/cache" 2>/dev/null && sha256sum -- *.gem | sort -k2) >"par-$i.sha256" || true
  if cmp -s direct.sha256 "par-$i.sha256"; then echo "  run $i: every gem equals the direct run's"; else
    echo "  run $i: gems differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
exit "$fail"
EOF
    check $? "rubygems: $PARALLEL parallel cold bundle runs succeeded, each with gems equal to the direct run's"
    after=$(upstream_bodies)
    # A run outlasting index_ttl revalidates info files (304s): no body is fetched again.
    echo "  upstream revalidations (304): $(($(upstream_not_modified) - revalidated))"
    lines=$(access_since "$since" | jq -c 'select(.cache == "rubygems")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    notfound=$(jq -r 'select(.status == 404) | .path' <<<"$lines" | sort -u | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream bodies $((after - before)) ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB), distinct objects fetched $distinct, misses $misses, distinct 404s $notfound"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$((after - before))" -le "$((distinct + notfound))" ]
    check $? "rubygems: one upstream fetch per object under $PARALLEL parallel installs"
    ;;

  revalidate)
    # Bundler's own conditional and ranged requests: one Bundler home, installing twice.
    install_twice() {
      on_client "$DIR" "$BASE" "$JOBS" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 jobs=$3
work=$base/work-revalidate
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp "$base/Gemfile" "$work/"
cd "$work"
export BUNDLE_USER_HOME=$work/bundle-home BUNDLE_APP_CONFIG=$work/.bundle BUNDLE_PATH=$work/vendor
bundle config set --local mirror.https://rubygems.org "$cache/" >/dev/null
for run in 1 2; do
  rm -f Gemfile.lock
  start=$(date +%s.%N)
  bundle install --jobs "$jobs" >/dev/null 2>&1
  printf '  install %s: %.1f s\n' "$run" "$(echo "$(date +%s.%N) - $start" | bc)"
done
rm -r -- "$work"
EOF
    }
    since=$(server_now)
    measured revalidate -- install_twice
    check $? "rubygems: two installs with one Bundler home"
    versions=$(access_since "$since" | jq -c 'select(.cache == "rubygems" and .path == "/rubygems/versions")')
    echo "  /versions: $(jq -r '.status | tostring' <<<"$versions" | sort | uniq -c | tr '\n' ' ')"
    [ "$(jq -r 'select(.status == 206 or .status == 304) | .status' <<<"$versions" | wc -l)" -ge 1 ]
    check $? "rubygems: the second install asked /versions by range or with its ETag (206 or 304)"
    ;;

  gem)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
work=$base/work-gem
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
export GEMRC=$work/gemrc GEM_HOME=$work/gems GEM_SPEC_CACHE=$work/specs HOME=$work
gem sources --add "$cache/" --remove https://rubygems.org/ | sed 's/^/  gem sources: /'
gem sources --list | sed 's/^/  /'
gem install --no-document rack 2>&1 | tail -2 | sed 's/^/  gem install: /'
version=$(gem list rack --exact | sed -n 's/^rack (\([^)]*\))$/\1/p')
mine=$(sha256sum "$GEM_HOME/cache/rack-$version.gem" | cut -d' ' -f1)
theirs=$(curl -fsS "https://rubygems.org/gems/rack-$version.gem" | sha256sum | cut -d' ' -f1)
echo "  rack $version: $mine through the cache, $theirs from RubyGems.org"
[ "$mine" = "$theirs" ]
rm -r -- "$work"
EOF
    check $? "rubygems: gem sources --add and gem install through the cache, the gem equal to RubyGems.org's"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
fail=0
# /versions whole, then by range from near its end: 206 with the whole file's digest.
curl -fsS -D versions.head -o versions "$cache/versions"
size=$(stat -c %s versions)
etag=$(sed -n 's/^etag: *//Ip' versions.head | tr -d '\r')
digest=$(sed -n 's/^repr-digest: *//Ip' versions.head | tr -d '\r')
mine=$(openssl dgst -sha256 -binary versions | base64)
echo "  /versions: $size bytes, ETag $etag, Repr-Digest $digest"
[ "$etag" = "\"$(md5sum versions | cut -d' ' -f1)\"" ] || { echo "  the ETag is not the file's MD5"; fail=1; }
case $digest in *"$mine"*) ;; *) echo "  the Repr-Digest is not the file's SHA-256 ($mine)"; fail=1 ;; esac
code=$(curl -sS -D tail.head -o tail -w '%{http_code}' -H "Range: bytes=$((size - 1))-" -H 'If-None-Match: "x"' "$cache/versions")
echo "  ranged: $code, $(stat -c %s tail) bytes, $(sed -n 's/^content-range: *//Ip' tail.head | tr -d '\r')"
[ "$code" = 206 ] || fail=1
grep -qi "^repr-digest: $digest" tail.head || { echo "  no whole-file Repr-Digest on the 206"; fail=1; }
code=$(curl -sS -o /dev/null -w '%{http_code}' -H "If-None-Match: $etag" "$cache/versions")
echo "  with its ETag: $code"; [ "$code" = 304 ] || fail=1
rm -f versions versions.head tail tail.head
# A gem against its info file's checksum.
line=$(curl -fsS "$cache/info/rack" | grep '^3\.' | tail -1)
version=${line%% *}
sum=$(sed 's/.*checksum:\([0-9a-f]*\).*/\1/' <<<"$line")
got=$(curl -fsS "$cache/gems/rack-$version.gem" | sha256sum | cut -d' ' -f1)
[ "$got" = "$sum" ] && echo "  rack $version: equals its info file's checksum" || { echo "  rack $version: $got, not $sum"; fail=1; }
for _ in 1 2 3; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache/info/no-such-gem-e2e-cachedaddy")
  [ "$code" = 404 ] || { echo "  a missing gem: $code"; fail=1; }
done
echo "  a missing gem: 404 three times"
# Writes refused: gem push with a key, a yank, without asking upstream.
printf 'Gem::Specification.new do |s|\n  s.name = "cachedaddy-e2e-push"\n  s.version = "0.0.1"\n  s.summary = "e2e"\n  s.authors = ["e2e"]\n  s.files = []\nend\n' >push.gemspec
gem build push.gemspec >/dev/null 2>&1
pushed=$(GEM_HOST_API_KEY=not-a-key gem push --host "$cache" cachedaddy-e2e-push-0.0.1.gem 2>&1 || true)
sed 's/^/  gem push: /' <<<"$pushed"
grep -q 'read-only cache' <<<"$pushed" || fail=1
rm -f push.gemspec cachedaddy-e2e-push-0.0.1.gem
for request in "POST /api/v1/gems" "DELETE /api/v1/gems/yank"; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' -X "${request% *}" "$cache${request#* }")
  echo "  $request: $code"; [ "$code" = 405 ] || fail=1
done
exit "$fail"
EOF
    check $? "rubygems: /versions by range and ETag, a gem's checksum, a missing gem, writes refused"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
    ;;

  append)
    configure "" "full_index_ttl = \"$APPEND_TTL\""
    since=$(server_now)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
curl -fsS -o versions.old "$cache/versions"
echo "  /versions through the cache: $(stat -c %s versions.old) bytes"
EOF
    check $? "rubygems: /versions fetched whole"
    whole=$(($(upstream_bytes) - bytes))
    echo "  upstream bytes for the first fetch: $whole"
    # Wait for RubyGems.org's /versions to grow past the copy (a release, usually within minutes).
    on_client "$DIR" <<'EOF'
set -euo pipefail
cd "$HOME/$1"
size=$(stat -c %s versions.old)
for _ in $(seq 1 120); do
  now=$(curl -fsS -o /dev/null -w '%{size_download}' -H "Range: bytes=$((size - 1))-" https://rubygems.org/versions)
  if [ "$now" -gt 1 ]; then echo "  RubyGems.org's /versions grew by $((now - 1)) bytes"; exit 0; fi
  sleep 10
done
echo "  RubyGems.org's /versions did not grow in 20 minutes"; exit 1
EOF
    check $? "rubygems: RubyGems.org's /versions appended to"
    sleep "${APPEND_TTL%s}"
    bytes=$(upstream_bytes)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
curl -fsS -D versions.head -o versions.new "$cache/versions"
old=$(stat -c %s versions.old) new=$(stat -c %s versions.new)
digest=$(sed -n 's/^repr-digest: *//Ip' versions.head | tr -d '\r')
mine=$(openssl dgst -sha256 -binary versions.new | base64)
echo "  /versions through the cache: $new bytes (was $old), Repr-Digest $digest"
fail=0
[ "$new" -gt "$old" ] || fail=1
cmp -s versions.old <(head -c "$old" versions.new) || { echo "  the new copy does not start with the old"; fail=1; }
case $digest in *"$mine"*) ;; *) echo "  the Repr-Digest is not the new copy's SHA-256 ($mine)"; fail=1 ;; esac
rm -f versions.old versions.new versions.head
exit "$fail"
EOF
    check $? "rubygems: the revalidated /versions is the old copy with the rest appended, its digest its own"
    appended=$(($(upstream_bytes) - bytes))
    results=$(access_since "$since" | jq -r 'select(.cache == "rubygems" and .path == "/rubygems/versions") | .result' | tr '\n' ' ')
    echo "  upstream bytes for the revalidation: $appended (the first fetch: $whole); access results: $results"
    grep -qw appended <<<"$results" && [ "$appended" -lt 1048576 ] && [ "$whole" -gt 1048576 ]
    check $? "rubygems: /versions revalidated by its tail, under 1 MB from upstream"
    configure
    ;;

  minage)
    configure 3d
    on_client "$DIR" "$BASE" "$YOUNG" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 gem=$3
cutoff=$(date -u -d '3 days ago' +%Y-%m-%dT%H:%M:%SZ)
fail=0
# The newest release (no platform, no pre-release) directly, and through the cache.
newest() { grep -E '^[0-9][0-9.]* ' | tail -1 | cut -d' ' -f1; }
direct=$(curl -fsS "https://rubygems.org/info/$gem")
cached=$(curl -fsS "$cache/info/$gem")
young=$(sed -n 's/^\([0-9][0-9.]*\) .*created_at:\([^,]*\)$/\2 \1/p' <<<"$direct" | awk -v c="$cutoff" '$1 > c {print $2}')
echo "  $gem: newest $(newest <<<"$direct") directly, $(newest <<<"$cached") through the cache; released since $cutoff: $(echo $young)"
[ -n "$young" ] || { echo "  no release of $gem in the last 3 days: pick another E2E_RUBYGEMS_YOUNG"; exit 1; }
for version in $young; do
  grep -q "^$version " <<<"$cached" && { echo "  $version is still listed"; fail=1; }
done
etag=$(curl -fsS -D - -o cached.info "$cache/info/$gem" | sed -n 's/^etag: *//Ip' | tr -d '\r')
[ "$etag" = "\"$(md5sum cached.info | cut -d' ' -f1)\"" ] && echo "  the filtered info file's ETag is its MD5" || { echo "  ETag $etag is not the MD5"; fail=1; }
rm -f cached.info
# Bundler resolves around the held versions, and a pin of one fails.
work=$base/work-minage
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work"
export BUNDLE_USER_HOME=$work/bundle-home BUNDLE_APP_CONFIG=$work/.bundle
printf 'source "https://rubygems.org"\ngem "%s"\n' "$gem" >Gemfile
bundle config set --local mirror.https://rubygems.org "$cache/" >/dev/null
bundle lock >/dev/null 2>&1
locked=$(sed -n "s/^    $gem (\([^)]*\))$/\1/p" Gemfile.lock)
echo "  bundle lock through the cache: $gem $locked"
for version in $young; do [ "$locked" != "$version" ] || fail=1; done
pin=$(echo $young | awk '{print $NF}')
printf 'source "https://rubygems.org"\ngem "%s", "= %s"\n' "$gem" "$pin" >Gemfile
rm -f Gemfile.lock
if bundle lock >lock.log 2>&1; then echo "  a pin of $pin resolved"; fail=1; else echo "  a pin of $pin: $(grep -m1 -i 'could not find\|not found' lock.log)"; fi
code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache/gems/$gem-$pin.gem")
echo "  $gem-$pin.gem: $code"; [ "$code" = 404 ] || fail=1
cd "$base" && rm -r -- "$work"
exit "$fail"
EOF
    check $? "rubygems: with min_age, young versions left out of the info file, resolved around, refused"
    configure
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
    check $? "rubygems: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
