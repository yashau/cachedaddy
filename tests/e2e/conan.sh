#!/usr/bin/env bash
# Conan 2 remotes through the cache with the real Conan client: the `conan` protocol under /conan
# (ConanCenter), /conan-auth (the same, behind client authentication) and /conan-local (a
# conan_server on the client, which this script fills, for a new revision). Its own unit on the
# server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_CONAN_UNIT with its own user, configuration and data
#             directory; plain HTTP on E2E_CONAN_PORT; starts it on an empty store. A token for
#             /conan-auth is made here (its digest in the configuration, the token kept in
#             E2E_OUT for the login step).
#   client    installs Conan E2E_CONAN_VERSION and conan_server (the same version) from PyPI into
#             a virtual environment on the client, and writes the profile the installs use
#             (E2E_CONAN_PROFILE: settings ConanCenter publishes binaries for).
#   direct    `conan install --build=never` of E2E_CONAN_REQUIRES (prebuilt binaries only; one
#             of them needs a version range resolved, which is a search) in an empty Conan home,
#             straight from ConanCenter: every recipe and package revision, and every package's
#             files, of each run through the cache must match.
#   fresh     restarts the unit on an empty store.
#   cold      the same install through the cache in an empty Conan home: the same revisions and
#   warm      files as direct. warm asks nothing upstream.
#   list      `conan list` through the cache (recipes by pattern, a recipe's revisions, a
#             revision's binaries, a binary's revisions) equals the same from ConanCenter.
#   paths     the protocol's edges with curl: ping's capabilities, every file the cold run read
#             equal to upstream's, a package archive's SHA-256 the one ConanCenter names, a HEAD,
#             two spellings of a search one entry, a missing recipe (404), a path outside the API
#             (404, never asked upstream), an upload (405).
#   login     /conan-auth: Conan without credentials is refused; `conan remote login` with the
#             token, then a `conan list` and an install through it.
#   update    a revision-update case on /conan-local (fresh for E2E_CONAN_LOCAL_TTL): a recipe
#             uploaded to the conan_server and installed through the cache; a new revision
#             uploaded; `conan install --update` through the cache sees it once the cache's
#             `latest` has expired, not before.
#   parallel  on an empty store, E2E_CONAN_PARALLEL installs at once, each in its own Conan home:
#             every file fetched upstream once.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user); stops the
#             conan_server and deletes the client's scratch directory.
# Needs sudo on the server. Usage: conan.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CONAN_UNIT:-cachedaddy-conan}
E2E_ADMIN=${E2E_CONAN_ADMIN:-127.0.0.1:28259}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CONAN_PORT:-18259}
HOST=${E2E_CONAN_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/conan"
AUTH_BASE="http://$HOST:$PORT/conan-auth"
LOCAL_BASE="http://$HOST:$PORT/conan-local"
UPSTREAM=${E2E_CONAN_UPSTREAM:-https://center2.conan.io}
# The conan_server the update step fills, on the client, and how the server reaches it.
SERVER_PORT=${E2E_CONAN_SERVER_PORT:-19259}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
LOCAL_UPSTREAM=${E2E_CONAN_LOCAL_UPSTREAM:-http://$CLIENT_ADDR:$SERVER_PORT}
LOCAL_TTL=${E2E_CONAN_LOCAL_TTL:-30}
DIR=${E2E_CONAN_CLIENT_DIR:-e2e-conan} # on the client, under its home
VERSION=${E2E_CONAN_VERSION:-2.34.0}
# One reference per line, each installed by `--requires`; a version range is resolved by a search.
REQUIRES=${E2E_CONAN_REQUIRES:-'zlib/[>=1.3.1 <1.4]
spdlog/1.16.0
openssl/3.6.0'}
# Settings ConanCenter builds binaries for (Linux, x86_64, GCC 13): `--build=never` then finds
# a binary for every package, whatever the client's own compiler is.
PROFILE=${E2E_CONAN_PROFILE:-'[settings]
os=Linux
arch=x86_64
build_type=Release
compiler=gcc
compiler.version=13
compiler.libcxx=libstdc++11
compiler.cppstd=gnu17'}
PARALLEL=${E2E_CONAN_PARALLEL:-16}
# A lock on the client that memory-heavy runs of every script share.
CLIENT_LOCK=${E2E_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT
TOKEN_FILE=$E2E_OUT/conan-token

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

# The access lines since a time, summarised: requests by kind, status and result.
summarise() {
  jq -r '[.method, (.path | sub("^/conan(-auth|-local)?"; "") | sub("^/v2/conans/[^/]+/[^/]+/[^/]+/[^/]+"; "<ref>") | sub("/revisions/[0-9a-f]+"; "/revisions/<rev>"; "g") | sub("/packages/[0-9a-f]+"; "/packages/<id>")), .status, .result] | map(tostring) | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# The access lines since a time, once the journal has the last of them (it takes a moment).
settled() {
  sleep 2
  access_since "$1"
}

# The client's environment: Conan's virtual environment first on PATH, never asking a question.
ENVIRONMENT='base=$HOME/$1
export PATH=$base/venv/bin:$PATH'

# A fresh Conan home at $base/<run>/home whose one remote is $2 (named `cache`), or ConanCenter
# when it is empty; never interactive.
HOME_SETUP='home() {
  local run=$1 url=$2
  if [ -d "$base/$run" ]; then rm -r -- "$base/$run"; fi
  mkdir -p "$base/$run"
  export CONAN_HOME=$base/$run/home
  conan remote list >/dev/null
  echo "core:non_interactive=True" >"$CONAN_HOME/global.conf"
  if [ -n "$url" ]; then
    conan remote remove conancenter >/dev/null
    conan remote add cache "$url" >/dev/null
  fi
}'

# One `conan install` on the client, in the empty Conan home $base/<run>: the references against
# the remote $2 (ConanCenter when empty). Prints `TIME <s>`, then `PKG <ref#rrev:id#prev> <sha256
# of its files>` for each package installed.
RUN=$ENVIRONMENT'
'$HOME_SETUP'
url=$2 run=$3 requires=$4
home "$run" "$url"
args=()
while read -r ref; do [ -n "$ref" ] && args+=(--requires="$ref"); done <<<"$requires"
start=$(date +%s.%N)
conan install "${args[@]}" -pr:a "$base/profile" --build=never >"$base/$run/install.log" 2>&1
status=$?
end=$(date +%s.%N)
if [ "$status" != 0 ]; then echo "conan install FAILED ($status):"; tail -20 "$base/$run/install.log"; exit 1; fi
printf "TIME %.1f\n" "$(echo "$end - $start" | bc)"
conan list "*:*#*" --format=json 2>/dev/null >"$base/$run/list.json"
python3 -I - "$base/$run/list.json" <<"PY" | while read -r pref; do
import json, sys
for ref, recipe in json.load(open(sys.argv[1]))["Local Cache"].items():
    for rrev, revision in recipe.get("revisions", {}).items():
        for pid, package in revision.get("packages", {}).items():
            for prev in package.get("revisions", {}):
                print(f"{ref}#{rrev}:{pid}#{prev}")
PY
  folder=$(conan cache path "$pref")
  sum=$(cd "$folder" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c1-16)
  echo "PKG $pref $sum"
done
'

run() { # <remote url, empty for ConanCenter> <run>: one install, its lines in $E2E_OUT/conan-<run>.txt
  printf '%s' "$RUN" | on_client "$DIR" "$1" "$2" "$REQUIRES" >"$E2E_OUT/conan-$2.txt"
}

# Compares a run's packages with the direct run's.
compare() { # run-output direct-output
  if diff <(grep '^PKG' "$1") <(grep '^PKG' "$2") >/dev/null; then
    echo "  $(grep -c '^PKG' "$1") packages with the same revisions and files as direct"
    [ "$(grep -c '^PKG' "$1")" -gt 0 ]
  else
    echo "  differs from direct:"
    diff <(grep '^PKG' "$1") <(grep '^PKG' "$2") | sed 's/^/    /'
    return 1
  fi
}

# Writes the unit's configuration and restarts it, its store kept.
configure() { # <token digest>
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$LOCAL_UPSTREAM" "$LOCAL_TTL" "$1" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 upstream=$5 local=$6 ttl=$7 digest=$8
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

[[auth]]
name = "local"
type = "static"
principals = [{ name = "ci", token_sha256 = "$digest" }]

[[cache]]
name = "conan"
type = "conan"
hosts = ["$host"]
path_prefix = "/conan"
upstream = "$upstream"

[[cache]]
name = "conan-auth"
type = "conan"
hosts = ["$host"]
path_prefix = "/conan-auth"
upstream = "$upstream"
auth = ["local"]

[[cache]]
name = "conan-local"
type = "conan"
hosts = ["$host"]
path_prefix = "/conan-local"
upstream = "$local"
list_ttl = "${ttl}s"

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$unit" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
if systemctl is-active -q "$unit"; then sudo systemctl restart "$unit"; fi
EOF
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
Description=cachedaddy Conan end-to-end cache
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
    ok=$?
    # A token for /conan-auth, made for this run; only its digest goes to the server.
    od -An -N16 -tx1 /dev/urandom | tr -d ' \n' >"$TOKEN_FILE"
    configure "$(printf '%s' "$(cat "$TOKEN_FILE")" | sha256sum | cut -d' ' -f1)" || ok=1
    fresh_store || ok=1
    check "$ok" "conan: $E2E_UNIT serves on $BASE, $AUTH_BASE and $LOCAL_BASE"
    ;;

  client)
    on_client "$DIR" "$VERSION" "$PROFILE" <<EOF
set -euo pipefail
$ENVIRONMENT
version=\$2 profile=\$3
mkdir -p "\$base"
if ! "\$base/venv/bin/conan" --version 2>/dev/null | grep -qx "Conan version \$version"; then
  python3 -m venv "\$base/venv"
  "\$base/venv/bin/pip" install -q "conan==\$version" "conan-server==\$version" >"\$base/pip.log" 2>&1
fi
printf '%s\n' "\$profile" >"\$base/profile"
echo "  \$(conan --version), \$(python3 --version)"
EOF
    check $? "conan: Conan $VERSION and conan_server on the client"
    ;;

  direct)
    run "" direct
    ok=$?
    grep '^TIME' "$E2E_OUT/conan-direct.txt" | sed 's/^/  /'
    grep '^PKG' "$E2E_OUT/conan-direct.txt" | cut -d' ' -f2 | sed 's/^/  /'
    [ "$(grep -c '^PKG' "$E2E_OUT/conan-direct.txt")" -gt 0 ] || { ok=1; cat "$E2E_OUT/conan-direct.txt"; }
    check "$ok" "conan: conan install straight from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "conan: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    since=$(server_now)
    before=$(metrics | metric_sum http_client_request_duration_seconds_count)
    run "$BASE" "$step"
    ok=$?
    compare "$E2E_OUT/conan-$step.txt" "$E2E_OUT/conan-direct.txt" || { ok=1; grep -v '^PKG' "$E2E_OUT/conan-$step.txt"; }
    after=$(metrics | metric_sum http_client_request_duration_seconds_count)
    lines=$(settled "$since")
    printf '  %s, upstream requests %s; requests by method, path, status and result:\n' \
      "$(grep '^TIME' "$E2E_OUT/conan-$step.txt" || echo 'no time')" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "conan: $step conan install through the cache equals direct"
    if [ "$step" = warm ]; then
      # The ping is answered by the cache itself; everything else must be a hit.
      misses=$(jq -r 'select(.result != "hit" and .result != "synthesised") | .path' <<<"$lines" | wc -l)
      hits=$(jq -r 'select(.result == "hit") | .path' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$hits" -gt 0 ] && [ "$((after - before))" = 0 ]
      check $? "conan: warm asked nothing upstream (hits $hits, non-hits $misses, upstream requests $((after - before)))"
    else
      jq -r 'select(.path | test("/files/.")) | .path' <<<"$lines" | sort -u >"$E2E_OUT/conan-files.txt"
    fi
    ;;

  list)
    on_client "$DIR" "$BASE" "$UPSTREAM" <<EOF >"$E2E_OUT/conan-list.txt"
set -uo pipefail
$ENVIRONMENT
$HOME_SETUP
cache=\$2 upstream=\$3
home list "\$cache"
conan remote add center "\$upstream" >/dev/null
rrev=\$(conan list "zlib/1.3.1#latest" -r center --format=json 2>/dev/null | python3 -I -c 'import json,sys; print(next(iter(json.load(sys.stdin)["center"]["zlib/1.3.1"]["revisions"])))')
pid=\$(conan list "zlib/1.3.1#\$rrev:*" -r center --format=json 2>/dev/null | python3 -I -c 'import json,sys; print(sorted(json.load(sys.stdin)["center"]["zlib/1.3.1"]["revisions"]["'\$rrev'"]["packages"])[0])')
for pattern in "zlib/*" "zlib/1.3.1#*" "zlib/1.3.1#\$rrev:*" "zlib/1.3.1#\$rrev:\$pid#*"; do
  conan list "\$pattern" -r cache --format=json >"\$base/list/cache.json" 2>"\$base/list/cache.err"
  conan list "\$pattern" -r center --format=json >"\$base/list/center.json" 2>"\$base/list/center.err"
  # The same entries, each a recipe, revision, package or package revision; never none.
  python3 -I - "\$base/list" "\$pattern" <<'PY'
import json, sys
base, pattern = sys.argv[1], sys.argv[2]
def entries(remote):
    try:
        tree = json.load(open(f"{base}/{remote}.json"))[remote]
    except (OSError, ValueError, KeyError) as error:
        return f"unreadable ({error}): {open(f'{base}/{remote}.err').read()[-300:]}"
    def count(node):
        n = 0
        for key in ("revisions", "packages"):
            for child in node.get(key, {}).values():
                n += 1 + count(child)
        return n
    return json.dumps(tree, sort_keys=True), len(tree) + sum(count(r) for r in tree.values())
ours, theirs = entries("cache"), entries("center")
if isinstance(ours, tuple) and ours == theirs and ours[1] > 0:
    print(f"SAME {pattern} ({ours[1]} entries)")
else:
    print(f"DIFFERS {pattern}: {str(ours)[:300]} / {str(theirs)[:300]}")
PY
done
EOF
    ok=$?
    sed 's/^/  /' "$E2E_OUT/conan-list.txt"
    [ "$(grep -c '^SAME' "$E2E_OUT/conan-list.txt")" = 4 ] || ok=1
    check "$ok" "conan: conan list through the cache equals ConanCenter's (recipes, revisions, binaries, package revisions)"
    ;;

  paths)
    since=$(server_now)
    on_client "$BASE" "$UPSTREAM" "$(cat "$E2E_OUT/conan-files.txt")" <<'EOF' >"$E2E_OUT/conan-paths.txt"
set -u
cache=$1 upstream=$2 files=$3
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
echo "capabilities $(curl -s -D - -o /dev/null "$cache/v1/ping" | tr -d '\r' | sed -n 's/^x-conan-server-capabilities: //Ip')"
same=0 differ=0 named=0
for path in $files; do
  path=${path#/conan}
  ours=$(curl -s "$cache$path" | sha256sum | cut -d' ' -f1)
  theirs=$(curl -s -D "$HOME/conan-paths.h" "$upstream$path" | sha256sum | cut -d' ' -f1)
  if [ "$ours" = "$theirs" ]; then same=$((same + 1)); else differ=$((differ + 1)); fi
  [ "$(tr -d '\r' <"$HOME/conan-paths.h" | sed -n 's/^x-checksum-sha256: //Ip')" = "$ours" ] && named=$((named + 1))
done
rm -f -- "$HOME/conan-paths.h"
echo "files $same same, $differ differ, $named as upstream names them"
first=$(echo "$files" | head -1)
echo "head $(code -I "$cache${first#/conan}")"
a=$(curl -s "$cache/v2/conans/search?q=zlib%2F%2A" | sha256sum)
b=$(curl -s "$cache/v2/conans/search?q=zlib/*&ignored=1" | sha256sum)
[ "$a" = "$b" ] && echo "search spellings same" || echo "search spellings differ"
echo "missing $(code "$cache/v2/conans/no-such-recipe-e2e/1.0/_/_/latest")"
echo "outside $(code "$cache/v1/conans/zlib/1.3.1/_/_/download_urls")"
echo "upload $(code -X PUT --data-binary x "$cache${first#/conan}")"
EOF
    sed 's/^/  /' "$E2E_OUT/conan-paths.txt"
    lines=$(settled "$since")
    summarise <<<"$lines"
    outside=$(jq -r 'select(.path | startswith("/conan/v1/conans")) | .result' <<<"$lines")
    n=$(wc -l <"$E2E_OUT/conan-files.txt")
    expect=$(printf 'capabilities revisions\nfiles %s same, 0 differ, %s as upstream names them\nhead 200\nsearch spellings same\nmissing 404\noutside 404\nupload 405' "$n" "$n")
    [ "$(cat "$E2E_OUT/conan-paths.txt")" = "$expect" ] && [ "$n" -gt 0 ] && [ "$outside" != miss ]
    check $? "conan: ping claims revisions; $n files equal upstream's and its named SHA-256; one search entry; 404s and a 405"
    ;;

  login)
    since=$(server_now)
    on_client "$DIR" "$AUTH_BASE" "$(cat "$TOKEN_FILE")" <<EOF >"$E2E_OUT/conan-login.txt"
set -uo pipefail
$ENVIRONMENT
$HOME_SETUP
cache=\$2 token=\$3
home login "\$cache"
# `conan list` reports a remote's error in its output and still exits 0.
conan list "zlib/1.3.1" -r cache >"\$base/login/refused.log" 2>&1
if grep -q 'ERROR:' "\$base/login/refused.log"; then echo "ANONYMOUS REFUSED: \$(grep -m1 -o 'ERROR:.*' "\$base/login/refused.log")"; else echo "ANONYMOUS ALLOWED"; fi
conan remote login cache ci -p "\$token" >"\$base/login/login.log" 2>&1 && echo "LOGGED IN" || { echo "LOGIN FAILED"; tail -5 "\$base/login/login.log"; }
conan list "zlib/1.3.1" -r cache >"\$base/login/list.log" 2>&1
if grep -q 'ERROR:' "\$base/login/list.log"; then cat "\$base/login/list.log"; else grep -q 'zlib/1.3.1' "\$base/login/list.log" && echo "LISTED"; fi
conan install --requires=zlib/1.3.1 -pr:a "\$base/profile" --build=never >"\$base/login/install.log" 2>&1 && echo "INSTALLED" || tail -10 "\$base/login/install.log"
EOF
    sed 's/^/  /' "$E2E_OUT/conan-login.txt"
    summarise <<<"$(settled "$since")"
    grep -q '^ANONYMOUS REFUSED' "$E2E_OUT/conan-login.txt" && grep -qx 'LOGGED IN' "$E2E_OUT/conan-login.txt" &&
      grep -qx LISTED "$E2E_OUT/conan-login.txt" && grep -qx INSTALLED "$E2E_OUT/conan-login.txt"
    check $? "conan: /conan-auth refuses Conan without credentials, takes \`conan remote login\` with the token"
    ;;

  update)
    on_client "$DIR" "$SERVER_PORT" "$LOCAL_BASE" "$LOCAL_TTL" <<EOF >"$E2E_OUT/conan-update.txt"
set -uo pipefail
$ENVIRONMENT
$HOME_SETUP
port=\$2 cache=\$3 ttl=\$4
server=\$base/server
# A version of this run alone, so the cache has never seen it.
version=1.\$(date +%s)
# A conan_server of our own, empty on every run: anyone reads, demo writes.
if [ -f "\$server/server.pid" ]; then kill "\$(cat "\$server/server.pid")" 2>/dev/null && sleep 1; fi
if [ -d "\$server" ]; then rm -r -- "\$server"; fi
{
  mkdir -p "\$server"
  secret() { od -An -N16 -tx1 /dev/urandom | tr -d ' \n'; }
  cat >"\$server/server.conf" <<CONF
[server]
jwt_secret: \$(secret)
jwt_expire_minutes: 120
ssl_enabled: False
port: \$port
public_port:
host_name: localhost
authorize_timeout: 1800
disk_storage_path: ./data
disk_authorize_timeout: 1800
updown_secret: \$(secret)

[write_permissions]
*/*@*/*: demo

[read_permissions]
*/*@*/*: *

[users]
demo: demo
CONF
  nohup conan_server --server_dir "\$server" >"\$server/server.log" 2>&1 &
  echo \$! >"\$server/server.pid"
  for _ in \$(seq 1 50); do curl -s -o /dev/null "http://127.0.0.1:\$port/v1/ping" && break; sleep 0.2; done
}
# The publisher: a header-only recipe, created and uploaded straight to the conan_server.
home publisher ""
conan remote add local "http://127.0.0.1:\$port" >/dev/null
conan remote login local demo -p demo >/dev/null 2>&1
conan profile detect >/dev/null 2>&1
mkdir -p "\$base/publisher/recipe"
cd "\$base/publisher/recipe"
cat >conanfile.py <<'PY'
from conan import ConanFile
from conan.tools.files import copy


class Hello(ConanFile):
    name = "hello-e2e"
    package_type = "header-library"
    exports_sources = "hello.h"
    no_copy_source = True

    def package(self):
        copy(self, "hello.h", self.source_folder, self.package_folder)

    def package_id(self):
        self.info.clear()
PY
publish() { # <greeting>: a new revision, uploaded; prints its revision
  echo "#define HELLO \"\$1\"" >hello.h
  conan create . --version \$version >"\$base/publisher/create.log" 2>&1 || { tail -10 "\$base/publisher/create.log" >&2; return 1; }
  conan upload "hello-e2e/\$version" -r local -c >"\$base/publisher/upload.log" 2>&1 || { tail -10 "\$base/publisher/upload.log" >&2; return 1; }
  conan list "hello-e2e/\$version#latest" -r local --format=json 2>/dev/null | python3 -I -c 'import json,sys; print(next(iter(json.load(sys.stdin)["local"][sys.argv[1]]["revisions"])))' "hello-e2e/\$version"
}
installed() { # the revision the consumer's Conan home holds
  CONAN_HOME=\$base/consumer/home conan list "hello-e2e/\$version#latest" --format=json 2>/dev/null | python3 -I -c 'import json,sys; print(next(iter(json.load(sys.stdin)["Local Cache"][sys.argv[1]]["revisions"])))' "hello-e2e/\$version"
}
install() { # [--update]
  CONAN_HOME=\$base/consumer/home conan install --requires=hello-e2e/\$version "\$@" >"\$base/consumer/install.log" 2>&1 || { tail -10 "\$base/consumer/install.log" >&2; return 1; }
}
first=\$(publish "first")
echo "PUBLISHED first \$first"
( home consumer "\$cache"; conan profile detect >/dev/null 2>&1 )
install && echo "INSTALLED \$(installed)"
second=\$(publish "second")
echo "PUBLISHED second \$second"
published=\$(date +%s)
install --update && echo "UPDATED EARLY \$(installed)"
# Past the cache's list_ttl, the cache asks the remote again.
sleep \$(( ttl + 2 - (\$(date +%s) - published) ))
install --update && echo "UPDATED LATE \$(installed)"
echo "HEADER \$(cat "\$(CONAN_HOME=\$base/consumer/home conan cache path "hello-e2e/\$version#\$(installed):da39a3ee5e6b4b0d3255bfef95601890afd80709")/hello.h")"
EOF
    ok=$?
    sed 's/^/  /' "$E2E_OUT/conan-update.txt"
    first=$(sed -n 's/^PUBLISHED first //p' "$E2E_OUT/conan-update.txt")
    second=$(sed -n 's/^PUBLISHED second //p' "$E2E_OUT/conan-update.txt")
    [ -n "$first" ] && [ -n "$second" ] && [ "$first" != "$second" ] &&
      grep -qx "INSTALLED $first" "$E2E_OUT/conan-update.txt" &&
      grep -qx "UPDATED EARLY $first" "$E2E_OUT/conan-update.txt" &&
      grep -qx "UPDATED LATE $second" "$E2E_OUT/conan-update.txt" &&
      grep -q '^HEADER #define HELLO "second"' "$E2E_OUT/conan-update.txt" || ok=1
    check "$ok" "conan: a new revision on the remote is installed through the cache once its latest expires (${LOCAL_TTL}s), not before"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    on_client "$DIR" "$BASE" "$PARALLEL" "$CLIENT_LOCK" "$RUN" "$REQUIRES" <<'EOF'
set -uo pipefail
dir=$1 server=$2 n=$3 lock=$4 runner=$5 requires=$6
# Many Python processes at once: one such run at a time on the client.
exec 9>"$lock"
flock 9
base=$HOME/$dir
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do bash -c "$runner" -- "$dir" "$server" "p$i" "$requires" >"$base/p$i.out" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold conan install runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
sets=$(for i in $(seq 1 "$n"); do grep '^PKG' "$base/p$i.out" | sha256sum | cut -c1-16; done | sort | uniq -c)
echo "  results: $sets"
[ "$(wc -l <<<"$sets")" = 1 ] || { fail=1; grep -h FAILED -A20 "$base"/p*.out | head -40; }
for i in $(seq 1 "$n"); do
  if [ -d "$base/p$i" ]; then rm -r -- "$base/p$i"; fi
  rm -f -- "$base/p$i.out"
done
exit "$fail"
EOF
    check $? "conan: $PARALLEL parallel cold conan install runs got the same packages"
    lines=$(settled "$since")
    echo "  requests by method, path, status and result:"; summarise <<<"$lines"
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r 'select(.result != "synthesised") | .path' <<<"$lines" | sort -u | wc -l)
    echo "  resources $distinct, fetched upstream $fetched, requests $(wc -l <<<"$lines")"
    [ "$twice" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "conan: $PARALLEL parallel cold runs fetched each resource upstream once ($distinct)"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "conan: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -u
base=$HOME/$1
if [ -f "$base/server/server.pid" ]; then kill "$(cat "$base/server/server.pid")" 2>/dev/null; fi
if [ -d "$base" ]; then rm -r -- "$base"; fi
echo "  stopped the conan_server, deleted $base"
EOF
    rm -f -- "$TOKEN_FILE"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
