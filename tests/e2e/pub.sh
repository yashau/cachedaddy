#!/usr/bin/env bash
# The pub cache with real clients: `dart pub get` fetching a Dart project's packages from pub.dev
# through its own unit on the server, so it can run beside the other e2e caches.
#   setup     installs the binary as unit E2E_PUB_UNIT with its own user, configuration (one
#             cache, pub.dev at /pub) and data directory; plain HTTP on E2E_PUB_PORT; starts it
#             on an empty store.
#   client    installs the Dart SDK (E2E_PUB_DART, the official archive, checked against its
#             published SHA-256) and writes the project's pubspec.yaml.
#   direct    `dart pub get` straight from pub.dev into an empty pub cache: the pubspec.lock it
#             writes and the SHA-256 of every archive it downloaded (the client's hosted-hashes)
#             are what the cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   install   `dart pub get` through the cache (PUB_HOSTED_URL), each into an empty pub cache:
#             cold (resolving without a lockfile: its pubspec.lock must equal the direct run's but
#             for each package's url, the cache's with a trailing `/`, as the client writes it), then warm (`--enforce-lockfile` on the direct run's lock,
#             nothing fetched upstream inside the TTL).
#   parallel  on an empty store, E2E_PUB_PARALLEL `dart pub get --enforce-lockfile` at once, each
#             with its own pub cache, under the client's lock: upstream fetches counted against
#             the objects fetched.
#   revalidate one pub cache upgrading twice: the second asks every listing with the ETag of its
#             own copy and gets 304.
#   extras    an archive equal to pub.dev's, a forged digest refused, advisories and the
#             deprecated version document, a missing package's 404 in the spec's JSON, and
#             publishing refused without asking upstream.
#   min-age   a second cache, /pub-held, with a minimum release age of E2E_PUB_MIN_AGE (pub.dev's
#             `published`): for the first of E2E_PUB_MIN_AGE_CANDIDATES whose newest version is
#             younger than the age, its listing through the cache leaves out every version that
#             young (`latest` the newest one left), `dart pub get` with `<package>: any` resolves
#             the newest version old enough where pub.dev resolves the newest, a pin of the newest
#             fails to resolve, and its archive is refused with 404 in the spec's error object.
#   flutter-client installs the Flutter SDK (E2E_PUB_FLUTTER, the official release archive,
#             checked against the SHA-256 Flutter's release list publishes; about 1.5 GB, 2.6 GB
#             unpacked) under the client's lock, with its own HOME, and writes a Flutter app's
#             pubspec.yaml: the SDK's own packages (flutter, flutter_localizations, flutter_test)
#             beside pub.dev packages that depend on them.
#   flutter   `flutter pub get` of the app straight from pub.dev, then on an empty store through
#             the cache, cold (no lockfile) and warm (`--enforce-lockfile` on the direct run's
#             lock, nothing fetched upstream): each run's pubspec.lock and archives equal to the
#             direct run's, the SDK's packages resolved from the SDK (`source: sdk`) and never
#             asked of the cache.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user; and removes
#             the client's directory, with the SDKs.
# Needs sudo on the server, curl, unzip, xz and jq on the client. Usage: pub.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_PUB_UNIT:-cachedaddy-pub}
E2E_ADMIN=${E2E_PUB_ADMIN:-127.0.0.1:28200}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_PUB_PORT:-18200}
HOST=${E2E_PUB_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/pub"
DIR=${E2E_PUB_CLIENT_DIR:-e2e-pub} # on the client, under its home
# The Dart SDK: a stable release and the SHA-256 its archive's .sha256sum publishes.
DART=${E2E_PUB_DART:-3.14.2}
DART_SHA256=${E2E_PUB_DART_SHA256:-0cd47a07ebb8dc45d97ad8451448c08db545441005b4592773441e58640acd61}
# The project's dependencies, pubspec.yaml lines: a server, a client and code generation, whose
# development dependencies pull in the analyzer and the test runner.
DEPENDENCIES=${E2E_PUB_DEPENDENCIES:-'dependencies:
  args: any
  collection: any
  http: any
  intl: any
  json_annotation: any
  path: any
  shelf: any
  shelf_router: any
  yaml: any
dev_dependencies:
  build_runner: any
  json_serializable: any
  lints: any
  test: any'}
PARALLEL=${E2E_PUB_PARALLEL:-16}
# A package for the extras' single-archive checks.
PACKAGE=${E2E_PUB_PACKAGE:-path}
DATA=/var/lib/$E2E_UNIT
# The minimum release age of /pub-held, and the packages the min-age step picks one from: Dart
# packages (no Flutter) that publish often, so one likely has a version younger than the age.
MIN_AGE=${E2E_PUB_MIN_AGE:-30d}
MIN_AGE_CANDIDATES=${E2E_PUB_MIN_AGE_CANDIDATES:-"grpc googleapis riverpod analyzer test build_runner dart_style protobuf"}
# The Flutter SDK: a stable release and the SHA-256 Flutter's release list
# (releases_linux.json) gives its archive.
FLUTTER=${E2E_PUB_FLUTTER:-3.50.1}
FLUTTER_SHA256=${E2E_PUB_FLUTTER_SHA256:-4ad17fc8462fbcef2ba19ff4a78c0a16b7147fde1add8578e267ea62cdb92678}
# The Flutter app's dependencies, pubspec.yaml lines: the SDK's packages, and pub.dev packages
# that depend on the SDK (state, navigation and federated plugins) or not (http).
FLUTTER_DEPENDENCIES=${E2E_PUB_FLUTTER_DEPENDENCIES:-'dependencies:
  flutter:
    sdk: flutter
  flutter_localizations:
    sdk: flutter
  flutter_riverpod: any
  go_router: any
  http: any
  path_provider: any
  provider: any
  shared_preferences: any
  url_launcher: any
dev_dependencies:
  flutter_lints: any
  flutter_test:
    sdk: flutter'}
# The SDK's packages the app's pubspec.lock must name with `source: sdk`.
FLUTTER_SDK_PACKAGES=${E2E_PUB_FLUTTER_SDK_PACKAGES:-"flutter flutter_localizations flutter_test sky_engine"}
CLIENT_LOCK=${E2E_PUB_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="pub"'
}
upstream_bodies() { # upstream answers with a body (200) so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="pub".*http_response_status_code="200"'
}
upstream_bytes() { # upstream bytes so far
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="pub"'
}

# Writes the unit's configuration and (re)starts it on its store.
configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$MIN_AGE" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 min_age=$5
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
name = "pub"
type = "pub"
hosts = ["$host"]
path_prefix = "/pub"

[[cache]]
name = "pub-held"
type = "pub"
hosts = ["$host"]
path_prefix = "/pub-held"
min_age = { age = "$min_age" }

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

# Runs `dart pub get` (or `flutter pub get`) in a copy of the project (or of the Flutter app)
# with an empty pub cache of its own and prints its time; checks the archives' SHA-256 and its
# pubspec.lock against the direct run's. Arguments: the run's name, `direct` or `cache`,
# `resolve` (no lockfile) or `frozen` (the direct run's lock, enforced), and `dart` (the
# default) or `flutter`, whose direct run is `flutter-direct`.
pub_get() {
  on_client "$DIR" "$1" "$2" "$3" "$BASE" "${4:-dart}" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 form=$3 mode=$4 cache=$5 tool=$6
cd "$base"
if [ "$tool" = flutter ]; then
  # Flutter keeps its settings below HOME: the client's directory holds them.
  export PATH=$base/flutter/bin:$PATH HOME=$base/flutter-home
  project=$base/flutter-app direct=flutter-direct
  get=(flutter --suppress-analytics pub get)
else
  export PATH=$base/dart-sdk/bin:$PATH
  project=$base direct=direct
  get=(dart --disable-analytics pub get)
fi
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp "$project/pubspec.yaml" "$work/"
export PUB_CACHE=$work/pub-cache
if [ "$form" = cache ]; then export PUB_HOSTED_URL=$cache; else unset PUB_HOSTED_URL; fi
flags=()
if [ "$mode" = frozen ]; then
  sed "s|url: \"https://pub.dev\"|url: \"$cache/\"|" "$direct.lock" >"$work/pubspec.lock"
  flags=(--enforce-lockfile)
fi
cd "$work"
start=$(date +%s.%N)
"${get[@]}" "${flags[@]}" >"$base/$run.log" 2>&1 || { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
# Every archive of the project's lock the client downloaded, by the SHA-256 it computed of the
# bytes. Flutter also fetches its own tool's packages into the pub cache when the pub cache it
# fetched them into last is gone: those are counted, not compared.
awk '/^  [^ ]+:$/ { name = substr($1, 1, length($1) - 1); source = "" }
  /^    source: / { source = $2 }
  /^    version: / && source == "hosted" { gsub(/"/, "", $2); print name "-" $2 ".sha256" }' \
  pubspec.lock >"$base/$run.archives"
(cd "$PUB_CACHE/hosted-hashes"/*/ && xargs grep -H . -- <"$base/$run.archives" | sort) >"$base/$run.sha256"
all=$(find "$PUB_CACHE/hosted-hashes" -name '*.sha256' | wc -l)
sed "s|url: \"$cache/\"|url: \"https://pub.dev\"|" pubspec.lock >"$base/$run.lock"
printf '  %s: %.1f s, %s archives, %s MB of packages\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$base/$run.sha256")" "$(du -sm "$PUB_CACHE/hosted" | cut -f1)"
others=$((all - $(wc -l <"$base/$run.sha256")))
if [ "$others" != 0 ]; then echo "  and $others archives of the Flutter tool's own packages"; fi
rm -- "$base/$run.archives"
cd "$base"
if [ "$tool" = flutter ]; then
  echo "  from the SDK: $(awk '/^  [^ ]+:$/ { name = substr($1, 1, length($1) - 1) }
    /^    source: sdk$/ { printf "%s ", name }' "$run.lock")"
fi
if [ "$form" = cache ]; then
  grep -q "url: \"$cache/\"" "$work/pubspec.lock" || { echo "  pubspec.lock does not name the cache"; exit 1; }
  if cmp -s "$direct.sha256" "$run.sha256"; then
    echo "  every archive's sha256 equals the direct run's"
  else
    echo "  archives differ from the direct run's:"; diff "$direct.sha256" "$run.sha256" | head; exit 1
  fi
  if cmp -s "$direct.lock" "$run.lock"; then
    echo "  pubspec.lock equals the direct run's (each url aside)"
  else
    echo "  pubspec.lock differs from the direct run's:"; diff "$direct.lock" "$run.lock" | head -20; exit 1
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
  lines=$(access_since "$since" | jq -c 'select(.cache == "pub")')
  FETCHED=$((after - before))
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB); by kind, result and status:"
  jq -r '(.path | sub("^/pub"; "") | if startswith("/packages/") then "archive" elif endswith("/advisories") then "advisories" elif startswith("/api/packages/") then "listing" else . end) + " " + .result + " " + (.status | tostring)' \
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
Description=cachedaddy pub end-to-end cache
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
    check $? "pub: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$DART" "$DART_SHA256" "$DEPENDENCIES" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 sha256=$3 dependencies=$4
mkdir -p "$base"
cd "$base"
if [ ! -x dart-sdk/bin/dart ] || [ "$(cat dart-sdk/version)" != "$version" ]; then
  zip=dartsdk-$version.zip
  curl -fsSL -o "$zip" \
    "https://storage.googleapis.com/dart-archive/channels/stable/release/$version/sdk/dartsdk-linux-x64-release.zip"
  echo "$sha256  $zip" | sha256sum -c --quiet
  if [ -d dart-sdk ]; then rm -r -- dart-sdk; fi
  unzip -q "$zip"
  rm -- "$zip"
fi
echo "  Dart SDK $(cat dart-sdk/version)"
printf 'name: e2e_pub\npublish_to: none\nenvironment:\n  sdk: ^3.6.0\n%s\n' "$dependencies" >pubspec.yaml
echo "  pubspec.yaml written: $(grep -c ': any$' pubspec.yaml) dependencies"
EOF
    check $? "pub: Dart SDK $DART installed, pubspec.yaml written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.lock direct.sha256
EOF
    pub_get direct direct resolve
    check $? "pub: the project's packages fetched directly from pub.dev"
    ;;

  fresh)
    fresh_store
    check $? "pub: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- pub_get cold cache resolve
    check $? "pub: cold dart pub get through the cache, pubspec.lock and archives equal to the direct run's"
    cold=$FETCHED
    measured warm -- pub_get warm cache frozen
    check $? "pub: warm dart pub get --enforce-lockfile through the cache, archives equal to the direct run's"
    [ "$FETCHED" = 0 ]
    check $? "pub: the warm run inside the TTL fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_bodies)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 lock=$4
export PATH=$base/dart-sdk/bin:$PATH PUB_HOSTED_URL=$cache
cd "$base"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  cp pubspec.yaml "$work/"
  sed "s|url: \"https://pub.dev\"|url: \"$cache/\"|" direct.lock >"$work/pubspec.lock"
done
# The client host is shared: runs that need much of its memory hold its lock.
exec 9>"$lock"
flock 9
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work" && PUB_CACHE=$work/pub-cache dart --disable-analytics pub get --enforce-lockfile) \
    >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
flock -u 9
printf '  %s parallel cold dart pub get --enforce-lockfile: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/pub-cache/hosted-hashes"/*/ 2>/dev/null && grep -H . -- *.sha256 | sort) >"par-$i.sha256" || true
  if cmp -s direct.sha256 "par-$i.sha256"; then echo "  run $i: every archive equals the direct run's"; else
    echo "  run $i: archives differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
exit "$fail"
EOF
    check $? "pub: $PARALLEL parallel cold dart pub get succeeded, each with archives equal to the direct run's"
    after=$(upstream_bodies)
    lines=$(access_since "$since" | jq -c 'select(.cache == "pub")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream bodies $((after - before)) ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB), distinct objects fetched $distinct, misses $misses"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$((after - before))" -le "$distinct" ]
    check $? "pub: one upstream fetch per object under $PARALLEL parallel runs"
    ;;

  revalidate)
    upgrade_twice() {
      on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
export PATH=$base/dart-sdk/bin:$PATH PUB_HOSTED_URL=$cache
work=$base/work-revalidate
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp "$base/pubspec.yaml" "$work/"
cd "$work"
export PUB_CACHE=$work/pub-cache
for run in 1 2; do
  start=$(date +%s.%N)
  dart --disable-analytics pub upgrade >/dev/null
  printf '  upgrade %s: %.1f s\n' "$run" "$(echo "$(date +%s.%N) - $start" | bc)"
done
rm -r -- "$work"
EOF
    }
    since=$(server_now)
    measured revalidate -- upgrade_twice
    check $? "pub: two upgrades with one pub cache"
    listings=$(access_since "$since" | jq -c 'select(.cache == "pub" and (.path | test("^/pub/api/packages/[^/]+$")))')
    echo "  listings: $(jq -r '.status | tostring' <<<"$listings" | sort | uniq -c | tr '\n' ' ')"
    [ "$(jq -r 'select(.status == 304) | .status' <<<"$listings" | wc -l)" -ge 1 ]
    check $? "pub: the second upgrade asked the listings with their ETags (304)"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" "$PACKAGE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 package=$3
cd "$base"
fail=0
accept='Accept: application/vnd.pub.v2+json'
# The latest archive through the cache's URL, equal to pub.dev's and to the listing's digest.
curl -fsS -H "$accept" "$cache/api/packages/$package" >listing.json
url=$(jq -r .latest.archive_url listing.json)
sha=$(jq -r .latest.archive_sha256 listing.json)
version=$(jq -r .latest.version listing.json)
echo "  $package $version: archive_url $url"
case $url in "$cache/packages/$package/versions/"*"?sha256=$sha") ;; *) echo "  not the cache's URL"; fail=1 ;; esac
mine=$(curl -fsS "$url" | sha256sum | cut -d' ' -f1)
direct=$(curl -fsS -H "$accept" "https://pub.dev/api/packages/$package" | jq -r .latest.archive_url)
theirs=$(curl -fsSL "$direct" | sha256sum | cut -d' ' -f1)
echo "  $mine through the cache, $theirs from pub.dev, $sha in the listing"
[ "$mine" = "$theirs" ] && [ "$mine" = "$sha" ] || fail=1
# The same archive under a digest it does not have: cut short, never served whole.
forged=${url%%\?*}?sha256=$(printf '0%.0s' $(seq 64))
if curl -fsS -o /dev/null "$forged" 2>/dev/null; then echo "  a forged digest was served"; fail=1; else
  echo "  a forged digest: the transfer failed, as it must"; fi
# Advisories and the deprecated version document.
code=$(curl -sS -o advisories.json -w '%{http_code}' -H "$accept" "$cache/api/packages/$package/advisories")
echo "  advisories: $code, $(jq '.advisories | length' advisories.json) advisories"
[ "$code" = 200 ] || fail=1
old=$(curl -fsS -H "$accept" "$cache/api/packages/$package/versions/$version" | jq -r .archive_url)
echo "  deprecated version document: archive_url $old"
case $old in "$cache/packages/$package/versions/"*) ;; *) fail=1 ;; esac
# A missing package: 404 in the spec's error object, and dart pub's message.
for _ in 1 2 3; do
  code=$(curl -sS -o missing.json -w '%{http_code}' -H "$accept" "$cache/api/packages/no_such_package_e2e_cachedaddy")
  [ "$code" = 404 ] || { echo "  a missing package: $code"; fail=1; }
done
echo "  a missing package: 404 three times"
# Publishing refused, with a message the client prints.
code=$(curl -sS -o publish.json -w '%{http_code}' -H "$accept" "$cache/api/packages/versions/new")
echo "  publishing: $code, $(jq -c .error publish.json)"
[ "$code" = 405 ] && [ "$(jq -r .error.code publish.json)" = MethodNotAllowed ] || fail=1
rm -f listing.json advisories.json missing.json publish.json
exit "$fail"
EOF
    check $? "pub: an archive equal to pub.dev's, a forged digest refused, advisories, a missing package, publishing refused"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
    ;;

  min-age)
    on_client "$DIR" "$BASE-held" "$MIN_AGE" "$MIN_AGE_CANDIDATES" <<'EOF'
set -euo pipefail
base=$HOME/$1 held=$2 age=$3 candidates=$4
export PATH=$base/dart-sdk/bin:$PATH
cd "$base"
fail=0
accept='Accept: application/vnd.pub.v2+json'
case $age in
  *d) seconds=$(( ${age%d} * 86400 )) ;; *h) seconds=$(( ${age%h} * 3600 )) ;;
  *) echo "  E2E_PUB_MIN_AGE must be days or hours: $age"; exit 1 ;;
esac
cutoff=$(( $(date +%s) - seconds ))
young() { # the versions of a listing (on stdin) published after the cutoff
  jq -r --argjson cutoff "$cutoff" \
    '.versions[] | select((.published // "1970-01-01T00:00:00Z") | sub("\\.[0-9]+Z$"; "Z") | fromdateiso8601 > $cutoff) | .version'
}
package=
for candidate in $candidates; do
  curl -fsS -H "$accept" "https://pub.dev/api/packages/$candidate" >direct-listing.json
  newest=$(jq -r .latest.version direct-listing.json)
  if young <direct-listing.json | grep -qxF -- "$newest"; then package=$candidate; break; fi
done
if [ -z "$package" ]; then echo "  none of $candidates has a version younger than $age"; exit 1; fi
held_versions=$(young <direct-listing.json | tr '\n' ' ')
echo "  $package: newest $newest; younger than $age on pub.dev: $held_versions"
# The listing through the cache: none of the young versions, `latest` the newest left.
curl -fsS -H "$accept" "$held/api/packages/$package" >held-listing.json
left=$(jq -r '.versions[].version' held-listing.json)
latest=$(jq -r .latest.version held-listing.json)
echo "  through the cache: $(wc -l <<<"$left") of $(jq '.versions | length' direct-listing.json) versions, latest $latest"
for version in $held_versions; do
  if grep -qxF -- "$version" <<<"$left"; then echo "  $version is still listed"; fail=1; fi
done
[ "$latest" != "$newest" ] || { echo "  latest is still $newest"; fail=1; }
# dart pub get with `any`: the newest version old enough through the cache, the newest directly.
resolve() { # <name> <constraint> [hosted url]: prints the version resolved, or the error
  local work=$base/work-min-age-$1
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  printf 'name: e2e_min_age\npublish_to: none\nenvironment:\n  sdk: ^3.6.0\ndependencies:\n  %s: %s\n' \
    "$package" "$2" >"$work/pubspec.yaml"
  if (cd "$work" && PUB_CACHE=$work/pub-cache PUB_HOSTED_URL=${3:-https://pub.dev} \
    dart --disable-analytics pub get >"$work/get.log" 2>&1); then
    sed -n "/^  $package:/,/^  [a-z_]*:/p" "$work/pubspec.lock" | awk '/version:/ {gsub(/"/, "", $2); print $2; exit}'
  else
    echo "failed: $(grep -m1 -iE 'because|doesn.t match|not found|error' "$work/get.log")"
  fi
  rm -r -- "$work"
}
direct=$(resolve direct any)
cached=$(resolve cached any "$held")
echo "  dart pub get $package: any: $direct from pub.dev, $cached through the cache"
[ "$direct" = "$newest" ] || fail=1
[ "$cached" = "$latest" ] || fail=1
pinned=$(resolve pinned "$newest" "$held")
echo "  dart pub get $package: $newest through the cache: $pinned"
case $pinned in failed:*) ;; *) fail=1 ;; esac
# The newest version's archive, by the URL pub.dev's listing gives the cache: refused, 404.
sha=$(jq -r .latest.archive_sha256 direct-listing.json)
code=$(curl -sS -o held-archive.json -w '%{http_code}' \
  "$held/packages/$package/versions/${newest//+/%2B}.tar.gz?sha256=$sha")
echo "  $package $newest archive: $code, $(jq -c .error held-archive.json)"
[ "$code" = 404 ] && jq -e '.error.message | test("min_age")' held-archive.json >/dev/null || fail=1
rm -f direct-listing.json held-listing.json held-archive.json
exit "$fail"
EOF
    check $? "pub: min_age $MIN_AGE holds the young versions out of the listing and refuses their archives"
    ;;

  flutter-client)
    on_client "$DIR" "$FLUTTER" "$FLUTTER_SHA256" "$FLUTTER_DEPENDENCIES" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 sha256=$3 dependencies=$4 lock=$5
mkdir -p "$base/flutter-home"
cd "$base"
export PATH=$base/flutter/bin:$PATH HOME=$base/flutter-home
installed() { [ -x flutter/bin/flutter ] && [ "$(jq -r .frameworkVersion flutter/bin/cache/flutter.version.json 2>/dev/null)" = "$version" ]; }
if ! installed; then
  # Unpacking 2.6 GB holds the client's lock, for a client shared with other runs.
  exec 9>"$lock"; flock 9
  archive=flutter_linux_$version-stable.tar.xz
  curl -fsSL -o "$archive" \
    "https://storage.googleapis.com/flutter_infra_release/releases/stable/linux/$archive"
  echo "$sha256  $archive" | sha256sum -c --quiet
  if [ -d flutter ]; then rm -r -- flutter; fi
  tar -xJf "$archive"
  rm -- "$archive"
  flock -u 9
fi
flutter --disable-analytics >/dev/null 2>&1
installed
echo "  $(flutter --version 2>&1 | head -1)"
mkdir -p flutter-app
printf 'name: e2e_flutter\npublish_to: none\nenvironment:\n  sdk: ^3.6.0\n%s\n' "$dependencies" >flutter-app/pubspec.yaml
echo "  flutter-app/pubspec.yaml written: $(grep -c ': any$' flutter-app/pubspec.yaml) pub.dev packages, $(grep -c 'sdk: flutter$' flutter-app/pubspec.yaml) of the SDK"
EOF
    check $? "pub: Flutter SDK $FLUTTER installed, the Flutter app's pubspec.yaml written"
    ;;

  flutter)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f flutter-direct.lock flutter-direct.sha256
EOF
    pub_get flutter-direct direct resolve flutter
    check $? "pub: the Flutter app's packages fetched directly from pub.dev"
    fresh_store
    since=$(server_now)
    measured flutter-cold -- pub_get flutter-cold cache resolve flutter
    check $? "pub: cold flutter pub get through the cache, pubspec.lock and archives equal to the direct run's"
    cold=$FETCHED
    measured flutter-warm -- pub_get flutter-warm cache frozen flutter
    check $? "pub: warm flutter pub get --enforce-lockfile through the cache, archives equal to the direct run's"
    check "$((FETCHED != 0))" "pub: the warm Flutter run inside the TTL fetched nothing upstream ($FETCHED; cold $cold)"
    # The SDK's packages: `source: sdk` in the lock, and never asked of the cache.
    on_client "$DIR" "$FLUTTER_SDK_PACKAGES" <<'EOF'
set -eu
cd "$HOME/$1"
fail=0
for package in $2; do
  if ! awk -v want="$package" '/^  [^ ]+:$/ { name = substr($1, 1, length($1) - 1) }
    /^    source: sdk$/ && name == want { found = 1 } END { exit !found }' flutter-direct.lock; then
    echo "  $package is not from the SDK in the lock"; fail=1
  fi
done
exit "$fail"
EOF
    check $? "pub: the Flutter app's lock takes $FLUTTER_SDK_PACKAGES from the SDK"
    asked=$(access_since "$since" | jq -r --arg names "$FLUTTER_SDK_PACKAGES" \
      'select(.cache == "pub") | .path | capture("^/pub/(api/)?packages/(?<name>[^/]+)").name
       | select(. as $name | $names | split(" ") | index($name))' | sort -u | tr '\n' ' ')
    echo "  SDK packages asked of the cache: ${asked:-none}"
    [ -z "$asked" ]
    check $? "pub: the cache was never asked for the SDK's packages"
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
    check $? "pub: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -eu
if [ -d "$HOME/$1" ]; then rm -r -- "$HOME/$1"; fi
echo "  removed ~/$1 on the client"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
