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
#   client     podman, maven and client/mise.toml's tools (node, python, pnpm, uv, oras, crane)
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
# The addresses the hosts reach each other at (default: the SSH target's host part).
LAB_SERVER_ADDR=${LAB_SERVER_ADDR:-${LAB_SERVER#*@}}
LAB_BACKENDS_ADDR=${LAB_BACKENDS_ADDR:-${LAB_BACKENDS#*@}}
# The name on the PostgreSQL server's certificate (clients check it, verify-full).
LAB_BACKENDS_NAME=${LAB_BACKENDS_NAME:-backends.lab.example}
LAB_S3_BUCKET=${LAB_S3_BUCKET:-cachedaddy-test}
LAB_STATE=${LAB_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/cachedaddy-lab}
LAB_REF=${LAB_REF:-HEAD}
# Jobs for the build (default: every CPU of the build host).
LAB_BUILD_JOBS=${LAB_BUILD_JOBS:-}
UPLOAD=cachedaddy-lab-upload # under each SSH user's home
SSH=(ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=30)

say() { printf '== %s\n' "$*"; }
hosts() { printf '%s\n' "$LAB_SERVER" "$LAB_CLIENT" ${LAB_BACKENDS:+"$LAB_BACKENDS"} "$LAB_BUILD" | awk '!seen[$0]++'; }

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

server() { role "$LAB_SERVER" root server.sh; }
build() { role "$LAB_BUILD" root build.sh "$("${SSH[@]}" "$LAB_BUILD" id -un)"; }

client() {
  upload "$LAB_CLIENT" "$LAB_DIR/client/mise.toml" "$LAB_DIR/client/mise.lock"
  role "$LAB_CLIENT" user client.sh
}

secrets() {
  install -d -m 0700 "$LAB_STATE"
  local s=$LAB_STATE/secrets.env
  if [ ! -f "$s" ]; then
    (umask 077; printf 'LAB_PG_PASSWORD=%s\nLAB_S3_ACCESS_KEY=%s\nLAB_S3_SECRET_KEY=%s\n' \
      "$(openssl rand -hex 24)" "$(openssl rand -hex 10)" "$(openssl rand -hex 24)" >"$s")
  fi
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
  for t in "$LAB_SERVER" "$LAB_CLIENT"; do
    a=$(src_addr "$t" "$LAB_BACKENDS_ADDR")
    if [[ $a == *:* ]]; then cidrs+=("$a/128"); else cidrs+=("$a/32"); fi
  done
  upload "$LAB_BACKENDS" "$LAB_DIR/backends/mise.toml" "$LAB_DIR/backends/mise.lock" \
    "$LAB_STATE/pg-cert.pem" "$LAB_STATE/pg-key.pem"
  local vars=()
  while IFS= read -r line; do vars+=(--var "$line"); done <"$LAB_STATE/secrets.env"
  role "$LAB_BACKENDS" root backends.sh "${vars[@]}" "$LAB_S3_BUCKET" "${cidrs[@]}"
}

connect() {
  [ -n "$LAB_BACKENDS" ] || { echo "no LAB_BACKENDS: skipped"; return 0; }
  # shellcheck source=/dev/null
  . "$LAB_STATE/secrets.env"
  upload "$LAB_SERVER" "$LAB_STATE/ca.pem"
  {
    printf 'PGHOST=%s\nPGPORT=5432\nPGUSER=cachedaddy\nPGDATABASE=cachedaddy\nPGPASSWORD=%s\n' "$LAB_BACKENDS_ADDR" "$LAB_PG_PASSWORD"
    printf 'S3_ENDPOINT=http://%s:9000\nS3_REGION=us-east-1\nS3_BUCKET=%s\n' "$(addr_for_url "$LAB_BACKENDS_ADDR")" "$LAB_S3_BUCKET"
    printf 'AWS_ACCESS_KEY_ID=%s\nAWS_SECRET_ACCESS_KEY=%s\n' "$LAB_S3_ACCESS_KEY" "$LAB_S3_SECRET_KEY"
  } | "${SSH[@]}" "$LAB_SERVER" 'set -e; u=$(id -un)
sudo install -d -m 0750 -o "$u" -g "$u" /etc/cachedaddy-test
(umask 077; cat > /etc/cachedaddy-test/secrets.env); chmod 0600 /etc/cachedaddy-test/secrets.env
install -m 0644 ~/'"$UPLOAD"'/ca.pem /etc/cachedaddy-test/pg-ca.pem; rm -f ~/'"$UPLOAD"'/ca.pem'
  "${SSH[@]}" "$LAB_SERVER" "bash -s -- $(printf %q "$LAB_BACKENDS_NAME")" <<'EOF'
set -euo pipefail
set -a; . /etc/cachedaddy-test/secrets.env; set +a
echo "psql (verify-full as $1): $(PGHOSTADDR=$PGHOST PGHOST=$1 PGSSLMODE=verify-full PGSSLROOTCERT=/etc/cachedaddy-test/pg-ca.pem \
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
  if [ "$LAB_BUILD" != "$LAB_SERVER" ]; then
    local p
    for p in release profiling; do
      "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/target/$p/cachedaddy" |
        "${SSH[@]}" "$LAB_SERVER" "mkdir -p ~/cachedaddy/target/$p && cat > ~/cachedaddy/target/$p/cachedaddy.new && chmod 0755 ~/cachedaddy/target/$p/cachedaddy.new && mv ~/cachedaddy/target/$p/cachedaddy.new ~/cachedaddy/target/$p/cachedaddy"
    done
    "${SSH[@]}" "$LAB_BUILD" "cat ~/cachedaddy/COMMIT" | "${SSH[@]}" "$LAB_SERVER" "cat > ~/cachedaddy/COMMIT"
    echo "copied to the server's ~/cachedaddy/target/{release,profiling}"
  fi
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

env_() {
  printf 'export E2E_SERVER=%q E2E_CLIENT=%q E2E_SERVER_ADDR=%q\n' "$LAB_SERVER" "$LAB_CLIENT" "$LAB_SERVER_ADDR"
  if [ -n "$LAB_BACKENDS" ]; then
    printf 'export E2E_PG_TLS_NAME=%q E2E_REP_TLS_NAME=%q E2E_PG_CA=/etc/cachedaddy-test/pg-ca.pem\n' "$LAB_BACKENDS_NAME" "$LAB_BACKENDS_NAME"
  fi
}

[ $# -gt 0 ] || { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 2; }
for step in "$@"; do
  [ "$step" = all ] && set -- check base server build client secrets backends connect source cachedaddy tools && break
done
for step in "$@"; do
  case $step in
    check | base | server | build | client | secrets | backends | connect | cachedaddy | tools)
      say "$step"; t0=$SECONDS; "$step"; echo "   ($step: $((SECONDS - t0)) s)" ;;
    source) say source; t0=$SECONDS; source_; echo "   (source: $((SECONDS - t0)) s)" ;;
    env) env_ ;;
    *) echo "unknown step $step (see lab.sh with no arguments)" >&2; exit 2 ;;
  esac
done
