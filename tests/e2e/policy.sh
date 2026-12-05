#!/usr/bin/env bash
# Upstreams that ask the cache to slow down (429, or 503 with Retry-After), and slow
# revalidations (`fetch.revalidate_timeout`), with real clients. One unit on the server
# (E2E_POLICY_UNIT, plain HTTP on E2E_POLICY_PORT) has an npm, a PyPI, a crates, a Go and an OCI
# cache, whose upstreams are a forwarding proxy on the client (throttle-proxy.py: npm, PyPI's
# index, crates.io, the Go proxy on one port, ghcr.io on another) that the test tells to answer
# 429 or to slow down.
#   setup    installs the binary as the unit with its own user, configuration and data
#            directory (metadata TTLs of E2E_POLICY_TTL, revalidate_timeout E2E_POLICY_REVALIDATE);
#            installs go and rust on the client (E2E_POLICY_GO and E2E_POLICY_RUST, by mise) and
#            starts the proxy there.
#   warm     each client through the cache into an empty client cache: npm, pip, cargo, go,
#            podman.
#   hold     the proxy answers 429 with Retry-After E2E_POLICY_RETRY_AFTER; past the TTLs, the
#            same installs succeed from stale copies, the proxy is asked at most once per origin,
#            and new packages (misses) get 503 with Retry-After: how each client reacts (exit
#            status, time, requests it made) is printed. Then the proxy recovers and, once the
#            hold is over, the misses install.
#   slow     the proxy waits E2E_POLICY_SLOW seconds before each answer; past the TTLs, the warm
#            installs are answered from stale copies within revalidate_timeout while the
#            revalidations finish behind them.
#   stop     stops and disables the unit and the proxy, deletes their files and the
#            unit's user.
# Needs sudo on the server; podman and mise with node and python (tests/lab's client; lib.sh: the
# proxies) on the client.
# Usage: policy.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_POLICY_UNIT:-cachedaddy-policy}
E2E_ADMIN=${E2E_POLICY_ADMIN:-127.0.0.1:28157}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_POLICY_PORT:-18157}
PROXY_PORT=${E2E_POLICY_PROXY_PORT:-18158}
OCI_PROXY_PORT=${E2E_POLICY_OCI_PROXY_PORT:-18159}
CLIENT_ADDR=${E2E_POLICY_CLIENT_ADDR:-${E2E_CLIENT#*@}}
HOST=$E2E_SERVER_ADDR
BASE="http://$HOST:$PORT"
DIR=${E2E_POLICY_CLIENT_DIR:-e2e-policy} # on the client, under its home
GO=${E2E_POLICY_GO:-1.27.3}     # the clients setup installs on the client, in DIR/tools
RUST=${E2E_POLICY_RUST:-1.100.0}
TTL=${E2E_POLICY_TTL:-20s}
REVALIDATE=${E2E_POLICY_REVALIDATE:-2s}
RETRY_AFTER=${E2E_POLICY_RETRY_AFTER:-30}
SLOW=${E2E_POLICY_SLOW:-8}
# What each client installs: warm (then served stale), and new ones (misses during the hold).
NPM_WARM=${E2E_POLICY_NPM_WARM:-is-number@7.0.0}
NPM_NEW=${E2E_POLICY_NPM_NEW:-is-odd@3.0.1}
PIP_WARM=${E2E_POLICY_PIP_WARM:-six==1.17.0}
PIP_NEW=${E2E_POLICY_PIP_NEW:-idna==3.10}
CRATE_WARM=${E2E_POLICY_CRATE_WARM:-itoa@1.0.14}
CRATE_NEW=${E2E_POLICY_CRATE_NEW:-ryu@1.0.18}
GO_WARM=${E2E_POLICY_GO_WARM:-golang.org/x/text@v0.21.0}
GO_NEW=${E2E_POLICY_GO_NEW:-golang.org/x/sync@v0.10.0}
OCI_WARM=${E2E_POLICY_OCI_WARM:-containerd/busybox:1.36}
OCI_NEW=${E2E_POLICY_OCI_NEW:-containerd/alpine:3.14.0}

proxy() { # <path and query>: the proxy's control answer
  ssh -o BatchMode=yes "$E2E_CLIENT" "curl -fsS $(printf %q "http://127.0.0.1:$1")"
}
both() { proxy "$PROXY_PORT$1" && proxy "$OCI_PROXY_PORT$1"; }

# Runs one client on the client host: run_client <eco> <package> <run name>; prints the time it
# took and returns its exit status. Each run starts with empty client caches.
run_client() {
  local eco=$1 package=$2 run=$3
  on_client "$eco" "$package" "$run" "$DIR" "$BASE" "$HOST:$PORT" >"$E2E_OUT/policy-$eco-$run.log" 2>&1 <<'EOF'
set -u
eco=$1 package=$2 run=$3 base=$5 authority=$6
# go and rust from tools/ (setup), npm and pip3 from the client's own node and python, on PATH
# directly: HOME changes for each client, and mise's shims would look for their configuration
# there. rustup's own cargo: the toolchain comes from RUSTUP_HOME, whatever CARGO_HOME a run sets.
eval "$(cd "$HOME/$4/tools" && mise env -s bash)" || exit 1
export RUSTUP_HOME=$HOME/.rustup
work=$HOME/$4/$eco-$run
if [ -e "$work" ]; then chmod -R u+w "$work" && rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work" || exit 1
started=$(date +%s.%N)
set -x
case $eco in
npm)
  echo '{"name":"t","version":"1.0.0"}' >package.json
  HOME=$work npm install --no-audit --no-fund --registry "$base/npm/" --cache "$work/cache" "$package" ;;
pip)
  HOME=$work pip3 download --no-deps --no-cache-dir --disable-pip-version-check -d "$work/d" \
    --index-url "$base/pypi/simple/" --trusted-host "${authority%:*}" "$package" ;;
cargo)
  mkdir -p src home && echo 'fn main() {}' >src/main.rs
  printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n%s = "=%s"\n' "${package%@*}" "${package#*@}" >Cargo.toml
  printf '[source.crates-io]\nreplace-with = "cache"\n\n[source.cache]\nregistry = "sparse+%s/crates/index/"\n' "$base" >home/config.toml
  CARGO_HOME=$work/home cargo fetch ;;
go)
  GOPATH=$work/gopath GOMODCACHE=$work/gopath/pkg/mod GOPROXY="$base/go" GOFLAGS=-modcacherw GOTOOLCHAIN=local \
    go mod download -json "$package" ;;
podman)
  export XDG_RUNTIME_DIR=$work/run && mkdir -p "$work/run"
  podman --root "$work/storage" --runroot "$work/run" pull --tls-verify=false "$authority/ghcr.io/$package" ;;
esac
status=$?
set +x
echo "took $(echo "$(date +%s.%N) - $started" | bc) s, exit $status"
exit $status
EOF
  local status=$?
  printf '  %-7s %-30s %-6s %s\n' "$eco" "$package" "$run" "$(tail -1 "$E2E_OUT/policy-$eco-$run.log")"
  return $status
}

clients() { # <warm|new> <run name>: every client; exit status 0 when every one succeeded
  local set=$1 run=$2 ok=0
  local npm=$NPM_WARM pip=$PIP_WARM crate=$CRATE_WARM go=$GO_WARM oci=$OCI_WARM
  if [ "$set" = new ]; then npm=$NPM_NEW pip=$PIP_NEW crate=$CRATE_NEW go=$GO_NEW oci=$OCI_NEW; fi
  run_client npm "$npm" "$run" || ok=1
  run_client pip "$pip" "$run" || ok=1
  run_client cargo "$crate" "$run" || ok=1
  run_client go "$go" "$run" || ok=1
  run_client podman "$oci" "$run" || ok=1
  return $ok
}

# The requests each client made in a window, by result and status (the access lines).
answered() { # <since>
  access_since "$1" | jq -r '"\(.cache) \(.status) \(.result)"' | sort | uniq -c | sed 's/^/  /'
}

ttl_seconds() { echo "${TTL%s}"; }

for step in "$@"; do
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$CLIENT_ADDR" "$PROXY_PORT" "$OCI_PROXY_PORT" "$TTL" "$REVALIDATE" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 client=$6 proxy=$7 oci_proxy=$8 ttl=$9 revalidate=${10}
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
up=http://$client:$proxy
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/npm"
upstream = "$up/npm"
metadata_ttl = "$ttl"
fetch = { revalidate_timeout = "$revalidate" }

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"
upstream = "$up/pypi/simple"
file_hosts = ["files.pythonhosted.org"]
ttl = "$ttl"
fetch = { revalidate_timeout = "$revalidate" }

[[cache]]
name = "crates"
type = "crates"
hosts = ["$host"]
path_prefix = "/crates"
index = "sparse+$up/crates-index"
download = "$up/crates-dl/crates"
index_ttl = "$ttl"
fetch = { revalidate_timeout = "$revalidate" }

[[cache]]
name = "go"
type = "go"
hosts = ["$host"]
path_prefix = "/go"
upstream = "$up/go"
metadata_ttl = "$ttl"
fetch = { revalidate_timeout = "$revalidate" }

[[cache]]
name = "oci"
type = "oci"
hosts = ["$host"]
ttl = "$ttl"
default_registry = "ghcr.io"
fetch = { revalidate_timeout = "$revalidate", redirect_hosts = ["pkg-containers.githubusercontent.com"] }

[cache.registries."ghcr.io"]
upstream = "http://$client:$oci_proxy"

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
Description=cachedaddy policy end-to-end cache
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
sudo systemctl restart "$unit"
EOF
    check $? "policy: $E2E_UNIT installed"
    wait_ready
    on_client "$DIR" "$GO" "$RUST" >"$E2E_OUT/policy-client.log" 2>&1 <<'EOF'
set -eu
mkdir -p "$HOME/$1/tools" && cd "$HOME/$1/tools"
# The minimal profile: rustc, cargo and the standard library, no docs.
printf '[tools]\ngo = "%s"\nrust = { version = "%s", profile = "minimal" }\n' "$2" "$3" >mise.toml
mise trust -q mise.toml && mise install -q
mise exec -- go version && mise exec -- cargo --version
EOF
    check $? "policy: the client has go $GO and rust $RUST (log: $E2E_OUT/policy-client.log)"
    sync_repo "$E2E_CLIENT" # the proxies are the repository's Python (lib.sh)
    on_client "$DIR" "$PROXY_PORT" "$OCI_PROXY_PORT" <<'EOF'
set -eu
dir=$HOME/$1
mkdir -p "$dir"
# Each proxy in a session of its own: the pid is its process group's, which stops all of it.
for port in "$2" "$3"; do
  if [ -e "$dir/proxy-$port.pid" ]; then kill -- -"$(cat "$dir/proxy-$port.pid")" 2>/dev/null || true; fi
done
setsid mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:throttle-proxy -- "$2" /npm=https://registry.npmjs.org /pypi=https://pypi.org \
  /crates-index=https://index.crates.io /crates-dl=https://static.crates.io /go=https://proxy.golang.org \
  >"$dir/proxy-$2.log" 2>&1 </dev/null & echo $! >"$dir/proxy-$2.pid"
setsid mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:throttle-proxy -- "$3" /=https://ghcr.io >"$dir/proxy-$3.log" 2>&1 </dev/null &
echo $! >"$dir/proxy-$3.pid"
sleep 1
curl -fsS "http://127.0.0.1:$2/_counts" && curl -fsS "http://127.0.0.1:$3/_counts"
EOF
    check $? "policy: the throttling proxies run on the client"
    ;;

  warm)
    clients warm warm
    check $? "policy: every client installs through the cache"
    ;;

  hold)
    both /_off >/dev/null
    since=$(server_now)
    before=$(both /_counts | jq -s 'map(.forwarded + .throttled) | add')
    both "/_throttle?status=429&retry_after=$RETRY_AFTER&seconds=600" >/dev/null
    echo "  the proxies answer 429 (Retry-After: $RETRY_AFTER); waiting out the TTLs ($TTL)"
    sleep $(($(ttl_seconds) + 2))
    clients warm stale
    check $? "policy: during a hold the warm installs succeed from stale copies"
    clients new held
    echo "  the misses' exits above are the clients' reaction to 503 with Retry-After"
    counts=$(both /_counts | jq -s -c .)
    asked=$(jq 'map(.forwarded + .throttled) | add' <<<"$counts")
    echo "  proxies: $counts (asked $((asked - before)) times since the hold began)"
    answered "$since"
    m=$(metrics)
    for name in cachedaddy_upstream_holds_total cachedaddy_held_total cachedaddy_stale_total; do
      echo "  $name $(metric_sum "$name" <<<"$m")"
    done
    # A hold lasts Retry-After: an origin is asked again only once it is over, so every 429 the
    # proxies sent started a hold, and no two of one proxy's came closer than Retry-After.
    throttled=$(jq 'map(.throttled) | add' <<<"$counts")
    holds=$(metric_sum cachedaddy_upstream_holds_total <<<"$m")
    gaps=$(on_client "$DIR" "$PROXY_PORT" "$OCI_PROXY_PORT" <<'EOF'
for port in "$2" "$3"; do
  grep ' 429 ' "$HOME/$1/proxy-$port.log" | cut -c1-8 | while read -r t; do date -d "$t" +%s; done |
    awk 'NR > 1 { print $1 - last } { last = $1 }'
done
EOF
    )
    echo "  429s sent: $throttled, holds started: $holds, seconds between one proxy's 429s: ${gaps//$'\n'/ }"
    ok=0
    if [ "$throttled" -lt 1 ] || [ "$throttled" -gt "$holds" ]; then ok=1; fi
    for gap in $gaps; do
      if [ "$gap" -lt $((RETRY_AFTER - 1)) ]; then ok=1; fi
    done
    check "$ok" "policy: a held origin is asked again only once its Retry-After has passed"
    ssh -o BatchMode=yes "$E2E_SERVER" "journalctl -u $E2E_UNIT --since '$since' -o cat --no-pager 2>/dev/null | grep -c 'asked the cache to slow down; holding' || true" |
      sed 's/^/  WARN lines for holds: /'
    # Recovery: the proxies answer again; once the hold is over the misses install.
    both /_off >/dev/null
    sleep $((RETRY_AFTER + 2))
    clients new recovered
    check $? "policy: once the hold is over the misses install"
    ;;

  slow)
    both /_off >/dev/null
    both "/_slow?seconds=$SLOW&for=300" >/dev/null
    echo "  the proxies wait $SLOW s before each answer; waiting out the TTLs ($TTL)"
    sleep $(($(ttl_seconds) + 2))
    m=$(metrics)
    before=$(metric_sum cachedaddy_revalidate_timeouts_total <<<"$m")
    since=$(server_now)
    clients warm slow
    check $? "policy: warm installs succeed while revalidations are slow"
    after=$(metric_sum cachedaddy_revalidate_timeouts_total <<<"$(metrics)")
    echo "  cachedaddy_revalidate_timeouts_total +$((after - before))"
    if [ $((after - before)) -ge 1 ]; then ok=0; else ok=1; fi
    check "$ok" "policy: slow revalidations were answered from the stale copy"
    answered "$since"
    both /_off >/dev/null
    ;;

  stop)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now -q "$unit"
for path in "/etc/systemd/system/$unit.service" "/etc/$unit/config.toml"; do
  if sudo test -e "$path"; then sudo rm -- "$path"; fi
done
sudo rmdir "/etc/$unit" 2>/dev/null
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo rmdir "/var/lib/$unit" 2>/dev/null
sudo systemctl daemon-reload
EOF
    on_client "$DIR" "$PROXY_PORT" "$OCI_PROXY_PORT" <<'EOF'
dir=$HOME/$1
for port in "$2" "$3"; do
  if [ -e "$dir/proxy-$port.pid" ]; then kill -- -"$(cat "$dir/proxy-$port.pid")" 2>/dev/null; fi
done
chmod -R u+w "$dir" 2>/dev/null
rm -r -- "$dir"
EOF
    check $? "policy: stopped and cleaned up"
    uninstall_unit "$E2E_UNIT"
    check $? "policy: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
