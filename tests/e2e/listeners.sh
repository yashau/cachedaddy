#!/usr/bin/env bash
# Caches per listener (the docs, "Caches per listener"): apt on a plain-HTTP listener, npm on the
# TLS listener only, with real clients. Its own unit on the server, so it runs beside the others.
#   setup   installs the binary as unit E2E_LISTENERS_UNIT with its own user, a test CA and a
#           certificate for the npm name, and a configuration: listener "http" (plain, on
#           E2E_LISTENERS_PORT) and "https" (TLS, on E2E_LISTENERS_TLS_PORT); apt at the server's
#           address on every listener (`listeners` left out), npm at E2E_LISTENERS_NPM_HOST with
#           `listeners = ["https"]`; checks what check-config prints; starts it on an empty store.
#           On the client: the npm name in /etc/hosts (one marked line) and the CA.
#   apt     `apt-get update` and `apt-get download` against the Ubuntu archive through the plain
#           listener, into a lists directory of its own (the client's sources are not touched).
#   npm     `npm view` and `npm install` over plain HTTP fail, and the answer is the 404 of a host
#           no cache answers; over HTTPS they work.
#   reload  `listeners = ["http", "https"]` for npm and SIGHUP: npm then answers over plain HTTP;
#           the configuration put back and SIGHUP again: the 404 is back.
#   redirect `redirect_to_https = true` on the plain listener and SIGHUP: apt still answers there;
#           npm's name over plain HTTP is a 308 to the same URL on the TLS listener's port, for
#           GET, HEAD and POST, which curl follows to npm's answer; an unknown name and an IP
#           literal no cache serves stay 404 without a Location. Then the configuration put back.
#   stop    uninstalls the unit (data, configuration, binary, user), removes the hosts line and
#           the client's directory.
# Needs sudo on both hosts, apt and npm on the client. Usage: listeners.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_LISTENERS_UNIT:-cachedaddy-listeners}
E2E_ADMIN=${E2E_LISTENERS_ADMIN:-127.0.0.1:28263}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_LISTENERS_PORT:-18263}
TLS_PORT=${E2E_LISTENERS_TLS_PORT:-18440}
HOST=${E2E_LISTENERS_HOST:-$E2E_SERVER_ADDR}
NPM_HOST=${E2E_LISTENERS_NPM_HOST:-npm.listeners.example.test}
SUITE=${E2E_LISTENERS_SUITE:-resolute}
PACKAGE=${E2E_LISTENERS_PACKAGE:-is-number}
# A package the client has not installed, so its candidate is the one the suite lists.
DEB=${E2E_LISTENERS_DEB:-hello}
DIR=${E2E_LISTENERS_CLIENT_DIR:-e2e-listeners} # on the client, under its home
MARK="# $E2E_UNIT"

# The configuration, with npm's `listeners` as given, and `redirect_to_https` on the plain
# listener when the second argument is `redirect`.
config() {
  cat <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$E2E_ADMIN"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$E2E_UNIT/spool"

[[listener]]
name = "http"
address = "0.0.0.0:$PORT"
$([ "${2:-}" = redirect ] && echo "redirect_to_https = true")

[[listener]]
name = "https"
address = "0.0.0.0:$TLS_PORT"
tls = { cert = "/etc/$E2E_UNIT/cert.pem", key = "/etc/$E2E_UNIT/key.pem" }

[[cache]]
name = "apt"
type = "apt"
hosts = ["$HOST"]

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$NPM_HOST"]
listeners = $1

[blob]
type = "fs"
path = "/var/lib/$E2E_UNIT/blobs"

[metadata]
type = "redb"
path = "/var/lib/$E2E_UNIT/metadata.redb"
TOML
}

# Installs `config "$@"` as the unit's configuration; prints what check-config says of it.
install_config() {
  on_server "$E2E_UNIT" "$(config "$@" | base64 -w0)" <<'EOF'
set -eu
unit=$1
work=$(mktemp -p "$HOME")
base64 -d <<<"$2" >"$work"
sudo install -m 0640 -o root -g "$unit" "$work" "/etc/$unit/config.toml"
rm -- "$work"
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml"
EOF
}

# The status and body of a GET on the client.
fetch() { # <url> [curl options...]
  on_client "$DIR" "$@" <<'EOF'
base=$HOME/$1 url=$2; shift 2
curl -sS --cacert "$base/ca.pem" -o "$base/body" -w '%{http_code}\n' "$@" "$url"
cat "$base/body"
EOF
}

reload() {
  on_server "$E2E_UNIT" <<'EOF'
sudo systemctl kill -s HUP "$1" && sleep 2
journalctl -u "$1" --since "-10s" -o cat --no-pager | grep -o '"message":"SIGHUP[^"]*"' | tail -2
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$NPM_HOST" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 name=$3
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
work=$(mktemp -d -p "$HOME")
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=cachedaddy e2e listeners CA" \
  -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$name" -keyout "$work/key.pem" \
  -out "$work/req.pem" 2>/dev/null
printf 'subjectAltName=DNS:%s\n' "$name" >"$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
  -days 2 -extfile "$work/ext.cnf" -out "$work/cert.pem" 2>/dev/null
sudo install -m 0644 "$work/ca.pem" "/etc/$unit/ca.pem"
sudo install -m 0644 "$work/cert.pem" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$work/key.pem" "/etc/$unit/key.pem"
for f in ca.key ca.pem ca.srl key.pem req.pem ext.cnf cert.pem; do rm -f -- "$work/$f"; done
rmdir "$work"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy caches-per-listener end-to-end cache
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
UNIT
sudo systemctl daemon-reload
EOF
    ok=$?
    printed=$(install_config '["https"]') || ok=1
    grep -E '^(name|listeners) = ' <<<"$printed" | sed 's/^/  /'
    grep -Fqx 'listeners = ["http", "https"]' <<<"$printed" &&
      grep -Fqx 'listeners = ["https"]' <<<"$printed"
    check $? "listeners: check-config shows apt on every listener and npm on https"
    on_server "$E2E_UNIT" <<'EOF' || ok=1
set -eu
sudo systemctl stop "$1"
for path in "/var/lib/$1/blobs" "/var/lib/$1/spool" "/var/lib/$1/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$1"
EOF
    wait_ready || ok=1
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" |
      ssh -o BatchMode=yes "$E2E_CLIENT" "mkdir -p \"\$HOME/$DIR\" && cat >\"\$HOME/$DIR/ca.pem\"" || ok=1
    on_client "$HOST" "$NPM_HOST" "$MARK" <<'EOF' || ok=1
set -eu
address=$1 name=$2 mark=$3
grep -Fq -- "$mark" /etc/hosts || printf '%s %s %s\n' "$address" "$name" "$mark" | sudo tee -a /etc/hosts >/dev/null
EOF
    check "$ok" "listeners: $E2E_UNIT serves http on :$PORT and https on :$TLS_PORT"
    ;;

  apt)
    on_client "$DIR" "http://$HOST:$PORT/ubuntu" "$SUITE" "$DEB" <<'EOF'
set -euo pipefail
base=$HOME/$1 url=$2 suite=$3 deb=$4
mkdir -p "$base/lists/partial" "$base/debs"
printf 'deb [signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] %s %s main\n' "$url" "$suite" \
  >"$base/sources.list"
options=(-o "Dir::Etc::SourceList=$base/sources.list" -o "Dir::Etc::SourceParts=/nonexistent"
  -o "Dir::State::Lists=$base/lists")
# The lists are under a home directory apt's sandbox user cannot enter: its warning is expected.
sudo apt-get update "${options[@]}" >"$base/update.log" 2>&1
grep -E '^(Get|Hit|Err|E|W):' "$base/update.log" | grep -v 'unsandboxed as root' | sed 's/^/  /'
! grep -qE '^(Err|E):' "$base/update.log"
cd "$base/debs"
apt-get download "${options[@]}" "$deb" 2>&1 | tail -1 | sed 's/^/  /'
ls -- "$base/debs"/"$deb"_*.deb
EOF
    check $? "listeners: apt-get update and download over plain HTTP"
    ;;

  npm)
    reply=$(fetch "http://$NPM_HOST:$PORT/$PACKAGE")
    echo "  plain: $(tr '\n' ' ' <<<"$reply")"
    unknown=$(fetch "http://$NPM_HOST:$PORT/$PACKAGE" -H "Host: nothing.listeners.example.test")
    [ "$(head -1 <<<"$reply")" = 404 ] &&
      grep -Fqx "not found: no cache answers at $NPM_HOST/$PACKAGE" <<<"$reply" &&
      [ "${unknown//nothing.listeners.example.test/$NPM_HOST}" = "$reply" ]
    check $? "listeners: npm over plain HTTP is the 404 of an unknown host"
    on_client "$DIR" "http://$NPM_HOST:$PORT/" "$PACKAGE" <<'EOF'
base=$HOME/$1 registry=$2 package=$3
if npm view "$package" version --registry "$registry" >"$base/out" 2>&1; then exit 1; fi
grep -m1 -E 'E404|404' "$base/out" | sed 's/^/  /'
EOF
    check $? "listeners: npm view over plain HTTP fails"
    on_client "$DIR" "https://$NPM_HOST:$TLS_PORT/" "$PACKAGE" <<'EOF'
set -euo pipefail
base=$HOME/$1 registry=$2 package=$3
export NODE_EXTRA_CA_CERTS=$base/ca.pem
echo "  npm view $package version: $(npm view "$package" version --registry "$registry")"
mkdir -p "$base/project" && cd "$base/project"
npm install --no-audit --no-fund --cache "$base/npm-cache" --registry "$registry" "$package" 2>&1 |
  tail -1 | sed 's/^/  /'
test -f "node_modules/$package/package.json"
EOF
    check $? "listeners: npm view and install over HTTPS work"
    ;;

  reload)
    install_config '["http", "https"]' >/dev/null
    reload
    reply=$(fetch "http://$NPM_HOST:$PORT/$PACKAGE")
    [ "$(head -1 <<<"$reply")" = 200 ] && grep -q '"versions"' <<<"$reply"
    check $? "listeners: after a reload npm answers over plain HTTP"
    install_config '["https"]' >/dev/null
    reload
    reply=$(fetch "http://$NPM_HOST:$PORT/$PACKAGE")
    grep -qx 404 <<<"$(head -1 <<<"$reply")"
    check $? "listeners: after another reload npm is gone from plain HTTP"
    reply=$(fetch "https://$NPM_HOST:$TLS_PORT/$PACKAGE")
    grep -qx 200 <<<"$(head -1 <<<"$reply")"
    check $? "listeners: and still answers over HTTPS"
    ;;

  redirect)
    install_config '["https"]' redirect | grep -Fx 'redirect_to_https = true' | sed 's/^/  /'
    reload
    # `<method> <url> [curl options...]`: the status, the Location and the body's first line.
    asked() {
      on_client "$DIR" "$@" <<'EOF'
base=$HOME/$1 method=$2 url=$3; shift 3
if [ "$method" = HEAD ]; then set -- -I "$@"; else set -- -X "$method" "$@"; fi
code=$(curl -sS --cacert "$base/ca.pem" -o "$base/body" -D "$base/head" -w '%{http_code}' "$@" "$url")
location=$(tr -d '\r' <"$base/head" | sed -n 's/^[Ll]ocation: //p' | tail -1)
echo "$code ${location:--} $(head -c 120 "$base/body" | head -1)"
EOF
    }
    apt=$(asked GET "http://$HOST:$PORT/ubuntu/dists/$SUITE/Release")
    echo "  apt over plain HTTP: $apt"
    [ "${apt%% *}" = 200 ]
    check $? "listeners: with redirect_to_https, apt still answers over plain HTTP"
    want="https://$NPM_HOST:$TLS_PORT/$PACKAGE?x=1"
    ok=0
    for method in GET HEAD POST; do
      reply=$(asked "$method" "http://$NPM_HOST:$PORT/$PACKAGE?x=1")
      echo "  $method npm over plain HTTP: $reply"
      read -r code location _ <<<"$reply"
      [ "$code" = 308 ] && [ "$location" = "$want" ] || ok=1
    done
    check "$ok" "listeners: npm's name over plain HTTP is a 308 to $want, method kept"
    followed=$(asked GET "http://$NPM_HOST:$PORT/$PACKAGE" -L)
    echo "  followed: $(cut -c1-80 <<<"$followed")"
    [ "${followed%% *}" = 200 ] && grep -q '"name":"'"$PACKAGE"'"' <<<"$followed"
    check $? "listeners: curl -L follows it to npm's answer over HTTPS"
    ok=0
    for host in nothing.listeners.example.test 192.0.2.1; do
      reply=$(asked GET "http://$NPM_HOST:$PORT/$PACKAGE" -H "Host: $host")
      echo "  Host $host: $reply"
      read -r code location _ <<<"$reply"
      [ "$code" = 404 ] && [ "$location" = - ] || ok=1
    done
    check "$ok" "listeners: an unknown name and an IP literal no cache serves stay 404, no Location"
    install_config '["https"]' >/dev/null
    reload
    reply=$(asked GET "http://$NPM_HOST:$PORT/$PACKAGE")
    echo "  redirect_to_https removed: $reply"
    [ "${reply%% *}" = 404 ]
    check $? "listeners: without it, npm over plain HTTP is 404 again"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    on_client "$DIR" "$MARK" <<'EOF'
set -eu
base=$HOME/$1 mark=$2
if grep -Fq -- "$mark" /etc/hosts; then
  grep -Fv -- "$mark" /etc/hosts >"$HOME/hosts.$$"
  sudo install -m 0644 "$HOME/hosts.$$" /etc/hosts
  rm -- "$HOME/hosts.$$"
fi
if [ -d "$base" ]; then rm -r --one-file-system -- "$base"; fi
echo "  hosts line and $base removed"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
