#!/usr/bin/env bash
# cachedaddy behind Envoy terminating TLS, with real clients. cachedaddy listens on plain HTTP on
# the server's loopback and trusts only that address's forwarded headers; Envoy (an official
# release binary, its sha256 checked) serves HTTPS on E2E_ENVOY_PORT with a certificate from a
# test CA this script makes, and forwards over HTTP/1.1 or HTTP/2 (h2c). The client trusts the
# CA through its system store and reaches the server by name through /etc/hosts.
#   setup     the CA and certificate, cachedaddy as unit E2E_ENVOY_UNIT (one name, every
#             ecosystem below its own path, OCI at the root), and Envoy as unit
#             E2E_ENVOY_PROXY_UNIT; both started, cachedaddy on an empty store.
#   client    trusts the CA (system store), names the server in /etc/hosts, pins the clients
#             with mise in a client directory, and fetches Composer's phar (its sha256 checked).
#   proxy-h1 / proxy-h2 / proxy-defaults / proxy-noscrub
#             renders envoy.yaml and restarts Envoy: the tuned configuration to cachedaddy over
#             HTTP/1.1, the same over h2c, Envoy's default timeouts (HTTP/1.1), and the tuned
#             one without removing the client's X-Forwarded-Host.
#   fresh     restarts cachedaddy on an empty store.
#   urls      every rewriting protocol's documents through Envoy name https://<name>:<port>,
#             never cachedaddy's own address.
#   npm pip uv cargo composer go oci apt git large
#             each client through Envoy into empty client caches, cold then warm: time, upstream
#             requests (the warm run must make none), and the URLs the client recorded.
#   timeout   a download throttled past 15 s through Envoy (the large file and an OCI layer):
#             it must complete under the tuned configuration and is reset under the defaults.
#   spoof     forwarding fields a client sends through Envoy, and straight to cachedaddy's
#             port from an untrusted address: neither changes base_url or the client address
#             (under proxy-noscrub, the client's X-Forwarded-Host sets base_url's authority,
#             and its Forwarded still changes nothing).
#   untrusted cachedaddy without trusted_proxies behind the same Envoy: base_url falls back to
#             the socket's scheme, and npm fails on the tarball URLs; trusted_proxies restored.
#   cleanup   stops and removes both units, their data, configuration and binaries, the CA from
#             the client's store, the hosts line and the client directory.
# Needs sudo, openssl and curl on the server; sudo, mise, php, git, curl and jq on the client.
# Usage: envoy.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_ENVOY_UNIT:-cachedaddy-envoy}
E2E_ADMIN=${E2E_ENVOY_ADMIN:-127.0.0.1:28145}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
# The name the client uses, in the certificate and the client's /etc/hosts.
NAME=${E2E_ENVOY_NAME:-envoy.$E2E_DOMAIN}
PORT=${E2E_ENVOY_PORT:-18445}
# cachedaddy's plain listener, on the server's loopback: Envoy's only peer.
BACKEND_PORT=${E2E_ENVOY_BACKEND_PORT:-18145}
PROXY_UNIT=${E2E_ENVOY_PROXY_UNIT:-cachedaddy-envoy-proxy}
PROXY_ADMIN_PORT=${E2E_ENVOY_PROXY_ADMIN_PORT:-19145}
ENVOY_VERSION=${E2E_ENVOY_VERSION:-1.40.2}
ENVOY_SHA256=${E2E_ENVOY_SHA256:-1d64506e25c1844f146162ddb2ece7010fa4e784faddb40a079021491f1f03cc}
BASE="https://$NAME:$PORT"
INTERNAL="127.0.0.1:$BACKEND_PORT"
DIR=${E2E_ENVOY_CLIENT_DIR:-e2e-envoy} # on the client, under its home
NODE=${E2E_ENVOY_NODE:-26.13.1}
PYTHON=${E2E_ENVOY_PYTHON:-3.12.15}
UV=${E2E_ENVOY_UV:-0.13.9}
RUST=${E2E_ENVOY_RUST:-1.100.0}
GO=${E2E_ENVOY_GO:-1.27.3}
CRANE=${E2E_ENVOY_CRANE:-0.22.1}
COMPOSER_VERSION=${E2E_ENVOY_COMPOSER_VERSION:-2.11.3}
COMPOSER_SHA256=${E2E_ENVOY_COMPOSER_SHA256:-04f8b003da4e3a2459056591fbfebd02b4dc3e5adeb158616b90cf55a65113ec}
# What each client fetches.
NPM_PACKAGES=${E2E_ENVOY_NPM_PACKAGES:-express@4 @types/node@22 @babel/core@7 lodash@4}
PYPI_PACKAGES=${E2E_ENVOY_PYPI_PACKAGES:-requests rich pydantic}
CRATES=${E2E_ENVOY_CRATES:-'serde = { version = "1", features = ["derive"] }
anyhow = "1"
regex = "1"'}
COMPOSER_PACKAGES=${E2E_ENVOY_COMPOSER_PACKAGES:-monolog/monolog:^3 guzzlehttp/guzzle:^7}
GO_IMPORTS=${E2E_ENVOY_GO_IMPORTS:-github.com/spf13/cobra golang.org/x/text/language}
OCI_IMAGE=${E2E_ENVOY_OCI_IMAGE:-docker.io/library/python:3.13-slim}
APT_SUITE=${E2E_ENVOY_APT_SUITE:-resolute}
APT_PACKAGES=${E2E_ENVOY_APT_PACKAGES:-hello jq}
GIT_REPO=${E2E_ENVOY_GIT_REPO:-BurntSushi/ripgrep}
# A large file on GitHub releases, and its sha256: Envoy's own release binary (102 MiB).
LARGE_PATH=${E2E_ENVOY_LARGE_PATH:-/envoyproxy/envoy/releases/download/v$ENVOY_VERSION/envoy-$ENVOY_VERSION-linux-x86_64}
LARGE_SHA256=${E2E_ENVOY_LARGE_SHA256:-$ENVOY_SHA256}
# The throttled rate of the `timeout` step: slow enough that the file outlasts 15 s.
SLOW_RATE=${E2E_ENVOY_SLOW_RATE:-1M}
DATA=/var/lib/$E2E_UNIT
PCONF=/etc/$PROXY_UNIT
MARK="# cachedaddy-envoy-e2e"

upstream_fetches() { # upstream requests so far, of one cache or all
  metrics | metric_sum http_client_request_duration_seconds_count "${1:+cache=\"$1\"}"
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

# Writes cachedaddy's configuration, with `trusted_proxies` when the argument is `trusted`, and
# restarts it.
configure() {
  on_server "$E2E_UNIT" "$BACKEND_PORT" "$E2E_ADMIN" "$NAME" "$1" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 name=$4 trust=$5
trusted=''
[ "$trust" = trusted ] && trusted='trusted_proxies = ["127.0.0.1/32"]'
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

# Plain HTTP on loopback: Envoy is the only peer, and the only one whose forwarded headers count.
[[listener]]
address = "127.0.0.1:$port"
$trusted

[[cache]]
name = "oci"
type = "oci"
hosts = ["$name"]
fetch = { redirect_hosts = ["production.cloudfront.docker.com", "pkg-containers.githubusercontent.com"] }

[[cache]]
name = "npm"
type = "npm"
hosts = ["$name"]
path_prefix = "/npm"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$name"]
path_prefix = "/pypi"

[[cache]]
name = "crates"
type = "crates"
hosts = ["$name"]
path_prefix = "/crates"

[[cache]]
name = "composer"
type = "composer"
hosts = ["$name"]
path_prefix = "/composer"

[[cache]]
name = "go"
type = "go"
hosts = ["$name"]
path_prefix = "/go"

[[cache]]
name = "apt"
type = "apt"
hosts = ["$name"]
path_prefix = "/apt"

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[[cache]]
name = "git"
type = "git"
hosts = ["$name"]
path_prefix = "/github"
refs_ttl = "30m"
max_request_body = "8MiB"

[[cache]]
name = "github"
type = "http"
hosts = ["$name"]
path_prefix = "/gh"
preset = "github-releases"
fetch = { redirect_hosts = ["release-assets.githubusercontent.com", "objects.githubusercontent.com"] }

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
sudo systemctl restart "$unit"
EOF
  wait_ready
}

# Renders envoy.yaml for a mode (h1, h2, defaults, noscrub) and restarts Envoy.
proxy() {
  local mode=$1 upstream=http_protocol_options tuned=keep scrub=keep
  case $mode in
  h1) ;;
  h2) upstream=http2_protocol_options ;;
  defaults) tuned=drop ;;
  noscrub) scrub=drop ;;
  *) echo "unknown mode $mode" >&2; return 1 ;;
  esac
  local rendered
  rendered=$(sed -e "s|@LISTEN_ADDRESS@|0.0.0.0|; s|@LISTEN_PORT@|$PORT|" \
    -e "s|@CERT@|$PCONF/cert.pem|; s|@KEY@|$PCONF/key.pem|" \
    -e "s|@BACKEND_ADDRESS@|127.0.0.1|; s|@BACKEND_PORT@|$BACKEND_PORT|" \
    -e "s|@UPSTREAM_PROTOCOL@|$upstream|; s|@ADMIN_PORT@|$PROXY_ADMIN_PORT|" \
    -e "$([ $tuned = drop ] && echo '/#@tuned$/d' || echo 's| *#@tuned$||')" \
    -e "$([ $scrub = drop ] && echo '/#@scrub$/d' || echo 's| *#@scrub$||')" \
    "$E2E_DIR/envoy.yaml")
  on_server "$PROXY_UNIT" "$PCONF" "$mode" "$PROXY_ADMIN_PORT" "$PORT" "$rendered" <<'EOF'
set -eu
unit=$1 conf=$2 mode=$3 admin=$4 port=$5
config=$(mktemp -p "$HOME")
printf '%s\n' "$6" >"$config"
sudo install -m 0640 -o root -g "$unit" "$config" "$conf/envoy.yaml"
rm -- "$config"
echo "$mode" | sudo tee "$conf/mode" >/dev/null
sudo -u "$unit" "/usr/local/lib/$unit/envoy" --mode validate --config-path "$conf/envoy.yaml" \
  --disable-hot-restart --log-level error >/dev/null
sudo systemctl restart "$unit"
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$admin/ready" >/dev/null 2>&1 && ss -ltn "sport = :$port" | grep -q LISTEN && exit 0
  sleep 0.1
done
echo "envoy is not ready" >&2; exit 1
EOF
}

# The mode Envoy runs in.
proxy_mode() { ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "$PCONF/mode"; }

# One Envoy counter, from its admin listener on the server.
envoy_stat() {
  ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://127.0.0.1:$PROXY_ADMIN_PORT/stats?filter=$1" |
    awk -F': ' -v n="$1" '$1 == n { print $2 }'
}

# Runs a client step on the client (see client_run) and measures the upstream requests of the
# caches named, and the access lines' results. Arguments: the cache, the tool, the run.
measured() {
  local cache=$1 tool=$2 run=$3 before since after lines ok passed
  before=$(upstream_fetches "$cache")
  since=$(server_now)
  client_run "$tool" "$run"
  ok=$?
  after=$(upstream_fetches "$cache")
  lines=$(access_since "$since" | jq -c --arg c "$cache" 'select(.cache == $c)')
  # Pass-through requests (Composer's install notification) go upstream every time.
  passed=$(jq -r 'select(.result == "pass") | .path' <<<"$lines" | grep -c .)
  FETCHED=$((after - before - passed))
  echo "  $tool $run: requests $(grep -c . <<<"$lines"), upstream $FETCHED (+$passed passed through); results:" \
    "$(jq -r '.result + "/" + (.status | tostring)' <<<"$lines" | sort | uniq -c | xargs)"
  echo "| $tool | $(proxy_mode) | $run | $(cat "$E2E_OUT/envoy-$tool-$run.time" 2>/dev/null) | $FETCHED |" \
    >>"$E2E_OUT/envoy-results.md"
  return "$ok"
}

# The client's side of one tool's run, into empty client caches. Prints the time and whether the
# URLs the client recorded name the public base and never the internal one.
client_run() {
  local tool=$1 run=$2 out
  out=$(on_client "$DIR" "$tool" "$run" "$BASE" "$INTERNAL" "$NPM_PACKAGES" "$PYPI_PACKAGES" \
    "$COMPOSER_PACKAGES" "$OCI_IMAGE" "$APT_SUITE" "$APT_PACKAGES" "$GIT_REPO" "$LARGE_PATH" \
    "$LARGE_SHA256" "$NAME:$PORT" <<'EOF'
set -euo pipefail
base=$HOME/$1 tool=$2 run=$3 cache=$4 internal=$5 npm_packages=$6 pypi_packages=$7
composer_packages=$8 image=$9 suite=${10} apt_packages=${11} repo=${12} large=${13}
large_sha=${14} authority=${15}
cd "$base"
# The pinned tools on PATH (mise's own exec would run them in its configuration's directory).
eval "$(mise env -s bash)"
work=$base/work-$tool-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
trap 'echo "  failed at line $LINENO:"; tail -20 "$work/out.log" 2>/dev/null | sed "s/^/  | /"' ERR
# Every client trusts the system store: node and Composer by the bundle's path, the others by
# their own default or their native-TLS switch.
bundle=/etc/ssl/certs/ca-certificates.crt
# Nothing but the cache: any request elsewhere fails on a closed port.
closed=http://127.0.0.1:9
export NO_PROXY=${authority%:*} no_proxy=${authority%:*}
urls=$work/urls.txt
: >"$urls"
start=$(date +%s.%N)
case $tool in
npm)
  mkdir -p "$work/project" && cd "$work/project"
  printf '{"name":"e2e-envoy","version":"0.0.0","private":true}\n' >package.json
  NODE_EXTRA_CA_CERTS=$bundle HTTPS_PROXY=$closed npm install \
    --registry "$cache/npm/" --cache "$work/npm-cache" --no-audit --no-fund --loglevel=error \
    --fetch-retries=0 \
    $npm_packages >"$work/out.log" 2>&1
  jq -r '.packages[] | .resolved // empty' package-lock.json >"$urls"
  ;;
pip)
  python -m venv "$work/venv"
  HTTPS_PROXY=$closed "$work/venv/bin/pip" install --no-cache-dir --quiet --report "$work/report.json" \
    --index-url "$cache/pypi/simple/" $pypi_packages >"$work/out.log" 2>&1
  jq -r '.install[].download_info.url' "$work/report.json" >"$urls"
  ;;
uv)
  python -m venv "$work/venv"
  HTTPS_PROXY=$closed UV_NATIVE_TLS=1 UV_CACHE_DIR=$work/uv-cache uv pip install \
    --python "$work/venv/bin/python" --index-url "$cache/pypi/simple/" -v $pypi_packages \
    >"$work/out.log" 2>&1
  grep -o 'https://[^ ]*\.whl' "$work/out.log" | sort -u >"$urls" || true
  ;;
cargo)
  cargo=$(rustup which cargo)
  PATH=$(dirname "$cargo"):$PATH
  mkdir -p "$work/home" && cp -r "$base/crates-project" "$work/project"
  printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%s/crates/index/"\n' \
    "$cache" >"$work/home/config.toml"
  (cd "$work/project" && CARGO_HOME=$work/home HTTPS_PROXY=$closed cargo fetch >"$work/out.log" 2>&1)
  curl -fsS "$cache/crates/index/config.json" | jq -r '.dl, .api // empty' >"$urls"
  ;;
composer)
  mkdir -p "$work/project" && cd "$work/project"
  printf '{"name":"e2e/envoy","require":{},"config":{"platform-check":false}}\n' >composer.json
  export COMPOSER_HOME=$work/home COMPOSER_CACHE_DIR=$work/composer-cache COMPOSER_NO_INTERACTION=1
  export HTTPS_PROXY=$closed
  php "$base/composer.phar" config -g repos.packagist composer "$cache/composer" 2>/dev/null
  php "$base/composer.phar" require --no-progress --prefer-dist --no-scripts $composer_packages \
    >"$work/out.log" 2>&1
  jq -r '.packages[] | .dist.mirrors[]?.url // empty, .["notification-url"] // empty' composer.lock |
    sort -u >"$urls"
  ;;
go)
  cp -r "$base/go-project" "$work/project" && cd "$work/project"
  export GOPROXY=$cache/go GOMODCACHE=$work/modcache GOCACHE=$work/gocache GOTOOLCHAIN=local
  export GOFLAGS=-modcacherw HTTPS_PROXY=$closed
  go mod tidy >"$work/out.log" 2>&1
  go build -o /dev/null . >>"$work/out.log" 2>&1
  ;;
oci)
  HTTPS_PROXY=$closed crane pull --platform linux/amd64 \
    "$authority/$image" "$work/image.tar" >"$work/out.log" 2>&1
  echo "  image: $(du -m "$work/image.tar" | cut -f1) MB"
  ;;
apt)
  mkdir -p "$work/lists/partial" "$work/cache/archives/partial" "$work/debs"
  echo "deb [signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] $cache/apt/ubuntu $suite main universe" \
    >"$work/sources.list"
  # An empty dpkg status: candidates come from this list alone, not the client's installed set.
  : >"$work/status"
  opts=(-o "Dir::Etc::SourceList=$work/sources.list" -o Dir::Etc::SourceParts=/nonexistent
    -o "Dir::State::status=$work/status"
    -o "Dir::State::Lists=$work/lists" -o "Dir::Cache=$work/cache" -o APT::Sandbox::User=root
    -o Acquire::https::Proxy=DIRECT -o Acquire::http::Proxy=DIRECT -o Debug::NoLocking=1)
  sudo apt-get "${opts[@]}" update >"$work/out.log" 2>&1
  (cd "$work/debs" && sudo apt-get "${opts[@]}" download $apt_packages >>"$work/out.log" 2>&1)
  grep -E '^(Get|Hit|Ign|Err)' "$work/out.log" | awk '{print $2}' | sort -u >"$urls"
  echo "  $(ls "$work/debs" | wc -l) packages downloaded, lists: $(du -sm "$work/lists" | cut -f1) MB"
  ;;
git)
  export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/
  HTTPS_PROXY=$closed GIT_TRACE_CURL_NO_DATA=1 GIT_TRACE_CURL=$work/curl.log git clone --quiet \
    "https://github.com/$repo" "$work/repo" >"$work/out.log" 2>&1
  git -C "$work/repo" fsck --full --no-progress >>"$work/out.log" 2>&1
  # The POSTs: their size and coding as git sent them.
  grep -E '=> Send header: (POST|Content-Length|Content-Encoding)' "$work/curl.log" |
    sed 's/.*Send header: //' | paste -sd' ' | sed 's/^/  sent: /' | cut -c1-300
  echo "  HEAD $(git -C "$work/repo" rev-parse HEAD), $(du -sm "$work/repo/.git" | cut -f1) MB"
  ;;
large)
  HTTPS_PROXY=$closed curl -fsS -o "$work/large" "$cache/gh$large"
  echo "$large_sha  $work/large" | sha256sum -c --quiet
  echo "  $(du -m "$work/large" | cut -f1) MB, sha256 as published"
  ;;
*) echo "unknown tool $tool" >&2; exit 1 ;;
esac
end=$(date +%s.%N)
printf '%.1f s\n' "$(echo "$end - $start" | bc)" >"$work/time"
echo "  time: $(cat "$work/time")"
if [ -s "$urls" ]; then
  echo "  recorded URLs: $(wc -l <"$urls"), e.g. $(head -1 "$urls")"
  if grep -q -F "$internal" "$urls" || grep -v -q -F "$cache/" "$urls"; then
    echo "  URLs not under $cache/:"; grep -v -F "$cache/" "$urls" | head -5; exit 1
  fi
fi
if [ -d "$work" ]; then sudo rm -r -- "$work"; fi
EOF
  )
  local rc=$?
  echo "$out"
  sed -n 's/^  time: //p' <<<"$out" >"$E2E_OUT/envoy-$tool-$run.time"
  return $rc
}

# Which cache each tool's requests go to.
cache_of() {
  case $1 in
  pip | uv) echo pypi ;;
  cargo) echo crates ;;
  large) echo github ;;
  *) echo "$1" ;;
  esac
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PROXY_UNIT" "$NAME" "$ENVOY_VERSION" "$ENVOY_SHA256" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 proxy=$3 name=$4 version=$5 sha=$6
for user in "$unit" "$proxy"; do
  id "$user" >/dev/null 2>&1 ||
    sudo useradd --system --home-dir "/var/lib/$user" --no-create-home --shell /usr/sbin/nologin "$user"
  sudo install -d -m 0755 "/usr/local/lib/$user"
  sudo install -d -m 0750 -o root -g "$user" "/etc/$user"
done
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
# Envoy's official release binary, checked against the release's sha256.
if ! echo "$sha  /usr/local/lib/$proxy/envoy" | sha256sum -c --quiet >/dev/null 2>&1; then
  download=$(mktemp -p "$HOME")
  curl -fsSL -o "$download" \
    "https://github.com/envoyproxy/envoy/releases/download/v$version/envoy-$version-linux-x86_64"
  echo "$sha  $download" | sha256sum -c --quiet
  sudo install -m 0755 "$download" "/usr/local/lib/$proxy/envoy"
  rm -- "$download"
fi
"/usr/local/lib/$proxy/envoy" --version | grep . | sed 's/^ */  /'
# A test CA and a certificate for the name, valid for a week; the CA's key goes with cleanup.
ca=/etc/$proxy/ca
sudo install -d -m 0700 "$ca"
sudo openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 7 \
  -subj "/CN=cachedaddy envoy e2e CA" -keyout "$ca/ca.key" -out "$ca/ca.pem" 2>/dev/null
sudo openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$name" \
  -keyout "$ca/key.pem" -out "$ca/leaf.csr" 2>/dev/null
printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth\n' "$name" | sudo tee "$ca/ext.cnf" >/dev/null
sudo openssl x509 -req -in "$ca/leaf.csr" -CA "$ca/ca.pem" -CAkey "$ca/ca.key" -CAcreateserial \
  -days 7 -extfile "$ca/ext.cnf" -out "$ca/cert.pem" 2>/dev/null
sudo install -m 0644 "$ca/cert.pem" "/etc/$proxy/cert.pem"
sudo install -m 0640 -o root -g "$proxy" "$ca/key.pem" "/etc/$proxy/key.pem"
for svc in cachedaddy envoy; do
  if [ $svc = cachedaddy ]; then
    u=$unit; desc="cachedaddy behind Envoy, end-to-end"
    exec_start="/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml"
    extra="ReadWritePaths=/var/lib/$unit
StateDirectory=$unit
StateDirectoryMode=0750"
  else
    u=$proxy; desc="Envoy terminating TLS for cachedaddy, end-to-end"
    exec_start="/usr/local/lib/$proxy/envoy --config-path /etc/$proxy/envoy.yaml --disable-hot-restart --log-level warn"
    extra=""
  fi
  sudo tee "/etc/systemd/system/$u.service" >/dev/null <<UNIT
[Unit]
Description=$desc
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$u
Group=$u
ExecStart=$exec_start
KillSignal=SIGTERM
TimeoutStopSec=30
LimitNOFILE=65536
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
$extra

[Install]
WantedBy=multi-user.target
UNIT
done
sudo systemctl daemon-reload
sudo systemctl enable -q "$unit" "$proxy"
EOF
    check $? "envoy: units installed, CA and certificate for $NAME made"
    configure trusted && fresh_store && proxy h1
    check $? "envoy: cachedaddy on $INTERNAL, Envoy on $BASE"
    ;;

  client)
    ca=$(ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "$PCONF/ca/ca.pem")
    on_client "$DIR" "$E2E_SERVER_ADDR" "$NAME" "$MARK" "$ca" "$NODE" "$PYTHON" "$UV" "$RUST" \
      "$GO" "$CRANE" "$COMPOSER_VERSION" "$COMPOSER_SHA256" "$CRATES" "$GO_IMPORTS" "$PORT" <<'EOF'
set -euo pipefail
base=$HOME/$1 addr=$2 name=$3 mark=$4 ca=$5 node=$6 python=$7 uv=$8 rust=$9 go=${10}
crane=${11} composer=${12} composer_sha=${13} crates=${14} go_imports=${15}
# The CA in the system store, the name in /etc/hosts.
printf '%s\n' "$ca" | sudo tee /usr/local/share/ca-certificates/cachedaddy-envoy-e2e.crt >/dev/null
sudo update-ca-certificates >/dev/null 2>&1
grep -q -F "$mark" /etc/hosts && sudo sed -i "\|$mark|d" /etc/hosts
echo "$addr $name $mark" | sudo tee -a /etc/hosts >/dev/null
mkdir -p "$base/crates-project/src" "$base/go-project"
cd "$base"
cat >mise.toml <<TOML
[tools]
node = "$node"
python = "$python"
uv = "$uv"
rust = { version = "$rust", profile = "minimal" }
go = "$go"
"aqua:google/go-containerregistry" = "$crane"
TOML
mise trust -q mise.toml
mise install -q >/dev/null
if ! echo "$composer_sha  composer.phar" | sha256sum -c --quiet >/dev/null 2>&1; then
  curl -fsSL -o composer.phar "https://getcomposer.org/download/$composer/composer.phar"
  echo "$composer_sha  composer.phar" | sha256sum -c --quiet
fi
printf '[package]\nname = "e2e-envoy"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n%s\n' \
  "$crates" >crates-project/Cargo.toml
printf 'fn main() {}\n' >crates-project/src/main.rs
printf 'module example.test/envoy\n\ngo 1.25\n' >go-project/go.mod
{
  echo 'package main'; echo; echo 'import ('
  for i in $go_imports; do printf '\t_ "%s"\n' "$i"; done
  echo ')'; echo; echo 'func main() {}'
} >go-project/main.go
mise exec -- node --version | sed 's/^/  node /'
mise exec -- uv --version | sed 's/^/  /'
mise exec -- go version | sed 's/^/  /'
mise exec -- crane version | sed 's/^/  crane /'
php composer.phar --version 2>/dev/null | sed 's/^/  /'
curl -fsS -o /dev/null -w '  %{http_version} %{http_code} through the system store\n' "https://$name:${16}/v2/"
EOF
    check $? "envoy: the client trusts the CA and names $NAME" ;;

  proxy-h1 | proxy-h2 | proxy-defaults | proxy-noscrub)
    proxy "${step#proxy-}"
    check $? "envoy: Envoy runs ${step#proxy-}" ;;

  fresh)
    fresh_store
    check $? "envoy: $E2E_UNIT restarted on an empty store" ;;

  urls)
    on_client "$BASE" "$INTERNAL" <<'EOF'
set -uo pipefail
cache=$1 internal=$2 fail=0
show() { # <label> <url> [curl args...]: the absolute URLs the document names
  local label=$1 url=$2 body; shift 2
  body=$(curl -fsS --compressed "$@" "$url") || { echo "  $label: request failed"; fail=1; return; }
  local found
  found=$(grep -oE 'https?://[^"<> ]+' <<<"$body" | grep -F -e "$internal" -e "${cache#https://}" | sort -u | head -3)
  echo "  $label: $(grep -o -F "$cache/" <<<"$body" | wc -l) public URLs, $(grep -o -F "$internal" <<<"$body" | wc -l) internal; $(head -1 <<<"$found")"
  if grep -q -F "$internal" <<<"$body" || ! grep -q -F "$cache/" <<<"$body"; then fail=1; fi
}
show "npm packument" "$cache/npm/express"
show "npm install-v1 packument" "$cache/npm/@types%2fnode" -H 'Accept: application/vnd.npm.install-v1+json'
show "npm version document" "$cache/npm/lodash/4.17.21"
show "PyPI simple page (HTML)" "$cache/pypi/simple/requests/"
show "PyPI simple page (JSON)" "$cache/pypi/simple/requests/" -H 'Accept: application/vnd.pypi.simple.v1+json'
show "crates config.json" "$cache/crates/index/config.json"
show "Composer packages.json" "$cache/composer/packages.json"
exit $fail
EOF
    check $? "envoy: rewritten documents name $BASE, never $INTERNAL" ;;

  npm | pip | uv | cargo | composer | go | oci | apt | git | large)
    cache=$(cache_of "$step")
    measured "$cache" "$step" cold
    check $? "envoy: $step cold through Envoy ($(proxy_mode))"
    measured "$cache" "$step" warm
    ok=$?
    [ "$FETCHED" = 0 ] || ok=1
    check $ok "envoy: $step warm through Envoy ($(proxy_mode)), $FETCHED upstream" ;;

  timeout)
    mode=$(proxy_mode)
    timeouts_before=$(envoy_stat cluster.cachedaddy.upstream_rq_timeout)
    # Warm the objects first, so only the client's own pace matters.
    out=$(on_client "$BASE" "$LARGE_PATH" "$LARGE_SHA256" "$SLOW_RATE" "$OCI_IMAGE" "$NAME:$PORT" "$DIR" <<'EOF'
set -uo pipefail
cache=$1 large=$2 sha=$3 rate=$4 image=$5 authority=$6 base=$HOME/$7
cd "$base"
curl -fsS -o /dev/null "$cache/gh$large"
# The image's largest layer for linux/amd64, by the manifest the cache serves.
ref=${image#*/}; repo=${image%%/*}/${ref%:*}; tag=${ref##*:}
digest=$(mise exec -- crane manifest --platform linux/amd64 "$authority/$image" |
  jq -r '.layers | max_by(.size) | .digest')
curl -fsS -o /dev/null "$cache/v2/$repo/blobs/$digest"
for target in "large $cache/gh$large" "layer $cache/v2/$repo/blobs/$digest"; do
  set -- $target
  start=$(date +%s.%N)
  curl -sS -o slow.bin --limit-rate "$rate" -w '%{http_code} %{size_download}' "$2" >slow.out 2>slow.err
  rc=$?
  printf '  %s at %s/s: curl exit %s, status and bytes %s, %.1f s %s\n' "$1" "$rate" "$rc" \
    "$(cat slow.out)" "$(echo "$(date +%s.%N) - $start" | bc)" "$(tr '\n' ' ' <slow.err)"
  echo "result $1 $rc"
  rm -f slow.bin slow.out slow.err
done
EOF
    )
    echo "$out" | grep -v '^result'
    timeouts=$(($(envoy_stat cluster.cachedaddy.upstream_rq_timeout) - timeouts_before))
    echo "  Envoy's cluster.cachedaddy.upstream_rq_timeout: +$timeouts"
    on_server "$PROXY_UNIT" <<'EOF' | tail -4
journalctl -u "$1" --since '-3min' -o cat --no-pager | grep '^envoy ' | grep -E ' (UT|SI|DC|UC|UR)[ ,]| 504 ' | sed 's/^/  /'
EOF
    for what in large layer; do
      rc=$(awk -v w="$what" '$1 == "result" && $2 == w { print $3 }' <<<"$out")
      if [ "$mode" = defaults ]; then
        [ "$rc" != 0 ] && [ "$timeouts" -gt 0 ]
        check $? "envoy: a throttled $what is cut short by Envoy's default 15 s route timeout"
      else
        [ "$rc" = 0 ]
        check $? "envoy: a throttled $what completes through Envoy ($mode)"
      fi
    done ;;

  spoof)
    mode=$(proxy_mode)
    since=$(server_now)
    # Through Envoy, a client claiming another scheme, port and address. The claimed host is the
    # cache's own name on another port, so a claim believed would show (another name is 404).
    on_client "$BASE" "$NAME" "$mode" <<'EOF'
set -uo pipefail
cache=$1 name=$2 mode=$3
dl=$(curl -fsS "$cache/crates/index/config.json" -H "Forwarded: for=192.0.2.66;proto=http;host=\"$name:9999\"" \
  -H "X-Forwarded-Host: $name:9998" -H 'X-Forwarded-Proto: http' -H 'X-Forwarded-For: 127.0.0.1' | jq -r .dl)
echo "  through Envoy ($mode), with Forwarded, X-Forwarded-Host, -Proto and -For from the client: dl = $dl"
case $mode:$dl in
noscrub:"https://$name:9998/"*) exit 0 ;; # Envoy passed X-Forwarded-Host on; Forwarded ignored
noscrub:*) exit 1 ;;
*:"$cache/"*) exit 0 ;;
*) exit 1 ;;
esac
EOF
    ok=$?
    if [ "$mode" = noscrub ]; then
      check $ok "envoy: without removing it, a client's X-Forwarded-Host through Envoy sets base_url, its Forwarded nothing"
    else
      check $ok "envoy: a client's forwarding fields through Envoy change nothing ($mode)"
    fi
    client=$(access_since "$since" | jq -r 'select(.cache == "crates") | .client' | sort -u | xargs)
    echo "  client address in the access log: $client"
    [ "$client" = "${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}" ]
    check $? "envoy: the access log names the client's own address, not a claimed one ($mode)"
    # Straight to cachedaddy's port, from an address that is not a trusted proxy (the server's
    # own non-loopback address), and from loopback (trusted) for contrast.
    on_server "$E2E_SERVER_ADDR" "$BACKEND_PORT" "$NAME:$PORT" "$NAME" <<'EOF'
set -uo pipefail
addr=$1 port=$2 authority=$3 name=$4 fail=0
for from in "$addr" 127.0.0.1; do
  dl=$(curl -fsS --interface "$from" "http://127.0.0.1:$port/crates/index/config.json" \
    -H "Host: $authority" -H "X-Forwarded-Host: $name:9999" -H 'X-Forwarded-Proto: https' | jq -r .dl)
  echo "  straight to cachedaddy from $from, X-Forwarded-Host: $name:9999: dl = $dl"
  case $from:$dl in
  "$addr:http://$authority/"*) ;;
  "127.0.0.1:https://$name:9999/"*) ;;
  *) fail=1 ;;
  esac
done
exit $fail
EOF
    check $? "envoy: forwarded fields count only from the trusted proxy" ;;

  untrusted)
    configure untrusted
    on_client "$BASE" "$DIR" "$NAME:$PORT" <<'EOF'
set -uo pipefail
cache=$1 base=$HOME/$2 authority=$3 fail=0
dl=$(curl -fsS "$cache/crates/index/config.json" | jq -r .dl)
echo "  crates dl without trusted_proxies: $dl"
case $dl in "http://$authority/"*) ;; *) fail=1 ;; esac
tarball=$(curl -fsS "$cache/npm/lodash/4.17.21" | jq -r .dist.tarball)
echo "  npm tarball without trusted_proxies: $tarball"
cd "$base" && eval "$(mise env -s bash)"
work=$base/work-untrusted
mkdir -p "$work" && cd "$work" && printf '{"name":"u","version":"0.0.0","private":true}\n' >package.json
if NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt timeout 120 npm install \
  --registry "$cache/npm/" --cache "$work/cache" --no-audit --no-fund --fetch-retries=0 lodash@4.17.21 >out.log 2>&1; then
  echo "  npm install succeeded"; fail=1
else
  echo "  npm install failed: $(grep -m1 -E 'npm (error|ERR)' out.log | cut -c1-200)"
fi
cd "$base" && rm -r -- "$work"
exit $fail
EOF
    check $? "envoy: without trusted_proxies base_url has the socket's scheme and npm fails"
    configure trusted
    check $? "envoy: trusted_proxies restored" ;;

  cleanup)
    on_server "$E2E_UNIT" "$PROXY_UNIT" <<'EOF'
set -u
for unit in "$1" "$2"; do
  sudo systemctl disable --now -q "$unit" 2>/dev/null
  sudo rm -f -- "/etc/systemd/system/$unit.service"
  for path in "/var/lib/$unit" "/etc/$unit" "/usr/local/lib/$unit"; do
    if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
  done
  id "$unit" >/dev/null 2>&1 && sudo userdel "$unit"
done
sudo systemctl daemon-reload
EOF
    check $? "envoy: units, data, configuration and binaries removed from the server"
    on_client "$DIR" "$MARK" <<'EOF'
set -u
base=$HOME/$1 mark=$2
sudo rm -f /usr/local/share/ca-certificates/cachedaddy-envoy-e2e.crt
sudo update-ca-certificates --fresh >/dev/null 2>&1
sudo sed -i "\|$mark|d" /etc/hosts
if [ -d "$base" ]; then sudo rm -r -- "$base"; fi
! grep -q -F "$mark" /etc/hosts && ! test -e /etc/ssl/certs/cachedaddy-envoy-e2e.pem
EOF
    check $? "envoy: the CA, the hosts line and the client directory removed from the client" ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
