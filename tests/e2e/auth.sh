#!/usr/bin/env bash
# Client authentication (R42) with every ecosystem's real client. One unit on the server serves
# two layers in one process:
#   - the caches under test, on a TLS listener (E2E_AUTH_PORT), at https://$HOST/<ecosystem>
#     (OCI at https://$OCI_HOST/), each needing the principals of one `static` scheme: `ci`
#     with a token, `alice` with an Argon2 password;
#   - behind them, through a logging proxy (auth-logger.py, which records every request's
#     fields), anonymous caches of the same protocols on a loopback listener, in front of the
#     real upstreams.
# So the logger sees exactly what the caches under test send upstream: no client credential may
# ever appear there (R22).
#   setup      installs the binary as unit E2E_AUTH_UNIT with its own user, configuration, data
#              directory and the logger; a token for `ci` (`cachedaddy new-token`) and a hash for
#              `alice` (`cachedaddy hash-password`); names the hosts on the client and installs
#              the clients this script pins there (go, rust, gradle and cosign by mise, PHP from
#              the distribution, composer.phar checked by SHA-256).
#   challenge  each cache answers a request without credentials 401 with its Basic challenge, a
#              wrong token 401, and the token (Bearer, Basic, bare) 200.
#   <eco>      for http pypi npm oci apt maven gradle go crates composer git tuf: the
#              ecosystem's client without credentials and with wrong ones fails; configured
#              with the token (and for some with alice's password) it succeeds.
#   limit      refused credentials from one address: 401 until the listener's limit, then 429.
#   upstream   no request the logger saw carries an Authorization or Cookie field, the token
#              or the password; prints the requests seen per cache.
#   metrics    cachedaddy_auth_total by result and principal.
#   stop       stops and disables the unit and the logger, deletes their files and the unit's
#              user, the client's host names and scratch directory.
# Needs sudo on both hosts; the client has the e2e test CA trusted (00-setup.sh), mise with
# node, python, uv and crane (tests/lab's client), podman, npm, maven, git and a JDK.
# Usage: auth.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_AUTH_UNIT:-cachedaddy-auth}
E2E_ADMIN=${E2E_AUTH_ADMIN:-127.0.0.1:28140}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_AUTH_PORT:-18140}
LOGGER_PORT=${E2E_AUTH_LOGGER_PORT:-18141}
INNER_PORT=${E2E_AUTH_INNER_PORT:-18142}
HOST=${E2E_AUTH_HOST:-auth.$E2E_DOMAIN}
OCI_HOST=${E2E_AUTH_OCI_HOST:-oci-auth.$E2E_DOMAIN}
# The listener's certificate and key on the server: one for HOST and OCI_HOST that the client
# trusts (00-setup.sh makes one for *.E2E_DOMAIN).
CERT=${E2E_AUTH_CERT:-/etc/cachedaddy/cert.pem}
KEY=${E2E_AUTH_KEY:-/etc/cachedaddy/key.pem}
DIR=${E2E_AUTH_CLIENT_DIR:-e2e-auth} # on the client, under its home
# The clients setup installs on the client, in DIR/tools: mise's versions, and Composer's release.
GO=${E2E_AUTH_GO:-1.27.3}
RUST=${E2E_AUTH_RUST:-1.100.0}
GRADLE=${E2E_AUTH_GRADLE:-9.8.2}
COSIGN=${E2E_AUTH_COSIGN:-3.1.4}
COMPOSER_VERSION=${E2E_AUTH_COMPOSER_VERSION:-2.11.3}
COMPOSER_SHA256=${E2E_AUTH_COMPOSER_SHA256:-04f8b003da4e3a2459056591fbfebd02b4dc3e5adeb158616b90cf55a65113ec}
DATA=/var/lib/$E2E_UNIT
SECRETS=$E2E_OUT/auth-secrets # the test token and password, on the orchestrating machine
BASE="https://$HOST:$PORT"

token() { sed -n 1p "$SECRETS"; }
password() { sed -n 2p "$SECRETS"; }

# Runs one ecosystem's client on the client host: run_client <eco> <none|wrong|good|password>.
# Exit status 0 when the client succeeded.
run_client() {
  local eco=$1 mode=$2 token=x password=x
  case $mode in
  good) token=$(token) ;;
  password) password=$(password) ;;
  wrong) token=wrong-token-0123456789abcdef ;;
  esac
  on_client "$eco" "$mode" "$token" "$password" "$DIR" "$BASE" "$HOST:$PORT" "$OCI_HOST:$PORT" \
    >"$E2E_OUT/auth-$eco-$mode.log" 2>&1 <<'EOF'
set -u
eco=$1 mode=$2 token=$3 password=$4 dir=$HOME/$5 base=$6 authority=$7 oci=$8
host=${authority%:*} composer=$dir/tools/composer.phar
# The clients setup pinned in tools/ and the client's own (node, python, uv, crane), on PATH
# directly: HOME changes below, and mise's shims would look for their configuration there.
eval "$(cd "$dir/tools" && mise env -s bash)" || exit 1
export RUSTUP_HOME=$HOME/.rustup
cd "$dir" || exit 1
work=$dir/$eco-$mode
# Go keeps its module cache read-only.
if [ -e "$work" ]; then chmod -R u+w "$work" && rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work" || exit 1
export HOME=$work # every client's own configuration lives here, nothing else is read
case $mode in
password) user=alice secret=$password ;;
none) user= secret= ;;
*) user=ci secret=$token ;;
esac
# Most clients match a .netrc machine by host name alone; go matches the URL's host and port.
netrc() { [ -z "$user" ] || printf 'machine %s login %s password %s\n' "$host" "$user" "$secret" "$authority" "$user" "$secret" >"$HOME/.netrc"; chmod 600 "$HOME/.netrc" 2>/dev/null; }
userinfo() { [ -z "$user" ] || printf '%s:%s@' "$user" "$secret"; }
set -x
case $eco in
http)
  if [ -n "$user" ]; then curl -fsS -u "$user:$secret" -o file "$base/http/alpine/latest-stable/releases/x86_64/latest-releases.yaml"
  else curl -fsS -o file "$base/http/alpine/latest-stable/releases/x86_64/latest-releases.yaml"; fi
  [ -s file ] ;;
pypi)
  python3 -m venv venv && venv/bin/pip install -q --no-cache-dir --disable-pip-version-check --retries 0 \
    --index-url "https://$(userinfo)$authority/pypi/simple/" six==1.17.0 &&
  rm -r venv && netrc && uv venv -q venv && VIRTUAL_ENV=$work/venv UV_NATIVE_TLS=1 UV_NO_CACHE=1 \
    uv pip install -q --index-url "$base/pypi/simple/" six==1.17.0 ;;
npm)
  { echo "registry=$base/npm/"; [ -z "$user" ] || {
      if [ "$mode" = password ]; then echo "//$authority/npm/:_auth=$(printf '%s:%s' "$user" "$secret" | base64 -w0)"
      else echo "//$authority/npm/:_authToken=$secret"; fi; }; } >.npmrc
  echo '{"name":"t","version":"1.0.0"}' >package.json
  NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/cachedaddy-e2e.crt npm install --no-audit --no-fund \
    --fetch-retries=0 --cache "$work/npm-cache" is-number@7.0.0 ;;
oci)
  export REGISTRY_AUTH_FILE=$work/auth.json XDG_RUNTIME_DIR=$work/run
  mkdir -p "$work/run" && echo "{}" >"$REGISTRY_AUTH_FILE"
  [ -z "$user" ] || printf '%s' "$secret" | podman login --authfile "$REGISTRY_AUTH_FILE" -u "$user" --password-stdin "$oci" || exit 1
  podman pull -q --authfile "$REGISTRY_AUTH_FILE" "$oci/library/busybox:1.37.0" &&
  podman rmi -f "$oci/library/busybox:1.37.0" >/dev/null &&
  { [ -z "$user" ] || printf '%s' "$secret" | crane auth login -u "$user" --password-stdin "$oci"; } &&
  crane digest "$oci/library/busybox:1.37.0" ;;
apt)
  mkdir -p lists/partial etc/auth.conf.d cache/archives/partial
  echo "deb $base/apt/ubuntu noble main" >sources.list
  [ -z "$user" ] || printf 'machine %s/apt login %s password %s\n' "$authority" "$user" "$secret" >etc/auth.conf.d/cachedaddy.conf
  chmod 600 etc/auth.conf.d/* 2>/dev/null
  apt-get -q -o Dir::Etc::SourceList="$work/sources.list" -o Dir::Etc::SourceParts=- \
    -o Dir::State::Lists="$work/lists" -o Dir::Etc::netrcparts="$work/etc/auth.conf.d" \
    -o Dir::Etc::netrc="$work/etc/auth.conf" -o Acquire::Retries=0 -o APT::Sandbox::User=root \
    -o Dir::Cache="$work/cache" -o Debug::NoLocking=1 update 2>&1 | tee update.log
  ! grep -qE '^(E|W): ' update.log && ls lists | grep -q Packages ;;
maven)
  mkdir -p .m2
  {
    echo "<settings><mirrors><mirror><id>cache</id><mirrorOf>*</mirrorOf><url>$base/maven2</url></mirror></mirrors>"
    [ -z "$user" ] || echo "<servers><server><id>cache</id><username>$user</username><password>$secret</password></server></servers>"
    echo "</settings>"
  } >.m2/settings.xml
  mvn -B -q -s .m2/settings.xml -Dmaven.repo.local="$work/repo" dependency:get -Dartifact=org.apache.commons:commons-lang3:3.17.0 -Dtransitive=false ;;
gradle)
  creds=
  [ -z "$user" ] || creds="credentials { username = \"$user\"; password = \"$secret\" }"
  printf 'rootProject.name = "t"\n' >settings.gradle.kts
  # A configuration of its own, resolved by a task: no JDK compiler needed.
  printf 'val deps = configurations.create("deps")\nrepositories { maven { url = uri("%s/maven2"); %s } }\ndependencies { deps("org.apache.commons:commons-text:1.13.0") }\ntasks.register("fetch") { val files = deps; doLast { files.resolve().forEach { println(it.name) } } }\n' "$base" "$creds" >build.gradle.kts
  GRADLE_USER_HOME=$work/gradle gradle -q --no-daemon fetch >deps.txt 2>&1
  status=$?; cat deps.txt; [ $status = 0 ] && grep -q '^commons-text-1.13.0.jar$' deps.txt ;;
go)
  netrc
  mkdir m && cd m && go mod init example.com/m >/dev/null 2>&1 &&
  GOPROXY=$base/go GOSUMDB="sum.golang.org $base/go/sumdb/sum.golang.org" GOFLAGS=-mod=mod GOPATH=$work/gopath \
    GOTOOLCHAIN=local go get golang.org/x/text@v0.21.0 ;;
crates)
  mkdir -p .cargo p/src && printf '[package]\nname = "p"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nitoa = "=1.0.14"\n' >p/Cargo.toml && echo 'fn main() {}' >p/src/main.rs
  printf '[registries.cache]\nindex = "sparse+%s/crates/"\n[source.crates-io]\nreplace-with = "cache"\n[registry]\nglobal-credential-providers = ["cargo:token"]\n[net]\nretry = 0\n' "$base" >.cargo/config.toml
  [ -z "$user" ] || export CARGO_REGISTRIES_CACHE_TOKEN=$secret
  cd p && CARGO_HOME=$work/.cargo cargo fetch ;;
composer)
  [ -z "$user" ] || {
    # Composer keys credentials by host and, when it is not the default, port.
    if [ "$mode" = password ]; then printf '{"http-basic": {"%s": {"username": "%s", "password": "%s"}}}' "$authority" "$user" "$secret"
    else printf '{"bearer": {"%s": "%s"}}' "$authority" "$secret"; fi; } >auth.json
  [ -e auth.json ] && export COMPOSER_AUTH=$(cat auth.json)
  printf '{"repositories": [{"type": "composer", "url": "%s/composer"}, {"packagist.org": false}], "require": {"psr/log": "3.0.2"}}' "$base" >composer.json
  COMPOSER_HOME=$work/composer COMPOSER_CACHE_DIR=$work/composer-cache php "$composer" install -n --no-progress ;;
git)
  git -c credential.helper= clone -q "https://$(userinfo)$authority/git/octocat/Hello-World.git" repo &&
  [ -s repo/README ] && rm -r repo &&
  if [ -n "$user" ]; then
    git config --global credential.helper store &&
    printf 'protocol=https\nhost=%s\nusername=%s\npassword=%s\n\n' "$authority" "$user" "$secret" | git credential approve &&
    git clone -q "$base/git/octocat/Hello-World.git" repo && [ -s repo/README ]
  fi ;;
tuf)
  TUF_ROOT=$work/tuf cosign initialize --mirror "https://$(userinfo)$authority/tuf" ;;
*) echo "no such ecosystem: $eco"; exit 2 ;;
esac
EOF
}

# The three outcomes of one ecosystem's client: refused without credentials and with wrong ones,
# admitted with the token (and with alice's password where `password` is given).
ecosystem() {
  local eco=$1 modes=${2:-good} mode
  run_client "$eco" none
  check $((!$?)) "auth: $eco without credentials fails"
  run_client "$eco" wrong
  check $((!$?)) "auth: $eco with a wrong token fails"
  for mode in $modes; do
    run_client "$eco" "$mode"
    check $? "auth: $eco with $mode credentials succeeds (log: $E2E_OUT/auth-$eco-$mode.log)"
  done
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    sync_repo "$E2E_SERVER" # the logger is the repository's Python (lib.sh)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$LOGGER_PORT" "$INNER_PORT" "$E2E_ADMIN" "$HOST" "$OCI_HOST" "$CERT" "$KEY" \
      >"$SECRETS.new" 2>"$E2E_OUT/auth-setup.log" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 logger=$4 inner=$5 admin=$6 host=$7 oci=$8 cert=$9 key=${10}
user=$unit data=/var/lib/$unit me=$(id -un)
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "$data" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo install -d -m 0750 -o "$user" -g "$user" "$data"
# The logger runs as this (SSH) user, through this user's mise, and writes its log here.
sudo install -d -m 0750 -o "$me" -g "$me" "$data-logger"
sudo install -m 0640 -o root -g "$user" "$cert" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$key" "/etc/$unit/key.pem"
tokens=$("/usr/local/lib/$unit/cachedaddy" new-token)
token=$(echo "$tokens" | sed -n 1p) digest=$(echo "$tokens" | sed -n 2p)
password=$(head -c 18 /dev/urandom | base64 | tr -d '/+=')
hash=$(printf '%s\n' "$password" | "/usr/local/lib/$unit/cachedaddy" hash-password)
upstream=http://127.0.0.1:$logger
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
address = "0.0.0.0:$port"
# pq-first, not the default pq-only: git (GnuTLS) and podman offer no X25519MLKEM768, and this
# test is about credentials (pq-tls.sh tests the key exchange).
tls = { cert = "/etc/$unit/cert.pem", key = "/etc/$unit/key.pem", key_exchange = "pq-first" }
# High for the client steps, whose wrong runs retry; `limit` reloads with the default.
auth_failures = { max = 1000, per = "1m" }

# The anonymous caches behind the logger: never reachable from another host.
[[listener]]
address = "127.0.0.1:$inner"

[[auth]]
name = "local"
type = "static"

[[auth.principals]]
name = "ci"
token_sha256 = "$digest"

[[auth.principals]]
name = "alice"
password_hash = "$hash"

# The caches under test.
[[cache]]
name = "http"
type = "http"
hosts = ["$host"]
path_prefix = "/http"
auth = ["local"]
upstream = "$upstream/http"
paths = ["/**"]

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"
auth = ["local"]
upstream = "$upstream/pypi/simple"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"
auth = ["local"]
upstream = "$upstream/npm"

[[cache]]
name = "oci"
type = "oci"
hosts = ["$oci"]
auth = ["local"]
registries = { "docker.io" = { upstream = "$upstream" } }

[[cache]]
name = "apt"
type = "apt"
hosts = ["$host"]
path_prefix = "/apt"
auth = ["local"]

[[cache.repository]]
path = "/ubuntu"
upstream = "$upstream/apt/ubuntu"

[[cache]]
name = "maven"
type = "maven"
hosts = ["$host"]
path_prefix = "/maven2"
auth = ["local"]
upstream = "$upstream/maven2"

[[cache]]
name = "go"
type = "go"
hosts = ["$host"]
path_prefix = "/go"
auth = ["local"]
upstream = "$upstream/go"
sumdb = { "sum.golang.org" = "$upstream/go/sumdb/sum.golang.org" }

[[cache]]
name = "crates"
type = "crates"
hosts = ["$host"]
path_prefix = "/crates"
auth = ["local"]
auth_required = true
index = "$upstream/crates"
download = "$upstream/crates/crates/{crate}/{version}/{sha256-checksum}/download"
online = "refuse"

[[cache]]
name = "composer"
type = "composer"
hosts = ["$host"]
path_prefix = "/composer"
auth = ["local"]
upstream = "$upstream/composer"
codeload = "$upstream/codeload"
online = "refuse"

[[cache]]
name = "git"
type = "git"
hosts = ["$host"]
path_prefix = "/git"
auth = ["local"]
upstream = "$upstream/git"

[[cache]]
name = "tuf"
type = "tuf"
hosts = ["$host"]
path_prefix = "/tuf"
auth = ["local"]
upstream = "$upstream/tuf"

# The anonymous caches the logger forwards to, in front of the real upstreams.
[[cache]]
name = "inner-http"
type = "http"
hosts = ["127.0.0.1"]
path_prefix = "/http"
upstream = "https://dl-cdn.alpinelinux.org"
paths = ["/**"]

[[cache]]
name = "inner-pypi"
type = "pypi"
hosts = ["127.0.0.1"]
path_prefix = "/pypi"

[[cache]]
name = "inner-npm"
type = "npm"
hosts = ["127.0.0.1"]
path_prefix = "/npm"

[[cache]]
name = "inner-oci"
type = "oci"
hosts = ["127.0.0.1"]

[[cache]]
name = "inner-apt"
type = "apt"
hosts = ["127.0.0.1"]
path_prefix = "/apt"

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[[cache]]
name = "inner-maven"
type = "maven"
hosts = ["127.0.0.1"]
path_prefix = "/maven2"

[[cache]]
name = "inner-go"
type = "go"
hosts = ["127.0.0.1"]
path_prefix = "/go"

[[cache]]
name = "inner-crates"
type = "crates"
hosts = ["127.0.0.1"]
path_prefix = "/crates"

[[cache]]
name = "inner-composer"
type = "composer"
hosts = ["127.0.0.1"]
path_prefix = "/composer"

[[cache]]
name = "inner-codeload"
type = "http"
preset = "codeload"
hosts = ["127.0.0.1"]
path_prefix = "/codeload"

[[cache]]
name = "inner-git"
type = "git"
hosts = ["127.0.0.1"]
path_prefix = "/git"

[[cache]]
name = "inner-tuf"
type = "tuf"
hosts = ["127.0.0.1"]
path_prefix = "/tuf"

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$user" "$config" "/etc/$unit/config.toml"
rm "$config"
"/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null 2>&1 ||
  sudo "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >&2
sudo tee "/etc/systemd/system/$unit-logger.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy auth e2e: upstream request logger
[Service]
User=$me
Environment=HOME=$HOME
ExecStart=$(command -v mise) -C $HOME/.cache/cachedaddy-e2e/repo run --raw -q e2e:auth-logger -- $logger $inner $data-logger/upstream.jsonl
UNIT
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy auth e2e
Wants=$unit-logger.service
[Service]
User=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
ExecReload=/bin/kill -HUP \$MAINPID
UNIT
sudo systemctl daemon-reload
sudo systemctl restart "$unit-logger" "$unit"
printf '%s\n%s\n' "$token" "$password"
EOF
    status=$?
    mv "$SECRETS.new" "$SECRETS" && chmod 600 "$SECRETS"
    check $status "auth: setup (log: $E2E_OUT/auth-setup.log)"
    wait_ready
    check $? "auth: the unit is ready"
    on_client "$E2E_SERVER_ADDR" "$HOST" "$OCI_HOST" "$DIR" <<'EOF'
set -eu
grep -q " $2 $3 # cachedaddy-auth" /etc/hosts || echo "$1 $2 $3 # cachedaddy-auth" | sudo tee -a /etc/hosts >/dev/null
mkdir -p "$HOME/$4"
EOF
    check $? "auth: the client names the caches"
    on_client "$DIR" "$GO" "$RUST" "$GRADLE" "$COSIGN" "$COMPOSER_VERSION" "$COMPOSER_SHA256" \
      >"$E2E_OUT/auth-client.log" 2>&1 <<'EOF'
set -euo pipefail
tools=$HOME/$1/tools go=$2 rust=$3 gradle=$4 cosign=$5 version=$6 sha=$7
mkdir -p "$tools" && cd "$tools"
# The minimal profile: rustc, cargo and the standard library, no docs.
printf '[tools]\ngo = "%s"\nrust = { version = "%s", profile = "minimal" }\ngradle = "%s"\n"aqua:sigstore/cosign" = "%s"\n' \
  "$go" "$rust" "$gradle" "$cosign" >mise.toml
mise trust -q mise.toml
mise install -q
# PHP's CLI with the extensions Composer uses (curl for parallel downloads, zip to unpack).
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q php-cli php-curl php-zip php-mbstring php-xml unzip >/dev/null
if ! echo "$sha  composer.phar" | sha256sum -c --status >/dev/null 2>&1; then
  curl -fsSL -o composer.phar "https://getcomposer.org/download/$version/composer.phar"
  echo "$sha  composer.phar" | sha256sum -c --quiet
fi
mise exec -- go version
mise exec -- cargo --version
mise exec -- gradle --version | grep '^Gradle'
mise exec -- cosign version 2>&1 | grep '^GitVersion'
php composer.phar --version 2>/dev/null
EOF
    check $? "auth: the client has its pinned clients (log: $E2E_OUT/auth-client.log)"
    ;;
  challenge)
    on_client "$BASE" "https://$OCI_HOST:$PORT" "$(token)" >"$E2E_OUT/auth-challenge.log" 2>&1 <<'EOF'
base=$1 oci=$2 token=$3 fail=0
status() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
for path in /http/alpine/latest-stable/releases/x86_64/latest-releases.yaml /pypi/simple/six/ /npm/is-number \
  /apt/ubuntu/dists/noble/InRelease /maven2/org/apache/commons/commons-lang3/maven-metadata.xml /go/golang.org/x/text/@v/list \
  /crates/config.json /composer/packages.json /git/octocat/Hello-World.git/info/refs?service=git-upload-pack /tuf/timestamp.json \
  @/v2/; do
  url=$base$path; [ "${path#@}" != "$path" ] && url=$oci${path#@}
  challenge=$(curl -s -o /dev/null -D - "$url" | tr -d '\r' | grep -i '^www-authenticate:')
  none=$(status "$url") wrong=$(status -H "Authorization: Bearer wrong-token-0123456789" "$url")
  bearer=$(status -H "Authorization: Bearer $token" "$url") basic=$(status -u "ci:$token" "$url")
  bare=$(status -H "Authorization: $token" "$url")
  echo "$path none=$none wrong=$wrong bearer=$bearer basic=$basic bare=$bare $challenge"
  [ "$none" = 401 ] && [ "$wrong" = 401 ] && [ "$bearer" = 200 ] && [ "$basic" = 200 ] && [ "$bare" = 200 ] &&
    echo "$challenge" | grep -qi '^www-authenticate: Basic realm="' || fail=1
done
exit $fail
EOF
    check $? "auth: every cache challenges, refuses a wrong token and takes the token three ways (log: $E2E_OUT/auth-challenge.log)"
    ;;
  http | apt | maven | go | crates | tuf) ecosystem "$step" ;;
  pypi | npm | oci | composer | git | gradle) ecosystem "$step" "good password" ;;
  limit)
    # The default limit, applied by a reload to the connections accepted after it.
    on_server "$E2E_UNIT" 1000 10 <<'EOF'
sudo sed -i "s/^auth_failures = { max = $2, per = \"1m\" }\$/auth_failures = { max = $3, per = \"1m\" }/" "/etc/$1/config.toml"
sudo systemctl reload "$1" && sleep 2
EOF
    on_client "$BASE/http/alpine/latest-stable/releases/x86_64/latest-releases.yaml" "$(token)" \
      >"$E2E_OUT/auth-limit.log" 2>&1 <<'EOF'
url=$1 token=$2
codes=$(for _ in $(seq 1 12); do curl -s -o /dev/null -w '%{http_code} ' -u ci:wrong "$url"; done)
good=$(curl -s -o /dev/null -D - -u "ci:$token" "$url" | tr -d '\r' | grep -iE '^(HTTP|retry-after)' | tr '\n' ' ')
echo "wrong x12: $codes"; echo "then the token: $good"
[ "$codes" = "401 401 401 401 401 401 401 401 401 401 429 429 " ] && echo "$good" | grep -q ' 429 ' &&
  echo "$good" | grep -qi 'retry-after: [1-6]'
EOF
    check $? "auth: ten refusals a minute, then 429 with Retry-After even for the token (log: $E2E_OUT/auth-limit.log)"
    on_server "$E2E_UNIT" 10 1000 <<'EOF'
sudo sed -i "s/^auth_failures = { max = $2, per = \"1m\" }\$/auth_failures = { max = $3, per = \"1m\" }/" "/etc/$1/config.toml"
sudo systemctl reload "$1" && sleep 2
EOF
    ;;
  upstream)
    on_server "$DATA" "$(token)" "$(password)" >"$E2E_OUT/auth-upstream.log" 2>&1 <<'EOF'
data=$1 token=$2 password=$3
log=$data-logger/upstream.jsonl
sudo test -s "$log" || { echo "no upstream requests logged"; exit 1; }
echo "requests the caches under test sent upstream, by cache:"
sudo jq -r '.path | split("/")[1]' "$log" | sort | uniq -c
leaks=$(sudo jq -c 'select([.headers[][0]] | any(. == "authorization" or . == "cookie" or . == "proxy-authorization"))' "$log")
[ -z "$leaks" ] || { echo "credential fields upstream:"; echo "$leaks"; exit 1; }
basic=$(printf 'ci:%s' "$token" | base64 -w0) alice=$(printf 'alice:%s' "$password" | base64 -w0)
for secret in "$token" "$password" "$basic" "$alice"; do
  if sudo grep -qF -- "$secret" "$log"; then echo "a client secret reached upstream"; exit 1; fi
done
echo "no Authorization, Cookie or client secret in $(sudo cat "$log" | wc -l) upstream requests"
EOF
    check $? "auth: no client credential reached upstream (log: $E2E_OUT/auth-upstream.log)"
    ;;
  metrics)
    metrics | grep '^cachedaddy_auth_total' | sed 's/otel_scope_name="cachedaddy",\?//' | tee "$E2E_OUT/auth-metrics.txt"
    grep -q 'principal="alice"' "$E2E_OUT/auth-metrics.txt" && grep -q 'principal="ci"' "$E2E_OUT/auth-metrics.txt" &&
      grep -q 'result="limited"' "$E2E_OUT/auth-metrics.txt"
    check $? "auth: cachedaddy_auth_total counts by result and principal"
    ;;
  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
unit=$1 data=$2
sudo systemctl disable --now "$unit" "$unit-logger" 2>/dev/null
for f in "/etc/systemd/system/$unit.service" "/etc/systemd/system/$unit-logger.service" \
  "/etc/$unit/config.toml" "/etc/$unit/cert.pem" "/etc/$unit/key.pem" \
  "/usr/local/lib/$unit/cachedaddy"; do sudo rm -f -- "$f"; done
sudo rmdir "/etc/$unit" "/usr/local/lib/$unit" 2>/dev/null
sudo systemctl daemon-reload
for d in "$data" "$data-logger"; do if sudo test -e "$d"; then sudo rm -r -- "$d"; fi; done
EOF
    check $? "auth: the unit and its data are gone"
    on_client "$HOST" "$DIR" <<'EOF'
sudo sed -i "/ # cachedaddy-auth\$/d" /etc/hosts
if [ -e "$HOME/$2" ]; then chmod -R u+w "$HOME/$2" && rm -r -- "$HOME/$2"; fi
EOF
    check $? "auth: the client's names and scratch are gone"
    if [ -e "$SECRETS" ]; then rm -- "$SECRETS"; fi
    uninstall_unit "$E2E_UNIT"
    check $? "auth: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;
  *) echo "unknown step: $step" >&2; exit 2 ;;
  esac
done
