#!/usr/bin/env bash
# Test 3: coalescing. N parallel clients (default 64) ask for one cold file at once:
#   all       every client completes; one upstream fetch; identical bytes.
#   kill-half half the clients are killed mid-stream; the rest still complete.
#   kill-all  every client is killed mid-stream; the fetch still commits (the next request hits).
#   warm      the baseline: N clients for the `all` file once it is cached (run `all` first).
# Each mode needs its own cold file: E2E_COALESCE_{ALL,HALF,KILL}_PATH, paths on the github
# cache (defaults: ~125 MB Electron release assets). The server's CPU and memory are sampled
# with pidstat every second meanwhile (sysstat on the server).
# KILL_AFTER is counted from when the client starts launching; launching N curls takes a few
# seconds on a small client, and the script prints when the kill really happened.
# Usage: 03-coalesce.sh [all|kill-half|kill-all|warm]...
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

N=${E2E_COALESCE_CLIENTS:-64}
KILL_AFTER=${E2E_COALESCE_KILL_AFTER:-1.5} # seconds after the start
declare -A PATHS=(
  [all]=${E2E_COALESCE_ALL_PATH:-/electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-arm64.zip}
  [kill-half]=${E2E_COALESCE_HALF_PATH:-/electron/electron/releases/download/v44.11.6/electron-v44.11.6-linux-x64.zip}
  [kill-all]=${E2E_COALESCE_KILL_PATH:-/electron/electron/releases/download/v44.11.6/electron-v44.11.6-linux-arm64.zip}
)
PATHS[warm]=${PATHS[all]}

# On the client: start N downloads of a URL at once, each hashing what it got; kill some.
# Prints one line per client: index exit-status bytes seconds sha256.
client_run() { # <url> <n> <kill count> <kill after>
  on_client "$E2E_CLIENT_DIR/03" "$@" <<'EOF'
set -uo pipefail
dir=$HOME/$1 u=$2 n=$3 kills=$4 after=$5
mkdir -p "$dir"; rm -f "$dir"/c.*
start=$(date +%s.%N)
for i in $(seq 1 "$n"); do
  ( curl -sS -o >(sha256sum | cut -c1-64 >"$dir/c.$i.sum") -w '%{size_download}' "$u" >"$dir/c.$i.size" 2>"$dir/c.$i.err" &
    echo $! >"$dir/c.$i.pid"; wait $!
    echo $? >"$dir/c.$i.rc"; date +%s.%N >"$dir/c.$i.end" ) &
done
if [ "$kills" -gt 0 ]; then
  sleep "$after"
  # Kill the curl processes of the first $kills clients at once (their exit status is 137).
  kill -KILL $(for i in $(seq 1 "$kills"); do cat "$dir/c.$i.pid"; done) 2>/dev/null
  echo "killed $kills clients at $(echo "$(date +%s.%N) - $start" | bc) s" >&2
fi
wait
sleep 0.5 # the sha256sum process substitutions finish after curl
for i in $(seq 1 "$n"); do
  printf '%s %s %s %.3f %s\n' "$i" "$(cat "$dir/c.$i.rc")" "$(cat "$dir/c.$i.size")" \
    "$(echo "$(cat "$dir/c.$i.end") - $start" | bc)" "$(cat "$dir/c.$i.sum" 2>/dev/null || echo -)"
done
EOF
}

# The unit's own process: `pidof cachedaddy` names every script's unit running beside it too.
sample_start() { # <file on the server>
  on_server "$1" "$E2E_UNIT" <<'EOF'
nohup pidstat -h -r -u -p "$(systemctl show -p MainPID --value "$2")" 1 >"$1" 2>&1 </dev/null &
EOF
}
sample_stop() { # <file on the server>; prints the peak RSS (KiB) and the mean and peak %CPU
  on_server "$1" <<'EOF'
pkill -INT -x pidstat; sleep 0.3
awk '/^#/ { for (i = 1; i <= NF; i++) { if ($i == "RSS") r = i - 1; if ($i == "%CPU") c = i - 1 } next }
  r && NF > r { if ($r > mr) mr = $r; s += $c; n++; if ($c > mc) mc = $c }
  END { printf "peak RSS %d KiB (%.1f MiB), CPU mean %.0f%% peak %.0f%% over %d s\n", mr, mr / 1024, s / n, mc, n }' "$1"
EOF
}

cache=github
out=$E2E_OUT/03-coalesce.txt
for mode in "${@:-all kill-half kill-all}"; do for m in $mode; do
  path=${PATHS[$m]}; u=$(url github "$path")
  kills=0; [ "$m" = kill-half ] && kills=$((N / 2)); [ "$m" = kill-all ] && kills=$N
  echo "== $m: $N clients, $kills killed after ${KILL_AFTER}s, $u" | tee -a "$out"
  before=$(mktemp -p "$E2E_OUT"); after=$(mktemp -p "$E2E_OUT")
  snapshot 'cache="github"' >"$before"; since=$(server_now)
  sample_start "e2e-pidstat-$m.txt"
  rows=$(client_run "$u" "$N" "$kills" "$KILL_AFTER")
  if [ "$m" = kill-all ]; then
    # The fetch runs on with no client (no request may join it, so nothing asks the cache):
    # wait until its upstream bytes stop growing, then for the commit.
    last=-1
    for _ in $(seq 1 120); do
      got=$(metrics | metric_sum cachedaddy_upstream_bytes_bytes_total "cache=\"$cache\"")
      [ "$got" = "$last" ] && break
      echo "  upstream bytes after the kill: $got" | tee -a "$out"; last=$got; sleep 2
    done
    sleep 3
  fi
  sample_stop "e2e-pidstat-$m.txt" | tee -a "$out"
  printf '%s\n' "$rows" >"$E2E_OUT/03-$m-clients.txt"
  ok=$(awk '$2 == 0' <<<"$rows" | wc -l)
  sums=$(awk '$2 == 0 {print $5}' <<<"$rows" | sort -u)
  times=$(awk '$2 == 0 {print $4}' <<<"$rows" | sort -n | awk '{a[NR]=$1} END {if (NR) printf "first %.2f s, median %.2f s, last %.2f s", a[1], a[int((NR+1)/2)], a[NR]}')
  echo "completed $ok of $N ($times); distinct sha256 among them: $(wc -w <<<"$sums") $sums" | tee -a "$out"
  if [ "$m" = kill-all ]; then
    # shellcheck disable=SC2016 # expanded on the client
    hit=$(on_client "$u" <<<'curl -sS -o /dev/null -w "%{http_code} %{size_download}" "$1"')
    echo "next request after the kill: $hit" | tee -a "$out"
  fi
  snapshot 'cache="github"' >"$after"
  delta "$before" "$after" | tee -a "$out"
  echo "access results:" | tee -a "$out"
  access_since "$since" | jq -r '"\(.result) complete=\(.complete)"' | sort | uniq -c | tee -a "$out"
  hops=$(( $(awk '$1=="http_client_request_duration_seconds_count"{print $2}' "$after") - $(awk '$1=="http_client_request_duration_seconds_count"{print $2}' "$before") ))
  misses=$(access_since "$since" | jq -r 'select(.result == "miss") | .path' | wc -l)
  case $m in
    all) check "$([ "$ok" = "$N" ] && [ "$(wc -w <<<"$sums")" = 1 ] && [ "$misses" = 1 ]; echo $?)" \
      "coalesce all: $ok/$N complete, one sha256, $misses miss, $hops upstream hops" ;;
    # The request that started the fetch may be among the killed ones, gone before the head:
    # its line is then `client_gone` and no line says `miss`. One fetch either way: what came
    # from upstream is one copy (plus the redirects and the release's JSON).
    kill-half)
      upstream=$(( $(awk '$1=="cachedaddy_upstream_bytes_bytes_total"{print $2}' "$after") - $(awk '$1=="cachedaddy_upstream_bytes_bytes_total"{print $2}' "$before") ))
      size=$(awk '$2 == 0 { print $3; exit }' <<<"$rows")
      check "$([ "$ok" = $((N - kills)) ] && [ "$(wc -w <<<"$sums")" = 1 ] && [ "$misses" -le 1 ] &&
        [ "$upstream" -lt $((size + size / 10)) ]; echo $?)" \
      "coalesce kill-half: $ok/$((N - kills)) survivors complete, one sha256, $misses miss, $upstream bytes from upstream for one copy of $size" ;;
    warm) check "$([ "$ok" = "$N" ] && [ "$(wc -w <<<"$sums")" = 1 ] && [ "$misses" = 0 ]; echo $?)" \
      "coalesce warm baseline: $ok/$N complete, one sha256, $misses misses" ;;
    kill-all) check "$([[ $hit == 200* ]] && access_since "$since" | jq -e -s 'last.result == "hit"' >/dev/null; echo $?)" \
      "coalesce kill-all: the fetch committed with no client; next request $hit, a hit" ;;
  esac
  rm -f "$before" "$after"
done; done
