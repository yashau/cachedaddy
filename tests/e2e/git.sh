#!/usr/bin/env bash
# The git smart-HTTP cache with the real git client: clones of public repositories of three
# sizes through the cache (`url.<cache>.insteadOf`), over protocol v2 and v0, full, shallow and
# partial, compared with direct clones; parallel cold clones; and, against a git server of its
# own on the client (git's http-backend behind a small Python CGI server), a fetch after the
# upstream moved and a want answered `not our ref` until it is pushed. Its own unit on the
# server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_GIT_UNIT with its own user, configuration (caches
#             `github` at /github, refs fresh for 30 minutes so warm runs ask nothing upstream,
#             a larger request body and response timeout; `gitlab` at /gitlab; `origin` at /origin in front of the client's own
#             server, refs fresh for E2E_GIT_ORIGIN_REFS_TTL and packs for
#             E2E_GIT_ORIGIN_PACK_TTL) and data directory; plain HTTP on E2E_GIT_PORT; starts it
#             on an empty store.
#   origin    starts the client's own git server on E2E_GIT_ORIGIN_PORT, serving one bare
#             repository it creates (a few commits).
#   direct    clones each of E2E_GIT_REPOS straight from its server: the time, and the HEAD and
#             refs every cached clone must match.
#   fresh     restarts the unit on an empty store.
#   cold      clones each repository through the cache (protocol v2): time, HEAD and refs equal
#   warm      to the direct clone's, `git fsck --full`; HTTPS_PROXY points at a closed port so
#             git reaches nothing but the cache. warm fetches no pack upstream.
#   v0        the same clones with protocol.version=0, cold then warm, for E2E_GIT_V0_REPOS.
#   shallow   --depth=1, --filter=blob:none (its checkout's fetch of missing blobs included) and
#             actions/checkout's fetch (init, then fetch --depth=1 of one commit), each cold then
#             warm.
#   parallel  on an empty store, E2E_GIT_PARALLEL cold clones of E2E_GIT_PARALLEL_REPO at once:
#             each HEAD and fsck checked, upstream fetches counted per request.
#   renamed   against the client's own server, which answers `old-name.git` with a 301 to
#             repo.git (requests and POSTs): a clone and a fetch of the old name through the cache.
#   moved     against the client's own server: a clone, a commit pushed to the server, a fetch
#             before and after the refs' TTL (the new commit appears after it), the fetch with
#             haves forwarded; a commit asked for before it exists (`not our ref`, cached for the
#             pack TTL), then pushed, then fetched once the TTL has passed.
#   extras    a push refused (405), a repository that does not exist (git: "not found", no
#             credential prompt), GitLab (a group/project.git path), and pushInsteadOf keeping
#             push URLs on the server.
#   stop      stops the client's server, stops the unit and uninstalls it: data, configuration,
#             binary, user.
# Needs sudo on the server; git, mise (lib.sh: the server) and curl on the client.
# Usage: git.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_GIT_UNIT:-cachedaddy-git}
E2E_ADMIN=${E2E_GIT_ADMIN:-127.0.0.1:28109}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_GIT_PORT:-18109}
HOST=${E2E_GIT_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_GIT_CLIENT_DIR:-e2e-git} # on the client, under its home
# The client's own git server, as the server reaches it.
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_GIT_ORIGIN_PORT:-18271}
ORIGIN_REFS_TTL=${E2E_GIT_ORIGIN_REFS_TTL:-5s}
ORIGIN_PACK_TTL=${E2E_GIT_ORIGIN_PACK_TTL:-20s}
# Small, medium and large GitHub repositories (git/git is about 320 MB).
REPOS=${E2E_GIT_REPOS:-octocat/Hello-World BurntSushi/ripgrep git/git}
V0_REPOS=${E2E_GIT_V0_REPOS:-octocat/Hello-World BurntSushi/ripgrep}
SHALLOW_REPO=${E2E_GIT_SHALLOW_REPO:-junegunn/fzf}
PARALLEL=${E2E_GIT_PARALLEL:-16}
PARALLEL_REPO=${E2E_GIT_PARALLEL_REPO:-sharkdp/fd}
GITLAB_REPO=${E2E_GIT_GITLAB_REPO:-gitlab-org/gitlab-test.git}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of one cache so far
  metrics | metric_sum http_client_request_duration_seconds_count "cache=\"$1\""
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

# The access lines of one cache since a time, summarised: requests by kind (refs, ls-refs, pack,
# forwarded) and result.
summarise() {
  jq -r --arg cache "$1" 'select(.cache == $cache) | [
      (if (.path | endswith("/info/refs")) then "info/refs" elif .result == "pass" then "forwarded"
       else "upload-pack" end), .result] | join(" ")' | sort | uniq -c | sed 's/^ */    /'
}

# Clones (or fetches) on the client, through the cache or directly. Arguments: the client
# directory, the run's name, the cache's URL for github.com ("" for direct), extra git options,
# then the repositories. Prints one line per repository: name, seconds, HEAD, refs digest, fsck.
CLONE='
set -uo pipefail
base=$HOME/$1 run=$2 cache=$3 opts=$4; shift 4
mkdir -p "$base/$run"
cd "$base/$run"
if [ -n "$cache" ]; then
  # The cache for github.com and gitlab.com, and nothing else reachable over HTTPS.
  export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/ \
    GIT_CONFIG_KEY_1="url.$cache/gitlab/.insteadOf" GIT_CONFIG_VALUE_1=https://gitlab.com/ \
    HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
fi
export GIT_TERMINAL_PROMPT=0
fail=0
for repo in "$@"; do
  dir=$(echo "$repo" | tr / _)
  if [ -d "$dir" ]; then rm -r -- "$dir"; fi
  start=$(date +%s.%N)
  # shellcheck disable=SC2086
  if ! git $opts clone -q "https://github.com/$repo" "$dir" 2>"$dir.err"; then
    echo "$repo FAILED $(tr "\n" " " <"$dir.err")"; fail=1; continue
  fi
  end=$(date +%s.%N)
  head=$(git -C "$dir" rev-parse HEAD)
  refs=$(git -C "$dir" for-each-ref --format="%(objectname) %(refname)" | sha256sum | cut -c1-16)
  if git -C "$dir" fsck --full --no-progress >/dev/null 2>"$dir.fsck"; then fsck=ok; else fsck=FAILED; fail=1; fi
  printf "%s %.2f %s %s %s %s\n" "$repo" "$(echo "$end - $start" | bc)" "$head" "$refs" "$fsck" "$(du -sm "$dir/.git" | cut -f1)MB"
  rm -r -- "$dir"; rm -f -- "$dir.err" "$dir.fsck"
done
exit "$fail"
'

# Compares a run's lines with the direct run's: the same HEAD and refs for every repository.
compare() { # run-output direct-output
  local fail=0 repo seconds head refs fsck size
  while read -r repo seconds head refs fsck size; do
    want=$(awk -v r="$repo" '$1 == r { print $3, $4 }' "$2")
    if [ "$head $refs" = "$want" ] && [ "$fsck" = ok ]; then
      echo "  $repo: ${seconds}s, $size, HEAD $head, refs equal to direct, fsck ok"
    else
      echo "  $repo: ${seconds}s, HEAD $head refs $refs fsck $fsck; direct: $want"; fail=1
    fi
  done <"$1"
  return "$fail"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "http://$CLIENT_ADDR:$ORIGIN_PORT" \
      "$ORIGIN_REFS_TTL" "$ORIGIN_PACK_TTL" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 origin=$6 refs_ttl=$7 pack_ttl=$8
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
# Longer than a whole run, so warm runs ask upstream nothing; the origin cache tests the TTL.
refs_ttl = "30m"
max_request_body = "8MiB"
fetch = { response_timeout = "120s" }

[[cache]]
name = "gitlab"
type = "git"
hosts = ["$host"]
path_prefix = "/gitlab"
upstream = "https://gitlab.com"
max_request_body = "8MiB"

[[cache]]
name = "origin"
type = "git"
hosts = ["$host"]
path_prefix = "/origin"
upstream = "$origin"
refs_ttl = "$refs_ttl"
pack_ttl = "$pack_ttl"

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
Description=cachedaddy git end-to-end cache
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
    check $? "git: $E2E_UNIT serves on $BASE"
    ;;

  origin)
    sync_repo "$E2E_CLIENT"
    on_client "$DIR" "$ORIGIN_PORT" <<'EOF'
set -euo pipefail
base=$HOME/$1 port=$2
mkdir -p "$base/origin"
cd "$base/origin"
if [ -f server.pid ] && kill -0 "$(cat server.pid)" 2>/dev/null; then kill -- -"$(cat server.pid)"; sleep 0.5; fi
for d in repo.git work; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
git init -q --bare -b main repo.git
git -C repo.git config http.uploadpack true
git -C repo.git config uploadpack.allowAnySHA1InWant true
git init -q -b main work
for i in 1 2 3; do echo "line $i" >>work/file; git -C work add file; git -C work -c user.name=e2e -c user.email=e2e@example.test commit -qm "commit $i"; done
git -C work push -q ../repo.git main
# git's http-backend as a CGI program behind a small threaded server: the request's method,
# path, query, Content-Type, Content-Encoding and Git-Protocol as CGI variables, its body on
# standard input, the CGI answer's Status and fields as the HTTP answer.
cat >server.py <<'PY'
import http.server, os, subprocess, sys
ROOT = sys.argv[2]
class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def run(self):
        # A renamed repository: the old name answers every request, POSTs too, with a 301 to the
        # new one, as forges do after a rename.
        if self.path.startswith("/old-name.git/"):
            self.send_response(301)
            self.send_header("Location", "/repo.git/" + self.path[len("/old-name.git/"):])
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        path, _, query = self.path.partition("?")
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        env = {"GIT_PROJECT_ROOT": ROOT, "GIT_HTTP_EXPORT_ALL": "1", "REQUEST_METHOD": self.command,
               "PATH_INFO": path, "QUERY_STRING": query, "CONTENT_LENGTH": str(len(body)),
               "REMOTE_ADDR": self.client_address[0], "PATH": os.environ["PATH"]}
        for field, var in [("Content-Type", "CONTENT_TYPE"), ("Content-Encoding", "HTTP_CONTENT_ENCODING"),
                           ("Git-Protocol", "HTTP_GIT_PROTOCOL")]:
            if self.headers.get(field):
                env[var] = self.headers[field]
        out = subprocess.run(["git", "http-backend"], input=body, env=env, capture_output=True).stdout
        head, _, rest = out.partition(b"\r\n\r\n")
        status, fields = 200, []
        for line in head.decode().split("\r\n"):
            name, _, value = line.partition(":")
            if name.lower() == "status":
                status = int(value.split()[0])
            elif name:
                fields.append((name, value.strip()))
        self.send_response(status)
        for name, value in fields:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(rest)))
        self.end_headers()
        self.wfile.write(rest)
    do_GET = do_POST = run
    def log_message(self, *args):
        pass
http.server.ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), Handler).serve_forever()
PY
# The repository's Python (lib.sh), in a session of its own: the pid is its process group's.
setsid nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -I server.py "$port" "$base/origin" \
  >server.log 2>&1 &
echo $! >server.pid
sleep 1
git ls-remote "http://127.0.0.1:$port/repo.git" | sed 's/^/  /'
EOF
    check $? "git: the client's own git server serves repo.git on port $ORIGIN_PORT"
    ;;

  direct)
    # shellcheck disable=SC2046,SC2086
    printf '%s' "$CLONE" | on_client "$DIR" direct "" "" $(printf '%s\n' $REPOS $V0_REPOS | sort -u) >"$E2E_OUT/git-direct.txt"
    ok=$?
    sed 's/^/  /' "$E2E_OUT/git-direct.txt"
    check "$ok" "git: direct clones of $REPOS"
    ;;

  fresh)
    fresh_store
    check $? "git: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm | v0)
    repos=$REPOS opts="-c protocol.version=2"
    [ "$step" = v0 ] && repos=$V0_REPOS opts="-c protocol.version=0"
    for run in $([ "$step" = v0 ] && echo v0-cold v0-warm || echo "$step"); do
      before=$(upstream_fetches github)
      since=$(server_now)
      # shellcheck disable=SC2086
      printf '%s' "$CLONE" | on_client "$DIR" "$run" "$BASE" "$opts" $repos >"$E2E_OUT/git-$run.txt"
      ok=$?
      compare "$E2E_OUT/git-$run.txt" "$E2E_OUT/git-direct.txt" || ok=1
      after=$(upstream_fetches github)
      lines=$(access_since "$since")
      echo "  upstream requests $((after - before)); requests by kind and result:"
      summarise github <<<"$lines"
      check "$ok" "git: $run clones through the cache ($opts) equal the direct clones, fsck clean"
      if [ "${run#v0-}" = warm ]; then
        packs=$(jq -r 'select(.cache == "github" and .result != "hit") | .result' <<<"$lines" | wc -l)
        [ "$packs" = 0 ] && [ "$((after - before))" = 0 ]
        check $? "git: the $run run asked nothing upstream (upstream requests $((after - before)))"
      fi
    done
    ;;

  shallow)
    for run in shallow-cold shallow-warm; do
      before=$(upstream_fetches github)
      since=$(server_now)
      ok=0
      on_client "$DIR" "$run" "$BASE" "$SHALLOW_REPO" <<'EOF' || ok=1
set -euo pipefail
base=$HOME/$1 run=$2 cache=$3 repo=$4
mkdir -p "$base/$run"; cd "$base/$run"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/ \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 GIT_TERMINAL_PROMPT=0
for d in depth partial checkout; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
git clone -q --depth=1 "https://github.com/$repo" depth
echo "  --depth=1: $(git -C depth rev-list --count HEAD) commit, HEAD $(git -C depth rev-parse HEAD), $(du -sm depth/.git | cut -f1) MB"
git -C depth fsck --no-progress >/dev/null
git clone -q --filter=blob:none "https://github.com/$repo" partial
echo "  --filter=blob:none: $(git -C partial rev-list --count HEAD) commits, $(git -C partial count-objects -v | sed -n "s/^in-pack: //p") objects in pack, $(du -sm partial/.git | cut -f1) MB"
git -C partial fsck --no-progress >/dev/null
# actions/checkout: an empty repository, then one commit at depth 1.
sha=$(git -C depth rev-parse HEAD)
git init -q checkout
git -C checkout remote add origin "https://github.com/$repo"
git -C checkout -c protocol.version=2 fetch -q --no-tags --prune --no-recurse-submodules --depth=1 origin "+$sha:refs/remotes/origin/main"
git -C checkout checkout -q --progress --force -B main refs/remotes/origin/main
[ "$(git -C checkout rev-parse HEAD)" = "$sha" ]
echo "  actions/checkout fetch: HEAD $sha"
EOF
      after=$(upstream_fetches github)
      lines=$(access_since "$since")
      echo "  upstream requests $((after - before)); requests by kind and result:"
      summarise github <<<"$lines"
      check "$ok" "git: $run: shallow, partial and actions/checkout clones through the cache"
      if [ "$run" = shallow-warm ]; then
        packs=$(jq -r 'select(.cache == "github" and .result != "hit") | .result' <<<"$lines" | wc -l)
        [ "$packs" = 0 ] && [ "$((after - before))" = 0 ]
        check $? "git: the warm shallow, partial and checkout runs asked nothing upstream (upstream requests $((after - before)))"
      fi
    done
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches github)
    on_client "$DIR" "$PARALLEL" "$BASE" "$PARALLEL_REPO" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 cache=$3 repo=$4
mkdir -p "$base/parallel"; cd "$base/parallel"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/ \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 GIT_TERMINAL_PROMPT=0
for i in $(seq 1 "$n"); do if [ -d "c$i" ]; then rm -r -- "c$i"; fi; done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do git clone -q "https://github.com/$repo" "c$i" >"c$i.log" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold clones of %s: %.1f s\n' "$n" "$repo" "$(echo "$end - $start" | bc)"
heads=$(for i in $(seq 1 "$n"); do git -C "c$i" rev-parse HEAD 2>/dev/null || echo none; done | sort | uniq -c)
echo "  HEADs: $heads"
[ "$(wc -l <<<"$heads")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  [ -s "c$i.log" ] && { echo "  clone $i:"; tail -3 "c$i.log"; fail=1; }
  git -C "c$i" fsck --full --no-progress >/dev/null 2>&1 || { echo "  clone $i: fsck failed"; fail=1; }
  rm -r -- "c$i"; rm -f -- "c$i.log"
done
exit "$fail"
EOF
    check $? "git: $PARALLEL parallel cold clones of $PARALLEL_REPO, one HEAD, fsck clean"
    after=$(upstream_fetches github)
    lines=$(access_since "$since")
    echo "  requests by kind and result:"; summarise github <<<"$lines"
    misses=$(jq -r 'select(.cache == "github" and .result == "miss") | .path' <<<"$lines" | wc -l)
    echo "  requests $(jq -r 'select(.cache == "github")' <<<"$lines" | jq -s length), misses $misses, upstream $((after - before))"
    # One info/refs (v2 capabilities), one ls-refs and one pack: three upstream requests.
    [ "$((after - before))" = 3 ] && [ "$misses" = 3 ]
    check $? "git: $PARALLEL parallel cold clones made one upstream request per object (3)"
    ;;

  renamed)
    # The client's server answers the old name with a 301 to repo.git: a clone and a fetch of
    # the old name through the cache (git's upload-pack POSTs follow the redirect as POSTs).
    on_client "$DIR" "$BASE/origin" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2
cd "$base/origin"
export GIT_TERMINAL_PROMPT=0
if [ -d renamed ]; then rm -r -- renamed; fi
git clone -q "$cache/old-name.git" renamed
want=$(git -C repo.git rev-parse main)
got=$(git -C renamed rev-parse HEAD)
git -C renamed fetch -q origin
git -C renamed fsck --no-progress >/dev/null
echo "  cloned and fetched the old name through the cache: HEAD $got (repo.git main $want)"
rm -r -- renamed
[ "$got" = "$want" ]
EOF
    check $? "git: a renamed repository (301 from the old name) clones and fetches through the cache"
    ;;

  moved)
    before=$(upstream_fetches origin)
    on_client "$DIR" "$BASE/origin" "$ORIGIN_REFS_TTL" "$ORIGIN_PACK_TTL" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 refs_ttl=${3%s} pack_ttl=${4%s}
cd "$base/origin"
export GIT_TERMINAL_PROMPT=0
commit() { echo "$1" >>work/file; git -C work add file; git -C work -c user.name=e2e -c user.email=e2e@example.test commit -qm "$1"; }
for d in clone checkout; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
git clone -q "$cache/repo.git" clone
first=$(git -C clone rev-parse HEAD)
echo "  cloned through the cache at $first"
commit "moved upstream"
git -C work push -q ../repo.git main
moved=$(git -C work rev-parse HEAD)
git -C clone fetch -q origin
now=$(git -C clone rev-parse origin/main)
echo "  fetched within the refs TTL: origin/main $now (pushed $moved)"
sleep "$((refs_ttl + 1))"
git -C clone fetch -q origin
now=$(git -C clone rev-parse origin/main)
[ "$now" = "$moved" ] || { echo "  after the refs TTL, origin/main is $now, not $moved"; exit 1; }
echo "  fetched after the refs TTL: origin/main $now, the pushed commit (a fetch with haves)"
git -C clone fsck --no-progress >/dev/null
# A commit asked for before it exists: the server answers ERR not our ref in a 200, which the
# cache keeps for the pack TTL; once pushed and past the TTL, it is served.
commit "not yet pushed"
future=$(git -C work rev-parse HEAD)
git init -q checkout
git -C checkout remote add origin "$cache/repo.git"
if out=$(git -C checkout fetch -q --depth=1 origin "$future" 2>&1); then echo "  an unpushed commit was fetched"; exit 1; fi
echo "  before the push: $(tail -1 <<<"$out")"
git -C work push -q ../repo.git main
if out=$(git -C checkout fetch -q --depth=1 origin "$future" 2>&1); then
  echo "  just after the push: fetched (the error was not cached)"
else
  echo "  just after the push, within the pack TTL: $(tail -1 <<<"$out")"
fi
sleep "$((pack_ttl + 1))"
git -C checkout fetch -q --depth=1 origin "$future"
echo "  after the pack TTL: fetched $(git -C checkout rev-parse FETCH_HEAD)"
EOF
    check $? "git: a push upstream reaches a fetch through the cache after the refs TTL; a not-our-ref answer lasts at most the pack TTL"
    after=$(upstream_fetches origin)
    echo "  origin upstream requests: $((after - before))"
    ;;

  extras)
    on_client "$DIR" "$BASE" "$GITLAB_REPO" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 gitlab=$3
mkdir -p "$base/extras"; cd "$base/extras"
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0="url.$cache/github/.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/ \
  GIT_CONFIG_KEY_1="url.$cache/gitlab/.insteadOf" GIT_CONFIG_VALUE_1=https://gitlab.com/ \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 GIT_TERMINAL_PROMPT=0
fail=0
for d in hello gl; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
out=$(git clone -q https://github.com/octocat/no-such-repo-e2e 2>&1) && { echo "  a missing repository was cloned"; fail=1; }
grep -q 'not found' <<<"$out" && echo "  a missing repository: $(tail -1 <<<"$out")" || { echo "  a missing repository: $out"; fail=1; }
git clone -q https://github.com/octocat/Hello-World hello || fail=1
out=$(git -C hello push origin HEAD:refs/heads/e2e-test 2>&1) && { echo "  a push went through"; fail=1; }
grep -q '405' <<<"$out" && echo "  a push: $(tail -1 <<<"$out")" || { echo "  a push: $out"; fail=1; }
# insteadOf rewrites push URLs too; pushInsteadOf back to the server keeps them off the cache.
fetch=$(git -C hello remote get-url origin)
plain=$(git -C hello remote get-url --push origin)
push=$(git -c url.https://github.com/.pushInsteadOf=https://github.com/ -C hello remote get-url --push origin)
if [ "$fetch" = "$cache/github/octocat/Hello-World" ] && [ "$plain" = "$fetch" ] &&
  [ "$push" = https://github.com/octocat/Hello-World ]; then
  echo "  fetch URL $fetch; push URL $plain, or $push with pushInsteadOf"
else
  echo "  fetch URL $fetch, push URL $plain, with pushInsteadOf $push"; fail=1
fi
git clone -q "https://gitlab.com/$gitlab" gl && echo "  GitLab $gitlab: HEAD $(git -C gl rev-parse HEAD)" || fail=1
git -C gl fsck --no-progress >/dev/null 2>&1 || fail=1
for path in /github/octocat/Hello-World/HEAD /github/octocat/Hello-World/info/refs /github/robots.txt; do
  status=$(curl -s -o /dev/null -w '%{http_code}' "$cache$path")
  [ "$status" = 404 ] || { echo "  $path: $status"; fail=1; }
done
exit "$fail"
EOF
    check $? "git: a missing repository is 'not found', a push is 405, pushInsteadOf, GitLab, dumb paths 404"
    ;;

  stop)
    on_client "$DIR" <<'EOF'
base=$HOME/$1
if [ -f "$base/origin/server.pid" ]; then kill -- -"$(cat "$base/origin/server.pid")" 2>/dev/null; rm -f -- "$base/origin/server.pid"; fi
EOF
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "git: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
