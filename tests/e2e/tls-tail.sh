#!/usr/bin/env bash
# HTTP/1.1 responses over TLS end on time: a hit reaches the client whole as soon as it is sent,
# not when the idle keep-alive connection is closed. Bursts of parallel requests on fresh
# connections (socket buffers under pressure, so writes are cut short) are timed, and a request
# slower than E2E_TLS_TAIL_STALL seconds is a stall. Two kinds of hit:
#   docs   compressible documents (a mutable class, .json): served by the core's own HTTP/1 path
#          frame by frame, encrypted by rustls (the docs, *Kernel TLS*: a response that is not a
#          file stays in rustls); with --compressed, their zstd variants;
#   files  artefacts (an immutable class, .bin): sent from the page cache with `sendfile`, the
#          connection moved into the kernel's TLS first (when the kernel has it).
# Its own unit on the server.
#   setup    installs the binary as unit E2E_TLS_TAIL_UNIT with its own user, a test CA and a
#            certificate for *.E2E_TLS_TAIL_DOMAIN, and a configuration: one TLS listener on
#            E2E_TLS_TAIL_PORT (tls.kernel = E2E_TLS_TAIL_KERNEL; header_timeout
#            E2E_TLS_TAIL_IDLE, which is also when an idle connection closes and a held tail
#            arrives), and two generic caches (docs. and files.) in front of an origin on the
#            server's loopback (E2E_TLS_TAIL_ORIGIN_PORT) holding a document and a file of each size
#            in E2E_TLS_TAIL_SIZES. Loads the server's `tls` module when it can. Copies the CA to
#            the client.
#   warm     fetches everything twice: a miss that stores it, then a hit, checked by status.
#   netem    adds E2E_TLS_TAIL_NETEM (a netem qdisc's arguments, e.g. "delay 1ms") on the client's
#            interface to the server; `unnetem` removes it.
#   bursts   E2E_TLS_TAIL_ROUNDS rounds, each E2E_TLS_TAIL_PROCS curl processes at once, each
#            fetching every item of the kinds in E2E_TLS_TAIL_KINDS E2E_TLS_TAIL_COPIES times in
#            parallel on fresh connections over HTTP/1.1 and TLS 1.3. Prints the stalls per round
#            and in all, and how many connections the kernel took (/proc/net/tls_stat); a FAIL if
#            any stalled.
#   observe  one round started, then, E2E_TLS_TAIL_OBSERVE_AT seconds in, the sockets of the
#            listener's port on both hosts (`ss -tmi`: Send-Q, notsent, bytes acked and received)
#            and the kernel's TLS counters: where a stalled tail waits (in TCP, or above it).
#   stop     uninstalls the unit, stops the origin, removes the client's directory and any netem.
# Needs sudo on both hosts; openssl and mise on the server, curl and iproute2 on the client.
# Usage: tls-tail.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_TLS_TAIL_UNIT:-cachedaddy-tls-tail}
E2E_ADMIN=${E2E_TLS_TAIL_ADMIN:-127.0.0.1:28460}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_TLS_TAIL_PORT:-18460}
ORIGIN_PORT=${E2E_TLS_TAIL_ORIGIN_PORT:-18461}
DOMAIN=${E2E_TLS_TAIL_DOMAIN:-tls-tail.example.test}
KERNEL=${E2E_TLS_TAIL_KERNEL:-true}
# A document and a file of each size (bytes, or head -c's suffixes). Odd sizes on purpose: a body
# that ends inside a page, as most do.
SIZES=${E2E_TLS_TAIL_SIZES:-141977 200726 201797 263211 300007 341999 377301 818123 1000003 1213417 1390007 1048575}
KINDS=${E2E_TLS_TAIL_KINDS:-docs}
IDLE=${E2E_TLS_TAIL_IDLE:-30s}
STALL=${E2E_TLS_TAIL_STALL:-5}
ROUNDS=${E2E_TLS_TAIL_ROUNDS:-6}
PROCS=${E2E_TLS_TAIL_PROCS:-1}
COPIES=${E2E_TLS_TAIL_COPIES:-1}
OBSERVE_AT=${E2E_TLS_TAIL_OBSERVE_AT:-3}
# More curl arguments for the bursts, e.g. "--tls13-ciphers TLS_AES_128_GCM_SHA256".
CURL_ARGS=${E2E_TLS_TAIL_CURL_ARGS:---compressed --tls13-ciphers TLS_AES_256_GCM_SHA384}
NETEM=${E2E_TLS_TAIL_NETEM:-delay 1ms}
ORIGIN_DIR=${E2E_TLS_TAIL_ORIGIN_DIR:-e2e-tls-tail-origin} # on the server, under its home
DIR=${E2E_TLS_TAIL_CLIENT_DIR:-e2e-tls-tail}               # on the client, under its home

config() {
  cat <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$E2E_ADMIN"

[shutdown]
grace = "5s"

[spool]
path = "/var/lib/$E2E_UNIT/spool"

[[listener]]
name = "tls-tail"
address = "0.0.0.0:$PORT"
header_timeout = "$IDLE"
tls = { cert = "/etc/$E2E_UNIT/cert.pem", key = "/etc/$E2E_UNIT/key.pem", kernel = $KERNEL }

[[cache]]
name = "docs"
type = "http"
hosts = ["docs.$DOMAIN"]
upstream = "http://127.0.0.1:$ORIGIN_PORT"
paths = ["/**"]
class = "mutable"
ttl = "1d"

[[cache]]
name = "files"
type = "http"
hosts = ["files.$DOMAIN"]
upstream = "http://127.0.0.1:$ORIGIN_PORT"
paths = ["/**"]
class = "immutable"

[blob]
type = "fs"
path = "/var/lib/$E2E_UNIT/blobs"

[metadata]
type = "redb"
path = "/var/lib/$E2E_UNIT/metadata.redb"
TOML
}

# The items of the kinds given (default: every kind), one per line: <host>/<name>, the documents
# d<index>-<size>.json and the files f<index>-<size>.bin.
items() {
  local kind i size
  for kind in ${1:-docs files}; do
    i=0
    for size in $SIZES; do
      case $kind in
        docs) printf 'docs.%s/d%02d-%s.json\n' "$DOMAIN" "$i" "$size" ;;
        files) printf 'files.%s/f%02d-%s.bin\n' "$DOMAIN" "$i" "$size" ;;
        *) echo "unknown kind $kind" >&2; return 1 ;;
      esac
      i=$((i + 1))
    done
  done
}

# 0 if the command succeeds, else 1: a check's status.
holds() { if "$@"; then echo 0; else echo 1; fi; }

# The kernel's count of connections it ever encrypted.
kernel_connections() {
  on_server <<'EOF'
awk '$1 == "TlsTxSw" { print $2 }' /proc/net/tls_stat 2>/dev/null || echo 0
EOF
}

# One round on the client: $PROCS curl processes at once, each fetching every item $COPIES
# times in parallel, one connection each. Prints one line per request: the process, then curl's
# time_connect time_appconnect time_starttransfer time_total size_download http_code url.
ROUND='
set -u
base=$HOME/$1 domain=$2 port=$3 address=$4 procs=$5 copies=$6 extra=$7; shift 7
urls=()
for _ in $(seq 1 "$copies"); do for item in "$@"; do urls+=("https://${item%%/*}:$port/${item#*/}"); done; done
args=()
for u in "${urls[@]}"; do args+=(-o /dev/null "$u"); done
for p in $(seq 1 "$procs"); do
  # shellcheck disable=SC2086 # the extra arguments, split
  curl -s -Z --parallel-immediate --parallel-max 50 --http1.1 --tlsv1.3 \
    --cacert "$base/ca.pem" --resolve "docs.$domain:$port:$address" \
    --resolve "files.$domain:$port:$address" --max-time 120 $extra \
    -w "$p %{time_connect} %{time_appconnect} %{time_starttransfer} %{time_total} %{size_download} %{http_code} %{url}\n" \
    "${args[@]}" &
done
wait
'

round() {
  # shellcheck disable=SC2046 # one argument per item
  on_client "$DIR" "$DOMAIN" "$PORT" "$E2E_SERVER_ADDR" "$PROCS" "$COPIES" "$CURL_ARGS" $(items "$KINDS") <<<"$ROUND"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    sync_repo "$E2E_SERVER" || check 1 "tls-tail: the repository copy on the server"
    # shellcheck disable=SC2086 # one argument per size
    on_server "$E2E_BINARY" "$E2E_UNIT" "$DOMAIN" "$ORIGIN_DIR" "$ORIGIN_PORT" $SIZES <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 domain=$3 origin=$HOME/$4 origin_port=$5; shift 5
user=$unit
lsmod | grep -qw '^tls' || sudo modprobe tls || echo "  no tls module: kernel TLS unavailable"
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
work=$(mktemp -d -p "$HOME")
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj "/CN=cachedaddy e2e tls-tail CA" -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$domain" \
  -keyout "$work/key.pem" -out "$work/req.pem" 2>/dev/null
printf 'subjectAltName=DNS:*.%s\nextendedKeyUsage=serverAuth\n' "$domain" >"$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
  -days 2 -extfile "$work/ext.cnf" -out "$work/cert.pem" 2>/dev/null
sudo install -m 0644 "$work/ca.pem" "/etc/$unit/ca.pem"
sudo install -m 0644 "$work/cert.pem" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$work/key.pem" "/etc/$unit/key.pem"
for f in ca.key ca.pem ca.srl key.pem req.pem ext.cnf cert.pem; do rm -f -- "$work/$f"; done
rmdir "$work"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy TLS response tail end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/var/lib/$unit
StateDirectory=$unit
StateDirectoryMode=0750
UNIT
sudo systemctl daemon-reload
# The origin, served on loopback by the repository's static file server: random files, and
# documents of text that compresses about as well as JSON metadata does (base64 of random bytes).
mkdir -p "$origin/www"
i=0
for size in "$@"; do
  name=$(printf '%02d-%s' "$i" "$size")
  [ -f "$origin/www/f$name.bin" ] || head -c "$size" /dev/urandom >"$origin/www/f$name.bin"
  [ -f "$origin/www/d$name.json" ] || head -c "$size" /dev/urandom | base64 -w 76 |
    head -c "$size" >"$origin/www/d$name.json"
  i=$((i + 1))
done
pkill -f "http.server $origin_port " || true
cd "$origin"
setsid nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:http-server -- \
  "$origin_port" --bind 127.0.0.1 --directory "$origin/www" >origin.log 2>&1 </dev/null &
for _ in $(seq 1 50); do curl -fs -o /dev/null "http://127.0.0.1:$origin_port/" && break; sleep 0.2; done
EOF
    ok=$?
    on_server "$E2E_UNIT" "$(config | base64 -w0)" <<'EOF' || ok=1
set -eu
unit=$1
work=$(mktemp -p "$HOME")
base64 -d <<<"$2" >"$work"
sudo install -m 0640 -o root -g "$unit" "$work" "/etc/$unit/config.toml"
rm -- "$work"
sudo systemctl stop "$unit"
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
EOF
    wait_ready || ok=1
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" |
      ssh -o BatchMode=yes "$E2E_CLIENT" "mkdir -p \"\$HOME/$DIR\" && cat >\"\$HOME/$DIR/ca.pem\"" || ok=1
    available=$(on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager | grep '^{' |
  jq -r 'select(.fields.message? // "" | startswith("kernel TLS")) | .fields.message' | tail -1
EOF
)
    echo "  ${available:-kernel TLS: off for this listener}"
    check "$ok" "tls-tail: setup"
    ;;
  warm)
    # shellcheck disable=SC2046 # one argument per item
    out=$(on_client "$DIR" "$DOMAIN" "$PORT" "$E2E_SERVER_ADDR" $(items) <<'EOF'
set -u
base=$HOME/$1 domain=$2 port=$3 address=$4; shift 4
for pass in miss hit; do
  for item in "$@"; do
    printf '%s %s ' "$pass" "$item"
    curl -s --http1.1 --compressed --cacert "$base/ca.pem" --resolve "docs.$domain:$port:$address" \
      --resolve "files.$domain:$port:$address" -o /dev/null \
      -w '%{http_code} %{size_download}\n' "https://${item%%/*}:$port/${item#*/}"
  done
done
EOF
)
    while IFS= read -r line; do printf "  %s\n" "$line"; done <<<"$out"
    bad=$(awk '$3 != 200 || $4 == 0' <<<"$out" | wc -l)
    check "$(holds [ "$bad" = 0 ])" "tls-tail: everything fetched twice, 200 with a body ($bad not)"
    ;;
  netem)
    on_client "$E2E_SERVER_ADDR" "$NETEM" <<'EOF'
set -eu
dev=$(ip -o route get "$1" | sed -n 's/.* dev \([^ ]*\).*/\1/p')
# shellcheck disable=SC2086 # the qdisc's arguments
sudo tc qdisc replace dev "$dev" root netem $2
tc qdisc show dev "$dev" | sed 's/^/  /'
EOF
    ;;
  unnetem)
    on_client "$E2E_SERVER_ADDR" <<'EOF'
dev=$(ip -o route get "$1" | sed -n 's/.* dev \([^ ]*\).*/\1/p')
sudo tc qdisc del dev "$dev" root 2>/dev/null || true
EOF
    ;;
  bursts)
    total=0 stalls=0 short=0
    before=$(kernel_connections)
    for r in $(seq 1 "$ROUNDS"); do
      out=$(round)
      echo "$out" >>"$E2E_OUT/tls-tail-rounds.txt"
      n=$(grep -c . <<<"$out")
      s=$(awk -v t="$STALL" '$5 > t' <<<"$out" | wc -l)
      b=$(awk '$7 != 200' <<<"$out" | wc -l)
      worst=$(awk 'BEGIN { m = 0 } $5 > m { m = $5 } END { print m }' <<<"$out")
      printf '  round %d: %d requests, %d stalled (> %ss), %d not 200, slowest %ss\n' "$r" "$n" "$s" "$STALL" "$b" "$worst"
      awk -v t="$STALL" '$5 > t { print "    stalled:", $0 }' <<<"$out"
      total=$((total + n)) stalls=$((stalls + s)) short=$((short + b))
    done
    moved=$(($(kernel_connections) - before))
    echo "  in all ($KINDS): $stalls of $total requests stalled, $short not 200; $moved connections moved into the kernel's TLS"
    check "$(holds [ "$stalls" = 0 ] && [ "$short" = 0 ])" "tls-tail: $total TLS hits ($KINDS) in parallel bursts, $stalls stalled"
    ;;
  observe)
    round >"$E2E_OUT/tls-tail-observe.txt" &
    pid=$!
    sleep "$OBSERVE_AT"
    echo "  server, port $PORT (Send-Q, notsent, bytes_sent/bytes_acked):"
    on_server "$PORT" <<'EOF' | sed 's/^/    /'
sudo ss -tmiHn state established "( sport = :$1 )" | paste - -
echo "tls_stat: $(grep -E 'TlsCurrTxSw|TlsTxSw ' /proc/net/tls_stat 2>/dev/null | tr -s ' \n' ' ')"
EOF
    echo "  client (Recv-Q, bytes_received):"
    on_client "$PORT" <<'EOF' | sed 's/^/    /'
ss -tmiHn state established "( dport = :$1 )" | paste - -
EOF
    wait "$pid"
    awk -v t="$STALL" '$5 > t { print "  stalled:", $0 }' "$E2E_OUT/tls-tail-observe.txt"
    ;;
  stop)
    uninstall_unit "$E2E_UNIT"
    on_server "$ORIGIN_DIR" "$ORIGIN_PORT" <<'EOF'
pkill -f "http.server $2 " || true
if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "$HOME/$1"; fi
EOF
    on_client "$DIR" "$E2E_SERVER_ADDR" <<'EOF'
dev=$(ip -o route get "$2" | sed -n 's/.* dev \([^ ]*\).*/\1/p')
if tc qdisc show dev "$dev" | grep -q netem; then sudo tc qdisc del dev "$dev" root; fi
if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "$HOME/$1"; fi
EOF
    ;;
  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
