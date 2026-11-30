#!/usr/bin/env bash
# The npm cache with real clients: npm, pnpm, Yarn 1, Yarn 2+ and bun, each pinned by mise on the
# client, installing one project (npm/package.json, about 300 packages, scoped ones and
# platform-specific optional ones among them) directly from the registry, then cold and warm
# through the cache; lockfiles and integrity hashes compared with the direct install; 16
# parallel `npm ci` of one cold set; the endpoints beside installing (view, dist-tag, audit,
# search, ping, publish).
#
# Its own instance, beside any other on the server: unit E2E_UNIT (default cachedaddy-npm),
# configuration /etc/<unit>/config.toml, data /var/lib/<unit>, plain HTTP on E2E_NPM_PORT, admin
# on E2E_ADMIN. Steps, each runnable alone:
#   server     installs the binary (E2E_BINARY, built on the server), the user, configuration
#              and unit; starts it
#   clients    installs the pinned clients on the client (mise, one directory each) and names
#              the cache in its /etc/hosts
#   direct     every client installs from the registry itself: the reference lockfiles
#   cold-warm  per client: the cache emptied, a cold install, then a warm one from a fresh
#              client cache (the warm one must fetch nothing upstream); lockfiles compared
#   parallel   the cache emptied, E2E_NPM_PARALLEL `npm ci`s of the reference lockfile at once:
#              upstream fetches against the distinct objects asked for
#   extras     npm view (the full packument), dist-tag ls, audit, search, ping, publish refused,
#              the alias by address
#   cleanup    stops the unit and uninstalls it (data, configuration, binary, user), deletes
#              the client's hosts line
# Usage: npm.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-npm}
E2E_ADMIN=${E2E_ADMIN:-127.0.0.1:28101}
E2E_CLIENT_DIR=${E2E_CLIENT_DIR:-e2e-npm}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
E2E_SERVICE_USER=${E2E_SERVICE_USER:-cachedaddy-npm}
E2E_NPM_PORT=${E2E_NPM_PORT:-18101}
E2E_NPM_HOST=${E2E_NPM_HOST:-npm.$E2E_DOMAIN}
E2E_NPM_UPSTREAM=${E2E_NPM_UPSTREAM:-https://registry.npmjs.org}
E2E_NPM_CLIENTS=${E2E_NPM_CLIENTS:-npm pnpm yarn1 berry bun}
E2E_NPM_PARALLEL=${E2E_NPM_PARALLEL:-16}
# Node's heap for each of them: sixteen npm processes at their default heap outgrow a 4 GB client.
E2E_NPM_PARALLEL_NODE_OPTIONS=${E2E_NPM_PARALLEL_NODE_OPTIONS:---max-old-space-size=96 --max-semi-space-size=2}
E2E_NPM_PACKAGE_JSON=${E2E_NPM_PACKAGE_JSON:-$E2E_DIR/npm/package.json}
# The pinned clients: node for all, and each package manager's own version.
E2E_NODE=${E2E_NODE:-26.13.1}
E2E_PNPM=${E2E_PNPM:-12.21.0}
E2E_YARN1=${E2E_YARN1:-1.22.22}
E2E_BERRY=${E2E_BERRY:-4.18.1}
E2E_BUN=${E2E_BUN:-1.4.4}

URL="http://$E2E_NPM_HOST:$E2E_NPM_PORT"
URL_BY_ADDRESS="http://$E2E_SERVER_ADDR:$E2E_NPM_PORT"

npm_snapshot() { snapshot 'cache="npm"'; }
# The server's clock to the microsecond, as the access lines write it.
server_clock() { ssh -o BatchMode=yes "$E2E_SERVER" date -u +%Y-%m-%dT%H:%M:%S.%6NZ; }
# The access lines (their fields) written between two server_clock times.
npm_access() {
  on_server "$E2E_UNIT" "$1" "$2" <<'EOF'
journalctl -u "$1" --since "-2h" -o cat --no-pager | grep '^{' |
  jq -c --arg from "$2" --arg to "$3" \
    'select(.target? == "cachedaddy::access" and .timestamp >= $from and .timestamp < $to) | .fields' || true
EOF
}
# Upstream requests in a delta (one per hop, so a redirect would count twice; the registry
# sends none).
upstream_requests() { awk '$1 == "http_client_request_duration_seconds_count" { print $2 + 0 }' "$1"; }
diff_count() { join <(sort "$1") <(sort "$2") | awk -v n="$3" '$1 == n { printf "%.0f\n", $3 - $2 }'; }

# Stops the cache, deletes its stored objects and metadata by exact path, starts it again.
empty_cache() {
  on_server "$E2E_UNIT" <<'EOF'
set -eu
sudo systemctl stop "$1"
for path in /var/lib/"$1"/metadata.redb; do sudo rm -f "$path"; done
for dir in /var/lib/"$1"/blobs /var/lib/"$1"/spool; do
  if sudo test -d "$dir"; then sudo rm -r --one-file-system "$dir"; fi
done
sudo systemctl start "$1"
EOF
  wait_ready
}

# The files a client's run directory gets: the project, the client's pins and its registry
# setting, the one each client documents.
client_setup() { # <client> <registry URL, or "" for the client's default>
  local client=$1 registry=$2 host=${2#http://}
  host=${host%%:*}
  case $client in
  npm) printf '[tools]\nnode = "%s"\n' "$E2E_NODE" ;;
  pnpm) printf '[tools]\nnode = "%s"\n"aqua:pnpm/pnpm" = "%s"\n' "$E2E_NODE" "$E2E_PNPM" ;;
  yarn1) printf '[tools]\nnode = "%s"\n"npm:yarn" = "%s"\n' "$E2E_NODE" "$E2E_YARN1" ;;
  berry) printf '[tools]\nnode = "%s"\n"npm:@yarnpkg/cli-dist" = "%s"\n' "$E2E_NODE" "$E2E_BERRY" ;;
  bun) printf '[tools]\nnode = "%s"\nbun = "%s"\n' "$E2E_NODE" "$E2E_BUN" ;;
  esac >mise.toml
  [ -n "$registry" ] || return 0
  case $client in
  npm | pnpm) printf 'registry=%s/\n' "$registry" >.npmrc ;;
  yarn1) printf 'registry "%s/"\n' "$registry" >.yarnrc ;;
  berry) printf 'npmRegistryServer: "%s"\nunsafeHttpWhitelist:\n  - "%s"\n' "$registry" "$host" >>.yarnrc.yml ;;
  bun) printf '[install]\nregistry = "%s/"\n' "$registry" >bunfig.toml ;;
  esac
}

# Runs one install on the client: <client> <run name> <registry URL or ""> <cold|warm>. Prints
# the seconds it took. A warm run copies the lockfile of the run named in LOCK_FROM.
# The script of one install, run on the client with the arguments install_args gives.
read -r -d '' INSTALL_SH <<'EOF' || true
set -eu
root=$HOME/$1 client=$2 run=$3 registry=$4 mode=$5 lock_from=$6
eval "$7"
E2E_NODE=$8 E2E_PNPM=$9 E2E_YARN1=${10} E2E_BERRY=${11} E2E_BUN=${12}
dir=$root/runs/$run/$client cache=$root/caches/$run/$client
# Every run starts from nothing: no lockfile, modules or client cache of an earlier one.
for old in "$dir" "$cache"; do if [ -d "$old" ]; then rm -r --one-file-system "$old"; fi; done
mkdir -p "$dir" "$cache"
cd "$dir"
cp "$root/fixture/package.json" .
# Yarn 2+ keeps a global folder (a mirror of every archive and its metadata cache, with ETags):
# one per run, so a run starts from nothing.
printf 'enableTelemetry: false\nenableGlobalCache: false\nenableMirror: false\nglobalFolder: "%s/global"\ncacheFolder: "%s/cache"\nnodeLinker: node-modules\n' "$cache" "$cache" >.yarnrc.yml
client_setup "$client" "$registry"
if [ "$mode" = warm ]; then
  for f in package-lock.json pnpm-lock.yaml yarn.lock bun.lock; do
    if [ -f "$root/runs/$lock_from/$client/$f" ]; then cp "$root/runs/$lock_from/$client/$f" .; fi
  done
fi
# Yarn 2+ takes a directory without a lockfile for part of a project above it.
if [ "$client" = berry ] && [ ! -f yarn.lock ]; then : >yarn.lock; fi
export MISE_TRUSTED_CONFIG_PATHS=$root CI=1
mise install -q </dev/null >/dev/null 2>&1 || mise install </dev/null
start=$(date +%s.%N)
case $client/$mode in
npm/cold) mise exec -- npm install --no-audit --no-fund --cache "$cache" ;;
npm/warm) mise exec -- npm ci --no-audit --no-fund --cache "$cache" ;;
pnpm/cold) mise exec -- pnpm install --no-frozen-lockfile --store-dir "$cache/store" --cache-dir "$cache/meta" ;;
pnpm/warm) mise exec -- pnpm install --frozen-lockfile --store-dir "$cache/store" --cache-dir "$cache/meta" ;;
yarn1/cold) mise exec -- yarn install --non-interactive --no-progress --cache-folder "$cache" ;;
yarn1/warm) mise exec -- yarn install --frozen-lockfile --non-interactive --no-progress --cache-folder "$cache" ;;
berry/cold) YARN_ENABLE_IMMUTABLE_INSTALLS=false mise exec -- yarn install ;;
berry/warm) mise exec -- yarn install --immutable ;;
bun/cold) BUN_INSTALL_CACHE_DIR=$cache mise exec -- bun install ;;
bun/warm) BUN_INSTALL_CACHE_DIR=$cache mise exec -- bun install --frozen-lockfile ;;
esac >"$dir.log" 2>&1 </dev/null || { echo "FAILED, see $dir.log" >&2; tail -20 "$dir.log" >&2; exit 1; }
end=$(date +%s.%N)
echo "$end - $start" | bc
EOF
install_args() { # <client> <run> <registry> <mode>
  printf '%s\0' "$E2E_CLIENT_DIR" "$1" "$2" "$3" "$4" "${LOCK_FROM:-}" "$(declare -f client_setup)" \
    "$E2E_NODE" "$E2E_PNPM" "$E2E_YARN1" "$E2E_BERRY" "$E2E_BUN"
}
install() {
  local args
  mapfile -d '' -t args < <(install_args "$@")
  on_client "${args[@]}" <<<"$INSTALL_SH"
}

# A lockfile in one form for every registry: the registry's URL (a tarball's host) replaced. bun
# writes a tarball's URL only for a registry other than the default, and "" for the default.
normal_lock() { # <client> <run>: prints the normalised lockfile
  on_client "$E2E_CLIENT_DIR" "$1" "$2" "$E2E_NPM_PORT" <<'EOF'
set -eu
dir=$HOME/$1/runs/$3/$2 port=$4
cd "$dir"
case $2 in
npm) jq -S '.packages | with_entries(.value |= {version, resolved, integrity, optional, os, cpu})' package-lock.json ;;
pnpm) cat pnpm-lock.yaml ;;
yarn1 | berry) cat yarn.lock ;;
bun) cat bun.lock ;;
esac | sed -E "s#https?://(registry\.npmjs\.org|registry\.yarnpkg\.com|[A-Za-z0-9.-]+:$port)/#REGISTRY/#g" |
  if [ "$2" = bun ]; then sed -E 's#, "REGISTRY/[^"]*\.tgz", #, "", #'; else cat; fi
EOF
}

lock_count() { # <client> <run>: packages in the lockfile
  normal_lock "$1" "$2" | case $1 in
    npm) jq 'keys | map(select(. != "")) | length' ;;
    pnpm) awk '/^[a-z]/ { section = $1 } section == "packages:" && /^  [^ ].*:$/ { n++ } END { print n + 0 }' ;;
    yarn1) grep -c '^  resolved ' || true ;;
    berry) grep -c '^  resolution: ' || true ;;
    bun) grep -cE '^    "[^"]+": \["' || true ;;
  esac
}

for step in "$@"; do
  echo "== $step"
  case $step in
  server)
    cat >"$E2E_OUT/npm-config.toml" <<EOF
# cachedaddy npm end-to-end configuration, written by npm.sh.
[log]
format = "json"
level = "info"

[limits]
memory = "512MiB"

[admin]
address = "$E2E_ADMIN"

[shutdown]
grace = "10s"

[spool]
path = "/var/lib/$E2E_UNIT/spool"

[[listener]]
address = "0.0.0.0:$E2E_NPM_PORT"
max_connections = 512

[[cache]]
name = "npm"
type = "npm"
hosts = ["$E2E_NPM_HOST", "$E2E_SERVER_ADDR"]
upstream = "$E2E_NPM_UPSTREAM"

[blob]
type = "fs"
path = "/var/lib/$E2E_UNIT/blobs"

[metadata]
type = "redb"
path = "/var/lib/$E2E_UNIT/metadata.redb"
EOF
    sed -e "s/@USER@/$E2E_SERVICE_USER/g" \
      -e "s#/usr/local/bin/cachedaddy serve --config /etc/cachedaddy/config.toml#/usr/local/lib/$E2E_UNIT/cachedaddy serve --config /etc/$E2E_UNIT/config.toml#" \
      -e "s#/var/lib/cachedaddy#/var/lib/$E2E_UNIT#; s#StateDirectory=cachedaddy#StateDirectory=$E2E_UNIT#" \
      -e "/CAP_NET_BIND_SERVICE/d" \
      "$E2E_DIR/systemd/cachedaddy.service" >"$E2E_OUT/$E2E_UNIT.service"
    ssh -o BatchMode=yes "$E2E_SERVER" mkdir -p "$E2E_UNIT-setup"
    scp -q -o BatchMode=yes "$E2E_OUT/npm-config.toml" "$E2E_OUT/$E2E_UNIT.service" "$E2E_SERVER:$E2E_UNIT-setup/"
    on_server "$E2E_BINARY" "$E2E_SERVICE_USER" "$E2E_UNIT" <<'EOF'
set -eu
binary=$HOME/$1 user=$2 unit=$3
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo install -m 0640 -o root -g "$user" ~/"$unit"-setup/npm-config.toml "/etc/$unit/config.toml"
sudo install -m 0644 ~/"$unit"-setup/"$unit".service "/etc/systemd/system/$unit.service"
sudo systemctl daemon-reload
sudo -u "$user" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo systemctl restart "$unit.service"
EOF
    wait_ready
    echo "$E2E_UNIT is ready on :$E2E_NPM_PORT"
    ;;
  clients)
    ssh -o BatchMode=yes "$E2E_CLIENT" mkdir -p "$E2E_CLIENT_DIR"
    ssh -o BatchMode=yes "$E2E_CLIENT" mkdir -p "$E2E_CLIENT_DIR/fixture"
    scp -q -o BatchMode=yes "$E2E_NPM_PACKAGE_JSON" "$E2E_CLIENT:$E2E_CLIENT_DIR/fixture/package.json"
    on_client "$E2E_SERVER_ADDR" "$E2E_NPM_HOST" <<'EOF'
set -eu
sudo sed -i "/# cachedaddy-e2e-npm$/d" /etc/hosts
echo "$1 $2 # cachedaddy-e2e-npm" | sudo tee -a /etc/hosts >/dev/null
grep 'cachedaddy-e2e-npm$' /etc/hosts
EOF
    for client in $E2E_NPM_CLIENTS; do
      # A run that installs nothing: it fetches the pinned tools (from their own hosts).
      on_client "$E2E_CLIENT_DIR" "$client" "$(declare -f client_setup)" \
        "$E2E_NODE" "$E2E_PNPM" "$E2E_YARN1" "$E2E_BERRY" "$E2E_BUN" <<'EOF'
set -eu
eval "$3"
E2E_NODE=$4 E2E_PNPM=$5 E2E_YARN1=$6 E2E_BERRY=$7 E2E_BUN=$8
dir=$HOME/$1/tools/$2
mkdir -p "$dir" && cd "$dir"
client_setup "$2" ""
export MISE_TRUSTED_CONFIG_PATHS=$HOME/$1
mise install -q
case $2 in
npm) echo "npm $(mise exec -- npm --version)" ;;
pnpm) echo "pnpm $(mise exec -- pnpm --version)" ;;
yarn1 | berry) echo "$2 $(mise exec -- yarn --version)" ;;
bun) echo "bun $(mise exec -- bun --version)" ;;
esac
EOF
    done
    ;;
  direct)
    for client in $E2E_NPM_CLIENTS; do
      seconds=$(install "$client" direct "" cold)
      echo "$client direct: ${seconds}s, $(lock_count "$client" direct) packages"
    done
    ;;
  cold-warm)
    for client in $E2E_NPM_CLIENTS; do
      # The reference again, just before: a release published since the last one would change
      # what both resolve to.
      seconds=$(install "$client" direct "" cold)
      echo "$client direct: ${seconds}s, $(lock_count "$client" direct) packages"
      empty_cache
      t0=$(server_clock) && s0=$E2E_OUT/npm-$client-0 && npm_snapshot >"$s0"
      cold=$(install "$client" cold "$URL" cold)
      t1=$(server_clock) && s1=$E2E_OUT/npm-$client-1 && npm_snapshot >"$s1"
      warm=$(LOCK_FROM=cold install "$client" warm "$URL" warm)
      t2=$(server_clock) && s2=$E2E_OUT/npm-$client-2 && npm_snapshot >"$s2"
      # A second warm run: a client may ask for more on a frozen install than when resolving
      # (pnpm reads the packuments of other platforms' optional packages then).
      again=$(LOCK_FROM=cold install "$client" warm-again "$URL" warm)
      s3=$E2E_OUT/npm-$client-3 && npm_snapshot >"$s3"
      npm_access "$t0" "$t1" >"$E2E_OUT/npm-$client-cold-access.jsonl"
      npm_access "$t1" "$t2" >"$E2E_OUT/npm-$client-warm-access.jsonl"
      ups_cold=$(diff_count "$s0" "$s1" http_client_request_duration_seconds_count)
      ups_warm=$(diff_count "$s1" "$s2" http_client_request_duration_seconds_count)
      ups_again=$(diff_count "$s2" "$s3" http_client_request_duration_seconds_count)
      echo "$client cold: ${cold}s, $ups_cold upstream requests"; delta "$s0" "$s1"
      by_result <"$E2E_OUT/npm-$client-cold-access.jsonl" | sed 's/^/  access: /'
      echo "$client warm: ${warm}s, $ups_warm upstream requests"; delta "$s1" "$s2"
      by_result <"$E2E_OUT/npm-$client-warm-access.jsonl" | sed 's/^/  access: /'
      if [ "$ups_warm" != 0 ]; then
        echo "  asked upstream on the warm run, first ten:"
        jq -r 'select(.result == "miss") | "    \(.method) \(.path)"' "$E2E_OUT/npm-$client-warm-access.jsonl" | head -10
      fi
      echo "$client warm again: ${again}s, $ups_again upstream requests"; delta "$s2" "$s3"
      check "$([ "$ups_again" = 0 ] && echo 0 || echo 1)" "npm $client: a warm install fetches nothing upstream ($ups_warm on the first, $ups_again on the second)"
      direct=$(normal_lock "$client" direct | sha256sum)
      for run in cold warm warm-again; do
        got=$(normal_lock "$client" $run | sha256sum)
        check "$([ "$got" = "$direct" ] && echo 0 || echo 1)" "npm $client: the $run lockfile matches the direct one"
        if [ "$got" != "$direct" ]; then
          diff <(normal_lock "$client" direct) <(normal_lock "$client" $run) | head -20 || true
        fi
      done
    done
    ;;
  parallel)
    empty_cache
    before=$E2E_OUT/npm-parallel-0 && npm_snapshot >"$before"
    t0=$(server_clock)
    start=$(date +%s.%N)
    # One SSH session starts them all (sshd refuses many at once), each its own npm cache.
    mapfile -d '' -t args < <(LOCK_FROM=direct install_args npm parallel "$URL" warm)
    on_client "$E2E_NPM_PARALLEL" "$E2E_NPM_PARALLEL_NODE_OPTIONS" "$INSTALL_SH" "${args[@]}" \
      <<'EOF' >"$E2E_OUT/npm-parallel.times"
n=$1 script=$3; export NODE_OPTIONS=$2; shift 3
for i in $(seq 1 "$n"); do
  set -- "${@:1:2}" "parallel-$i" "${@:4}"
  ( if t=$(bash -c "$script" install "$@"); then echo "$t"; else echo failed; fi ) &
done
wait
EOF
    failed=$(grep -c failed "$E2E_OUT/npm-parallel.times" || true)
    end=$(date +%s.%N)
    after=$E2E_OUT/npm-parallel-1 && npm_snapshot >"$after"
    npm_access "$t0" "$(server_clock)" >"$E2E_OUT/npm-parallel-access.jsonl"
    distinct=$(jq -r 'select(.result != null) | .path' "$E2E_OUT/npm-parallel-access.jsonl" | sort -u | wc -l)
    requests=$(wc -l <"$E2E_OUT/npm-parallel-access.jsonl")
    ups=$(diff_count "$before" "$after" http_client_request_duration_seconds_count)
    echo "$E2E_NPM_PARALLEL parallel npm ci: $(echo "$end - $start" | bc)s in all, $failed failed;" \
      "$requests requests for $distinct distinct paths; $ups upstream requests"
    grep -v failed "$E2E_OUT/npm-parallel.times" | sort -n | awk '{ t[NR] = $1 } END { printf "  each: min %.1fs, median %.1fs, max %.1fs\n", t[1], t[int((NR + 1) / 2)], t[NR] }'
    delta "$before" "$after"
    by_result <"$E2E_OUT/npm-parallel-access.jsonl"
    check "$failed" "npm parallel: every npm ci succeeded"
    check "$([ "$ups" = "$distinct" ] && echo 0 || echo 1)" "npm parallel: one upstream fetch per distinct object ($ups for $distinct)"
    ;;
  extras)
    on_client "$URL" "$URL_BY_ADDRESS" "$E2E_CLIENT_DIR" <<'EOF' | tee "$E2E_OUT/npm-extras.txt"
set -u
url=$1 by_address=$2 root=$HOME/$3
cd "$root/tools/npm"
export MISE_TRUSTED_CONFIG_PATHS=$root
# Every command reads /dev/null: the rest of this script is on standard input.
npm() { mise exec -- npm --registry "$url/" --cache "$root/caches/extras" "$@" </dev/null; }
pass() { if "$@" >/dev/null 2>&1; then echo "PASS $label"; else echo "FAIL $label"; fi; }
label="npm view of a full packument (typescript)"; pass npm view typescript time.modified
label="npm view of a scoped package"; pass npm view @types/node dist-tags.latest
label="npm dist-tag ls of a scoped package"; pass npm dist-tag ls @babel/core
label="npm search"; pass npm search --searchlimit 3 react
label="npm ping"; pass npm ping
label="npm audit (bulk advisories, passed through)"
( cd "$root/runs/direct/npm" && mise exec -- npm audit --registry "$url/" --json </dev/null >"$root/audit.json" 2>/dev/null
  status=$?; jq -e '.auditReportVersion == 2' "$root/audit.json" >/dev/null && echo "PASS $label (exit $status)" || echo "FAIL $label" )
label="npm publish is refused with 405 (read-only)"
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -d '{}' "$url/cachedaddy-e2e-npm")
[ "$code" = 405 ] && echo "PASS $label" || echo "FAIL $label ($code)"
label="npm whoami is refused with 404"
code=$(curl -s -o /dev/null -w '%{http_code}' "$url/-/whoami")
[ "$code" = 404 ] && echo "PASS $label" || echo "FAIL $label ($code)"
label="the alias by address names itself in tarball URLs"
tarball=$(curl -fsS -H 'accept: application/vnd.npm.install-v1+json' "$by_address/@types%2Fnode" | jq -r '.versions | to_entries | last | .value.dist.tarball')
case $tarball in "$by_address/@types/node/-/"*) echo "PASS $label";; *) echo "FAIL $label ($tarball)";; esac
label="the abbreviated and the full packument are different documents, Vary: Accept"
corgi=$(curl -fsS -H 'accept: application/vnd.npm.install-v1+json' "$url/react" | jq -r 'has("readme")')
full=$(curl -fsS -D "$root/full.headers" "$url/react" | jq -r 'has("readme")')
grep -qi '^vary: accept' "$root/full.headers" && [ "$corgi/$full" = false/true ] && echo "PASS $label" || echo "FAIL $label ($corgi/$full)"
label="a tarball's bytes are the registry's (sha512 = dist.integrity)"
meta=$(curl -fsS "$url/react/19.3.1")
integrity=$(echo "$meta" | jq -r .dist.integrity)
got="sha512-$(curl -fsS "$(echo "$meta" | jq -r .dist.tarball)" | openssl dgst -sha512 -binary | base64 -w0)"
[ "$got" = "$integrity" ] && echo "PASS $label" || echo "FAIL $label ($got != $integrity)"
EOF
    grep -E '^(PASS|FAIL)' "$E2E_OUT/npm-extras.txt" >>"$E2E_OUT/checks.txt"
    ;;
  cleanup)
    on_server "$E2E_UNIT" <<'EOF'
set -eu
unit=$1
sudo systemctl disable --now "$unit.service" 2>/dev/null || true
sudo rm -f "/etc/systemd/system/$unit.service" "/etc/$unit/config.toml" "/usr/local/lib/$unit/cachedaddy"
sudo systemctl daemon-reload
for dir in "/etc/$unit" "/usr/local/lib/$unit"; do if [ -d "$dir" ]; then sudo rmdir "$dir"; fi; done
if sudo test -d "/var/lib/$unit"; then sudo rm -r --one-file-system "/var/lib/$unit"; fi
systemctl is-active "$unit.service" || true
EOF
    on_client <<<'sudo sed -i "/# cachedaddy-e2e-npm$/d" /etc/hosts'
    # The installs and their npm caches (about 17 GB after every step): the tools stay.
    on_client "$E2E_CLIENT_DIR" <<'EOF'
for dir in "$HOME/$1/runs" "$HOME/$1/caches"; do
  if [ -d "$dir" ]; then chmod -R u+w "$dir" && rm -r -- "$dir"; fi
done
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "npm: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;
  *) echo "unknown step $step" >&2; exit 1 ;;
  esac
done
