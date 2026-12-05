#!/usr/bin/env bash
# Git LFS through the git cache with the real git and git-lfs clients: clones of public
# repositories whose large files are in LFS, from GitHub and from Hugging Face, through the cache
# (`url.<cache>.insteadOf` alone: git-lfs derives its server from the rewritten remote URL),
# compared file by file with direct clones; parallel cold clones. Its own unit on the server, so
# it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_LFS_UNIT with its own user, configuration (caches
#             `github` at /github and `hf` at /hf, refs fresh for 30 minutes so warm runs ask
#             nothing upstream, every LFS default) and data directory; plain HTTP on
#             E2E_LFS_PORT; starts it on an empty store.
#   endpoint  `git lfs env` in a clone with the cache's insteadOf: the LFS endpoint is the cache.
#   direct    clones each repository straight from its server: the time, HEAD, every file's
#             SHA-256 and the LFS objects every cached clone must match.
#   fresh     restarts the unit on an empty store.
#   cold      clones each repository through the cache, HTTPS_PROXY at a closed port so neither
#   warm      git nor git-lfs reaches anything but the cache: the same files as the direct clone,
#             every LFS file downloaded (no pointer left), `git lfs fsck` clean. warm asks
#             nothing upstream.
#   parallel  on an empty store, E2E_LFS_PARALLEL cold clones of E2E_LFS_PARALLEL_REPO at once:
#             the same files each; each LFS object fetched upstream once.
#   extras    a clone without LFS files (GIT_LFS_SKIP_SMUDGE), then `git lfs pull` of one path and
#             of the rest; `git lfs push` refused with the cache's message.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; git and git-lfs on the client. Usage: lfs.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_LFS_UNIT:-cachedaddy-lfs}
E2E_ADMIN=${E2E_LFS_ADMIN:-127.0.0.1:28268}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_LFS_PORT:-18268}
HOST=${E2E_LFS_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_LFS_CLIENT_DIR:-e2e-lfs} # on the client, under its home
# Repositories as <cache>:<path>: `github` for github.com, `hf` for huggingface.co.
REPOS=${E2E_LFS_REPOS:-github:jimthoburn/github-lfs-example hf:hf-internal-testing/tiny-random-bert}
PARALLEL=${E2E_LFS_PARALLEL:-16}
PARALLEL_REPO=${E2E_LFS_PARALLEL_REPO:-hf:hf-internal-testing/tiny-random-bert}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of every cache so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="(github|hf)"'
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
  jq -r '[.cache, (if (.path | endswith("/info/refs")) then "info/refs"
       elif (.path | endswith("/info/lfs/objects/batch")) then "lfs-batch"
       elif (.path | contains("/info/lfs/objects/")) then "lfs-object"
       else "upload-pack" end), .result] | join(" ")' | sort | uniq -c | sed 's/^ */    /'
}

# Clones on the client, through the cache or directly. Arguments: the client directory, the
# run's name, the cache's URL ("" for direct), then the repositories. Prints one line per
# repository: name, seconds, HEAD, digest of every file's SHA-256, LFS files, LFS files still
# pointers, `git lfs fsck`.
CLONE='
set -uo pipefail
base=$HOME/$1 run=$2 cache=$3; shift 3
mkdir -p "$base/$run"
cd "$base/$run"
if [ -n "$cache" ]; then
  export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/ \
    GIT_CONFIG_KEY_1="url.$cache/hf/.insteadOf" GIT_CONFIG_VALUE_1=https://huggingface.co/ \
    HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
fi
export GIT_TERMINAL_PROMPT=0
fail=0
for spec in "$@"; do
  server=${spec%%:*} repo=${spec#*:}
  case $server in github) origin=https://github.com ;; hf) origin=https://huggingface.co ;; esac
  dir=$(echo "$repo" | tr / _)
  if [ -d "$dir" ]; then rm -r -- "$dir"; fi
  start=$(date +%s.%N)
  if ! git clone -q "$origin/$repo" "$dir" 2>"$dir.err"; then
    echo "$spec FAILED $(tr "\n" " " <"$dir.err")"; fail=1; continue
  fi
  end=$(date +%s.%N)
  head=$(git -C "$dir" rev-parse HEAD)
  files=$(cd "$dir" && git ls-files -z | xargs -0 sha256sum | sha256sum | cut -c1-16)
  lfs=$(git -C "$dir" lfs ls-files | wc -l)
  pointers=$(git -C "$dir" lfs ls-files | awk "\$2 == \"-\"" | wc -l)
  if git -C "$dir" lfs fsck >/dev/null 2>"$dir.fsck"; then fsck=ok; else fsck=FAILED; fail=1; fi
  printf "%s %.2f %s %s %s %s %s %s\n" "$spec" "$(echo "$end - $start" | bc)" "$head" "$files" "$lfs" "$pointers" "$fsck" "$(du -sm "$dir" | cut -f1)MB"
  rm -r -- "$dir"; rm -f -- "$dir.err" "$dir.fsck"
done
exit "$fail"
'

# Compares a run's lines with the direct run's: the same HEAD, files and LFS objects, no pointer.
compare() { # run-output direct-output
  local fail=0 spec seconds head files lfs pointers fsck size
  while read -r spec seconds head files lfs pointers fsck size; do
    want=$(awk -v r="$spec" '$1 == r { print $3, $4, $5 }' "$2")
    if [ "$head $files $lfs" = "$want" ] && [ "$pointers" = 0 ] && [ "$fsck" = ok ]; then
      echo "  $spec: ${seconds}s, $size, HEAD $head, $lfs LFS files, every file equal to direct, lfs fsck ok"
    else
      echo "  $spec: ${seconds}s, HEAD $head files $files lfs $lfs pointers $pointers fsck $fsck; direct: $want"; fail=1
    fi
  done <"$1"
  return "$fail"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5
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
name = "github"
type = "git"
hosts = ["$host"]
path_prefix = "/github"
refs_ttl = "30m"
max_request_body = "8MiB"
fetch = { response_timeout = "120s" }

[[cache]]
name = "hf"
type = "git"
hosts = ["$host"]
path_prefix = "/hf"
upstream = "https://huggingface.co"
refs_ttl = "30m"
max_request_body = "8MiB"
fetch = { response_timeout = "120s" }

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
Description=cachedaddy Git LFS end-to-end cache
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
    check $? "lfs: $E2E_UNIT serves on $BASE"
    ;;

  endpoint)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
mkdir -p "$base/endpoint"; cd "$base/endpoint"
if [ -d repo ]; then rm -r -- repo; fi
git init -q repo
git -C repo remote add origin https://github.com/o/r
got=$(git -C repo -c url."$cache/github/".insteadOf=https://github.com/ lfs env 2>/dev/null | sed -n "s/^Endpoint=//p")
echo "  remote https://github.com/o/r with insteadOf: LFS endpoint $got"
rm -r -- repo
case $got in "$cache/github/o/r.git/info/lfs "*) ;; *) exit 1 ;; esac
EOF
    check $? "lfs: git-lfs takes its endpoint from the insteadOf-rewritten remote"
    ;;

  direct)
    # shellcheck disable=SC2086
    printf '%s' "$CLONE" | on_client "$DIR" direct "" $REPOS >"$E2E_OUT/lfs-direct.txt"
    ok=$?
    sed 's/^/  /' "$E2E_OUT/lfs-direct.txt"
    check "$ok" "lfs: direct clones of $REPOS"
    ;;

  fresh)
    fresh_store
    check $? "lfs: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches)
    since=$(server_now)
    # shellcheck disable=SC2086
    printf '%s' "$CLONE" | on_client "$DIR" "$step" "$BASE" $REPOS >"$E2E_OUT/lfs-$step.txt"
    ok=$?
    compare "$E2E_OUT/lfs-$step.txt" "$E2E_OUT/lfs-direct.txt" || ok=1
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  upstream requests $((after - before)); requests by cache, kind and result:"
    summarise <<<"$lines"
    check "$ok" "lfs: $step clones through the cache equal the direct clones, every LFS file downloaded"
    if [ "$step" = warm ]; then
      misses=$(jq -r 'select(.result != "hit") | .result' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "lfs: the warm run asked nothing upstream (upstream requests $((after - before)))"
    fi
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE" "$PARALLEL_REPO" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 cache=$3 spec=$4
server=${spec%%:*} repo=${spec#*:}
case $server in github) origin=https://github.com ;; hf) origin=https://huggingface.co ;; esac
mkdir -p "$base/parallel"; cd "$base/parallel"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$cache/$server/.insteadOf" GIT_CONFIG_VALUE_0="$origin/" \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 GIT_TERMINAL_PROMPT=0
for i in $(seq 1 "$n"); do if [ -d "c$i" ]; then rm -r -- "c$i"; fi; done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do git clone -q "$origin/$repo" "c$i" >"c$i.log" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold clones of %s: %.1f s\n' "$n" "$spec" "$(echo "$end - $start" | bc)"
digests=$(for i in $(seq 1 "$n"); do (cd "c$i" 2>/dev/null && git ls-files -z | xargs -0 sha256sum | sha256sum | cut -c1-16) || echo none; done | sort | uniq -c)
echo "  file digests: $digests"
[ "$(wc -l <<<"$digests")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  [ -s "c$i.log" ] && { echo "  clone $i:"; tail -3 "c$i.log"; fail=1; }
  [ "$(git -C "c$i" lfs ls-files | awk "\$2 == \"-\"" | wc -l)" = 0 ] || { echo "  clone $i: LFS pointers left"; fail=1; }
  rm -r -- "c$i"; rm -f -- "c$i.log"
done
exit "$fail"
EOF
    check $? "lfs: $PARALLEL parallel cold clones of $PARALLEL_REPO, the same files each"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by cache, kind and result:"; summarise <<<"$lines"
    objects=$(jq -r 'select(.path | contains("/info/lfs/objects/") and (endswith("/batch") | not)) | .path | split("/info/lfs/objects/")[1] | split("/")[0]' <<<"$lines" | sort -u | wc -l)
    fetched=$(jq -r 'select((.path | contains("/info/lfs/objects/")) and (.path | endswith("/batch") | not) and .result == "miss")' <<<"$lines" | jq -s length)
    batches=$(jq -r 'select((.path | endswith("/info/lfs/objects/batch")) and .result == "miss")' <<<"$lines" | jq -s length)
    echo "  LFS objects $objects, fetched upstream $fetched; batch answers fetched $batches; upstream requests $((after - before))"
    [ "$fetched" = "$objects" ]
    check $? "lfs: $PARALLEL parallel cold clones fetched each LFS object upstream once ($objects)"
    ;;

  extras)
    on_client "$DIR" "$BASE" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
mkdir -p "$base/extras"; cd "$base/extras"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$cache/hf/.insteadOf" GIT_CONFIG_VALUE_0=https://huggingface.co/ \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 GIT_TERMINAL_PROMPT=0
if [ -d repo ]; then rm -r -- repo; fi
# A clone without the LFS files, then `git lfs pull` of one path: a batch of one object.
GIT_LFS_SKIP_SMUDGE=1 git clone -q https://huggingface.co/hf-internal-testing/tiny-random-bert repo
[ "$(git -C repo lfs ls-files | awk "\$2 == \"-\"" | wc -l)" = 3 ]
git -C repo lfs pull --include="onnx/*"
left=$(git -C repo lfs ls-files | awk "\$2 == \"-\"" | wc -l)
echo "  skip-smudge clone, then git lfs pull --include=onnx/*: $left of 3 LFS files still pointers"
[ "$left" = 2 ]
git -C repo lfs pull
[ "$(git -C repo lfs ls-files | awk "\$2 == \"-\"" | wc -l)" = 0 ]
git -C repo lfs fsck >/dev/null
echo "  git lfs pull of the rest: every LFS file downloaded, lfs fsck ok"
# An upload is refused with the cache's message.
oid=$(git -C repo lfs ls-files -l | awk "NR == 1 { print \$1 }")
if out=$(git -C repo lfs push origin --object-id "$oid" 2>&1); then echo "  push succeeded: $out"; exit 1; fi
echo "  git lfs push: $(echo "$out" | grep -m1 -i "downloads only")"
echo "$out" | grep -qi "downloads only"
rm -r -- repo
EOF
    check $? "lfs: git lfs pull after a skip-smudge clone works, git lfs push is refused"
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
    check $? "lfs: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
