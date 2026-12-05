#!/usr/bin/env bash
# The `jwt` auth scheme and `anonymous_from` against a real OIDC provider: a Dex dev instance
# (E2E_JWT_DEX, set up by hand: memory storage, the password grant, HTTPS with its own CA, two
# static clients `cachedaddy` and `other-app`, the static user ci@example.org) mints ID tokens,
# and the caches under test take them from real clients.
#   setup      installs the binary as unit E2E_JWT_UNIT (its own user, configuration and data
#              directory), trusts Dex's CA on the server, names the cache host on the client and
#              installs rust there (E2E_JWT_RUST, by mise).
#              Caches http, pypi, npm and crates need the `sso` scheme (issuer Dex, audience
#              `cachedaddy`, principal_claim `email`, email_verified required); the http cache
#              also admits the server's own address anonymously.
#   challenge  curl: no credential 401; Dex's token as Bearer, as Basic's password and as the
#              user name 200; a token for `other-app`, a tampered one, an unsigned one 401; the
#              server's own address without a credential 200 (anonymous) and with a wrong token
#              401.
#   clients    pip, uv, npm and cargo with Dex's token succeed, with `other-app`'s fail.
#   issuer     Dex stopped: a token signed by a known key still verifies; Dex started again.
#   logs       the access lines name ci@example.org and anonymous, never a token.
#   metrics    cachedaddy_auth_total by result and scheme.
#   stop       stops and disables the unit, deletes its files, the CA and the client's host name.
# Usage: jwt.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
# Each check reads the status of the test right before it, on purpose.
# shellcheck disable=SC2319
E2E_UNIT=${E2E_JWT_UNIT:-cachedaddy-jwt}
E2E_ADMIN=${E2E_JWT_ADMIN:-127.0.0.1:28147}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_JWT_PORT:-18147}
HOST=${E2E_JWT_HOST:-jwt.$E2E_DOMAIN}
DEX=${E2E_JWT_DEX:?set E2E_JWT_DEX to the SSH target of the Dex host}
DEX_DIR=${E2E_JWT_DEX_DIR:-dex-jwt} # on the Dex host, under its home: config, CA, secrets
ISSUER=${E2E_JWT_ISSUER:-https://${DEX#*@}:5556/dex}
CERT=${E2E_JWT_CERT:-/etc/cachedaddy/cert.pem}
KEY=${E2E_JWT_KEY:-/etc/cachedaddy/key.pem}
DIR=${E2E_JWT_CLIENT_DIR:-e2e-jwt} # on the client, under its home
RUST=${E2E_JWT_RUST:-1.100.0} # cargo's, installed by setup in DIR/tools
BASE="https://$HOST:$PORT"

# An ID token from Dex for client `cachedaddy` (or the one given), by the password grant.
token() {
  remote "$DEX" "$DEX_DIR" "$ISSUER" "${1:-cachedaddy}" <<'EOF'
cd "$HOME/$1" || exit 1
curl -fsS --cacert ca.crt -u "$3:$(cat client-secret)" -d grant_type=password \
  -d username=ci@example.org -d "password=$(cat ci-password)" -d "scope=openid email profile" \
  "$2/token" | jq -r .id_token
EOF
}

# curl on the client: status code of GET <path> with the extra arguments.
status() {
  local path=$1; shift
  on_client "$BASE$path" "$@" <<'EOF'
url=$1; shift
curl -s -o /dev/null -w '%{http_code}' "$@" "$url"
EOF
}

# Runs one client on the client host with the token: run_client <eco> <token>.
run_client() {
  on_client "$1" "$2" "$DIR" "$BASE" "$HOST:$PORT" >"$E2E_OUT/jwt-$1-$3.log" 2>&1 <<'EOF'
set -u
eco=$1 token=$2 base=$4 authority=$5
# Rust from tools/ (setup) and the client's own node, python and uv, on PATH directly: HOME
# changes below, and mise's shims would look for their configuration there.
eval "$(cd "$HOME/$3/tools" && mise env -s bash)" || exit 1
export RUSTUP_HOME=$HOME/.rustup
work=$HOME/$3/$eco
if [ -e "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work" || exit 1
export HOME=$work
set -x
case $eco in
pypi)
  python3 -m venv venv && venv/bin/pip install -q --no-cache-dir --disable-pip-version-check --retries 0 \
    --index-url "https://__token__:$token@$authority/pypi/simple/" six==1.17.0 &&
  rm -r venv && uv venv -q venv && VIRTUAL_ENV=$work/venv UV_NATIVE_TLS=1 UV_NO_CACHE=1 \
    UV_INDEX_CACHE_USERNAME=__token__ UV_INDEX_CACHE_PASSWORD=$token \
    uv pip install -q --default-index "cache=$base/pypi/simple/" six==1.17.0 ;;
npm)
  printf 'registry=%s/npm/\n//%s/npm/:_authToken=${CACHE_JWT}\n' "$base" "$authority" >.npmrc
  echo '{"name":"t","version":"1.0.0"}' >package.json
  CACHE_JWT=$token NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/cachedaddy-e2e.crt \
    npm install --no-audit --no-fund --fetch-retries=0 --cache "$work/npm-cache" is-number@7.0.0 ;;
crates)
  mkdir -p .cargo p/src && printf '[package]\nname = "p"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nitoa = "=1.0.14"\n' >p/Cargo.toml && echo 'fn main() {}' >p/src/main.rs
  printf '[registries.cache]\nindex = "sparse+%s/crates/"\n[source.crates-io]\nreplace-with = "cache"\n[registry]\nglobal-credential-providers = ["cargo:token"]\n[net]\nretry = 0\n' "$base" >.cargo/config.toml
  cd p && CARGO_REGISTRIES_CACHE_TOKEN=$token CARGO_HOME=$work/.cargo cargo fetch ;;
*) echo "no such ecosystem: $eco"; exit 2 ;;
esac
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    remote "$DEX" "$DEX_DIR" <<'EOF' >"$E2E_OUT/jwt-ca.crt"
cat "$HOME/$1/ca.crt"
EOF
    scp -q "$E2E_OUT/jwt-ca.crt" "$E2E_SERVER:jwt-ca.crt"
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$CERT" "$KEY" "$ISSUER" "$E2E_SERVER_ADDR" \
      >"$E2E_OUT/jwt-setup.log" 2>&1 <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 cert=$6 key=$7 issuer=$8 self=$9
user=$unit data=/var/lib/$unit
# Dex's CA, so the scheme's discovery and key fetches verify it like any issuer's.
sudo install -m 0644 "$HOME/jwt-ca.crt" /usr/local/share/ca-certificates/cachedaddy-jwt-dex.crt
rm "$HOME/jwt-ca.crt"
sudo update-ca-certificates >/dev/null
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "$data" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo install -d -m 0750 -o "$user" -g "$user" "$data"
sudo install -m 0640 -o root -g "$user" "$cert" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$key" "/etc/$unit/key.pem"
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
tls = { cert = "/etc/$unit/cert.pem", key = "/etc/$unit/key.pem" }
auth_failures = { max = 1000, per = "1m" }

[[auth]]
name = "sso"
type = "jwt"
issuer = "$issuer"
audience = "cachedaddy"
principal_claim = "email"

[auth.require]
email_verified = true

[[cache]]
name = "http"
type = "http"
hosts = ["$host"]
path_prefix = "/http"
auth = ["sso"]
anonymous_from = ["$self/32"]
upstream = "https://dl-cdn.alpinelinux.org"
paths = ["/**"]

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"
auth = ["sso"]

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"
auth = ["sso"]

[[cache]]
name = "crates"
type = "crates"
hosts = ["$host"]
path_prefix = "/crates"
auth = ["sso"]
auth_required = true

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$user" "$config" "/etc/$unit/config.toml"
rm "$config"
sudo "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy jwt e2e
[Service]
User=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
ExecReload=/bin/kill -HUP \$MAINPID
UNIT
sudo systemctl daemon-reload
sudo systemctl restart "$unit"
EOF
    check $? "jwt: unit installed (log: $E2E_OUT/jwt-setup.log)"
    wait_ready
    check $? "jwt: unit ready"
    on_client "$E2E_SERVER_ADDR" "$HOST" "$DIR" "$RUST" <<'EOF'
set -eu
grep -q " $2 # cachedaddy-jwt-e2e" /etc/hosts || echo "$1 $2 # cachedaddy-jwt-e2e" | sudo tee -a /etc/hosts >/dev/null
mkdir -p "$HOME/$3/tools" && cd "$HOME/$3/tools"
printf '[tools]\nrust = { version = "%s", profile = "minimal" }\n' "$4" >mise.toml
mise trust -q mise.toml && mise install -q && mise exec -- cargo --version
EOF
    check $? "jwt: the client has cargo $RUST"
    ;;
  challenge)
    good=$(token)
    other=$(token other-app)
    [ -n "$good" ] && [ -n "$other" ]
    check $? "jwt: Dex minted tokens for cachedaddy and other-app"
    file=/http/alpine/latest-stable/releases/x86_64/latest-releases.yaml
    [ "$(status "$file")" = 401 ]
    check $? "jwt: no credential 401"
    [ "$(status "$file" -H "Authorization: Bearer $good")" = 200 ]
    check $? "jwt: Dex's token as Bearer 200"
    [ "$(status "$file" -u "__token__:$good")" = 200 ]
    check $? "jwt: Dex's token as Basic's password 200"
    [ "$(status "$file" -u "$good:")" = 200 ]
    check $? "jwt: Dex's token as Basic's user name 200"
    [ "$(status "$file" -H "Authorization: Bearer $other")" = 401 ]
    check $? "jwt: a token for another audience (other-app) 401"
    tampered=$(echo "$good" | awk -F. '{ print $1 "." $2 "x." $3 }')
    [ "$(status "$file" -H "Authorization: Bearer $tampered")" = 401 ]
    check $? "jwt: a tampered token 401"
    unsigned="$(printf '{"alg":"none","typ":"JWT"}' | base64 -w0 | tr '+/' '-_' | tr -d '=').$(echo "$good" | cut -d. -f2)."
    [ "$(status "$file" -H "Authorization: Bearer $unsigned")" = 401 ]
    check $? "jwt: an unsigned (alg none) token 401"
    anonymous=$(on_server "$HOST" "$PORT" "$file" "$E2E_SERVER_ADDR" <<'EOF'
sudo curl -s -o /dev/null -w '%{http_code}' --resolve "$1:$2:$4" --cacert /etc/cachedaddy/ca.pem "https://$1:$2$3"
EOF
)
    [ "$anonymous" = 200 ]
    check $? "jwt: the server's own address (anonymous_from) without a credential 200 (got $anonymous)"
    wrong=$(on_server "$HOST" "$PORT" "$file" "$E2E_SERVER_ADDR" "$other" <<'EOF'
sudo curl -s -o /dev/null -w '%{http_code}' --resolve "$1:$2:$4" --cacert /etc/cachedaddy/ca.pem -H "Authorization: Bearer $5" "https://$1:$2$3"
EOF
)
    [ "$wrong" = 401 ]
    check $? "jwt: the anonymous address with a wrong token 401 (got $wrong)"
    ;;
  clients)
    good=$(token)
    other=$(token other-app)
    for eco in pypi npm crates; do
      run_client "$eco" "$good" good
      check $? "jwt: $eco with Dex's token succeeds (log: $E2E_OUT/jwt-$eco-good.log)"
      run_client "$eco" "$other" other
      check $((!$?)) "jwt: $eco with other-app's token fails"
    done
    ;;
  issuer)
    good=$(token)
    # The key Dex signs with now is known to the cache (after the cooldown if it is new).
    file=/http/alpine/latest-stable/releases/x86_64/latest-releases.yaml
    [ "$(status "$file" -H "Authorization: Bearer $good")" = 200 ] || sleep 11
    [ "$(status "$file" -H "Authorization: Bearer $good")" = 200 ]
    check $? "jwt: Dex's current key verifies"
    remote "$DEX" <<'EOF'
podman stop -t 2 dex-jwt >/dev/null
EOF
    [ "$(status /http/alpine/latest-stable/releases/x86_64/latest-releases.yaml -H "Authorization: Bearer $good")" = 200 ]
    check $? "jwt: Dex down, a token signed by a known key still verifies"
    # Dex keeps its keys in memory: started again, it signs with a new key, which the cache
    # fetches for the first token naming it.
    remote "$DEX" <<'EOF'
podman start dex-jwt >/dev/null && sleep 2
EOF
    new=$(token)
    kid() { echo "$1" | cut -d. -f1 | tr '_-' '/+' | jq -Rr '@base64d | fromjson | .kid'; }
    [ "$(kid "$new")" != "$(kid "$good")" ]
    check $? "jwt: Dex rotated its signing key ($(kid "$good") -> $(kid "$new"))"
    # Within the cooldown (10 s) of the last fetch for an unknown key, the new key is not
    # fetched yet: 503, never 401. After it, the first token naming it fetches it.
    first=$(status /http/alpine/latest-stable/releases/x86_64/latest-releases.yaml -H "Authorization: Bearer $new")
    case $first in 200 | 503) true ;; *) false ;; esac
    check $? "jwt: a token signed by the new key: 200, or 503 within the cooldown (got $first)"
    [ "$first" = 200 ] || sleep 11
    [ "$(status /http/alpine/latest-stable/releases/x86_64/latest-releases.yaml -H "Authorization: Bearer $new")" = 200 ]
    check $? "jwt: a token signed by the new key verifies once fetched"
    on_server "$E2E_UNIT" <<'EOF' | tail -3
journalctl -u "$1" -o cat --no-pager | grep '^{' | jq -r 'select(.fields.message? == "signing keys fetched") | "\(.timestamp) \(.fields.keys) keys"'
EOF
    ;;
  logs)
    lines=$(on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager | grep '^{' | jq -c 'select(.target? == "cachedaddy::access") | .fields'
EOF
)
    echo "$lines" | jq -r '[.cache, .result, (.principal // "-")] | @tsv' | sort | uniq -c
    echo "$lines" | grep -q '"principal":"ci@example.org"'
    check $? "jwt: access lines name the token's principal"
    echo "$lines" | grep -q '"principal":"anonymous"'
    check $? "jwt: access lines name anonymous"
    all=$(on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager
EOF
)
    ! echo "$all" | grep -q 'eyJ'
    check $? "jwt: no token in the journal"
    echo "$all" | grep '"jwt refused"' | jq -r '.fields.reason' | sort | uniq -c
    ;;
  metrics)
    metrics | grep '^cachedaddy_auth_total' | tee "$E2E_OUT/jwt-metrics.txt"
    grep 'result="allowed"' "$E2E_OUT/jwt-metrics.txt" | grep -q 'scheme="sso"'
    check $? "jwt: allowed requests counted by scheme"
    ! grep -q 'ci@example.org' "$E2E_OUT/jwt-metrics.txt"
    check $? "jwt: a token's principal is never a metric attribute"
    ;;
  stop)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now "$unit" 2>/dev/null
sudo rm -f "/etc/systemd/system/$unit.service" /usr/local/share/ca-certificates/cachedaddy-jwt-dex.crt
sudo update-ca-certificates --fresh >/dev/null
sudo systemctl daemon-reload
sudo rm -r "/etc/$unit" "/usr/local/lib/$unit" "/var/lib/$unit"
sudo userdel "$unit" 2>/dev/null || true
EOF
    on_client "$HOST" "$DIR" <<'EOF'
sudo sed -i "/ $1 # cachedaddy-jwt-e2e\$/d" /etc/hosts
[ -e "$HOME/$2" ] && rm -r -- "${HOME:?}/$2"
true
EOF
    ;;
  *) echo "unknown step $step"; exit 2 ;;
  esac
done
