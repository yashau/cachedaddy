#!/usr/bin/env bash
# Julia's package servers through the cache with the real Pkg: the `julia` preset of `http` under
# /julia (JULIA_PKG_SERVER=<cache>/julia). Its own unit on the server, so it runs beside the other
# e2e caches.
#   setup     installs the binary as unit E2E_JULIA_UNIT with its own user, configuration and
#             data directory; plain HTTP on E2E_JULIA_PORT; starts it on an empty store.
#   client    installs Julia E2E_JULIA_VERSION from its release tarball (sha256 checked) and
#             writes the script each run uses.
#   direct    Pkg.add of E2E_JULIA_PACKAGES (packages with dependencies and artifacts) in an
#             empty depot straight from pkg.julialang.org: the registry, packages and artifacts
#             every run through the cache must match.
#   fresh     restarts the unit on an empty store.
#   cold      the same Pkg.add through the cache in an empty depot: the same registry, package
#   warm      versions and tree hashes, and artifacts as direct (Pkg checks every tree hash).
#             warm asks nothing upstream.
#   paths     the protocol's edges with curl: /registries, each tarball the cold run read equal
#             byte for byte to the gzip form upstream serves (asked as Pkg asks, with zstd
#             accepted), a HEAD, a missing tree (404), a path outside the protocol (404, never
#             asked upstream), a query (400).
#   registry  the registry list made stale (the unit restarted with 5-second freshness, its
#             store kept), then Pkg.Registry.update() in the warm depot: /registries asked
#             again upstream, the depot's registry the one the cache names; the configuration
#             restored.
#   parallel  on an empty store, E2E_JULIA_PARALLEL Pkg.add runs at once, each in its own
#             depot: every resource fetched upstream once.
#   stop      stops the unit and uninstalls it (data, configuration, binary, user); deletes the
#             client's scratch directory.
# Needs sudo on the server. Usage: julia.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_JULIA_UNIT:-cachedaddy-julia}
E2E_ADMIN=${E2E_JULIA_ADMIN:-127.0.0.1:28255}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_JULIA_PORT:-18255}
HOST=${E2E_JULIA_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/julia"
UPSTREAM=${E2E_JULIA_UPSTREAM:-https://pkg.julialang.org}
DIR=${E2E_JULIA_CLIENT_DIR:-e2e-julia} # on the client, under its home
VERSION=${E2E_JULIA_VERSION:-1.13.4}
TARBALL=${E2E_JULIA_TARBALL:-https://julialang-s3.julialang.org/bin/linux/x64/1.13/julia-1.13.4-linux-x86_64.tar.gz}
SHA256=${E2E_JULIA_SHA256:-cf1658f13b91facccd57d41464d7125a0e48a1d24f49062d71532d04d4ec4130}
PACKAGES=${E2E_JULIA_PACKAGES:-CodecXz JSON3}
PARALLEL=${E2E_JULIA_PARALLEL:-8}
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
  jq -r '[.method, (.path | sub("^/julia"; "") | sub("/[0-9a-f]{40}$"; "/<tree>") | sub("/[0-9a-f-]{36}/"; "/<uuid>/")), .status, .result] | map(tostring) | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# One Pkg.add on the client, in the empty depot $1/<run>: the packages against the server $2 (with
# a fifth argument 1, Pkg.Registry.update() in that depot as it is).
# Prints `TIME <s>`, then `REGISTRY <tree>`, `PKG <name> <uuid> <version> <tree>` for each
# package in the manifest and `ARTIFACT <tree>` for each artifact installed.
RUN='
set -uo pipefail
base=$HOME/$1 server=$2 run=$3 packages=$4 update=${5:-0}
# A new depot, unless the run updates the registry of one already there. Pkg leaves its trees
# read-only.
if [ "$update" != 1 ] && [ -d "$base/$run" ]; then chmod -R u+w -- "$base/$run"; rm -r -- "$base/$run"; fi
mkdir -p "$base/$run/depot" "$base/$run/env"
# The trailing `:` keeps the depots of the Julia install after the run depot: its precompiled
# standard libraries (Pkg among them), so a run times the downloads, not compiling Pkg.
export JULIA_DEPOT_PATH=$base/$run/depot: JULIA_PKG_SERVER=$server JULIA_PKG_PRECOMPILE_AUTO=0
export E2E_ENV=$base/$run/env E2E_PACKAGES=$packages E2E_UPDATE=$update
start=$(date +%s.%N)
"$base/julia/bin/julia" --startup-file=no "$base/run.jl" >"$base/$run.txt" 2>"$base/$run.log"
status=$?
end=$(date +%s.%N)
if [ "$status" != 0 ]; then echo "Pkg.add FAILED ($status):"; tail -15 "$base/$run.log"; exit 1; fi
printf "TIME %.1f\n" "$(echo "$end - $start" | bc)"
sort "$base/$run.txt"
'

# What run.jl does: add the packages, then list what the depot holds.
RUN_JL='using Pkg, TOML
Pkg.activate(ENV["E2E_ENV"])
if get(ENV, "E2E_UPDATE", "") == "1"
    Pkg.Registry.update()
else
    Pkg.add(split(ENV["E2E_PACKAGES"]))
end
depot = DEPOT_PATH[1]
for file in readdir(joinpath(depot, "registries"); join = true)
    endswith(file, ".toml") && println("REGISTRY ", TOML.parsefile(file)["git-tree-sha1"])
end
manifest = joinpath(ENV["E2E_ENV"], "Manifest.toml")
if isfile(manifest)
    for (name, entries) in TOML.parsefile(manifest)["deps"], entry in entries
        haskey(entry, "git-tree-sha1") || continue
        println("PKG ", name, " ", entry["uuid"], " ", get(entry, "version", "-"), " ", entry["git-tree-sha1"])
    end
end
artifacts = joinpath(depot, "artifacts")
if isdir(artifacts)
    for name in readdir(artifacts)
        occursin(r"^[0-9a-f]{40}$", name) && println("ARTIFACT ", name)
    end
end
'

run() { # <server> <run>: one Pkg.add, its lines in $E2E_OUT/julia-<run>.txt
  printf '%s' "$RUN" | on_client "$DIR" "$1" "$2" "$PACKAGES" >"$E2E_OUT/julia-$2.txt"
}

lines_of() { grep -E "^($2) " "$1"; }

# Compares a run's depot with the direct run's. Package versions may move only with the
# registry: when the registry is the same, the manifest and artifacts must be too.
compare() { # run-output direct-output
  local ok=0
  if ! diff <(lines_of "$1" 'PKG|ARTIFACT') <(lines_of "$2" 'PKG|ARTIFACT') >/dev/null; then
    if [ "$(lines_of "$1" REGISTRY)" = "$(lines_of "$2" REGISTRY)" ]; then
      echo "  differs from direct with the same registry:"
      ok=1
    else
      echo "  the registry moved since direct ($(lines_of "$2" REGISTRY | cut -c10-17) -> $(lines_of "$1" REGISTRY | cut -c10-17)); differences:"
    fi
    diff <(lines_of "$1" 'PKG|ARTIFACT') <(lines_of "$2" 'PKG|ARTIFACT') | sed 's/^/    /'
  else
    echo "  $(grep -c '^PKG' "$1") packages and $(grep -c '^ARTIFACT' "$1") artifacts with the same tree hashes as direct"
  fi
  [ "$(grep -c '^PKG' "$1")" -gt 0 ] && [ "$(grep -c '^ARTIFACT' "$1")" -gt 0 ] || ok=1
  return "$ok"
}

cache_block() { # [extra lines]
  printf '[[cache]]\nname = "julia"\ntype = "http"\nhosts = ["%s"]\npath_prefix = "/julia"\npreset = "julia"\nupstream = "%s"\n%s\n\n' "$HOST" "$UPSTREAM" "${1:-}"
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
Description=cachedaddy Julia package server end-to-end cache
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
    check "$ok" "julia: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$TARBALL" "$SHA256" "$RUN_JL" <<'EOF'
set -euo pipefail
base=$HOME/$1 tarball=$2 sha256=$3 script=$4
mkdir -p "$base"
cd "$base"
if [ ! -x julia/bin/julia ]; then
  curl -fsSL -o julia.tar.gz "$tarball"
  echo "$sha256  julia.tar.gz" | sha256sum -c --quiet
  mkdir -p julia
  tar -xzf julia.tar.gz -C julia --strip-components=1
  rm -- julia.tar.gz
fi
printf '%s' "$script" >run.jl
echo "  $(julia/bin/julia --startup-file=no --version)"
EOF
    check $? "julia: Julia $VERSION on the client"
    ;;

  direct)
    run "$UPSTREAM" direct
    ok=$?
    grep -E '^(TIME|REGISTRY)' "$E2E_OUT/julia-direct.txt" | sed 's/^/  /'
    echo "  $(grep -c '^PKG' "$E2E_OUT/julia-direct.txt") packages, $(grep -c '^ARTIFACT' "$E2E_OUT/julia-direct.txt") artifacts"
    grep '^PKG' "$E2E_OUT/julia-direct.txt" | cut -d' ' -f2,4 | tr '\n' ' ' | sed 's/^/  /;s/$/\n/'
    [ "$(grep -c '^ARTIFACT' "$E2E_OUT/julia-direct.txt")" -gt 0 ] || ok=1
    check "$ok" "julia: Pkg.add of $PACKAGES straight from $UPSTREAM, with artifacts"
    ;;

  fresh)
    fresh_store
    check $? "julia: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    since=$(server_now)
    before=$(metrics | metric_sum http_client_request_duration_seconds_count)
    run "$BASE" "$step"
    ok=$?
    compare "$E2E_OUT/julia-$step.txt" "$E2E_OUT/julia-direct.txt" || ok=1
    after=$(metrics | metric_sum http_client_request_duration_seconds_count)
    lines=$(access_since "$since")
    printf '  %s, upstream requests %s (a tarball is three: the 301, the 302, the file); requests by method, path, status and result:\n' \
      "$(grep '^TIME' "$E2E_OUT/julia-$step.txt" || echo 'no time')" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "julia: $step Pkg.add through the cache equals direct"
    if [ "$step" = warm ]; then
      # /registries is fresh for a minute, so a run longer than that may ask it again (one
      # request, no redirect followed but its own host's): only the tarballs must all be hits.
      misses=$(jq -r 'select(.result != "hit" and (.path | endswith("/registries") | not)) | .path' <<<"$lines" | wc -l)
      lists=$(jq -r 'select(.result != "hit" and (.path | endswith("/registries"))) | .path' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" -le "$((lists * 3))" ]
      check $? "julia: warm fetched no tarball upstream (tarball non-hits $misses; /registries asked again $lists times, upstream requests $((after - before)))"
    else
      jq -r 'select(.path | test("/(registry|package|artifact)/")) | .path' <<<"$lines" | sort -u >"$E2E_OUT/julia-tarballs.txt"
    fi
    ;;

  paths)
    since=$(server_now)
    on_client "$BASE" "$UPSTREAM" "$(cat "$E2E_OUT/julia-tarballs.txt")" <<'EOF' >"$E2E_OUT/julia-paths.txt"
set -u
cache=$1 upstream=$2 tarballs=$3
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
echo "registries $(curl -s "$cache/registries" | grep -c '^/registry/[0-9a-f-]*/[0-9a-f]*$')"
same=0 differ=0 gzip=0
for path in $tarballs; do
  path=${path#/julia}
  # As Pkg asks: zstd accepted. Upstream asked without it serves the gzip form.
  ours=$(curl -s -H 'Accept-Encoding: zstd, gzip' "$cache$path" | sha256sum)
  theirs=$(curl -sL "$upstream$path" | sha256sum)
  if [ "$ours" = "$theirs" ]; then same=$((same + 1)); else differ=$((differ + 1)); fi
  [ "$(curl -s -H 'Accept-Encoding: zstd, gzip' "$cache$path" | head -c2 | od -An -tx1 | tr -d ' ')" = 1f8b ] && gzip=$((gzip + 1))
done
echo "tarballs $same same, $differ differ, $gzip gzip"
first=$(echo "$tarballs" | head -1)
echo "head $(code -I "$cache${first#/julia}")"
echo "missing $(code "$cache/artifact/0000000000000000000000000000000000000000")"
echo "outside $(code "$cache/meta")"
echo "query $(code "$cache${first#/julia}?x=1")"
EOF
    sed 's/^/  /' "$E2E_OUT/julia-paths.txt"
    lines=$(access_since "$since")
    summarise <<<"$lines"
    outside=$(jq -r 'select(.path == "/julia/meta") | .result' <<<"$lines")
    echo "  /meta's result: ${outside:-none}"
    n=$(wc -l <"$E2E_OUT/julia-tarballs.txt")
    expect=$(printf 'registries 1\ntarballs %s same, 0 differ, %s gzip\nhead 200\nmissing 404\noutside 404\nquery 400' "$n" "$n")
    [ "$(cat "$E2E_OUT/julia-paths.txt")" = "$expect" ] && [ "$n" -gt 0 ] && [ "$outside" != miss ]
    check $? "julia: $n tarballs equal upstream's gzip bytes; missing and outside 404, a query 400"
    ;;

  registry)
    configure "$(cache_block 'ttl = "5s"')"
    ok=$?
    wait_ready || ok=1
    sleep 6
    since=$(server_now)
    printf '%s' "$RUN" | on_client "$DIR" "$BASE" warm "$PACKAGES" 1 >"$E2E_OUT/julia-registry.txt" || ok=1
    lines=$(access_since "$since")
    summarise <<<"$lines"
    named=$(on_client "$BASE" <<<'curl -s "$1/registries"' | sed -n 's#^/registry/[^/]*/##p' | head -1)
    held=$(sed -n 's/^REGISTRY //p' "$E2E_OUT/julia-registry.txt" | head -1)
    asked=$(jq -r 'select(.path == "/julia/registries" and .result != "hit") | .result' <<<"$lines" | head -1)
    echo "  /registries asked again: ${asked:-no}; the cache names $named; the depot holds $held"
    [ -n "$asked" ] && [ -n "$named" ] && [ "$named" = "$held" ] || ok=1
    check "$ok" "julia: Pkg.Registry.update() through a stale list gets the registry the cache names"
    configure "$(cache_block)" && wait_ready
    check $? "julia: the preset's own freshness restored"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    on_client "$DIR" "$BASE" "$PARALLEL" "$CLIENT_LOCK" "$RUN" "$PACKAGES" <<'EOF'
set -uo pipefail
dir=$1 server=$2 n=$3 lock=$4 runner=$5 packages=$6
# Many Julia processes need a good part of a small client's memory: one such run at a time.
exec 9>"$lock"
flock 9
base=$HOME/$dir
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do bash -c "$runner" -- "$dir" "$server" "p$i" "$packages" >"$base/p$i.out" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold Pkg.add runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
sets=$(for i in $(seq 1 "$n"); do grep -E '^(REGISTRY|PKG|ARTIFACT)' "$base/p$i.out" | sha256sum | cut -c1-16; done | sort | uniq -c)
echo "  depots: $sets"
[ "$(wc -l <<<"$sets")" = 1 ] || { fail=1; grep -h FAILED -A15 "$base"/p*.out | head -40; }
for i in $(seq 1 "$n"); do
  if [ -d "$base/p$i" ]; then chmod -R u+w -- "$base/p$i"; rm -r -- "$base/p$i"; fi
  rm -f -- "$base/p$i.out" "$base/p$i.txt" "$base/p$i.log"
done
exit "$fail"
EOF
    check $? "julia: $PARALLEL parallel cold Pkg.add runs got the same depot"
    lines=$(access_since "$since")
    echo "  requests by method, path, status and result:"; summarise <<<"$lines"
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  resources $distinct, fetched upstream $fetched"
    [ "$twice" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "julia: $PARALLEL parallel cold runs fetched each resource upstream once ($distinct)"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "julia: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -u
base=$HOME/$1
if [ -d "$base" ]; then chmod -R u+w -- "$base"; rm -r -- "$base"; fi
echo "  deleted $base"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
