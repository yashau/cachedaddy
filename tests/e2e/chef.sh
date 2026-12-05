#!/usr/bin/env bash
# A Chef Supermarket through the cache with the real Berkshelf (and knife and a Policyfile's
# `chef-cli install`): the `chef` protocol under /chef (a Berksfile's `source "<cache>/chef"`).
# Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_CHEF_UNIT with its own user, configuration and
#             data directory; plain HTTP on E2E_CHEF_PORT; starts it on an empty store.
#   client    installs Berkshelf E2E_CHEF_BERKSHELF, knife E2E_CHEF_KNIFE and chef-cli
#             E2E_CHEF_CLI from rubygems.org into their own GEM_HOME (Ruby from the system).
#   direct    `berks install` of E2E_CHEF_COOKBOOKS (cookbooks with dependencies, one with a
#             version constraint) in an empty Berkshelf from E2E_CHEF_UPSTREAM: the lockfile's
#             graph and every cookbook's files every run through the cache must match.
#   fresh     restarts the unit on an empty store.
#   cold      the same `berks install` through the cache in an empty Berkshelf: the same graph
#   warm      and files as direct. warm asks nothing upstream.
#   paths     the protocol's edges with curl: the universe's links all the cache's, each archive
#             the cold run read equal byte for byte to upstream's (through its redirect), a
#             version by underscores equal to the same by dots, a HEAD, a missing cookbook
#             (404), a path outside the API (404, never asked upstream), a write (405).
#   knife     `knife supermarket download` of one cookbook through the cache: the archive equal
#             to the cache's for that version.
#   policy    `chef-cli install` of a Policyfile whose default source is the cache: the lock's
#             cookbook versions and identifiers equal to the same Policyfile resolved directly.
#   parallel  on an empty store, E2E_CHEF_PARALLEL `berks install` runs at once, each in its own
#             Berkshelf: every resource fetched upstream once.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user); deletes the
#             client's scratch directory.
# Needs sudo on the server. Usage: chef.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CHEF_UNIT:-cachedaddy-chef}
E2E_ADMIN=${E2E_CHEF_ADMIN:-127.0.0.1:28258}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CHEF_PORT:-18258}
HOST=${E2E_CHEF_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/chef"
UPSTREAM=${E2E_CHEF_UPSTREAM:-https://supermarket.chef.io}
DIR=${E2E_CHEF_CLIENT_DIR:-e2e-chef} # on the client, under its home
BERKSHELF=${E2E_CHEF_BERKSHELF:-8.1.31}
KNIFE=${E2E_CHEF_KNIFE:-19.0.153}
CHEF_CLI=${E2E_CHEF_CLI:-6.1.42}
# One Berksfile line per cookbook: `name` or `name constraint`.
COOKBOOKS=${E2E_CHEF_COOKBOOKS:-'chef-client
apache2
jenkins
postgresql
git
haproxy
apt ~> 7.5.0'}
# The cookbook `knife` downloads and the Policyfile runs (its default recipe, with its dependencies).
ONE=${E2E_CHEF_ONE:-chef-client}
PARALLEL=${E2E_CHEF_PARALLEL:-16}
# A lock on the client that memory-heavy runs of every script share.
CLIENT_LOCK=${E2E_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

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
  jq -r '[.method, (.path | sub("^/chef"; "") | sub("/cookbooks/[^/]+"; "/cookbooks/<c>") | sub("/versions/[^/]+"; "/versions/<v>")), .status, .result] | map(tostring) | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# The client's environment: the gems' own GEM_HOME first on PATH.
ENVIRONMENT='base=$HOME/$1
export GEM_HOME=$base/gems PATH=$base/gems/bin:$PATH CHEF_LICENSE=accept-no-persist'

# One `berks install` on the client, in the empty Berkshelf $1/<run>: the cookbooks against the
# source $2. Prints `TIME <s>`, then `GRAPH <line>` for each line of the lockfile's graph and
# `COOKBOOK <name-version> <sha256 of its files>` for each cookbook installed.
RUN=$ENVIRONMENT'
source=$2 run=$3 cookbooks=$4
if [ -d "$base/$run" ]; then rm -r -- "$base/$run"; fi
mkdir -p "$base/$run"
cd "$base/$run"
{
  printf "source \"%s\"\n\n" "$source"
  while read -r name constraint; do
    if [ -n "$constraint" ]; then printf "cookbook \"%s\", \"%s\"\n" "$name" "$constraint"
    else printf "cookbook \"%s\"\n" "$name"; fi
  done <<<"$cookbooks"
} >Berksfile
export BERKSHELF_PATH=$base/$run/berkshelf
start=$(date +%s.%N)
berks install >install.log 2>&1
status=$?
end=$(date +%s.%N)
if [ "$status" != 0 ]; then echo "berks install FAILED ($status):"; tail -15 install.log; exit 1; fi
printf "TIME %.1f\n" "$(echo "$end - $start" | bc)"
sed -n "/^GRAPH/,\$p" Berksfile.lock | tail -n +2 | grep . | sed "s/^/GRAPH /"
for cookbook in berkshelf/cookbooks/*/; do
  name=$(basename "$cookbook")
  sum=$(cd "$cookbook" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c1-16)
  echo "COOKBOOK $name $sum"
done
'

run() { # <source> <run>: one berks install, its lines in $E2E_OUT/chef-<run>.txt
  printf '%s' "$RUN" | on_client "$DIR" "$1" "$2" "$COOKBOOKS" >"$E2E_OUT/chef-$2.txt"
}

lines_of() { grep -E "^($2) " "$1"; }

# Compares a run's lockfile graph and cookbooks with the direct run's.
compare() { # run-output direct-output
  if diff <(lines_of "$1" 'GRAPH|COOKBOOK') <(lines_of "$2" 'GRAPH|COOKBOOK') >/dev/null; then
    echo "  $(grep -c '^COOKBOOK' "$1") cookbooks with the same versions and files as direct"
    [ "$(grep -c '^COOKBOOK' "$1")" -gt 0 ]
  else
    echo "  differs from direct:"
    diff <(lines_of "$1" 'GRAPH|COOKBOOK') <(lines_of "$2" 'GRAPH|COOKBOOK') | sed 's/^/    /'
    return 1
  fi
}

cache_block() { # [extra lines]
  printf '[[cache]]\nname = "chef"\ntype = "chef"\nhosts = ["%s"]\npath_prefix = "/chef"\nupstream = "%s"\n%s\n\n' "$HOST" "$UPSTREAM" "${1:-}"
}

# Writes the unit's configuration with the cache block given and restarts it, its store kept.
configure() { # <cache block>
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$1" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 caches=$4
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
Description=cachedaddy Chef Supermarket end-to-end cache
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
    configure "$(cache_block)" || ok=1
    fresh_store || ok=1
    check "$ok" "chef: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$BERKSHELF" "$KNIFE" "$CHEF_CLI" "$CLIENT_LOCK" <<EOF
set -euo pipefail
$ENVIRONMENT
berkshelf=\$2 knife=\$3 chef_cli=\$4 lock=\$5
mkdir -p "\$base"
# Native extensions build on the client: one heavy step at a time.
exec 9>"\$lock"
flock 9
for gem in "berkshelf:\$berkshelf" "knife:\$knife" "chef-cli:\$chef_cli"; do
  name=\${gem%%:*} version=\${gem#*:}
  gem list -i "^\$name\$" -v "\$version" >/dev/null ||
    gem install --no-document "\$name" -v "\$version" >"\$base/gem-\$name.log" 2>&1
done
echo "  ruby \$(ruby -e 'print RUBY_VERSION'), berks \$(berks version), \$(knife --version 2>/dev/null | head -1), \$(chef-cli --version 2>/dev/null | head -1)"
EOF
    check $? "chef: Berkshelf $BERKSHELF, knife $KNIFE and chef-cli $CHEF_CLI on the client"
    ;;

  direct)
    run "$UPSTREAM" direct
    ok=$?
    grep '^TIME' "$E2E_OUT/chef-direct.txt" | sed 's/^/  /'
    echo "  $(grep -c '^COOKBOOK' "$E2E_OUT/chef-direct.txt") cookbooks: $(grep '^COOKBOOK' "$E2E_OUT/chef-direct.txt" | cut -d' ' -f2 | tr '\n' ' ')"
    [ "$(grep -c '^COOKBOOK' "$E2E_OUT/chef-direct.txt")" -gt 0 ] || ok=1
    check "$ok" "chef: berks install straight from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "chef: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    since=$(server_now)
    before=$(metrics | metric_sum http_client_request_duration_seconds_count)
    run "$BASE" "$step"
    ok=$?
    compare "$E2E_OUT/chef-$step.txt" "$E2E_OUT/chef-direct.txt" || ok=1
    after=$(metrics | metric_sum http_client_request_duration_seconds_count)
    lines=$(access_since "$since")
    printf '  %s, upstream requests %s (an archive is two: the 302, the file); requests by method, path, status and result:\n' \
      "$(grep '^TIME' "$E2E_OUT/chef-$step.txt" || echo 'no time')" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "chef: $step berks install through the cache equals direct"
    if [ "$step" = warm ]; then
      misses=$(jq -r 'select(.result != "hit") | .path' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "chef: warm asked nothing upstream (non-hits $misses, upstream requests $((after - before)))"
    else
      jq -r 'select(.path | endswith("/download")) | .path' <<<"$lines" | sort -u >"$E2E_OUT/chef-archives.txt"
    fi
    ;;

  paths)
    since=$(server_now)
    on_client "$BASE" "$UPSTREAM" "$(cat "$E2E_OUT/chef-archives.txt")" <<'EOF' >"$E2E_OUT/chef-paths.txt"
set -u
cache=$1 upstream=$2 archives=$3
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
universe=$(curl -s "$cache/universe")
entries=$(grep -o '"location_path":' <<<"$universe" | wc -l)
ours=$(grep -o "\"location_path\":\"$cache/api/v1\",\"download_url\":\"$cache/api/v1/cookbooks/" <<<"$universe" | wc -l)
echo "universe $((entries - ours)) of $entries versions not the cache's, $(grep -c "${upstream#*://}" <<<"$universe") upstream links"
same=0 differ=0
for path in $archives; do
  path=${path#/chef}
  if [ "$(curl -s "$cache$path" | sha256sum)" = "$(curl -sL "$upstream$path" | sha256sum)" ]; then
    same=$((same + 1)); else differ=$((differ + 1)); fi
done
echo "archives $same same, $differ differ"
first=$(echo "$archives" | head -1)
first=${first#/chef}
document=${first%/download}
version=${document##*/}
dots=$(curl -s "$cache$document" | sha256sum)
underscores=$(curl -s "$cache${document%/*}/${version//./_}" | sha256sum)
[ "$dots" = "$underscores" ] && echo "spellings same" || echo "spellings differ"
echo "file $(curl -s "$cache$document" | grep -c "\"file\":\"$cache$first\"")"
echo "head $(code -I "$cache$first")"
echo "missing $(code "$cache/api/v1/cookbooks/no-such-cookbook-e2e")"
echo "outside $(code "$cache/api/v1/search?q=apt")"
echo "write $(code -X POST "$cache/api/v1/cookbooks")"
EOF
    sed 's/^/  /' "$E2E_OUT/chef-paths.txt"
    lines=$(access_since "$since")
    summarise <<<"$lines"
    outside=$(jq -r 'select(.path == "/chef/api/v1/search") | .result' <<<"$lines")
    echo "  /api/v1/search's result: ${outside:-none}"
    n=$(wc -l <"$E2E_OUT/chef-archives.txt")
    expect=$(printf 'universe 0 of %s versions not the cache'"'"'s, 0 upstream links\narchives %s same, 0 differ\nspellings same\nfile 1\nhead 200\nmissing 404\noutside 404\nwrite 405' \
      "$(sed -n 's/^universe [0-9]* of \([0-9]*\) .*/\1/p' "$E2E_OUT/chef-paths.txt")" "$n")
    [ "$(cat "$E2E_OUT/chef-paths.txt")" = "$expect" ] && [ "$n" -gt 0 ] && [ "$outside" != miss ]
    check $? "chef: the universe's links all the cache's, $n archives equal upstream's; missing and outside 404, a write 405"
    ;;

  knife)
    since=$(server_now)
    on_client "$DIR" "$BASE" "$ONE" <<EOF >"$E2E_OUT/chef-knife.txt"
set -uo pipefail
$ENVIRONMENT
cache=\$2 one=\$3
work=\$base/knife
if [ -d "\$work" ]; then rm -r -- "\$work"; fi
mkdir -p "\$work"
cd "\$work"
# No configuration of its own: knife supermarket needs none but the site.
knife supermarket download "\$one" --supermarket-site "\$cache" -c /dev/null >knife.log 2>&1 || { tail -15 knife.log; exit 1; }
file=\$(ls -- *.tar.gz)
version=\${file#"\$one"-}; version=\${version%.tar.gz}
echo "DOWNLOADED \$file"
[ "\$(sha256sum <"\$file")" = "\$(curl -s "\$cache/api/v1/cookbooks/\$one/versions/\$version/download" | sha256sum)" ] && echo SAME
EOF
    ok=$?
    sed 's/^/  /' "$E2E_OUT/chef-knife.txt"
    summarise <<<"$(access_since "$since")"
    grep -qx SAME "$E2E_OUT/chef-knife.txt" || ok=1
    check "$ok" "chef: knife supermarket download of $ONE through the cache, the cache's archive"
    ;;

  policy)
    since=$(server_now)
    on_client "$DIR" "$BASE" "$UPSTREAM" "$ONE" <<EOF >"$E2E_OUT/chef-policy.txt"
set -uo pipefail
$ENVIRONMENT
cache=\$2 upstream=\$3 one=\$4
# The same Policyfile resolved from the upstream and from the cache, each with its own
# cookbook store: the lock's cookbook versions and identifiers (digests of the cookbooks' files).
for source in upstream cache; do
  url=\$upstream; [ "\$source" = cache ] && url=\$cache
  work=\$base/policy-\$source
  if [ -d "\$work" ]; then rm -r -- "\$work"; fi
  mkdir -p "\$work"
  cd "\$work"
  printf 'name "e2e"\ndefault_source :supermarket, "%s"\nrun_list "%s::default"\ncookbook "%s"\n' "\$url" "\$one" "\$one" >Policyfile.rb
  CHEF_CLI_HOME=\$work/home chef-cli install Policyfile.rb >install.log 2>&1 || { tail -15 install.log; exit 1; }
  ruby -rjson -e 'JSON.parse(File.read("Policyfile.lock.json"))["cookbook_locks"].sort.each { |n, l| puts "LOCK #{n} #{l["version"]} #{l["identifier"]}" }' >locks.txt
  sed "s/^/\$source /" locks.txt
done
cmp -s "\$base/policy-upstream/locks.txt" "\$base/policy-cache/locks.txt" && echo SAME
EOF
    ok=$?
    sed 's/^/  /' "$E2E_OUT/chef-policy.txt"
    summarise <<<"$(access_since "$since")"
    grep -qx SAME "$E2E_OUT/chef-policy.txt" || ok=1
    check "$ok" "chef: chef-cli install of a Policyfile through the cache locks what it locks directly"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    on_client "$DIR" "$BASE" "$PARALLEL" "$CLIENT_LOCK" "$RUN" "$COOKBOOKS" <<'EOF'
set -uo pipefail
dir=$1 server=$2 n=$3 lock=$4 runner=$5 cookbooks=$6
# Many Ruby processes at once: one such run at a time on the client.
exec 9>"$lock"
flock 9
base=$HOME/$dir
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do bash -c "$runner" -- "$dir" "$server" "p$i" "$cookbooks" >"$base/p$i.out" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold berks install runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
sets=$(for i in $(seq 1 "$n"); do grep -E '^(GRAPH|COOKBOOK)' "$base/p$i.out" | sha256sum | cut -c1-16; done | sort | uniq -c)
echo "  results: $sets"
[ "$(wc -l <<<"$sets")" = 1 ] || { fail=1; grep -h FAILED -A15 "$base"/p*.out | head -40; }
for i in $(seq 1 "$n"); do
  if [ -d "$base/p$i" ]; then rm -r -- "$base/p$i"; fi
  rm -f -- "$base/p$i.out"
done
exit "$fail"
EOF
    check $? "chef: $PARALLEL parallel cold berks install runs got the same cookbooks"
    lines=$(access_since "$since")
    echo "  requests by method, path, status and result:"; summarise <<<"$lines"
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sed 's#/versions/\([0-9]*\)_\([0-9]*\)_\([0-9]*\)$#/versions/\1.\2.\3#' | sort -u | wc -l)
    echo "  resources $distinct, fetched upstream $fetched"
    [ "$twice" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "chef: $PARALLEL parallel cold runs fetched each resource upstream once ($distinct)"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "chef: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -u
base=$HOME/$1
if [ -d "$base" ]; then rm -r -- "$base"; fi
echo "  deleted $base"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
