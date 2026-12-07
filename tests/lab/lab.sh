#!/usr/bin/env bash
# Sets up a test lab on Linux hosts reached over SSH (README.md): the server (cachedaddy, nginx,
# perf), the client (package managers, podman, the load), the backends (PostgreSQL, RustFS) and
# the build host (the server unless named). Every step is idempotent; run them again at will.
#
#   check      SSH and passwordless sudo on each host; OS, CPUs, memory and the CPU features the
#              performance numbers depend on (tests/load/README.md)
#   base       OS packages and mise (pinned, checksummed) on every host
#   server     nginx (stopped), perf, the PostgreSQL client
#   build      the C toolchain and sccache on the build host
#   client     podman, Docker, maven and client/mise.toml's tools (node, python, pnpm, uv, oras, crane)
#   secrets    the lab's credentials and a test CA, made here once (LAB_STATE, mode 0600)
#   backends   PostgreSQL and RustFS (backends/mise.toml), with those credentials
#   connect    the credentials to the server (/etc/cachedaddy-test), then a TLS-checked psql and an
#              S3 bucket made and listed from the server
#   source     this checkout's HEAD (or LAB_REF) to ~/cachedaddy on the build host, its mise tools
#   cachedaddy the release binary and the profiling one (frame pointers, line tables), copied to
#              the server's ~/cachedaddy/target when the build host is another
#   tools      inferno (flame graphs) on the server, built by the repository's toolchain
#   env        prints the E2E_* variables the tests read, for `eval "$(lab.sh env)"`
#   all        check base server build client secrets backends connect source cachedaddy tools
#
# Optional roles, for the end-to-end scripts that need them (after `all`; on the backends host):
#   acme       ACME with DNS-01 (tests/e2e/acme.sh): BIND 9 authoritative for LAB_ACME_ZONE with a
#              challenge zone taking TSIG-signed RFC 2136 updates, unbound resolving through it,
#              and Pebble (acme/mise.toml) validating through unbound; the TSIG secret (made by
#              `secrets`) and the lab CA to the server's /etc/cachedaddy-test
#   ipv6       what tests/e2e/ipv6.sh's nat64 and k3s steps use on the backends host: tayga, the
#              k3s installer of K3S_VERSION (versions.sh, SHA-256 checked) in ~/ipv6-e2e, the
#              release binary there, and the image (the binary in the Dockerfile's runtime stage,
#              built with podman on the client) as an OCI archive
#
# More server hosts, for replicas on several machines (tests/e2e/replicas-hosts.sh): LAB_REPLICAS,
# a space-separated list of SSH targets, gets what the server gets (base, server, the backends'
# access, connect, the binaries); the server is not in it.
# More client hosts, for a load the one client cannot drive (tests/load/ci-load.sh): LAB_CLIENTS,
# SSH targets that get what the client gets (base, client, the backends' access); `env` prints
# LOAD_CLIENTS with every client. LAB_RUSTFS_TRASH_MINUTES empties RustFS's trash on a timer (below).
#
# Hosts come from the environment or an inventory file (LAB_INVENTORY, default ./lab.env beside
# this script; lab.env.example has every variable). Usage: lab.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the hosts.
# shellcheck disable=SC2016
set -euo pipefail
LAB_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$LAB_DIR/../.." && pwd)
INVENTORY=${LAB_INVENTORY:-$LAB_DIR/lab.env}
# shellcheck source=/dev/null
[ ! -f "$INVENTORY" ] || . "$INVENTORY"
# shellcheck source=versions.sh
. "$LAB_DIR/versions.sh"

: "${LAB_SERVER:?set LAB_SERVER (SSH target of the server, e.g. admin@server.lab.example) or write lab.env}"
: "${LAB_CLIENT:?set LAB_CLIENT (SSH target of the client)}"
LAB_BACKENDS=${LAB_BACKENDS:-}
LAB_BUILD=${LAB_BUILD:-$LAB_SERVER}
LAB_REPLICAS=${LAB_REPLICAS:-}
LAB_CLIENTS=${LAB_CLIENTS:-}
# The addresses the hosts reach each other at (default: the SSH target's host part).
LAB_SERVER_ADDR=${LAB_SERVER_ADDR:-${LAB_SERVER#*@}}
LAB_BACKENDS_ADDR=${LAB_BACKENDS_ADDR:-${LAB_BACKENDS#*@}}
# The name on the PostgreSQL server's certificate (clients check it, verify-full).
LAB_BACKENDS_NAME=${LAB_BACKENDS_NAME:-backends.lab.example}
LAB_S3_BUCKET=${LAB_S3_BUCKET:-cachedaddy-test}
LAB_STATE=${LAB_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/cachedaddy-lab}
LAB_REF=${LAB_REF:-HEAD}
# The ACME role's zone (the certificate's names are cache.<zone> and *.cache.<zone>) and how long
# Pebble's certificates last, in seconds (short, so renewals come within a test).
LAB_ACME_ZONE=${LAB_ACME_ZONE:-example.test}
LAB_ACME_VALIDITY=${LAB_ACME_VALIDITY:-300}
# Empty RustFS's trash of entries older than this many minutes, every minute (default: never).
LAB_RUSTFS_TRASH_MINUTES=${LAB_RUSTFS_TRASH_MINUTES:-}
# Jobs for the build (default: every CPU of the build host).
LAB_BUILD_JOBS=${LAB_BUILD_JOBS:-}
UPLOAD=cachedaddy-lab-upload # under each SSH user's home
SSH=(ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=30)

say() { printf '== %s\n' "$*"; }
# shellcheck disable=SC2086 # LAB_REPLICAS is a list of SSH targets
hosts() { printf '%s\n' "$LAB_SERVER" $LAB_REPLICAS "$LAB_CLIENT" $LAB_CLIENTS ${LAB_BACKENDS:+"$LAB_BACKENDS"} "$LAB_BUILD" | awk '!seen[$0]++'; }
# The server and every replica host.
# shellcheck disable=SC2086
servers() { printf '%s\n' "$LAB_SERVER" $LAB_REPLICAS | awk '!seen[$0]++'; }
# The client and every other client host.
# shellcheck disable=SC2086
clients() { printf '%s\n' "$LAB_CLIENT" $LAB_CLIENTS | awk '!seen[$0]++'; }

# Copies files to the target's upload directory.
upload() { # <target> <file>...
  local target=$1; shift
  "${SSH[@]}" "$target" "install -d -m 0700 ~/$UPLOAD"
  scp -q -o BatchMode=yes "$@" "$target:$UPLOAD/"
}

# Runs a role script as root (or as the user, with `user`) with versions.sh and any variables
# given on standard input ahead of it, so secrets never reach a command line.
role() { # <target> root|user <script> [--var NAME=value]... [args...]
  local target=$1 as=$2 script=$3; shift 3
  local vars=""
  while [ "${1:-}" = --var ]; do vars+="$(printf '%q' "${2%%=*}")=$(printf '%q' "${2#*=}")"$'\n'; shift 2; done
  local cmd
  cmd="bash -s --$(printf " %q" "$@")"
  [ "$as" = root ] && cmd="sudo $cmd"
  {
    cat "$LAB_DIR/versions.sh"
    # The SSH user's upload directory, also when the script runs under sudo.
    # shellcheck disable=SC2016 # expands on the target
    printf 'LAB_UPLOAD=$(getent passwd "${SUDO_USER:-$(id -un)}" | cut -d: -f6)/%s\n' "$UPLOAD"
    printf '%s' "$vars"
    cat "$LAB_DIR/roles/$script"
  } | "${SSH[@]}" "$target" "$cmd"
}

check() {
  local t
  for t in $(hosts); do
    "${SSH[@]}" "$t" 'set -e; sudo -n true || { echo "$(hostname): no passwordless sudo" >&2; exit 1; }
. /etc/os-release
flags=$(grep -m1 "^flags" /proc/cpuinfo | tr " " "\n" | grep -xE "aes|pclmulqdq|vaes|vpclmulqdq|avx2|avx512f|sha_ni" | tr "\n" " ")
echo "$(hostname): $PRETTY_NAME, $(nproc) CPUs ($(sed -n "s/^model name\t: //p" /proc/cpuinfo | head -1)), $(free -g | awk "/^Mem:/ {print \$2}") GiB, / $(df -h --output=avail / | tail -1 | tr -d " ") free; CPU features: ${flags:-none}"
case " $flags " in *" aes "*) ;; *) echo "  warning: no AES-NI: TLS numbers will not compare" >&2 ;; esac'
  done
}

base() {
  local t
  for t in $(hosts); do role "$t" root base.sh; done
}

server() {
  local t
  for t in $(servers); do role "$t" root server.sh; done
}
build() { role "$LAB_BUILD" root build.sh "$("${SSH[@]}" "$LAB_BUILD" id -un)"; }

client() {
  local c
  for c in $(clients); do
    upload "$c" "$LAB_DIR/client/mise.toml" "$LAB_DIR/client/mise.lock"
    role "$c" user client.sh
  done
}

secrets() {
  install -d -m 0700 "$LAB_STATE"
  local s=$LAB_STATE/secrets.env
  if [ ! -f "$s" ]; then
    (umask 077; printf 'LAB_PG_PASSWORD=%s\nLAB_S3_ACCESS_KEY=%s\nLAB_S3_SECRET_KEY=%s\n' \
      "$(openssl rand -hex 24)" "$(openssl rand -hex 10)" "$(openssl rand -hex 24)" >"$s")
  fi
  # The ACME role's TSIG key (base64, as BIND and cachedaddy read it); added to an older file.
  grep -q '^LAB_ACME_TSIG_SECRET=' "$s" || printf 'LAB_ACME_TSIG_SECRET=%s\n' "$(openssl rand -base64 32)" >>"$s"
  if [ ! -f "$LAB_STATE/ca.pem" ]; then
    (umask 077; openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 \
      -subj "/CN=cachedaddy lab CA" -addext "keyUsage=critical,keyCertSign,cRLSign" \
      -keyout "$LAB_STATE/ca.key" -out "$LAB_STATE/ca.pem" 2>/dev/null)
  fi
  if [ ! -f "$LAB_STATE/pg-cert.pem" ]; then
    local san="DNS:$LAB_BACKENDS_NAME"
    [[ $LAB_BACKENDS_ADDR =~ ^[0-9.]+$|: ]] && san+=",IP:$LAB_BACKENDS_ADDR"
    (umask 077
      openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$LAB_BACKENDS_NAME" \
        -keyout "$LAB_STATE/pg-key.pem" -out "$LAB_STATE/pg.csr" 2>/dev/null
      printf 'subjectAltName=%s\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n' "$san" >"$LAB_STATE/pg.ext"
      openssl x509 -req -in "$LAB_STATE/pg.csr" -CA "$LAB_STATE/ca.pem" -CAkey "$LAB_STATE/ca.key" \
        -CAcreateserial -days 365 -extfile "$LAB_STATE/pg.ext" -out "$LAB_STATE/pg-cert.pem" 2>/dev/null
      rm -f -- "$LAB_STATE/pg.csr" "$LAB_STATE/pg.ext")
  fi
  echo "secrets and the lab CA in $LAB_STATE (keep them; delete the directory to start again)"
}

# The address `from` reaches `to_addr` from (its source address on that route).
src_addr() { # <target> <address>
  "${SSH[@]}" "$1" "ip -o route get $(printf %q "$2")" | sed -n 's/.* src \([^ ]*\).*/\1/p'
}

backends() {
  [ -n "$LAB_BACKENDS" ] || { echo "no LAB_BACKENDS: skipped"; return 0; }
  [ -f "$LAB_STATE/secrets.env" ] || secrets
  local a cidrs=() t
  for t in $(servers) $(clients); do
    a=$(src_addr "$t" "$LAB_BACKENDS_ADDR")
    if [[ $a == *:* ]]; then cidrs+=("$a/128"); else cidrs+=("$a/32"); fi
  done
  upload "$LAB_BACKENDS" "$LAB_DIR/backends/mise.toml" "$LAB_DIR/backends/mise.lock" \
    "$LAB_STATE/pg-cert.pem" "$LAB_STATE/pg-key.pem"
  local vars=()
  while IFS= read -r line; do vars+=(--var "$line"); done <"$LAB_STATE/secrets.env"
  vars+=(--var "LAB_RUSTFS_TRASH_MINUTES=$LAB_RUSTFS_TRASH_MINUTES")
  role "$LAB_BACKENDS" root backends.sh "${vars[@]}" "$LAB_S3_BUCKET" "${cidrs[@]}"
}

connect() {
  [ -n "$LAB_BACKENDS" ] || { echo "no LAB_BACKENDS: skipped"; return 0; }
  # shellcheck source=/dev/null
  . "$LAB_STATE/secrets.env"
  local t
  for t in $(servers); do connect_one "$t"; done
}

connect_one() { # <target>
  upload "$1" "$LAB_STATE/ca.pem"
  {
    printf 'PGHOST=%s\nPGPORT=5432\nPGUSER=cachedaddy\nPGDATABASE=cachedaddy\nPGPASSWORD=%s\n' "$LAB_BACKENDS_ADDR" "$LAB_PG_PASSWORD"
    printf 'S3_ENDPOINT=http://%s:9000\nS3_REGION=us-east-1\nS3_BUCKET=%s\n' "$(addr_for_url "$LAB_BACKENDS_ADDR")" "$LAB_S3_BUCKET"
    printf 'AWS_ACCESS_KEY_ID=%s\nAWS_SECRET_ACCESS_KEY=%s\n' "$LAB_S3_ACCESS_KEY" "$LAB_S3_SECRET_KEY"
  } | "${SSH[@]}" "$1" 'set -e; u=$(id -un)
sudo install -d -m 0750 -o "$u" -g "$u" /etc/cachedaddy-test
(umask 077; cat > /etc/cachedaddy-test/secrets.env); chmod 0600 /etc/cachedaddy-test/secrets.env
install -m 0644 ~/'"$UPLOAD"'/ca.pem /etc/cachedaddy-test/pg-ca.pem; rm -f ~/'"$UPLOAD"'/ca.pem'
  "${SSH[@]}" "$1" "bash -s -- $(printf %q "$LAB_BACKENDS_NAME")" <<'EOF'
set -euo pipefail
set -a; . /etc/cachedaddy-test/secrets.env; set +a
echo "$(hostname): psql (verify-full as $1): $(PGHOSTADDR=$PGHOST PGHOST=$1 PGSSLMODE=verify-full PGSSLROOTCERT=/etc/cachedaddy-test/pg-ca.pem \
  psql -X -At -v ON_ERROR_STOP=1 -c "select current_user || ' ' || current_database() || ' ' || version()" | cut -c1-80)"
s3() { curl -fsS --aws-sigv4 "aws:amz:$S3_REGION:s3" --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" "$@"; }
# An empty body with its length: S3 refuses a chunked one (411).
s3 -o /dev/null -X PUT --data-binary "" "$S3_ENDPOINT/$S3_BUCKET" 2>/dev/null || s3 -o /dev/null -I "$S3_ENDPOINT/$S3_BUCKET"
s3 -o /dev/null -X PUT --data-binary probe "$S3_ENDPOINT/$S3_BUCKET/lab-probe"
[ "$(s3 "$S3_ENDPOINT/$S3_BUCKET/lab-probe")" = probe ]
s3 -o /dev/null -X DELETE "$S3_ENDPOINT/$S3_BUCKET/lab-probe"
if curl -fsS -o /dev/null --aws-sigv4 "aws:amz:$S3_REGION:s3" --user "$AWS_ACCESS_KEY_ID:wrong" "$S3_ENDPOINT/$S3_BUCKET" 2>/dev/null; then
  echo "S3 accepted a wrong key" >&2; exit 1
fi
echo "s3: bucket $S3_BUCKET at $S3_ENDPOINT written, read and deleted; a wrong key refused"
EOF
}

addr_for_url() { if [[ $1 == *:* ]]; then echo "[$1]"; else echo "$1"; fi; }

source_() {
  local rev
  rev=$(git -C "$REPO" rev-parse "$LAB_REF")
  say "source: $(git -C "$REPO" log -1 --format='%h %s' "$rev")$(git -C "$REPO" diff --quiet HEAD -- 2>/dev/null || echo ' (uncommitted changes are NOT included)')"
  git -C "$REPO" archive --format=tar "$rev" | zstd -q -T0 |
    "${SSH[@]}" "$LAB_BUILD" "set -e; mkdir -p ~/cachedaddy
if [ -e ~/cachedaddy.new ]; then rm -r --one-file-system -- ~/cachedaddy.new; fi
mkdir ~/cachedaddy.new; zstd -dq | tar -x -C ~/cachedaddy.new
# Only files whose content changed are written, stamped now: the archive's commit times would
# leave a file going back to an older commit older than the build, and cargo would skip it.
rsync -rlc --delete --exclude=/target --exclude=/COMMIT ~/cachedaddy.new/ ~/cachedaddy/
rm -r --one-file-system -- ~/cachedaddy.new
cd ~/cachedaddy; echo $rev > COMMIT
MISE_TRUSTED_CONFIG_PATHS=\$HOME/cachedaddy MISE_YES=1 MISE_LOCKED=1 mise install -q
echo \"source: ~/cachedaddy at \$(cat COMMIT), tools: \$(MISE_TRUSTED_CONFIG_PATHS=\$HOME/cachedaddy mise ls --current --no-header 2>/dev/null | awk '{print \$1\"@\"\$2}' | tr '\n' ' ')\""
}

cachedaddy() {
  "${SSH[@]}" "$LAB_BUILD" "bash -s -- $(printf %q "$LAB_BUILD_JOBS")" <<'EOF'
set -euo pipefail
cd ~/cachedaddy
export MISE_TRUSTED_CONFIG_PATHS=$HOME/cachedaddy
eval "$(mise activate bash --shims)"
[ ! -f /etc/cachedaddy-lab/build.env ] || . /etc/cachedaddy-lab/build.env
export CARGO_BUILD_JOBS=${1:-$(nproc)}
t0=$SECONDS
cargo build --locked --release -p cachedaddy 2>&1 | grep -vE '^ +(Compiling|Downloaded|Downloading)' || exit 1
# Line tables and frame pointers: whole stacks in perf at no measurable cost (tests/load/README.md).
RUSTFLAGS="-C force-frame-pointers=yes" cargo build --locked --profile profiling -p cachedaddy 2>&1 |
  grep -vE '^ +(Compiling|Downloaded|Downloading)' || exit 1
echo "cachedaddy: $(target/release/cachedaddy version) built in $((SECONDS - t0)) s (release and profiling)"
EOF
  local p t
  for t in $(servers); do
    [ "$t" != "$LAB_BUILD" ] || continue
    for p in release profiling; do
      "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/target/$p/cachedaddy" |
        "${SSH[@]}" "$t" "mkdir -p ~/cachedaddy/target/$p && cat > ~/cachedaddy/target/$p/cachedaddy.new && chmod 0755 ~/cachedaddy/target/$p/cachedaddy.new && mv ~/cachedaddy/target/$p/cachedaddy.new ~/cachedaddy/target/$p/cachedaddy"
    done
    "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/COMMIT" | "${SSH[@]}" "$t" "cat > ~/cachedaddy/COMMIT"
    echo "copied to $t's ~/cachedaddy/target/{release,profiling}"
  done
}

tools() {
  "${SSH[@]}" "$LAB_BUILD" "bash -s -- $INFERNO_VERSION" <<'EOF'
set -euo pipefail
cd ~/cachedaddy
export MISE_TRUSTED_CONFIG_PATHS=$HOME/cachedaddy
eval "$(mise activate bash --shims)"
if ! cargo install --list --root ~/.local | grep -qx "inferno v$1:"; then
  cargo install -q --locked --root ~/.local inferno --version "$1"
fi
echo "tools: $(cargo install --list --root ~/.local | grep "^inferno ")"
EOF
  if [ "$LAB_BUILD" != "$LAB_SERVER" ]; then
    local b
    for b in inferno-flamegraph inferno-collapse-perf; do
      "${SSH[@]}" "$LAB_BUILD" "cat ~/.local/bin/$b" |
        "${SSH[@]}" "$LAB_SERVER" "mkdir -p ~/.local/bin && cat > ~/.local/bin/$b && chmod 0755 ~/.local/bin/$b"
    done
  fi
}

acme() {
  [ -n "$LAB_BACKENDS" ] || { echo "no LAB_BACKENDS: the ACME role runs there; skipped"; return 0; }
  if [ ! -f "$LAB_STATE/pg-cert.pem" ] || ! grep -q '^LAB_ACME_TSIG_SECRET=' "$LAB_STATE/secrets.env" 2>/dev/null; then
    secrets
  fi
  local a cidrs=() t tsig
  for t in "$LAB_SERVER" "$LAB_CLIENT"; do
    a=$(src_addr "$t" "$LAB_BACKENDS_ADDR")
    if [[ $a == *:* ]]; then cidrs+=("$a/128"); else cidrs+=("$a/32"); fi
  done
  tsig=$(sed -n 's/^LAB_ACME_TSIG_SECRET=//p' "$LAB_STATE/secrets.env")
  # Pebble serves the backends host's lab certificate, which names its address.
  upload "$LAB_BACKENDS" "$LAB_DIR/acme/mise.toml" "$LAB_DIR/acme/mise.lock" \
    "$LAB_STATE/pg-cert.pem" "$LAB_STATE/pg-key.pem"
  role "$LAB_BACKENDS" root acme.sh --var "LAB_ACME_TSIG_SECRET=$tsig" \
    "$LAB_ACME_ZONE" "$LAB_BACKENDS_ADDR" "$LAB_SERVER_ADDR" "$LAB_ACME_VALIDITY" "${cidrs[@]}"
  # The server: the TSIG secret for cachedaddy's rfc2136 provider (on standard input, never a
  # command line) and the lab CA, which Pebble's TLS certificate is signed by.
  upload "$LAB_SERVER" "$LAB_STATE/ca.pem"
  printf '%s\n' "$tsig" | "${SSH[@]}" "$LAB_SERVER" 'set -e; u=$(id -un)
sudo install -d -m 0750 -o "$u" -g "$u" /etc/cachedaddy-test
(umask 077; cat > /etc/cachedaddy-test/acme-tsig.secret)
install -m 0644 ~/'"$UPLOAD"'/ca.pem /etc/cachedaddy-test/lab-ca.pem; rm -f ~/'"$UPLOAD"'/ca.pem
echo "server: /etc/cachedaddy-test/acme-tsig.secret and /etc/cachedaddy-test/lab-ca.pem"'
}

ipv6() {
  [ -n "$LAB_BACKENDS" ] || { echo "no LAB_BACKENDS: ipv6.sh needs one; skipped"; return 0; }
  # tayga (its own service off: ipv6.sh runs it with its own configuration) and the k3s installer.
  "${SSH[@]}" "$LAB_BACKENDS" "bash -s --$(printf ' %q' "$K3S_VERSION" "$K3S_INSTALL_SHA256")" <<'EOF'
set -euo pipefail
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends tayga >/dev/null
sudo systemctl disable --now -q tayga 2>/dev/null || true
mkdir -p ~/ipv6-e2e
curl -fsSL -o ~/ipv6-e2e/install-k3s.sh.new "https://raw.githubusercontent.com/k3s-io/k3s/${1//+/%2B}/install.sh"
echo "$2  $HOME/ipv6-e2e/install-k3s.sh.new" | sha256sum -c --quiet
mv ~/ipv6-e2e/install-k3s.sh.new ~/ipv6-e2e/install-k3s.sh
echo "ipv6: tayga $(dpkg-query -W -f '${Version}' tayga), the k3s $1 installer in ~/ipv6-e2e"
EOF
  # The release binary, which the nat64 step runs there.
  "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/target/release/cachedaddy" |
    "${SSH[@]}" "$LAB_BACKENDS" "cat > ~/ipv6-e2e/cachedaddy.new && chmod 0755 ~/ipv6-e2e/cachedaddy.new && mv ~/ipv6-e2e/cachedaddy.new ~/ipv6-e2e/cachedaddy"
  # The image: that binary in the Dockerfile's runtime stage (its pinned base, user, data
  # directory and entrypoint, from the commit LAB_REF), built with podman on the client and
  # saved as an OCI archive for k3s to import. The image workflow's own build is not repeated.
  local ctx=ipv6-e2e-image rev
  rev=$(git -C "$REPO" rev-parse "$LAB_REF")
  "${SSH[@]}" "$LAB_CLIENT" "mkdir -p ~/$ctx/var/lib/cachedaddy"
  { git -C "$REPO" show "$rev:Dockerfile" | grep '^ARG RUNTIME_IMAGE='
    git -C "$REPO" show "$rev:Dockerfile" | sed -n '/^FROM \${RUNTIME_IMAGE}/,$p' | sed 's#--from=build ##; s# /out/# ./#'
  } | "${SSH[@]}" "$LAB_CLIENT" "cat > ~/$ctx/Containerfile"
  "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/target/release/cachedaddy" |
    "${SSH[@]}" "$LAB_CLIENT" "cat > ~/$ctx/cachedaddy && chmod 0755 ~/$ctx/cachedaddy"
  "${SSH[@]}" "$LAB_CLIENT" "set -e; cd ~/$ctx
podman build -q -t localhost/cachedaddy:ipv6-e2e . >/dev/null
podman save -q --format oci-archive -o image.tar localhost/cachedaddy:ipv6-e2e"
  "${SSH[@]}" "$LAB_CLIENT" "cat ~/$ctx/image.tar" |
    "${SSH[@]}" "$LAB_BACKENDS" "cat > ~/ipv6-e2e/image.tar.new && mv ~/ipv6-e2e/image.tar.new ~/ipv6-e2e/image.tar && echo \"ipv6: ~/ipv6-e2e/cachedaddy and image.tar (\$(du -h ~/ipv6-e2e/image.tar | cut -f1))\""
  "${SSH[@]}" "$LAB_CLIENT" "podman rmi -i localhost/cachedaddy:ipv6-e2e >/dev/null
for f in Containerfile cachedaddy image.tar; do rm -f ~/$ctx/\$f; done
rmdir ~/$ctx/var/lib/cachedaddy ~/$ctx/var/lib ~/$ctx/var ~/$ctx"
}

env_() {
  printf 'export E2E_SERVER=%q E2E_CLIENT=%q E2E_SERVER_ADDR=%q\n' "$LAB_SERVER" "$LAB_CLIENT" "$LAB_SERVER_ADDR"
  # replicas-hosts.sh: the server and every replica host.
  [ -z "$LAB_REPLICAS" ] || printf 'export E2E_RH_HOSTS=%q\n' "$(servers | tr '\n' ' ' | sed 's/ $//')"
  # ci-load.sh: every client host.
  [ -z "$LAB_CLIENTS" ] || printf 'export LOAD_CLIENTS=%q\n' "$(clients | tr '\n' ' ' | sed 's/ $//')"
  if [ -n "$LAB_BACKENDS" ]; then
    printf 'export E2E_PG_TLS_NAME=%q E2E_REP_TLS_NAME=%q E2E_PG_CA=/etc/cachedaddy-test/pg-ca.pem\n' "$LAB_BACKENDS_NAME" "$LAB_BACKENDS_NAME"
    # ipv6.sh: the backends host, its PostgreSQL (roles/backends.sh) and the interface the hosts
    # share (the server's, towards the backends host).
    printf 'export E2E_BACKENDS=%q E2E_V6_TLS_NAME=%q E2E_V6_PG_CONF=/srv/postgresql/data E2E_V6_PG_UNIT=lab-postgresql E2E_V6_IFACE=%q\n' \
      "$LAB_BACKENDS" "$LAB_BACKENDS_NAME" \
      "$("${SSH[@]}" "$LAB_SERVER" "ip -o route get $(printf %q "$LAB_BACKENDS_ADDR")" | sed -n 's/.* dev \([^ ]*\).*/\1/p')"
    # acme.sh: the ACME role's host and zone.
    printf 'export E2E_ACME_HOST=%q E2E_ACME_ADDR=%q E2E_ACME_ZONE=%q\n' "$LAB_BACKENDS" "$LAB_BACKENDS_ADDR" "$LAB_ACME_ZONE"
  fi
}

[ $# -gt 0 ] || { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 2; }
for step in "$@"; do
  [ "$step" = all ] && set -- check base server build client secrets backends connect source cachedaddy tools && break
done
for step in "$@"; do
  case $step in
    check | base | server | build | client | secrets | backends | connect | cachedaddy | tools | acme | ipv6)
      say "$step"; t0=$SECONDS; "$step"; echo "   ($step: $((SECONDS - t0)) s)" ;;
    source) say source; t0=$SECONDS; source_; echo "   (source: $((SECONDS - t0)) s)" ;;
    env) env_ ;;
    *) echo "unknown step $step (see lab.sh with no arguments)" >&2; exit 2 ;;
  esac
done
