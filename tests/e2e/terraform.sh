#!/usr/bin/env bash
# Terraform and OpenTofu registry caches with the real CLIs, terraform and tofu (pinned through
# mise on the client): `init` of a configuration with providers and a registry module through
# the cache's provider mirror and module registry, compared with a direct `init`; parallel cold
# inits. Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_TF_UNIT with its own user, configuration (a
#             `terraform` cache at /terraform whose module sources on github.com point at a `git`
#             cache at /github) and data directory; HTTPS on E2E_TF_PORT with a test CA (the
#             mirror protocol is HTTPS only), which the client trusts through SSL_CERT_FILE;
#             starts it on an empty store.
#   direct    for each CLI of E2E_TF_CLIS, `init` straight from its registry: the lock file
#             every cached init must agree with.
#   fresh     restarts the unit on an empty store.
#   cold      for each CLI, `init` through the cache with a new data directory and no lock file,
#   warm      then `validate`; HTTPS_PROXY points at a closed port, so the CLI reaches nothing but
#             the cache. Its lock file must hold one `h1:` per provider and only hashes the
#             direct lock file has; an `init` through the cache with the direct lock file must
#             leave it unchanged. warm asks the registries nothing.
#   parallel  on an empty store, E2E_TF_PARALLEL cold inits at once with the first CLI, each with
#             its own data directory: the same lock file, each object fetched upstream once.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo and openssl on the server; mise on the client. Usage: terraform.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_TF_UNIT:-cachedaddy-terraform}
E2E_ADMIN=${E2E_TF_ADMIN:-127.0.0.1:28150}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_TF_PORT:-18150}
HOST=${E2E_TF_HOST:-$E2E_SERVER_ADDR}
BASE="https://$HOST:$PORT"
DIR=${E2E_TF_CLIENT_DIR:-e2e-terraform} # on the client, under its home
# The CLIs as mise tool versions: the command each runs is the tool's name, `opentofu` runs `tofu`.
CLIS=${E2E_TF_CLIS:-terraform@1.17.3 opentofu@1.13.11}
# Providers as <namespace>/<type>=<version>, and one registry module as
# <namespace>/<name>/<system>=<version>.
PROVIDERS=${E2E_TF_PROVIDERS:-hashicorp/aws=6.75.0 hashicorp/random=3.9.1 hashicorp/null=3.3.2}
MODULE=${E2E_TF_MODULE:-cloudposse/label/null=0.25.0}
PARALLEL=${E2E_TF_PARALLEL:-16}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of every cache so far
  metrics | metric_sum http_client_request_duration_seconds_count
}

upstream_bytes() { # bytes fetched upstream so far
  metrics | metric_sum cachedaddy_upstream_bytes_bytes_total
}

fresh_store() {
  on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl stop "$unit"
for path in "$data/blobs" "$data/spool" "$data/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo systemctl start "$unit"
EOF
  wait_ready
}

# The access lines since a time, summarised: requests by cache, kind and result.
summarise() {
  jq -r '[.cache, (.path | if test("\\.zip$") then "package"
       elif test("index\\.json$") then "index" elif test("\\.json") then "version"
       elif test("/download/") then "download-document" elif test("/download$") then "module-location"
       elif test("/versions$") then "module-versions" elif test("/archive/") then "module-archive"
       else "git" end), .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# One `init` on the client. Arguments: the client directory, the run's name, the mise tool, the
# cache's URL ("" for direct), the lock file to start from ("" for none), the providers, the
# module, and optionally `novalidate` (the parallel run: 16 aws providers started at once do not
# fit a small client's memory). Prints the lock file's hashes, one `<provider> <hash>` per
# line, sorted.
INIT='
set -uo pipefail
base=$HOME/$1 run=$2 tool=$3 cache=$4 lock=$5 providers=$6 module=$7 validate=${8:-validate}
work=$base/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work/config"
cli=${tool%%@*}; [ "$cli" = opentofu ] && cli=tofu
case $cli in tofu) registry=registry.opentofu.org ;; *) registry=registry.terraform.io ;; esac
{
  echo "terraform {"
  echo "  required_providers {"
  for p in $providers; do
    name=${p%%=*}; echo "    ${name#*/} = { source = \"$name\", version = \"= ${p#*=}\" }"
  done
  echo "  }"
  echo "}"
  echo "module \"label\" {"
  echo "  source  = \"${module%%=*}\""
  echo "  version = \"${module#*=}\""
  echo "  name    = \"demo\""
  echo "}"
  echo "resource \"random_pet\" \"demo\" {}"
  echo "resource \"null_resource\" \"demo\" {}"
} >"$work/config/main.tf"
# Its own temporary directory: the CLI downloads each package there first.
mkdir -p "$work/tmp"
export TF_DATA_DIR=$work/data TF_IN_AUTOMATION=1 CHECKPOINT_DISABLE=1 TMPDIR=$work/tmp
if [ -n "$cache" ]; then
  cat >"$work/cli.tfrc" <<RC
provider_installation {
  network_mirror {
    url = "$cache/terraform/providers/"
  }
}
host "$registry" {
  services = {
    "modules.v1"   = "$cache/terraform/modules/$registry/"
    "providers.v1" = "https://$registry/v1/providers/"
  }
}
RC
  # git (which clones the module through the git cache) reads its CA bundle from its own setting.
  export TF_CLI_CONFIG_FILE=$work/cli.tfrc SSL_CERT_FILE=$base/ca-bundle.pem GIT_SSL_CAINFO=$base/ca-bundle.pem
  host=${cache#https://}; host=${host%%[:/]*}
  export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 NO_PROXY=$host no_proxy=$host
else
  export TF_CLI_CONFIG_FILE=$work/empty.tfrc; : >"$TF_CLI_CONFIG_FILE"
fi
[ -n "$lock" ] && cp -- "$base/$lock" "$work/config/.terraform.lock.hcl"
cd "$work/config"
if ! mise exec "$tool" -- "$cli" init -input=false -no-color >"$work/init.log" 2>&1; then
  echo "init FAILED: $(tail -20 "$work/init.log" | tr "\n" " ")" >&2; exit 1
fi
if [ "$validate" = validate ] && ! mise exec "$tool" -- "$cli" validate -no-color >"$work/validate.log" 2>&1; then
  echo "validate FAILED: $(tr "\n" " " <"$work/validate.log")" >&2; exit 1
fi
cp -- .terraform.lock.hcl "$base/$run.lock.hcl"
awk "/^provider / { gsub(/\"/, \"\", \$2); p = \$2 } /\"(h1|zh):/ { gsub(/[\",]/, \"\"); print p, \$1 }" \
  .terraform.lock.hcl | sort
# The providers unpacked are most of a gigabyte (aws): only the lock file is kept.
cd "$base" && rm -r -- "$work"
'

# The `h1:` lines of a hash listing.
h1() { grep ' h1:' "$1"; }

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 name=$5
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
work=$(mktemp -d -p "$HOME")
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=cachedaddy e2e terraform CA" \
  -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$name" -keyout "$work/key.pem" \
  -out "$work/req.pem" 2>/dev/null
if [[ $name =~ ^[0-9.]+$ ]]; then san="IP:$name"; else san="DNS:$name"; fi
printf 'subjectAltName=%s\n' "$san" >"$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
  -days 2 -extfile "$work/ext.cnf" -out "$work/cert.pem" 2>/dev/null
sudo install -m 0644 "$work/ca.pem" "/etc/$unit/ca.pem"
sudo install -m 0644 "$work/cert.pem" "/etc/$unit/cert.pem"
sudo install -m 0640 -o root -g "$user" "$work/key.pem" "/etc/$unit/key.pem"
for f in ca.key ca.pem ca.srl key.pem req.pem ext.cnf cert.pem; do rm -f -- "$work/$f"; done
rmdir "$work"
config=$(mktemp -p "$HOME")
cat >"$config" <<TOML
[log]
format = "json"

[limits]
memory = "512MiB"

[admin]
address = "$admin"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"
max_connections = 1024
tls = { cert = "/etc/$unit/cert.pem", key = "/etc/$unit/key.pem" }

[[cache]]
name = "terraform"
type = "terraform"
hosts = ["$name"]
path_prefix = "/terraform"
git = { "github.com" = "/github" }

[[cache]]
name = "github"
type = "git"
hosts = ["$name"]
path_prefix = "/github"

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
Description=cachedaddy Terraform end-to-end cache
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
EOF
    ok=$?
    # The client trusts the test CA beside the system's roots, and has the CLIs.
    ssh -o BatchMode=yes "$E2E_SERVER" sudo cat "/etc/$E2E_UNIT/ca.pem" >"$E2E_OUT/terraform-ca.pem" || ok=1
    on_client "$DIR" "$(cat "$E2E_OUT/terraform-ca.pem")" "$CLIS" <<'EOF' || ok=1
set -eu
base=$HOME/$1 ca=$2 clis=$3
mkdir -p "$base"
cat /etc/ssl/certs/ca-certificates.crt >"$base/ca-bundle.pem"
printf '%s\n' "$ca" >>"$base/ca-bundle.pem"
for tool in $clis; do mise install -q "$tool"; done
EOF
    fresh_store || ok=1
    check "$ok" "terraform: $E2E_UNIT serves on $BASE, the client has $CLIS"
    ;;

  direct)
    for tool in $CLIS; do
      run=direct-${tool%%@*}
      start=$(date +%s.%N)
      printf '%s' "$INIT" | on_client "$DIR" "$run" "$tool" "" "" "$PROVIDERS" "$MODULE" >"$E2E_OUT/terraform-$run.txt"
      ok=$?
      end=$(date +%s.%N)
      printf '  %s: %.1f s, %s hashes (%s h1:)\n' "$tool" "$(echo "$end - $start" | bc)" \
        "$(wc -l <"$E2E_OUT/terraform-$run.txt")" "$(h1 "$E2E_OUT/terraform-$run.txt" | wc -l)"
      check "$ok" "terraform: direct init with $tool"
    done
    ;;

  fresh)
    fresh_store
    check $? "terraform: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    for tool in $CLIS; do
      cli=${tool%%@*}
      run=$step-$cli
      before=$(upstream_fetches) bytes=$(upstream_bytes)
      since=$(server_now)
      start=$(date +%s.%N)
      printf '%s' "$INIT" | on_client "$DIR" "$run" "$tool" "$BASE" "" "$PROVIDERS" "$MODULE" >"$E2E_OUT/terraform-$run.txt"
      ok=$?
      end=$(date +%s.%N)
      after=$(upstream_fetches)
      lines=$(access_since "$since")
      printf '  %s: %.1f s, upstream requests %s, %s MB; requests by cache, kind and result:\n' \
        "$tool" "$(echo "$end - $start" | bc)" "$((after - before))" \
        "$(( ($(upstream_bytes) - bytes) / 1000000 ))"
      summarise <<<"$lines"
      # A lock file written through the mirror holds this platform's hashes only: its h1: (terraform),
      # or its h1: and the mirror's zh: (tofu), one h1: per provider, each one the direct init
      # recorded too (the direct init records every platform's zh:, and tofu's every platform's h1:).
      mine=$E2E_OUT/terraform-$run.txt direct=$E2E_OUT/terraform-direct-$cli.txt
      extra=$(comm -23 "$mine" "$direct")
      providers=$(wc -w <<<"$PROVIDERS")
      if [ -z "$extra" ] && [ "$(h1 "$mine" | wc -l)" = "$providers" ]; then
        echo "  lock file: $(wc -l <"$mine") hashes, one h1: per provider, each in the direct init's lock file"
      else
        echo "  lock file hashes not in the direct init's, or not one h1: per provider:"
        sed 's/^/    /' "$mine"
        ok=1
      fi
      check "$ok" "terraform: $run init through the cache, lock file hashes agree with the direct init's"
      if [ "$step" = warm ]; then
        # The git cache revalidates a repository's refs after its own refs_ttl (1 minute), so
        # only the terraform cache's requests count here.
        misses=$(jq -r 'select(.cache == "terraform" and .result != "hit" and .result != "negative") | .result' <<<"$lines" | wc -l)
        [ "$misses" = 0 ]
        check $? "terraform: $run asked the registries nothing (terraform cache misses $misses; upstream requests $((after - before)), the git cache's refs included)"
      fi
      # With the direct init's lock file, the cached init keeps it as it is.
      printf '%s' "$INIT" | on_client "$DIR" "$run-locked" "$tool" "$BASE" "direct-$cli.lock.hcl" "$PROVIDERS" "$MODULE" >"$E2E_OUT/terraform-$run-locked.txt"
      ok=$?
      diff "$E2E_OUT/terraform-direct-$cli.txt" "$E2E_OUT/terraform-$run-locked.txt" >/dev/null || ok=1
      on_client "$DIR" "$cli" "$run" <<'EOF' || ok=1
cmp -s "$HOME/$1/direct-$2.lock.hcl" "$HOME/$1/$3-locked.lock.hcl"
EOF
      check "$ok" "terraform: $run with the direct lock file through the cache leaves it unchanged"
    done
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches) bytes=$(upstream_bytes)
    tool=${CLIS%% *}
    # The inits start on the client together, from one SSH session (sshd refuses a burst of them).
    printf '%s' "$INIT" | ssh -o BatchMode=yes "$E2E_CLIENT" "cat >$DIR/init.sh"
    start=$(date +%s.%N)
    on_client "$DIR" "$PARALLEL" "$tool" "$BASE" "$PROVIDERS" "$MODULE" <<'EOF' >"$E2E_OUT/terraform-parallel.log" 2>&1
base=$1 n=$2 tool=$3 cache=$4 providers=$5 module=$6
pids=()
for i in $(seq 1 "$n"); do
  bash "$HOME/$base/init.sh" "$base" "parallel-$i" "$tool" "$cache" "" "$providers" "$module" novalidate \
    >"$HOME/$base/parallel-$i.txt" 2>"$HOME/$base/parallel-$i.err" &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
for i in $(seq 1 "$n"); do
  [ -s "$HOME/$base/parallel-$i.err" ] && { echo "init $i: $(cut -c1-300 "$HOME/$base/parallel-$i.err")"; fail=1; }
done
exit "$fail"
EOF
    ok=$?
    end=$(date +%s.%N)
    sed 's/^/  /' "$E2E_OUT/terraform-parallel.log"
    for i in $(seq 1 "$PARALLEL"); do
      ssh -o BatchMode=yes "$E2E_CLIENT" cat "$DIR/parallel-$i.txt" >"$E2E_OUT/terraform-parallel-$i.txt" || ok=1
    done
    sets=$(cat "$E2E_OUT"/terraform-parallel-*.txt | sha256sum | cut -c1-16)
    for i in $(seq 1 "$PARALLEL"); do
      cmp -s "$E2E_OUT/terraform-parallel-1.txt" "$E2E_OUT/terraform-parallel-$i.txt" || ok=1
    done
    printf '  %s parallel cold inits with %s: %.1f s, lock files %s\n' "$PARALLEL" "$tool" "$(echo "$end - $start" | bc)" "$sets"
    check "$ok" "terraform: $PARALLEL parallel cold inits wrote the same lock file"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by cache, kind and result:"; summarise <<<"$lines"
    # The terraform cache's objects; the git cache keys refs by protocol version too, so one of
    # its paths may be two objects.
    misses=$(jq -r 'select(.cache == "terraform" and .result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    echo "  objects fetched upstream $fetched, upstream requests $((after - before)), $(( ($(upstream_bytes) - bytes) / 1000000 )) MB"
    [ "$misses" = 0 ]
    check $? "terraform: $PARALLEL parallel cold inits fetched each object upstream once"
    on_client "$DIR" "$PARALLEL" <<'EOF'
for i in $(seq 1 "$2"); do
  if [ -d "$HOME/$1/parallel-$i" ]; then rm -r -- "$HOME/$1/parallel-$i"; fi
  rm -f -- "$HOME/$1/parallel-$i.txt" "$HOME/$1/parallel-$i.err" "$HOME/$1/parallel-$i.lock.hcl"
done
EOF
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "terraform: $E2E_UNIT stopped and uninstalled"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
