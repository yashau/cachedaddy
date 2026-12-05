#!/usr/bin/env bash
# The galaxy cache with a real client: ansible-galaxy (ansible-core from PyPI, pinned, in a venv)
# installing collections and their dependencies from galaxy.ansible.com through its own unit on
# the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_GALAXY_UNIT with its own user, configuration
#             (galaxy.ansible.com at /galaxy, every default) and data directory; plain HTTP on
#             E2E_GALAXY_PORT; starts it on an empty store.
#   client    ansible-core E2E_GALAXY_ANSIBLE in a venv of the client's pinned Python (mise's,
#             tests/lab's client), under the client lock.
#   direct    ansible-galaxy collection install of E2E_GALAXY_COLLECTIONS from E2E_GALAXY_UPSTREAM
#             itself into an empty directory: the sha256 of every installed file is what the
#             cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   install   the same install with --server at the cache, with http_proxy and https_proxy at a
#             closed port so ansible-galaxy reaches nothing but the cache: cold, then warm
#             (nothing fetched upstream); the installed files equal to the direct run's.
#   parallel  on an empty store, E2E_GALAXY_PARALLEL installs at once, each into its own
#             directory: every object the cache keys fetched once.
#   min-age   a second cache below /held (min_age E2E_GALAXY_HELD_DAYS days, denying
#             E2E_GALAXY_DENY): ansible-galaxy installs E2E_GALAXY_HELD through it and gets the
#             newest release created before the cutoff (worked out from upstream's own pages);
#             upstream's newest, when younger, is left out of the pages and its document and
#             artefact are 404; the denied version's artefact is 403 and out of the pages.
#   extras    the API root offers v3 alone and `role install` says so; a version's
#             download_url names the cache; `collection download` through the cache gives
#             artefacts byte for byte equal to upstream's; an artefact the cache has not seen is
#             verified against its version's document, which a client then reads as a hit; 404
#             outside the layout and 405 for a write, without asking upstream.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server and the client, curl and jq on the client.
# Usage: galaxy.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_GALAXY_UNIT:-cachedaddy-galaxy}
E2E_ADMIN=${E2E_GALAXY_ADMIN:-127.0.0.1:28256}
# The run's logs and checks name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-galaxy}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_GALAXY_PORT:-18256}
HOST=${E2E_GALAXY_HOST:-$E2E_SERVER_ADDR}
SERVER="http://$HOST:$PORT/galaxy/"
UPSTREAM=${E2E_GALAXY_UPSTREAM:-https://galaxy.ansible.com}
DIR=${E2E_GALAXY_CLIENT_DIR:-e2e-galaxy} # on the client, under its home
ANSIBLE=${E2E_GALAXY_ANSIBLE:-ansible-core==2.22.1}
# The collections installed; their dependencies come along (community.docker needs
# community.library_inventory_filtering_v1). About 2 MB of artefacts, 20 MB installed.
COLLECTIONS=${E2E_GALAXY_COLLECTIONS:-community.docker ansible.posix community.crypto kubernetes.core}
# A version `extras` asks for by its artefact before any client read its document.
LONE=${E2E_GALAXY_LONE:-community.general:10.0.0}
PARALLEL=${E2E_GALAXY_PARALLEL:-16}
# The minimum release age (in days) of the cache below /held, the collection `min-age` installs
# through it (one with no dependencies, released often), and the version that cache denies.
HELD_DAYS=${E2E_GALAXY_HELD_DAYS:-10}
HELD=${E2E_GALAXY_HELD:-community.general}
DENY=${E2E_GALAXY_DENY:-community.general:10.0.0}
# A lock on the client that memory-heavy steps (client, install, parallel) hold, when shared.
CLIENT_LOCK=${E2E_GALAXY_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { metrics | metric_sum http_client_request_duration_seconds_count 'cache="galaxy"'; }
upstream_bytes() { metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="galaxy"'; }
misses() { metrics | metric_sum cachedaddy_misses_total 'cache="galaxy"'; }

# Writes the unit's configuration and (re)starts it on its store.
configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$HELD_DAYS" "${DENY/:/@}" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 upstream=$5 days=$6 deny=$7
user=$unit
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
name = "galaxy"
type = "galaxy"
hosts = ["$host"]

[[cache.repository]]
path = "/galaxy"
upstream = "$upstream"

[[cache]]
name = "galaxy-held"
type = "galaxy"
hosts = ["$host"]
path_prefix = "/held"
min_age = { age = "${days}d" }
deny = ["$deny"]

[[cache.repository]]
path = "/galaxy"
upstream = "$upstream"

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
sudo systemctl restart "$unit"
EOF
  wait_ready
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

# One ansible-galaxy install on the client in a fresh work directory below the client dir, under
# the client lock: the set into an empty collections directory, with an empty Ansible home and
# no response cache of the client's own, then the sha256 of every installed file listed in
# <run>.sha256. Through the cache, the client reaches nothing else (its proxies point at a closed
# port). Arguments: the run's name, the server URL.
galaxy_run() {
  on_client "$DIR" "$1" "$2" "$COLLECTIONS" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 server=$3 collections=$4 lock=$5
cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
case $server in
  https://*) ;;
  *)
    host=${server#*://} && host=${host%%[:/]*}
    export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host
    ;;
esac
export ANSIBLE_HOME=$work/home ANSIBLE_GALAXY_CACHE_DIR=$work/home/galaxy_cache
start=$(date +%s.%N)
# shellcheck disable=SC2086 # the collection list splits on purpose
flock "$lock" "$base/venv/bin/ansible-galaxy" collection install --no-cache --server "$server" \
  -p "$work/collections" $collections >"$base/$run.log" 2>&1 || { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
# Each collection's GALAXY.yml records the server and download_url it came from: not compared.
(cd "$work/collections" && find . -type f ! -name GALAXY.yml -printf '%P\n' | sort | xargs -r sha256sum) >"$base/$run.sha256"
source=$(sed -n 's/^download_url: //p' "$work"/collections/ansible_collections/*.info/GALAXY.yml | head -1)
installed=$(grep -c 'was installed successfully' "$base/$run.log" || true)
printf '  %s: %.1f s, %s collections installed, %s files, %s KB\n' "$run" "$(echo "$end - $start" | bc)" \
  "$installed" "$(wc -l <"$base/$run.sha256")" "$(du -sk "$work/collections" | cut -f1)"
echo "    a GALAXY.yml's download_url: $source"
rm -r -- "$work"
EOF
}

# Compares a run's sha256 list with another's on the client.
same_files() { # <run> <reference run>
  on_client "$DIR" "$1" "$2" <<'EOF'
set -eu
cd "$HOME/$1"
if cmp -s "$3.sha256" "$2.sha256"; then echo "  every installed file's sha256 equals the $3 run's"; else
  echo "  installed files differ from the $3 run's:"; diff "$3.sha256" "$2.sha256" | head; exit 1
fi
EOF
}

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before bytes since lines ok
  shift 2
  before=$(upstream_fetches)
  bytes=$(upstream_bytes)
  since=$(server_now)
  "$@"
  ok=$?
  FETCHED=$(($(upstream_fetches) - before))
  lines=$(access_since "$since" | jq -c 'select(.cache == "galaxy")')
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1024 )) KB); by kind, result and status:"
  kinds <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
}

# Each access line (on stdin) as "<kind> <result> <status>".
kinds() {
  jq -r '(.path | if test("/artifacts/") then "artefact" elif test("/versions/[^/]+/$") then "version"
      elif test("/versions/$") then "versions" elif test("/api/$") then "root" else . end)
      + " " + .result + " " + (.status | tostring)'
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
Description=cachedaddy galaxy end-to-end cache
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
    configure && fresh_store
    check $? "galaxy: $E2E_UNIT serves on $SERVER"
    ;;

  client)
    on_client "$DIR" "$ANSIBLE" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 ansible=$2 lock=$3
flock "$lock" sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl jq bc >/dev/null
# The client's pinned Python (its mise configuration), never the distribution's.
python=$(mise which python3)
mkdir -p "$base"
if [ ! -x "$base/venv/bin/ansible-galaxy" ] || ! "$base/venv/bin/pip" show -q "${ansible%%==*}" >/dev/null 2>&1 ||
  [ "$("$base/venv/bin/pip" show "${ansible%%==*}" | sed -n 's/^Version: //p')" != "${ansible##*==}" ]; then
  "$python" -m venv --clear "$base/venv"
  flock "$lock" "$base/venv/bin/pip" install -q "$ansible"
fi
echo "  $("$base/venv/bin/ansible-galaxy" --version | head -1); $("$base/venv/bin/python" --version)"
EOF
    check $? "galaxy: $ANSIBLE installed on the client"
    ;;

  direct)
    galaxy_run direct "$UPSTREAM/"
    check $? "galaxy: the set installed directly from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "galaxy: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- galaxy_run cold "$SERVER"
    check $? "galaxy: cold ansible-galaxy collection install through the cache"
    cold=$FETCHED
    same_files cold direct
    check $? "galaxy: the cold run's installed files equal the direct run's"
    measured warm -- galaxy_run warm "$SERVER"
    warm=$?
    check "$warm" "galaxy: warm ansible-galaxy collection install through the cache"
    same_files warm direct
    check $? "galaxy: the warm run's installed files equal the direct run's"
    [ "$warm" = 0 ] && [ "$FETCHED" = 0 ]
    check $? "galaxy: the warm run fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    missed=$(misses)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$SERVER" "$COLLECTIONS" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 server=$3 collections=$4 lock=$5
host=${server#*://} && host=${host%%[:/]*}
cd "$base"
exec 9>"$lock"
flock 9
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  # shellcheck disable=SC2086 # the collection list splits on purpose
  (export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host \
     ANSIBLE_HOME=$work/home ANSIBLE_GALAXY_CACHE_DIR=$work/home/galaxy_cache &&
    "$base/venv/bin/ansible-galaxy" collection install --no-cache --server "$server" \
      -p "$work/collections" $collections) >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
flock -u 9
printf '  %s parallel cold installs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work/collections" && find . -type f ! -name GALAXY.yml -printf '%P\n' | sort | xargs -r sha256sum) >"par-$i.sha256"
  if cmp -s direct.sha256 "par-$i.sha256"; then :; else
    echo "  run $i: installed files differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
[ "$fail" = 0 ] && echo "  every run's installed files equal the direct run's"
exit "$fail"
EOF
    check $? "galaxy: $PARALLEL parallel cold installs succeeded, each with files equal to the direct run's"
    lines=$(access_since "$since" | jq -c 'select(.cache == "galaxy")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    keys=$(jq -r 'select(.status == 200) | .key // empty' <<<"$lines" | sort -u | wc -l)
    twice=$(jq -r 'select(.result == "miss") | .key' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(($(upstream_fetches) - before))
    missed=$(($(misses) - missed))
    echo "  requests $(wc -l <<<"$lines"), objects $keys, misses $missed, upstream requests $fetched (redirects included; $(( ($(upstream_bytes) - bytes) / 1024 )) KB)"
    # Every object (documents, pages, artefacts) fetched once, however many clients asked.
    [ "$keys" -gt 0 ] && [ "$twice" = 0 ] && [ "$missed" = "$keys" ]
    check $? "galaxy: one upstream fetch per object under $PARALLEL parallel installs"
    ;;

  min-age)
    on_client "$DIR" "http://$HOST:$PORT/held/galaxy/" "$UPSTREAM/" "$HELD" "$HELD_DAYS" "$DENY" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 server=$2 upstream=$3 held=$4 days=$5 deny=$6 lock=$7
host=${server#*://} && host=${host%%[:/]*}
ns=${held%%.*} name=${held#*.}
cd "$base"
# From upstream's own pages: its newest release, and the newest created before the cutoff.
read -r newest expected newest_at < <("$base/venv/bin/python" - "$upstream" "$ns" "$name" "$days" <<'PY'
import datetime, json, sys, urllib.parse, urllib.request
from packaging.version import InvalidVersion, Version
def version(text):
    try:
        return Version(text)
    except InvalidVersion:  # semver pre-releases packaging cannot read: never picked anyway
        return None
upstream, ns, name, days = sys.argv[1:]
url = urllib.parse.urljoin(upstream, f"api/v3/collections/{ns}/{name}/versions/?limit=100")
found = []
while url:
    page = json.load(urllib.request.urlopen(url))
    found += [(version(v["version"]), v["created_at"]) for v in page["data"]]
    url = page["links"]["next"] and urllib.parse.urljoin(upstream, page["links"]["next"])
cutoff = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=int(days))
releases = [(v, at) for v, at in found if v is not None and not v.is_prerelease]
newest = max(releases)
old = max(v for v, at in releases if datetime.datetime.fromisoformat(at.replace("Z", "+00:00")) < cutoff)
print(newest[0], old, newest[1])
PY
)
work=$base/work-held
if [ -d "$work" ]; then rm -r -- "$work"; fi
env http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy="$host"   ANSIBLE_HOME="$work/home" ANSIBLE_GALAXY_CACHE_DIR="$work/home/galaxy_cache"   flock "$lock" "$base/venv/bin/ansible-galaxy" collection install --no-cache --server "$server"   -p "$work/collections" "$held" >held.log 2>&1 || { tail -20 held.log; exit 1; }
got=$(jq -r .collection_info.version "$work/collections/ansible_collections/$ns/$name/MANIFEST.json")
rm -r -- "$work"
echo "  $held: upstream's newest $newest (created $newest_at); expected with ${days}d $expected; installed $got"
fail=0
[ "$got" = "$expected" ] || fail=1
# Every version the cache's pages list, following its links.
listed=$(url="${server}api/v3/collections/$ns/$name/versions/?limit=100"
  while [ -n "$url" ] && [ "$url" != null ]; do
    page=$(curl -fsS "$url") && jq -r '.data[].version' <<<"$page"
    url=$(jq -r '.links.next' <<<"$page")
    case $url in /*) url="${server%%/held/*}$url" ;; esac
  done)
count=$(grep -c . <<<"$listed")
echo "  the cache's pages list $count versions"
artefact() { # <ns> <name> <version>
  curl -s -o /dev/null -w '%{http_code}'     "${server}api/v3/plugin/ansible/content/published/collections/artifacts/$1-$2-$3.tar.gz"
}
if [ "$newest" != "$expected" ]; then
  doc=$(curl -s -o /dev/null -w '%{http_code}' "${server}api/v3/collections/$ns/$name/versions/$newest/")
  file=$(artefact "$ns" "$name" "$newest")
  echo "  the held $newest: document $doc, artefact $file; listed: $(grep -cx "$newest" <<<"$listed" || true)"
  [ "$doc" = 404 ] && [ "$file" = 404 ] && ! grep -qx "$newest" <<<"$listed" || fail=1
else
  echo "  upstream's newest is older than ${days}d: nothing of $held to hold today"
fi
d_fqcn=${deny%%:*} d_version=${deny#*:}
file=$(artefact "${d_fqcn%%.*}" "${d_fqcn#*.}" "$d_version")
echo "  the denied $deny: artefact $file"
[ "$file" = 403 ] || fail=1
if [ "$d_fqcn" = "$held" ] && grep -qx "$d_version" <<<"$listed"; then echo "  $d_version is listed"; fail=1; fi
exit "$fail"
EOF
    check $? "galaxy: min_age and deny: the newest release old enough installed, the held and denied versions refused and unlisted"
    ;;

  extras)
    after=$(upstream_fetches)
    on_client "$DIR" "$SERVER" <<'EOF'
set -u
base=$HOME/$1 server=$2
host=${server#*://} && host=${host%%[:/]*}
fail=0
root=$(curl -fsS "${server}api/")
echo "  the API root: $root"
[ "$(jq -c '.available_versions | keys' <<<"$root")" = '["v3"]' ] || fail=1
out=$(env http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy="$host" ANSIBLE_HOME="$base/home-role" \
  "$base/venv/bin/ansible-galaxy" role install --server "$server" -p "$base/roles" geerlingguy.docker 2>&1)
echo "  role install: $(grep -o "requires API versions[^.]*" <<<"$out" | head -1)"
grep -q "requires API versions 'v1'" <<<"$out" || { echo "$out" | tail -5; fail=1; }
exit "$fail"
EOF
    check $? "galaxy: the API root offers v3 alone, and role install says so"
    on_client "$DIR" "$SERVER" "$UPSTREAM" "$COLLECTIONS" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 server=$2 upstream=$3 collections=$4 lock=$5
host=${server#*://} && host=${host%%[:/]*}
cd "$base"
for d in dl-direct dl-cache; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
ANSIBLE_HOME=$base/home-dl flock "$lock" "$base/venv/bin/ansible-galaxy" collection download --no-cache \
  --server "$upstream/" -p dl-direct $collections >dl-direct.log 2>&1 || { tail -20 dl-direct.log; exit 1; }
# shellcheck disable=SC2086 # the collection list splits on purpose
env http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy="$host" ANSIBLE_HOME="$base/home-dl" \
  flock "$lock" "$base/venv/bin/ansible-galaxy" collection download --no-cache --server "$server" -p dl-cache \
  $collections >dl-cache.log 2>&1 || { tail -20 dl-cache.log; exit 1; }
(cd dl-direct && sha256sum ./*.tar.gz) >dl-direct.sha256
(cd dl-cache && sha256sum ./*.tar.gz) >dl-cache.sha256
cmp -s dl-direct.sha256 dl-cache.sha256 || { diff dl-direct.sha256 dl-cache.sha256; exit 1; }
echo "  $(wc -l <dl-cache.sha256) artefacts downloaded through the cache, equal to upstream's"
for d in dl-direct dl-cache; do rm -r -- "$d"; done
EOF
    check $? "galaxy: collection download through the cache gives upstream's artefacts byte for byte"
    # An artefact before its version's document: the cache reads the document to verify it, and
    # a client's request for the document is then a hit.
    on_client "$SERVER" "$LONE" <<'EOF' >"$E2E_OUT/galaxy-lone.txt"
set -euo pipefail
server=$1 lone=$2
fqcn=${lone%%:*} version=${lone#*:}
ns=${fqcn%%.*} name=${fqcn#*.}
path="api/v3/plugin/ansible/content/published/collections/artifacts/$ns-$name-$version.tar.gz"
curl -fsS "$server$path" | sha256sum | cut -d' ' -f1
EOF
    ok=$?
    sum=$(head -1 "$E2E_OUT/galaxy-lone.txt")
    before=$(upstream_fetches)
    detail=$(on_client "$SERVER" "$LONE" <<'EOF'
set -euo pipefail
server=$1 lone=$2
fqcn=${lone%%:*} version=${lone#*:}
curl -fsS "${server}api/v3/collections/${fqcn%%.*}/${fqcn#*.}/versions/$version/"
EOF
    )
    named=$(jq -r '.artifact.sha256' <<<"$detail")
    link=$(jq -r '.download_url' <<<"$detail")
    echo "  $LONE: artefact $sum, its document names $named; download_url $link"
    hit=$(upstream_fetches)
    on_cache=${link#"$SERVER"}
    good=1
    if [ "$ok" = 0 ] && [ "$sum" = "$named" ] && [ "$hit" = "$before" ] && [ "$on_cache" != "$link" ]; then
      good=0
    fi
    check "$good" "galaxy: an artefact fetched first is verified by its version's document, then a hit for clients, its download_url on the cache"
    after=$(upstream_fetches)
    on_client "$SERVER" <<'EOF'
set -u
server=$1
roles=$(curl -s -o /dev/null -w '%{http_code}' "${server}api/v1/roles/?owner__username=geerlingguy&name=docker")
search=$(curl -s -o /dev/null -w '%{http_code}' "${server}api/v3/plugin/ansible/search/collection-versions/")
top=$(curl -s -o /dev/null -w '%{http_code}' "$server")
write=$(curl -s -o /dev/null -w '%{http_code}' -X POST --data x "${server}api/v3/artifacts/collections/")
echo "  v1 roles: $roles, search: $search, the server's root: $top, POST: $write"
[ "$roles" = 404 ] && [ "$search" = 404 ] && [ "$top" = 404 ] && [ "$write" = 405 ]
EOF
    ok=$?
    [ "$ok" = 0 ] && [ "$(upstream_fetches)" = "$after" ]
    check $? "galaxy: 404 outside the layout and 405 for a write, without asking upstream"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "galaxy: $E2E_UNIT uninstalled"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
