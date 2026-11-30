#!/usr/bin/env bash
# The admin listener's purge (`POST /purge`) with real clients: an npm and a PyPI cache on one unit
# (E2E_PURGE_UNIT, plain HTTP on E2E_PURGE_PORT) with `[admin] auth`, a static principal `ops`
# whose token is made by `setup`.
#   setup    installs the binary as the unit with its own user, configuration and data directory.
#   purge    installs through the cache (npm and pip), purges the npm tarball's key and the PyPI
#            cache's whole key space, and installs again: the purged objects are fetched from
#            upstream again (one miss each), the bytes are the same, everything else is a hit;
#            the purges are logged with the principal and counted as evictions (reason `purge`);
#            a purge without the token, or with a wrong one, is refused and drops nothing.
#   stop     stops the unit and uninstalls it: files, user.
# Needs sudo on the server; npm, pip and curl on the client. Usage: purge.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_PURGE_UNIT:-cachedaddy-policy}
E2E_ADMIN=${E2E_PURGE_ADMIN:-127.0.0.1:28157}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_PURGE_PORT:-18157}
HOST=$E2E_SERVER_ADDR
BASE="http://$HOST:$PORT"
DIR=${E2E_PURGE_CLIENT_DIR:-e2e-purge} # on the client, under its home
NPM_PACKAGE=${E2E_PURGE_NPM:-is-number@7.0.0}
PIP_PACKAGE=${E2E_PURGE_PIP:-six==1.17.0}
TOKEN_FILE=$E2E_OUT/purge-token # on the orchestrating machine

token() { cat "$TOKEN_FILE"; }

# lib.sh's, with the token: the admin listener needs it for /metrics too.
metrics() {
  ssh -o BatchMode=yes "$E2E_SERVER" "curl -fsS -H $(printf %q "Authorization: Bearer $(token)") http://$E2E_ADMIN/metrics"
}

# The admin listener's answer to `POST /purge?<query>`, with `Authorization: <value>` unless
# it is empty: the status, then the body.
purge() { # <query> [authorization]
  on_server "$E2E_ADMIN" "$1" "${2:-}" <<'EOF'
admin=$1 query=$2 authorization=$3
if [ -n "$authorization" ]; then
  curl -sS -X POST -H "Authorization: $authorization" -w '\n%{http_code}\n' "http://$admin/purge?$query"
else
  curl -sS -X POST -w '\n%{http_code}\n' "http://$admin/purge?$query"
fi
EOF
}

# One client run into an empty client cache; prints the sha256 of what it fetched.
run_client() { # <npm|pip> <run name>
  on_client "$1" "$2" "$DIR" "$BASE" "$NPM_PACKAGE" "$PIP_PACKAGE" <<'EOF'
set -eu
eco=$1 run=$2 base=$4 npm_package=$5 pip_package=$6
work=$HOME/$3/$eco-$run
if [ -e "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work"
case $eco in
npm)
  HOME=$work npm pack --silent --registry "$base/npm/" --cache "$work/cache" "$npm_package" >/dev/null 2>&1
  sha256sum ./*.tgz | cut -c1-64 ;;
pip)
  host=${base#http://}
  HOME=$work pip3 download -q --no-deps --no-cache-dir --disable-pip-version-check -d "$work/d" \
    --index-url "$base/pypi/simple/" --trusted-host "${host%:*}" "$pip_package" >/dev/null
  sha256sum d/* | cut -c1-64 ;;
esac
EOF
}

for step in "$@"; do
  case $step in
  setup)
    head -c 24 /dev/urandom | base64 | tr -d '/+=' >"$TOKEN_FILE" && chmod 600 "$TOKEN_FILE"
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$(token)" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 token=$6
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
auth = ["ops"]

[[auth]]
name = "ops"
type = "static"

[[auth.principals]]
name = "ops"
token = "$token"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"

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
Description=cachedaddy purge end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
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
sudo systemctl restart "$unit"
EOF
    check $? "purge: $E2E_UNIT installed"
    wait_ready
    ;;

  purge)
    since=$(server_now)
    started=$since
    npm_first=$(run_client npm first) && pip_first=$(run_client pip first)
    check $? "purge: npm and pip fetch through the cache"
    tarball=$(access_since "$since" | jq -r 'select(.cache == "npm" and (.key // "" | endswith(".tgz"))) | .key' | head -1)
    echo "  the tarball's key: $tarball"
    # Refused: no token, a wrong token. Nothing is dropped.
    reply=$(purge "cache=npm&prefix=$tarball")
    if [ "$(tail -1 <<<"$reply")" = 401 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: without credentials, 401"
    reply=$(purge "cache=npm&prefix=$tarball" "Bearer wrong-token")
    if [ "$(tail -1 <<<"$reply")" = 401 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: with a wrong token, 401"
    before=$(snapshot 'cache="npm"')
    run_client npm warm >/dev/null
    after=$(snapshot 'cache="npm"')
    hits=$(( $(awk '$1 == "cachedaddy_misses_total" { print $2 }' <<<"$after") - $(awk '$1 == "cachedaddy_misses_total" { print $2 }' <<<"$before") ))
    if [ "$hits" = 0 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: a refused purge dropped nothing (the warm run missed $hits times)"
    # The tarball alone, then the whole PyPI cache.
    reply=$(purge "cache=npm&prefix=$tarball" "Bearer $(token)")
    echo "  $(head -n -1 <<<"$reply" | jq -c .)"
    if [ "$(tail -1 <<<"$reply")" = 200 ] && [ "$(head -n -1 <<<"$reply" | jq .purged)" -ge 1 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: the npm tarball's key is purged"
    reply=$(purge "cache=pypi&prefix=" "Bearer $(token)")
    echo "  $(head -n -1 <<<"$reply" | jq -c .)"
    if [ "$(tail -1 <<<"$reply")" = 200 ] && [ "$(head -n -1 <<<"$reply" | jq .purged)" -ge 2 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: the whole PyPI cache is purged"
    since=$(server_now)
    npm_again=$(run_client npm again) && pip_again=$(run_client pip again)
    check $? "purge: npm and pip fetch again after the purge"
    if [ "$npm_first" = "$npm_again" ] && [ "$pip_first" = "$pip_again" ]; then ok=0; else ok=1; fi
    check "$ok" "purge: the refetched bytes are the same (npm $npm_again, pip $pip_again)"
    lines=$(access_since "$since")
    echo "$lines" | jq -r '"\(.cache) \(.result) \(.key)"' | sort | uniq -c | sed 's/^/  /'
    if [ "$(echo "$lines" | jq -r 'select(.cache == "npm" and .result == "miss") | .key')" = "$tarball" ]; then ok=0; else ok=1; fi
    check "$ok" "purge: npm's one miss is the purged tarball; its packument is a hit"
    if [ "$(echo "$lines" | jq -r 'select(.cache == "pypi" and .result == "hit") | .key' | wc -l)" = 0 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: every PyPI request went upstream again"
    m=$(metrics)
    echo "  evictions by purge: $(metric_sum cachedaddy_evictions_total 'reason="purge"' <<<"$m")"
    logged=$(ssh -o BatchMode=yes "$E2E_SERVER" "journalctl -u $E2E_UNIT --since '$started' -o cat --no-pager | grep 'entries purged on request'" |
      jq -c '.fields | {cache, prefix, principal, client, purged, in_use}')
    printf '  %s\n' "${logged//$'\n'/$'\n  '}"
    if [ "$(echo "$logged" | jq -r .principal | sort -u)" = ops ] && [ "$(echo "$logged" | wc -l)" = 2 ]; then ok=0; else ok=1; fi
    check "$ok" "purge: both purges are logged with the principal, the refused ones are not"
    ;;

  stop)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now -q "$unit"
for path in "/etc/systemd/system/$unit.service" "/etc/$unit/config.toml"; do
  if sudo test -e "$path"; then sudo rm -- "$path"; fi
done
sudo rmdir "/etc/$unit" 2>/dev/null
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo rmdir "/var/lib/$unit" 2>/dev/null
sudo systemctl daemon-reload
EOF
    on_client "$DIR" <<'EOF'
if [ -e "$HOME/$1" ]; then rm -r -- "$HOME/$1"; fi
EOF
    if [ -e "$TOKEN_FILE" ]; then rm -- "$TOKEN_FILE"; fi
    check $? "purge: stopped and cleaned up"
    uninstall_unit "$E2E_UNIT"
    check $? "purge: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
