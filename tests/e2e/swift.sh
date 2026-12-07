#!/usr/bin/env bash
# The swift cache with a real SwiftPM: a project's registry packages resolved from a public Swift
# package registry through its own unit on the server, so it can run beside the other e2e caches.
#   setup     installs the binary as unit E2E_SWIFT_UNIT with its own user, configuration (a
#             cache of E2E_SWIFT_UPSTREAM at /swift, following its archives' redirects to
#             E2E_SWIFT_STORAGE, and the same at /swift-auth behind an auth scheme whose token is
#             made for the run, only its digest on the server) and data directory; HTTPS on
#             E2E_SWIFT_PORT with a test CA, which the client trusts in its system store (SwiftPM
#             on Linux reads no other, and logs in over HTTPS only); starts it on an empty store.
#   client    installs the Swift toolchain E2E_SWIFT_VERSION on the client from swift.org, its
#             signature checked with swift.org's keys, with the packages it needs (apt), and
#             writes the project: a Package.swift naming packages by registry identifier.
#   direct    `swift package resolve` straight from the registry: the Package.resolved it writes
#             and the checksums SwiftPM records for each archive and manifest (its fingerprints)
#             are what the cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   cold      resolves through the cache (`swift package-registry set --global`) without a
#             Package.resolved: the same pins and fingerprints as the direct run.
#   warm      the same with the direct run's Package.resolved: nothing fetched upstream.
#   build     `swift build` of the warm resolve, and runs the program.
#   scm       a package named by its source URL, resolved with `--replace-scm-with-registry`:
#             looked up through the cache's /identifiers, fetched as a registry release, no git.
#   parallel  on an empty store, E2E_SWIFT_PARALLEL resolves at once, each with its own paths:
#             upstream fetches counted against the objects fetched.
#   extras    with curl: the API version, release URLs and an alternate manifest's Link field
#             naming the cache, another API version refused,
#             a write refused, a swift-version manifest, a release's checksum equal to its archive
#             through the cache and directly, availability, a missing package, a login answered,
#             layout probes the registry rejects answered with its 4xx.
#   login     /swift-auth: a resolve without credentials is refused, `swift package-registry
#             login` with a wrong token fails, with the run's token (Bearer) and as a user and
#             password (Basic) succeeds and saves it in the run's netrc file, and the resolve then
#             writes the direct run's pins and checksums.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user; and removes
#             the test CA from the client's system store.
# Every resolve keeps SwiftPM's configuration, security (fingerprints) and cache below its own
# directory (`--config-path`, `--security-path`, `--cache-path`): SwiftPM keeps them below the
# account's home otherwise, whatever HOME says. The heavy steps (`build`, `parallel`) hold
# E2E_SWIFT_CLIENT_LOCK on the client, for a client shared with other runs.
# Needs sudo on the server and the client, curl and jq on the client. Usage: swift.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_SWIFT_UNIT:-cachedaddy-swift}
E2E_ADMIN=${E2E_SWIFT_ADMIN:-127.0.0.1:28202}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_SWIFT_PORT:-18202}
HOST=${E2E_SWIFT_HOST:-$E2E_SERVER_ADDR}
BASE="https://$HOST:$PORT/swift"
AUTH_BASE="https://$HOST:$PORT/swift-auth"
# The token of /swift-auth's principal `ci`, made by `setup` (on the orchestrating machine).
TOKEN_FILE=$E2E_OUT/swift-token
# Where the client's system store takes the test CA.
CLIENT_CA=/usr/local/share/ca-certificates/$E2E_UNIT-e2e.crt
# A public registry that needs no account, and the host its source archives redirect to.
UPSTREAM=${E2E_SWIFT_UPSTREAM:-https://tuist.dev/api/registry/swift}
STORAGE=${E2E_SWIFT_STORAGE:-t3.storage.dev}
DIR=${E2E_SWIFT_CLIENT_DIR:-e2e-swift} # on the client, under its home
VERSION=${E2E_SWIFT_VERSION:-6.4.3}
# The project's dependencies, one `.package` line each, and the products its program uses.
# swift-algorithms names swift-numerics by its source URL: `--replace-scm-with-registry` has
# SwiftPM look it up (/identifiers) and fetch it from the registry too.
PACKAGES=${E2E_SWIFT_PACKAGES:-'.package(id: "apple.swift-argument-parser", from: "1.5.0"),
    .package(id: "apple.swift-log", from: "1.6.0"),
    .package(id: "apple.swift-collections", from: "1.1.0"),
    .package(id: "apple.swift-algorithms", from: "1.2.0"),'}
PRODUCTS=${E2E_SWIFT_PRODUCTS:-'.product(name: "ArgumentParser", package: "apple.swift-argument-parser"),
      .product(name: "Logging", package: "apple.swift-log"),
      .product(name: "Collections", package: "apple.swift-collections"),
      .product(name: "Algorithms", package: "apple.swift-algorithms"),'}
MAIN=${E2E_SWIFT_MAIN:-'import Algorithms
import ArgumentParser
import Collections
import Logging

let logger = Logger(label: "e2e")
logger.info("built")
print(Deque([3, 1, 2]).sorted().chunks(ofCount: 2).map(Array.init))'}
# A package named by its source URL for `scm`, and its identifier in the registry.
SCM_URL=${E2E_SWIFT_SCM_URL:-https://github.com/apple/swift-system.git}
SCM_ID=${E2E_SWIFT_SCM_ID:-apple.swift-system}
# A release for `extras`, and one whose manifest has alternates for other Swift versions.
RELEASE=${E2E_SWIFT_RELEASE:-apple/swift-argument-parser/1.6.0}
LINKED=${E2E_SWIFT_LINKED:-apple/swift-collections/1.7.7}
PARALLEL=${E2E_SWIFT_PARALLEL:-16}
CLIENT_LOCK=${E2E_SWIFT_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="swift"'
}
upstream_bytes() { # upstream bytes so far
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="swift"'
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

# The resolve of one run, in its own directory below the client's: the project copied, its own
# SwiftPM paths, the registry set, then `swift package resolve`. Prints its time and checks its
# Package.resolved and the fingerprints SwiftPM recorded against the direct run's. Arguments: the
# run's name, the registry (`direct` or the cache), `frozen` (the direct run's Package.resolved)
# or `resolve` (none), and `keep` to keep the run's directory.
resolve() {
  on_client "$DIR" "$1" "$2" "$3" "${4:-}" "$UPSTREAM" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 registry=$3 mode=$4 keep=$5 upstream=$6
export PATH=$base/toolchain/usr/bin:$PATH
cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp -r project "$work/project"
paths=(--config-path "$work/config" --security-path "$work/security" --cache-path "$work/cache")
cd "$work/project"
url=$registry
if [ "$registry" = direct ]; then url=$upstream; fi
swift package-registry set --global "${paths[@]}" "$url" >/dev/null
if [ "$mode" = frozen ]; then cp "$base/direct.resolved" Package.resolved; fi
start=$(date +%s.%N)
swift package "${paths[@]}" resolve --replace-scm-with-registry >"$base/$run.log" 2>&1 ||
  { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
# Each release's archive and manifest checksums SwiftPM recorded, without the registry's URL.
for file in "$work/security/fingerprints"/*.json; do
  jq -r --arg id "$(basename "$file" .json)" '.versionFingerprints | to_entries[] | .key as $v
    | .value.registry | to_entries[] | "\($id) \($v) \(.key) \(.value.fingerprint)"' "$file"
done | sort >"$base/$run.fingerprints"
cp Package.resolved "$base/$run.resolved"
printf '  %s: %.1f s, %s packages, %s checksums recorded\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(jq '.pins | length' Package.resolved)" "$(wc -l <"$base/$run.fingerprints")"
cd "$base"
fail=0
if [ "$(jq -r '[.pins[].kind] | unique | join(",")' "$run.resolved")" != registry ]; then
  echo "  a pin is not a registry release:"; jq -c '.pins[]' "$run.resolved"; fail=1
fi
if [ -n "$(find "$work/project/.build/repositories" -mindepth 1 -print -quit 2>/dev/null)" ]; then
  echo "  SwiftPM cloned a repository"; fail=1
fi
if [ "$registry" != direct ]; then
  if cmp -s direct.fingerprints "$run.fingerprints"; then
    echo "  every archive's and manifest's checksum equals the direct run's"
  else
    echo "  checksums differ from the direct run's:"; diff direct.fingerprints "$run.fingerprints" | head; fail=1
  fi
  if cmp -s direct.resolved "$run.resolved"; then
    echo "  Package.resolved equals the direct run's"
  else
    echo "  Package.resolved differs from the direct run's:"; diff direct.resolved "$run.resolved" | head -20; fail=1
  fi
fi
[ -n "$keep" ] || rm -r -- "$work"
exit "$fail"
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
  lines=$(access_since "$since" | jq -c 'select(.cache == "swift")')
  FETCHED=$((after - before))
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB); by kind, result and status:"
  jq -r '(.path | sub("^/swift"; "") | if endswith(".zip") then "archive" elif endswith("Package.swift") then "manifest"
      elif startswith("/identifiers") then "identifiers" elif test("^/[^/]+/[^/]+$") then "releases" else "metadata" end)
      + " " + .result + " " + (.status | tostring)' <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    # A token for /swift-auth, made for this run; only its digest goes to the server.
    od -An -N16 -tx1 /dev/urandom | tr -d ' \n' >"$TOKEN_FILE"
    digest=$(printf '%s' "$(cat "$TOKEN_FILE")" | sha256sum | cut -d' ' -f1)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$STORAGE" "$digest" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 upstream=$6 storage=$7 digest=$8
user=$unit
# A rerun's own unit holds the port: stopped first, so the port is free for nothing else.
if systemctl cat "$unit" >/dev/null 2>&1; then sudo systemctl stop "$unit"; fi
if ss -Htln "sport = :$port" | grep -q .; then echo "  port $port is taken" >&2; exit 1; fi
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
# A test CA and the listener's certificate for the address the client uses.
work=$(mktemp -d -p "$HOME")
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=cachedaddy e2e swift CA" \
  -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$host" -keyout "$work/key.pem" \
  -out "$work/req.pem" 2>/dev/null
if [[ $host =~ ^[0-9.]+$ ]]; then san="IP:$host"; else san="DNS:$host"; fi
printf 'subjectAltName=%s\n' "$san" >"$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
  -days 2 -extfile "$work/ext.cnf" -out "$work/cert.pem" 2>/dev/null
sudo install -m 0644 "$work/ca.pem" "/etc/$unit/ca.pem"
sudo install -m 0644 "$work/cert.pem" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$work/key.pem" "/etc/$unit/key.pem"
for f in ca.key ca.pem ca.srl key.pem req.pem ext.cnf cert.pem; do rm -f -- "$work/$f"; done
rmdir "$work"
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
tls = { cert = "/etc/$unit/cert.pem", key = "/etc/$unit/key.pem" }

[[auth]]
name = "local"
type = "static"
principals = [{ name = "ci", token_sha256 = "$digest" }]

[[cache]]
name = "swift"
type = "swift"
hosts = ["$host"]
path_prefix = "/swift"
upstream = "$upstream"
fetch = { redirect_hosts = ["$storage"] }

[[cache]]
name = "swift-auth"
type = "swift"
hosts = ["$host"]
path_prefix = "/swift-auth"
upstream = "$upstream"
fetch = { redirect_hosts = ["$storage"] }
auth = ["local"]

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$user" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy swift end-to-end cache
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
sudo -u "$user" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable -q "$unit"
EOF
    ok=$?
    # The client trusts the test CA in its system store, the only one SwiftPM on Linux reads.
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" >"$E2E_OUT/swift-ca.pem" || ok=1
    on_client "$(cat "$E2E_OUT/swift-ca.pem")" "$CLIENT_CA" <<'EOF' || ok=1
set -eu
ca=$1 path=$2
printf '%s\n' "$ca" | sudo tee "$path" >/dev/null
sudo update-ca-certificates >/dev/null
EOF
    [ "$ok" = 0 ] && fresh_store
    check $? "swift: $E2E_UNIT serves on $BASE and $AUTH_BASE, the client trusts its test CA"
    ;;

  client)
    on_client "$DIR" "$VERSION" "$PACKAGES" "$PRODUCTS" "$MAIN" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 packages=$3 products=$4 main=$5
mkdir -p "$base"
cd "$base"
# What the toolchain links with and runs, as swift.org lists it for Ubuntu.
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq binutils build-essential git gnupg \
  libcurl4-openssl-dev libncurses-dev libpython3-dev libsqlite3-0 libxml2-dev libz3-dev \
  pkg-config tzdata unzip zlib1g-dev >/dev/null
. /etc/os-release
platform=$ID$VERSION_ID # ubuntu26.04
file=swift-$version-RELEASE-$platform.tar.gz
url=https://download.swift.org/swift-$version-release/${platform//./}/swift-$version-RELEASE/$file
if [ ! -x toolchain/usr/bin/swift ] || ! toolchain/usr/bin/swift --version 2>&1 | grep -q "Swift version $version "; then
  [ -f "$file" ] || curl -fsSL -o "$file" "$url"
  curl -fsSL -o "$file.sig" "$url.sig"
  # swift.org's keys (served compressed, so --compressed), then the signature.
  curl -fsSL --compressed -o all-keys.asc https://www.swift.org/keys/all-keys.asc
  export GNUPGHOME=$base/gnupg
  mkdir -p -m 0700 "$GNUPGHOME"
  gpg --batch --quiet --import all-keys.asc 2>/dev/null
  gpg --batch --verify "$file.sig" "$file" 2>&1 | grep 'Good signature' | sed 's/^gpg: /  /'
  if [ -d toolchain ]; then rm -r -- toolchain; fi
  mkdir toolchain
  tar -xzf "$file" -C toolchain --strip-components=1
fi
echo "  $(toolchain/usr/bin/swift --version 2>&1 | head -1)"
if [ -d project ]; then rm -r -- project; fi
mkdir -p project/Sources/App
cat >project/Package.swift <<SWIFT
// swift-tools-version:5.9
import PackageDescription

let package = Package(
  name: "App",
  dependencies: [
    $packages
  ],
  targets: [
    .executableTarget(name: "App", dependencies: [
      $products
    ]),
  ]
)
SWIFT
printf '%s\n' "$main" >project/Sources/App/main.swift
echo "  project written: $(grep -c '\.package(' project/Package.swift) packages"
EOF
    check $? "swift: SwiftPM $VERSION installed, its signature checked, project written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.resolved direct.fingerprints
EOF
    resolve direct direct resolve
    check $? "swift: the project resolved directly from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "swift: $E2E_UNIT restarted on an empty store"
    ;;

  cold)
    measured cold -- resolve cold "$BASE" resolve
    check $? "swift: cold resolve through the cache, Package.resolved and checksums equal to the direct run's"
    ;;

  warm)
    measured warm -- resolve warm "$BASE" frozen keep
    check $? "swift: warm resolve through the cache, Package.resolved and checksums equal to the direct run's"
    [ "$FETCHED" = 0 ]
    check $? "swift: the warm run inside the TTLs fetched nothing upstream ($FETCHED)"
    ;;

  build)
    on_client "$DIR" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 lock=$2
exec 9>"$lock"; flock 9
export PATH=$base/toolchain/usr/bin:$PATH
work=$base/work-warm
cd "$work/project"
start=$(date +%s.%N)
swift build --config-path "$work/config" --security-path "$work/security" --cache-path "$work/cache" \
  >"$base/build.log" 2>&1 || { tail -30 "$base/build.log"; exit 1; }
printf '  swift build: %.1f s\n' "$(echo "$(date +%s.%N) - $start" | bc)"
echo "  the program prints: $(.build/debug/App 2>&1 | tail -1)"
cd "$base" && rm -r -- "$work"
EOF
    check $? "swift: the project built from the packages resolved through the cache, and ran"
    ;;

  scm)
    since=$(server_now)
    on_client "$DIR" "$BASE" "$SCM_URL" "$SCM_ID" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 url=$3 id=$4
export PATH=$base/toolchain/usr/bin:$PATH
work=$base/work-scm
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work/project/Sources/Lib"
cd "$work/project"
cat >Package.swift <<SWIFT
// swift-tools-version:5.9
import PackageDescription

let package = Package(
  name: "Lib",
  dependencies: [.package(url: "$url", from: "1.0.0")],
  targets: [.target(name: "Lib")]
)
SWIFT
echo 'public let e2e = 1' >Sources/Lib/Lib.swift
paths=(--config-path "$work/config" --security-path "$work/security" --cache-path "$work/cache")
swift package-registry set --global "${paths[@]}" "$cache" >/dev/null
swift package "${paths[@]}" resolve --replace-scm-with-registry >"$base/scm.log" 2>&1 ||
  { tail -30 "$base/scm.log"; exit 1; }
jq -c '.pins[] | {identity, kind, originalLocation, version: .state.version}' Package.resolved | sed 's/^/  /'
fail=0
[ "$(jq -r --arg id "$id" '.pins[] | select(.identity == $id) | .kind' Package.resolved)" = registry ] || fail=1
if [ -n "$(find .build/repositories -mindepth 1 -print -quit 2>/dev/null)" ]; then echo "  SwiftPM cloned a repository"; fail=1; fi
cd "$base" && rm -r -- "$work"
exit "$fail"
EOF
    check $? "swift: a package named by its source URL resolved as a registry release through the cache, no git"
    lookups=$(access_since "$since" | jq -c 'select(.cache == "swift" and (.path | startswith("/swift/identifiers")))')
    echo "  /identifiers lookups: $(jq -r '.status | tostring' <<<"$lookups" | sort | uniq -c | tr '\n' ' ')"
    [ -n "$lookups" ]
    check $? "swift: SwiftPM asked the cache's /identifiers"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 lock=$4
exec 9>"$lock"; flock 9
export PATH=$base/toolchain/usr/bin:$PATH
cd "$base"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  cp -r project "$work/project"
  (cd "$work/project" && swift package-registry set --global --config-path "$work/config" \
    "$cache" >/dev/null)
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/project" && swift package --config-path "$work/config" --security-path "$work/security" \
    --cache-path "$work/cache" resolve --replace-scm-with-registry) >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold resolves: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  for file in "$work/security/fingerprints"/*.json; do
    jq -r --arg id "$(basename "$file" .json)" '.versionFingerprints | to_entries[] | .key as $v
      | .value.registry | to_entries[] | "\($id) \($v) \(.key) \(.value.fingerprint)"' "$file"
  done 2>/dev/null | sort >"par-$i.fingerprints"
  if cmp -s direct.fingerprints "par-$i.fingerprints" && cmp -s direct.resolved "$work/project/Package.resolved"; then
    echo "  run $i: pins and checksums equal the direct run's"
  else
    echo "  run $i: differs"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.fingerprints"; rm -r -- "$work"
done
exit "$fail"
EOF
    check $? "swift: $PARALLEL parallel cold resolves succeeded, each with pins and checksums equal to the direct run's"
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "swift")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    # A key is the path in lowercase (scopes and names are case-insensitive).
    distinct=$(jq -r 'select(.result == "miss") | .path | ascii_downcase' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    archives=$(jq -r 'select(.result == "miss") | .path | ascii_downcase | select(endswith(".zip"))' <<<"$lines" | sort -u | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)) ($(( ($(upstream_bytes) - bytes) / 1048576 )) MB), distinct objects fetched $distinct (archives $archives), misses $misses"
    # Each archive is a 303 to the registry's storage, followed: two upstream requests.
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$((after - before))" -le "$((distinct + archives))" ]
    check $? "swift: one upstream fetch per object under $PARALLEL parallel resolves"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" "$UPSTREAM" "$RELEASE" "$LINKED" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 upstream=$3 release=$4 linked=$5
cd "$base"
fail=0
json='Accept: application/vnd.swift.registry.v1+json'
package=${release%/*}
# The release list: API version 1, its release URLs naming the cache.
curl -fsS -D list.head -o list.json -H "$json" "$cache/$package"
version=$(sed -n 's/^content-version: *//Ip' list.head | tr -d '\r')
echo "  $package: Content-Version $version, $(jq '.releases | length' list.json) releases"
[ "$version" = 1 ] || fail=1
urls=$(jq -r '.releases[].url // empty' list.json)
if [ -n "$urls" ]; then
  outside=$(grep -vc "^$cache/" <<<"$urls" || true)
  echo "  releases' urls: $(wc -l <<<"$urls"), $outside not the cache's"; [ "$outside" = 0 ] || fail=1
fi
rm -f list.head list.json
# A manifest with alternates for other Swift versions: its Link field names the cache, and
# each alternate, fetched through the cache, equals the registry's.
swift='Accept: application/vnd.swift.registry.v1+swift'
curl -fsS -D manifest.head -o /dev/null -H "$swift" "$cache/$linked/Package.swift"
links=$(sed -n 's/^link: *//Ip' manifest.head | tr -d '\r')
rm -f manifest.head
echo "  $linked/Package.swift Link: ${links:0:200}"
alternates=$(grep -o '<[^>]*>; rel="alternate"' <<<"$links" | sed 's/^<\([^>]*\)>.*/\1/')
[ -n "$alternates" ] || { echo "  no alternate manifest named"; fail=1; }
for alternate in $alternates; do
  case $alternate in "$cache/"*) ;; *) echo "  $alternate is not the cache's"; fail=1; continue ;; esac
  mine=$(curl -fsS -H "$swift" "$alternate" | sha256sum | cut -d' ' -f1)
  theirs=$(curl -fsS -H "$swift" "$upstream/${alternate#"$cache/"}" | sha256sum | cut -d' ' -f1)
  echo "  ${alternate#"$cache/"}: equal to the registry's: $([ "$mine" = "$theirs" ] && echo yes || echo no)"
  [ "$mine" = "$theirs" ] || fail=1
done
# A release's checksum, through the cache and directly, and its archive's SHA-256 both ways.
mine=$(curl -fsS -H "$json" "$cache/$release" | jq -r '.resources[] | select(.name == "source-archive") | .checksum')
theirs=$(curl -fsS -H "$json" "$upstream/$release" | jq -r '.resources[] | select(.name == "source-archive") | .checksum')
zip=$(curl -fsS -H 'Accept: application/vnd.swift.registry.v1+zip' "$cache/$release.zip" | sha256sum | cut -d' ' -f1)
direct=$(curl -fsSL -H 'Accept: application/vnd.swift.registry.v1+zip' "$upstream/$release.zip" | sha256sum | cut -d' ' -f1)
echo "  $release: checksum $mine through the cache, $theirs directly; archive $zip through the cache, $direct directly"
[ "$mine" = "$theirs" ] && [ "$zip" = "$mine" ] && [ "$direct" = "$mine" ] || fail=1
# A manifest for a Swift version with none of its own: the registry's redirect, followed.
code=$(curl -sS -o manifest -w '%{http_code}' -H 'Accept: application/vnd.swift.registry.v1+swift' \
  "$cache/$release/Package.swift?swift-version=5.5")
echo "  Package.swift?swift-version=5.5: $code, $(head -1 manifest)"
[ "$code" = 200 ] && head -1 manifest | grep -q swift-tools-version || fail=1
rm -f manifest
# Another API version and a write: refused as a registry refuses them.
code=$(curl -sS -o v2 -w '%{http_code}' -H 'Accept: application/vnd.swift.registry.v2+json' "$cache/$package")
echo "  API version 2: $code, $(cat v2)"; [ "$code" = 400 ] || fail=1
rm -f v2
code=$(curl -sS -o /dev/null -w '%{http_code}' -X PUT -H "$json" "$cache/$release")
echo "  PUT /$release: $code"; [ "$code" = 405 ] || fail=1
# A login, which a cache without auth schemes answers itself: everyone is admitted.
code=$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H "$json" "$cache/login")
echo "  POST /login: $code"; [ "$code" = 200 ] || fail=1
code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache/availability")
echo "  /availability: $code"; [ "$code" = 200 ] || fail=1
for _ in 1 2 3; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' -H "$json" "$cache/cachedaddy-e2e/no-such-package")
  [ "$code" = 404 ] || { echo "  a missing package: $code"; fail=1; }
done
echo "  a missing package: 404 three times"
# A client probing layouts asks for paths that read as a release whose version the registry
# rejects: the registry's own 4xx, never a 5xx.
for probe in "api/registry/${package#*/}" "swift/$package"; do
  code=$(curl -sS -o probe -w '%{http_code}' -H "$json" "$cache/$probe")
  echo "  probe /$probe: $code, $(head -c 200 probe)"
  case $code in 4??) ;; *) fail=1 ;; esac
done
rm -f probe
exit "$fail"
EOF
    check $? "swift: API version and links, checksums through the cache and directly, refusals, a login, a missing package"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
    ;;

  login)
    since=$(server_now)
    on_client "$DIR" "$AUTH_BASE" "$(cat "$TOKEN_FILE")" <<'EOF' >"$E2E_OUT/swift-login.txt"
set -uo pipefail
base=$HOME/$1 cache=$2 token=$3
export PATH=$base/toolchain/usr/bin:$PATH
work=$base/work-login
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
cp -r "$base/project" "$work/project"
# Its own SwiftPM paths and netrc file (SwiftPM wants the file to exist).
paths=(--config-path "$work/config" --security-path "$work/security" --cache-path "$work/cache")
: >"$work/netrc"
security=(--netrc-file "$work/netrc")
cd "$work/project"
swift package-registry set --global "${paths[@]}" "$cache" >/dev/null
if swift package "${paths[@]}" "${security[@]}" resolve --replace-scm-with-registry >"$work/anonymous.log" 2>&1; then
  echo "ANONYMOUS ALLOWED"
else
  echo "ANONYMOUS REFUSED: $(grep -m1 -o 'error: .*' "$work/anonymous.log" | cut -c1-200)"
fi
host=${cache#https://}; host=${host%%[:/]*}
# A login succeeded when SwiftPM saved the credentials: SwiftPM 6.4.3 on Linux often aborts
# as it exits after a successful login (Foundation's "_MultiHandle deallocated with non-zero
# retain count"), losing its buffered "Login successful.", whatever the server; its exit status
# is printed, not judged.
login() { # <name> <netrc user> <secret> <credential arguments>...
  local name=$1 user=$2 secret=$3 status
  shift 3
  swift package-registry login "$cache" "$@" --no-confirm "${paths[@]}" "${security[@]}" \
    >"$work/$name.log" 2>&1
  status=$?
  if grep -q '_MultiHandle deallocated' "$work/$name.log"; then status="$status, aborted at exit"; fi
  echo "  $name login: exit $status"
  grep -qxF "machine $host login $user password $secret" "$work/netrc"
}
if login wrong token "not-$token" --token "not-$token"; then echo "WRONG TOKEN ACCEPTED"; else
  echo "WRONG TOKEN REFUSED: $(grep -m1 -o 'failed: .*' "$work/wrong.log" | cut -c1-200)"; fi
if login basic ci "$token" --username ci --password "$token"; then echo "BASIC LOGGED IN"; else
  echo "BASIC LOGIN FAILED"; tail -5 "$work/basic.log"; fi
if login token token "$token" --token "$token"; then echo "TOKEN LOGGED IN"; else
  echo "TOKEN LOGIN FAILED"; tail -5 "$work/token.log"; fi
echo "  netrc: $(sed "s/$token/<token>/" "$work/netrc" | tr '\n' ';')"
echo "  registries.json authentication: $(jq -c '.authentication' "$work/config/registries.json")"
if swift package "${paths[@]}" "${security[@]}" resolve --replace-scm-with-registry >"$work/resolve.log" 2>&1; then
  for file in "$work/security/fingerprints"/*.json; do
    jq -r --arg id "$(basename "$file" .json)" '.versionFingerprints | to_entries[] | .key as $v
      | .value.registry | to_entries[] | "\($id) \($v) \(.key) \(.value.fingerprint)"' "$file"
  done | sort >"$work/fingerprints"
  if cmp -s "$base/direct.resolved" Package.resolved && cmp -s "$base/direct.fingerprints" "$work/fingerprints"; then
    echo "RESOLVED: $(jq '.pins | length' Package.resolved) pins and their checksums equal the direct run's"
  else
    echo "RESOLVED DIFFERENTLY"; diff "$base/direct.resolved" Package.resolved | head
  fi
else
  echo "RESOLVE FAILED"; tail -10 "$work/resolve.log"
fi
cd "$base" && rm -r -- "$work"
EOF
    sed 's/^/  /' "$E2E_OUT/swift-login.txt"
    lines=$(access_since "$since" | jq -c 'select(.cache == "swift-auth")')
    echo "  /swift-auth access lines by method, status and principal:"
    jq -r '[.method, (.status | tostring), (.principal // "-")] | join(" ")' <<<"$lines" |
      sort | uniq -c | sed 's/^ */    /'
    grep -q '^ANONYMOUS REFUSED' "$E2E_OUT/swift-login.txt" &&
      grep -q '^WRONG TOKEN REFUSED' "$E2E_OUT/swift-login.txt" &&
      grep -qx 'BASIC LOGGED IN' "$E2E_OUT/swift-login.txt" &&
      grep -qx 'TOKEN LOGGED IN' "$E2E_OUT/swift-login.txt" &&
      grep -q '^RESOLVED: ' "$E2E_OUT/swift-login.txt"
    check $? "swift: /swift-auth refuses SwiftPM without credentials and a wrong token, takes \`swift package-registry login\`, then resolves"
    ;;

  stop)
    on_client "$CLIENT_CA" <<'EOF'
set -eu
if [ -f "$1" ]; then sudo rm -- "$1"; sudo update-ca-certificates --fresh >/dev/null; fi
echo "  removed the test CA from the client's system store"
EOF
    rm -f -- "$TOKEN_FILE" "$E2E_OUT/swift-ca.pem"
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "swift: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
