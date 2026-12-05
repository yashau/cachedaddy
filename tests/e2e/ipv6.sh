#!/usr/bin/env bash
# IPv6 end to end (the docs, *IPv6*), on three hosts that share a network segment: the server
# (cachedaddy), the client and the backends host (PostgreSQL and an S3 store, as replicas.sh
# uses them). The segment needs no IPv6 routing: `addrs` gives each host a unique local address
# (E2E_V6_*) on E2E_V6_IFACE, at run time only (`ip -6 addr add` plus a systemd-networkd drop-in
# under /run, so a networkd restart, as an unattended upgrade does, keeps it; a reboot drops it).
#   addrs       add the addresses (`unaddrs` removes them)
#   origin      start an origin on the backends host bound to its IPv6 address alone
#   backends    make PostgreSQL listen on the backends host's IPv6 address and admit the server
#               (a conf.d file and pg_hba lines; `clean` restores both)
#   start       two replicas on the server: cachedaddy-v6 (port 18180, a listener behind a proxy
#               on 18183, internal 18190) and cachedaddy-v6b (18182, internal 18191), on [::],
#               PostgreSQL by its IPv6 address (hostaddr, TLS verify-full), S3 by an IPv6
#               endpoint, the origin by its IPv6 literal, advertising the server's IPv6 address
#   clients     from the client: curl by literal, another spelling and IPv4 through the same
#               socket; an allowlist by IPv6 address; pip and apt by literal; npm by a name with
#               only an AAAA record (npm cannot use a bracketed literal); the access log's clients
#   proxy       nginx on the client over IPv6 setting `Forwarded: for="[...]"`, the forwarded
#               client judged by its prefix
#   stream      a slow object asked of replica 1, then replica 2: replica 2 streams it from
#               replica 1 over IPv6; the bytes equal, the stream counted
#   activation  on the server: a [::] socket from systemd-socket-activate, served over both
#               families; the same with ipv6_only = true, refused; a handover on [::] under
#               requests over both families
#   nat64       on the backends host: tayga with a network-specific /96, an IPv4-only origin on
#               the client reached through it, and the redirect guard with and without
#               fetch.nat64_prefixes (needs tayga and E2E_BINARY on the backends host too,
#               E2E_V6_BIN_B)
#   k3s         on the backends host: k3s single-stack IPv6 (E2E_V6_K3S_VERSION, by default
#               tests/lab/versions.sh's K3S_VERSION, installed by the installer the lab put in
#               ~/ipv6-e2e), the chart (rendered here with helm and ipv6-k3s-values.yaml) with
#               two replicas, SingleStack IPv6 Services, probes, the Services from a pod, a
#               NodePort from the client, and one pod streaming from the other; k3s uninstalled
#               at the end. Needs the image on the backends host as an OCI archive (E2E_V6_IMAGE,
#               tagged localhost/cachedaddy:ipv6-e2e)
#   clean       stop everything, drop the schema, empty the key prefix, restore PostgreSQL, remove
#               nginx and the files
# Usage: ipv6.sh addrs origin backends start clients proxy stream activation nat64 k3s clean unaddrs
#
# `tests/lab/lab.sh ipv6` puts what nat64 and k3s need on the backends host (tayga, the k3s
# installer, the binary and the image), and `lab.sh env` prints the variables for the lab's
# hosts (its PostgreSQL's E2E_V6_PG_CONF and E2E_V6_PG_UNIT, the interface).
# PostgreSQL and S3 come from an environment file on the server (E2E_V6_ENV, as replicas.sh's
# E2E_REP_ENV: PG* and S3_*/AWS_*), PostgreSQL's certificate checked for E2E_V6_TLS_NAME. Nothing
# secret is written to a configuration file or a command line.
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

: "${E2E_BACKENDS:?set E2E_BACKENDS to the SSH target of the backends host}"
IFACE=${E2E_V6_IFACE:-eth0}
V6_SERVER=${E2E_V6_SERVER:-fd00:cad::10}
V6_CLIENT=${E2E_V6_CLIENT:-fd00:cad::11}
V6_BACKENDS=${E2E_V6_BACKENDS:-fd00:cad::12}
V6_LEN=${E2E_V6_LEN:-64}
ENV_FILE=${E2E_V6_ENV:-/etc/cachedaddy-test/secrets.env}
TLS_NAME=${E2E_V6_TLS_NAME:?set E2E_V6_TLS_NAME to the name on the PostgreSQL server certificate}
PG_CONF=${E2E_V6_PG_CONF:-/etc/postgresql/18/main}
PG_UNIT=${E2E_V6_PG_UNIT:-postgresql@18-main}
BINARY=${E2E_V6_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
BIN_B=${E2E_V6_BIN_B:-ipv6-e2e/cachedaddy}
IMAGE=${E2E_V6_IMAGE:-ipv6-e2e/image.tar}
# shellcheck source=../lab/versions.sh
. "$E2E_DIR/../lab/versions.sh"
K3S_VERSION=${E2E_V6_K3S_VERSION:-$K3S_VERSION}
NAT64_PREFIX=${E2E_V6_NAT64_PREFIX:-fd00:cad:64::}
SCHEMA=ipv6_e2e
PREFIX=ipv6-e2e/
CONF=/etc/cachedaddy-v6
DATA=/var/lib/cachedaddy-v6
NAME=cache-v6.test
out=$E2E_OUT/ipv6.txt
log() { echo "$*" | tee -a "$out"; }
on_backends() { remote "$E2E_BACKENDS" "$@"; }
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}

# Adds (or with "del", removes) <address> on the interface of <host>, run time only.
address() { # <add|del> <target> <address>
  remote "$2" "$1" "$IFACE" "$3" "$V6_LEN" <<'EOF'
set -eu
network=$(ls /run/systemd/network/*"$2"*.network 2>/dev/null | head -1 || true)
if [ "$1" = add ]; then
  sudo ip -6 addr replace "$3/$4" dev "$2" nodad
  if [ -n "$network" ]; then
    sudo install -d "$network.d"
    printf '[Network]\nAddress=%s/%s\n' "$3" "$4" | sudo tee "$network.d/ipv6-e2e.conf" > /dev/null
  fi
else
  [ -n "$network" ] && sudo rm -f "$network.d/ipv6-e2e.conf" && { sudo rmdir "$network.d" 2>/dev/null || true; }
  sudo ip -6 addr del "$3/$4" dev "$2" 2>/dev/null || true
fi
ip -br -6 addr show dev "$2"
EOF
}

for step in "$@"; do
  log "== $step"
  case "$step" in
    addrs)
      address add "$E2E_SERVER" "$V6_SERVER"; address add "$E2E_CLIENT" "$V6_CLIENT"
      address add "$E2E_BACKENDS" "$V6_BACKENDS"
      log "server reaches backends: $(on_server "$V6_BACKENDS" <<<'ping -6 -c1 -W2 "$1" > /dev/null && echo yes || echo no')"
      ;;
    unaddrs)
      address del "$E2E_SERVER" "$V6_SERVER"; address del "$E2E_CLIENT" "$V6_CLIENT"
      address del "$E2E_BACKENDS" "$V6_BACKENDS"
      ;;
    origin)
      sync_repo "$E2E_BACKENDS" # the origin is the repository's Python (lib.sh)
      on_backends "$V6_BACKENDS" <<'EOF'
sudo systemctl stop ipv6-origin 2>/dev/null || true; sudo systemctl reset-failed ipv6-origin 2>/dev/null || true
sudo systemd-run --quiet --unit=ipv6-origin -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:ipv6-origin -- "$1" 18181
sleep 1; ss -ltn | grep 18181
EOF
      ;;
    backends)
      on_backends "$PG_CONF" "$PG_UNIT" "$V6_BACKENDS" "$V6_SERVER" "$V6_CLIENT" <<'EOF'
set -eu
current=$(sudo grep -rh '^listen_addresses' "$1/postgresql.conf" "$1/conf.d/" 2>/dev/null | tail -1 | sed "s/.*= *'\(.*\)'.*/\1/")
[ -f "$1/pg_hba.conf.pre-ipv6-e2e" ] || sudo cp "$1/pg_hba.conf" "$1/pg_hba.conf.pre-ipv6-e2e"
echo "listen_addresses = '${current:-localhost},$3'" | sudo tee "$1/conf.d/zz-ipv6-e2e.conf"
printf 'host  all  all  %s/128  scram-sha-256\n' "$4" "$5" | sudo tee -a "$1/pg_hba.conf"
sudo systemctl restart "$2"; sleep 2; sudo ss -ltn | grep ':5432'
EOF
      ;;
    start)
      on_server "$BINARY" "$CONF" "$DATA" "$ENV_FILE" "$SCHEMA" "$PREFIX" "$TLS_NAME" "$V6_SERVER" \
        "$V6_CLIENT" "$V6_BACKENDS" "$NAME" <<'EOF'
set -eu
bin=$HOME/$1 conf=$2 data=$3 env=$4 schema=$5 prefix=$6 name=$7 server=$8 client=$9 backends=${10}
host=${11}
sudo install -d -o "$(id -un)" "$conf" "$data" "$data/a" "$data/b"
ca=$conf/pg-ca.pem
[ -s "$ca" ] || echo | openssl s_client -starttls postgres -connect "[$backends]:5432" 2>/dev/null | openssl x509 > "$ca"
secret=$conf/internal.secret
[ -s "$secret" ] || (umask 077; openssl rand -hex 32 > "$secret"); chmod 0400 "$secret"
bucket=$(set -a; . "$env"; echo "$S3_BUCKET"); region=$(set -a; . "$env"; echo "$S3_REGION")
write() { # <name> <port> <admin> <internal port> <extra listener>
  cat > "$conf/$1.toml" <<TOML
[log]
format = "json"
[admin]
address = "$3"
[spool]
path = "$data/$1/spool"
[[listener]]
address = "[::]:$2"
$5
[internal]
address = "[::]:$4"
advertise = "$server"
secret_file = "$secret"
[[cache]]
name = "origin"
type = "http"
hosts = ["$server", "origin.v6.test"]
path_prefix = "/origin"
upstream = "http://[$backends]:18181"
paths = ["/**"]
class = "immutable"
fetch = { read_timeout = "5m", upstreams = { "http://[$backends]:18181" = { connect_timeout = "3s" } } }
[[cache]]
name = "members"
type = "http"
hosts = ["$server", "origin.v6.test"]
path_prefix = "/members"
upstream = "http://[$backends]:18181"
paths = ["/**"]
allow = ["$client/128", "2001:db8:1::/48"]
[[cache]]
name = "denied"
type = "http"
hosts = ["$server"]
path_prefix = "/denied"
upstream = "http://[$backends]:18181"
paths = ["/**"]
allow = ["fd00:dead::/64", "192.0.2.0/24"]
[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$server", "$host"]
path_prefix = "/pypi"
[[cache]]
name = "npm"
type = "npm"
hosts = ["$server", "$host"]
path_prefix = "/npm"
[[cache]]
name = "apt"
type = "apt"
hosts = ["$server", "$host"]
path_prefix = "/apt"
[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"
[blob]
type = "s3"
endpoint = "http://[$backends]:9000"
region = "$region"
bucket = "$bucket"
prefix = "$prefix"
[metadata]
type = "postgres"
host = "$name"
hostaddr = "$backends"
schema = "$schema"
ca_file = "$ca"
[coordination]
type = "postgres"
host = "$name"
hostaddr = "$backends"
schema = "$schema"
ca_file = "$ca"
TOML
}
write a 18180 "[::1]:18189" 18190 "[[listener]]
name = \"proxied\"
address = \"[::]:18183\"
trusted_proxies = [\"$client\"]
forwarded_headers = \"forwarded\""
write b 18182 "[::1]:18188" 18191 ""
for unit in "cachedaddy-v6 a [::1]:18189" "cachedaddy-v6b b [::1]:18188"; do
  set -- $unit
  sudo systemctl stop "$1" 2>/dev/null || true; sudo systemctl reset-failed "$1" 2>/dev/null || true
  sudo systemd-run --quiet --unit="$1" -p User="$(id -un)" -p EnvironmentFile="$env" "$bin" serve --config "$conf/$2.toml"
  for _ in $(seq 1 100); do curl -g -fs "http://$3/readyz" > /dev/null && break; sleep 0.2; done
  curl -g -fs "http://$3/readyz" > /dev/null || { journalctl -u "$1" -n 30 --no-pager; exit 1; }
  echo "$1 ready"; sudo ss -ltnp | grep "pid=$(systemctl show -p MainPID --value "$1")," | awk '{print "  " $4}'
done
EOF
      ;;
    clients)
      on_client "$V6_SERVER" "$E2E_SERVER_ADDR" "$NAME" <<'EOF' | tee -a "$out"
set -u
s=$1 v4=$2 name=$3
code() { curl -g -s -o /dev/null -w '%{http_code}' "$@"; }
echo "origin by literal: $(code "http://[$s]:18180/origin/small") $(code "http://[$s]:18180/origin/small")"
echo "another spelling of the literal: $(code -H "Host: [$(echo "$s" | tr a-f A-F)]:18180" "http://[$s]:18180/origin/small")"
echo "IPv4 through the same socket: $(code -H 'Host: origin.v6.test' "http://$v4:18180/origin/small")"
echo "allowlist by IPv6 address: allowed $(code "http://[$s]:18180/members/small"), refused $(code "http://[$s]:18180/denied/small")"
echo "the same cache by IPv4 (not listed): $(code -H 'Host: origin.v6.test' "http://$v4:18180/members/small")"
w=$HOME/ipv6-e2e; mkdir -p "$w"; cd "$w" || exit 1
python3 -m pip download -q --no-cache-dir --no-deps -d pip --index-url "http://[$s]:18180/pypi/simple/" \
  --trusted-host "[$s]:18180" six==1.17.0 2>&1 | tail -1
echo "pip by literal: $(ls pip)"
grep -q " $name" /etc/hosts || echo "$s $name # ipv6-e2e" | sudo tee -a /etc/hosts > /dev/null
mkdir -p npm && (cd npm && npm init -y > /dev/null && npm install --no-audit --no-fund --cache "$w/npm-cache" \
  --registry "http://$name:18180/npm/" left-pad@1.3.0 2>&1 | tail -1)
echo "npm by an AAAA-only name: $(ls npm/node_modules 2>/dev/null)"
mkdir -p apt/lists/partial apt/archives/partial
echo "deb [signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] http://[$s]:18180/apt/ubuntu $(. /etc/os-release; echo "$VERSION_CODENAME") main" > apt/v6.list
opts=(-o "Dir::Etc::SourceList=$w/apt/v6.list" -o Dir::Etc::SourceParts=/dev/null -o "Dir::State::Lists=$w/apt/lists"
  -o "Dir::Cache::Archives=$w/apt/archives" -o APT::Sandbox::User=root)
sudo apt-get "${opts[@]}" -q update 2>&1 | grep -E '^(Get|Hit|Err|E):' | head -2
(cd apt && sudo apt-get "${opts[@]}" -q download hello > /dev/null 2>&1; echo "apt by literal: $(ls ./*.deb 2>/dev/null)")
EOF
      log "access log clients: $(on_server <<<'journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value cachedaddy-v6)" --no-pager -o cat | grep cachedaddy::access | grep -o "\"client\":\"[^\"]*\"" | sort | uniq -c | tr "\n" " "')"
      ;;
    proxy)
      on_client "$V6_CLIENT" "$V6_SERVER" <<'EOF' | tee -a "$out"
set -eu
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q nginx-light > /dev/null 2>&1
sudo tee /etc/nginx/conf.d/ipv6-e2e.conf > /dev/null <<NGINX
map \$remote_addr \$forwarded_for { ~: "\"[\$remote_addr]\""; default \$remote_addr; }
server { listen [$1]:18184; location / { proxy_pass http://[$2]:18183;
  proxy_set_header Forwarded "for=\$forwarded_for;proto=http"; proxy_set_header Host \$http_host; } }
server { listen [$1]:18185; location / { proxy_pass http://[$2]:18183;
  proxy_set_header Forwarded "for=\"[2001:db8:1::9]:4711\";proto=http"; proxy_set_header Host \$http_host; } }
server { listen [$1]:18186; location / { proxy_pass http://[$2]:18183;
  proxy_set_header Forwarded "for=\"[2001:db8:2::9]\";proto=http"; proxy_set_header Host \$http_host; } }
NGINX
sudo nginx -t -q && sudo systemctl reload nginx
me=$1 server=$2
code() { curl -g -s -o /dev/null -w '%{http_code}' -H "Host: [$server]:18183" "$@"; }
echo "via nginx, for=[client]: members $(code "http://[$me]:18184/members/small")"
echo "via nginx, for=[2001:db8:1::9]:4711: members $(code "http://[$me]:18185/members/small"), denied $(code "http://[$me]:18185/denied/small")"
echo "via nginx, for=[2001:db8:2::9]: members $(code "http://[$me]:18186/members/small")"
EOF
      ;;
    stream)
      on_client "$V6_SERVER" <<'EOF' | tee -a "$out"
(curl -g -s -o "$HOME/ipv6-a.bin" "http://[$1]:18180/origin/big/64" &)
sleep 1.5
curl -g -s -o "$HOME/ipv6-b.bin" -w "replica 2: %{http_code}, first byte %{time_starttransfer}s, total %{time_total}s\n" "http://[$1]:18182/origin/big/64"
sleep 2; echo "digests: $(sha256sum "$HOME/ipv6-a.bin" "$HOME/ipv6-b.bin" | cut -c1-16 | uniq | wc -l) distinct"
rm -f "$HOME/ipv6-a.bin" "$HOME/ipv6-b.bin"
EOF
      log "replica 2's streams: $(on_server <<<'curl -s -g "http://[::1]:18188/metrics" | grep ^cachedaddy_replica_streams_total')"
      ;;
    activation)
      on_server "$BINARY" "$V6_SERVER" "$V6_BACKENDS" <<'EOF' | tee -a "$out"
set -u
bin=$HOME/$1 d=$HOME/ipv6-e2e-activation
mkdir -p "$d"
conf() { cat > "$d/$1" <<TOML
[log]
format = "json"
[admin]
address = "[::1]:18197"
[spool]
path = "$d/spool"
[[listener]]
address = "[::]:18187"
ipv6_only = $2
$3
[[cache]]
name = "origin"
type = "http"
hosts = ["$4", "127.0.0.1"]
upstream = "http://[$5]:18181"
paths = ["/**"]
[blob]
type = "fs"
path = "$d/blobs"
[metadata]
type = "redb"
path = "$d/meta.redb"
TOML
}
conf both.toml false "" "$2" "$3"; conf v6only.toml true "" "$2" "$3"
conf handover.toml false "[handover]
socket = \"$d/handover.sock\"" "$2" "$3"
systemd-socket-activate -l '[::]:18187' "$bin" serve --config "$d/both.toml" > "$d/sa.log" 2>&1 & pid=$!
sleep 1.5
echo "passed [::] socket: IPv6 $(curl -g -s -o /dev/null -w '%{http_code}' "http://[$2]:18187/small"), IPv4 $(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18187/small)"
kill "$pid"; wait "$pid" 2>/dev/null
systemd-socket-activate -l '[::]:18187' "$bin" serve --config "$d/v6only.toml" > "$d/sa2.log" 2>&1 & pid=$!
sleep 1; curl -g -s -o /dev/null "http://[$2]:18187/small"; sleep 1
echo "with ipv6_only = true: $(grep -o 'set BindIPv6Only=[^"]*' "$d/sa2.log" | head -1)"
kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
"$bin" serve --config "$d/handover.toml" > "$d/h1.log" 2>&1 & old=$!
sleep 1.5
( for _ in $(seq 1 200); do
    for u in "http://[$2]:18187/small" "http://127.0.0.1:18187/small"; do
      [ "$(curl -g -s -o /dev/null -w '%{http_code}' "$u")" = 200 ] && echo ok || echo bad
    done; sleep 0.02
  done > "$d/results" ) & loop=$!
sleep 1
"$bin" serve --handover --config "$d/handover.toml" > "$d/h2.log" 2>&1 & new=$!
wait "$loop"
echo "handover on [::]: $(grep -c ok "$d/results") ok, $(grep -c bad "$d/results") failed; old process $(kill -0 "$old" 2>/dev/null && echo alive || echo gone)"
kill "$new"; wait "$new" 2>/dev/null
rm -f "$d"/*.toml "$d"/*.log "$d/results" "$d/meta.redb"
for sub in blobs spool; do [ -d "$d/$sub" ] && rm -r -- "$d/$sub"; done
rmdir "$d"
EOF
      ;;
    nat64)
      # An IPv4-only origin on the client, reached from the backends host through tayga.
      sync_repo "$E2E_CLIENT"
      on_client "$CLIENT_ADDR" <<'EOF'
sudo systemctl stop ipv4-origin 2>/dev/null || true; sudo systemctl reset-failed ipv4-origin 2>/dev/null || true
sudo systemd-run --quiet --unit=ipv4-origin -p User="$(id -un)" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:ipv6-origin -- "$1" 18182
EOF
      on_backends "$NAT64_PREFIX" "$V6_BACKENDS" "$CLIENT_ADDR" "$E2E_SERVER_ADDR" "$BIN_B" "$IFACE" <<'EOF' | tee -a "$out"
set -u
prefix=$1 me=$2 client=$3 private=$4 bin=$HOME/$5 iface=$6
# An IPv4 address inside the /96, as RFC 6052 lays it out: the last 32 bits.
embed() { printf '%s%02x%02x:%02x%02x' "$prefix" $(echo "$1" | tr . ' '); }
command -v tayga > /dev/null || { echo "no tayga on the backends host (tests/lab/lab.sh ipv6)"; exit 1; }
d=$HOME/ipv6-e2e-nat64; mkdir -p "$d/data"
printf 'tun-device nat64\nipv4-addr 192.168.255.1\nprefix %s/96\ndynamic-pool 192.168.255.0/24\ndata-dir %s/data\n' "$prefix" "$d" > "$d/tayga.conf"
sudo tayga -c "$d/tayga.conf" --mktun > /dev/null
sudo ip link set nat64 up
sudo ip route add 192.168.255.0/24 dev nat64
# The host's own address as the source: one inside the prefix would map to the host itself.
sudo ip route add "$prefix/96" dev nat64 src "$me"
sudo nft add table ip ipv6e2e
sudo nft add chain ip ipv6e2e post '{ type nat hook postrouting priority srcnat; }'
sudo nft add rule ip ipv6e2e post ip saddr 192.168.255.0/24 oifname "$iface" masquerade
forward4=$(sysctl -n net.ipv4.ip_forward); forward6=$(sysctl -n net.ipv6.conf.all.forwarding)
sudo sysctl -q -w net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
sudo systemd-run --quiet --unit=ipv6e2e-tayga tayga -c "$d/tayga.conf" -d
sleep 1
origin=$(embed "$client"); behind=$(embed "$private"); public=$(embed "$(getent ahostsv4 archive.ubuntu.com | head -1 | cut -d' ' -f1)")
cat > "$d/c.toml" <<TOML
[log]
format = "json"
[admin]
address = "[::1]:18199"
[spool]
path = "$d/spool"
[[listener]]
address = "[::]:18198"
[[cache]]
name = "nat64"
type = "http"
hosts = ["nat64.test"]
upstream = "http://[$origin]:18182"
paths = ["/**"]
fetch = { nat64_prefixes = ["$prefix/96"], redirect_hosts = ["$behind", "$public"] }
[[cache]]
name = "plain"
type = "http"
hosts = ["plain.test"]
upstream = "http://[$origin]:18182"
paths = ["/**"]
fetch = { redirect_hosts = ["$behind", "$public"] }
[blob]
type = "fs"
path = "$d/blobs"
[metadata]
type = "redb"
path = "$d/meta.redb"
TOML
"$bin" serve --config "$d/c.toml" > "$d/log" 2>&1 & pid=$!
for _ in $(seq 1 50); do curl -g -fs "http://[::1]:18199/readyz" > /dev/null && break; sleep 0.2; done
get() { curl -g -s -o "$d/body" -w '%{http_code}' -H "Host: $1" "http://[::1]:18198$2"; }
for host in nat64.test plain.test; do
  echo "$host: the IPv4-only origin $(get "$host" /small);" \
    "a redirect to a private IPv4 address behind NAT64 $(get "$host" "/redirect/%5B$behind%5D:18181/small") $(grep -o 'a [a-z -]* address' "$d/body");" \
    "to a public one $(get "$host" "/redirect/%5B$public%5D/ubuntu/") $(grep -o 'a [a-z -]* address' "$d/body")"
done
kill "$pid"; wait "$pid" 2>/dev/null
sudo systemctl stop ipv6e2e-tayga; sudo systemctl reset-failed ipv6e2e-tayga 2>/dev/null || true
sudo nft delete table ip ipv6e2e; sudo ip link delete nat64
sudo sysctl -q -w "net.ipv4.ip_forward=$forward4" "net.ipv6.conf.all.forwarding=$forward6"
sudo rm -r -- "$d"
EOF
      on_client <<<'sudo systemctl stop ipv4-origin; sudo systemctl reset-failed ipv4-origin 2>/dev/null'
      ;;
    k3s)
      root=$(cd "$E2E_DIR/../.." && pwd)
      settings=$(on_server "$ENV_FILE" <<'EOF'
sudo sh -c '. "$1"; echo "$S3_REGION $S3_BUCKET $PGDATABASE"' _ "$1"
EOF
)
      read -r region bucket database <<<"$settings"
      sed -e "s/@BACKENDS@/$V6_BACKENDS/g" -e "s/@REGION@/$region/" -e "s/@BUCKET@/$bucket/" \
        -e "s/@DATABASE@/$database/g" "$E2E_DIR/ipv6-k3s-values.yaml" > "$E2E_OUT/ipv6-k3s-values.yaml"
      helm template cache "$root/deploy/helm/cachedaddy" -f "$E2E_OUT/ipv6-k3s-values.yaml" > "$E2E_OUT/ipv6-k3s.yaml"
      scp -q "$E2E_OUT/ipv6-k3s.yaml" "$E2E_BACKENDS:ipv6-e2e-k3s.yaml"
      on_backends "$K3S_VERSION" "$V6_BACKENDS" "$IMAGE" "$PG_CONF" "$PG_UNIT" "$IFACE" <<'EOF'
set -eu
version=$1 me=$2 image=$HOME/$3 pgconf=$4 pgunit=$5 iface=$6
# What k3s changes on the host and its uninstaller leaves: the forwarding sysctls, and empty
# iptables-nft tables (the clean-up below restores the one and drops the other).
sysctl -n net.ipv4.ip_forward net.ipv6.conf.all.forwarding > "$HOME/ipv6-e2e-forwarding"
# The installer of the pinned release, checked when the lab put it here (tests/lab/lab.sh ipv6).
installer=$HOME/ipv6-e2e/install-k3s.sh
[ -f "$installer" ] || { echo "no $installer (tests/lab/lab.sh ipv6)" >&2; exit 1; }
sudo env INSTALL_K3S_VERSION="$version" INSTALL_K3S_EXEC="server --node-ip=$me --cluster-cidr=fd42:1::/56 --service-cidr=fd42:2::/112 --flannel-ipv6-masq --flannel-iface=$iface --disable=traefik --disable=metrics-server" sh "$installer" > /dev/null 2>&1
for _ in $(seq 1 60); do sudo k3s kubectl get nodes 2>/dev/null | grep -q ' Ready ' && break; sleep 2; done
sudo k3s ctr images import "$image" > /dev/null
sudo grep -q 'fd42:1::/56' "$pgconf/pg_hba.conf" ||
  printf 'host  all  all  fd42:1::/56  scram-sha-256\n' | sudo tee -a "$pgconf/pg_hba.conf" > /dev/null
sudo systemctl reload "$pgunit"
sudo k3s kubectl create secret generic cachedaddy-internal --from-literal=secret="$(openssl rand -hex 32)" \
  --dry-run=client -o yaml | sudo k3s kubectl apply -f - > /dev/null
EOF
      # The store's credentials, from the server's environment file straight into a Secret.
      on_server "$ENV_FILE" <<<'sudo grep -E "^(PGUSER|PGPASSWORD|AWS_ACCESS_KEY_ID|AWS_SECRET_ACCESS_KEY)=" "$1"' |
        ssh -o BatchMode=yes "$E2E_BACKENDS" 'sudo k3s kubectl create secret generic backends --from-env-file=/dev/stdin --dry-run=client -o yaml | sudo k3s kubectl apply -f - > /dev/null'
      on_backends "$PG_CONF" "$PG_UNIT" <<'EOF' | tee -a "$out"
set -u
pgconf=$1 pgunit=$2
k() { sudo k3s kubectl "$@"; }
k apply -f "$HOME/ipv6-e2e-k3s.yaml" > /dev/null
k rollout status deploy -l app.kubernetes.io/name=cachedaddy --timeout=180s > /dev/null ||
  { k get pods; k logs -l app.kubernetes.io/name=cachedaddy --tail=3 | cut -c1-400; }
for p in $(k get pods -l app.kubernetes.io/name=cachedaddy -o name); do
  k get "$p" -o jsonpath='{.metadata.name} ready={.status.containerStatuses[0].ready} podIPs={.status.podIPs[*].ip}{"\n"}'
done
k get svc -o custom-columns=NAME:.metadata.name,POLICY:.spec.ipFamilyPolicy,FAMILIES:.spec.ipFamilies,IPS:.spec.clusterIPs --no-headers
mapfile -t ips < <(k get pods -l app.kubernetes.io/name=cachedaddy -o jsonpath='{range .items[*]}{.status.podIP}{"\n"}{end}')
k run ipv6-e2e-client --restart=Never --image=docker.io/curlimages/curl:8.17.0 --command -- sh -c \
  "echo client Service: \$(curl -s -o /dev/null -w %{http_code} -H 'Host: origin.v6.test' http://cache-cachedaddy/small); echo admin /metrics: \$(curl -s -o /dev/null -w %{http_code} http://cache-cachedaddy-admin:9464/metrics)" > /dev/null
k wait --for=jsonpath='{.status.phase}'=Succeeded pod/ipv6-e2e-client --timeout=180s > /dev/null
k logs pod/ipv6-e2e-client; k delete pod ipv6-e2e-client --wait=false > /dev/null
# A size not asked before, so it is a miss even when the store kept an earlier run's objects.
mib=$((40 + RANDOM % 200))
(curl -g -s -o /dev/null -H 'Host: origin.v6.test' "http://[${ips[0]}]:8080/big/$mib" &)
sleep 1.5
curl -g -s -o /dev/null -H 'Host: origin.v6.test' -w "pod 2: %{http_code}, first byte %{time_starttransfer}s\n" "http://[${ips[1]}]:8080/big/$mib"
sleep 1
for ip in "${ips[@]}"; do echo "$ip streams: $(curl -g -s "http://[$ip]:9464/metrics" | grep -c '^cachedaddy_replica_streams_total.*complete')"; done
EOF
      log "NodePort from the client: $(on_client "$V6_BACKENDS" <<<'curl -g -s -o /dev/null -w %{http_code} -H "Host: origin.v6.test" "http://[$1]:30180/small"' || true)"
      on_backends "$PG_CONF" "$PG_UNIT" <<'EOF'
sudo k3s kubectl delete -f "$HOME/ipv6-e2e-k3s.yaml" --wait=true > /dev/null
rm -f "$HOME/ipv6-e2e-k3s.yaml"
sudo /usr/local/bin/k3s-uninstall.sh > /dev/null 2>&1
sudo rm -f /etc/rancher/node/password; sudo rmdir /etc/rancher/node /etc/rancher /var/lib/rancher 2>/dev/null
sudo sed -i '/fd42:1::\/56/d' "$1/pg_hba.conf"; sudo systemctl reload "$2"
read -r f4 f6 < <(tr '\n' ' ' < "$HOME/ipv6-e2e-forwarding")
sudo sysctl -q -w "net.ipv4.ip_forward=$f4" "net.ipv6.conf.all.forwarding=$f6"; rm -f "$HOME/ipv6-e2e-forwarding"
for t in "ip mangle" "ip filter" "ip nat" "ip6 mangle" "ip6 filter" "ip6 nat"; do
  # Only a table with no rule left in it.
  sudo nft list table $t 2>/dev/null | grep -qE '^\s+(jump|goto|accept|drop|reject|masquerade|dnat|snat|counter|meta|ip|ip6|tcp|udp)\b' ||
    sudo nft delete table $t 2>/dev/null
done
true
EOF
      ;;
    clean)
      on_server "$CONF" "$DATA" "$ENV_FILE" "$SCHEMA" "$PREFIX" "$TLS_NAME" <<'EOF'
set -u
conf=$1 data=$2 env=$3 schema=$4 prefix=$5 name=$6
for unit in cachedaddy-v6 cachedaddy-v6b; do sudo systemctl stop "$unit" 2>/dev/null; sudo systemctl reset-failed "$unit" 2>/dev/null; done
s3() { sudo sh -c 'set -a; . "$1"; set +a
printf "user = \"%s:%s\"\n" "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
  curl -sfS -K - -X "$2" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET/$3"' _ "$env" "$1" "$2"; }
for p in "$prefix" "${prefix%/}-k3s/"; do
  for key in $(s3 GET "?list-type=2&prefix=${p//\//%2F}" | grep -o '<Key>[^<]*</Key>' | sed -e 's/<Key>//' -e 's#</Key>##'); do s3 DELETE "$key" > /dev/null; done
done
for sc in "$schema" "${schema}_k3s"; do
  sudo sh -c 'set -a; . "$1"; set +a; PGHOSTADDR=$PGHOST PGHOST=$2 PGSSLMODE=require psql -X -q -c "drop schema if exists $3 cascade"' _ "$env" "$name" "$sc" 2>&1 | grep -v NOTICE
done
sudo rm -f "$conf/a.toml" "$conf/b.toml" "$conf/pg-ca.pem" "$conf/internal.secret"; sudo rmdir "$conf" 2>/dev/null
for d in "$data/a" "$data/b"; do sudo test -d "$d" && sudo rm -r -- "$d"; done; sudo rmdir "$data" 2>/dev/null
true
EOF
      on_client "$NAME" <<'EOF'
sudo rm -f /etc/nginx/conf.d/ipv6-e2e.conf
dpkg -l nginx-light 2>/dev/null | grep -q ^ii && sudo DEBIAN_FRONTEND=noninteractive apt-get purge -y -q nginx-light nginx nginx-common libnginx-mod-http-echo > /dev/null 2>&1
sudo sed -i '/ # ipv6-e2e$/d' /etc/hosts
[ -d "$HOME/ipv6-e2e" ] && sudo rm -r -- "$HOME/ipv6-e2e"
true
EOF
      on_backends "$PG_CONF" "$PG_UNIT" <<'EOF'
sudo systemctl stop ipv6-origin 2>/dev/null; sudo systemctl reset-failed ipv6-origin 2>/dev/null
sudo rm -f "$1/conf.d/zz-ipv6-e2e.conf"
[ -f "$1/pg_hba.conf.pre-ipv6-e2e" ] && sudo cp "$1/pg_hba.conf.pre-ipv6-e2e" "$1/pg_hba.conf" && sudo rm -f "$1/pg_hba.conf.pre-ipv6-e2e"
sudo systemctl restart "$2"
true
EOF
      ;;
    *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
