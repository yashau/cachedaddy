#!/usr/bin/env bash
# GitHub's releases with real clients, through their own unit on the server so they can run
# beside the other e2e caches: a `github-releases` cache at /github (tagged assets verified
# against the digest their release's JSON names) and a `github-api` cache at /github-api (the
# REST API's release and tag listings).
#   setup     installs the binary as unit E2E_GITHUB_UNIT with its own user, configuration and
#             data directory; plain HTTP on E2E_GITHUB_PORT; starts it on an empty store. With
#             E2E_GITHUB_TOKEN_FILE (a path on the server holding `Bearer <token>`), both caches
#             send it to api.github.com as a systemd credential; without, they ask anonymously.
#   fresh     restarts the unit on an empty store.
#   assets    downloads E2E_GITHUB_ASSETS (tagged assets, `<owner>/<repo>/<tag>/<asset>`) through
#             the cache cold, then warm: each one's sha256 must equal the digest its release's
#             JSON names (or the JSON names none, for an asset from before GitHub's digests), the
#             warm run must ask nothing upstream, and api.github.com must be asked once per
#             release, however many of its assets are fetched.
#   mise      mise with MISE_URL_REPLACEMENTS pointing api.github.com and github.com's release
#             downloads at the caches, each run with empty mise directories: `mise ls-remote`
#             and `mise install` of E2E_GITHUB_MISE_TOOL, cold, then warm (nothing upstream),
#             then once the listings' TTL (E2E_GITHUB_API_TTL) has passed (revalidated: 304s, or
#             200s for a listing whose download counts moved). Every API path mise asked is
#             listed with its status; the installed binary is compared with a direct install's.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; curl, jq and mise on the client. Usage: github.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_GITHUB_UNIT:-cachedaddy-gh}
E2E_ADMIN=${E2E_GITHUB_ADMIN:-127.0.0.1:28162}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_GITHUB_PORT:-18162}
HOST=${E2E_GITHUB_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/github"
API="http://$HOST:$PORT/github-api"
API_TTL=${E2E_GITHUB_API_TTL:-1m}
TOKEN_FILE=${E2E_GITHUB_TOKEN_FILE:-}
DIR=${E2E_GITHUB_CLIENT_DIR:-e2e-github} # on the client, under its home
# Two assets of one release with digests, and one from before GitHub's digests (null).
ASSETS=${E2E_GITHUB_ASSETS:-cli/cli/v2.83.0/gh_2.83.0_checksums.txt cli/cli/v2.83.0/gh_2.83.0_linux_amd64.tar.gz BurntSushi/ripgrep/11.0.0/ripgrep-11.0.0-x86_64-unknown-linux-musl.tar.gz}
MISE_TOOL=${E2E_GITHUB_MISE_TOOL:-github:BurntSushi/ripgrep@15.1.0}
DATA=/var/lib/$E2E_UNIT

# Upstream requests so far, to one host (`api.github.com`) or all of them.
upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count "${1:+server_address=\"$1\"}"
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

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$API_TTL" "$TOKEN_FILE" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 api_ttl=$6 token_file=$7
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
headers=""
credential=""
if [ -n "$token_file" ]; then
  headers=", headers = { authorization_file = \"/run/credentials/$unit.service/github-token\" }"
  credential="LoadCredential=github-token:$token_file"
fi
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
name = "github"
type = "http"
hosts = ["$host"]
path_prefix = "/github"
preset = "github-releases"
fetch = { redirect_hosts = ["release-assets.githubusercontent.com", "objects.githubusercontent.com"]$headers }

[[cache]]
name = "github-api"
type = "http"
hosts = ["$host"]
path_prefix = "/github-api"
preset = "github-api"
ttl = "$api_ttl"
fetch = { connect_timeout = "10s"$headers }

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
Description=cachedaddy GitHub end-to-end caches
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
$credential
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
    fresh_store
    check $? "github: $E2E_UNIT serves on $BASE and $API"
    ;;

  fresh)
    fresh_store
    check $? "github: $E2E_UNIT restarted on an empty store"
    ;;

  assets)
    for run in cold warm; do
      before=$(upstream_requests)
      api_before=$(upstream_requests api.github.com)
      start=$(date +%s.%N)
      # shellcheck disable=SC2086 # the list of assets is split on purpose
      on_client "$DIR/assets-$run" "$BASE" $ASSETS <<'EOF'
set -u
dir=$HOME/$1 base=$2; shift 2
if [ -d "$dir" ]; then rm -r -- "$dir"; fi
mkdir -p "$dir"
fail=0
for asset in "$@"; do
  IFS=/ read -r owner repo tag name <<<"$asset"
  file="$dir/$name"
  code=$(curl -sS -o "$file" -w '%{http_code}' "$base/$owner/$repo/releases/download/$tag/$name")
  sum=$(sha256sum "$file" | cut -d' ' -f1)
  # The digest GitHub names, read through the cache's own copy of the release's JSON.
  digest=$(curl -fsS "$base/-/api/repos/$owner/$repo/releases/tags/$tag" |
    jq -r --arg n "$name" '.assets[] | select(.name == $n) | .digest // "null"')
  size=$(stat -c %s "$file")
  if [ "$code" != 200 ]; then
    echo "  $asset: HTTP $code"; fail=1
  elif [ "$digest" = null ]; then
    echo "  $asset: $size bytes, sha256 $sum (the JSON names no digest: stored unverified)"
  elif [ "$digest" = "sha256:$sum" ]; then
    echo "  $asset: $size bytes, sha256 $sum = the JSON's digest"
  else
    echo "  $asset: sha256 $sum but the JSON names $digest"; fail=1
  fi
done
exit "$fail"
EOF
      ok=$?
      took=$(echo "$(date +%s.%N) - $start" | bc)
      upstream=$(($(upstream_requests) - before))
      api=$(($(upstream_requests api.github.com) - api_before))
      echo "  $run: ${took}s, $upstream upstream requests, $api of them to api.github.com"
      check "$ok" "github: $run assets match their release's digests"
      if [ "$run" = cold ]; then
        releases=$(printf '%s\n' $ASSETS | cut -d/ -f1-3 | sort -u | wc -l)
        [ "$api" = "$releases" ]
        check $? "github: one release JSON per release ($api for $releases releases)"
      else
        [ "$upstream" = 0 ]
        check $? "github: the warm run asks nothing upstream ($upstream)"
      fi
    done
    failures=$(metrics | metric_sum cachedaddy_verification_failures_total)
    [ "$failures" = 0 ]
    check $? "github: no verification failures ($failures)"
    ;;

  mise)
    on_client "$DIR" "$MISE_TOOL" <<'EOF'
set -eu
dir=$HOME/$1 tool=$2
mkdir -p "$dir"
export MISE_DATA_DIR=$dir/direct/data MISE_CACHE_DIR=$dir/direct/cache MISE_YES=1
for path in "$dir/direct"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mise install -q "$tool" >/dev/null
find "$MISE_DATA_DIR/installs" -type f -name 'rg' -exec sha256sum {} + | cut -d' ' -f1 >"$dir/direct.sum"
echo "  direct: $(cat "$dir/direct.sum")"
EOF
    check $? "github: mise installs $MISE_TOOL straight from GitHub"
    for run in cold warm revalidated; do
      if [ "$run" = revalidated ]; then
        echo "  waiting out the listings' TTL ($API_TTL)"
        sleep "$(echo "$API_TTL" | sed 's/m$/*60/; s/s$//' | bc)"
        sleep 5
      fi
      since=$(server_now)
      before=$(snapshot 'cache="github-api"')
      upstream_before=$(upstream_requests api.github.com)
      start=$(date +%s.%N)
      on_client "$DIR" "$MISE_TOOL" "$BASE" "$API" "$run" <<'EOF'
set -eu
dir=$HOME/$1 tool=$2 base=$3 api=$4 run=$5
work=$dir/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
export MISE_DATA_DIR=$work/data MISE_CACHE_DIR=$work/cache MISE_YES=1
export MISE_URL_REPLACEMENTS="{\"https://api.github.com/\":\"$api/\",\"regex:^https://github\\\\.com/([^/]+/[^/]+/releases/download/)\":\"$base/\$1\"}"
versions=$(mise ls-remote "${tool%@*}" | wc -l)
echo "  mise ls-remote ${tool%@*}: $versions versions"
mise install -q "$tool" >/dev/null
sum=$(find "$MISE_DATA_DIR/installs" -type f -name 'rg' -exec sha256sum {} + | cut -d' ' -f1)
[ "$sum" = "$(cat "$dir/direct.sum")" ] || { echo "  $sum differs from the direct install's"; exit 1; }
echo "  installed through the caches: $sum, as directly"
EOF
      ok=$?
      took=$(echo "$(date +%s.%N) - $start" | bc)
      after=$(snapshot 'cache="github-api"')
      api=$(($(upstream_requests api.github.com) - upstream_before))
      echo "  $run: ${took}s, $api requests to api.github.com"
      delta <(echo "$before") <(echo "$after")
      echo "  API paths mise asked, by result:"
      access_since "$since" | jq -r 'select(.cache == "github-api") | "\(.result) \(.status) \(.path)"' |
        sed 's/?.*//' | sort | uniq -c | sed 's/^/    /'
      check "$ok" "github: mise through the caches, $run"
      if [ "$run" = warm ]; then
        [ "$api" = 0 ]
        check $? "github: warm mise asks api.github.com nothing ($api)"
      fi
    done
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
    check $? "github: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
