#!/usr/bin/env bash
# The arch cache with real clients: pacman in Arch Linux containers under podman, against an
# Arch Linux mirror. Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_ARCH_UNIT with its own user, configuration (one
#             arch cache under E2E_ARCH_PREFIX, the mirror's tree under /archlinux; checksum
#             verification logged at debug) and data directory, plain HTTP on E2E_ARCH_PORT;
#             starts it on an empty store.
#   install   in fresh containers, the mirrorlist pointed at the cache, `pacman -Syu` of the set
#             (packages' signatures and SHA-256 checked by pacman), cold, then warm (nothing
#             fetched upstream); every package fetched cold verified by the cache against its
#             sync database; the cold and warm packages identical, a few equal to the mirror's.
#   signed    a repository with a signed database, made at run time: an origin container on the
#             client (`repo-add --sign` with a key made there, served over HTTP on
#             E2E_ARCH_ORIGIN_PORT) under /signed, with a short database TTL. A client trusting
#             that key with `SigLevel = Required DatabaseRequired` refreshes through the cache;
#             the origin republishes (a package added, the database signed again); past the TTL
#             the client refreshes again and installs the new package: each time, the signature
#             the cache serves signs the database it serves. The origin is removed after.
#   parallel  the store emptied, then E2E_ARCH_PARALLEL containers at once, each `pacman -Syu`
#             of the set, cold: upstream fetches counted against the objects.
#   stale     the unit's own connections upstream refused (an nftables rule on its user only),
#             past the database TTL: a fresh container still runs `pacman -Syu` of the set from
#             the last good databases; then upstream is allowed again.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user), and removes
#             the images this script pulled.
# Needs sudo on both hosts, nft on the server, podman on the client. Usage: arch.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_ARCH_UNIT:-cachedaddy-arch}
E2E_ADMIN=${E2E_ARCH_ADMIN:-127.0.0.1:28251}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_ARCH_PORT:-18251}
HOST=${E2E_ARCH_HOST:-$E2E_SERVER_ADDR}
PREFIX=${E2E_ARCH_PREFIX:-/arch}
BASE="http://$HOST:$PORT$PREFIX"
DIR=${E2E_ARCH_CLIENT_DIR:-e2e-arch} # on the client, under its home
# The mirror's root, one URL or several separated by spaces (mirrors, tried in order).
UPSTREAM=${E2E_ARCH_UPSTREAM:-https://geo.mirror.pkgbuild.com}
# The set installed, and the image.
SET=${E2E_ARCH_SET:-git jq python curl}
IMAGE=${E2E_ARCH_IMAGE:-docker.io/library/archlinux:base}
PARALLEL=${E2E_ARCH_PARALLEL:-16}
# Long enough that each warm run follows its cold run within it; `stale` waits it out.
DATABASE_TTL=${E2E_ARCH_DATABASE_TTL:-300}
DATA=/var/lib/$E2E_UNIT
# The signed repository's origin: a container on the client, reached by the server here.
ORIGIN_HOST=${E2E_ARCH_ORIGIN_HOST:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_ARCH_ORIGIN_PORT:-18253}
SIGNED_TTL=${E2E_ARCH_SIGNED_TTL:-30}

upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="arch"'
}

upstream_bytes() {
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="arch"'
}

# A TOML string or list of strings from a space-separated list.
toml_list() {
  local out=() u
  for u in $1; do out+=("\"$u\""); done
  if [ "${#out[@]}" = 1 ]; then echo "${out[0]}"; else (IFS=,; echo "[${out[*]}]"); fi
}

# The cache as the only mirror.
POINT='echo "Server = $cache/archlinux/\$repo/os/\$arch" > /etc/pacman.d/mirrorlist'

# Runs a script in a fresh container of the image, the mirrorlist pointed at the cache; the
# packages pacman fetched are kept in the client's directory `out` below the base.
arch_container() { # <out> <commands>
  on_client "$DIR" "$BASE" "$POINT" "$IMAGE" "$@" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 point=$3 image=$4 out=$5 commands=$6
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
  "$(find "$base/$out" -name '*.pkg.tar.*' ! -name '*.sig' | wc -l)" "$(du -sm "$base/$out" | cut -f1)"
grep -E -i 'error|warning|invalid|corrupted|signature|failed' "$base/$out.log" | sed 's/^/    /' | head -10 || true
tail -3 "$base/$out.log" | sed 's/^/    | /'
exit "$rc"
EOF
}

# The journal's lines since a time with this message.
journal_count() { # <since> <message>
  on_server "$E2E_UNIT" "$1" "$2" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' |
  jq -c --arg m "$3" 'select(.fields.message? == $m)' | wc -l
EOF
}

# The signed step's origin, run in a container on the client with the cache as its mirror: two
# packages fetched through the cache, a key made here, a repository database signed with it
# (`repo-add --sign`, which signs both `signed.db.tar.gz` and the `signed.db` link), served over
# HTTP. `publish <package>` adds a package and signs the database again.
ORIGIN_SCRIPT='set -e
echo "Server = $cache/archlinux/\$repo/os/\$arch" > /etc/pacman.d/mirrorlist
pacman -Sy --noconfirm python >/dev/null
pacman -Sw --noconfirm jq oniguruma >/dev/null
export GNUPGHOME=/root/signer
mkdir -m 700 "$GNUPGHOME"
gpg --batch --passphrase "" --quick-gen-key "e2e signer <signer@example.org>" ed25519 sign never 2>/dev/null
mkdir -p /srv/repo/x86_64
gpg --armor --export signer@example.org > /srv/repo/key.asc
cat > /usr/local/bin/publish <<"SH"
#!/bin/bash
set -e
export GNUPGHOME=/root/signer
cp /var/cache/pacman/pkg/"$1"-[0-9]*.pkg.tar.zst /srv/repo/x86_64/
repo-add -q --sign --key signer@example.org /srv/repo/x86_64/signed.db.tar.gz /srv/repo/x86_64/"$1"-[0-9]*.pkg.tar.zst
SH
chmod +x /usr/local/bin/publish
publish jq
touch /srv/ready
exec python -m http.server "$port" -d /srv/repo'

# A client of the signed repository: the origin's key (copied into its directory) trusted, the repository's database and its
# signature both required.
SIGNED_CLIENT='pacman-key --init 2>&1 | tail -1
pacman-key --add /out/key.asc 2>&1 | tail -1
pacman-key --lsign-key signer@example.org 2>&1 | tail -1
printf "[signed]\nSigLevel = Required DatabaseRequired\nServer = %s/signed/\$arch\n" "$cache" >> /etc/pacman.conf
pacman -Sy
echo "listed: $(pacman -Sl signed | cut -d" " -f2 | paste -sd" " -)"'

INSTALL="pacman -Syu --noconfirm --cachedir /out $SET >/dev/null
pacman -V | sed -n 2p
jq --version; git --version"

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$PREFIX" \
      "$(toml_list "$UPSTREAM")" "$DATABASE_TTL" "http://$ORIGIN_HOST:$ORIGIN_PORT" "$SIGNED_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 prefix=$6 upstream=$7 ttl=$8 origin=$9 signed_ttl=${10}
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
# Each package's verification against its sync database, for the install step.
level = "info,cachedaddy_core::fetch::checksums=debug"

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
name = "arch"
type = "arch"
hosts = ["$host"]
path_prefix = "$prefix"
database_ttl = "${ttl}s"

[[cache.repository]]
path = "/archlinux"
upstream = $upstream

# The signed step's repository, made at run time on the client.
[[cache.repository]]
path = "/signed"
upstream = "$origin"
database_ttl = "${signed_ttl}s"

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
Description=cachedaddy arch end-to-end cache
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
    # The image, if not on the client yet, which `stop` removes again.
    on_client "$DIR" "$IMAGE" <<'EOF'
base=$HOME/$1 image=$2
mkdir -p "$base"
podman image exists "$image" || grep -qxF "$image" "$base/pulled" 2>/dev/null || echo "$image" >>"$base/pulled"
podman pull -q "$image" >/dev/null
EOF
    check "$ok" "arch: $E2E_UNIT serves on $BASE"
    ;;

  install)
    for run in cold warm; do
      since=$(server_now)
      before=$(upstream_requests)
      arch_container "arch-$run" "
cat /etc/pacman.d/mirrorlist
$INSTALL"
      ok=$?
      fetched=$(($(upstream_requests) - before))
      echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
      check "$ok" "arch: pacman -Syu of the set, $run"
      if [ "$run" = cold ]; then
        lines=$(access_since "$since" | jq -c 'select(.cache == "arch")')
        echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
        packages=$(jq -r 'select(.result == "miss" and (.path | test("\\.pkg\\.tar\\.[a-z0-9]+$"))) | .path' <<<"$lines" | sort -u | wc -l)
        verified=$(journal_count "$since" "verifying against a checksum document")
        echo "  packages fetched $packages, verified against their sync database $verified"
        [ "$fetched" -gt 0 ] && [ "$packages" -gt 0 ] && [ "$verified" = "$packages" ]
        check $? "arch: the cold run went through the cache, every package verified ($verified/$packages)"
      else
        [ "$fetched" = 0 ]
        check $? "arch: the warm run fetched nothing upstream ($fetched)"
      fi
    done
    # The cold and warm packages identical, and a few equal to the mirror's.
    on_client "$DIR" "$(echo "$UPSTREAM" | cut -d' ' -f1)" <<'EOF'
set -euo pipefail
base=$HOME/$1 mirror=$2
cd "$base"
grep -h -m1 -E '^Server' arch-cold.log | sed 's/^/  /'
grep -h -m1 -E 'Pacman v' arch-cold.log | sed 's/^ */  /'
same=$(cd arch-cold && find . -name '*.pkg.tar.*' -exec sha256sum {} + | sort -k2)
other=$(cd arch-warm && find . -name '*.pkg.tar.*' -exec sha256sum {} + | sort -k2)
[ "$same" = "$other" ] || { echo "  cold and warm packages differ"; exit 1; }
echo "  cold and warm: $(echo "$same" | wc -l) identical files (packages and signatures)"
fail=0 compared=0
for name in jq oniguruma git; do
  file=$(cd arch-cold && find . -name "${name}-[0-9]*.pkg.tar.zst" | head -1)
  [ -n "$file" ] || continue
  file=${file#./}
  for repo in core extra; do
    direct=$(curl -fsS "$mirror/$repo/os/x86_64/$file" 2>/dev/null | sha256sum | cut -d' ' -f1) || continue
    [ "$direct" = "$(printf '' | sha256sum | cut -d' ' -f1)" ] && continue
    cached=$(sha256sum "arch-cold/$file" | cut -d' ' -f1)
    echo "  $repo/$file: direct $direct, cache $cached"
    compared=$((compared + 1))
    [ "$direct" = "$cached" ] || fail=1
    break
  done
done
for d in arch-cold arch-warm; do
  find "$d" -type f -delete && find "$d" -depth -type d -empty -delete
done
[ "$compared" -gt 0 ] || fail=1
exit "$fail"
EOF
    check $? "arch: the packages through the cache equal the mirror's"
    ;;

  signed)
    on_client "$DIR" "$BASE" "$IMAGE" "$ORIGIN_PORT" "$ORIGIN_SCRIPT" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 port=$4 script=$5
mkdir -p "$base"
printf '%s\n' "$script" >"$base/origin.sh"
podman rm -f -t 0 -i e2e-arch-origin >/dev/null
podman run -d --name e2e-arch-origin -p "$port:$port" -e cache="$cache" -e port="$port" \
  -v "$base/origin.sh:/origin.sh:ro,Z" "$image" bash /origin.sh >/dev/null
for _ in $(seq 1 180); do podman exec e2e-arch-origin test -e /srv/ready 2>/dev/null && break; sleep 1; done
podman exec e2e-arch-origin ls /srv/repo/x86_64 | sed 's/^/  origin: /'
EOF
    check $? "arch: the signed origin publishes a database signed with its own key"
    since=$(server_now)
    signed_run() { # <out> <want listed>
      on_client "$DIR" "$1" <<'EOF'
mkdir -p "$HOME/$1/$2" && podman exec e2e-arch-origin cat /srv/repo/key.asc >"$HOME/$1/$2/key.asc"
EOF
      arch_container "$1" "$SIGNED_CLIENT
pacman -Sw --noconfirm --cachedir /out $2 >/dev/null"
      local ok=$?
      on_client "$DIR" "$1" "$2" <<'EOF'
base=$HOME/$1 out=$2 want=$3
grep -E '^listed:|signed|invalid|error' "$base/$out.log" | sed 's/^/    /'
ok=0
grep -q "^listed: $want\$" "$base/$out.log" || { ok=1; tail -15 "$base/$out.log" | sed 's/^/    | /'; }
find "$base/$out" -type f -delete; rmdir -- "$base/$out" 2>/dev/null; rm -f -- "$base/$out.log"
exit "$ok"
EOF
      local listed=$?
      [ "$ok" = 0 ] && [ "$listed" = 0 ]
    }
    signed_run signed-first "jq"
    check $? "arch: DatabaseRequired: the signed database verified through the cache"
    on_client "$DIR" <<'EOF'
podman exec e2e-arch-origin publish oniguruma && echo "  origin republished: jq oniguruma"
EOF
    signed_run signed-fresh "jq"
    check $? "arch: within the TTL, the cached database and its own signature (jq alone)"
    echo "  waiting ${SIGNED_TTL}s + 2s for the database to expire"
    sleep $((SIGNED_TTL + 2))
    signed_run signed-new "jq oniguruma"
    check $? "arch: past the TTL, the new database and its new signature (jq oniguruma)"
    access_since "$since" | jq -r 'select(.cache == "arch" and (.path | test("/signed/.*signed\\.db"))) | "\(.path | sub(".*/"; "")) \(.status) \(.result)"' |
      sort | uniq -c | sed 's/^ */    /'
    on_client "$DIR" <<'EOF'
podman rm -f -t 0 -i e2e-arch-origin >/dev/null && echo "  origin removed"
rm -f -- "$HOME/$1/origin.sh"
EOF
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
    since=$(server_now)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$IMAGE" "$SET" "$PARALLEL" "$POINT" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 n=$5 point=$6
mkdir -p "$base"
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  podman run --rm --name "e2e-arch-$i" -e cache="$cache" "$image" bash -c "
set -e
$point
pacman -Syu --noconfirm $set >/dev/null
ls /var/cache/pacman/pkg/*.pkg.tar.zst | wc -l
" >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold pacman -Syu: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  echo "  container $i: $(tail -1 "$base/par-$i.log") packages"
  grep -E -i 'error|invalid|corrupted|failed' "$base/par-$i.log" | sed 's/^/    /' | head -5 || true
  rm -f -- "$base/par-$i.log"
done
exit "$fail"
EOF
    check $? "arch: $PARALLEL parallel pacman runs succeeded"
    after=$(upstream_requests)
    lines=$(access_since "$since" | jq -c 'select(.cache == "arch")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    revalidated=$(jq -r 'select(.result == "revalidated" or .result == "refreshed") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses, revalidations $revalidated, upstream bytes $(upstream_bytes)"
    [ "$((after - before))" = "$((distinct + revalidated))" ] && [ "$misses" = "$distinct" ]
    check $? "arch: one upstream fetch per object under $PARALLEL parallel pacman runs"
    ;;

  stale)
    on_server "$E2E_UNIT" <<'EOF'
set -eu
uid=$(id -u "$1")
sudo nft -f - <<NFT
table inet e2e_arch_block {
  chain output {
    type filter hook output priority 0; policy accept;
    meta skuid $uid meta l4proto tcp th dport { 80, 443 } counter reject with tcp reset
  }
}
NFT
echo "  upstream refused for uid $uid"
EOF
    echo "  waiting ${DATABASE_TTL}s + 10s for the databases to expire"
    sleep $((DATABASE_TTL + 10))
    before=$(metrics | metric_sum cachedaddy_stale_total 'cache="arch"')
    arch_container stale "$INSTALL"
    ok=$?
    stale=$(($(metrics | metric_sum cachedaddy_stale_total 'cache="arch"') - before))
    on_server "$E2E_UNIT" <<'EOF'
sudo nft list table inet e2e_arch_block | grep counter | sed 's/^ */  rule hit: /'
sudo nft delete table inet e2e_arch_block && echo "  upstream allowed again"
EOF
    on_client "$DIR" <<'EOF'
d=$HOME/$1/stale
if [ -d "$d" ]; then find "$d" -type f -delete && find "$d" -depth -type d -empty -delete; fi
rm -f -- "$HOME/$1/stale.log"
EOF
    echo "  stale answers: $stale"
    [ "$ok" = 0 ] && [ "$stale" -gt 0 ]
    check $? "arch: with upstream refused, the last good databases served: pacman -Syu ran"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  $unit stopped and disabled, $data deleted"
EOF
    check $? "arch: $E2E_UNIT stopped and its data deleted"
    on_client "$DIR" <<'EOF'
base=$HOME/$1
if [ -e "$base/pulled" ]; then
  while read -r image; do podman rmi -i "$image" >/dev/null && echo "  removed $image"; done <"$base/pulled"
  rm -- "$base/pulled"
fi
for f in "$base"/*.log; do [ -e "$f" ] && rm -- "$f"; done
rmdir -- "$base" 2>/dev/null || true
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "arch: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
