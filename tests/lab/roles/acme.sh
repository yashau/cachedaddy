# shellcheck shell=bash
# The ACME host (the backends host): what an ACME certificate with a DNS-01 challenge needs,
# private and pinned, for tests/e2e/acme.sh.
#   - BIND 9 (Ubuntu's archive), authoritative on <addr>:53 for <zone>, where the certificate's
#     names live (cache.<zone> and *.cache.<zone>, pointing at the server) and whose
#     `_acme-challenge.cache` is a CNAME into the delegated challenge zone acme.<zone>: that zone
#     takes RFC 2136 updates of TXT records signed with the TSIG key `lab-acme`, nothing else.
#   - unbound (Ubuntu's archive), a recursive resolver on <addr>:5300 that knows <zone> from BIND
#     (a stub zone, no cache): what Pebble validates through, following the CNAME as a public CA
#     would, and what cachedaddy's `[acme] resolvers` names.
#   - Pebble, Let's Encrypt's test CA, the release acme/mise.toml pins (checksum in
#     acme/mise.lock), as the service lab-pebble: ACME on :14000, its management API (the roots
#     it issues under, /roots/0) on :15000, both over TLS with the backends host's lab
#     certificate; certificates valid for <validity> seconds, so renewals come quickly.
# Runs as root after versions.sh, with acme/mise.toml, mise.lock and the TLS files in
# $LAB_UPLOAD. Idempotent: zones, keys and Pebble's configuration are written afresh each run.
# Arguments: <zone> <own address> <server address> <validity seconds> <client CIDR>... The TSIG
# secret arrives in the script itself, on SSH's standard input (LAB_ACME_TSIG_SECRET), never on a
# command line.
set -euo pipefail
zone=$1 addr=$2 server=$3 validity=$4; shift 4
up=$LAB_UPLOAD opt=/opt/cachedaddy-lab
# IPv4 or IPv6 addresses, either.
case $addr in
  *:*) listen="listen-on { none; };
  listen-on-v6 port 53 { $addr; };" own_rr=AAAA resolver="[$addr]:5300" ;;
  *) listen="listen-on port 53 { $addr; };
  listen-on-v6 { none; };" own_rr=A resolver="$addr:5300" ;;
esac
case $server in *:*) server_rr=AAAA ;; *) server_rr=A ;; esac
export DEBIAN_FRONTEND=noninteractive
apt-get install -y -q --no-install-recommends bind9 bind9-utils bind9-dnsutils unbound >/dev/null

# BIND: the package's service, with our options and zones. Zone files and their journals live
# where AppArmor lets named write.
z=/var/lib/bind/lab-acme
install -d -m 0775 -o root -g bind "$z"
(umask 027; printf 'key "lab-acme" {\n  algorithm hmac-sha256;\n  secret "%s";\n};\n' "$LAB_ACME_TSIG_SECRET" >/etc/bind/lab-acme.key)
chgrp bind /etc/bind/lab-acme.key
cat >/etc/bind/named.conf.options <<CONF
// The cachedaddy test lab's ACME DNS (tests/lab/roles/acme.sh): authoritative only.
options {
  directory "/var/cache/bind";
  $listen
  recursion no;
  allow-query { any; };
  dnssec-validation no;
};
CONF
cat >/etc/bind/named.conf.local <<CONF
// The cachedaddy test lab's ACME zones (tests/lab/roles/acme.sh).
include "/etc/bind/lab-acme.key";
zone "$zone" { type primary; file "$z/$zone.zone"; };
zone "acme.$zone" {
  type primary;
  file "$z/acme.$zone.zone";
  update-policy { grant lab-acme zonesub TXT; };
};
CONF
serial=$(date +%s)
systemctl stop named 2>/dev/null || true
# A journal left by an earlier run would not match the fresh zone files.
rm -f -- "$z"/*.jnl
cat >"$z/$zone.zone" <<ZONE
\$TTL 60
@                      SOA   ns.$zone. hostmaster.$zone. $serial 3600 600 86400 60
@                      NS    ns.$zone.
ns                     $own_rr     $addr
cache                  $server_rr     $server
*.cache                $server_rr     $server
; The challenge name is delegated: a CNAME into acme.$zone, whose own NS takes the updates.
_acme-challenge.cache  CNAME cache.acme.$zone.
acme                   NS    ns.$zone.
ZONE
cat >"$z/acme.$zone.zone" <<ZONE
\$TTL 60
@  SOA ns.$zone. hostmaster.$zone. $serial 3600 600 86400 60
@  NS  ns.$zone.
ZONE
chown bind:bind "$z"/*.zone
named-checkconf /etc/bind/named.conf
named-checkzone -q "$zone" "$z/$zone.zone"
systemctl enable -q named
systemctl restart named

# unbound: the package's service, on <addr>:5300 alone (the host's own resolver stays as it is).
{
  echo "# The cachedaddy test lab's resolver for ACME (tests/lab/roles/acme.sh)."
  echo "server:"
  echo "  interface: $addr@5300"
  echo "  access-control: 127.0.0.0/8 allow"
  # The host itself (Pebble asks at this address), then the lab's hosts.
  case $addr in *:*) echo "  access-control: $addr/128 allow" ;; *) echo "  access-control: $addr/32 allow" ;; esac
  for cidr in $(printf '%s\n' "$@" | sort -u); do echo "  access-control: $cidr allow"; done
  echo "  do-not-query-localhost: no"
  echo "  cache-max-ttl: 0"
  echo "  cache-max-negative-ttl: 0"
  echo "  domain-insecure: \"$zone\""
  # unbound answers the special-use test. itself (RFC 6761) unless told not to.
  case $zone in *.test | test) echo '  local-zone: "test." nodefault' ;; esac
  echo "stub-zone:"
  echo "  name: \"$zone\""
  echo "  stub-addr: $addr@53"
} >/etc/unbound/unbound.conf.d/lab-acme.conf
unbound-checkconf >/dev/null
systemctl enable -q unbound
# The package starts it on install with its default interfaces, which BIND's defaults may have
# held then: its failed starts would make systemd refuse this one.
systemctl reset-failed unbound 2>/dev/null || true
systemctl restart unbound

# Pebble.
install -d -m 0755 "$opt" "$opt/acme" /etc/cachedaddy-lab /etc/cachedaddy-lab/pebble
install -m 0644 "$up/mise.toml" "$up/mise.lock" "$opt/acme/"
export MISE_DATA_DIR=$opt/mise MISE_CACHE_DIR=$opt/mise-cache MISE_CONFIG_DIR=$opt/mise-config \
  MISE_TRUSTED_CONFIG_PATHS=$opt/acme MISE_YES=1 MISE_LOCKED=1
(cd "$opt/acme" && mise install -q)
pebble=$(cd "$opt/acme" && mise which pebble)
chmod -R a+rX "$opt"
install -m 0644 "$up/pg-cert.pem" /etc/cachedaddy-lab/pebble/cert.pem
install -m 0600 "$up/pg-key.pem" /etc/cachedaddy-lab/pebble/key.pem
cat >/etc/cachedaddy-lab/pebble/config.json <<JSON
{"pebble": {
  "listenAddress": "0.0.0.0:14000",
  "managementListenAddress": "0.0.0.0:15000",
  "certificate": "/etc/cachedaddy-lab/pebble/cert.pem",
  "privateKey": "/run/credentials/lab-pebble.service/key",
  "httpPort": 5002,
  "tlsPort": 5001,
  "ocspResponderURL": "",
  "externalAccountBindingRequired": false,
  "profiles": {"default": {"description": "the lab's", "validityPeriod": $validity}}
}}
JSON
cat >/etc/systemd/system/lab-pebble.service <<UNIT
[Unit]
Description=Pebble, Let's Encrypt's test CA, for the cachedaddy test lab
After=network-online.target named.service unbound.service
Wants=network-online.target

[Service]
DynamicUser=yes
LoadCredential=key:/etc/cachedaddy-lab/pebble/key.pem
# No random sleep before validating, a new authorisation for every order (so each renewal answers
# its challenges), and no nonce refused at random.
Environment=PEBBLE_VA_NOSLEEP=1 PEBBLE_AUTHZREUSE=0 PEBBLE_WFE_NONCEREJECT=0
ExecStart=$pebble -config /etc/cachedaddy-lab/pebble/config.json -dnsserver $resolver
Restart=on-failure
RestartSec=2
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable -q lab-pebble.service
systemctl restart lab-pebble.service
for _ in $(seq 1 50); do curl -fsk -o /dev/null "https://127.0.0.1:15000/roots/0" && break; sleep 0.2; done
curl -fsk -o /dev/null "https://127.0.0.1:15000/roots/0"
for f in pg-cert.pem pg-key.pem mise.toml mise.lock; do rm -f -- "$up/$f"; done

# The chain a CA follows: the challenge name through the resolver to the delegated zone.
echo "acme: BIND $(named -v | cut -d' ' -f2) on $addr:53 ($zone, acme.$zone), unbound $(unbound -V | sed -n 's/^Version //p') on $addr:5300," \
  "Pebble $(cd "$opt/acme" && mise current github:letsencrypt/pebble) on :14000 and :15000, certificates for ${validity} s;" \
  "_acme-challenge.cache.$zone -> $(dig +short @"$addr" -p 5300 "_acme-challenge.cache.$zone" CNAME)"
