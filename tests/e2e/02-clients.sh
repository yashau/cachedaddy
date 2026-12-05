#!/usr/bin/env bash
# Test 2: real clients through the caches, cold then warm.
#   mise: `mise install` of a few GitHub-hosted tools from a throwaway config, with
#         MISE_URL_REPLACEMENTS pointing GitHub release downloads (and mise's version host) at
#         the caches; fresh data and cache directories per run, so each run downloads.
#   Playwright: `npx playwright install <browsers>` (E2E_PLAYWRIGHT_BROWSERS, chromium by
#         default) with PLAYWRIGHT_DOWNLOAD_HOST at the cache, into a fresh browsers directory
#         per run.
# The warm run must take every byte from the cache: no upstream bytes, only hits (and
# remembered 404s, `negative`).
# Needs mise and node (npx) on the client. Usage: 02-clients.sh [mise|playwright]...
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

PLAYWRIGHT_VERSION=${E2E_PLAYWRIGHT_VERSION:-1.65.1}
# What `playwright install` installs: browser names, space-separated (`chromium firefox webkit`).
PLAYWRIGHT_BROWSERS=${E2E_PLAYWRIGHT_BROWSERS:-chromium}
# The platform Playwright downloads for, when an older release does not know the client's
# (`ubuntu24.04-x64`); empty: its own detection.
PLAYWRIGHT_HOST_PLATFORM=${E2E_PLAYWRIGHT_HOST_PLATFORM:-}
# Tools mise installs, as mise.toml [tools] lines.
MISE_TOOLS=${E2E_MISE_TOOLS:-'"github:BurntSushi/ripgrep" = "14.1.0"
"github:sharkdp/fd" = "10.1.0"
"aqua:jqlang/jq" = "1.7.1"
"aqua:cli/cli" = "2.59.0"'}

run_mise() { # <run name>
  on_client "$E2E_CLIENT_DIR/02/mise" "$1" "$E2E_HOST_GITHUB" "$E2E_HOST_MISE" "$E2E_SCHEME" "$MISE_TOOLS" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 gh=$3 mv=$4 scheme=$5 tools=$6
mkdir -p "$base/project"
printf '[tools]\n%s\n' "$tools" >"$base/project/mise.toml"
data=$base/$run-data cache=$base/$run-cache
mkdir -p "$data" "$cache"
export MISE_DATA_DIR=$data MISE_CACHE_DIR=$cache MISE_STATE_DIR=$base/$run-state
# Only this config: not the user's global one (its tools would be installed too).
: >"$base/global.toml"
export MISE_GLOBAL_CONFIG_FILE=$base/global.toml MISE_CEILING_PATHS=$base
export MISE_URL_REPLACEMENTS="{\"regex:^https://github\\\\.com/([^/]+/[^/]+/releases/download/)\": \"$scheme://$gh/\$1\", \"regex:^https://mise-versions\\\\.jdx\\\\.dev/\": \"$scheme://$mv/\"}"
cd "$base/project"
mise trust -q "$base/project/mise.toml"
start=$(date +%s.%N)
mise install --jobs 4 >"$base/$run.log" 2>&1 || { tail -20 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
printf 'mise %s: %.2f s\n' "$run" "$(echo "$end - $start" | bc)"
mise ls --current 2>/dev/null | sed 's/^/  /'
EOF
}

run_playwright() { # <run name>
  on_client "$E2E_CLIENT_DIR/02/playwright" "$1" "$E2E_HOST_PLAYWRIGHT" "$E2E_SCHEME" "$PLAYWRIGHT_VERSION" "$PLAYWRIGHT_BROWSERS" "$PLAYWRIGHT_HOST_PLATFORM" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 host=$3 scheme=$4 version=$5 browsers=$6 platform=$7
mkdir -p "$base/project"
cd "$base/project"
[ -d node_modules/playwright ] || { npm init -y >/dev/null; npm install --no-audit --no-fund "playwright@$version" >/dev/null 2>&1; }
export PLAYWRIGHT_BROWSERS_PATH=$base/$run-browsers PLAYWRIGHT_DOWNLOAD_HOST=$scheme://$host
[ -z "$platform" ] || export PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=$platform
# Node has its own CA store: trust the system's too (the test certificate is in it).
export NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt
start=$(date +%s.%N)
# shellcheck disable=SC2086 # one word per browser
npx playwright install $browsers >"$base/$run.log" 2>&1 || { tail -20 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
printf 'playwright %s: %.2f s\n' "$run" "$(echo "$end - $start" | bc)"
grep -i 'downloaded\|from http' "$base/$run.log" | sed 's/^/  /' || true
du -sh "$PLAYWRIGHT_BROWSERS_PATH" | sed 's/^/  /'
EOF
}

out=$E2E_OUT/02-clients.txt
for client in "${@:-mise playwright}"; do
  for client1 in $client; do
    for run in cold warm; do
      before=$(mktemp -p "$E2E_OUT"); after=$(mktemp -p "$E2E_OUT")
      snapshot >"$before"; since=$(server_now)
      "run_$client1" "$run-$(date +%s)" | tee -a "$out"
      sleep 1
      snapshot >"$after"
      { echo "  counters:"; delta "$before" "$after"
        echo "  access results:"; access_since "$since" | by_result | sed 's/^/    /'; } | tee -a "$out"
      if [ "$run" = warm ]; then
        up=$(awk '$1 == "cachedaddy_upstream_bytes_bytes_total" {print $2}' "$after")
        up0=$(awk '$1 == "cachedaddy_upstream_bytes_bytes_total" {print $2}' "$before")
        misses=$(access_since "$since" | jq -r 'select(.result != "hit" and .result != "negative") | .result' | wc -l)
        check "$([ "$up" = "$up0" ] && [ "$misses" = 0 ]; echo $?)" \
          "$client1 warm: upstream bytes +$((up - up0)), requests not answered from the cache $misses"
      fi
      rm -f "$before" "$after"
    done
  done
done
