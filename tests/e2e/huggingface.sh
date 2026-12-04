#!/usr/bin/env bash
# The Hugging Face Hub cache with the real client, huggingface_hub (its `hf` CLI and Python
# API): `hf download` of public models through the cache, compared with the same downloads
# straight from the Hub; files at a branch; the Hub's errors; parallel cold downloads. Its own
# unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_HF_UNIT with its own user, configuration (one
#             `huggingface` cache at /hf, metadata fresh for E2E_HF_METADATA_TTL) and data
#             directory; plain HTTP on E2E_HF_PORT; starts it on an empty store.
#   client    installs huggingface_hub E2E_HF_VERSION in a virtualenv on the client.
#   direct    `hf download` of each model of E2E_HF_MODELS (with its include patterns) straight
#             from the Hub over plain HTTP (HF_HUB_DISABLE_XET): the files, their SHA-256 and the names huggingface_hub keeps them by
#             (the commit's snapshot directory, each blob named by the file's ETag) that every
#             download through the cache must match.
#   fresh     restarts the unit on an empty store.
#   cold      the same downloads through the cache (HF_ENDPOINT), with HTTPS_PROXY at a closed
#   warm      port so the client reaches nothing but the cache (no Xet storage either): the
#             same files, bytes, commit and ETags as direct. warm asks nothing upstream.
#   branch    hf_hub_download of each model's files at `main` in a fresh home: the commit's
#             copies, nothing fetched upstream but the revision's document.
#   errors    a missing file, a missing revision and a missing repository raise
#             huggingface_hub's own exceptions, as they do against the Hub.
#   parallel  on an empty store, E2E_HF_PARALLEL homes download the first model at once: each
#             file fetched upstream once.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server, python3 with venv on the client. Usage: huggingface.sh <step>...
# A missing repository is a RepositoryNotFoundError from the Hub, and through a plain-HTTP cache an
# HfHubHTTPError of the same 401 (huggingface_hub reads a 401 as a missing repository only from an
# https:// endpoint).
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_HF_UNIT:-cachedaddy-huggingface}
E2E_ADMIN=${E2E_HF_ADMIN:-127.0.0.1:28155}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_HF_PORT:-18155}
HOST=${E2E_HF_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/hf"
DIR=${E2E_HF_CLIENT_DIR:-e2e-huggingface} # on the client, under its home
VERSION=${E2E_HF_VERSION:-2.5.0}
# Models as <repo>=<include patterns, comma-separated>: a small one (about 90 MB) and one with a
# larger file (about 270 MB, fetched in parts), each without its other frameworks' weights.
MODELS=${E2E_HF_MODELS:-sentence-transformers/all-MiniLM-L6-v2=*.json,*.txt,model.safetensors distilbert/distilbert-base-uncased=*.json,*.txt,model.safetensors}
# Long enough for the warm run to follow the cold one with no revalidation.
METADATA_TTL=${E2E_HF_METADATA_TTL:-10m}
PARALLEL=${E2E_HF_PARALLEL:-16}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests so far
  metrics | metric_sum http_client_request_duration_seconds_count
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

# The access lines since a time, summarised: requests by kind, method and result.
summarise() {
  jq -r '[(if (.path | startswith("/hf/api/")) then "api" else "file" end), .method, .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# Downloads models on the client with `hf download`, through the cache or directly. Arguments:
# the client directory, the run's name, the cache's URL ("" for direct), then the models.
# Prints one line per file: model, commit, path, SHA-256 and the blob name huggingface_hub
# keeps it under (its ETag).
DOWNLOAD='
set -uo pipefail
base=$HOME/$1 run=$2 cache=$3; shift 3
work=$base/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
export HF_HOME=$work/home HF_HUB_DISABLE_TELEMETRY=1 HF_HUB_DISABLE_PROGRESS_BARS=1
if [ -n "$cache" ]; then
  export HF_ENDPOINT=$cache HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
else
  # Straight from the Hub over plain HTTP, as through the cache: with Xet, huggingface_hub keeps
  # a file in LFS under its Xet hash instead of its ETag.
  export HF_HUB_DISABLE_XET=1
fi
fail=0
for model in "$@"; do
  repo=${model%%=*} patterns=${model#*=}
  IFS=, read -r -a patterns <<<"$patterns"
  include=(); for pattern in "${patterns[@]}"; do include+=(--include "$pattern"); done
  if ! "$base/venv/bin/hf" download "$repo" "${include[@]}" >"$work/download.log" 2>&1; then
    echo "$repo FAILED $(tail -3 "$work/download.log" | tr "\n" " ")"; fail=1; continue
  fi
  snapshots=$HF_HOME/hub/models--${repo/\//--}/snapshots
  commit=$(ls "$snapshots")
  (cd "$snapshots/$commit" && find . -type l -o -type f | sort) | while read -r file; do
    path=$snapshots/$commit/${file#./}
    printf "%s %s %s %s %s\n" "$repo" "$commit" "${file#./}" \
      "$(sha256sum "$path" | cut -d" " -f1)" "$(basename "$(readlink -f "$path")")"
  done
done
exit "$fail"
'

# Compares a run's lines with the direct run's: the same files, commit, bytes and blob names.
compare() { # run-output direct-output
  if diff "$2" "$1" >/dev/null; then
    awk '{ files[$1]++; commit[$1] = $2 } END { for (m in files) printf "  %s at %s: %d files, SHA-256 and ETags equal to direct\n", m, commit[m], files[m] }' "$1"
  else
    diff "$2" "$1" | sed 's/^/  /'; return 1
  fi
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$METADATA_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 ttl=$6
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
name = "hf"
type = "huggingface"
hosts = ["$host"]
path_prefix = "/hf"
metadata_ttl = "$ttl"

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
Description=cachedaddy Hugging Face Hub end-to-end cache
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
    check $? "huggingface: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$VERSION" <<'EOF'
set -eu
base=$HOME/$1 version=$2
mkdir -p "$base"
[ -x "$base/venv/bin/python" ] || python3 -m venv "$base/venv"
"$base/venv/bin/pip" install -q "huggingface_hub==$version"
echo "  $("$base/venv/bin/python" -c 'import huggingface_hub, hf_xet; print("huggingface_hub", huggingface_hub.__version__, "with hf_xet", hf_xet.__version__)' 2>/dev/null ||
  "$base/venv/bin/python" -c 'import huggingface_hub; print("huggingface_hub", huggingface_hub.__version__)')"
EOF
    check $? "huggingface: huggingface_hub $VERSION on the client"
    ;;

  direct)
    # shellcheck disable=SC2086
    printf '%s' "$DOWNLOAD" | on_client "$DIR" direct "" $MODELS >"$E2E_OUT/huggingface-direct.txt"
    ok=$?
    awk '{ printf "  %s %s %s %s\n", $1, $3, substr($4, 1, 16), $5 }' "$E2E_OUT/huggingface-direct.txt"
    check "$ok" "huggingface: direct downloads of $(for m in $MODELS; do printf '%s ' "${m%%=*}"; done)"
    ;;

  fresh)
    fresh_store
    check $? "huggingface: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches)
    since=$(server_now)
    start=$(date +%s.%N)
    # shellcheck disable=SC2086
    printf '%s' "$DOWNLOAD" | on_client "$DIR" "$step" "$BASE" $MODELS >"$E2E_OUT/huggingface-$step.txt"
    ok=$?
    end=$(date +%s.%N)
    compare "$E2E_OUT/huggingface-$step.txt" "$E2E_OUT/huggingface-direct.txt" || ok=1
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    printf '  %.1f s, upstream requests %s; requests by kind, method and result:\n' "$(echo "$end - $start" | bc)" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "huggingface: $step downloads through the cache equal the direct downloads"
    if [ "$step" = warm ]; then
      # The hf CLI also asks for /api/agent-harnesses, a registry it does without: 404.
      misses=$(jq -r 'select(.result != "hit" and .result != "not_allowed") | .result' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "huggingface: warm asked nothing upstream (upstream requests $((after - before)))"
    fi
    ;;

  branch)
    before=$(upstream_fetches)
    since=$(server_now)
    # shellcheck disable=SC2086
    on_client "$DIR" "$BASE" $MODELS <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2; shift 2
work=$base/branch
if [ -d "$work" ]; then rm -r -- "$work"; fi
export HF_HOME=$work HF_ENDPOINT=$cache HF_HUB_DISABLE_PROGRESS_BARS=1 \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
repos=()
for model in "$@"; do repos+=("${model%%=*}"); done
"$base/venv/bin/python" - "$base/direct/home" "${repos[@]}" <<'PY'
import hashlib, os, sys
from huggingface_hub import hf_hub_download
direct, repos = sys.argv[1], sys.argv[2:]
fail = 0
for repo in repos:
    for name in ("config.json", "model.safetensors"):
        path = hf_hub_download(repo, name, revision="main")
        commit = path.split("/snapshots/")[1].split("/")[0]
        mine = hashlib.sha256(open(path, "rb").read()).hexdigest()
        theirs = os.path.join(direct, "hub", "models--" + repo.replace("/", "--"), "snapshots", commit, name)
        same = os.path.exists(theirs) and hashlib.sha256(open(theirs, "rb").read()).hexdigest() == mine
        print(f"  {repo} main -> {commit[:12]} {name}: sha256 {mine[:16]}, equal to direct: {same}")
        fail |= not same
sys.exit(fail)
PY
EOF
    ok=$?
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  upstream requests $((after - before)); requests by kind, method and result:"
    summarise <<<"$lines"
    check "$ok" "huggingface: files at main through the cache are the commit's"
    files=$(jq -r 'select(.path | startswith("/hf/api/") | not) | select(.result != "hit") | .result' <<<"$lines" | wc -l)
    [ "$files" = 0 ]
    check $? "huggingface: files at main served from the commit's copies (no file fetched)"
    ;;

  errors)
    on_client "$DIR" "$BASE" "${MODELS%%=*}" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 repo=$3
work=$base/errors
if [ -d "$work" ]; then rm -r -- "$work"; fi
"$base/venv/bin/python" - "$work" "$cache" "$repo" <<'PY'
import os, sys
work, cache, repo = sys.argv[1:]
from huggingface_hub import hf_hub_download
from huggingface_hub.errors import RemoteEntryNotFoundError, RevisionNotFoundError, RepositoryNotFoundError, HfHubHTTPError
cases = [
    ("a missing file", dict(repo_id=repo, filename="no-such-file.json"), RemoteEntryNotFoundError),
    ("a missing revision", dict(repo_id=repo, filename="config.json", revision="no-such-branch"), RevisionNotFoundError),
    ("a missing repository", dict(repo_id="example-org-nobody/no-such-model", filename="config.json"), (RepositoryNotFoundError, HfHubHTTPError)),
]
fail = 0
for name, kwargs, expected in cases:
    seen = {}
    for where, endpoint in (("hub", "https://huggingface.co"), ("cache", cache)):
        try:
            hf_hub_download(cache_dir=os.path.join(work, where), endpoint=endpoint, **kwargs)
            seen[where] = None
        except Exception as e:
            seen[where] = e
    ok = all(isinstance(seen[where], expected) for where in seen)
    print(f"  {name}: hub raises {type(seen['hub']).__name__}, cache raises {type(seen['cache']).__name__}")
    fail |= not ok
sys.exit(fail)
PY
EOF
    check $? "huggingface: the Hub's errors reach the client as the same exceptions"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE" "${MODELS%% *}" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 cache=$3 model=$4
repo=${model%%=*} patterns=${model#*=}
IFS=, read -r -a patterns <<<"$patterns"
include=(); for pattern in "${patterns[@]}"; do include+=(--include "$pattern"); done
mkdir -p "$base/parallel"; cd "$base/parallel"
export HF_ENDPOINT=$cache HF_HUB_DISABLE_PROGRESS_BARS=1 HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
one() {
  local home=$PWD/h$1
  if [ -d "$home" ]; then rm -r -- "$home"; fi
  HF_HOME=$home "$base/venv/bin/hf" download "$repo" "${include[@]}" >/dev/null || return 1
  (cd "$home/hub" && find . -type f -path "*/blobs/*" -exec sha256sum {} + | sort | sha256sum | cut -c1-16)
}
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do one "$i" >"r$i.txt" 2>"r$i.log" & pids+=($!); done
fail=0 i=0 failed=()
for pid in "${pids[@]}"; do i=$((i + 1)); wait "$pid" || { fail=1; failed+=("$i"); }; done
end=$(date +%s.%N)
printf '  %s parallel cold homes, each downloading %s: %.1f s\n' "$n" "$repo" "$(echo "$end - $start" | bc)"
sums=$(cat r*.txt | sort | uniq -c)
echo "  file sets: $sums"
[ "$(wc -l <<<"$sums")" = 1 ] || fail=1
# The hf CLI writes hints to standard error: a home's log is shown only when it failed.
for i in "${failed[@]}"; do echo "  home $i:"; tail -3 "r$i.log"; done
for i in $(seq 1 "$n"); do
  if [ -d "h$i" ]; then rm -r -- "h$i"; fi
  rm -f -- "r$i.txt" "r$i.log"
done
exit "$fail"
EOF
    check $? "huggingface: $PARALLEL parallel cold homes downloaded the same files"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by kind, method and result:"; summarise <<<"$lines"
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -c | sed 's/^ */    /')
    twice=$(awk '$1 > 1' <<<"$fetched" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  objects $distinct, upstream requests $((after - before)); fetched (misses by path):"
    echo "$fetched"
    [ "$twice" = 0 ] && [ -n "$fetched" ]
    check $? "huggingface: $PARALLEL parallel cold homes fetched each object upstream once"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "huggingface: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -eu
if [ -d "$HOME/$1" ]; then rm -r -- "$HOME/$1"; fi
echo "  deleted ~/$1 on the client"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
