#!/usr/bin/env bash
# ACME end to end (design.md, *ACME*): two replicas on the server sharing PostgreSQL metadata and
# the PostgreSQL coordinator keep one certificate for cache.<zone> and *.cache.<zone> from Pebble,
# answering its DNS-01 challenges with RFC 2136 updates (TSIG) through the `_acme-challenge`
# CNAME into a delegated challenge zone, and serve it on their TLS listeners. The ACME host is
# tests/lab's `acme` role (`lab.sh acme`): BIND 9, unbound and Pebble, whose certificates last
# minutes, so renewals come while the test runs.
#   start    (re)start both replicas (units cachedaddy-acme-a and -b) on fresh data directories
#            and an empty schema
#   issue    both serve a certificate for cache.<zone> and a name under the wildcard, verified
#            against Pebble's root, and the same one (one order for the two, through the store)
#   renew    handshakes with both every 50 ms for E2E_ACME_RENEW_SECONDS (default 1.5 times
#            the lifetime): none fails, each sees a new certificate, and both end on the same one
#   refuse   BIND refuses the updates until a replica logs the refusal, then takes them again:
#            the certificate is served throughout and renewed once the updates are taken
#   clean    stop the replicas, drop the schema, delete their files, BIND's policy restored; no
#            challenge record left in the challenge zone
# Usage: acme.sh start issue renew refuse clean
#
# Variables (`tests/lab/lab.sh env` prints the first three): E2E_ACME_HOST (SSH target of the
# ACME host), E2E_ACME_ADDR (its address), E2E_ACME_ZONE (default example.test); E2E_ACME_ENV
# (default /etc/cachedaddy-test/secrets.env on the server: libpq's PGHOST, PGPORT, PGUSER,
# PGPASSWORD and PGDATABASE, given to the replicas through their units' EnvironmentFile), the
# name on PostgreSQL's certificate (E2E_ACME_TLS_NAME, default E2E_PG_TLS_NAME), E2E_ACME_TSIG
# (the TSIG secret's file on the server, default /etc/cachedaddy-test/acme-tsig.secret) and
# E2E_ACME_CA (the CA of Pebble's own TLS, default /etc/cachedaddy-test/lab-ca.pem); the
# lifetime of Pebble's certificates (E2E_ACME_VALIDITY, default 300 s, as the lab's role sets it).
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

: "${E2E_ACME_HOST:?set E2E_ACME_HOST to the SSH target of the ACME host (tests/lab: lab.sh acme)}"
: "${E2E_ACME_ADDR:?set E2E_ACME_ADDR to the address of the ACME host}"
ZONE=${E2E_ACME_ZONE:-example.test}
ENV_FILE=${E2E_ACME_ENV:-/etc/cachedaddy-test/secrets.env}
TLS_NAME=${E2E_ACME_TLS_NAME:-${E2E_PG_TLS_NAME:?set E2E_ACME_TLS_NAME to the name on the PostgreSQL server certificate}}
TSIG=${E2E_ACME_TSIG:-/etc/cachedaddy-test/acme-tsig.secret}
LAB_CA=${E2E_ACME_CA:-/etc/cachedaddy-test/lab-ca.pem}
VALIDITY=${E2E_ACME_VALIDITY:-300}
RENEW_SECONDS=${E2E_ACME_RENEW_SECONDS:-$((VALIDITY * 3 / 2))}
BINARY=${E2E_ACME_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
UNIT=cachedaddy-acme
CONF=/etc/$UNIT
DATA=/var/lib/$UNIT
SCHEMA=acme_e2e
PORT_A=${E2E_ACME_PORT_A:-18240}
PORT_B=${E2E_ACME_PORT_B:-18241}
ADMIN_A=127.0.0.1:28240
ADMIN_B=127.0.0.1:28241
NAME=cache.$ZONE
WILD=files.cache.$ZONE
out=$E2E_OUT/acme.txt
log() { echo "$*" | tee -a "$out"; }
on_acme() { remote "$E2E_ACME_HOST" "$@"; }
holds() { if "$@"; then echo 0; else echo 1; fi; }
case $E2E_ACME_ADDR in *:*) ACME_URL_ADDR="[$E2E_ACME_ADDR]" ;; *) ACME_URL_ADDR=$E2E_ACME_ADDR ;; esac

psql_server() { # <sql>
  on_server "$ENV_FILE" "$TLS_NAME" "$CONF/pg-ca.pem" "$1" <<'EOF'
set -a; . "$1"; set +a
PGHOSTADDR=$PGHOST PGHOST=$2 PGSSLMODE=verify-full PGSSLROOTCERT=$3 PGOPTIONS="-c client_min_messages=warning" \
  psql -X -At -v ON_ERROR_STOP=1 -c "$4"
EOF
}

start_one() { # <a|b> <port> <admin>
  on_server "$UNIT-$1" "$1" "$2" "$3" "$CONF" "$DATA/$1" "$BINARY" "$ENV_FILE" "$TLS_NAME" "$SCHEMA" \
    "$ZONE" "$ACME_URL_ADDR" "$TSIG" "$LAB_CA" <<'EOF'
set -eu
unit=$1 replica=$2 port=$3 admin=$4 conf=$5 data=$6 binary=$7 env=$8 name=$9 schema=${10}
zone=${11} acme=${12} tsig=${13} ca=${14}
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" "$data" "$conf"
address=$(set -a; . "$env"; echo "$PGHOST")
cat > "$conf/$replica.toml" <<TOML
[log]
format = "json"
level = "info,cachedaddy_acme=debug"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
address = "0.0.0.0:$port"
tls = { certificate = "main" }

[[cache]]
name = "files"
type = "http"
hosts = ["cache.$zone", "files.cache.$zone"]
upstream = "https://example.org/"
paths = ["/**"]

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "postgres"
host = "$name"
hostaddr = "$address"
schema = "$schema"
ca_file = "$conf/pg-ca.pem"

[coordination]
type = "postgres"
host = "$name"
hostaddr = "$address"
schema = "$schema"
ca_file = "$conf/pg-ca.pem"
owner = "replica-$replica"

[acme]
directory = "https://$acme:14000/dir"
accept_terms = true
contact = ["mailto:ops@example.org"]
ca_file = "$ca"
resolvers = ["$acme:5300"]
propagation_timeout = "60s"

[[certificate]]
name = "main"
names = ["cache.$zone", "*.cache.$zone"]
dns = "lab"

[[dns]]
name = "lab"
type = "rfc2136"
server = "$acme:53"
tsig_key = "lab-acme"
tsig_secret_file = "$tsig"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p EnvironmentFile="$env" \
  "$HOME/$binary" serve --config "$conf/$replica.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/livez" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not up" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
}

start() {
  # PostgreSQL's certificate, fetched once from the server it names (trust on first use).
  on_server "$ENV_FILE" "$CONF" <<'EOF'
set -eu
sudo install -d -o "$(id -un)" "$2"
address=$(set -a; . "$1"; echo "$PGHOST"); port=$(set -a; . "$1"; echo "${PGPORT:-5432}")
[ -s "$2/pg-ca.pem" ] || echo | openssl s_client -starttls postgres -connect "$address:$port" 2>/dev/null | openssl x509 > "$2/pg-ca.pem"
EOF
  for r in a b; do on_server "$UNIT-$r" <<<'sudo systemctl stop "$1" 2>/dev/null || true'; done
  psql_server "drop schema if exists $SCHEMA cascade" >/dev/null
  start_one a "$PORT_A" "$ADMIN_A"
  start_one b "$PORT_B" "$ADMIN_B"
  # Pebble's root: new each time Pebble starts.
  on_server "$ACME_URL_ADDR" "$LAB_CA" "$CONF" <<<'curl -fsS --cacert "$2" "https://$1:15000/roots/0" > "$3/pebble-root.pem"'
  log "start: $UNIT-a on :$PORT_A, $UNIT-b on :$PORT_B, ACME at https://$ACME_URL_ADDR:14000/dir, DNS-01 through $ZONE"
}

# The serial of the certificate a replica serves for <name>, verified against Pebble's root;
# empty when the handshake or the verification fails.
serial() { # <port> <name>
  on_server "$1" "$2" "$CONF" <<'EOF'
echo | openssl s_client -connect "127.0.0.1:$1" -servername "$2" -CAfile "$3/pebble-root.pem" \
  -verify_return_error -verify_hostname "$2" 2>/dev/null | openssl x509 -noout -serial 2>/dev/null | cut -d= -f2
EOF
}

issue() {
  local t0=$SECONDS a="" b="" wa wb
  while [ $((SECONDS - t0)) -lt 180 ]; do
    a=$(serial "$PORT_A" "$NAME"); b=$(serial "$PORT_B" "$NAME")
    [ -n "$a" ] && [ -n "$b" ] && break
    sleep 2
  done
  wa=$(serial "$PORT_A" "$WILD"); wb=$(serial "$PORT_B" "$WILD")
  log "issue: after $((SECONDS - t0)) s, replica a serves ${a:-nothing}, b ${b:-nothing}; for $WILD a ${wa:-nothing}, b ${wb:-nothing}"
  check "$(holds [ -n "$a" ] && [ -n "$b" ])" "acme issue: both replicas serve a certificate for $NAME from Pebble"
  check "$(holds [ -n "$wa" ] && [ "$wa" = "$a" ] && [ "$wb" = "$b" ])" "acme issue: the same certificate covers $WILD (the wildcard)"
  check "$(holds [ "$a" = "$b" ])" "acme issue: one certificate for both replicas (one order)"
}

# Handshakes with <port> every 50 ms for <seconds> (or until <name>.stop exists), in the
# background on the server; the result goes to the file <name> in the configuration directory:
# one line per new serial, then "handshakes ok=<n> failed=<n> serials=<n> last=<serial>".
probe() { # <port> <seconds> <name>
  on_server "$1" "$2" "$3" "$NAME" "$CONF" <<'EOF'
port=$1 seconds=$2 file=$5/$3 name=$4 conf=$5
rm -f "$file" "$file.stop"
nohup bash -c '
port=$1 seconds=$2 name=$3 conf=$4 file=$5
end=$(( $(date +%s) + seconds )) ok=0 fail=0 last="" n=0
while [ "$(date +%s)" -lt "$end" ] && [ ! -e "$file.stop" ]; do
  s=$(echo | openssl s_client -connect "127.0.0.1:$port" -servername "$name" -CAfile "$conf/pebble-root.pem" \
    -verify_return_error -verify_hostname "$name" 2>/dev/null | openssl x509 -noout -serial 2>/dev/null | cut -d= -f2)
  if [ -n "$s" ]; then
    ok=$((ok + 1))
    if [ "$s" != "$last" ]; then echo "$(date -u +%T) $s"; last=$s; n=$((n + 1)); fi
  else
    fail=$((fail + 1)); echo "$(date -u +%T) FAILED handshake"
  fi
  sleep 0.05
done
echo "handshakes ok=$ok failed=$fail serials=$n last=$last"' _ "$port" "$seconds" "$name" "$conf" "$file" > "$file" 2>&1 &
EOF
}

# Stops the probes still running.
probes_stop() {
  on_server "$CONF" <<<'for f in "$1"/probe-*; do case $f in *.stop) ;; *) [ -e "$f" ] && touch "$f.stop" ;; esac; done; true'
}

# Waits for a probe's last line and prints it.
probe_result() { # <name>
  on_server "$CONF/$1" <<<'until grep -q "^handshakes " "$1" 2>/dev/null; do sleep 1; done; cat "$1"' |
    tee -a "$out" | tail -1
}

renew() {
  log "renew: handshakes with both replicas for $RENEW_SECONDS s (certificates last $VALIDITY s)"
  probe "$PORT_A" "$RENEW_SECONDS" probe-renew-a; probe "$PORT_B" "$RENEW_SECONDS" probe-renew-b
  sleep "$RENEW_SECONDS"
  local ra rb
  ra=$(probe_result probe-renew-a); rb=$(probe_result probe-renew-b)
  local n
  for r in "$ra" "$rb"; do
    n=${r##*serials=}; n=${n%% *}
    check "$(holds grep -q 'failed=0 ' <<<"$r")" "acme renew: no handshake failed ($r)"
    check "$(holds [ "$n" -ge 2 ])" "acme renew: renewed while serving ($r)"
  done
  check "$(holds [ "${ra##*last=}" = "${rb##*last=}" ])" "acme renew: both replicas end on the same certificate"
}

policy() { # <grant|deny>
  on_acme "$1" "$ZONE" <<'EOF'
set -eu
sudo sed -i "s/update-policy { [a-z]* lab-acme /update-policy { $1 lab-acme /" /etc/bind/named.conf.local
sudo rndc reload > /dev/null
EOF
}

refuse() {
  local seconds=$((VALIDITY * 3)) since t0
  since=$(server_now)
  probe "$PORT_A" "$seconds" probe-refuse-a; probe "$PORT_B" "$seconds" probe-refuse-b
  policy deny
  log "refuse: BIND refuses the updates"
  t0=$SECONDS
  local seen=""
  while [ $((SECONDS - t0)) -lt $((VALIDITY * 2)) ]; do
    seen=$(on_server "$UNIT" "$since" <<<'journalctl -u "$1-a" -u "$1-b" --since "$2" -o cat --no-pager | grep -m1 -i refused || true')
    [ -n "$seen" ] && break
    sleep 2
  done
  log "refuse: after $((SECONDS - t0)) s: ${seen:0:300}"
  check "$(holds [ -n "$seen" ])" "acme refuse: a replica saw the update refused"
  policy grant
  log "refuse: BIND takes the updates again"
  local a0 a1
  a0=$(serial "$PORT_A" "$NAME")
  t0=$SECONDS
  while [ $((SECONDS - t0)) -lt $((VALIDITY * 2)) ]; do
    a1=$(serial "$PORT_A" "$NAME")
    [ -n "$a1" ] && [ "$a1" != "$a0" ] && break
    sleep 5
  done
  log "refuse: served after the refusal ${a0:-nothing}, then ${a1:-nothing} after $((SECONDS - t0)) s"
  check "$(holds [ -n "$a1" ] && [ "$a1" != "$a0" ])" "acme refuse: renewed once the updates are taken"
  probes_stop
  local r line
  for r in a b; do
    line=$(probe_result "probe-refuse-$r")
    check "$(holds grep -q 'failed=0 ' <<<"$line")" "acme refuse: replica $r served every handshake throughout ($line)"
  done
}

clean() {
  policy grant || true
  probes_stop
  psql_server "drop schema if exists $SCHEMA cascade" >/dev/null || true
  local r
  for r in a b; do
    on_server "$UNIT-$r" <<<'sudo systemctl stop "$1" 2>/dev/null; sudo systemctl reset-failed "$1" 2>/dev/null; true'
  done
  on_server "$CONF" "$DATA" <<'EOF'
for dir in "$1" "$2"; do
  if sudo test -d "$dir"; then sudo rm -r --one-file-system -- "$dir"; fi
done
EOF
  local left
  left=$(on_acme "$E2E_ACME_ADDR" "$ZONE" <<<'dig +short @"$1" "cache.acme.$2" TXT | wc -l')
  check "$(holds [ "$left" = 0 ])" "acme clean: no challenge record left in acme.$ZONE ($left)"
  log "clean: replicas stopped, schema dropped, files removed"
}

for step in "$@"; do
  log "== acme $step"
  case $step in
    start | issue | renew | refuse | clean) "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
