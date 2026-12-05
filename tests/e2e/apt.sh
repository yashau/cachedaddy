#!/usr/bin/env bash
# The apt cache with real clients: apt on the client host itself (Ubuntu), in Ubuntu and Debian
# containers under podman, against the Ubuntu and Debian archives, their security archives,
# PostgreSQL's and Docker's repositories, and a repository the client serves itself and
# republishes mid-test. Its own unit on the server, so it runs beside the other e2e caches.
#   setup      installs the binary as unit E2E_APT_UNIT with its own user, configuration (one
#              apt cache, every repository under its path, the upstream hosts as aliases for
#              proxy mode), a test CA and certificate for its TLS listener, and data directory;
#              plain HTTP on E2E_APT_PORT, HTTPS on E2E_APT_TLS_PORT; starts it on an empty store.
#   point      backs up the client's apt sources and lists (once) and points the sources at the
#              cache: `URIs: http://<server>:<port>/ubuntu`, `/ubuntu-security`.
#   update     `apt-get update` on the client, cold then warm; the warm run fetches nothing.
#   proxy      the original sources with `Acquire::http::Proxy` set to the cache, into a lists
#              directory of its own: the same entries, nothing fetched upstream.
#   https      the same over the TLS listener (`Acquire::https::CAInfo` trusts the test CA).
#   install    in a fresh Ubuntu container, `apt-get update` and `apt-get install` of the set,
#              cold, then in a second one warm (nothing fetched upstream); every .deb's sha256
#              against the archive's Packages index, and a few downloaded directly.
#   parallel   E2E_APT_PARALLEL Debian containers at once, each `apt-get update` and
#              `apt-get install --download-only` of the set, against the Debian archive cold:
#              upstream fetches counted against the objects.
#   debian     one more Debian container, warm: update, install, `apt-get source` and
#              `apt-get download`; nothing fetched upstream but the source files.
#   thirdparty PostgreSQL's and Docker's repositories with their own signed-by keys, fetched
#              from the vendors: update, `apt-get download` a package of each, checked against
#              its Packages entry.
#   keys       the signing keys PostgreSQL and Docker publish beside their repositories, through
#              the cache (cold, then warm with nothing fetched upstream), the vendors' own bytes,
#              piped into `gpg --dearmor`; `apt-get update` of both repositories with those
#              keyrings through the cache, cold then warm; other paths there stay 404.
#   republish  a signed repository with no by-hash indexes, served by the client over HTTP and
#              republished every E2E_APT_PUBLISH_EVERY seconds (33, longer than its 20 s TTL in
#              the cache, so revalidations also meet unchanged releases and the release and its
#              index drift apart in age) while clients run `apt-get update` through the cache in
#              a loop, every fifth with no lists: no "Hash Sum mismatch" (and the same loop
#              directly, for comparison).
#   restore    puts the client's sources and lists back.
#   stop       stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on both hosts, podman on the client. Usage: apt.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_APT_UNIT:-cachedaddy-apt}
E2E_ADMIN=${E2E_APT_ADMIN:-127.0.0.1:28104}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_APT_PORT:-18104}
TLS_PORT=${E2E_APT_TLS_PORT:-18114}
HOST=${E2E_APT_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_APT_CLIENT_DIR:-e2e-apt} # on the client, under its home
# The client's address as the server reaches it, for the repository the client serves.
CLIENT_ADDR=${E2E_APT_CLIENT_ADDR:-${E2E_CLIENT#*@}}
REPO_PORT=${E2E_APT_REPO_PORT:-18199}
# The set installed, and the images.
SET=${E2E_APT_SET:-build-essential git jq postgresql-client}
UBUNTU_IMAGE=${E2E_APT_UBUNTU_IMAGE:-docker.io/library/ubuntu:26.04}
DEBIAN_IMAGE=${E2E_APT_DEBIAN_IMAGE:-docker.io/library/debian:stable-slim}
UBUNTU_SUITE=${E2E_APT_UBUNTU_SUITE:-resolute}
PARALLEL=${E2E_APT_PARALLEL:-16}
PUBLISH_EVERY=${E2E_APT_PUBLISH_EVERY:-33}
REPUBLISH_FOR=${E2E_APT_REPUBLISH_FOR:-230}
DATA=/var/lib/$E2E_UNIT

# Upstream requests so far to hosts matching a regex (all of them by default).
upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count "cache=\"apt\".*${1:-}"
}

upstream_bytes() {
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="apt"'
}

# Runs `apt-get update` on the client with the given extra apt options; prints its time and any
# error line, and fails if apt reported one.
APT_UPDATE='
apt_update() {
  local log start end
  log=$(mktemp -p "$HOME")
  start=$(date +%s.%N)
  sudo apt-get update "$@" >"$log" 2>&1
  local rc=$?
  end=$(date +%s.%N)
  printf "  apt-get update: %.1f s, %s fetched lines, %s hits\n" "$(echo "$end - $start" | bc)" \
    "$(grep -c "^Get:" "$log")" "$(grep -c "^Hit:" "$log")"
  grep -E "^(E|W|Err):" "$log" | sed "s/^/  /"
  grep -q -E "^(E|Err):" "$log" && rc=1
  rm -f -- "$log"
  return "$rc"
}'

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$TLS_PORT" "$E2E_ADMIN" "$HOST" "$CLIENT_ADDR" \
      "$REPO_PORT" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 tls_port=$4 admin=$5 host=$6 client=$7 repo_port=$8
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
# A test CA and a certificate for the server's address, for the TLS listener.
work=$(mktemp -d -p "$HOME")
openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj "/CN=cachedaddy e2e apt CA" \
  -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$host" -keyout "$work/key.pem" \
  -out "$work/req.pem" 2>/dev/null
printf 'subjectAltName=IP:%s\n' "$host" >"$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
  -days 7 -extfile "$work/ext.cnf" -out "$work/cert.pem" 2>/dev/null
sudo install -m 0644 "$work/ca.pem" "/etc/$unit/ca.pem"
sudo install -m 0644 "$work/cert.pem" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$work/key.pem" "/etc/$unit/key.pem"
for f in ca.key ca.pem ca.srl key.pem req.pem ext.cnf cert.pem; do rm -f -- "$work/$f"; done
rmdir "$work"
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

[[listener]]
address = "0.0.0.0:$tls_port"
tls = { cert = "/etc/$unit/cert.pem", key = "/etc/$unit/key.pem" }

[[cache]]
name = "apt"
type = "apt"
hosts = ["$host", "archive.ubuntu.com", "security.ubuntu.com", "deb.debian.org"]

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[[cache.repository]]
path = "/ubuntu-security"
upstream = "http://security.ubuntu.com/ubuntu"

[[cache.repository]]
path = "/debian"
upstream = "http://deb.debian.org/debian"

[[cache.repository]]
path = "/debian-security"
upstream = "http://deb.debian.org/debian-security"

[[cache.repository]]
path = "/postgresql"
upstream = "https://apt.postgresql.org/pub/repos/apt"

[[cache.repository]]
path = "/docker/ubuntu"
upstream = "https://download.docker.com/linux/ubuntu"

# The client's own repository, republished during the test; a short TTL so the test sees many
# revalidations.
[[cache.repository]]
path = "/republished"
upstream = "http://$client:$repo_port"
release_ttl = "20s"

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
Description=cachedaddy apt end-to-end cache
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
    # The test CA, for the client.
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" |
      ssh -o BatchMode=yes "$E2E_CLIENT" "mkdir -p \"\$HOME/$DIR\" && cat >\"\$HOME/$DIR/ca.pem\""
    check "$ok" "apt: $E2E_UNIT serves on $BASE and https://$HOST:$TLS_PORT"
    ;;

  point)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
mkdir -p "$base"
sources=/etc/apt/sources.list.d/ubuntu.sources
if [ ! -e "$base/backup/ubuntu.sources" ]; then
  mkdir -p "$base/backup"
  cp -- "$sources" "$base/backup/ubuntu.sources"
  sudo tar -C /var/lib/apt -cf "$base/backup/lists.tar" lists
  echo "  backed up $sources and /var/lib/apt/lists"
fi
sed -e "s|http://archive.ubuntu.com/ubuntu|$cache/ubuntu|" \
  -e "s|http://security.ubuntu.com/ubuntu|$cache/ubuntu-security|" \
  "$base/backup/ubuntu.sources" | sudo tee "$sources" >/dev/null
grep '^URIs' "$sources" | sed 's/^/  /'
EOF
    check $? "apt: the client's sources point at the cache"
    ;;

  update)
    for run in cold warm; do
      before=$(upstream_requests)
      on_client "$APT_UPDATE" <<'EOF'
eval "$1"
apt_update
EOF
      ok=$?
      fetched=$(($(upstream_requests) - before))
      echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
      check "$ok" "apt: apt-get update through the cache, $run"
      if [ "$run" = warm ]; then
        [ "$fetched" = 0 ]
        check $? "apt: the warm apt-get update fetched nothing upstream ($fetched)"
      fi
    done
    ;;

  proxy | https)
    before=$(upstream_requests)
    on_client "$DIR" "$APT_UPDATE" "$step" "$HOST" "$PORT" "$TLS_PORT" <<'EOF'
set -uo pipefail
base=$HOME/$1 mode=$3 host=$4 port=$5 tls_port=$6
eval "$2"
lists=$base/lists-$mode
if sudo test -d "$lists"; then sudo rm -r -- "$lists"; fi
sudo mkdir -p "$lists/partial"
if [ "$mode" = proxy ]; then
  # The original sources, unchanged: apt sends `GET http://archive.ubuntu.com/...` to the cache.
  sources=$base/backup/ubuntu.sources
  extra=(-o "Acquire::http::Proxy=http://$host:$port/")
else
  sources=$base/https.sources
  sed -e "s|http://archive.ubuntu.com/ubuntu|https://$host:$tls_port/ubuntu|" \
    -e "s|http://security.ubuntu.com/ubuntu|https://$host:$tls_port/ubuntu-security|" \
    "$base/backup/ubuntu.sources" >"$sources"
  extra=(-o "Acquire::https::CAInfo=$base/ca.pem")
fi
parts=$base/no-parts
mkdir -p "$parts"
sudo cp -- "$sources" "$parts/only.sources"
apt_update -o "Dir::Etc::SourceList=/dev/null" -o "Dir::Etc::SourceParts=$parts" \
  -o "Dir::State::Lists=$lists" "${extra[@]}"
rc=$?
echo "  $(sudo ls "$lists" | grep -c _Packages) Packages files, named $(sudo ls "$lists" | grep -m1 _Packages)"
sudo rm -r -- "$lists" "$parts"
if [ "$mode" = https ]; then rm -- "$sources"; fi
exit "$rc"
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    check "$ok" "apt: apt-get update by $step"
    [ "$fetched" = 0 ]
    check $? "apt: apt-get update by $step reached the entries already cached ($fetched upstream)"
    ;;

  install)
    for run in cold warm; do
      before=$(upstream_requests)
      on_client "$DIR" "$BASE" "$UBUNTU_IMAGE" "$SET" "$run" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 run=$5
mkdir -p "$base/debs-$run"
start=$(date +%s.%N)
podman run --rm -v "$base/debs-$run:/out" "$image" bash -c "
set -e
sed -i -e 's|http://archive.ubuntu.com/ubuntu|$cache/ubuntu|' \
  -e 's|http://security.ubuntu.com/ubuntu|$cache/ubuntu-security|' /etc/apt/sources.list.d/ubuntu.sources
rm -f /etc/apt/apt.conf.d/docker-clean
apt-get update -q >/tmp/update.log 2>&1 || { cat /tmp/update.log; exit 1; }
grep -E '^(E|W|Err):' /tmp/update.log || true
DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends $set >/tmp/install.log 2>&1 ||
  { tail -20 /tmp/install.log; exit 1; }
grep -E '^(E|W|Err):' /tmp/install.log || true
cp /var/cache/apt/archives/*.deb /out/
# The lists may be stored compressed (the image's GzipIndexes): apt-helper reads either.
for f in /var/lib/apt/lists/*_Packages*; do /usr/lib/apt/apt-helper cat-file \"\$f\"; done |
  grep -E '^(Filename|SHA256):' | paste - - | awk '{print \$2\"=\"\$4}' >/out/index.txt
jq --version; git --version; gcc --version | head -1; psql --version
"
end=$(date +%s.%N)
printf '  %s install of %s: %.1f s, %s debs, %s MB\n' "$run" "$set" "$(echo "$end - $start" | bc)" \
  "$(ls "$base/debs-$run" | grep -c '\.deb$')" "$(du -sm "$base/debs-$run" | cut -f1)"
# Every .deb against the archive's own index (what apt verified too).
bad=0
for deb in "$base/debs-$run"/*.deb; do
  sum=$(sha256sum "$deb" | cut -d' ' -f1)
  grep -q "=$sum\$" "$base/debs-$run/index.txt" || { echo "  $deb: $sum not in the index"; bad=1; }
done
echo "  every .deb's sha256 is in the archive's Packages index: $([ "$bad" = 0 ] && echo yes || echo NO)"
exit "$bad"
EOF
      ok=$?
      fetched=$(($(upstream_requests) - before))
      echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
      check "$ok" "apt: install of the set in $UBUNTU_IMAGE, $run"
      if [ "$run" = warm ]; then
        [ "$fetched" = 0 ]
        check $? "apt: the warm install fetched nothing upstream ($fetched)"
      fi
    done
    # The cold and warm runs got the same bytes, and a few directly from the archive match.
    on_client "$DIR" "$UBUNTU_SUITE" <<'EOF'
set -euo pipefail
base=$HOME/$1
cd "$base"
same=$(cd debs-cold && sha256sum ./*.deb) other=$(cd debs-warm && sha256sum ./*.deb)
[ "$same" = "$other" ] || { echo "  cold and warm .debs differ"; exit 1; }
echo "  cold and warm: $(echo "$same" | wc -l) identical .debs"
fail=0
for name in jq libjq1 libonig5; do
  file=$(ls debs-cold/ | grep "^${name}_" | head -1)
  path=$(grep -m1 "/${file}=" debs-cold/index.txt | cut -d= -f1)
  direct=$(curl -fsS "http://archive.ubuntu.com/ubuntu/$path" | sha256sum | cut -d' ' -f1)
  cached=$(sha256sum "debs-cold/$file" | cut -d' ' -f1)
  echo "  $file: direct $direct, cache $cached"
  [ "$direct" = "$cached" ] || fail=1
done
rm -r -- debs-cold debs-warm
exit "$fail"
EOF
    check $? "apt: the .debs through the cache equal the archive's, cold and warm"
    ;;

  parallel)
    since=$(server_now)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$DEBIAN_IMAGE" "$SET" "$PARALLEL" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 n=$5
podman pull -q "$image" >/dev/null
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  podman run --rm --name "e2e-apt-$i" "$image" bash -c "
set -e
sed -i -e 's|http://deb.debian.org/debian-security|$cache/debian-security|' \
  -e 's|http://deb.debian.org/debian|$cache/debian|' /etc/apt/sources.list.d/debian.sources
apt-get update -q >/tmp/update.log 2>&1 || { cat /tmp/update.log; exit 1; }
if grep -E '^(E|Err):' /tmp/update.log; then exit 1; fi
apt-get install -y -q --download-only --no-install-recommends $set >/tmp/install.log 2>&1 ||
  { tail -20 /tmp/install.log; exit 1; }
if grep -E '^(E|Err):' /tmp/install.log; then exit 1; fi
ls /var/cache/apt/archives/*.deb | wc -l
" >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold update + install --download-only: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  echo "  container $i: $(tail -1 "$base/par-$i.log") debs"
  grep -E '^(E|Err|W):|Hash Sum' "$base/par-$i.log" | sed 's/^/    /' || true
  rm -f -- "$base/par-$i.log"
done
exit "$fail"
EOF
    check $? "apt: $PARALLEL parallel Debian updates and installs succeeded"
    after=$(upstream_requests)
    lines=$(access_since "$since" | jq -c 'select(.cache == "apt")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    revalidated=$(jq -r 'select(.result == "revalidated" or .result == "refreshed") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses, revalidations $revalidated"
    [ "$((after - before))" = "$((distinct + revalidated))" ] && [ "$misses" = "$distinct" ]
    check $? "apt: one upstream fetch per object under $PARALLEL parallel Debian runs"
    ;;

  debian)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$DEBIAN_IMAGE" "$SET" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4
podman run --rm "$image" bash -c "
set -e
sed -i -e 's|http://deb.debian.org/debian-security|$cache/debian-security|' \
  -e 's|http://deb.debian.org/debian|$cache/debian|' /etc/apt/sources.list.d/debian.sources
apt-get update -q >/tmp/update.log 2>&1 || { cat /tmp/update.log; exit 1; }
if grep -E '^(E|Err):' /tmp/update.log; then exit 1; fi
DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends $set >/tmp/install.log 2>&1 ||
  { tail -20 /tmp/install.log; exit 1; }
jq --version; git --version; psql --version
cd /tmp
apt-get download -q jq >/dev/null && ls jq_*.deb
echo '  apt-get download: ok'
"
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    check "$ok" "apt: Debian container, warm: update, install, download"
    [ "$fetched" = 0 ]
    check $? "apt: the warm Debian run fetched nothing upstream ($fetched)"
    # `apt-get source` needs the Sources index (deb-src), which the parallel run did not fetch.
    on_client "$DIR" "$BASE" "$DEBIAN_IMAGE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3
podman run --rm "$image" bash -c "
set -e
sed -i -e 's|http://deb.debian.org/debian-security|$cache/debian-security|' \
  -e 's|http://deb.debian.org/debian|$cache/debian|' -e 's|^Types: deb\$|Types: deb deb-src|' \
  /etc/apt/sources.list.d/debian.sources
apt-get update -q >/tmp/update.log 2>&1 || { cat /tmp/update.log; exit 1; }
if grep -E '^(E|Err):' /tmp/update.log; then exit 1; fi
cd /tmp
apt-get source -q --download-only jq 2>&1 | grep -E '^(Get|E|W|dpkg-source)' | sed 's/^/  /'
ls jq_*.dsc jq_*.tar.* | sed 's/^/  /'
"
EOF
    check $? "apt: apt-get source --download-only through the cache (dsc and tarballs verified by apt)"
    ;;

  thirdparty)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$UBUNTU_SUITE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 suite=$3
work=$base/thirdparty
if [ -d "$work" ]; then sudo rm -r -- "$work"; fi
mkdir -p "$work/parts" "$work/lists/partial" "$work/cache/archives/partial"
# The vendors' keys, fetched from the vendors, never through the cache.
curl -fsS https://www.postgresql.org/media/keys/ACCC4CF8.asc -o "$work/pgdg.asc"
curl -fsS https://download.docker.com/linux/ubuntu/gpg -o "$work/docker.asc"
cat >"$work/parts/third.sources" <<SOURCES
Types: deb
URIs: $cache/postgresql
Suites: $suite-pgdg
Components: main
Signed-By: $work/pgdg.asc

Types: deb
URIs: $cache/docker/ubuntu
Suites: $suite
Components: stable
Architectures: amd64
Signed-By: $work/docker.asc
SOURCES
opts=(-o "Dir::Etc::SourceList=/dev/null" -o "Dir::Etc::SourceParts=$work/parts"
  -o "Dir::State::Lists=$work/lists" -o "Dir::Cache=$work/cache")
for run in cold warm; do
  start=$(date +%s.%N)
  sudo apt-get update "${opts[@]}" >"$work/update.log" 2>&1 || { cat "$work/update.log"; exit 1; }
  end=$(date +%s.%N)
  printf '  %s update: %.1f s\n' "$run" "$(echo "$end - $start" | bc)"
  grep -E '^(Get|E|W|Err):' "$work/update.log" | sed 's/^/    /'
  if grep -qE '^(E|Err):' "$work/update.log"; then exit 1; fi
done
cd "$work"
fail=0
for package in postgresql-client-18 docker-compose-plugin; do
  apt-get download -q "${opts[@]}" "$package" >/dev/null
  deb=$(ls ./"${package}"_*.deb)
  # The index entry of the version downloaded (awk reads it all: an early exit would make
  # apt-cache fail on a closed pipe).
  version=$(dpkg-deb -f "$deb" Version)
  want=$(apt-cache show "${opts[@]}" "$package=$version" | awk '/^SHA256:/ && !n++ {print $2}')
  got=$(sha256sum "$deb" | cut -d' ' -f1)
  echo "  $deb: sha256 $got, index $want"
  [ "$got" = "$want" ] || fail=1
done
sudo rm -r -- "$work"
exit "$fail"
EOF
    check $? "apt: PostgreSQL's and Docker's repositories with their signed-by keys"
    echo "  upstream requests: $(($(upstream_requests) - before))"
    ;;

  keys)
    # The signing keys the vendors publish beside their repositories, fetched through the cache
    # as an image build does before its first `apt update` (the repository's `extra_files`).
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
work=$base/keys
if [ -d "$work" ]; then sudo rm -r -- "$work"; fi
mkdir -p "$work"
export GNUPGHOME=$work/gnupg
mkdir -m 700 "$GNUPGHOME"
fail=0
while read -r path direct name; do
  curl -fsS -o "$work/$name.cold" "$cache/$path" \
    -w "  cold $path: %{http_code}, %{size_download} bytes, %{time_total} s\n" || fail=1
  # The same bytes as the vendor serves: the cache passes them through unchanged.
  curl -fsS -o "$work/$name.direct" "$direct" || fail=1
  if cmp -s "$work/$name.cold" "$work/$name.direct"; then
    echo "  $path: the same bytes as $direct"
  else
    echo "  $path: differs from $direct"
    fail=1
  fi
  # As an image build does it: piped into gpg --dearmor, a keyring for Signed-By.
  curl -fsSL "$cache/$path" | gpg --dearmor >"$work/$name.gpg" || fail=1
  gpg --show-keys --with-colons "$work/$name.gpg" | awk -F: '/^fpr:/ {print "    fingerprint " $10; exit}'
done <<KEYS
postgresql/ACCC4CF8.asc https://apt.postgresql.org/pub/repos/apt/ACCC4CF8.asc pgdg
docker/ubuntu/gpg https://download.docker.com/linux/ubuntu/gpg docker
KEYS
exit "$fail"
EOF
    check $? "apt: signing keys through the cache, the vendors' own bytes, dearmored"
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
fail=0
for spec in postgresql/ACCC4CF8.asc:pgdg docker/ubuntu/gpg:docker; do
  path=${spec%:*} name=${spec#*:}
  curl -fsS -o "$base/keys/$name.warm" "$cache/$path" \
    -w "  warm $path: %{http_code}, %{size_download} bytes, %{time_total} s\n" || fail=1
  cmp -s "$base/keys/$name.warm" "$base/keys/$name.cold" || fail=1
done
exit "$fail"
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    [ "$fetched" = 0 ] || ok=1
    check "$ok" "apt: signing keys warm: the same bytes, nothing fetched upstream"
    on_client "$DIR" "$BASE" "$UBUNTU_SUITE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 suite=$3
work=$base/keys
mkdir -p "$work/parts" "$work/lists/partial" "$work/cache/archives/partial"
cat >"$work/parts/keys.sources" <<SOURCES
Types: deb
URIs: $cache/postgresql
Suites: $suite-pgdg
Components: main
Signed-By: $work/pgdg.gpg

Types: deb
URIs: $cache/docker/ubuntu
Suites: $suite
Components: stable
Architectures: amd64
Signed-By: $work/docker.gpg
SOURCES
opts=(-o "Dir::Etc::SourceList=/dev/null" -o "Dir::Etc::SourceParts=$work/parts"
  -o "Dir::State::Lists=$work/lists" -o "Dir::Cache=$work/cache")
for run in cold warm; do
  start=$(date +%s.%N)
  sudo apt-get update "${opts[@]}" >"$work/update.log" 2>&1 || { cat "$work/update.log"; exit 1; }
  end=$(date +%s.%N)
  printf '  %s update with the keys from the cache: %.1f s\n' "$run" "$(echo "$end - $start" | bc)"
  grep -E '^(Get|Hit|E|W|Err):' "$work/update.log" | sed 's/^/    /'
  if grep -qE '^(E|Err):' "$work/update.log"; then exit 1; fi
done
EOF
    check $? "apt: apt-get update verifies both repositories with the keys fetched through the cache"
    before=$(upstream_requests)
    on_client "$BASE" <<'EOF'
cache=$1
fail=0
# Not a key name, or not at the repository's root: 404, upstream never asked.
for path in postgresql/README postgresql/keys/ACCC4CF8.asc docker/ubuntu/gpg.txt docker/ubuntu/GPG; do
  code=$(curl -s -o /dev/null -w '%{http_code}' "$cache/$path")
  echo "  $path: $code"
  [ "$code" = 404 ] || fail=1
done
exit "$fail"
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    [ "$fetched" = 0 ] || ok=1
    check "$ok" "apt: a path that is no key file stays 404 without asking upstream"
    on_client "$DIR" <<'EOF'
work=$HOME/$1/keys
if [ -d "$work" ]; then sudo rm -r -- "$work"; fi
EOF
    ;;

  republish)
    since=$(server_now)
    sync_repo "$E2E_CLIENT"
    on_client "$DIR" "$BASE" "$REPO_PORT" "$PUBLISH_EVERY" "$REPUBLISH_FOR" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 port=$3 every=$4 duration=$5
work=$base/republish
if [ -d "$work" ]; then sudo rm -r -- "$work"; fi
mkdir -p "$work/repo/pool" "$work/repo/dists/e2e/main/binary-amd64" "$work/gnupg" "$work/build"
chmod 700 "$work/gnupg"
export GNUPGHOME=$work/gnupg
gpg -q --batch --passphrase '' --quick-gen-key "cachedaddy e2e <e2e@example.invalid>" ed25519 sign 1d
gpg -q --export >"$work/key.gpg"
# One version of a small package per publication; the repository is by name only (no
# Acquire-By-Hash), the case the cache's bond between a release and its indexes is for.
publish() {
  local version=$1
  local d=$work/build/v$version
  mkdir -p "$d/DEBIAN"
  printf 'Package: e2e-hello\nVersion: %s\nArchitecture: all\nMaintainer: e2e <e2e@example.invalid>\nDescription: e2e %s\n' \
    "$version" "$version" >"$d/DEBIAN/control"
  dpkg-deb --root-owner-group --build "$d" "$work/repo/pool/e2e-hello_${version}_all.deb" >/dev/null
  rm -r -- "$d"
  (cd "$work/repo" && dpkg-scanpackages -m pool /dev/null 2>/dev/null) >"$work/Packages.new"
  gzip -9n -c "$work/Packages.new" >"$work/Packages.gz.new"
  local bin=$work/repo/dists/e2e/main/binary-amd64
  # Indexes first, then the release, each by rename: what an archive's own publisher does.
  mv "$work/Packages.new" "$bin/Packages"
  mv "$work/Packages.gz.new" "$bin/Packages.gz"
  {
    printf 'Origin: e2e\nLabel: e2e\nSuite: e2e\nCodename: e2e\nDate: %s\nArchitectures: amd64\nComponents: main\nSHA256:\n' "$(date -Ru)"
    for f in main/binary-amd64/Packages main/binary-amd64/Packages.gz; do
      printf ' %s %s %s\n' "$(sha256sum "$work/repo/dists/e2e/$f" | cut -d' ' -f1)" "$(stat -c %s "$work/repo/dists/e2e/$f")" "$f"
    done
  } >"$work/Release.new"
  gpg -q --batch --yes --clearsign -o "$work/InRelease.new" "$work/Release.new"
  mv "$work/InRelease.new" "$work/repo/dists/e2e/InRelease"
  rm -f -- "$work/Release.new"
}
publish 1
# The repository's static file server (a mise task: lib.sh), in a session of its own so the whole
# of it stops with its process group.
(cd "$work/repo" && exec setsid mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:http-server -- \
  -b 0.0.0.0 "$port" >"$work/http.log" 2>&1) &
server=$!
sleep 1
# A client per URL: through the cache, and directly.
for mode in cache direct; do
  mkdir -p "$work/$mode/parts" "$work/$mode/lists/partial" "$work/$mode/cache/archives/partial"
  if [ "$mode" = cache ]; then uri=$cache/republished; else uri=http://127.0.0.1:$port; fi
  printf 'Types: deb\nURIs: %s\nSuites: e2e\nComponents: main\nSigned-By: %s\n' "$uri" "$work/key.gpg" \
    >"$work/$mode/parts/e2e.sources"
done
loop() { # <mode>: apt-get update until told to stop, counting runs and mismatches
  local mode=$1 runs=0 mismatches=0 errors=0
  local opts=(-o "Dir::Etc::SourceList=/dev/null" -o "Dir::Etc::SourceParts=$work/$mode/parts"
    -o "Dir::State::Lists=$work/$mode/lists" -o "Dir::Cache=$work/$mode/cache" -o "Acquire::Languages=none")
  while [ ! -e "$work/stop" ]; do
    out=$(sudo apt-get update "${opts[@]}" 2>&1)
    runs=$((runs + 1))
    if grep -q 'Hash Sum mismatch\|File has unexpected size' <<<"$out"; then
      mismatches=$((mismatches + 1)); grep -m2 'mismatch\|unexpected size' <<<"$out" >>"$work/$mode.errors"
    elif grep -qE '^(E|Err):' <<<"$out"; then
      errors=$((errors + 1)); grep -m2 -E '^(E|Err):' <<<"$out" >>"$work/$mode.errors"
    fi
    # Every few runs a client with no lists, which fetches the index whatever it held.
    if [ $((runs % 5)) = 0 ]; then sudo rm -r -- "$work/$mode/lists"; sudo mkdir -p "$work/$mode/lists/partial"; fi
    sleep 0.3
  done
  echo "$mode $runs $mismatches $errors" >"$work/$mode.result"
}
loop cache & a=$!
loop direct & b=$!
version=1
end=$(($(date +%s) + duration))
while [ "$(date +%s)" -lt "$end" ]; do
  sleep "$every"
  version=$((version + 1))
  publish "$version"
done
touch "$work/stop"
wait "$a" "$b"
kill -- -"$server"
echo "  published $version releases, one every $every s, for $duration s"
fail=0
for mode in cache direct; do
  read -r m runs mismatches errors <"$work/$mode.result"
  echo "  $m: $runs apt-get updates, $mismatches Hash Sum mismatches, $errors other errors"
  [ -s "$work/$mode.errors" ] && sort "$work/$mode.errors" | uniq -c | head -5 | sed 's/^/    /'
  if [ "$mode" = cache ] && { [ "$mismatches" != 0 ] || [ "$errors" != 0 ]; }; then fail=1; fi
done
# The last release through the cache is signed by the repository's key, unchanged.
curl -fsS "$cache/republished/dists/e2e/InRelease" | gpg --batch --verify 2>&1 | grep -m1 'Good signature' | sed 's/^/  /' || fail=1
sudo rm -r -- "$work"
exit "$fail"
EOF
    check $? "apt: a repository republished mid-test: no Hash Sum mismatch through the cache"
    lines=$(access_since "$since" | jq -c 'select(.cache == "apt" and (.path | startswith("/republished")))')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    ;;

  restore)
    on_client "$DIR" <<'EOF'
set -euo pipefail
base=$HOME/$1
[ -e "$base/backup/ubuntu.sources" ] || { echo "  nothing to restore"; exit 0; }
sudo cp -- "$base/backup/ubuntu.sources" /etc/apt/sources.list.d/ubuntu.sources
sudo rm -r -- /var/lib/apt/lists
sudo tar -C /var/lib/apt -xf "$base/backup/lists.tar"
sudo rm -- "$base/backup/lists.tar" && rm -- "$base/backup/ubuntu.sources" && rmdir "$base/backup"
rm -f -- "$base/ca.pem"
rmdir "$base" 2>/dev/null || true
grep '^URIs' /etc/apt/sources.list.d/ubuntu.sources | sed 's/^/  /'
sudo apt-get check -q && echo "  apt-get check: ok"
EOF
    check $? "apt: the client's sources and lists restored"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  $unit stopped and disabled, $data deleted"
EOF
    check $? "apt: $E2E_UNIT stopped and its data deleted"
    uninstall_unit "$E2E_UNIT"
    check $? "apt: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
