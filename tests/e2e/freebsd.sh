#!/usr/bin/env bash
# The freebsd cache with the real client: pkg (FreeBSD's package manager), built for Linux from its
# release tarball (it is portable C; its own CI builds it on Ubuntu), run on the client with the
# FreeBSD ABI named (`-o ABI=...`), signature checking on (the project's fingerprint), against
# pkg.FreeBSD.org directly and through the cache. Its own unit on the server, so it runs beside
# the other e2e caches. pkg needs root (its directories must be root's), so it runs under sudo.
#   setup     installs the binary as unit E2E_FREEBSD_UNIT with its own user, configuration (one
#             freebsd cache: pkg.FreeBSD.org's tree under /freebsd, its host as an alias for proxy
#             mode) and data directory, plain HTTP on E2E_FREEBSD_PORT; starts it on an empty store.
#   client    builds pkg E2E_FREEBSD_PKG_VERSION on the client (its tarball's SHA-256 checked),
#             once; writes the fingerprint file.
#   install   for each repository (ports `latest` of FreeBSD 14, the base system's `base_latest`
#             of FreeBSD 15): `pkg update` and `pkg fetch -d` of its set straight from
#             pkg.FreeBSD.org, then through the cache cold, then warm in fresh directories
#             (nothing fetched upstream); the packages identical in all three.
#   update    `pkg update` on the warm run's catalogue within the TTL (nothing upstream), then past
#             it: meta.conf and the catalogue revalidated (conditional requests, no bytes),
#             answered 304 to pkg, which says it is up to date.
#   proxy     pkg with the upstream's own http:// URL and HTTP_PROXY set to the cache: the same
#             entries, nothing fetched upstream.
#   edges     curl: HEAD of a package, If-Modified-Since on the catalogue (304), a directory
#             listing and `meta` refused (404), a write refused (405), none asking upstream.
#   parallel  the store emptied, the catalogue fetched once, then E2E_FREEBSD_PARALLEL pkg
#             processes at once, each `pkg fetch -U -d` of the parallel set into its own
#             directories, cold: upstream fetches counted against the objects.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user); deletes the
#             client's run directories (the pkg build is kept unless E2E_FREEBSD_KEEP_PKG=0).
# Needs sudo on both hosts and a C toolchain on the client. Usage: freebsd.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_FREEBSD_UNIT:-cachedaddy-freebsd}
E2E_ADMIN=${E2E_FREEBSD_ADMIN:-127.0.0.1:28257}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_FREEBSD_PORT:-18257}
HOST=${E2E_FREEBSD_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_FREEBSD_CLIENT_DIR:-e2e-freebsd} # on the client, under its home
UPSTREAM=${E2E_FREEBSD_UPSTREAM:-https://pkg.FreeBSD.org}
# pkg, built from its release tarball.
PKG_VERSION=${E2E_FREEBSD_PKG_VERSION:-2.9.4}
PKG_SHA256=${E2E_FREEBSD_PKG_SHA256:-a565406cbf7e9290f2bb3c2fd3c1ada9084a8064241527c8f4a1fd98a894f118}
# The fingerprint FreeBSD's /usr/share/keys/pkg/trusted/pkg.freebsd.org.2013102301 holds.
FINGERPRINT=${E2E_FREEBSD_FINGERPRINT:-b0170035af3acc5f3f3ae1859dc717101b4e6c1d0a794ad554928ca0cbb2f438}
# Each repository: <ABI> <OSVERSION> <branch> <packages...>, separated by `;`.
REPOS=${E2E_FREEBSD_REPOS:-FreeBSD:14:amd64 1404000 latest jq curl tmux; FreeBSD:15:amd64 1500000 base_latest FreeBSD-zstd FreeBSD-libucl}
FIRST=${REPOS%%;*}
# The set the parallel runs fetch, cold, from the first repository.
PARALLEL_SET=${E2E_FREEBSD_PARALLEL_SET:-git rsync}
PARALLEL=${E2E_FREEBSD_PARALLEL:-16}
# Long enough that each warm run follows its cold run within it (pkg 2.9.4 takes about two minutes
# to load the ports catalogue into its database, on a client of 8 cores); `update` waits it out.
INDEX_TTL=${E2E_FREEBSD_INDEX_TTL:-420}
DATA=/var/lib/$E2E_UNIT

upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="freebsd"'
}

upstream_bytes() {
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="freebsd"'
}

# Runs pkg on the client in run directory <run> (root's: its database, cache and repository
# file), its one repository named FreeBSD at <url>; prints its output's last lines and the time.
# <pkg arguments> are passed as they are, `@out` standing for the run's output directory; extra
# environment (HTTP_PROXY) as E=V before them.
pkg_run() { # <run> <url> <abi> <osversion> [VAR=value...] <pkg arguments...>
  on_client "$DIR" "$FINGERPRINT" "$@" <<'EOF'
set -uo pipefail
base=$HOME/$1 fingerprint=$2 run=$3 url=$4 abi=$5 osversion=$6
shift 6
env=()
while [ $# -gt 0 ] && [[ $1 == *=* ]]; do env+=("$1"); shift; done
r=$base/runs/$run
args=()
for arg in "$@"; do args+=("${arg//@out/$r/out}"); done
sudo install -d -m 0755 -o root -g root "$base/runs" "$r" "$r/repos" "$r/db" "$r/cache" "$r/out" \
  "$r/keys" "$r/keys/trusted" "$r/keys/revoked"
printf 'function: "sha256"\nfingerprint: "%s"\n' "$fingerprint" |
  sudo tee "$r/keys/trusted/pkg.freebsd.org.2013102301" >/dev/null
printf 'FreeBSD: {\n  url: "%s",\n  mirror_type: "none",\n  signature_type: "fingerprints",\n  fingerprints: "%s",\n  enabled: yes\n}\n' \
  "$url" "$r/keys" | sudo tee "$r/repos/FreeBSD.conf" >/dev/null
start=$(date +%s.%N)
rc=0
(cd "$r" && sudo env TMPDIR="$r" "${env[@]}" "$base/pkg/inst/sbin/pkg" -o ABI="$abi" -o OSVERSION="$osversion" \
  -o PKG_DBDIR="$r/db" -o PKG_CACHEDIR="$r/cache" -o REPOS_DIR="$r/repos" -o ASSUME_ALWAYS_YES=yes \
  "${args[@]}") >"$base/$run.log" 2>&1 || rc=$?
end=$(date +%s.%N)
printf '  %s: pkg %s: %.1f s, exit %s, %s packages in out/\n' "$run" "$*" "$(echo "$end - $start" | bc)" "$rc" \
  "$(sudo find "$r/out" -name '*.pkg' | wc -l)"
grep -E '^pkg:|[Ee]rror:|mismatch|[Ss]ignature|[Ff]ingerprint|up to date|[Uu]nable' "$base/$run.log" | sed 's/^/    /' | head -8 || true
exit "$rc"
EOF
}

# Deletes a run directory, so the run starts with no catalogue and no packages.
clean_run() { # <run>
  on_client "$DIR" "$1" <<'EOF'
r=$HOME/$1/runs/$2
if sudo test -d "$r"; then sudo rm -r --one-file-system -- "$r"; fi
EOF
}

# The SHA-256 of every package a run fetched, by its path below out/.
# The cache keys this cache's access lines named before a time (`@<epoch>`), sorted.
keys_before() {
  on_server "$E2E_UNIT" "$1" <<'EOF'
journalctl -u "$1" --until "$2" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy::access") | .fields.key // empty' | sort -u || true
EOF
}

hashes() { # <run>
  on_client "$DIR" "$1" <<'EOF'
cd "$HOME/$1/runs/$2/out" && sudo find . -name '*.pkg' -exec sha256sum {} + | sort -k2
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$INDEX_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 upstream=$6 ttl=$7
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
upstream_host=$(echo "$upstream" | sed -E 's#^https?://([^/:]+).*#\1#')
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
max_connections = 512

[[cache]]
name = "freebsd"
type = "freebsd"
hosts = ["$host", "$upstream_host"]
index_ttl = "${ttl}s"

[[cache.repository]]
path = "/freebsd"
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
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy freebsd end-to-end cache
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
sudo systemctl stop "$unit"
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
EOF
    ok=$?
    wait_ready
    check "$ok" "freebsd: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$PKG_VERSION" "$PKG_SHA256" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 sha256=$3
mkdir -p "$base/pkg"
cd "$base/pkg"
if [ -x inst/sbin/pkg ] && [ "$(inst/sbin/pkg -v)" = "$version" ]; then
  echo "  pkg $version already built"; exit 0
fi
# The Linux build dependencies pkg's own CI installs (less its test tools).
sudo DEBIAN_FRONTEND=noninteractive apt-get -yq --no-install-recommends install \
  build-essential pkg-config m4 bc libsqlite3-dev libbsd-dev libarchive-dev libssl-dev liblzma-dev \
  liblua5.2-dev liblzo2-dev libattr1-dev libacl1-dev zlib1g-dev libbz2-dev >/dev/null
curl -fsSLo "pkg-$version.tar.gz" "https://github.com/freebsd/pkg/archive/refs/tags/$version.tar.gz"
echo "$sha256  pkg-$version.tar.gz" | sha256sum -c --quiet
for old in "pkg-$version" build inst; do
  if [ -e "$old" ]; then rm -r --one-file-system -- "$old"; fi
done
tar xzf "pkg-$version.tar.gz"
mkdir build
cd build
flock /tmp/cachedaddy-client.lock "../pkg-$version/configure" --prefix="$base/pkg/inst" >configure.log 2>&1
flock /tmp/cachedaddy-client.lock make -j4 >make.log 2>&1
make install >install.log 2>&1
echo "  built pkg $("$base/pkg/inst/sbin/pkg" -v)"
EOF
    check $? "freebsd: pkg $PKG_VERSION built on the client"
    ;;

  install)
    IFS=';' read -r -a repos <<<"$REPOS"
    for repo in "${repos[@]}"; do
      read -r abi osversion branch set <<<"$repo"
      # shellcheck disable=SC2086 # the set, one argument each
      for run in direct cold warm; do
        name="install-$branch-$run"
        if [ "$run" = direct ]; then url="$UPSTREAM/\${ABI}/$branch"; else url="$BASE/freebsd/\${ABI}/$branch"; fi
        clean_run "$name"
        before=$(upstream_requests)
        pkg_run "$name" "$url" "$abi" "$osversion" update
        ok=$?
        pkg_run "$name" "$url" "$abi" "$osversion" fetch -U -d -o @out $set
        ok=$((ok + $?))
        fetched=$(($(upstream_requests) - before))
        echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
        check "$ok" "freebsd: pkg update and fetch of $set from $abi/$branch, $run"
        case $run in
          cold) if [ "$fetched" -gt 0 ]; then ok=0; else ok=1; fi
            check "$ok" "freebsd: the cold run of $branch went through the cache ($fetched upstream)" ;;
          warm) if [ "$fetched" = 0 ]; then ok=0; else ok=1; fi
            check "$ok" "freebsd: the warm run of $branch fetched nothing upstream ($fetched)" ;;
        esac
      done
      direct=$(hashes "install-$branch-direct")
      cold=$(hashes "install-$branch-cold")
      warm=$(hashes "install-$branch-warm")
      echo "  $(echo "$direct" | grep -c .) packages; first: $(echo "$direct" | head -1)"
      [ -n "$direct" ] && [ "$direct" = "$cold" ] && [ "$cold" = "$warm" ]
      check $? "freebsd: the $branch packages through the cache, cold and warm, equal pkg.FreeBSD.org's"
    done
    ;;

  update)
    read -r abi osversion branch _ <<<"$FIRST"
    url="$BASE/freebsd/\${ABI}/$branch"
    run="install-$branch-warm"
    before=$(upstream_requests)
    pkg_run "$run" "$url" "$abi" "$osversion" update
    ok=$?
    on_client "$DIR" "$run" <<'EOF'
grep -q 'up to date' "$HOME/$1/$2.log"
EOF
    uptodate=$?
    fetched=$(($(upstream_requests) - before))
    if [ "$ok" = 0 ] && [ "$uptodate" = 0 ] && [ "$fetched" = 0 ]; then ok=0; else ok=1; fi
    check "$ok" "freebsd: pkg update within the TTL: up to date, nothing upstream ($fetched)"
    echo "  waiting ${INDEX_TTL}s + 5s for the catalogue to expire"
    sleep $((INDEX_TTL + 5))
    since=$(server_now)
    before=$(upstream_requests)
    bytes=$(upstream_bytes)
    pkg_run "$run" "$url" "$abi" "$osversion" update
    ok=$?
    fetched=$(($(upstream_requests) - before))
    grown=$(($(upstream_bytes) - bytes))
    on_client "$DIR" "$run" <<'EOF'
grep -q 'up to date' "$HOME/$1/$2.log"
EOF
    uptodate=$?
    lines=$(access_since "$since" | jq -c 'select(.cache == "freebsd")')
    echo "  access lines:"; jq -r '"    \(.result) \(.status) \(.path)"' <<<"$lines"
    echo "  upstream requests: $fetched, upstream bytes: $grown"
    [ "$ok" = 0 ] && [ "$uptodate" = 0 ] && [ "$fetched" -ge 2 ] && [ "$grown" = 0 ]
    check $? "freebsd: pkg update past the TTL: meta.conf and the catalogue revalidated without a body, pkg up to date"
    ;;

  proxy)
    read -r abi osversion branch set <<<"$FIRST"
    clean_run "proxy-$branch"
    since=$(server_now)
    before=$(upstream_requests)
    bytes=$(upstream_bytes)
    upstream_http=${UPSTREAM/#https:\/\//http://}
    # shellcheck disable=SC2086 # the set, one argument each
    pkg_run "proxy-$branch" "$upstream_http/\${ABI}/$branch" "$abi" "$osversion" "HTTP_PROXY=$BASE/" update &&
      pkg_run "proxy-$branch" "$upstream_http/\${ABI}/$branch" "$abi" "$osversion" "HTTP_PROXY=$BASE/" \
        fetch -U -d -o @out $set
    ok=$?
    fetched=$(($(upstream_requests) - before))
    grown=$(($(upstream_bytes) - bytes))
    lines=$(access_since "$since" | jq -c 'select(.cache == "freebsd")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    # The keys the cache held before this step: a request through the proxy for one of them must
    # not miss. Upstream may publish a new build meanwhile (meta.conf revalidated with a body);
    # its new packages are misses under new names, which is right.
    held=$(keys_before "$since")
    shared=$(jq -r 'select(.result == "hit") | .key' <<<"$lines" | wc -l)
    remissed=$(jq -r 'select(.result == "miss") | .key' <<<"$lines" | sort -u | comm -12 - <(echo "$held") | wc -l)
    echo "  upstream requests: $fetched, bytes: $grown; hits on entries cached through the cache's own URL: $shared; misses on a key already held: $remissed"
    check "$ok" "freebsd: pkg update and fetch through HTTP_PROXY, packages verified by pkg"
    [ "$shared" -gt 0 ] && [ "$remissed" = 0 ]
    check $? "freebsd: pkg through HTTP_PROXY reached the entries already cached ($shared hits, $remissed misses on a held key)"
    ;;

  edges)
    read -r abi _ branch _ <<<"$FIRST"
    before=$(upstream_requests)
    on_client "$DIR" "$BASE/freebsd/$abi/$branch" "install-$branch-cold" <<'EOF'
set -uo pipefail
repo=$2 run=$HOME/$1/runs/$3
fail=0
expect() { # <want> <what> <curl arguments...>
  local want=$1 what=$2; shift 2
  local got
  got=$(curl -s -o /dev/null -w '%{http_code}' "$@")
  echo "  $what: $got"
  [ "$got" = "$want" ] || fail=1
}
package=$(cd "$run/out" && sudo find . -name '*.pkg' | head -1 | sed 's#^\./##')
expect 200 "HEAD $package" -I "$repo/$package"
modified=$(curl -sI "$repo/data.pkg" | sed -n 's/^last-modified: //Ip' | tr -d '\r')
expect 304 "data.pkg with If-Modified-Since: $modified" -H "If-Modified-Since: $modified" "$repo/data.pkg"
expect 304 "meta.conf with the same If-Modified-Since" -H "If-Modified-Since: $modified" "$repo/meta.conf"
expect 404 "the directory listing" "$repo/"
expect 404 "meta" "$repo/meta"
expect 405 "a POST" -X POST "$repo/meta.conf"
exit "$fail"
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    [ "$ok" = 0 ] && [ "$fetched" = 0 ]
    check $? "freebsd: HEAD, If-Modified-Since, refusals; nothing asked upstream ($fetched)"
    ;;

  parallel)
    on_server "$E2E_UNIT" <<'EOF'
set -eu
unit=$1
sudo systemctl stop "$unit"
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
EOF
    wait_ready
    read -r abi osversion branch _ <<<"$FIRST"
    url="$BASE/freebsd/\${ABI}/$branch"
    # One catalogue, fetched once through the cache, copied to every run.
    clean_run par-template
    pkg_run par-template "$url" "$abi" "$osversion" update
    check $? "freebsd: the parallel runs' catalogue fetched through the cache"
    since=$(server_now)
    before=$(upstream_requests)
    on_client "$DIR" "$PARALLEL" "$abi" "$osversion" "$PARALLEL_SET" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 abi=$3 osversion=$4 set=$5
for i in $(seq 1 "$n"); do
  r=$base/runs/par-$i
  if sudo test -d "$r"; then sudo rm -r -- "$r"; fi
  sudo cp -a "$base/runs/par-template" "$r"
  sudo sed -i "s#par-template#par-$i#" "$r/repos/FreeBSD.conf"
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  r=$base/runs/par-$i
  # shellcheck disable=SC2086 # the set, one argument each
  (cd "$r" && flock -s /tmp/cachedaddy-client.lock sudo env TMPDIR="$r" "$base/pkg/inst/sbin/pkg" -o ABI="$abi" \
    -o OSVERSION="$osversion" -o PKG_DBDIR="$r/db" -o PKG_CACHEDIR="$r/cache" -o REPOS_DIR="$r/repos" \
    -o ASSUME_ALWAYS_YES=yes fetch -U -d -o "$r/out" $set) >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold pkg fetch: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
first=$(cd "$base/runs/par-1/out" && sudo find . -name '*.pkg' -exec sha256sum {} + | sort -k2)
for i in $(seq 1 "$n"); do
  these=$(cd "$base/runs/par-$i/out" && sudo find . -name '*.pkg' -exec sha256sum {} + | sort -k2)
  [ -n "$these" ] && [ "$these" = "$first" ] || { echo "  run $i differs or fetched nothing"; fail=1; }
  grep -E '^pkg:|mismatch|[Uu]nable' "$base/par-$i.log" | sed "s/^/    run $i: /" | head -3 || true
done
echo "  each run: $(echo "$first" | grep -c .) packages, identical"
exit "$fail"
EOF
    check $? "freebsd: $PARALLEL parallel pkg fetches succeeded with identical packages"
    after=$(upstream_requests)
    lines=$(access_since "$since" | jq -c 'select(.cache == "freebsd")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    revalidated=$(jq -r 'select(.result == "revalidated" or .result == "refreshed") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses, revalidations $revalidated"
    [ "$((after - before))" = "$((distinct + revalidated))" ] && [ "$misses" = "$distinct" ] && [ "$distinct" -gt 0 ]
    check $? "freebsd: one upstream fetch per object under $PARALLEL parallel pkg runs"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  $unit stopped and disabled, $data deleted"
EOF
    check $? "freebsd: $E2E_UNIT stopped and its data deleted"
    on_client "$DIR" "${E2E_FREEBSD_KEEP_PKG:-1}" <<'EOF'
base=$HOME/$1 keep=$2
if sudo test -d "$base/runs"; then sudo rm -r --one-file-system -- "$base/runs"; fi
for f in "$base"/*.log; do [ -e "$f" ] && rm -- "$f"; done
if [ "$keep" = 0 ] && [ -d "$base/pkg" ]; then rm -r --one-file-system -- "$base/pkg"; fi
rmdir -- "$base" 2>/dev/null || true
echo "  client run directories deleted"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "freebsd: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
