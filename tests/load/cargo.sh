#!/usr/bin/env bash
# cargo against a crates cache over TLS, the cache offering HTTP/1.1 first (`http_version =
# "http1"`, its connections carried by kernel TLS) or HTTP/2 first (`"http2"`): wall time on the
# client and the server's CPU per run, for the cases where each could win. cargo resolves through
# the sparse index (many small files) and downloads .crate files (a few KB to a few MB), and it
# allows two connections per host, so over HTTP/1.1 at most two requests are in flight at once.
#   setup    the tls module loaded, a test CA and a certificate for LOAD_CARGO_NAME, and one
#            systemd unit per version (`<LOAD_CARGO_UNIT>-http1`, `-http2`), each
#            its own data, a TLS listener (LOAD_CARGO_PORT, + 1), crates.io as the upstream and
#            an index TTL of LOAD_CARGO_INDEX_TTL (so warm runs ask upstream nothing), pinned to
#            LOAD_CARGO_SERVER_CPUS; the CA copied to the client, and the name in its /etc/hosts
#   client   rust pinned with mise (LOAD_CARGO_RUST) and a project with LOAD_CARGO_DEPENDENCIES,
#            its Cargo.lock resolved straight from crates.io once: the lockfile every run fetches
#   compare  LOAD_CARGO_RUNS runs; in each, for each version in turn (the order alternating by
#            run): `cold`, `cargo fetch --locked` into an empty CARGO_HOME with the cache emptied
#            and restarted first; `warm`, the same with the cache full; `update`, `cargo update`
#            into an empty CARGO_HOME (the whole resolution through the warm sparse index). Each
#            measured: wall seconds, the unit's CPU seconds (its cgroup), its requests, and the
#            connections kernel TLS took and those that stayed in user space as HTTP/2
#   stop     stop and remove the units, their data and the client's directory
# Usage: cargo.sh setup client compare stop
# results.jsonl, one object per measurement: run, version, phase, seconds, cpu_seconds, requests,
# ktls_conns, h2_conns, crates (the .crate files in CARGO_HOME after a fetch).
# Needs sudo on the server; mise and curl on the client. Remote snippets are single-quoted on
# purpose: they expand on the hosts.
# shellcheck disable=SC2016
set -euo pipefail
: "${E2E_SERVER:?set E2E_SERVER to the SSH target of the server host}"
: "${E2E_CLIENT:?set E2E_CLIENT to the SSH target of the client host}"
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
UNIT=${LOAD_CARGO_UNIT:-cachedaddy-cargo}
PORT=${LOAD_CARGO_PORT:-18340}
ADMIN_PORT=${LOAD_CARGO_ADMIN_PORT:-28340}
NAME=${LOAD_CARGO_NAME:-crates.cache.test}
CPUS=${LOAD_CARGO_SERVER_CPUS:-0-3}
RUNS=${LOAD_CARGO_RUNS:-3}
INDEX_TTL=${LOAD_CARGO_INDEX_TTL:-6h}
DIR=${LOAD_CARGO_CLIENT_DIR:-load-cargo} # on the client, under its home
RUST=${LOAD_CARGO_RUST:-1.100.0}
TARGET=${LOAD_CARGO_TARGET:-x86_64-unknown-linux-gnu}
# A service's dependency tree: some 300 to 400 crates for one target.
DEPENDENCIES=${LOAD_CARGO_DEPENDENCIES:-'tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
clap = { version = "4", features = ["derive"] }
reqwest = { version = "0.12", features = ["json", "rustls-tls"] }
axum = "0.8"
tower-http = { version = "0.6", features = ["full"] }
sqlx = { version = "0.8", features = ["runtime-tokio", "postgres", "mysql", "sqlite", "chrono", "uuid"] }
aws-sdk-s3 = "1"
aws-config = "1"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "json"] }
chrono = { version = "0.4", features = ["serde"] }
uuid = { version = "1", features = ["v4", "serde"] }
regex = "1"
rand = "0.9"
image = "0.25"
tonic = "0.13"
prost = "0.13"
anyhow = "1"
thiserror = "2"'}
VERSIONS="http1 http2"

port_of() { case $1 in http1) echo "$PORT" ;; http2) echo $((PORT + 1)) ;; esac; }
admin_of() { case $1 in http1) echo "127.0.0.1:$ADMIN_PORT" ;; http2) echo "127.0.0.1:$((ADMIN_PORT + 1))" ;; esac; }

setup() {
  record_run "$@"
  on_server "$E2E_BINARY" "$UNIT" "$PORT" "$ADMIN_PORT" "$NAME" "$CPUS" "$INDEX_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 name=$5 cpus=$6 ttl=$7
case $unit in cachedaddy-?*) ;; *) echo "refusing unit $unit: not cachedaddy-*" >&2; exit 1 ;; esac
# Kernel TLS needs the module before the units start: they probe for it at startup.
sudo modprobe tls 2>/dev/null || echo "the tls module cannot be loaded: no kernel TLS"
tls=$HOME/load-cargo-tls
if [ -d "$tls" ]; then rm -r -- "$tls"; fi
mkdir -p "$tls" && cd "$tls"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 -subj /CN=cargo-ca \
  -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$name" \
  -keyout key.pem -out cert.csr 2>/dev/null
printf 'subjectAltName=DNS:%s\n' "$name" >san.ext
openssl x509 -req -in cert.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 7 -extfile san.ext \
  -out cert.pem 2>/dev/null
i=0
for version in http1 http2; do
  u=$unit-$version p=$((port + i)) a=127.0.0.1:$((admin + i))
  i=$((i + 1))
  sudo systemctl stop "$u" 2>/dev/null || true
  id "$u" >/dev/null 2>&1 ||
    sudo useradd --system --home-dir "/var/lib/$u" --no-create-home --shell /usr/sbin/nologin "$u"
  sudo install -d -m 0755 "/usr/local/lib/$u"
  sudo install -m 0755 "$binary" "/usr/local/lib/$u/cachedaddy"
  sudo install -d -m 0750 -o root -g "$u" "/etc/$u"
  sudo install -m 0640 -o root -g "$u" cert.pem key.pem "/etc/$u/"
  config=$(mktemp -p "$HOME")
  cat >"$config" <<TOML
[log]
format = "json"

[admin]
address = "$a"

[spool]
path = "/var/lib/$u/spool"

[[listener]]
address = "0.0.0.0:$p"
tls = { cert = "/etc/$u/cert.pem", key = "/etc/$u/key.pem", http_version = "$version" }

[[cache]]
name = "crates"
type = "crates"
hosts = ["$name"]
http_version = "$version"
index_ttl = "$ttl"

[blob]
type = "fs"
path = "/var/lib/$u/blobs"

[metadata]
type = "redb"
path = "/var/lib/$u/metadata.redb"
TOML
  sudo install -m 0640 -o root -g "$u" "$config" "/etc/$u/config.toml"
  rm -- "$config"
  sudo -u "$u" "/usr/local/lib/$u/cachedaddy" check-config --config "/etc/$u/config.toml" >/dev/null
  sudo tee "/etc/systemd/system/$u.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy crates cache for cargo.sh ($version)

[Service]
Type=exec
User=$u
Group=$u
ExecStart=/usr/local/lib/$u/cachedaddy serve --config /etc/$u/config.toml
CPUAffinity=$cpus
StandardOutput=null
LimitNOFILE=65536
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/var/lib/$u
StateDirectory=$u
StateDirectoryMode=0750
UNIT
done
sudo systemctl daemon-reload
echo "units ready; kernel: $(uname -r); tls module: $(lsmod | grep -c '^tls ' || true)"
EOF
  check $? "cargo: units installed"
  local ca
  ca=$(on_server <<<'cat "$HOME/load-cargo-tls/ca.pem"')
  # The CA, and the cache's name resolving to the server (one line of /etc/hosts, marked).
  on_client "$DIR" "$ca" "$E2E_SERVER_ADDR" "$NAME" <<'EOF'
set -eu
mkdir -p "$HOME/$1" && printf '%s\n' "$2" >"$HOME/$1/ca.pem"
sudo sed -i '/# cachedaddy cargo.sh$/d' /etc/hosts
printf '%s %s # cachedaddy cargo.sh\n' "$3" "$4" | sudo tee -a /etc/hosts >/dev/null
EOF
  check $? "cargo: the test CA and the cache's name on the client"
}

client() {
  on_client "$DIR" "$RUST" "$DEPENDENCIES" "$TARGET" <<'EOF'
set -euo pipefail
base=$HOME/$1 rust=$2 dependencies=$3 target=$4
mkdir -p "$base/project/src"
cd "$base"
printf '[tools]\nrust = { version = "%s", profile = "minimal" }\n' "$rust" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
cargo=$(mise exec -- rustup which cargo)
PATH=$(dirname "$cargo"):$PATH
printf '[package]\nname = "load-cargo"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n%s\n' \
  "$dependencies" >project/Cargo.toml
printf 'fn main() {}\n' >project/src/main.rs
home=$base/home-direct
if [ -d "$home" ]; then rm -r -- "$home"; fi
(cd project && CARGO_HOME=$home cargo generate-lockfile -q)
rm -r -- "$home"
echo "$(cargo --version); the lockfile has $(grep -c '^name = ' project/Cargo.lock) packages"
EOF
  check $? "cargo: rust pinned, project resolved"
}

# Empties a version's cache and starts it again.
fresh() { # <version>
  on_server "$UNIT-$1" "$(admin_of "$1")" <<'EOF'
set -eu
unit=$1 admin=$2
sudo systemctl stop "$unit"
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
for _ in $(seq 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit did not become ready" >&2; exit 1
EOF
}

# The unit's CPU microseconds, its requests, and its kernel TLS connections and HTTP/2 fallbacks.
counters() { # <version>
  on_server "$UNIT-$1" "$(admin_of "$1")" <<'EOF'
cg=/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$1")
m=$(curl -fsS "http://$2/metrics")
sum() { # <metric name> [<label text the line must hold>]
  awk -v name="$1" -v label="${2:-}" '($1 == name || index($1, name "{") == 1) && index($0, label) { n += $NF } END { printf "%d", n }' <<<"$m"
}
echo "$(awk '/^usage_usec/ { print $2 }' "$cg/cpu.stat") $(sum http_server_request_duration_seconds_count) $(sum cachedaddy_tls_kernel_connections_total) $(sum cachedaddy_tls_kernel_fallbacks_total 'reason="http2"')"
EOF
}

# One cargo run on the client into an empty CARGO_HOME: its seconds and the .crate files fetched.
cargo_run() { # <version> <phase>
  on_client "$DIR" "$NAME" "$(port_of "$1")" "$2" "$TARGET" <<'EOF'
set -euo pipefail
base=$HOME/$1 name=$2 port=$3 phase=$4 target=$5
cd "$base"
cargo=$(mise exec -- rustup which cargo)
PATH=$(dirname "$cargo"):$PATH
home=$base/home work=$base/work
for path in "$home" "$work"; do if [ -d "$path" ]; then rm -r -- "$path"; fi; done
mkdir -p "$home" "$work"
cp -r project/. "$work/"
printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+https://%s:%s/index/"\n\n[http]\ncainfo = "%s"\n' \
  "$name" "$port" "$base/ca.pem" >"$home/config.toml"
start=$(date +%s.%N)
case $phase in
  cold | warm) (cd "$work" && CARGO_HOME=$home cargo fetch --locked --target "$target" 2>"$base/$phase.err") ;;
  update) (cd "$work" && CARGO_HOME=$home cargo update 2>"$base/$phase.err") ;;
esac || { tail -20 "$base/$phase.err" >&2; exit 1; }
end=$(date +%s.%N)
crates=0 # cargo update downloads no .crate file
if [ -d "$home/registry/cache" ]; then crates=$(find "$home/registry/cache" -name '*.crate' | wc -l); fi
echo "$(echo "$end - $start" | bc) $crates"
rm -r -- "$home" "$work"
EOF
}

measure() { # <run> <version> <phase>
  local before after line rc=0
  before=$(counters "$2")
  line=$(cargo_run "$2" "$3") || rc=$?
  check "$rc" "cargo: run $1 $2 $3"
  [ "$rc" = 0 ] || exit 1
  after=$(counters "$2")
  result "$(awk -v run="$1" -v v="$2" -v phase="$3" '{
    printf "{\"run\":%d,\"version\":\"%s\",\"phase\":\"%s\",\"seconds\":%.3f,\"crates\":%d,", run, v, phase, $1, $2
    printf "\"cpu_seconds\":%.3f,\"requests\":%d,\"ktls_conns\":%d,\"h2_conns\":%d}", ($7 - $3) / 1e6, $8 - $4, $9 - $5, $10 - $6
  }' <<<"$line $before $after")"
  log "$(jq -r '"run \(.run) \(.version) \(.phase | . + " " * (6 - length)) \(.seconds) s  server \(.cpu_seconds) cpu-s  \(.requests) requests  \(.crates) crates  kTLS conns \(.ktls_conns)  HTTP/2 conns \(.h2_conns)"' \
    <<<"$(tail -1 "$LOAD_RUN/results.jsonl")")"
}

compare() {
  local run version order
  for run in $(seq "$RUNS"); do
    order=$VERSIONS
    [ $((run % 2)) = 0 ] && order=$(tr ' ' '\n' <<<"$VERSIONS" | tac | tr '\n' ' ')
    for version in $order; do
      fresh "$version"
      check $? "cargo: $UNIT-$version emptied and started"
      measure "$run" "$version" cold
      measure "$run" "$version" warm
      measure "$run" "$version" update
    done
  done
  log "medians (seconds, server cpu-s):"
  jq -rs 'group_by([.version, .phase])[] | "\(.[0].version) \(.[0].phase): \(map(.seconds) | sort | .[length / 2 | floor]) s, \(map(.cpu_seconds) | sort | .[length / 2 | floor]) cpu-s over \(length) runs"' \
    "$LOAD_RUN/results.jsonl" | tee -a "$LOAD_RUN/results.txt"
}

stop() {
  for version in $VERSIONS; do uninstall_unit "$UNIT-$version"; done
  on_server <<<'if [ -d "$HOME/load-cargo-tls" ]; then rm -r -- "$HOME/load-cargo-tls"; fi'
  on_client "$DIR" <<<'if [ -d "$HOME/$1" ]; then rm -r -- "$HOME/$1"; fi; sudo sed -i "/# cachedaddy cargo.sh\$/d" /etc/hosts'
}

for step in "$@"; do
  echo "== $step"
  case $step in
    setup | client | compare | stop) "$step" ;;
    *) echo "unknown step $step (setup, client, compare, stop)" >&2; exit 1 ;;
  esac
done
