#!/usr/bin/env bash
# Warm PyPI hits by kind of path, against npm hits of the same sizes and Composer's dist mirror
# (planned from a package's metadata, as PyPI's legacy URLs are from a project page): where a hit's time goes
# (time to first byte against the whole transfer, which an access line's `duration_ms` measures), and how many
# hits a CPU-second serves. Real upstreams (pypi.org, registry.npmjs.org, Packagist and GitHub's
# codeload), so the client and the server need the internet for `prime`; every measured request is
# a hit.
#
# Its own instance: unit E2E_UNIT (default cachedaddy-pypihits), configuration /etc/<unit>, data
# /var/lib/<unit>, plain HTTP on LOAD_PYPIHITS_PORT, limited to the CPUs in LOAD_PYPIHITS_CPUS
# (four by default, the size of machine the targets are set for). Two caches: `pypi` (pypi.org,
# `index_paths = ["/simple", "/index"]`, `legacy_files = ["project"]`, as a site moving from
# another proxy runs it) at pypi.<LOAD_PYPIHITS_DOMAIN>, `npm` at npm.<domain> and `composer`
# (Packagist) at composer.<domain>; the client's /etc/hosts names all three. Steps, each runnable
# alone:
#   server    writes the configuration and starts the unit on an empty store
#   prime     finds each case's URL (the files from the project's JSON page, as the cache
#             rewrote it) and fetches every case twice, so each is a hit with its codings derived
#   hits      per case, LOAD_PYPIHITS_N requests one after another on one connection: time to
#             first byte and total (p50, p90), the bytes, and each answer's `Cache-Status` counted;
#             then LOAD_PYPIHITS_STREAMS connections at once for LOAD_PYPIHITS_SECONDS: requests
#             per second and per CPU-second of the unit (its cgroup's CPU time)
#   clients   pip and uv, each with no cache of its own, warm: `pip download` and `uv pip install`
#             of LOAD_PYPIHITS_PROJECTS from the index, and `uv pip install` of a requirements
#             file naming the same wheels at their legacy URLs (`/index/<project>/<file>`)
#   profile   a CPU profile (profile.sh) of the unit under LOAD_PYPIHITS_PROFILE_CASE's hits;
#             run the load with E2E_BINARY=cachedaddy/target/profiling/cachedaddy
#   clean     stops and uninstalls the unit, removes the client's files and /etc/hosts line
# Usage: pypi-hits.sh server prime hits clients profile clean
#
# The cases (name, cache, path, Accept, Accept-Encoding) are the project pages of a big project
# (LOAD_PYPIHITS_BIG) and a small one (LOAD_PYPIHITS_SMALL), HTML and JSON, plain, gzip and
# zstd; a wheel's `.metadata`; the small project's wheel and a big wheel (LOAD_PYPIHITS_WHEEL's);
# the same wheel and `.metadata` at their legacy URLs below `/index`; and npm's packuments of a
# big package and a small one, and a tarball; Composer's metadata of LOAD_PYPIHITS_COMPOSER
# (gzip) and the dist archive of its newest version through the mirror. results.txt has the table; results.jsonl one object
# per case: {"case", "phase": "hits", "bytes", "ttfb_p50_ms", "ttfb_p90_ms", "total_p50_ms",
# "total_p90_ms", "results"} and {"case", "phase": "throughput", "requests",
# "seconds", "req_per_s", "cpu_seconds", "req_per_cpu_s", "not_200"}; and per client run
# {"phase": "clients", "client", "seconds"}. cases.txt lists the URLs measured.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-pypihits}
LOAD_PYPIHITS_ADMIN=${LOAD_PYPIHITS_ADMIN:-127.0.0.1:28310}
export E2E_ADMIN=$LOAD_PYPIHITS_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${LOAD_PYPIHITS_PORT:-18310}
CPUS=${LOAD_PYPIHITS_CPUS:-4-7}
DOMAIN=${LOAD_PYPIHITS_DOMAIN:-pypihits.example.test}
CLIENT_DIR=${LOAD_PYPIHITS_CLIENT_DIR:-load-pypihits}
BIG=${LOAD_PYPIHITS_BIG:-boto3}
SMALL=${LOAD_PYPIHITS_SMALL:-six}
WHEEL=${LOAD_PYPIHITS_WHEEL:-numpy} # its newest manylinux x86-64 wheel for CPython 3.13
NPM_BIG=${LOAD_PYPIHITS_NPM_BIG:-aws-sdk}
NPM_SMALL=${LOAD_PYPIHITS_NPM_SMALL:-left-pad}
COMPOSER_PACKAGE=${LOAD_PYPIHITS_COMPOSER:-symfony/console}
PROJECTS=${LOAD_PYPIHITS_PROJECTS:-boto3 numpy six requests}
N=${LOAD_PYPIHITS_N:-50}
STREAMS=${LOAD_PYPIHITS_STREAMS:-8}
SECONDS_EACH=${LOAD_PYPIHITS_SECONDS:-10}
PROFILE_CASE=${LOAD_PYPIHITS_PROFILE_CASE:-legacy-big-whl}
PYPI=pypi.$DOMAIN
NPM=npm.$DOMAIN
COMPOSER=composer.$DOMAIN
BASE=http://$PYPI:$PORT
JSON_ACCEPT=application/vnd.pypi.simple.v1+json
CASES=$LOAD_RUN/cases.txt

server() {
  on_server "$E2E_UNIT" "$PORT" "$LOAD_PYPIHITS_ADMIN" "$BINARY" "$CPUS" "$PYPI" "$NPM" "$COMPOSER" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 binary=$4 cpus=$5 pypi=$6 npm=$7 composer=$8
data=/var/lib/$unit conf=/etc/$unit
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if sudo test -d "$data"; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" "$data" "$conf"
cat >"$conf/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$pypi"]
index_paths = ["/simple", "/index"]
legacy_files = ["project"]

[[cache]]
name = "npm"
type = "npm"
hosts = ["$npm"]

[[cache]]
name = "composer"
type = "composer"
hosts = ["$composer"]

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p AllowedCPUs="$cpus" \
  -p LimitNOFILE=65536 -p LogRateLimitIntervalSec=0 "$HOME/$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
  on_server "$E2E_UNIT" <<<'cat "/etc/$1/config.toml"' >"$LOAD_RUN/config.toml"
  on_client "$E2E_SERVER_ADDR" "$PYPI" "$NPM" "$COMPOSER" "$CLIENT_DIR" <<'EOF'
set -eu
sudo sed -i "/# cachedaddy-pypihits$/d" /etc/hosts
echo "$1 $2 $3 $4 # cachedaddy-pypihits" | sudo tee -a /etc/hosts >/dev/null
mkdir -p "$HOME/$5"
EOF
  log "server: $E2E_UNIT on :$PORT, CPUs $CPUS; $PYPI, $NPM and $COMPOSER"
}

# The JSON page of a project as the cache serves it.
page_json() { on_client "$BASE/simple/$1/" "$JSON_ACCEPT" <<<'curl -fsS -H "Accept: $2" "$1"'; }

# Writes cases.txt: `<name> <cache host> <path> <accept or -> <accept-encoding or ->` per line.
discover() {
  local big small wheel big_whl small_whl wheel_whl
  big=$(page_json "$BIG") small=$(page_json "$SMALL") wheel=$(page_json "$WHEEL")
  # The newest file of each kind, by upload time: its URL as the cache rewrote it, and its name.
  newest() { jq -r --arg re "$1" '[.files[] | select(.filename | test($re))] | sort_by(."upload-time") | last | .url | sub("#.*$"; "")'; }
  big_whl=$(newest 'py3-none-any\.whl$' <<<"$big")
  small_whl=$(newest 'none-any\.whl$' <<<"$small")
  wheel_whl=$(newest 'cp313-cp313-manylinux.*x86_64\.whl$' <<<"$wheel")
  for url in "$big_whl" "$small_whl" "$wheel_whl"; do
    [ -n "$url" ] && [ "$url" != null ] || { echo "no wheel found on a page" >&2; return 1; }
  done
  local p=${big_whl#"$BASE"} s=${small_whl#"$BASE"} w=${wheel_whl#"$BASE"}
  # The Composer package's newest version (the metadata's first): its dist mirror URL, as
  # Composer forms it.
  local dist
  dist=$(on_client "http://$COMPOSER:$PORT/p2/$COMPOSER_PACKAGE.json" <<<'curl -fsS --compressed "$1"' |
    jq -r --arg p "$COMPOSER_PACKAGE" '.packages[$p][0] | "/dists/\($p)/\(.version_normalized)/\(.dist.reference).\(.dist.type)"')
  [ -n "$dist" ] && [ "$dist" != null ] || { echo "no dist found for $COMPOSER_PACKAGE" >&2; return 1; }
  {
    for enc in - gzip zstd; do
      echo "page-big-html-$enc $PYPI /simple/$BIG/ text/html $enc"
      echo "page-big-json-$enc $PYPI /simple/$BIG/ $JSON_ACCEPT $enc"
    done
    echo "page-small-html-gzip $PYPI /simple/$SMALL/ text/html gzip"
    echo "page-small-json-gzip $PYPI /simple/$SMALL/ $JSON_ACCEPT gzip"
    echo "metadata $PYPI $p.metadata - -"
    echo "small-whl $PYPI $s - -"
    echo "big-whl $PYPI $w - -"
    echo "legacy-small-whl $PYPI /index/$SMALL/${s##*/} - -"
    echo "legacy-big-whl $PYPI /index/$BIG/${p##*/} - -"
    echo "legacy-big-metadata $PYPI /index/$BIG/${p##*/}.metadata - -"
    echo "legacy-numpy-whl $PYPI /index/$WHEEL/${w##*/} - -"
    echo "npm-big-gzip $NPM /$NPM_BIG application/json gzip"
    echo "npm-small-gzip $NPM /$NPM_SMALL application/json gzip"
    echo "npm-tgz $NPM /$NPM_SMALL/-/$NPM_SMALL-1.3.0.tgz - -"
    echo "composer-p2-gzip $COMPOSER /p2/$COMPOSER_PACKAGE.json application/json gzip"
    echo "composer-dist $COMPOSER $dist - -"
  } >"$CASES"
}

# Runs one case's requests on the client: `<n> <streams> <seconds>`; prints one line per request,
# `<bytes> <status> <ttfb s> <total s>`, then `elapsed <seconds>`.
client_case() { # <case line> <mode: seq|par>
  local name host path accept enc
  read -r name host path accept enc <<<"$1"
  on_client "$host" "$PORT" "$path" "$accept" "$enc" "$2" "$N" "$STREAMS" "$SECONDS_EACH" "$CLIENT_DIR" <<'EOF'
set -eu
cd "$HOME/${10}"
opts=(-sS -w '%{size_download} %{http_code} %{time_starttransfer} %{time_total} %header{cache-status}\n')
[ "$4" = - ] || opts+=(-H "Accept: $4")
[ "$5" = - ] || opts+=(-H "Accept-Encoding: $5")
url=http://$1:$2$3
if [ "$6" = seq ]; then
  for _ in $(seq "$7"); do printf 'url = "%s"\noutput = "/dev/null"\n' "$url"; done > urls.seq
  curl "${opts[@]}" -K urls.seq
  rm -f urls.seq
else
  # Each stream a curl reusing its connection, until the time is up.
  for _ in $(seq 10); do printf 'url = "%s"\noutput = "/dev/null"\n' "$url"; done > urls.par
  start=$(date +%s.%N); end=$(awk -v s="$start" -v d="$9" 'BEGIN { printf "%.3f", s + d }')
  for w in $(seq "$8"); do
    (while awk -v e="$end" -v n="$(date +%s.%N)" 'BEGIN { exit !(n < e) }'; do curl "${opts[@]}" -K urls.par; done) > "out.$w" &
  done
  wait
  cat out.*
  echo "elapsed $(awk -v s="$start" -v n="$(date +%s.%N)" 'BEGIN { printf "%.3f", n - s }')"
  rm -f out.* urls.par
fi
EOF
}

# The unit's cgroup CPU time, in µs.
unit_cpu() {
  on_server "$E2E_UNIT" <<<'awk "/^usage_usec/ { print \$2 }" "/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$1")/cpu.stat"'
}

prime() {
  local t0=$SECONDS line N=2
  discover
  while read -r line; do
    client_case "$line" seq >/dev/null
  done <"$CASES"
  log "prime: $(wc -l <"$CASES") cases fetched twice in $((SECONDS - t0)) s (URLs in cases.txt)"
}

# Percentile of a sorted column of numbers (seconds) in ms.
pct_ms() { # <percent> < sorted numbers
  awk -v p="$1" '{ v[NR] = $1 } END { if (NR == 0) { print 0; exit } i = int(NR * p / 100 + 0.999999); if (i < 1) i = 1; printf "%.2f", v[i] * 1000 }'
}

hits() {
  [ -s "$CASES" ] || discover
  log "$(printf '%-22s %10s %9s %9s %9s %9s %9s %11s  %s' case bytes ttfb-p50 ttfb-p90 total-p50 total-p90 req/s req/cpu-s results)"
  local line name out bytes results cpu0 cpu1 par
  while read -r line; do
    read -r name _ <<<"$line"
    client_case "$line" seq >/dev/null # unmeasured: the page cache, the allocator
    out=$(client_case "$line" seq)
    bytes=$(awk '{ print $1; exit }' <<<"$out")
    # What the server says it did (`Cache-Status`), per request.
    results=$(awk '{ $1 = $2 = $3 = $4 = ""; sub(/^ +/, ""); sub(/^cachedaddy; */, ""); print ($0 == "" ? "none" : $0) }' <<<"$out" |
      sort | uniq -c | awk '{ c = $1; $1 = ""; sub(/^ /, ""); printf "%s%s:%s", sep, $0, c; sep = "," }')
    local tp50 tp90 tt50 tt90
    tp50=$(awk '{ print $3 }' <<<"$out" | sort -g | pct_ms 50)
    tp90=$(awk '{ print $3 }' <<<"$out" | sort -g | pct_ms 90)
    tt50=$(awk '{ print $4 }' <<<"$out" | sort -g | pct_ms 50)
    tt90=$(awk '{ print $4 }' <<<"$out" | sort -g | pct_ms 90)
    result "{\"case\":\"$name\",\"phase\":\"hits\",\"bytes\":${bytes:-0},\"ttfb_p50_ms\":$tp50,\"ttfb_p90_ms\":$tp90,\"total_p50_ms\":$tt50,\"total_p90_ms\":$tt90,\"results\":\"$results\"}"
    cpu0=$(unit_cpu)
    par=$(client_case "$line" par)
    cpu1=$(unit_cpu)
    local summary
    summary=$(awk -v c0="$cpu0" -v c1="$cpu1" '
      $1 == "elapsed" { s = $2; next } { n++; if ($2 != 200) bad++ }
      END { cpu = (c1 - c0) / 1e6; if (cpu <= 0) cpu = 1e-6
        printf "{\"requests\":%d,\"seconds\":%s,\"req_per_s\":%.0f,\"cpu_seconds\":%.3f,\"req_per_cpu_s\":%.0f,\"not_200\":%d}", n, s, n / s, cpu, n / cpu, bad + 0 }' <<<"$par")
    result "$(jq -c --arg c "$name" '{case: $c, phase: "throughput"} + .' <<<"$summary")"
    log "$(printf '%-22s %10s %9s %9s %9s %9s %9s %11s  %s' "$name" "$bytes" "$tp50" "$tp90" "$tt50" "$tt90" \
      "$(jq -r .req_per_s <<<"$summary")" "$(jq -r .req_per_cpu_s <<<"$summary")" "$results$(jq -r 'if .not_200 > 0 then " \(.not_200) not 200" else "" end' <<<"$summary")")"
  done <"$CASES"
}

clients() {
  [ -s "$CASES" ] || discover
  local legacy=() project wheel name
  # The legacy URL of each project's newest wheel for CPython 3.13 on x86-64 Linux, or pure.
  for project in $PROJECTS; do
    wheel=$(page_json "$project" | jq -r '[.files[] | select(.filename | test("(py3-none-any|cp313-cp313-manylinux[^-]*x86_64)\\.whl$"))] | sort_by(."upload-time") | last | .filename')
    name=$(sed 's/-.*//' <<<"$wheel")
    legacy+=("$name @ $BASE/index/$project/$wheel")
  done
  printf '%s\n' "${legacy[@]}" >"$LOAD_RUN/legacy-requirements.txt"
  ssh -o BatchMode=yes "$E2E_CLIENT" "cat > $CLIENT_DIR/legacy.txt" <"$LOAD_RUN/legacy-requirements.txt"
  local run client seconds
  for run in 1 2 3; do
    for client in pip-download uv-index uv-legacy; do
      seconds=$(on_client "$BASE" "$CLIENT_DIR" "$PROJECTS" "$client" "$PYPI" <<'EOF'
set -eu
export PATH=$HOME/.local/share/mise/shims:$PATH
cd "$HOME/$2"
[ -d venv ] || uv venv -q --python 3.13 venv
rm -rf -- dl && mkdir dl
start=$(date +%s.%N)
case $4 in
  pip-download) venv/bin/python -m pip --version >/dev/null 2>&1 || uv pip install -q --python venv/bin/python pip
    venv/bin/python -m pip download -q --no-cache-dir --no-deps --trusted-host "$5" --index-url "$1/simple" -d dl $3 ;;
  uv-index) uv pip install -q --no-cache --reinstall --no-deps --python venv/bin/python --index-url "$1/simple" $3 ;;
  uv-legacy) uv pip install -q --no-cache --reinstall --no-deps --python venv/bin/python -r legacy.txt ;;
esac
awk -v s="$start" -v n="$(date +%s.%N)" 'BEGIN { printf "%.3f\n", n - s }'
EOF
)
      result "{\"phase\":\"clients\",\"client\":\"$client\",\"run\":$run,\"seconds\":$seconds}"
      log "clients: $client run $run: $seconds s"
    done
  done
}

profile() {
  [ -s "$CASES" ] || discover
  local line name host path accept enc url opts=""
  line=$(awk -v c="$PROFILE_CASE" '$1 == c' "$CASES")
  [ -n "$line" ] || { echo "no case $PROFILE_CASE" >&2; return 1; }
  read -r name host path accept enc <<<"$line"
  [ "$accept" = - ] || opts="-H 'Accept: $accept'"
  [ "$enc" = - ] || opts="$opts -H 'Accept-Encoding: $enc'"
  url="http://$host:$PORT$path"
  E2E_UNIT=$E2E_UNIT LOAD_RUN=$LOAD_RUN "$LOAD_DIR/profile.sh" "profile-$name" \
    "for w in \$(seq $STREAMS); do (end=\$((\$(date +%s) + \${LOAD_PROFILE_SECONDS:-15} + 2)); while [ \$(date +%s) -lt \$end ]; do curl -s -o /dev/null $opts '$url'; done) & done; wait"
}

clean() {
  uninstall_unit "$E2E_UNIT"
  on_client "$CLIENT_DIR" <<'EOF'
sudo sed -i "/# cachedaddy-pypihits$/d" /etc/hosts
if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "${HOME:?}/$1"; fi
EOF
  log "clean: $E2E_UNIT uninstalled, the client's files removed"
}

[ $# -gt 0 ] || { sed -n '2,/^# Remote/p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
record_run "$@"
for step in "$@"; do
  case $step in
    server | prime | hits | clients | profile | clean) "$step" ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
