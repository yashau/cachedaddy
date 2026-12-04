#!/usr/bin/env bash
# Sets up the two hosts. Idempotent; each step can be run alone.
#   server      installs the binary (built on the server, E2E_BINARY), a system user, a test CA
#               and a certificate for E2E_DOMAIN and *.E2E_DOMAIN, the configuration
#               (config.example.toml with cache.example.test replaced by E2E_DOMAIN), and the
#               systemd unit; starts cachedaddy.
#   socket      adds socket activation (cachedaddy.socket and a drop-in) and restarts on it.
#   client      trusts the test CA and puts the caches' names in /etc/hosts, at E2E_SERVER_ADDR.
#   accounting  an nftables counter on both hosts of the bytes received from outside the
#               private ranges (the upstream traffic of a run); `accounting-show` prints it.
#   stop        stops cachedaddy (and its socket), leaving its data in place.
# Needs sudo on both hosts; openssl and python3 on the server. Usage: 00-setup.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
E2E_SERVICE_USER=${E2E_SERVICE_USER:-cachedaddy}

push() { # <ssh target> <dir under the remote home> <file>...: copies files over
  local target=$1 dir=$2; shift 2
  ssh -o BatchMode=yes "$target" mkdir -p "$dir"
  scp -q -o BatchMode=yes "$@" "$target:$dir/"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  server)
    sed "s/cache\.example\.test/$E2E_DOMAIN/g" "$E2E_DIR/config.example.toml" >"$E2E_OUT/config.toml"
    sed "s/@USER@/$E2E_SERVICE_USER/g" "$E2E_DIR/systemd/cachedaddy.service" >"$E2E_OUT/cachedaddy.service"
    push "$E2E_SERVER" e2e-setup "$E2E_OUT/config.toml" "$E2E_OUT/cachedaddy.service"
    on_server "$E2E_BINARY" "$E2E_SERVICE_USER" "$E2E_DOMAIN" "$E2E_UNIT" <<'EOF'
set -eu
binary=$HOME/$1 user=$2 domain=$3 unit=$4
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir /var/lib/cachedaddy --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -m 0755 "$binary" /usr/local/bin/cachedaddy
sudo install -d -m 0750 -o root -g "$user" /etc/cachedaddy
sudo install -d -m 0750 -o "$user" -g "$user" /var/lib/cachedaddy
if ! sudo test -f /etc/cachedaddy/ca.pem; then
  # A test CA (the client trusts it) and a leaf for the caches' names, signed by it. rustls
  # refuses a self-signed CA certificate used as the leaf, so it takes both.
  tmpd=$(mktemp -d -p "$HOME")
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
    -subj "/CN=cachedaddy e2e test CA" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout "$tmpd/ca.key" -out "$tmpd/ca.pem" 2>/dev/null
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -subj "/CN=$domain" -keyout "$tmpd/key.pem" -out "$tmpd/leaf.csr" 2>/dev/null
  printf 'subjectAltName=DNS:%s,DNS:*.%s\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n' \
    "$domain" "$domain" >"$tmpd/ext"
  openssl x509 -req -in "$tmpd/leaf.csr" -CA "$tmpd/ca.pem" -CAkey "$tmpd/ca.key" -CAcreateserial \
    -days 30 -extfile "$tmpd/ext" -out "$tmpd/cert.pem" 2>/dev/null
  sudo install -m 0644 -o root -g "$user" "$tmpd/ca.pem" /etc/cachedaddy/ca.pem
  sudo install -m 0644 -o root -g "$user" "$tmpd/cert.pem" /etc/cachedaddy/cert.pem
  sudo install -m 0640 -o root -g "$user" "$tmpd/key.pem" /etc/cachedaddy/key.pem
  for f in ca.key ca.pem ca.srl key.pem leaf.csr ext cert.pem; do rm -f "$tmpd/$f"; done
  rmdir "$tmpd"
fi
sudo install -m 0640 -o root -g "$user" ~/e2e-setup/config.toml /etc/cachedaddy/config.toml
sudo install -m 0644 ~/e2e-setup/cachedaddy.service "/etc/systemd/system/$unit.service"
sudo systemctl daemon-reload
sudo -u "$user" /usr/local/bin/cachedaddy check-config --config /etc/cachedaddy/config.toml >/dev/null
sudo systemctl restart "$unit.service"
EOF
    wait_ready
    echo "cachedaddy is ready"
    ;;
  socket)
    push "$E2E_SERVER" e2e-setup "$E2E_DIR/systemd/cachedaddy.socket" "$E2E_DIR/systemd/socket.conf"
    on_server "$E2E_UNIT" <<'EOF'
set -eu
sudo install -m 0644 ~/e2e-setup/cachedaddy.socket "/etc/systemd/system/$1.socket"
sudo install -d "/etc/systemd/system/$1.service.d"
sudo install -m 0644 ~/e2e-setup/socket.conf "/etc/systemd/system/$1.service.d/socket.conf"
sudo systemctl daemon-reload
sudo systemctl stop "$1.service"
sudo systemctl start "$1.socket" "$1.service"
EOF
    wait_ready
    on_server "$E2E_UNIT" <<<'journalctl -u "$1" -n 20 -o cat --no-pager | grep "socket passed by systemd" | tail -2'
    ;;
  client)
    on_server <<<'sudo cat /etc/cachedaddy/ca.pem' >"$E2E_OUT/ca.pem"
    push "$E2E_CLIENT" e2e-setup "$E2E_OUT/ca.pem"
    on_client "$E2E_SERVER_ADDR" "$E2E_DOMAIN" "$E2E_HOST_GITHUB" "$E2E_HOST_CODELOAD" \
      "$E2E_HOST_MISE" "$E2E_HOST_PLAYWRIGHT" "$E2E_HOST_SHARED" <<'EOF'
set -eu
addr=$1; shift; domain=$1; shift
sudo install -m 0644 ~/e2e-setup/ca.pem /usr/local/share/ca-certificates/cachedaddy-e2e.crt
sudo update-ca-certificates >/dev/null
# One line naming every cache host, replaced on each run.
sudo sed -i "/# cachedaddy-e2e$/d" /etc/hosts
echo "$addr $* # cachedaddy-e2e" | sudo tee -a /etc/hosts >/dev/null
grep 'cachedaddy-e2e$' /etc/hosts
EOF
    ;;
  accounting | accounting-show)
    for target in "$E2E_SERVER" "$E2E_CLIENT"; do
      remote "$target" "$step" <<'EOF'
if [ "$1" = accounting ] && ! sudo nft list table inet e2e_acct >/dev/null 2>&1; then
  sudo nft -f - <<'NFT'
table inet e2e_acct {
  chain input {
    type filter hook input priority -10; policy accept;
    ip saddr != { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 127.0.0.0/8 } counter
  }
}
NFT
fi
echo "$(hostname): $(sudo nft list chain inet e2e_acct input | grep -o 'bytes [0-9]*') received from outside"
EOF
    done
    ;;
  stop)
    on_server "$E2E_UNIT" <<<'sudo systemctl stop "$1.socket" "$1.service" 2>/dev/null; systemctl is-active "$1.service" "$1.socket" || true'
    ;;
  *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
