#!/usr/bin/env bash
# The version denylist (`deny`, `deny_file`) with real clients: an npm and a PyPI cache on one
# unit (E2E_DENY_UNIT, plain HTTP on E2E_DENY_PORT) in front of the real registries.
#   setup    installs the binary as the unit with its own user, configuration and data
#            directory: npm denies E2E_DENY_NPM in `deny`, PyPI denies E2E_DENY_PIP in its
#            `deny_file` (/etc/<unit>/pypi-deny.txt).
#   resolve  a range resolves past the denied version (npm and pip pick the one before it), an
#            exact pin of it fails to resolve, and its artefact, fetched as a lockfile would
#            (npm ci with a lockfile naming it; the file's URL from the index), is refused with
#            403 and never fetched upstream.
#   reload   another PyPI version added to the deny_file and SIGHUP: the next resolution skips it
#            too, without a restart.
#   stop     stops the unit and uninstalls it: files, user.
# Needs sudo on the server; npm, pip and curl on the client. Usage: deny.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_DENY_UNIT:-cachedaddy-policy}
E2E_ADMIN=${E2E_DENY_ADMIN:-127.0.0.1:28157}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_DENY_PORT:-18157}
HOST=$E2E_SERVER_ADDR
BASE="http://$HOST:$PORT"
DIR=${E2E_DENY_CLIENT_DIR:-e2e-deny} # on the client, under its home
# Per ecosystem: the package, the denied version and the version a range then resolves to; for
# PyPI also the version left once the reload step denies that one too.
NPM_PACKAGE=${E2E_DENY_NPM_PACKAGE:-lodash}
# By default the newest 4.17.x the registry has is denied and the one before it expected: a
# `~4.17.0` range resolves to it.
newest_two() {
  curl -fsS -H 'Accept: application/vnd.npm.install-v1+json' "https://registry.npmjs.org/$NPM_PACKAGE" |
    jq -r '.versions | keys[]' | grep -E '^4\.17\.[0-9]+$' | sort -V | tail -2
}
if [ -z "${E2E_DENY_NPM:-}" ]; then
  mapfile -t newest < <(newest_two)
  E2E_DENY_NPM=${newest[1]} E2E_DENY_NPM_BEFORE=${newest[0]}
fi
NPM_DENIED=$E2E_DENY_NPM
NPM_BEFORE=$E2E_DENY_NPM_BEFORE
PIP_PACKAGE=${E2E_DENY_PIP_PACKAGE:-six}
PIP_DENIED=${E2E_DENY_PIP:-1.17.0}
PIP_BEFORE=${E2E_DENY_PIP_BEFORE:-1.16.0}
PIP_RELOAD_BEFORE=${E2E_DENY_PIP_RELOAD_BEFORE:-1.15.0}

# Runs a client command on the client host in a fresh directory: client <name> <command...>.
# Prints its output; exit status is the command's.
client() {
  local name=$1; shift
  on_client "$DIR/$name" "$BASE" "$*" <<'EOF'
work=$HOME/$1 base=$2
if [ -e "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work" || exit 1
host=${base#http://}
export HOME=$work NPM_CONFIG_REGISTRY=$base/npm/ NPM_CONFIG_CACHE=$work/npm-cache
export PIP_INDEX_URL=$base/pypi/simple/ PIP_TRUSTED_HOST=${host%:*} PIP_NO_CACHE_DIR=1
export PIP_DISABLE_PIP_VERSION_CHECK=1
eval "$3" 2>&1
EOF
}

for step in "$@"; do
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$NPM_PACKAGE@$NPM_DENIED" "$PIP_PACKAGE@$PIP_DENIED" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 npm_denied=$6 pip_denied=$7
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
printf '# advisories for PyPI\n%s\n' "$pip_denied" | sudo tee "/etc/$unit/pypi-deny.txt" >/dev/null
sudo chgrp "$user" "/etc/$unit/pypi-deny.txt"
sudo chmod 0640 "/etc/$unit/pypi-deny.txt"
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"
deny = ["$npm_denied"]

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"
deny_file = "/etc/$unit/pypi-deny.txt"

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
Description=cachedaddy denylist end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
ExecReload=/bin/kill -HUP \$MAINPID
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
    check $? "deny: $E2E_UNIT installed"
    wait_ready
    ;;

  resolve)
    since=$(server_now)
    # npm: a range resolves past the denied version.
    out=$(client npm-range "echo '{\"name\":\"t\",\"version\":\"1.0.0\"}' >package.json && npm install --no-audit --no-fund $NPM_PACKAGE@~${NPM_DENIED%.*}.0 >/dev/null && node -p 'require(\"./node_modules/$NPM_PACKAGE/package.json\").version'")
    echo "  npm $NPM_PACKAGE@~${NPM_DENIED%.*}.0 resolved to: $(tail -1 <<<"$out")"
    if [ "$(tail -1 <<<"$out")" = "$NPM_BEFORE" ]; then ok=0; else ok=1; fi
    check "$ok" "deny: npm resolves a range to $NPM_BEFORE, past the denied $NPM_DENIED"
    # npm: the exact pin does not resolve.
    out=$(client npm-exact "echo '{\"name\":\"t\",\"version\":\"1.0.0\"}' >package.json && npm install --no-audit --no-fund $NPM_PACKAGE@$NPM_DENIED")
    echo "  npm $NPM_PACKAGE@$NPM_DENIED: $(grep -m1 -E 'ETARGET|notarget|No matching' <<<"$out")"
    if grep -qE 'ETARGET|No matching version' <<<"$out"; then ok=0; else ok=1; fi
    check "$ok" "deny: npm cannot resolve the exact pin $NPM_DENIED"
    # npm: a lockfile naming it fetches the tarball, which is refused.
    out=$(client npm-ci "cat >package.json <<J
{\"name\":\"t\",\"version\":\"1.0.0\",\"dependencies\":{\"$NPM_PACKAGE\":\"$NPM_DENIED\"}}
J
cat >package-lock.json <<J
{\"name\":\"t\",\"version\":\"1.0.0\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"t\",\"version\":\"1.0.0\",\"dependencies\":{\"$NPM_PACKAGE\":\"$NPM_DENIED\"}},\"node_modules/$NPM_PACKAGE\":{\"version\":\"$NPM_DENIED\",\"resolved\":\"$BASE/npm/$NPM_PACKAGE/-/$NPM_PACKAGE-$NPM_DENIED.tgz\"}}}
J
npm ci --no-audit --no-fund --fetch-retries=0")
    echo "  npm ci with $NPM_DENIED locked: $(grep -m1 -E 'E403|403' <<<"$out")"
    if grep -q '403' <<<"$out"; then ok=0; else ok=1; fi
    check "$ok" "deny: npm ci with the denied version locked is refused with 403"
    # pip: a bare name resolves past the denied version, the pin does not resolve.
    out=$(client pip-range "pip3 download -q --no-deps -d d $PIP_PACKAGE && ls d")
    echo "  pip $PIP_PACKAGE got: $(tail -1 <<<"$out")"
    if grep -q -- "-${PIP_BEFORE}[-.]" <<<"$(tail -1 <<<"$out")"; then ok=0; else ok=1; fi
    check "$ok" "deny: pip resolves $PIP_PACKAGE to $PIP_BEFORE, past the denied $PIP_DENIED"
    out=$(client pip-exact "pip3 download --no-deps -d d $PIP_PACKAGE==$PIP_DENIED")
    echo "  pip $PIP_PACKAGE==$PIP_DENIED: $(grep -m1 'No matching distribution' <<<"$out")"
    if grep -q 'No matching distribution' <<<"$out"; then ok=0; else ok=1; fi
    check "$ok" "deny: pip cannot resolve the exact pin $PIP_DENIED"
    # pip: the file itself, by the URL a lockfile records (uv and Poetry write them): its URL and
    # digest from PyPI's own JSON API, then asked through the cache.
    url=$(curl -fsS "https://pypi.org/pypi/$PIP_PACKAGE/$PIP_DENIED/json" | jq -r '.urls[] | select(.packagetype == "bdist_wheel") | .url' | head -1)
    sha=$(curl -fsS "https://pypi.org/pypi/$PIP_PACKAGE/$PIP_DENIED/json" | jq -r '.urls[] | select(.packagetype == "bdist_wheel") | .digests.sha256' | head -1)
    # The metadata's digest unknown (`-`): the file alone.
    path="/pypi/files/https/files.pythonhosted.org/$sha/-${url#https://files.pythonhosted.org}"
    status=$(ssh -o BatchMode=yes "$E2E_CLIENT" "curl -s -o /dev/null -w '%{http_code}' $(printf %q "$BASE$path")")
    echo "  the denied wheel through the cache: $status"
    if [ "$status" = 403 ]; then ok=0; else ok=1; fi
    check "$ok" "deny: the denied wheel's file is refused with 403"
    lines=$(access_since "$since")
    echo "$lines" | jq -r 'select(.status == 403) | "  403 \(.cache) \(.path // .key)"' | sort | uniq -c
    m=$(metrics)
    echo "  cachedaddy_denied_total by what: $(metric_sum cachedaddy_denied_total 'what="version"' <<<"$m") versions, $(metric_sum cachedaddy_denied_total 'what="artefact"' <<<"$m") artefacts"
    ;;

  reload)
    on_server "$E2E_UNIT" "$PIP_PACKAGE@$PIP_BEFORE" <<'EOF'
unit=$1 entry=$2
# An advisory update: one more line in the deny_file, then SIGHUP.
echo "$entry" | sudo tee -a "/etc/$unit/pypi-deny.txt" >/dev/null
sudo systemctl reload "$unit"
EOF
    sleep 2
    out=$(client pip-reload "pip3 download -q --no-deps -d d $PIP_PACKAGE && ls d")
    echo "  after the reload, pip got: $(tail -1 <<<"$out")"
    if grep -q -- "-${PIP_RELOAD_BEFORE}[-.]" <<<"$(tail -1 <<<"$out")"; then ok=0; else ok=1; fi
    check "$ok" "deny: after SIGHUP the newly denied $PIP_BEFORE is skipped too"
    ssh -o BatchMode=yes "$E2E_SERVER" "journalctl -u $E2E_UNIT -o cat --no-pager | grep 'denylist loaded' | tail -4" |
      jq -c '.fields | {cache, packages, tag}' | sed 's/^/  /'
    ;;

  stop)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now -q "$unit"
for path in "/etc/systemd/system/$unit.service" "/etc/$unit/config.toml" "/etc/$unit/pypi-deny.txt"; do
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
    check $? "deny: stopped and cleaned up"
    uninstall_unit "$E2E_UNIT"
    check $? "deny: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
