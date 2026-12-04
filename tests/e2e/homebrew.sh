#!/usr/bin/env bash
# Homebrew through the cache with the real brew on Linux: the JSON API through the
# `homebrew-api` preset (HOMEBREW_API_DOMAIN) and bottles through an `oci` cache whose default
# registry is ghcr.io (HOMEBREW_ARTIFACT_DOMAIN), both under one name. Its own unit on the
# server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_HOMEBREW_UNIT with its own user, configuration
#             (the oci cache at the root, the API at /api) and data directory; plain HTTP on
#             E2E_HOMEBREW_PORT; starts it on an empty store.
#   client    installs Homebrew in its default prefix (/home/linuxbrew/.linuxbrew, where bottles
#             pour) with the official installer at commit E2E_HOMEBREW_INSTALLER, then pins brew
#             to the tag E2E_HOMEBREW_TAG. Needs sudo on the client, as the installer does.
#   direct    empties the prefix and installs E2E_HOMEBREW_FORMULAE straight from upstream with
#             a fresh HOMEBREW_CACHE: the bottles (name and sha256) every cached install must
#             match, each the sha256 the API names.
#   fresh     restarts the unit on an empty store.
#   cold      the same install through the cache, with HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK set
#   warm      so a bottle the cache fails is an error, not a silent download from ghcr.io: the
#             same bottles as direct, each poured. warm asks nothing upstream.
#   parallel  on an empty store, E2E_HOMEBREW_PARALLEL `brew fetch --deps` of the formulae at
#             once, each with its own HOMEBREW_CACHE: every object fetched upstream once.
#   bottle-domain  `brew fetch` of one formula with HOMEBREW_BOTTLE_DOMAIN at the cache instead:
#             brew asks for the bottle by file name, which an OCI cache does not serve, and
#             fetches it from ghcr.io itself (design.md, *Homebrew*).
#   ruby      `brew vendor-install ruby` with HOMEBREW_ARTIFACT_DOMAIN at the cache (and no
#             fallback): Portable Ruby, brew's own interpreter, is a ghcr.io blob too.
#   tarball   `brew fetch --build-from-source` of one formula through the cache: its source
#             archive is not on ghcr.io, so HOMEBREW_ARTIFACT_DOMAIN leaves its URL alone.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user; empties the
#             client's prefix of formulae and deletes its scratch directory.
# Needs sudo on the server. Usage: homebrew.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_HOMEBREW_UNIT:-cachedaddy-homebrew}
E2E_ADMIN=${E2E_HOMEBREW_ADMIN:-127.0.0.1:28154}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_HOMEBREW_PORT:-18154}
HOST=${E2E_HOMEBREW_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_HOMEBREW_CLIENT_DIR:-e2e-homebrew} # on the client, under its home
FORMULAE=${E2E_HOMEBREW_FORMULAE:-jq wget}
ONE=${E2E_HOMEBREW_ONE:-jq}
PARALLEL=${E2E_HOMEBREW_PARALLEL:-16}
# A lock on the client that memory-heavy runs of every script share.
CLIENT_LOCK=${E2E_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
# Homebrew/install's commit and Homebrew/brew's tag.
INSTALLER=${E2E_HOMEBREW_INSTALLER:-fd85e9884c1263aa12486391775880304aedf65c}
TAG=${E2E_HOMEBREW_TAG:-7.0.19}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of every cache so far
  metrics | metric_sum http_client_request_duration_seconds_count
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

# The access lines since a time, summarised: requests by cache, kind and result.
summarise() {
  jq -r '[.cache, (if (.path | test("/blobs/")) then "blob"
       elif (.path | test("/manifests/")) then "manifest"
       elif (.path | test("^/api/")) then "api" else .path end), .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# Runs the script on standard input on the client as one compound command, read whole before it
# starts: brew reads its standard input, which would otherwise swallow the rest of the script.
on_client_whole() {
  { echo '{'; cat; printf '\n}\n'; } | on_client "$@"
}

# brew's environment on the client: its shell setup, no auto-update, no analytics.
BREW_ENV='
eval "$(/home/linuxbrew/.linuxbrew/bin/brew shellenv)"
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1
'

# One install on the client. Arguments: the client directory, the run's name, the cache's URL
# ("" for direct), then the formulae. Empties the prefix of formulae, installs with a fresh
# HOMEBREW_CACHE, and prints `TIME <s>`, then `FILE <bottle> <sha256>` for each bottle
# downloaded and `API <formula> <sha256> <poured>` for each installed formula.
INSTALL='
set -uo pipefail
base=$HOME/$1 run=$2 cache=$3; shift 3
work=$base/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
'"$BREW_ENV"'
export HOMEBREW_CACHE=$work/cache
if [ -n "$cache" ]; then
  export HOMEBREW_API_DOMAIN=$cache/api HOMEBREW_ARTIFACT_DOMAIN=$cache HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK=1
fi
installed=$(brew list --formula)
if [ -n "$installed" ]; then
  # shellcheck disable=SC2086
  brew uninstall --force --ignore-dependencies $installed >/dev/null 2>&1
fi
start=$(date +%s.%N)
if ! brew install "$@" >"$work/install.log" 2>&1; then
  echo "brew install FAILED:"; tail -20 "$work/install.log"; exit 1
fi
end=$(date +%s.%N)
printf "TIME %.1f\n" "$(echo "$end - $start" | bc)"
for f in "$work"/cache/downloads/*.bottle*.tar.gz; do
  n=$(basename "$f"); echo "FILE ${n#*--} $(sha256sum "$f" | cut -d" " -f1)"
done | sort
brew info --json=v2 --installed | jq -r ".formulae[] | \"API \(.name) \(.bottle.stable.files.x86_64_linux.sha256 // .bottle.stable.files.all.sha256 // \"none\") \(.installed[0].poured_from_bottle)\"" | sort
'

# Compares a run's lines with the direct run's: the same bottles, byte for byte, each the
# sha256 the API names, each poured.
compare() { # run-output direct-output
  local fail=0
  if ! diff <(grep '^FILE' "$1") <(grep '^FILE' "$2") >/dev/null; then
    echo "  bottles differ from direct:"; diff <(grep '^FILE' "$1") <(grep '^FILE' "$2") | sed 's/^/    /'
    fail=1
  fi
  local sums
  sums=$(grep '^FILE' "$1" | awk '{print $3}' | sort)
  if [ "$sums" != "$(grep '^API' "$1" | awk '{print $3}' | sort)" ]; then
    echo "  the bottles' sha256 are not the API's"; fail=1
  fi
  if grep '^API' "$1" | grep -qv ' true$'; then
    echo "  not every formula was poured from a bottle"; fail=1
  fi
  echo "  $(grep -c '^FILE' "$1") bottles, the same sha256 as direct and as the API names"
  return "$fail"
}

cache_blocks() {
  printf '[[cache]]\nname = "homebrew"\ntype = "oci"\nhosts = ["%s"]\ndefault_registry = "ghcr.io"\n[cache.registries."ghcr.io"]\n\n' "$HOST"
  printf '[[cache]]\nname = "homebrew-api"\ntype = "http"\nhosts = ["%s"]\npath_prefix = "/api"\npreset = "homebrew-api"\n\n' "$HOST"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$(cache_blocks)" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 caches=$5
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

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"
max_connections = 1024

$caches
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
Description=cachedaddy Homebrew end-to-end cache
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
    fresh_store
    check $? "homebrew: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client_whole "$INSTALLER" "$TAG" <<'EOF'
set -euo pipefail
installer=$1 tag=$2
export NONINTERACTIVE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_ENV_HINTS=1
if [ ! -x /home/linuxbrew/.linuxbrew/bin/brew ]; then
  script=$(mktemp -p "$HOME")
  curl -fsSL "https://raw.githubusercontent.com/Homebrew/install/$installer/install.sh" -o "$script"
  bash "$script" >/dev/null
  rm -- "$script"
fi
repo=$(/home/linuxbrew/.linuxbrew/bin/brew --repository)
git -C "$repo" fetch -q --tags origin
git -C "$repo" checkout -q "$tag"
echo "  $(HOMEBREW_NO_AUTO_UPDATE=1 /home/linuxbrew/.linuxbrew/bin/brew --version | head -1)"
EOF
    check $? "homebrew: brew $TAG installed on the client"
    ;;

  direct)
    # shellcheck disable=SC2086
    printf '%s' "$INSTALL" | on_client_whole "$DIR" direct "" $FORMULAE >"$E2E_OUT/homebrew-direct.txt"
    ok=$?
    sed 's/^/  /' "$E2E_OUT/homebrew-direct.txt"
    sums=$(grep '^FILE' "$E2E_OUT/homebrew-direct.txt" | awk '{print $3}' | sort)
    [ -n "$sums" ] && [ "$sums" = "$(grep '^API' "$E2E_OUT/homebrew-direct.txt" | awk '{print $3}' | sort)" ] || ok=1
    check "$ok" "homebrew: direct install of $FORMULAE, each bottle the sha256 the API names"
    ;;

  fresh)
    fresh_store
    check $? "homebrew: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches)
    since=$(server_now)
    # shellcheck disable=SC2086
    printf '%s' "$INSTALL" | on_client_whole "$DIR" "$step" "$BASE" $FORMULAE >"$E2E_OUT/homebrew-$step.txt"
    ok=$?
    compare "$E2E_OUT/homebrew-$step.txt" "$E2E_OUT/homebrew-direct.txt" || ok=1
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    printf '  %s, upstream requests %s; requests by cache, kind and result:\n' \
      "$(grep '^TIME' "$E2E_OUT/homebrew-$step.txt")" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "homebrew: $step install through the cache equals the direct install"
    if [ "$step" = warm ]; then
      misses=$(jq -r 'select(.result != "hit") | .result' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "homebrew: warm asked nothing upstream (upstream requests $((after - before)))"
    fi
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    printf '%s' "$BREW_ENV" | cat - <(cat <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 cache=$3 formulae=$4 lock=$5
# Sixteen brew processes need most of a small client's memory: one such run at a time.
exec 9>"$lock"
flock 9
mkdir -p "$base/parallel"; cd "$base/parallel"
export HOMEBREW_API_DOMAIN=$cache/api HOMEBREW_ARTIFACT_DOMAIN=$cache HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK=1
one() {
  export HOMEBREW_CACHE=$PWD/c$1
  if [ -d "$HOMEBREW_CACHE" ]; then rm -r -- "$HOMEBREW_CACHE"; fi
  # shellcheck disable=SC2086
  brew fetch --deps $formulae >/dev/null || return 1
  (cd "$HOMEBREW_CACHE/downloads" && sha256sum ./*.bottle*.tar.gz | sed "s|  ./[0-9a-f]*--|  |" | sort | sha256sum | cut -c1-16)
}
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do one "$i" >"r$i.txt" 2>"r$i.log" & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold brew fetch --deps %s, each with its own HOMEBREW_CACHE: %.1f s\n' "$n" "$formulae" "$(echo "$end - $start" | bc)"
sums=$(cat r*.txt | sort | uniq -c)
echo "  bottle sets: $sums"
[ "$(wc -l <<<"$sums")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  if grep -q Error "r$i.log"; then echo "  fetch $i:"; grep Error "r$i.log" | tail -3; fail=1; fi
  rm -r -- "c$i"; rm -f -- "r$i.txt" "r$i.log"
done
exit "$fail"
EOF
) | on_client_whole "$DIR" "$PARALLEL" "$BASE" "$FORMULAE" "$CLIENT_LOCK"
    check $? "homebrew: $PARALLEL parallel cold brew fetches got the same bottles"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by cache, kind and result:"; summarise <<<"$lines"
    # Each object is fetched once: a second miss of the same path would be a second fetch.
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    blobs=$(jq -r 'select(.result == "miss") | .path | select(test("/blobs/"))' <<<"$lines" | wc -l)
    echo "  objects $distinct, fetched upstream $fetched (bottles $blobs), upstream requests $((after - before))"
    [ "$twice" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "homebrew: $PARALLEL parallel cold fetches fetched each object upstream once ($distinct)"
    ;;

  bottle-domain)
    since=$(server_now)
    printf '%s' "$BREW_ENV" | cat - <(cat <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 one=$3
export HOMEBREW_CACHE=$base/bottle-domain
if [ -d "$HOMEBREW_CACHE" ]; then rm -r -- "$HOMEBREW_CACHE"; fi
HOMEBREW_BOTTLE_DOMAIN=$cache brew fetch --verbose "$one" 2>&1 | grep -E "Downloading|falling back|Warning" | sed 's/^/  /'
rm -r -- "$HOMEBREW_CACHE"
EOF
) | on_client_whole "$DIR" "$BASE" "$ONE"
    lines=$(access_since "$since")
    echo "  the cache's answers:"
    jq -r '"    \(.status) \(.path)"' <<<"$lines"
    # The bottle by file name is not found; brew goes to ghcr.io for it.
    jq -e -s 'any(.[]; (.path | test("\\.bottle\\.")) and .status == 404)' <<<"$lines" >/dev/null
    check $? "homebrew: HOMEBREW_BOTTLE_DOMAIN asks for a bottle by file name, which the cache does not serve"
    ;;

  ruby)
    since=$(server_now)
    printf '%s' "$BREW_ENV" | cat - <(cat <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2
export HOMEBREW_CACHE=$base/ruby HOMEBREW_ARTIFACT_DOMAIN=$cache HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK=1
if [ -d "$HOMEBREW_CACHE" ]; then rm -r -- "$HOMEBREW_CACHE"; fi
brew vendor-install ruby >/dev/null 2>&1 || { echo "  brew vendor-install ruby FAILED"; exit 1; }
echo "  $(brew config 2>/dev/null | grep "Homebrew Ruby")"
rm -r -- "$HOMEBREW_CACHE"
EOF
) | on_client_whole "$DIR" "$BASE"
    ok=$?
    lines=$(access_since "$since")
    jq -r '"    \(.status) \(.result) \(.path)"' <<<"$lines"
    jq -e -s 'any(.[]; (.path | test("^/v2/homebrew/core/portable-ruby/blobs/sha256:")) and .status == 200)' <<<"$lines" >/dev/null || ok=1
    check "$ok" "homebrew: brew vendor-install ruby fetches Portable Ruby through the cache"
    ;;

  tarball)
    since=$(server_now)
    printf '%s' "$BREW_ENV" | cat - <(cat <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 one=$3
export HOMEBREW_CACHE=$base/tarball HOMEBREW_API_DOMAIN=$cache/api HOMEBREW_ARTIFACT_DOMAIN=$cache
if [ -d "$HOMEBREW_CACHE" ]; then rm -r -- "$HOMEBREW_CACHE"; fi
brew fetch --build-from-source "$one" >/dev/null 2>&1 || { echo "  brew fetch --build-from-source $one FAILED"; exit 1; }
# brew names a download after the sha256 of the URL it fetched it from.
url=$(brew info --json=v2 "$one" | jq -r ".formulae[0].urls.stable.url")
hash=$(printf "%s" "$url" | sha256sum | cut -d" " -f1)
found=1
for f in "$HOMEBREW_CACHE/downloads/$hash--"*; do [ -e "$f" ] && found=0; done
echo "  the source archive came from $url (its download is named by that URL's sha256)"
rm -r -- "$HOMEBREW_CACHE"
exit "$found"
EOF
) | on_client_whole "$DIR" "$BASE" "$ONE"
    ok=$?
    lines=$(access_since "$since")
    echo "  the cache's answers:"
    jq -r '"    \(.status) \(.path)"' <<<"$lines"
    # Only the API went through the cache: the archive is not on ghcr.io, so brew keeps its URL.
    others=$(jq -r 'select(.path | test("^/api/") | not) | .path' <<<"$lines" | wc -l)
    [ "$ok" = 0 ] && [ "$others" = 0 ]
    check $? "homebrew: HOMEBREW_ARTIFACT_DOMAIN leaves a source archive's URL alone (brew $TAG)"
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
    check $? "homebrew: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    printf '%s' "$BREW_ENV" | cat - <(cat <<'EOF'
set -u
base=$HOME/$1
installed=$(brew list --formula)
# shellcheck disable=SC2086
if [ -n "$installed" ]; then brew uninstall --force --ignore-dependencies $installed >/dev/null 2>&1; fi
if [ -d "$base" ]; then rm -r -- "$base"; fi
echo "  emptied the client's prefix and deleted $base"
EOF
) | on_client_whole "$DIR"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
