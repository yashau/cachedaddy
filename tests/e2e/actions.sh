#!/usr/bin/env bash
# The GitHub Actions cache with a real, patched self-hosted runner: GitHub runs the workflow
# (actions-workflow.yml) on throwaway branches of a repository, and the runner's actions use the
# cache through ACTIONS_RESULTS_URL with real runtime tokens, verified against GitHub's keys.
#   setup     installs the binary as unit E2E_ACTIONS_UNIT with its own user, configuration (one
#             `actions` cache at the root of E2E_ACTIONS_HOST, a fresh signing key in a file, the
#             `github` job-token validator, allowing only E2E_ACTIONS_REPO's owner) and data
#             directory; plain HTTP on E2E_ACTIONS_PORT.
#   runner    on the client, as its own user in its own directory: downloads the runner release
#             (checked against its SHA-256), patches it (scripts/patch-actions-runner.sh) with
#             the cache's URL, registers it to E2E_ACTIONS_REPO with the label E2E_ACTIONS_LABEL
#             (a registration token minted with `gh`) and --disableupdate, and starts it.
#   run       pushes branch <prefix>-a with the workflow and waits for its run: saves (one in
#             64 MiB blocks), restores by key and by restore key, 16 parallel restores, a forged
#             token refused, an artifact through the cache's forwarding to GitHub; then branch
#             <prefix>-b, a sibling, which must find none of -a's caches. Checks every
#             E2E-CHECK line, and the cache's writes in its access log.
#   expired   once the token kept by -a's short job has expired (its job's timeout plus ten
#             minutes), a lookup with it from the client must be refused; the token is deleted.
#   cleanup   deletes the branches and their runs, removes the runner's registration (a removal
#             token minted with `gh`), stops it, and deletes its user and directory.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on both hosts, gh authenticated as an admin of E2E_ACTIONS_REPO and git on the
# orchestrating machine. Usage: actions.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_ACTIONS_UNIT:-cachedaddy-actions}
E2E_ADMIN=${E2E_ACTIONS_ADMIN:-127.0.0.1:28111}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_ACTIONS_PORT:-18111}
HOST=${E2E_ACTIONS_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
REPO=${E2E_ACTIONS_REPO:?set E2E_ACTIONS_REPO to the owner/name of a repository to run the workflow in}
LABEL=${E2E_ACTIONS_LABEL:-cachedaddy-e2e-$(date +%s)}
RUNNER_USER=${E2E_ACTIONS_RUNNER_USER:-cachedaddy-runner}
RUNNER_VERSION=${E2E_ACTIONS_RUNNER_VERSION:-2.338.2}
RUNNER_SHA256=${E2E_ACTIONS_RUNNER_SHA256:-baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40}
BRANCH=${E2E_ACTIONS_BRANCH:-tmp/actions-e2e-$(date +%Y%m%d%H%M)}
# Where the branches are made: a clone of E2E_ACTIONS_REPO on the orchestrating machine.
REPO_DIR=${E2E_ACTIONS_REPO_DIR:-$(git -C "$E2E_DIR" rev-parse --show-toplevel)}
DATA=/var/lib/$E2E_UNIT
STATE="$E2E_OUT/actions.state"

# The label and branch survive between invocations of the script.
# shellcheck source=/dev/null
if [ -f "$STATE" ]; then . "$STATE"; fi
save_state() { printf 'LABEL=%q\nBRANCH=%q\n' "$LABEL" "$BRANCH" >"$STATE"; }

# Pushes branch $1 holding the workflow, from origin's default branch, without touching any
# working tree: a commit made with plumbing.
push_branch() {
  local branch=$1 workflow tree base commit
  git -C "$REPO_DIR" fetch -q origin
  base=$(git -C "$REPO_DIR" rev-parse "origin/HEAD")
  workflow=$(sed "s/__LABEL__/$LABEL/g" "$E2E_DIR/actions-workflow.yml" | git -C "$REPO_DIR" hash-object -w --stdin)
  tree=$(
    export GIT_INDEX_FILE="$E2E_OUT/actions.index"
    git -C "$REPO_DIR" read-tree "$base^{tree}"
    git -C "$REPO_DIR" update-index --add --cacheinfo "100644,$workflow,.github/workflows/actions-e2e.yml"
    git -C "$REPO_DIR" write-tree
    rm -f -- "$GIT_INDEX_FILE"
  )
  commit=$(git -C "$REPO_DIR" commit-tree "$tree" -p "$base" -m "Throwaway: the Actions cache end-to-end workflow")
  git -C "$REPO_DIR" push -q origin "$commit:refs/heads/$branch"
}

# Waits for the run of the workflow on branch $1 and prints its id.
wait_run() {
  local branch=$1 id status
  for _ in $(seq 1 60); do
    id=$(gh run list -R "$REPO" --branch "$branch" --workflow actions-e2e --json databaseId --jq '.[0].databaseId')
    [ -n "$id" ] && break
    sleep 5
  done
  [ -n "$id" ] || return 1
  for _ in $(seq 1 240); do
    status=$(gh run view -R "$REPO" "$id" --json status --jq .status)
    [ "$status" = completed ] && break
    sleep 10
  done
  echo "$id"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    owner=${E2E_ACTIONS_OWNER_ID:-$(gh api "repos/$REPO" --jq .owner.id)}
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$owner" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 owner=$6
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
if ! sudo test -f "/etc/$unit/signing-key"; then
  openssl rand -base64 48 | sudo install -m 0640 -o root -g "$user" /dev/stdin "/etc/$unit/signing-key"
fi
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
name = "actions"
type = "actions"
hosts = ["$host"]
max_request_body = "16MiB"
signing_key_file = "/etc/$unit/signing-key"

[cache.job_token]
type = "github"
repository_owner_ids = [$owner]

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
Description=cachedaddy Actions cache end-to-end cache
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
sudo systemctl enable -q --now "$unit"
EOF
    wait_ready
    check $? "actions: $E2E_UNIT serves on $BASE"
    ;;

  runner)
    save_state
    token=$(gh api -X POST "repos/$REPO/actions/runners/registration-token" --jq .token)
    # The patch script and the registration token travel on standard input, never as arguments.
    {
      printf '%s\n' "$token"
      cat "$E2E_DIR/../../scripts/patch-actions-runner.sh"
    } | ssh -o BatchMode=yes "$E2E_CLIENT" "bash -c $(printf %q '
set -eu
user=$1 version=$2 sha=$3 repo=$4 label=$5 url=$6
read -r token
patch=$(mktemp); cat >"$patch"
home=/home/$user dir=/home/$user/runner
id "$user" >/dev/null 2>&1 || sudo useradd --create-home --home-dir "$home" --shell /bin/bash "$user"
sudo -u "$user" mkdir -p "$dir"
tarball=$dir/actions-runner-linux-x64-$version.tar.gz
if ! sudo test -f "$dir/config.sh"; then
  sudo -u "$user" curl -fsSL -o "$tarball" "https://github.com/actions/runner/releases/download/v$version/actions-runner-linux-x64-$version.tar.gz"
  echo "$sha  $tarball" | sudo -u "$user" sha256sum -c -
  sudo -u "$user" tar -xzf "$tarball" -C "$dir"
  sudo rm -- "$tarball"
fi
sudo -u "$user" bash -s "$dir" "$url" <"$patch"
rm -- "$patch"
sudo -u "$user" bash -c "cd $dir && ./config.sh --unattended --replace --disableupdate --url https://github.com/$repo --token $token --name $label --labels $label --work _work" >/dev/null
sudo systemd-run --quiet --unit="$label" --uid="$user" --gid="$user" --working-directory="$dir" "$dir/run.sh"
for _ in $(seq 1 30); do sudo journalctl -u "$label" --no-pager | grep -q "Listening for Jobs" && exit 0; sleep 2; done
echo "the runner is not listening" >&2; exit 1
') _ $(printf ' %q' "$RUNNER_USER" "$RUNNER_VERSION" "$RUNNER_SHA256" "$REPO" "$LABEL" "$BASE/")"
    check $? "actions: runner $LABEL on the client, patched, registered and listening"
    ;;

  run)
    save_state
    before=$(server_now)
    push_branch "$BRANCH-a"
    run_a=$(wait_run "$BRANCH-a")
    gh run view -R "$REPO" "$run_a" --log >"$E2E_OUT/actions-run-a.log" 2>&1
    conclusion=$(gh run view -R "$REPO" "$run_a" --json conclusion --jq .conclusion)
    check "$([ "$conclusion" = success ] && echo 0 || echo 1)" "actions: run $run_a on $BRANCH-a: $conclusion"
    for name in restore-exact-and-prefix parallel-restores forged-token-refused id-token-refused artifact-forwarding; do
      grep -q "E2E-CHECK $name PASS" "$E2E_OUT/actions-run-a.log"
      check $? "actions: $name"
    done
    grep -E "16 parallel restores|Cache Size|Cache saved|Cache restored|restore-key|forged token:|ID token \(" "$E2E_OUT/actions-run-a.log" | sed 's/^/    /' | cut -c1-220
    push_branch "$BRANCH-b"
    run_b=$(wait_run "$BRANCH-b")
    gh run view -R "$REPO" "$run_b" --log >"$E2E_OUT/actions-run-b.log" 2>&1
    grep -q "E2E-CHECK branch-isolation PASS" "$E2E_OUT/actions-run-b.log"
    check $? "actions: a sibling branch finds none of the other's caches (run $run_b)"
    on_server "$E2E_UNIT" "$before" <<'EOF' | tee "$E2E_OUT/actions-access.txt"
sudo journalctl -u "$1" --since "$2" -o cat | jq -rR 'fromjson? | .fields // empty | select(.cache == "actions") | "\(.method) \(.status) \(.result) \(.path | split("?")[0] | sub("^/(?<k>upload|download)/.*"; "/\(.k)/*") | sub("^/twirp/github.actions.results.api.v1."; ""))"' |
  sort | uniq -c | sort -rn | head -30
EOF
    ;;

  expired)
    exp=$(grep -oE 'E2E-TOKEN-EXP [0-9]+' "$E2E_OUT/actions-run-a.log" | head -1 | cut -d' ' -f2)
    if [ -z "$exp" ]; then check 1 "actions: no expiring token was kept"; continue; fi
    wait=$((exp + 75 - $(date +%s)))
    if [ "$wait" -gt 0 ]; then echo "    waiting ${wait}s for the token to expire (exp $exp, leeway 60s)"; sleep "$wait"; fi
    on_client "$RUNNER_USER" "$BASE" <<'EOF' | tee "$E2E_OUT/actions-expired.txt"
set -u
file=/home/$1/runner/_work/e2e-expiring-token
token=$(sudo cat "$file")
reply=$(curl -sS -o - -w ' %{http_code}' -H "authorization: Bearer $token" -H 'content-type: application/json' \
  --data '{"key":"k","version":"v"}' "$2/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL")
sudo rm -- "$file"
echo "$reply"
EOF
    grep -q 'expired.* 401$' "$E2E_OUT/actions-expired.txt"
    check $? "actions: an expired runtime token is refused"
    ;;

  cleanup)
    for branch in "$BRANCH-a" "$BRANCH-b"; do
      for id in $(gh run list -R "$REPO" --branch "$branch" --json databaseId --jq '.[].databaseId'); do
        gh run delete -R "$REPO" "$id" >/dev/null
      done
      git -C "$REPO_DIR" push -q origin --delete "$branch" 2>/dev/null
    done
    token=$(gh api -X POST "repos/$REPO/actions/runners/remove-token" --jq .token)
    printf '%s\n' "$token" | ssh -o BatchMode=yes "$E2E_CLIENT" "bash -c $(printf %q '
set -u
user=$1 label=$2
read -r token
dir=/home/$user/runner
sudo systemctl stop "$label" 2>/dev/null
if sudo test -f "$dir/config.sh"; then sudo -u "$user" bash -c "cd $dir && ./config.sh remove --token $token" >/dev/null; fi
sudo userdel "$user" 2>/dev/null
if sudo test -d "/home/$user"; then sudo rm -r -- "/home/$user"; fi
! id "$user" >/dev/null 2>&1 && ! sudo test -e "/home/$user"
') _ $(printf ' %q' "$RUNNER_USER" "$LABEL")"
    check $? "actions: runner $LABEL unregistered, its user and directory deleted"
    left=$(gh api "repos/$REPO/actions/runners" --jq "[.runners[] | select(.name == \"$LABEL\")] | length")
    check "$([ "$left" = 0 ] && echo 0 || echo 1)" "actions: no runner named $LABEL left on $REPO"
    rm -f -- "$STATE"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
EOF
    check $? "actions: $E2E_UNIT stopped, disabled and its data deleted"
    uninstall_unit "$E2E_UNIT"
    check $? "actions: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
