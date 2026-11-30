#!/usr/bin/env bash
# The apk cache with real clients: apk in Alpine containers under podman (apk-tools 2 in 3.22,
# apk-tools 3 in 3.23 and edge), against Alpine's repositories. Its own unit on the server, so it
# runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_APK_UNIT with its own user, configuration (one apk
#             cache: Alpine's tree under /alpine, edge's under /edge, the upstream hosts as
#             aliases for proxy mode) and data directory, plain HTTP on E2E_APK_PORT; starts it
#             on an empty store.
#   install   in fresh containers of each image, /etc/apk/repositories pointed at the cache,
#             `apk add` of the set (signatures checked by apk), cold, then warm (nothing fetched
#             upstream); the cold and warm packages identical, a few equal to the mirror's.
#   proxy     an Alpine 3.22 container with its repositories on http:// and `http_proxy` set to
#             the cache: the same entries, nothing fetched upstream.
#   parallel  the store emptied, then E2E_APK_PARALLEL Alpine 3.22 containers at once, each
#             `apk add` of the set, cold: upstream fetches counted against the objects.
#   stale     the unit's own connections upstream refused (an nftables rule on its user only),
#             past the index TTL: a fresh container still runs `apk update` and `apk add` from the
#             last good indexes; then upstream is allowed again.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user), and removes
#             the images this script pulled.
# Needs sudo on both hosts, nft on the server, podman on the client. Usage: apk.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_APK_UNIT:-cachedaddy-apk}
E2E_ADMIN=${E2E_APK_ADMIN:-127.0.0.1:28165}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_APK_PORT:-18165}
HOST=${E2E_APK_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_APK_CLIENT_DIR:-e2e-apk} # on the client, under its home
# The trees' upstreams, each one URL or several separated by spaces (mirrors, tried in order).
ALPINE_UPSTREAM=${E2E_APK_ALPINE_UPSTREAM:-https://dl-cdn.alpinelinux.org/alpine}
EDGE_UPSTREAM=${E2E_APK_EDGE_UPSTREAM:-https://cdn.alpinelinux.org/edge}
# The set installed, and the images: the first is the one `proxy`, `parallel` and `stale` use.
SET=${E2E_APK_SET:-build-base git jq python3 curl}
IMAGES=${E2E_APK_IMAGES:-docker.io/library/alpine:3.22 docker.io/library/alpine:3.23 docker.io/library/alpine:edge}
FIRST_IMAGE=${IMAGES%% *}
PARALLEL=${E2E_APK_PARALLEL:-16}
# Long enough that each warm run follows its cold run within it; `stale` waits it out.
INDEX_TTL=${E2E_APK_INDEX_TTL:-300}
DATA=/var/lib/$E2E_UNIT

upstream_requests() {
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="apk"'
}

upstream_bytes() {
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="apk"'
}

# A TOML string or list of strings from a space-separated list.
toml_list() {
  local out=() u
  for u in $1; do out+=("\"$u\""); done
  if [ "${#out[@]}" = 1 ]; then echo "${out[0]}"; else (IFS=,; echo "[${out[*]}]"); fi
}

# Points a container's repositories at the cache: Alpine's tree (any scheme) to /alpine, edge's
# CDN tree to /edge.
POINT='sed -i -E -e "s#^https?://dl-cdn\.alpinelinux\.org/alpine/#$cache/alpine/#" -e "s#^https?://cdn\.alpinelinux\.org/edge/#$cache/edge/#" /etc/apk/repositories'

# Runs a script in a fresh container of an image, the repositories pointed at the cache; the
# packages apk fetched are copied to the client's directory `out` below the base.
apk_container() { # <image> <out> <commands>
  on_client "$DIR" "$BASE" "$POINT" "$@" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 point=$3 image=$4 out=$5 commands=$6
mkdir -p "$base/$out"
rc=0
start=$(date +%s.%N)
podman run --rm -v "$base/$out:/out:Z" -e cache="$cache" "$image" sh -c "
set -e
$point
$commands
" >"$base/$out.log" 2>&1 || rc=$?
end=$(date +%s.%N)
printf '  %s (%s): %.1f s, %s packages, %s MB\n' "$out" "$image" "$(echo "$end - $start" | bc)" \
  "$(find "$base/$out" -name '*.apk' | wc -l)" "$(du -sm "$base/$out" | cut -f1)"
grep -E -i 'error|warning|untrusted|signature|BAD' "$base/$out.log" | sed 's/^/    /' | head -10 || true
tail -3 "$base/$out.log" | sed 's/^/    | /'
exit "$rc"
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" \
      "$(toml_list "$ALPINE_UPSTREAM")" "$(toml_list "$EDGE_UPSTREAM")" "$INDEX_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 alpine=$6 edge=$7 ttl=$8
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
# The upstreams' hosts, for proxy mode.
hosts=$(echo "$alpine $edge" | grep -oE '//[^/"]+' | cut -c3- | sort -u | sed 's/.*/"&"/' | paste -sd, -)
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
name = "apk"
type = "apk"
hosts = ["$host", $hosts]
index_ttl = "${ttl}s"

[[cache.repository]]
path = "/alpine"
upstream = $alpine

[[cache.repository]]
path = "/edge"
upstream = $edge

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
Description=cachedaddy apk end-to-end cache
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
    # The images not on the client yet, which `stop` removes again.
    # shellcheck disable=SC2086 # the images, one argument each
    on_client "$DIR" $IMAGES <<'EOF'
base=$HOME/$1; shift
mkdir -p "$base"
for image in "$@"; do
  podman image exists "$image" || grep -qxF "$image" "$base/pulled" 2>/dev/null || echo "$image" >>"$base/pulled"
done
EOF
    check "$ok" "apk: $E2E_UNIT serves on $BASE"
    ;;

  install)
    for image in $IMAGES; do
      tag=${image##*:}
      for run in cold warm; do
        before=$(upstream_requests)
        apk_container "$image" "apk-$tag-$run" "
cat /etc/apk/repositories
apk --version
apk add --cache-dir /out $SET
jq --version; git --version
"
        ok=$?
        fetched=$(($(upstream_requests) - before))
        echo "  upstream requests: $fetched, upstream bytes so far: $(upstream_bytes)"
        check "$ok" "apk: apk add of the set in $image, $run"
        if [ "$run" = cold ]; then
          [ "$fetched" -gt 0 ]
          check $? "apk: the cold run in $image went through the cache ($fetched upstream)"
        else
          [ "$fetched" = 0 ]
          check $? "apk: the warm run in $image fetched nothing upstream ($fetched)"
        fi
      done
      # The cold and warm packages identical, and a few equal to the mirror's.
      on_client "$DIR" "$tag" "$(echo "$ALPINE_UPSTREAM" | cut -d' ' -f1)" "$(echo "$EDGE_UPSTREAM" | cut -d' ' -f1)" <<'EOF'
set -euo pipefail
base=$HOME/$1 tag=$2 alpine=$3 edge=$4
cd "$base"
grep -h -m2 -E '^(http|apk-tools)' "apk-$tag-cold.log" | sed 's/^/  /'
same=$(cd "apk-$tag-cold" && find . -name '*.apk' -exec sha256sum {} + | sort -k2)
other=$(cd "apk-$tag-warm" && find . -name '*.apk' -exec sha256sum {} + | sort -k2)
[ "$same" = "$other" ] || { echo "  cold and warm packages differ"; exit 1; }
echo "  cold and warm: $(echo "$same" | wc -l) identical packages"
if [ "$tag" = edge ]; then tree=$edge; else tree=$alpine/v$tag; fi
fail=0
for name in jq oniguruma git; do
  file=$(cd "apk-$tag-cold" && find . -name "${name}-[0-9]*.apk" | head -1)
  [ -n "$file" ] || continue
  file=${file#./}
  # apk keeps a package in its cache as <name>-<version>.<hash>.apk.
  upstream_file=$(echo "$file" | sed -E 's/\.[0-9a-f]+\.apk$/.apk/')
  repo=main
  direct=$(curl -fsS "$tree/$repo/x86_64/$upstream_file" | sha256sum | cut -d' ' -f1)
  cached=$(sha256sum "apk-$tag-cold/$file" | cut -d' ' -f1)
  echo "  $upstream_file: direct $direct, cache $cached"
  [ "$direct" = "$cached" ] || fail=1
done
for d in "apk-$tag-cold" "apk-$tag-warm"; do
  find "$d" -type f -delete && find "$d" -depth -type d -empty -delete
done
exit "$fail"
EOF
      check $? "apk: the packages through the cache in $image equal the mirror's"
    done
    ;;

  proxy)
    before=$(upstream_requests)
    on_client "$DIR" "$BASE" "$FIRST_IMAGE" "$SET" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4
podman run --rm -e http_proxy="$cache/" "$image" sh -c "
set -e
sed -i 's#^https://#http://#' /etc/apk/repositories
cat /etc/apk/repositories
apk add $set >/dev/null
jq --version
" 2>&1 | sed 's/^/  /'
EOF
    ok=$?
    fetched=$(($(upstream_requests) - before))
    echo "  upstream requests: $fetched"
    check "$ok" "apk: apk add through http_proxy"
    [ "$fetched" = 0 ]
    check $? "apk: apk through http_proxy reached the entries already cached ($fetched upstream)"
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
    on_client "$DIR" "$BASE" "$FIRST_IMAGE" "$SET" "$PARALLEL" "$POINT" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 image=$3 set=$4 n=$5 point=$6
mkdir -p "$base"
podman pull -q "$image" >/dev/null
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  podman run --rm --name "e2e-apk-$i" -e cache="$cache" "$image" sh -c "
set -e
$point
apk add --cache-dir /tmp/apk-cache $set >/dev/null
ls /tmp/apk-cache/*.apk | wc -l
" >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold apk add: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  echo "  container $i: $(tail -1 "$base/par-$i.log") packages"
  grep -E -i 'error|untrusted|BAD' "$base/par-$i.log" | sed 's/^/    /' | head -5 || true
  rm -f -- "$base/par-$i.log"
done
exit "$fail"
EOF
    check $? "apk: $PARALLEL parallel Alpine installs succeeded"
    after=$(upstream_requests)
    lines=$(access_since "$since" | jq -c 'select(.cache == "apk")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    revalidated=$(jq -r 'select(.result == "revalidated" or .result == "refreshed") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses, revalidations $revalidated, upstream bytes $(upstream_bytes)"
    [ "$((after - before))" = "$((distinct + revalidated))" ] && [ "$misses" = "$distinct" ]
    check $? "apk: one upstream fetch per object under $PARALLEL parallel Alpine runs"
    ;;

  stale)
    on_server "$E2E_UNIT" <<'EOF'
set -eu
uid=$(id -u "$1")
sudo nft -f - <<NFT
table inet e2e_apk_block {
  chain output {
    type filter hook output priority 0; policy accept;
    meta skuid $uid meta l4proto tcp th dport { 80, 443 } counter reject with tcp reset
  }
}
NFT
echo "  upstream refused for uid $uid"
EOF
    echo "  waiting ${INDEX_TTL}s + 10s for the indexes to expire"
    sleep $((INDEX_TTL + 10))
    before=$(metrics | metric_sum cachedaddy_stale_total 'cache="apk"')
    apk_container "$FIRST_IMAGE" stale "
apk update
apk add $SET >/dev/null
jq --version
"
    ok=$?
    stale=$(($(metrics | metric_sum cachedaddy_stale_total 'cache="apk"') - before))
    on_server "$E2E_UNIT" <<'EOF'
sudo nft list table inet e2e_apk_block | grep counter | sed 's/^ */  rule hit: /'
sudo nft delete table inet e2e_apk_block && echo "  upstream allowed again"
EOF
    on_client "$DIR" <<'EOF'
rmdir -- "$HOME/$1/stale" 2>/dev/null || true
rm -f -- "$HOME/$1/stale.log"
EOF
    echo "  stale answers: $stale"
    [ "$ok" = 0 ] && [ "$stale" -gt 0 ]
    check $? "apk: with upstream refused, the last good indexes served: apk update and add ran"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  $unit stopped and disabled, $data deleted"
EOF
    check $? "apk: $E2E_UNIT stopped and its data deleted"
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
    check $? "apk: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
