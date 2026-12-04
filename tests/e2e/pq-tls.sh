#!/usr/bin/env bash
# Post-quantum key exchange (design.md, "Post-quantum key exchange") with real clients and
# upstreams. Its own unit on the server, so it runs beside the others.
#   setup      installs the binary as unit E2E_PQ_UNIT with its own user, a test CA and a
#              certificate for *.E2E_PQ_DOMAIN, and a configuration: one TLS listener on E2E_PQ_PORT
#              with the default key exchange (pq-only); npm, PyPI, crates, Maven, apt, OCI and Go
#              caches; and generic caches in front of a post-quantum upstream (E2E_PQ_UPSTREAM_PQ,
#              at /pq) and a classical one (E2E_PQ_UPSTREAM_CLASSICAL, at /classic, and again at
#              /classic-pq-only with `fetch.upstreams` holding it to pq-only). Checks the startup
#              log names the mode. On the client: the names in /etc/hosts (marked lines), the CA,
#              and pinned go and uv in its directory (when not installed).
#   clients    openssl s_client and curl (the group agreed; forced to X25519 or TLS 1.2: refused),
#              then pip, uv, npm, node, cargo, go, Java's HttpClient, Maven, apt and podman, each
#              fetching through the cache; one line per client. Refusals and groups are read back
#              from the listener's metrics.
#   upstreams  a file through the post-quantum upstream (X25519MLKEM768 counted), the classical one
#              (a counted fallback and its warning) and the classical one held to pq-only (502,
#              counted as refused).
#   hatch      the listener set to key_exchange = "pq-first" and reloaded: X25519, TLS 1.2 and
#              podman's default build accepted; then pq-only again.
#   stop       uninstalls the unit, removes the hosts lines and the client's directory.
# Needs sudo on both hosts; on the client openssl, curl and whichever of the clients it has.
# Usage: pq-tls.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_PQ_UNIT:-cachedaddy-pq}
E2E_ADMIN=${E2E_PQ_ADMIN:-127.0.0.1:28170}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_PQ_PORT:-18170}
DOMAIN=${E2E_PQ_DOMAIN:-pq.example.test}
UPSTREAM_PQ=${E2E_PQ_UPSTREAM_PQ:-https://files.pythonhosted.org}
PQ_PATH=${E2E_PQ_PQ_PATH:-/packages/b7/ce/149a00dd41f10bc29e5921b496af8b574d8413afcd5e30dfa0ed46c2cc5e/six-1.17.0-py2.py3-none-any.whl}
UPSTREAM_CLASSICAL=${E2E_PQ_UPSTREAM_CLASSICAL:-https://ftp.gnu.org}
CLASSICAL_PATH=${E2E_PQ_CLASSICAL_PATH:-/gnu/hello/hello-2.12.tar.gz.sig}
CLASSICAL_PATH_2=${E2E_PQ_CLASSICAL_PATH_2:-/gnu/hello/hello-2.12.1.tar.gz.sig}
SUITE=${E2E_PQ_SUITE:-resolute}
# Installed on the client when it has none, into its directory.
GO_VERSION=${E2E_PQ_GO_VERSION:-go1.27.4}
UV_VERSION=${E2E_PQ_UV_VERSION:-0.13.12}
DIR=${E2E_PQ_CLIENT_DIR:-e2e-pq-tls} # on the client, under its home
NAMES="files npm pypi crates maven apt oci go"
MARK="# $E2E_UNIT"

# The configuration, with the listener's key exchange as given (empty: the default).
config() {
  local kx=""
  [ -n "${1:-}" ] && kx=", key_exchange = \"$1\""
  cat <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$E2E_ADMIN"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$E2E_UNIT/spool"

[[listener]]
name = "pq"
address = "0.0.0.0:$PORT"
tls = { cert = "/etc/$E2E_UNIT/cert.pem", key = "/etc/$E2E_UNIT/key.pem"$kx }

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.$DOMAIN"]

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["pypi.$DOMAIN"]

[[cache]]
name = "crates"
type = "crates"
hosts = ["crates.$DOMAIN"]

[[cache]]
name = "maven"
type = "maven"
hosts = ["maven.$DOMAIN"]

[[cache]]
name = "oci"
type = "oci"
hosts = ["oci.$DOMAIN"]

[[cache]]
name = "go"
type = "go"
hosts = ["go.$DOMAIN"]

[[cache]]
name = "pq"
type = "http"
hosts = ["files.$DOMAIN"]
path_prefix = "/pq"
upstream = "$UPSTREAM_PQ"
paths = ["/**"]
class = "immutable"

[[cache]]
name = "classic"
type = "http"
hosts = ["files.$DOMAIN"]
path_prefix = "/classic"
upstream = "$UPSTREAM_CLASSICAL"
paths = ["/**"]
class = "immutable"

[[cache]]
name = "classic-pq-only"
type = "http"
hosts = ["files.$DOMAIN"]
path_prefix = "/classic-pq-only"
upstream = "$UPSTREAM_CLASSICAL"
paths = ["/**"]
class = "immutable"
fetch = { upstreams = { "$UPSTREAM_CLASSICAL" = { key_exchange = "pq-only" } } }

[[cache]]
name = "apt"
type = "apt"
hosts = ["apt.$DOMAIN"]

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[blob]
type = "fs"
path = "/var/lib/$E2E_UNIT/blobs"

[metadata]
type = "redb"
path = "/var/lib/$E2E_UNIT/metadata.redb"
TOML
}

# Installs `config "$1"` as the unit's configuration and checks it.
install_config() {
  on_server "$E2E_UNIT" "$(config "${1:-}" | base64 -w0)" <<'EOF'
set -eu
unit=$1
work=$(mktemp -p "$HOME")
base64 -d <<<"$2" >"$work"
sudo install -m 0640 -o root -g "$unit" "$work" "/etc/$unit/config.toml"
rm -- "$work"
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
EOF
}

# The listener's mode as its last startup or reload logged it.
logged_mode() {
  on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager | grep '^{' |
  jq -r 'select(.fields.message? // "" | startswith("TLS key exchange")) | .fields.key_exchange' | tail -1
EOF
}

reload() {
  on_server "$E2E_UNIT" <<'EOF'
sudo systemctl kill -s HUP "$1" && sleep 2
EOF
}

# 0 if the command succeeds, else 1: a check's status.
holds() { if "$@"; then echo 0; else echo 1; fi; }

tls_metrics() { metrics | grep -E '^cachedaddy_tls_' | sed 's/,otel_scope_name="cachedaddy"//; s/^/  /'; }

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$DOMAIN" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 domain=$3
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
work=$(mktemp -d -p "$HOME")
# P-256 certificates: the signature stays classical, as public CAs issue them.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj "/CN=cachedaddy e2e pq-tls CA" -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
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
Description=cachedaddy post-quantum TLS end-to-end cache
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
EOF
    ok=$?
    install_config || ok=1
    on_server "$E2E_UNIT" <<'EOF' || ok=1
set -eu
sudo systemctl stop "$1"
for path in "/var/lib/$1/blobs" "/var/lib/$1/spool" "/var/lib/$1/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$1"
EOF
    wait_ready || ok=1
    mode=$(logged_mode)
    check "$(holds [ "$mode" = pq-only ])" "pq-tls: the listener logs its key exchange at startup ($mode)"
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" |
      ssh -o BatchMode=yes "$E2E_CLIENT" "mkdir -p \"\$HOME/$DIR\" && cat >\"\$HOME/$DIR/ca.pem\"" || ok=1
    on_client "$DIR" "$E2E_SERVER_ADDR" "$DOMAIN" "$MARK" "$GO_VERSION" "$UV_VERSION" "$NAMES" <<'EOF' || ok=1
set -eu
base=$HOME/$1 address=$2 domain=$3 mark=$4 go_version=$5 uv_version=$6 names=$7
sudo sed -i "/ $mark\$/d" /etc/hosts
for n in $names; do printf '%s %s.%s %s\n' "$address" "$n" "$domain" "$mark"; done | sudo tee -a /etc/hosts >/dev/null
cd "$base"
if ! command -v go >/dev/null && [ ! -x go/bin/go ]; then
  curl -fsSL "https://go.dev/dl/$go_version.linux-amd64.tar.gz" | tar -xz
fi
if ! command -v uv >/dev/null && [ ! -x uv/uv ]; then
  mkdir -p uv
  curl -fsSL "https://github.com/astral-sh/uv/releases/download/$uv_version/uv-x86_64-unknown-linux-gnu.tar.gz" |
    tar -xz -C uv --strip-components=1
fi
EOF
    check "$ok" "pq-tls: $E2E_UNIT serves TLS on :$PORT"
    ;;

  clients)
    on_client "$DIR" "$DOMAIN" "$PORT" "$SUITE" <<'EOF'
base=$HOME/$1 d=$2 p=$3 suite=$4
cd "$base" || exit 1
ca=$base/ca.pem
export PATH="$base/go/bin:$base/uv:$HOME/.cargo/bin:$PATH"
res() { printf '  %-30s %s\n' "$1" "$2"; }
ok_or() { if [ "$1" = 0 ]; then echo "works"; else echo "FAILED: $2"; fi; }
brief() { echo | openssl s_client -connect "files.$d:$p" -servername "files.$d" -CAfile "$ca" -brief "$@" 2>&1; }
res "openssl $(openssl version | cut -d' ' -f2)" "$(brief | grep -E 'Negotiated TLS1.3 group' || echo FAILED)"
res "openssl -groups X25519" "$(brief -groups X25519 | grep -oE 'alert [a-z ]+' | head -1 || echo accepted)"
res "openssl -tls1_2" "$(brief -tls1_2 | grep -oE 'alert [a-z ]+' | head -1 || echo accepted)"
out=$(curl -sS -v --cacert "$ca" -o /dev/null "https://files.$d:$p/pq/" 2>&1)
res "curl $(curl --version | head -1 | cut -d' ' -f2)" "$(echo "$out" | grep -oE 'SSL connection using .*' || echo FAILED)"
out=$(curl -sS -v --cacert "$ca" --curves X25519 -o /dev/null "https://files.$d:$p/pq/" 2>&1)
res "curl --curves X25519" "$(echo "$out" | grep -oE 'alert, [a-z ]+' | head -1 || echo accepted)"
if command -v pip >/dev/null || python3 -m pip --version >/dev/null 2>&1; then
  rm -rf pip-dl
  out=$(python3 -m pip download -q --no-deps --dest pip-dl --cert "$ca" --index-url "https://pypi.$d:$p/simple/" six==1.17.0 2>&1)
  rc=$?
  res "pip $(python3 -m pip --version | cut -d' ' -f2)" "$(ok_or $rc "$(echo "$out" | tail -1)")"
fi
if command -v uv >/dev/null; then
  rm -rf uv-target
  out=$(SSL_CERT_FILE=$ca uv pip install -q --no-deps --target uv-target --index-url "https://pypi.$d:$p/simple/" six==1.17.0 2>&1)
  rc=$?
  res "uv $(uv --version | cut -d' ' -f2)" "$(ok_or $rc "$(echo "$out" | tail -1)")"
fi
if command -v npm >/dev/null; then
  out=$(npm view --cafile "$ca" --registry "https://npm.$d:$p/" left-pad@1.3.0 version 2>&1)
  res "npm $(npm --version) (node $(node --version))" "$(ok_or "$([ "$out" = 1.3.0 ]; echo $?)" "$(echo "$out" | tail -1)")"
fi
if command -v cargo >/dev/null; then
  rm -rf cargo-project && cargo new -q --vcs none cargo-project && cd cargo-project
  mkdir -p .cargo
  printf '[source.crates-io]\nreplace-with = "pq"\n[source.pq]\nregistry = "sparse+https://crates.%s:%s/index/"\n' "$d" "$p" >.cargo/config.toml
  echo 'itoa = "=1.0.11"' >>Cargo.toml
  out=$(CARGO_HOME=$base/cargo-home CARGO_HTTP_CAINFO=$ca cargo fetch 2>&1)
  rc=$?
  res "cargo $(cargo --version | cut -d' ' -f2)" "$(ok_or $rc "$(echo "$out" | tail -1)")"
  cd "$base" || exit 1
fi
if command -v go >/dev/null; then
  out=$(GOPROXY="https://go.$d:$p" GOSUMDB=off GOFLAGS=-modcacherw GOMODCACHE=$base/go-mod SSL_CERT_FILE=$ca \
    go mod download -json golang.org/x/text@v0.20.0 2>&1)
  res "$(go version | cut -d' ' -f3)" "$(ok_or "$(grep -q '"Zip"' <<<"$out"; echo $?)" "$(grep -i error <<<"$out" | head -1)")"
fi
if command -v java >/dev/null; then
  rm -f trust.jks
  keytool -importcert -noprompt -alias pq -file "$ca" -keystore trust.jks -storepass changeit >/dev/null 2>&1
  cat >Fetch.java <<'JAVA'
public class Fetch {
  public static void main(String[] a) throws Exception {
    var r = java.net.http.HttpClient.newHttpClient().send(
        java.net.http.HttpRequest.newBuilder(java.net.URI.create(a[0])).build(),
        java.net.http.HttpResponse.BodyHandlers.discarding());
    System.out.println(r.statusCode());
  }
}
JAVA
  out=$(java -Djavax.net.ssl.trustStore=trust.jks -Djavax.net.ssl.trustStorePassword=changeit Fetch.java \
    "https://maven.$d:$p/junit/junit/4.13.2/junit-4.13.2.pom" 2>&1)
  res "java $(java -version 2>&1 | head -1 | cut -d'"' -f2) HttpClient" "$(ok_or "$([ "$out" = 200 ]; echo $?)" "$(echo "$out" | grep -m1 Exception)")"
fi
if command -v mvn >/dev/null; then
  printf '<settings><mirrors><mirror><id>pq</id><mirrorOf>*</mirrorOf><url>https://maven.%s:%s/</url></mirror></mirrors></settings>\n' "$d" "$p" >settings.xml
  rm -rf m2
  out=$(MAVEN_OPTS="-Djavax.net.ssl.trustStore=$base/trust.jks -Djavax.net.ssl.trustStorePassword=changeit" \
    mvn -B -q -s settings.xml -Dmaven.repo.local="$base/m2" \
    org.apache.maven.plugins:maven-dependency-plugin:3.8.1:get -Dartifact=junit:junit:4.13.2 -Dtransitive=false 2>&1)
  res "mvn $(mvn -version 2>&1 | head -1 | sed 's/\x1b\[[0-9;]*m//g' | cut -d' ' -f3)" "$(ok_or "$([ -f m2/junit/junit/4.13.2/junit-4.13.2.jar ]; echo $?)" "$(echo "$out" | grep -m1 ERROR)")"
fi
if command -v apt-get >/dev/null; then
  mkdir -p apt/lists/partial apt/cache/archives/partial
  echo "deb https://apt.$d:$p/ubuntu $suite main" >apt/sources.list
  out=$(sudo apt-get -o Acquire::https::CaInfo="$ca" -o Dir::Etc::sourcelist="$base/apt/sources.list" \
    -o Dir::Etc::sourceparts=- -o Dir::State::Lists="$base/apt/lists" -o Dir::Cache="$base/apt/cache" update 2>&1)
  res "apt $(apt --version | cut -d' ' -f2)" "$(ok_or "$(grep -q '^Err' <<<"$out"; [ $? = 1 ]; echo $?)" "$(grep -m1 '^Err' <<<"$out")")"
fi
if command -v podman >/dev/null; then
  mkdir -p certs.d && cp "$ca" certs.d/ca.crt
  out=$(podman pull -q --cert-dir "$base/certs.d" "oci.$d:$p/library/busybox:1.37" 2>&1)
  rc=$?
  res "podman $(podman --version | cut -d' ' -f3) ($(podman version --format '{{.Client.GoVersion}}'))" "$(ok_or $rc "$(echo "$out" | tail -1)")"
  out=$(GODEBUG=tlsmlkem=1 podman pull -q --cert-dir "$base/certs.d" "oci.$d:$p/library/busybox:1.37" 2>&1)
  rc=$?
  res "podman GODEBUG=tlsmlkem=1" "$(ok_or $rc "$(echo "$out" | tail -1)")"
  podman rmi -f "oci.$d:$p/library/busybox:1.37" >/dev/null 2>&1
fi
EOF
    tls_metrics
    ;;

  upstreams)
    on_client "$DIR" "$DOMAIN" "$PORT" "$PQ_PATH" "$CLASSICAL_PATH" "$CLASSICAL_PATH_2" <<'EOF'
base=$HOME/$1 d=$2 p=$3
for path in "/pq$4" "/classic$5" "/classic-pq-only$6"; do
  printf '  %s %s\n' "$(curl -sS --cacert "$base/ca.pem" -o /dev/null -w '%{http_code}' "https://files.$d:$p$path")" "$path"
done
EOF
    m=$(metrics)
    pq_host=${UPSTREAM_PQ#https://} classical_host=${UPSTREAM_CLASSICAL#https://}
    check "$(holds [ "$(metric_sum cachedaddy_tls_client_handshakes_total "host=\"$pq_host\".*group=\"X25519MLKEM768\"|group=\"X25519MLKEM768\".*host=\"$pq_host\"" <<<"$m")" -ge 1 ])" "pq-tls: $pq_host agrees X25519MLKEM768"
    check "$(holds [ "$(metric_sum cachedaddy_tls_client_handshakes_total "host=\"$classical_host\"" <<<"$m")" -ge 1 ])" "pq-tls: $classical_host falls back to a classical group, counted"
    check "$(holds [ "$(metric_sum cachedaddy_tls_client_refused_total "host=\"$classical_host\"" <<<"$m")" -ge 1 ])" "pq-tls: $classical_host is refused under pq-only, counted"
    on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager | grep '^{' |
  jq -r 'select(.target? == "cachedaddy_tls") | "  \(.fields.host): \(.fields.message)"' | sort -u
EOF
    tls_metrics
    ;;

  hatch)
    install_config pq-first && reload
    mode=$(logged_mode)
    check "$(holds [ "$mode" = pq-first ])" "pq-tls: a reload logs the new key exchange ($mode)"
    on_client "$DIR" "$DOMAIN" "$PORT" <<'EOF'
base=$HOME/$1 d=$2 p=$3
brief() { echo | openssl s_client -connect "files.$d:$p" -servername "files.$d" -CAfile "$base/ca.pem" -brief "$@" 2>&1; }
printf '  openssl -groups X25519: %s\n' "$(brief -groups X25519 | grep -E 'Peer Temp Key|alert' | head -1)"
printf '  openssl -tls1_2: %s\n' "$(brief -tls1_2 | grep -E 'Protocol version|alert' | head -1)"
if command -v podman >/dev/null; then
  printf '  podman: %s\n' "$(podman pull -q --cert-dir "$base/certs.d" "oci.$d:$p/library/busybox:1.37" 2>&1 | tail -1)"
  podman rmi -f "oci.$d:$p/library/busybox:1.37" >/dev/null 2>&1
fi
EOF
    tls_metrics
    install_config && reload
    mode=$(logged_mode)
    check "$(holds [ "$mode" = pq-only ])" "pq-tls: back to the default ($mode)"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    on_client "$DIR" "$MARK" <<'EOF'
sudo sed -i "/ $2\$/d" /etc/hosts
# sudo: apt-get leaves root-owned files there, and go a read-only module cache.
if [ -d "$HOME/$1" ]; then sudo rm -r --one-file-system -- "$HOME/$1"; fi
echo "  client cleaned"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
