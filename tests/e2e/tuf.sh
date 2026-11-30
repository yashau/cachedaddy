#!/usr/bin/env bash
# The TUF repository cache with real Sigstore clients: cosign (sigstore-go's TUF client, go-tuf)
# and sigstore-python (python-tuf) initialise and refresh their trust root from Sigstore's
# public-good repository through the cache, then verify cosign's own release binary against its
# Sigstore bundle. Its own unit on the server (so it runs beside the other e2e caches).
#   setup     installs the binary as unit E2E_TUF_UNIT with its own user, configuration (one
#             cache, `tuf` at /tuf, every default: tuf-repo-cdn.sigstore.dev) and data
#             directory; plain HTTP on E2E_TUF_PORT; starts it on an empty store.
#   client    pins cosign and sigstore-python with mise in a client directory, and fetches the
#             release bundle of that cosign and an old root of the repository (sigstore-python's
#             trust anchor here, so it walks the root versions after it through the cache).
#   direct    `cosign initialize` and `cosign verify-blob` straight from the repository: the
#             metadata every cached run must equal.
#   fresh     restarts the unit on an empty store.
#   cold      `cosign initialize --mirror <cache>` and `cosign verify-blob` with a new TUF
#   warm      cache, HTTPS_PROXY at a closed port so cosign can reach nothing but the cache: the
#             same metadata and trusted root as the direct run; warm, run within the cache's
#             one-minute TTL, fetches nothing upstream, and neither does a second verify with
#             the cold run's TUF cache.
#   refresh   after the TTL and the negative TTL have passed, a verify with the cold run's TUF
#             cache: upstream sees only the timestamp's revalidation and the next root's probe.
#   parallel  on an empty store, E2E_TUF_PARALLEL cosign initialisations and verifies at once,
#             each with its own TUF cache: one upstream fetch per object.
#   python    `sigstore trust-instance` from an old root and `sigstore verify identity`
#             through the cache (sigstore-python, python-tuf), cold for what cosign did not ask.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; mise and pipx on the client. Usage: tuf.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_TUF_UNIT:-cachedaddy-tuf}
E2E_ADMIN=${E2E_TUF_ADMIN:-127.0.0.1:28110}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_TUF_PORT:-18110}
HOST=${E2E_TUF_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_TUF_CLIENT_DIR:-e2e-tuf} # on the client, under its home
UPSTREAM=${E2E_TUF_UPSTREAM:-https://tuf-repo-cdn.sigstore.dev}
COSIGN=${E2E_TUF_COSIGN:-3.1.4}
SIGSTORE_PY=${E2E_TUF_SIGSTORE_PY:-4.5.1}
PARALLEL=${E2E_TUF_PARALLEL:-16}
# The root sigstore-python starts from: Sigstore's first that python-tuf takes. Roots 1 to 3
# write `expires` with fractions or an offset, which it does not parse (the specification's form
# is `YYYY-MM-DDThh:mm:ssZ`), and root 4's own signatures do not verify under it (0 of 3).
PY_ROOT=${E2E_TUF_PY_ROOT:-5}
# How long to wait for the cache's metadata_ttl and negative_ttl (1m each) to pass.
TTL_WAIT=${E2E_TUF_TTL_WAIT:-70}
# The identity cosign's release binaries are signed with (keyless, Google's OIDC).
IDENTITY=keyless@projectsigstore.iam.gserviceaccount.com
ISSUER=https://accounts.google.com
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of the tuf cache so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="tuf"'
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

# The access lines of the tuf cache since a time, summarised: each path's result (`200 miss
# /timestamp.json`), the hash of a target shortened.
summary() {
  jq -r 'select(.cache == "tuf") | "\(.status) \(.result) \(.path | sub("/[0-9a-f]{64}\\."; "/<sha256>."))"' |
    sort | uniq -c | sed 's/^ */    /'
}

# Runs cosign on the client with a TUF cache of its own (`TUF_ROOT`) and HTTPS_PROXY at a closed
# port: initialise from a mirror (`-` for the default) and verify the binary against its bundle.
COSIGN_RUN='run_cosign() {
  local tuf=$1 mirror=$2
  if [ -d "$tuf" ]; then rm -r -- "$tuf"; fi
  local bin; bin=$(mise which cosign)
  if [ "$mirror" = - ]; then
    TUF_ROOT=$tuf mise exec -- cosign initialize >"$tuf.init.log" 2>&1 || { cat "$tuf.init.log"; return 1; }
  else
    TUF_ROOT=$tuf HTTPS_PROXY=http://127.0.0.1:9 mise exec -- cosign initialize --mirror "$mirror" >"$tuf.init.log" 2>&1 ||
      { cat "$tuf.init.log"; return 1; }
  fi
  verify_cosign "$tuf" "$mirror"
}
# Through the cache (any mirror but `-`), HTTPS_PROXY at a closed port: nothing else is reachable.
verify_cosign() {
  local tuf=$1 mirror=$2 bin proxy=http://127.0.0.1:9; bin=$(mise which cosign)
  if [ "$mirror" = - ]; then proxy=; fi
  TUF_ROOT=$tuf HTTPS_PROXY=$proxy mise exec -- cosign verify-blob \
    --bundle "$base/cosign.sigstore.json" --certificate-identity "$identity" \
    --certificate-oidc-issuer "$issuer" "$bin" >"$tuf.verify.log" 2>&1 || { cat "$tuf.verify.log"; return 1; }
}
# The metadata and targets a TUF cache holds, with their SHA-256: the files in its repository
# directory, not the client'"'"'s own notes beside it (remote.json, the last refresh'"'"'s time).
holdings() {
  (cd "$1" && find . -mindepth 2 -type f \( -name "*.json" -o -name "*.pem" -o -name "*.pub" \) ! -name remote.json \
    ! -name "*.log" -printf "%P\n" | sed "s|^[^/]*/||" | sort | while read -r f; do
      printf "%s %s\n" "$(sha256sum "$(find . -path "*/$f" | head -1)" | cut -c1-16)" "$f"; done)
}'

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 upstream=$6
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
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

[[cache]]
name = "tuf"
type = "tuf"
hosts = ["$host"]
path_prefix = "/tuf"
upstream = "$upstream"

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
Description=cachedaddy TUF end-to-end cache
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
    fresh_store
    check $? "tuf: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$COSIGN" "$SIGSTORE_PY" "$UPSTREAM" "$PY_ROOT" <<'EOF'
set -euo pipefail
base=$HOME/$1 cosign=$2 sigstore_py=$3 upstream=$4 py_root=$5
mkdir -p "$base"
cd "$base"
printf '[tools]\n"aqua:sigstore/cosign" = "%s"\n"pipx:sigstore" = "%s"\n' "$cosign" "$sigstore_py" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- cosign version 2>&1 | grep -E '^GitVersion'
mise exec -- sigstore --version
# The Sigstore bundle of this cosign release, signed keyless, and sigstore-python's first root.
curl -fsSL -o cosign.sigstore.json \
  "https://github.com/sigstore/cosign/releases/download/v$cosign/cosign-linux-amd64.sigstore.json"
curl -fsSL -o bootstrap.root.json "$upstream/$py_root.root.json"
echo "  bundle and $py_root.root.json fetched"
EOF
    check $? "tuf: cosign $COSIGN and sigstore-python $SIGSTORE_PY pinned"
    ;;

  direct)
    on_client "$DIR" "$IDENTITY" "$ISSUER" "$COSIGN_RUN" <<'EOF'
set -euo pipefail
base=$HOME/$1 identity=$2 issuer=$3
eval "$4"
cd "$base"
start=$(date +%s.%N)
run_cosign "$base/tuf-direct" -
end=$(date +%s.%N)
printf '  direct: initialise and verify %.1f s\n' "$(echo "$end - $start" | bc)"
holdings "$base/tuf-direct" | tee "$base/direct.holdings" | sed 's/^/    /'
EOF
    check $? "tuf: cosign initialised and verified directly against the repository"
    ;;

  fresh)
    fresh_store
    check $? "tuf: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    run=$step
    before=$(upstream_fetches)
    since=$(server_now)
    on_client "$DIR" "$run" "$BASE/tuf" "$IDENTITY" "$ISSUER" "$COSIGN_RUN" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 mirror=$3 identity=$4 issuer=$5
eval "$6"
cd "$base"
start=$(date +%s.%N)
run_cosign "$base/tuf-$run" "$mirror"
mid=$(date +%s.%N)
# A second command with the same TUF cache refreshes it, as every cosign verify does.
verify_cosign "$base/tuf-$run" "$mirror"
end=$(date +%s.%N)
printf '  %s: initialise and verify %.1f s, verify again %.1f s\n' "$run" \
  "$(echo "$mid - $start" | bc)" "$(echo "$end - $mid" | bc)"
holdings "$base/tuf-$run" >"$base/$run.holdings"
if diff -q "$base/direct.holdings" "$base/$run.holdings" >/dev/null; then
  echo "  metadata and targets equal the direct run's ($(wc -l <"$base/$run.holdings") files)"
else
  echo "  differs from the direct run (a new timestamp may have been published since):"
  diff "$base/direct.holdings" "$base/$run.holdings" | sed 's/^/    /'
  # Only timestamp.json may differ between runs minutes apart.
  diff <(grep -v ' timestamp.json$' "$base/direct.holdings") <(grep -v ' timestamp.json$' "$base/$run.holdings") >/dev/null
fi
EOF
    ok=$?
    after=$(upstream_fetches)
    echo "  upstream $((after - before)); by path and result:"
    access_since "$since" | summary
    check "$ok" "tuf: cosign initialised and verified through the cache only, $run, metadata equal to the direct run's"
    if [ "$run" = warm ]; then
      [ "$((after - before))" = 0 ]
      check $? "tuf: the warm initialisation and refresh fetched nothing upstream ($((after - before)))"
    fi
    ;;

  refresh)
    echo "  waiting ${TTL_WAIT}s for the timestamp's TTL and the next root's negative TTL"
    sleep "$TTL_WAIT"
    before=$(upstream_fetches)
    since=$(server_now)
    on_client "$DIR" "$IDENTITY" "$ISSUER" "$COSIGN_RUN" "$BASE/tuf" <<'EOF'
set -euo pipefail
base=$HOME/$1 identity=$2 issuer=$3 mirror=$5
eval "$4"
cd "$base"
start=$(date +%s.%N)
verify_cosign "$base/tuf-cold" "$mirror"
end=$(date +%s.%N)
printf '  refresh past the TTL: verify %.1f s\n' "$(echo "$end - $start" | bc)"
EOF
    ok=$?
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "tuf")')
    echo "  upstream $((after - before)); by path and result:"
    summary <<<"$lines"
    check "$ok" "tuf: cosign refreshed and verified past the TTL"
    # What may go upstream: the timestamp (revalidated, or a new one) and the next root's probe;
    # a new timestamp brings its snapshot and targets, never anything already held.
    unexpected=$(jq -r 'select(.result != "hit" and .result != "negative" and
      (.path | test("/timestamp\\.json$|/[0-9]+\\.root\\.json$|/[0-9]+\\.(snapshot|targets)\\.json$") | not)) | .path' <<<"$lines")
    [ -z "$unexpected" ] && [ "$((after - before))" -le 4 ]
    check $? "tuf: the refresh past the TTL fetched only what freshness requires (upstream $((after - before)))"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE/tuf" "$IDENTITY" "$ISSUER" "$COSIGN_RUN" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 mirror=$3 identity=$4 issuer=$5
eval "$6"
cd "$base"
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  run_cosign "$base/tuf-par-$i" "$mirror" >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold cosign initialise and verify: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  if [ -s "$base/par-$i.log" ]; then echo "  run $i:"; tail -5 "$base/par-$i.log"; fail=1; fi
  holdings "$base/tuf-par-$i" >"$base/par-$i.holdings"
  diff <(grep -v ' timestamp.json$' "$base/direct.holdings") <(grep -v ' timestamp.json$' "$base/par-$i.holdings") >/dev/null ||
    { echo "  run $i: metadata differ from the direct run's"; fail=1; }
  rm -f -- "$base/par-$i.log" "$base/par-$i.holdings"
  rm -r -- "$base/tuf-par-$i"
done
exit "$fail"
EOF
    ok=$?
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "tuf")')
    requests=$(wc -l <<<"$lines")
    objects=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  requests $requests for $objects distinct paths, upstream $((after - before)); by path and result:"
    summary <<<"$lines"
    check "$ok" "tuf: $PARALLEL parallel cold cosign initialisations verified, metadata equal to the direct run's"
    [ "$((after - before))" -le "$objects" ]
    check $? "tuf: $PARALLEL parallel cold initialisations made at most one upstream fetch per path ($((after - before)) for $objects)"
    ;;

  python)
    before=$(upstream_fetches)
    since=$(server_now)
    on_client "$DIR" "$BASE/tuf" "$IDENTITY" "$ISSUER" <<'EOF'
set -euo pipefail
base=$HOME/$1 mirror=$2 identity=$3 issuer=$4
cd "$base"
home=$base/py
if [ -d "$home" ]; then rm -r -- "$home"; fi
# Resolved before XDG_DATA_HOME moves, which is where mise keeps its installs too.
sigstore=$(mise which sigstore) cosign=$(mise which cosign)
# sigstore-python keeps its TUF metadata under XDG_DATA_HOME and its targets under XDG_CACHE_HOME.
export XDG_DATA_HOME=$home/data XDG_CACHE_HOME=$home/cache HTTPS_PROXY=http://127.0.0.1:9
start=$(date +%s.%N)
"$sigstore" --instance "$mirror" trust-instance "$base/bootstrap.root.json"
mid=$(date +%s.%N)
"$sigstore" --instance "$mirror" verify identity --bundle "$base/cosign.sigstore.json" \
  --cert-identity "$identity" --cert-oidc-issuer "$issuer" "$cosign"
end=$(date +%s.%N)
printf '  sigstore-python: trust-instance %.1f s, verify %.1f s\n' \
  "$(echo "$mid - $start" | bc)" "$(echo "$end - $mid" | bc)"
roots=$(find "$home" -name '*.root.json' | wc -l)
echo "  root versions walked and kept: $roots"
trusted=$(find "$home" -name 'trusted_root.json' | head -1)
direct=$(find "$base/tuf-direct" -name 'trusted_root.json' | head -1)
cmp -s "$trusted" "$direct" && echo "  trusted_root.json equals cosign's direct one" ||
  { echo "  trusted_root.json differs from cosign's direct one"; exit 1; }
EOF
    ok=$?
    after=$(upstream_fetches)
    echo "  upstream $((after - before)); by path and result:"
    access_since "$since" | summary
    check "$ok" "tuf: sigstore-python trusted the cache from root $PY_ROOT and verified through it"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
EOF
    check $? "tuf: $E2E_UNIT stopped, disabled and its data deleted"
    uninstall_unit "$E2E_UNIT"
    check $? "tuf: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
