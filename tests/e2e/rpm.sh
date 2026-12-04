#!/usr/bin/env bash
# The rpm cache with real clients: dnf in Fedora and Rocky Linux containers and zypper in an
# openSUSE Leap container under podman, against Fedora's, Rocky Linux's, Docker's and openSUSE's
# repositories. Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_RPM_UNIT with its own user, configuration (one rpm
#             cache, every tree under its path) and data directory, plain HTTP on E2E_RPM_PORT;
#             starts it on an empty store.
#   fedora    in a fresh Fedora container, `metalink=` replaced by `baseurl=` below the cache,
#             `dnf install` of the set (gpgcheck on), cold, then in a second one warm (nothing
#             fetched upstream); every package's signature checked (`rpm -K`), the cold and warm
#             packages identical, and a few fetched directly from the mirror equal.
#   docker    Docker's repository in a Fedora container with `repo_gpgcheck=1`: `repomd.xml`'s
#             detached signature verified by dnf, `dnf download` of a package, `rpm -K`.
#   parallel  the store emptied, then E2E_RPM_PARALLEL Rocky Linux containers at once, each
#             `dnf install --downloadonly` of the set with `repo_gpgcheck=1`, cold: upstream
#             fetches counted against the objects.
#   stale     the unit's own connections upstream refused (an nftables rule on its user only),
#             past the Rocky tree's metadata TTL: a fresh Rocky container still runs
#             `dnf makecache` (signatures checked) and the download of the set, from the last
#             good metadata; then upstream is allowed again.
#   zypper    in an openSUSE Leap container, the repositories below the cache: `zypper refresh`
#             (repomd.xml's signature checked) and `zypper install` of a package, cold and warm.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user), and removes
#             the images this script pulled.
# Needs sudo on both hosts, nft on the server, podman on the client. Usage: rpm.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_RPM_UNIT:-cachedaddy-rpm}
E2E_ADMIN=${E2E_RPM_ADMIN:-127.0.0.1:28164}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_RPM_PORT:-18164}
HOST=${E2E_RPM_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_RPM_CLIENT_DIR:-e2e-rpm} # on the client, under its home
# The trees' upstreams, each one URL or several separated by spaces (mirrors, tried in order).
# Fedora's from a public mirror: dl.fedoraproject.org is for mirrors to sync from, and
# download.fedoraproject.org redirects each file to a mirror on any of many hosts.
FEDORA_UPSTREAM=${E2E_RPM_FEDORA_UPSTREAM:-https://mirrors.kernel.org/fedora}
ROCKY_UPSTREAM=${E2E_RPM_ROCKY_UPSTREAM:-https://download.rockylinux.org/pub/rocky}
DOCKER_UPSTREAM=${E2E_RPM_DOCKER_UPSTREAM:-https://download.docker.com/linux}
# One mirror's tree, not download.opensuse.org, which redirects packages and most metadata to
# mirrors on many hosts (design.md, *openSUSE's mirrors*); round 3 passed with this one.
OPENSUSE_UPSTREAM=${E2E_RPM_OPENSUSE_UPSTREAM:-https://mirror.freedif.org/opensuse}
# The sets installed, and the images.
FEDORA_SET=${E2E_RPM_FEDORA_SET:-gcc make git-core jq python3-pip}
ROCKY_SET=${E2E_RPM_ROCKY_SET:-gcc make git-core jq python3-pip}
ZYPPER_SET=${E2E_RPM_ZYPPER_SET:-jq git-core}
FEDORA_IMAGE=${E2E_RPM_FEDORA_IMAGE:-docker.io/library/fedora:43}
ROCKY_IMAGE=${E2E_RPM_ROCKY_IMAGE:-docker.io/rockylinux/rockylinux:10}
OPENSUSE_IMAGE=${E2E_RPM_OPENSUSE_IMAGE:-registry.opensuse.org/opensuse/leap:16.0}
PARALLEL=${E2E_RPM_PARALLEL:-16}
# The Rocky tree's metadata TTL, which `stale` waits out.
ROCKY_TTL=${E2E_RPM_ROCKY_TTL:-60}
DATA=/var/lib/$E2E_UNIT

# Upstream requests so far.
upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="rpm"'
}

upstream_bytes() {
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="rpm"'
}

# A TOML string or list of strings from a space-separated list.
toml_list() {
  local out=() u
  for u in $1; do out+=("\"$u\""); done
  if [ "${#out[@]}" = 1 ]; then echo "${out[0]}"; else (IFS=,; echo "[${out[*]}]"); fi
}

# Points a Fedora container's repositories at the cache: `metalink=` out, `baseurl=` in.
FEDORA_POINT='sed -i -e "s|^metalink=|#metalink=|" -e "s|^#baseurl=http://download.example/pub/fedora/linux|baseurl=$cache/fedora|" /etc/yum.repos.d/fedora.repo /etc/yum.repos.d/fedora-updates.repo'
# And a Rocky Linux container's: `mirrorlist=` out.
ROCKY_POINT='sed -i -e "s|^mirrorlist=|#mirrorlist=|" -e "s|^#baseurl=http://dl.rockylinux.org/\$contentdir|baseurl=$cache/rocky|" /etc/yum.repos.d/rocky*.repo'

# Runs `dnf` in a fresh container of an image, the repositories pointed at the cache, with the
# commands given; packages are copied to the client's directory `out` below the base.
dnf_container() { # <image> <point> <out> <commands>
  on_client "$DIR" "$BASE" "$@" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 point=$4 out=$5 commands=$6
mkdir -p "$base/$out"
rc=0
start=$(date +%s.%N)
podman run --rm -v "$base/$out:/out:Z" -e cache="$cache" "$image" bash -c "
set -e
$point
$commands
" >"$base/$out.log" 2>&1 || rc=$?
end=$(date +%s.%N)
printf '  %s: %.1f s, %s packages, %s MB\n' "$out" "$(echo "$end - $start" | bc)" \
  "$(find "$base/$out" -name '*.rpm' | wc -l)" "$(du -sm "$base/$out" | cut -f1)"
grep -E -i 'error|warning|signature|checksum|Importing|NOKEY|BAD' "$base/$out.log" | grep -v -E '^ *(warning: )?Signature|digests signatures OK$' | sed 's/^/    /' | head -20 || true
tail -3 "$base/$out.log" | sed 's/^/    | /'
exit "$rc"
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" \
      "$(toml_list "$FEDORA_UPSTREAM")" "$(toml_list "$ROCKY_UPSTREAM")" \
      "$(toml_list "$DOCKER_UPSTREAM")" "$(toml_list "$OPENSUSE_UPSTREAM")" "$ROCKY_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 fedora=$6 rocky=$7 docker=$8 opensuse=$9
rocky_ttl=${10}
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
max_connections = 512

[[cache]]
name = "rpm"
type = "rpm"
hosts = ["$host"]
# Long enough that a warm run follows its cold run within it; the Rocky tree's is short, for
# the stale step.
metadata_ttl = "30m"

[[cache.repository]]
path = "/fedora"
upstream = $fedora

[[cache.repository]]
path = "/rocky"
upstream = $rocky
metadata_ttl = "${rocky_ttl}s"

[[cache.repository]]
path = "/docker"
upstream = $docker

[[cache.repository]]
path = "/opensuse"
upstream = $opensuse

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
Description=cachedaddy rpm end-to-end cache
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
    check "$ok" "rpm: $E2E_UNIT serves on $BASE"
    ;;

  fedora)
    for run in cold warm; do
      before=$(upstream_requests)
      dnf_container "$FEDORA_IMAGE" "$FEDORA_POINT" "fedora-$run" "
dnf -y -q --setopt=keepcache=1 --setopt=fedora-cisco-openh264.enabled=0 install $FEDORA_SET
find /var/cache/libdnf5 -name '*.rpm' -exec cp {} /out/ \;
rpm -K /out/*.rpm | grep -v -c 'digests signatures OK\$' | sed 's/^/not OK: /' || true
rpm -K /out/*.rpm | grep -c 'digests signatures OK\$' | sed 's/^/signatures OK: /'
jq --version; git --version; gcc --version | head -1
"
      ok=$?
      fetched=$(($(upstream_requests) - before))
      echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
      check "$ok" "rpm: dnf install of the set in $FEDORA_IMAGE, $run"
      if [ "$run" = cold ]; then
        [ "$fetched" -gt 0 ]
        check $? "rpm: the cold Fedora install went through the cache ($fetched upstream)"
      fi
      if [ "$run" = warm ]; then
        [ "$fetched" = 0 ]
        check $? "rpm: the warm Fedora install fetched nothing upstream ($fetched)"
      fi
    done
    # Every package signed and intact, the cold and warm ones identical, a few equal to the
    # mirror's own.
    on_client "$DIR" "$(echo "$FEDORA_UPSTREAM" | cut -d' ' -f1)" <<'EOF'
set -euo pipefail
base=$HOME/$1 mirror=$2
cd "$base"
grep -q '^not OK: 0$' fedora-cold.log && grep -q '^not OK: 0$' fedora-warm.log ||
  { echo "  a package failed rpm -K"; exit 1; }
grep -h '^signatures OK' fedora-cold.log fedora-warm.log | sed 's/^/  /'
same=$(cd fedora-cold && sha256sum ./*.rpm) other=$(cd fedora-warm && sha256sum ./*.rpm)
[ "$same" = "$other" ] || { echo "  cold and warm packages differ"; exit 1; }
echo "  cold and warm: $(echo "$same" | wc -l) identical packages"
fail=0
for name in jq oniguruma git-core; do
  file=$(ls fedora-cold/ | grep -E "^${name}-[0-9]" | head -1)
  [ -n "$file" ] || continue
  release=$(echo "$file" | sed -E 's/.*\.fc([0-9]+)\..*/\1/')
  arch=$(echo "$file" | sed -E 's/.*\.([^.]+)\.rpm$/\1/')
  first=$(echo "$file" | cut -c1 | tr '[:upper:]' '[:lower:]')
  direct=
  for tree in "updates/$release/Everything/x86_64/Packages" "releases/$release/Everything/x86_64/os/Packages"; do
    direct=$(curl -fsS --retry 3 "$mirror/$tree/$first/$file" 2>/dev/null | sha256sum | cut -d' ' -f1) &&
      [ "$direct" != "$(printf '' | sha256sum | cut -d' ' -f1)" ] && break
    direct=
  done
  cached=$(sha256sum "fedora-cold/$file" | cut -d' ' -f1)
  echo "  $file ($arch): direct ${direct:-not found}, cache $cached"
  [ "$direct" = "$cached" ] || fail=1
done
for d in fedora-cold fedora-warm; do
  find "$d" -name '*.rpm' -delete && rmdir -- "$d"
done
exit "$fail"
EOF
    check $? "rpm: the Fedora packages through the cache are signed and equal the mirror's"
    ;;

  docker)
    before=$(upstream_requests)
    dnf_container "$FEDORA_IMAGE" "$FEDORA_POINT" docker "
cat >/etc/yum.repos.d/docker-ce.repo <<REPO
[docker-ce-stable]
name=Docker CE Stable
baseurl=$BASE/docker/fedora/\\\$releasever/\\\$basearch/stable
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://download.docker.com/linux/fedora/gpg
REPO
dnf -y --setopt=fedora-cisco-openh264.enabled=0 --repo=docker-ce-stable makecache
cd /out && dnf -y -q --setopt=fedora-cisco-openh264.enabled=0 download docker-ce-cli
rpm --import https://download.docker.com/linux/fedora/gpg
rpm -K /out/*.rpm
"
    ok=$?
    echo "  upstream requests: $(($(upstream_requests) - before))"
    on_client "$DIR" <<'EOF'
base=$HOME/$1
grep -E 'repomd|OpenPGP|gpg|digests' "$base/docker.log" | sed 's/^/  /' | head -8
grep -q 'digests signatures OK' "$base/docker.log"; rc=$?
find "$base/docker" -name '*.rpm' -delete; rmdir -- "$base/docker"
exit "$rc"
EOF
    signed=$?
    [ "$ok" = 0 ] && [ "$signed" = 0 ]
    check $? "rpm: Docker's repository with repo_gpgcheck=1: signature checked, package signed"
    on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" --since "-10min" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy::access") | .fields | select(.path | test("repomd.xml")) | "\(.result) \(.status) \(.path)"' | sort | uniq -c | sed 's/^/  /'
EOF
    ;;

  parallel)
    # An empty store: every Rocky container is cold.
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
    since=$(server_now)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$ROCKY_IMAGE" "$ROCKY_SET" "$PARALLEL" "$ROCKY_POINT" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 n=$5 point=$6
podman pull -q "$image" >/dev/null
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  podman run --rm --name "e2e-rpm-$i" -e cache="$cache" "$image" bash -c "
set -e
$point
dnf -y -q --setopt='*.repo_gpgcheck=1' install --downloadonly $set
find /var/cache/dnf -name '*.rpm' | wc -l
" >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold dnf install --downloadonly: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  echo "  container $i: $(tail -1 "$base/par-$i.log") packages"
  grep -E -i 'error|fail|mismatch|signature' "$base/par-$i.log" | sed 's/^/    /' | head -5 || true
  rm -f -- "$base/par-$i.log"
done
exit "$fail"
EOF
    check $? "rpm: $PARALLEL parallel Rocky Linux installs with repo_gpgcheck=1 succeeded"
    after=$(upstream_requests)
    lines=$(access_since "$since" | jq -c 'select(.cache == "rpm")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    revalidated=$(jq -r 'select(.result == "revalidated" or .result == "refreshed") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses, revalidations $revalidated, upstream bytes $(upstream_bytes)"
    [ "$((after - before))" = "$((distinct + revalidated))" ] && [ "$misses" = "$distinct" ]
    check $? "rpm: one upstream fetch per object under $PARALLEL parallel Rocky Linux runs"
    ;;

  stale)
    on_server "$E2E_UNIT" on <<'EOF'
set -eu
uid=$(id -u "$1")
if [ "$2" = on ]; then
  sudo nft -f - <<NFT
table inet e2e_rpm_block {
  chain output {
    type filter hook output priority 0; policy accept;
    meta skuid $uid meta l4proto tcp th dport { 80, 443 } counter reject with tcp reset
  }
}
NFT
  echo "  upstream refused for uid $uid"
fi
EOF
    echo "  waiting ${ROCKY_TTL}s + 10s for the Rocky metadata to expire"
    sleep $((ROCKY_TTL + 10))
    before=$(metrics | metric_sum cachedaddy_stale_total 'cache="rpm"')
    dnf_container "$ROCKY_IMAGE" "$ROCKY_POINT" stale "
dnf -y --setopt='*.repo_gpgcheck=1' makecache
dnf -y -q --setopt='*.repo_gpgcheck=1' install --downloadonly $ROCKY_SET
find /var/cache/dnf -name '*.rpm' | wc -l
"
    ok=$?
    stale=$(($(metrics | metric_sum cachedaddy_stale_total 'cache="rpm"') - before))
    on_server "$E2E_UNIT" <<'EOF'
sudo nft list table inet e2e_rpm_block | grep counter | sed 's/^ */  rule hit: /'
sudo nft delete table inet e2e_rpm_block && echo "  upstream allowed again"
EOF
    on_client "$DIR" <<'EOF'
rmdir -- "$HOME/$1/stale" 2>/dev/null || true
EOF
    echo "  stale answers: $stale"
    [ "$ok" = 0 ] && [ "$stale" -gt 0 ]
    check $? "rpm: with upstream refused, the last good metadata (and its signature) served: dnf ran"
    ;;

  zypper)
    for run in cold warm; do
      before=$(upstream_requests)
      on_client "$DIR" "$BASE" "$OPENSUSE_IMAGE" "$ZYPPER_SET" "$run" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 run=$5
mkdir -p "$base"
rc=0
start=$(date +%s.%N)
podman run --rm -e cache="$cache" "$image" bash -c "
set -e
# The image's repositories are kept by its openSUSE service, which rewrites them on refresh: the
# service goes, and the main repository comes back below the cache.
zypper -n removeservice openSUSE >/dev/null
zypper -n addrepo --gpgcheck-strict '$cache/opensuse/distribution/leap/\$releasever/repo/oss/\$basearch' oss
zypper lr -u
zypper -n --gpg-auto-import-keys refresh
zypper -n install --no-recommends $set
jq --version
" >"$base/zypper-$run.log" 2>&1 || rc=$?
end=$(date +%s.%N)
printf '  zypper %s: %.1f s\n' "$run" "$(echo "$end - $start" | bc)"
grep -E -i 'oss |error|signature|key|Retrieving: .*repomd|jq-' "$base/zypper-$run.log" | sed 's/^/    /' | head -12
rm -f -- "$base/zypper-$run.log"
exit "$rc"
EOF
      ok=$?
      fetched=$(($(upstream_requests) - before))
      echo "  upstream requests: $fetched"
      check "$ok" "rpm: zypper refresh and install in $OPENSUSE_IMAGE, $run"
      if [ "$run" = cold ]; then
        [ "$fetched" -gt 0 ]
        check $? "rpm: the cold zypper run went through the cache ($fetched upstream)"
      fi
      if [ "$run" = warm ]; then
        [ "$fetched" = 0 ]
        check $? "rpm: the warm zypper run fetched nothing upstream ($fetched)"
      fi
    done
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  $unit stopped and disabled, $data deleted"
EOF
    check $? "rpm: $E2E_UNIT stopped and its data deleted"
    on_client "$DIR" "$FEDORA_IMAGE" "$ROCKY_IMAGE" "$OPENSUSE_IMAGE" <<'EOF'
base=$HOME/$1; shift
for image in "$@"; do podman rmi -i "$image" >/dev/null && echo "  removed $image"; done
for f in "$base"/*.log; do [ -e "$f" ] && rm -- "$f"; done
rmdir -- "$base" 2>/dev/null || true
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "rpm: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
