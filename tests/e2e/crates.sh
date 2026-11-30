#!/usr/bin/env bash
# The crates cache with real clients: cargo fetching a small project's dependency tree (tokio,
# serde, clap, reqwest) from crates.io through its own unit on the server, so it can run beside
# the other e2e caches.
#   setup     installs the binary as unit E2E_CRATES_UNIT with its own user, configuration (one
#             cache, crates.io at /crates) and data directory; plain HTTP on E2E_CRATES_PORT;
#             starts it on an empty store.
#   client    pins rust (cargo) with mise in a client directory and writes the project.
#   direct    `cargo fetch` straight from crates.io into an empty CARGO_HOME: the Cargo.lock it
#             writes and the sha256 of every .crate file are what the cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   fetch     `cargo fetch` through the cache with source replacement, each into an empty
#             CARGO_HOME: cold (resolving without a lockfile: its Cargo.lock must equal the
#             direct run's), warm at once (`--locked`, nothing fetched upstream inside the index
#             TTL), and warm again past the TTL (only index revalidations, no crate fetched).
#   parallel  on an empty store, E2E_CRATES_PARALLEL `cargo fetch --locked` at once, each with
#             its own CARGO_HOME: upstream fetches counted against the objects fetched.
#   revalidate one CARGO_HOME resolving twice: the second asks every index file with the ETag
#             cargo kept, answered 304 by the cache.
#   forms     a warm fetch through the index at the cache's root, and through the `[registries]`
#             form (CARGO_REGISTRIES_CACHE_INDEX), each with crates equal to the direct run's.
#   extras    config.json, a crate with build metadata verified against its index cksum, a wrong
#             checksum refused, a missing crate 404 remembered, `cargo search`, and `cargo publish`
#             refused without asking upstream.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; mise and curl on the client. Usage: crates.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CRATES_UNIT:-cachedaddy-crates}
E2E_ADMIN=${E2E_CRATES_ADMIN:-127.0.0.1:28107}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CRATES_PORT:-18107}
HOST=${E2E_CRATES_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/crates"
DIR=${E2E_CRATES_CLIENT_DIR:-e2e-crates} # on the client, under its home
RUST=${E2E_CRATES_RUST:-1.100.0}
# The project's dependencies, one Cargo.toml line each.
DEPENDENCIES=${E2E_CRATES_DEPENDENCIES:-'tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
clap = { version = "4", features = ["derive"] }
reqwest = "0.12"'}
# Only this target's dependencies are fetched, to keep the upstream bytes down (the
# Windows-only crates alone are tens of MB).
TARGET=${E2E_CRATES_TARGET:-x86_64-unknown-linux-gnu}
PARALLEL=${E2E_CRATES_PARALLEL:-16}
# The cache's index TTL, which the `fetch` step waits out once.
TTL=${E2E_CRATES_TTL:-60}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="crates"'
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

# Runs `cargo fetch` in the client directory with an empty CARGO_HOME of its own and prints its
# time; checks the crates it downloaded against the direct run's. Arguments: the run's name, the
# cargo configuration (`replace` source replacement, `root` the index at the cache's root,
# `registries` the [registries] form, `direct` none), and `locked` or `resolve`.
cargo_fetch() {
  on_client "$DIR" "$1" "$2" "$3" "$BASE" "$TARGET" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 form=$3 mode=$4 cache=$5 target=$6
cd "$base"
cargo=$(mise exec -- rustup which cargo) # the toolchain's own, which takes any CARGO_HOME
PATH=$(dirname "$cargo"):$PATH # its rustc too
home=$base/home-$run work=$base/work-$run
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp -r project/. "$work/"
env=()
case $form in
direct) ;;
replace | root)
  index=$cache/index/
  [ "$form" = root ] && index=$cache/
  printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%s"\n' \
    "$index" >"$home/config.toml" ;;
registries)
  printf '[source.crates-io]\nreplace-with = "cache"\n' >"$home/config.toml"
  env=("CARGO_REGISTRIES_CACHE_INDEX=sparse+$cache/index/") ;;
esac
args=(--target "$target")
if [ "$mode" = locked ]; then cp direct.lock "$work/Cargo.lock"; args+=(--locked); fi
start=$(date +%s.%N)
(cd "$work" && env CARGO_HOME="$home" "${env[@]}" "$cargo" fetch "${args[@]}" 2>"$base/$run.err") ||
  { tail -20 "$base/$run.err"; exit 1; }
end=$(date +%s.%N)
(cd "$home/registry/cache" && find . -name '*.crate' -exec sha256sum {} + |
  sed 's| \./[^/]*/| |' | sort -k2) >"$run.sha256"
cp "$work/Cargo.lock" "$run.lock"
printf '  %s: %.1f s, %s crates, %s MB\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$run.sha256")" "$(du -sm "$home/registry/cache" | cut -f1)"
grep -q 'Updating' "$base/$run.err" && grep 'Updating' "$base/$run.err" | sed 's/^ */  cargo: /'
if [ "$form" != direct ]; then
  if cmp -s direct.sha256 "$run.sha256"; then
    echo "  every .crate's sha256 equals the direct run's"
  else
    echo "  crates differ from the direct run's:"; diff direct.sha256 "$run.sha256" | head; exit 1
  fi
  if cmp -s direct.lock "$run.lock"; then
    echo "  Cargo.lock equals the direct run's"
  else
    echo "  Cargo.lock differs from the direct run's:"; diff direct.lock "$run.lock" | head -20; exit 1
  fi
fi
rm -r -- "$home" "$work"
EOF
}

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before since after lines ok
  shift 2
  before=$(upstream_fetches)
  since=$(server_now)
  "$@"
  ok=$?
  after=$(upstream_fetches)
  lines=$(access_since "$since" | jq -c 'select(.cache == "crates")')
  FETCHED=$((after - before))
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED; by kind and result:"
  jq -r '(if (.path | startswith("/crates/crates/")) then "crate" else "index" end) + " " + .result + " " + (.status | tostring)' \
    <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5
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

[[cache]]
name = "crates"
type = "crates"
hosts = ["$host"]
path_prefix = "/crates"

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
Description=cachedaddy crates end-to-end cache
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
    check $? "crates: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$RUST" "$DEPENDENCIES" <<'EOF'
set -euo pipefail
base=$HOME/$1 rust=$2 dependencies=$3
mkdir -p "$base/project/src"
cd "$base"
# The minimal profile: rustc, cargo and the standard library, no docs.
printf '[tools]\nrust = { version = "%s", profile = "minimal" }\n' "$rust" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- cargo --version
printf '[package]\nname = "e2e-crates"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n%s\n' \
  "$dependencies" >project/Cargo.toml
printf 'fn main() {}\n' >project/src/main.rs
echo "  project written: $(grep -c ' = ' <<<"$dependencies") dependencies"
EOF
    check $? "crates: rust pinned, project written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -eu
cd "$HOME/$1" && rm -f direct.lock direct.sha256
EOF
    cargo_fetch direct direct resolve
    check $? "crates: the project fetched directly from crates.io"
    ;;

  fresh)
    fresh_store
    check $? "crates: $E2E_UNIT restarted on an empty store"
    ;;

  fetch)
    measured cold -- cargo_fetch cold replace resolve
    check $? "crates: cold fetch through the cache, Cargo.lock and crates equal to the direct run's"
    cold=$FETCHED
    measured warm -- cargo_fetch warm replace locked
    check $? "crates: warm fetch through the cache, crates equal to the direct run's"
    [ "$FETCHED" = 0 ]
    check $? "crates: the warm run inside the index TTL fetched nothing upstream ($FETCHED; cold $cold)"
    echo "  waiting out the index TTL (${TTL}s)"
    sleep "$((TTL + 5))"
    measured late -- cargo_fetch late replace locked
    check $? "crates: warm fetch past the index TTL, crates equal to the direct run's"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE" "$TARGET" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 target=$4
cd "$base"
cargo=$(mise exec -- rustup which cargo)
PATH=$(dirname "$cargo"):$PATH # its rustc too
for i in $(seq 1 "$n"); do
  for path in "home-par-$i" "work-par-$i"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
  mkdir -p "home-par-$i" "work-par-$i"
  cp -r project/. "work-par-$i/"
  cp direct.lock "work-par-$i/Cargo.lock"
  printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%s/index/"\n' \
    "$cache" >"home-par-$i/config.toml"
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  (cd "work-par-$i" && CARGO_HOME="$base/home-par-$i" "$cargo" fetch --locked --target "$target") \
    >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold cargo fetch runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  (cd "home-par-$i/registry/cache" 2>/dev/null && find . -name '*.crate' -exec sha256sum {} + |
    sed 's| \./[^/]*/| |' | sort -k2) >"par-$i.sha256" || true
  cmp -s direct.sha256 "par-$i.sha256" || { echo "  run $i: crates differ"; tail -5 "par-$i.log"; fail=1; }
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "home-par-$i" "work-par-$i"
done
exit "$fail"
EOF
    check $? "crates: $PARALLEL parallel cold cargo fetch runs succeeded, each equal to the direct run"
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "crates")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    notfound=$(jq -r 'select(.status == 404) | .path' <<<"$lines" | sort -u | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)), distinct objects fetched $distinct, misses $misses, distinct 404s $notfound"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$((after - before))" -le "$((distinct + notfound))" ]
    check $? "crates: one upstream fetch per object under $PARALLEL parallel runs"
    ;;

  revalidate)
    # cargo's own conditional requests: one CARGO_HOME, resolved twice. The second resolution
    # asks every index file again with the ETag it kept, and the cache answers 304.
    resolve_twice() {
      on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
cargo=$(mise exec -- rustup which cargo)
PATH=$(dirname "$cargo"):$PATH # its rustc too
home=$base/home-revalidate work=$base/work-revalidate
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp -r project/. "$work/"
printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%s/index/"\n' \
  "$cache" >"$home/config.toml"
for run in 1 2; do
  start=$(date +%s.%N)
  (cd "$work" && CARGO_HOME=$home "$cargo" generate-lockfile 2>/dev/null)
  printf '  resolution %s: %.1f s\n' "$run" "$(echo "$(date +%s.%N) - $start" | bc)"
done
rm -r -- "$home" "$work"
EOF
    }
    measured revalidate -- resolve_twice
    check $? "crates: two resolutions with one CARGO_HOME"
    ;;

  forms)
    measured root -- cargo_fetch root root locked
    check $? "crates: fetch with the index at the cache's root (sparse+$BASE/)"
    measured registries -- cargo_fetch registries registries locked
    check $? "crates: fetch through the [registries] form (CARGO_REGISTRIES_CACHE_INDEX)"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base"
cargo=$(mise exec -- rustup which cargo)
PATH=$(dirname "$cargo"):$PATH # its rustc too
fail=0
config=$(curl -fsS "$cache/index/config.json")
echo "  config.json: $config"
want="$cache/crates/{crate}/{version}/{sha256-checksum}/download"
[ "$(jq -r .dl <<<"$config")" = "$want" ] || { echo "  dl is not $want"; fail=1; }
# A version with build metadata (its `+` as cargo sends it, and encoded), checked against the
# cksum of its index entry.
line=$(curl -fsS "$cache/index/li/bg/libgit2-sys" | jq -c 'select(.vers | contains("+"))' | tail -1)
sum=$(jq -r .cksum <<<"$line") version=$(jq -r .vers <<<"$line")
for version in "$version" "${version/+/%2B}"; do
  got=$(curl -fsS "$cache/crates/libgit2-sys/$version/$sum/download" | sha256sum | cut -d' ' -f1)
  [ "$got" = "$sum" ] && echo "  libgit2-sys $version verified" || { echo "  libgit2-sys $version: $got"; fail=1; }
done
# The same crate named with another checksum: refused, never a whole wrong body.
wrong=$(printf '0%.0s' $(seq 64))
code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache/crates/serde/1.0.0/$wrong/download" 2>/dev/null) &&
  aborted=no || aborted=yes
echo "  serde 1.0.0 named with a wrong checksum: status $code, body aborted: $aborted"
[ "$code" = 502 ] || [ "$aborted" = yes ] || fail=1
for _ in 1 2 3; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$cache/index/no/ts/notsuchacrate-e2e")
  [ "$code" = 404 ] || { echo "  a missing crate: $code"; fail=1; }
done
echo "  a missing crate: 404 three times"
# cargo search through the [registries] form, and publish refused.
home=$base/home-extras
if [ -d "$home" ]; then rm -r -- "$home"; fi
mkdir -p "$home"
printf '[registries.cache]\nindex = "sparse+%s/index/"\n' "$cache" >"$home/config.toml"
CARGO_HOME=$home "$cargo" search --registry cache --limit 2 serde 2>&1 | sed 's/^/  search: /'
(cd project && CARGO_HOME=$home CARGO_REGISTRIES_CACHE_TOKEN=not-a-token \
  "$cargo" publish --registry cache --allow-dirty --no-verify 2>&1 | tail -3 | sed 's/^/  publish: /') || true
rm -r -- "$home"
exit "$fail"
EOF
    check $? "crates: config.json, build metadata, a wrong checksum, a missing crate, search, publish"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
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
    check $? "crates: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
