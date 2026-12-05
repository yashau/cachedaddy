#!/usr/bin/env bash
# The OCI registry cache with real clients: podman (containers/image, the library skopeo also
# uses), crane and oras pulling through the cache from Docker Hub, ghcr.io, quay.io,
# registry.k8s.io and gcr.io, through its own unit on the server.
#   setup       installs the binary as unit E2E_OCI_UNIT with its own user, configuration (one
#               `oci` cache at the root of the listener, the five public registries, tags fresh
#               for E2E_OCI_TTL) and data directory; plain HTTP on E2E_OCI_PORT; an empty store.
#   client      pins crane with mise in a client directory (podman and oras are already there).
#               Every step's client tools keep their state there, apart from any other run's
#               (see on_run_client).
#   direct      each image's tag digest, amd64 manifest digest and amd64 config digest,
#               straight from its registry.
#   cold        on an empty store, and an empty podman store on the client, `podman pull` of
#               each image through the cache, timed; the image's digest and ID must be the
#               direct ones. Upstream requests by host.
#   warm        the same pulls again, and crane and oras through the cache: nothing upstream.
#   revalidate  past the tags' ttl, the pulls again: upstream sees HEADs only, no GET of a
#               manifest (Docker Hub counts GETs).
#   containerd  containerd's resolver as its requests go (HEAD of the tag with `?ns=`, then
#               GETs by digest), and dockerd's registry-mirrors (no registry in the path), each
#               checked against the direct digests.
#   mirror      podman with a registries.conf mirror for docker.io and ghcr.io: the pulls go
#               through the cache.
#   push        pushes are refused: podman push and a raw POST get 405 UNSUPPORTED.
#   parallel    on an empty store, E2E_OCI_PARALLEL cold `crane pull`s of one image at once:
#               one upstream fetch per object.
#   referrers   on an empty store, `oras discover` of each E2E_OCI_REFERRERS subject through the
#               cache, cold then warm, against the same run straight from its registry: the same
#               referrers. A registry with the referrers API (Docker Hub) is asked it; one
#               without (ghcr.io answers 404) is passed on as a 404, and oras falls back to the
#               tag schema's `sha256-<hex>` tag through the cache. The warm run asks upstream
#               nothing. Then an `artifactType` filter: oras's, and one matching nothing, which
#               Docker Hub ignores and the cache applies (`OCI-Filters-Applied`).
#   ratelimit   Docker Hub's rate-limit headers for this address (a HEAD, which is not counted).
#   fresh       restarts the unit on an empty store.
#   stop        stops the unit and uninstalls it: data, configuration, binary, user; deletes
#               the client directory.
# Needs sudo on the server; podman, mise, jq and curl on the client. Usage: oci.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_OCI_UNIT:-cachedaddy-oci}
E2E_ADMIN=${E2E_OCI_ADMIN:-127.0.0.1:28103}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_OCI_PORT:-18103}
HOST=${E2E_OCI_HOST:-$E2E_SERVER_ADDR}
CACHE="$HOST:$PORT"
DIR=${E2E_OCI_CLIENT_DIR:-e2e-oci} # on the client, under its home
CRANE=${E2E_OCI_CRANE:-0.22.1}
TTL=${E2E_OCI_TTL:-90s}
# The images podman pulls (a small one, a multi-arch index, a larger one, one from ghcr.io),
# and those only crane reads (the other registries).
IMAGES=${E2E_OCI_IMAGES:-'docker.io/library/alpine:3.20
docker.io/library/nginx:1.27-alpine
docker.io/library/python:3.13-slim
ghcr.io/oras-project/oras:v1.2.0'}
EXTRA=${E2E_OCI_EXTRA:-'quay.io/prometheus/busybox:latest
registry.k8s.io/pause:3.10
gcr.io/distroless/static-debian12:latest'}
# Subjects with referrers, pinned by digest, each with the artifact type one of them has: one on
# a registry with the referrers API, one on a registry without it (the tag schema).
REFERRERS=${E2E_OCI_REFERRERS:-'docker.io/bitnami/nginx@sha256:21f1487a4a7839f932fee97f004555926402653557ffeda6947fb8bc8440f32f application/vnd.cncf.notary.signature
ghcr.io/sigstore/cosign/cosign@sha256:c0a27beac000421ab241a3e6e5a26e2abf4a1b33b984303f32712903a120b9d5 application/vnd.dev.sigstore.bundle.v0.3+json'}
PARALLEL_IMAGE=${E2E_OCI_PARALLEL_IMAGE:-docker.io/library/python:3.13-slim}
PARALLEL=${E2E_OCI_PARALLEL:-16}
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

# Runs the script on standard input on the client like on_client, with the client directory as
# its first argument and the run's own client state: podman with its own store under that
# directory (`--root`, `--runroot`), and no oras cache. podman skips any layer its store holds,
# under any image's name, so with the user's shared store another run's images on the client
# (the same layers under another cache's name) made a cold pull skip blobs, which crane and oras
# then fetched upstream in the warm step. crane keeps no cache unless asked to.
CLIENT_PRELUDE='podman_store=$HOME/$1/podman
podman() { command podman --root "$podman_store/storage" --runroot "$podman_store/run" "$@"; }
unset ORAS_CACHE
'
on_run_client() {
  { printf '%s' "$CLIENT_PRELUDE"; cat; } | on_client "$DIR" "$@"
}

# Empties this run's podman store on the client. Its layers' files belong to the user's
# subordinate IDs, so they are deleted inside podman's user namespace.
fresh_client_store() {
  on_run_client <<'EOF'
set -eu
if [ -e "$podman_store" ]; then command podman unshare rm -r -- "$podman_store"; fi
EOF
}

# Upstream requests since a metrics snapshot, by host, method and status: `host method status n`.
upstream_by_host() { # <before metrics file> <after metrics file>
  local series='^http_client_request_duration_seconds_count'
  join -a2 -e0 -o 0,1.2,2.2 \
    <(grep "$series" "$1" | grep "cache=\"oci\"" | awk '{print $1, $2}' | sort) \
    <(grep "$series" "$2" | grep "cache=\"oci\"" | awk '{print $1, $2}' | sort) |
    awk '$3 != $2 {
      host = $1; sub(/.*server_address="/, "", host); sub(/".*/, "", host)
      method = $1; sub(/.*http_request_method="/, "", method); sub(/".*/, "", method)
      status = "-"; if ($1 ~ /http_response_status_code="/) {
        status = $1; sub(/.*http_response_status_code="/, "", status); sub(/".*/, "", status) }
      printf "%s %s %s %.0f\n", host, method, status, $3 - $2 }' | sort
}

# Pulls every image with podman through the cache: prints `ref seconds digest id` per image.
podman_pulls() {
  on_run_client "$CACHE" "$IMAGES" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 images=$3
cd "$base"
fail=0
while read -r ref; do
  [ -n "$ref" ] || continue
  # Under any name (the mirror step pulls them by their own): podman skips a layer it holds.
  podman rmi -f "$cache/$ref" "$ref" >/dev/null 2>&1
  start=$(date +%s.%N)
  if ! podman pull -q --tls-verify=false --platform linux/amd64 "$cache/$ref" >"pull.log" 2>&1; then
    echo "pull of $ref failed:" >&2; tail -5 pull.log >&2; fail=1; continue
  fi
  end=$(date +%s.%N)
  digest=$(podman image inspect --format '{{.Digest}}' "$cache/$ref")
  id=$(podman image inspect --format '{{.Id}}' "$cache/$ref")
  printf '%s %.2f %s sha256:%s\n' "$ref" "$(echo "$end - $start" | bc)" "$digest" "$id"
done <<<"$images"
rm -f pull.log
exit "$fail"
EOF
}

# Compares pulls (`ref seconds digest id`) with the direct digests (`ref index platform config`):
# podman records the digest of the platform's manifest it pulled, and the config's as the ID.
same_as_direct() { # <pulls file>
  local ok=0 ref seconds digest id want_digest want_config
  while read -r ref seconds digest id; do
    read -r _ _ want_digest want_config < <(grep "^$ref " "$E2E_OUT/oci-direct.txt")
    if [ "$digest" = "$want_digest" ] && [ "$id" = "$want_config" ]; then
      echo "  $ref ${seconds}s digest and ID as direct"
    else
      echo "  $ref: digest $digest id $id, direct $want_digest $want_config"; ok=1
    fi
  done <"$1"
  return "$ok"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 ttl=$6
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

# The five public registries by default; Docker Hub is also the registry of paths that name
# none. Blobs (and registry.k8s.io's manifests) are redirected to these hosts.
[[cache]]
name = "oci"
type = "oci"
hosts = ["$host"]
ttl = "$ttl"
fetch = { redirect_hosts = [
  "production.cloudfront.docker.com",
  "pkg-containers.githubusercontent.com",
  "*.quay.io",
  "*.pkg.dev",
  "*.registry.k8s.io",
  "*.amazonaws.com",
  "storage.googleapis.com",
] }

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
Description=cachedaddy OCI end-to-end cache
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
    check $? "oci: $E2E_UNIT serves on http://$CACHE"
    ;;

  client)
    on_run_client "$CRANE" <<'EOF'
set -euo pipefail
base=$HOME/$1 crane=$2
mkdir -p "$base"
cd "$base"
printf '[tools]\n"aqua:google/go-containerregistry" = "%s"\n' "$crane" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- crane version
podman --version
mise exec -- oras version | head -1
EOF
    check $? "oci: client tools pinned"
    ;;

  direct)
    # HEADs (tag digests) are not counted by Docker Hub; each config read is one manifest GET.
    on_run_client "$IMAGES"$'\n'"$EXTRA" <<'EOF' >"$E2E_OUT/oci-direct.txt"
set -euo pipefail
base=$HOME/$1 images=$2
cd "$base"
while read -r ref; do
  [ -n "$ref" ] || continue
  digest=$(mise exec -- crane digest "$ref")
  platform=$(mise exec -- crane digest --platform linux/amd64 "$ref")
  config=$(mise exec -- crane manifest --platform linux/amd64 "$ref" | jq -r .config.digest)
  echo "$ref $digest $platform $config"
done <<<"$images"
EOF
    check $? "oci: direct digests read"
    sed 's/^/  /' "$E2E_OUT/oci-direct.txt"
    ;;

  cold | warm | revalidate)
    if [ "$step" = cold ]; then
      fresh_store
      fresh_client_store
      check $? "oci: an empty podman store on the client"
    fi
    if [ "$step" = revalidate ]; then
      echo "  waiting past the tags' ttl ($TTL)"; sleep "$(( ${TTL%s} + 5 ))"
    fi
    metrics >"$E2E_OUT/oci-before.txt"
    podman_pulls >"$E2E_OUT/oci-$step.txt"
    check $? "oci: $step podman pulls through the cache"
    same_as_direct "$E2E_OUT/oci-$step.txt"
    check $? "oci: $step pulls have the direct digests and image IDs"
    if [ "$step" = warm ]; then
      on_run_client "$CACHE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
mise exec -- crane pull --insecure --platform linux/amd64 "$cache/docker.io/library/alpine:3.20" alpine.tar
rm -- alpine.tar
if [ -d oras-layout ]; then rm -r -- oras-layout; fi
mise exec -- oras cp --from-plain-http --platform linux/amd64 "$cache/ghcr.io/oras-project/oras:v1.2.0" --to-oci-layout oras-layout:v1.2.0
rm -r -- oras-layout
EOF
      check $? "oci: warm crane pull and oras copy through the cache"
    fi
    metrics >"$E2E_OUT/oci-after.txt"
    upstream_by_host "$E2E_OUT/oci-before.txt" "$E2E_OUT/oci-after.txt" >"$E2E_OUT/oci-upstream-$step.txt"
    echo "  upstream requests (host method status count):"; sed 's/^/    /' "$E2E_OUT/oci-upstream-$step.txt"
    case $step in
    warm)
      [ ! -s "$E2E_OUT/oci-upstream-$step.txt" ]
      check $? "oci: the warm pulls asked upstream nothing"
      ;;
    revalidate)
      # Every tag renewed (not modified), nothing fetched again (no miss), and no GET to Docker
      # Hub's registry (its tokens come from auth.docker.io; ghcr.io's from ghcr.io/token).
      tags=$(grep -c . <<<"$IMAGES")
      moved() { # <counter>: its change over the step
        echo $(($(metric_sum "$1" 'cache="oci"' <"$E2E_OUT/oci-after.txt") -
          $(metric_sum "$1" 'cache="oci"' <"$E2E_OUT/oci-before.txt")))
      }
      renewed=$(moved cachedaddy_not_modified_total) missed=$(moved cachedaddy_misses_total)
      echo "  tags $tags, renewed $renewed, missed $missed"
      [ "$missed" = 0 ] && [ "$renewed" = "$tags" ] &&
        ! grep -q '^registry-1\.docker\.io GET ' "$E2E_OUT/oci-upstream-$step.txt"
      check $? "oci: past the ttl, every tag is revalidated with HEAD, no manifest GET"
      ;;
    esac
    ;;

  containerd)
    on_client "$CACHE" "$EXTRA"$'\n'"docker.io/library/alpine:3.20" <<'EOF' >"$E2E_OUT/oci-containerd.txt"
set -euo pipefail
cache=$1 images=$2
accept='application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, */*'
while read -r ref; do
  [ -n "$ref" ] || continue
  registry=${ref%%/*} rest=${ref#*/} name=${rest%:*} tag=${ref##*:}
  # containerd: HEAD of the tag with the registry in `ns`, then the index by digest.
  digest=$(curl -fsSI -H "Accept: $accept" "http://$cache/v2/$name/manifests/$tag?ns=$registry" |
    tr -d '\r' | awk -F': ' 'tolower($1) == "docker-content-digest" { print $2 }')
  served=$(curl -fsS -H "Accept: $accept" "http://$cache/v2/$name/manifests/$digest?ns=$registry" | sha256sum | cut -d' ' -f1)
  echo "$ref $digest sha256:$served"
done <<<"$images"
# dockerd's registry-mirrors: Docker Hub, no registry in the path, `library/` implied.
digest=$(curl -fsSI -H "Accept: $accept" "http://$cache/v2/alpine/manifests/3.20" |
  tr -d '\r' | awk -F': ' 'tolower($1) == "docker-content-digest" { print $2 }')
echo "dockerd-mirror $digest $digest"
EOF
    check $? "oci: containerd-shaped and dockerd-shaped requests answered"
    ok=0
    while read -r ref digest served; do
      want=$(awk -v r="$ref" '$1 == r { print $2 }' "$E2E_OUT/oci-direct.txt")
      [ "$ref" = dockerd-mirror ] &&
        want=$(awk '$1 == "docker.io/library/alpine:3.20" { print $2 }' "$E2E_OUT/oci-direct.txt")
      echo "  $ref $digest (direct $want)"
      [ "$digest" = "$want" ] && [ "$served" = "$want" ] || ok=1
    done <"$E2E_OUT/oci-containerd.txt"
    check "$ok" "oci: digests by ns and by the mirror path are the direct ones, bytes included"
    ;;

  mirror)
    since=$(server_now)
    on_run_client "$CACHE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
cat >registries.conf <<CONF
unqualified-search-registries = ["docker.io"]

[[registry]]
prefix = "docker.io"
location = "docker.io"
[[registry.mirror]]
location = "$cache/docker.io"
insecure = true

[[registry]]
prefix = "ghcr.io"
location = "ghcr.io"
[[registry.mirror]]
location = "$cache/ghcr.io"
insecure = true
CONF
export CONTAINERS_REGISTRIES_CONF=$base/registries.conf
for ref in docker.io/library/alpine:3.20 ghcr.io/oras-project/oras:v1.2.0; do
  podman rmi -f "$ref" >/dev/null 2>&1 || true
  podman --log-level=debug pull -q --platform linux/amd64 "$ref" >mirror.log 2>&1
  grep -o "Trying to access \\\\\"$cache/[^\\\\]*" mirror.log | head -1
  podman rmi -f "$ref" >/dev/null
done
rm -f mirror.log
EOF
    check $? "oci: podman pulls with a registries.conf mirror"
    lines=$(access_since "$since" | jq -c 'select(.cache == "oci")')
    n=$(jq -r 'select(.path | test("^/v2/(docker.io|ghcr.io)/")) | .path' <<<"$lines" | wc -l)
    echo "  requests through the mirror path: $n"
    [ "$n" -gt 0 ]
    check $? "oci: the mirror's requests reached the cache"
    ;;

  push)
    on_run_client "$CACHE" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2
cd "$base"
fail=0
# A new tag of an image the cache holds: podman finds every blob there, then PUTs the manifest.
podman tag "$cache/docker.io/library/alpine:3.20" "$cache/docker.io/library/alpine:e2e-push"
if podman push --tls-verify=false "$cache/docker.io/library/alpine:e2e-push" >push.log 2>&1; then
  echo "the push succeeded" >&2; fail=1
fi
grep -i -m1 -E 'unsupported' push.log || { echo "no UNSUPPORTED in:" >&2; tail -3 push.log >&2; fail=1; }
podman rmi "$cache/docker.io/library/alpine:e2e-push" >/dev/null
rm -f push.log
answer=$(curl -s -w ' %{http_code}' -X POST "http://$cache/v2/library/alpine/blobs/uploads/")
echo "POST: $answer"
case $answer in *'"UNSUPPORTED"'*' 405') ;; *) fail=1 ;; esac
answer=$(curl -s -w ' %{http_code}' -X DELETE "http://$cache/v2/library/alpine/manifests/3.20")
echo "DELETE: $answer"
case $answer in *'"UNSUPPORTED"'*' 405') ;; *) fail=1 ;; esac
exit "$fail"
EOF
    check $? "oci: pushes are refused with 405 UNSUPPORTED"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    metrics >"$E2E_OUT/oci-before.txt"
    on_run_client "$CACHE" "$PARALLEL_IMAGE" "$PARALLEL" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 ref=$3 n=$4
cd "$base"
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  mise exec -- crane pull --insecure --platform linux/amd64 "$cache/$ref" "par-$i.tar" >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold pulls: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
sums=$(for i in $(seq 1 "$n"); do sha256sum "par-$i.tar" | cut -d' ' -f1; done | sort -u | wc -l)
echo "  distinct tarballs: $sums"
[ "$sums" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  [ -s "par-$i.log" ] && { echo "  pull $i:"; tail -3 "par-$i.log"; }
  rm -f -- "par-$i.log" "par-$i.tar"
done
exit "$fail"
EOF
    check $? "oci: $PARALLEL parallel cold pulls succeeded with identical images"
    metrics >"$E2E_OUT/oci-after.txt"
    upstream_by_host "$E2E_OUT/oci-before.txt" "$E2E_OUT/oci-after.txt" >"$E2E_OUT/oci-upstream-parallel.txt"
    echo "  upstream requests (host method status count):"; sed 's/^/    /' "$E2E_OUT/oci-upstream-parallel.txt"
    # The pulls' lines only: `since` is a whole second, so the step before may leave its last
    # lines (a push's HEADs and POST) in it.
    lines=$(access_since "$since" | jq -c --arg image "${PARALLEL_IMAGE%%[:@]*}" \
      'select(.cache == "oci" and .method == "GET" and (.path | contains("/" + $image + "/")))')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    blobs=$(jq -r 'select(.path | test("/blobs/")) | .path' <<<"$lines" | sort -u | wc -l)
    missed=$(jq -r 'select(.result == "miss" and (.path | test("/blobs/"))) | .path' <<<"$lines" | wc -l)
    cdn=$(awk '$1 == "production.cloudfront.docker.com" && $2 == "GET" { s += $4 } END { print s + 0 }' \
      "$E2E_OUT/oci-upstream-parallel.txt")
    echo "  distinct blobs $blobs, blob misses $missed, blob fetches from the CDN $cdn"
    [ "$missed" = "$blobs" ] && [ "$cdn" = "$blobs" ]
    check $? "oci: one upstream fetch per blob under $PARALLEL parallel pulls"
    ;;

  referrers)
    fresh_store
    # `oras discover` of each subject, as `subject artifactType digest` lines (sorted), straight
    # from the registry (`direct`) or through the cache, optionally filtered by type.
    discover() { # direct|<cache> [filter]
      on_run_client "$1" "$REFERRERS" "${2:-}" <<'EOF'
set -euo pipefail
base=$HOME/$1 via=$2 subjects=$3 filter=$4
cd "$base"
while read -r ref kind; do
  [ -n "$ref" ] || continue
  target=$ref flags=()
  if [ "$via" != direct ]; then target=$via/$ref flags=(--plain-http); fi
  if [ "$filter" = filter ]; then flags+=(--artifact-type "$kind"); fi
  mise exec -- oras discover "${flags[@]}" --format json "$target" |
    jq -r --arg ref "$ref" '.. | objects | select(has("artifactType") and has("digest"))
      | "\($ref) \(.artifactType) \(.digest)"'
done <<<"$subjects" | sort
EOF
    }
    discover direct >"$E2E_OUT/oci-referrers-direct.txt"
    check $? "oci: referrers read straight from the registries"
    sed 's/^/  direct /' "$E2E_OUT/oci-referrers-direct.txt"
    ok=0
    while read -r ref kind; do
      grep -q "^$ref $kind " "$E2E_OUT/oci-referrers-direct.txt" || ok=1
    done <<<"$REFERRERS"
    check "$ok" "oci: every subject has a referrer of its type"
    for run in cold warm; do
      since=$(server_now)
      metrics >"$E2E_OUT/oci-before.txt"
      start=$(date +%s.%N)
      discover "$CACHE" >"$E2E_OUT/oci-referrers-$run.txt"
      check $? "oci: $run oras discover through the cache"
      printf '  %s: %.2f s
' "$run" "$(echo "$(date +%s.%N) - $start" | bc)"
      metrics >"$E2E_OUT/oci-after.txt"
      diff "$E2E_OUT/oci-referrers-direct.txt" "$E2E_OUT/oci-referrers-$run.txt"
      check $? "oci: $run referrers through the cache are the registries' own"
      lines=$(access_since "$since" | jq -c 'select(.cache == "oci")')
      echo "  requests (method status result path):"
      jq -r '"\(.method) \(.status) \(.result) \(.path)"' <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
      upstream_by_host "$E2E_OUT/oci-before.txt" "$E2E_OUT/oci-after.txt" >"$E2E_OUT/oci-upstream-referrers-$run.txt"
      echo "  upstream requests (host method status count):"
      sed 's/^/    /' "$E2E_OUT/oci-upstream-referrers-$run.txt"
      # Docker Hub's subject: the API answered 200. ghcr.io's: the API a 404, then the tag.
      api=$(jq -r 'select(.path | test("^/v2/docker.io/.*/referrers/sha256:")) | .status' <<<"$lines" | sort -u)
      missing=$(jq -r 'select(.path | test("^/v2/ghcr.io/.*/referrers/sha256:")) | .status' <<<"$lines" | sort -u)
      # The subject's own tag (its referrers' tags, asked in turn, do not exist: 404).
      subject=$(grep "^ghcr.io/" <<<"$REFERRERS" | head -1 | cut -d" " -f1)
      tag=$(jq -r --arg tag "${subject##*:}" 'select(.path | test("^/v2/ghcr.io/.*/manifests/sha256-" + $tag + "$")) | .status' <<<"$lines" | sort -u)
      echo "  docker.io referrers API: $api; ghcr.io referrers API: $missing, its tag schema: $tag"
      [ "$api" = 200 ] && [ "$missing" = 404 ] && [ "$tag" = 200 ]
      check $? "oci: $run the API where the registry has it, the tag schema where it answers 404"
      if [ "$run" = warm ]; then
        [ ! -s "$E2E_OUT/oci-upstream-referrers-$run.txt" ]
        check $? "oci: the warm discover asked upstream nothing"
      fi
    done
    discover "$CACHE" filter >"$E2E_OUT/oci-referrers-filtered.txt"
    check $? "oci: oras discover --artifact-type through the cache"
    ok=0
    while read -r ref kind; do
      want=$(grep -c "^$ref $kind " "$E2E_OUT/oci-referrers-direct.txt")
      got=$(grep -c "^$ref " "$E2E_OUT/oci-referrers-filtered.txt")
      echo "  $ref: $got of type $kind (direct $want)"
      [ "$got" = "$want" ] && ! grep "^$ref " "$E2E_OUT/oci-referrers-filtered.txt" | grep -qv " $kind " || ok=1
    done <<<"$REFERRERS"
    check "$ok" "oci: filtered by artifact type"
    # A filter nothing matches, on the registry with the API (Docker Hub ignores it).
    first=$(head -1 <<<"$REFERRERS" | cut -d' ' -f1)
    on_client "$CACHE" "$first" <<'EOF' >"$E2E_OUT/oci-referrers-none.txt"
set -euo pipefail
cache=$1 ref=$2
registry=${ref%%/*} rest=${ref#*/} name=${rest%@*} digest=${ref##*@}
curl -fsS -D headers.txt "http://$cache/v2/$registry/$name/referrers/$digest?artifactType=application%2Fx.none" |
  jq -c '[.manifests | length]'
tr -d '\r' <headers.txt | grep -i -E '^(content-type|oci-filters-applied):'
rm -- headers.txt
EOF
    check $? "oci: a filter matching nothing answered"
    sed 's/^/  /' "$E2E_OUT/oci-referrers-none.txt"
    grep -q '^\[0\]$' "$E2E_OUT/oci-referrers-none.txt" &&
      grep -qi '^oci-filters-applied: artifactType$' "$E2E_OUT/oci-referrers-none.txt" &&
      grep -qi '^content-type: application/vnd.oci.image.index.v1+json$' "$E2E_OUT/oci-referrers-none.txt"
    check $? "oci: the cache applied the filter the registry ignored, and says so"
    # The stats history counts them in the `referrers` type row.
    requests=$(on_server "$E2E_ADMIN" <<'EOF'
curl -fsS "http://$1/stats?period=hour&cache=oci&type=referrers" | jq '[.points[].requests] | add'
EOF
)
    echo "  /stats type=referrers requests this hour: $requests"
    [ "${requests:-0}" -gt 0 ]
    check $? "oci: the referrers requests count in the stats' referrers row"
    ;;

  ratelimit)
    on_server <<'EOF'
set -euo pipefail
token=$(curl -fsS "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/alpine:pull" | jq -r .token)
curl -fsSI -H "Authorization: Bearer $token" \
  -H 'Accept: application/vnd.oci.image.index.v1+json' \
  https://registry-1.docker.io/v2/library/alpine/manifests/3.20 |
  tr -d '\r' | grep -i -E '^(ratelimit|docker-ratelimit-source)' | sed 's/^/  /'
EOF
    check $? "oci: Docker Hub's rate-limit headers read"
    ;;

  fresh)
    fresh_store
    check $? "oci: an empty store"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
EOF
    check $? "oci: $E2E_UNIT stopped and its data deleted"
    uninstall_unit "$E2E_UNIT"
    check $? "oci: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_run_client <<'EOF'
set -eu
if [ -e "$HOME/$1" ]; then command podman unshare rm -r -- "$HOME/$1"; fi
EOF
    check $? "oci: the client directory deleted, podman store included"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
