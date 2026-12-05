#!/usr/bin/env bash
# The Go vulnerability database through the cache with the real govulncheck: the `go-vulndb`
# preset of `http` under /govulndb (govulncheck -db <cache>/govulndb). Its own unit on the
# server, so it runs beside the other e2e caches.
#   setup       installs the binary as unit E2E_GOVULNDB_UNIT with its own user, configuration
#               and data directory; plain HTTP on E2E_GOVULNDB_PORT; starts it on an empty store.
#   client      installs Go E2E_GOVULNDB_GO with mise and govulncheck E2E_GOVULNDB_VERSION, and
#               writes a small module that calls into a version of golang.org/x/text with known
#               vulnerabilities (E2E_GOVULNDB_REQUIRES), its dependencies downloaded.
#   direct      govulncheck straight against vuln.go.dev: the findings and the reports every run
#               through the cache must match.
#   fresh       restarts the unit on an empty store.
#   cold        govulncheck through the cache: its HEAD probe of index/modules.json.gz answered
#   warm        on an empty store, then the same findings and reports as direct. warm asks
#               nothing upstream.
#   paths       the API's edges with curl: the plain and gzipped forms, a missing report (404),
#               a legacy path (404, never asked upstream), a conditional GET (304 from the cache).
#   revalidate  the index and reports made stale (the unit restarted with 5-second freshness,
#               its store kept), then govulncheck again: each file revalidated with its ETag,
#               upstream answering 304, the same findings; the configuration restored.
#   parallel    on an empty store, E2E_GOVULNDB_PARALLEL govulncheck runs at once: every file
#               fetched upstream once.
#   stop        stops the unit and uninstalls it (data, configuration, binary, user); deletes
#               the client's scratch directory.
# Needs sudo on the server and mise on the client. Usage: govulndb.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_GOVULNDB_UNIT:-cachedaddy-govulndb}
E2E_ADMIN=${E2E_GOVULNDB_ADMIN:-127.0.0.1:28252}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_GOVULNDB_PORT:-18252}
HOST=${E2E_GOVULNDB_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/govulndb"
DIR=${E2E_GOVULNDB_CLIENT_DIR:-e2e-govulndb} # on the client, under its home
GO=${E2E_GOVULNDB_GO:-1.27.3}
VERSION=${E2E_GOVULNDB_VERSION:-v1.10.0}
REQUIRES=${E2E_GOVULNDB_REQUIRES:-golang.org/x/text v0.3.5}
PARALLEL=${E2E_GOVULNDB_PARALLEL:-16}
# A lock on the client that memory-heavy runs of every script share.
CLIENT_LOCK=${E2E_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of this unit so far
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

# The access lines since a time, summarised: requests by method, kind and result.
summarise() {
  jq -r '[.method, (.path | sub("^/govulndb"; "") | sub("/GO-[0-9]+-[0-9]+"; "/<id>")), .status, .result] | map(tostring) | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# One govulncheck run on the client: the module in $1/app against the database $2, the JSON
# stream kept in $1/<run>.json. Prints `TIME <s>`, then `FINDING <id>` for each vulnerability
# found and `REPORT <id> <modified>` for each report govulncheck read.
RUN='
set -uo pipefail
base=$HOME/$1 db=$2 run=$3
cd "$base/app"
export GOPATH=$base/gopath GOMODCACHE=$base/gopath/pkg/mod GOFLAGS=-mod=mod GOTOOLCHAIN=local
start=$(date +%s.%N)
mise exec -- "$base/bin/govulncheck" -db "$db" -format json ./... >"$base/$run.json" 2>"$base/$run.log"
status=$?
end=$(date +%s.%N)
if [ "$status" != 0 ]; then echo "govulncheck FAILED ($status):"; tail -5 "$base/$run.log"; exit 1; fi
printf "TIME %.1f\n" "$(echo "$end - $start" | bc)"
jq -r "select(.finding) | \"FINDING \(.finding.osv)\"" "$base/$run.json" | sort -u
jq -r "select(.osv) | \"REPORT \(.osv.id) \(.osv.modified)\"" "$base/$run.json" | sort -u
'

run() { # <db> <run>: one govulncheck run, its lines in $E2E_OUT/govulndb-<run>.txt
  printf '%s' "$RUN" | on_client "$DIR" "$1" "$2" >"$E2E_OUT/govulndb-$2.txt"
}

# Compares a run's findings and reports with the direct run's.
compare() { # run-output direct-output
  if ! diff <(grep -E '^(FINDING|REPORT)' "$1") <(grep -E '^(FINDING|REPORT)' "$2") >/dev/null; then
    echo "  differs from direct:"
    diff <(grep -E '^(FINDING|REPORT)' "$1") <(grep -E '^(FINDING|REPORT)' "$2") | sed 's/^/    /'
    return 1
  fi
  echo "  $(grep -c '^FINDING' "$1") findings ($(grep '^FINDING' "$1" | cut -d' ' -f2 | tr '\n' ' ')), $(grep -c '^REPORT' "$1") reports read, the same as direct"
  [ "$(grep -c '^FINDING' "$1")" -gt 0 ]
}

cache_block() { # [extra lines]
  printf '[[cache]]\nname = "govulndb"\ntype = "http"\nhosts = ["%s"]\npath_prefix = "/govulndb"\npreset = "go-vulndb"\n%s\n\n' "$HOST" "${1:-}"
}

# Writes the unit's configuration with the cache block given and restarts it, its store kept.
configure() { # <cache block>
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$1" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 caches=$4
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

$caches
[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo install -m 0640 -o root -g "$unit" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo -u "$unit" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
if systemctl is-active -q "$unit"; then sudo systemctl restart "$unit"; fi
EOF
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy Go vulnerability database end-to-end cache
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
    configure "$(cache_block)" || ok=1
    fresh_store || ok=1
    check "$ok" "govulndb: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$GO" "$VERSION" "$REQUIRES" <<'EOF'
set -euo pipefail
base=$HOME/$1 go=$2 version=$3 requires=$4
mkdir -p "$base/app" "$base/bin"
cd "$base"
printf '[tools]\ngo = "%s"\n' "$go" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
export GOPATH=$base/gopath GOMODCACHE=$base/gopath/pkg/mod GOTOOLCHAIN=local
GOBIN=$base/bin mise exec -- go install "golang.org/x/vuln/cmd/govulncheck@$version"
cd app
cat >main.go <<'GO'
package main

import (
	"fmt"

	"golang.org/x/text/language"
)

func main() {
	tag, err := language.Parse("en-US")
	fmt.Println(tag, err)
	tags, _, err := language.ParseAcceptLanguage("en-US,fr;q=0.8")
	fmt.Println(tags, err)
}
GO
printf 'module example.org/e2e/govulndb\n\ngo 1.22\n\nrequire %s\n' "$requires" >go.mod
GOFLAGS=-mod=mod mise exec -- go mod tidy
echo "  $(mise exec -- go version), govulncheck $version, the module requires $requires"
EOF
    check $? "govulndb: Go $GO and govulncheck $VERSION on the client"
    ;;

  direct)
    run https://vuln.go.dev direct
    ok=$?
    sed 's/^/  /' "$E2E_OUT/govulndb-direct.txt" | grep -v '^  REPORT'
    echo "  $(grep -c '^REPORT' "$E2E_OUT/govulndb-direct.txt") reports read"
    grep -q '^FINDING' "$E2E_OUT/govulndb-direct.txt" || ok=1
    check "$ok" "govulndb: govulncheck straight against vuln.go.dev finds the module's vulnerabilities"
    ;;

  fresh)
    fresh_store
    check $? "govulndb: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches)
    since=$(server_now)
    run "$BASE" "$step"
    ok=$?
    compare "$E2E_OUT/govulndb-$step.txt" "$E2E_OUT/govulndb-direct.txt" || ok=1
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    printf '  %s, upstream requests %s; requests by method, path, status and result:\n' \
      "$(grep '^TIME' "$E2E_OUT/govulndb-$step.txt")" "$((after - before))"
    summarise <<<"$lines"
    jq -e -s 'any(.[]; .method == "HEAD" and (.path | endswith("/index/modules.json.gz")) and .status == 200)' <<<"$lines" >/dev/null || ok=1
    check "$ok" "govulndb: $step govulncheck through the cache (its HEAD probe answered 200) equals direct"
    if [ "$step" = warm ]; then
      misses=$(jq -r 'select(.result != "hit") | .result' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "govulndb: warm asked nothing upstream (upstream requests $((after - before)), non-hits $misses)"
    fi
    ;;

  paths)
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$BASE" "$DIR" <<'EOF' >"$E2E_OUT/govulndb-paths.txt"
set -u
db=$1 base=$HOME/$2
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
id=$(jq -r 'select(.finding) | .finding.osv' "$base/direct.json" | head -1)
echo "gz $(code "$db/ID/$id.json.gz")"
# The gzipped report is the upstream's bytes: it unzips to the plain report.
cmp -s <(curl -s "$db/ID/$id.json.gz" | gunzip) <(curl -s --compressed "$db/ID/$id.json") && echo "same yes" || echo "same no"
echo "coding $(curl -s -D - -o /dev/null -H 'Accept-Encoding: gzip' "$db/index/db.json.gz" | grep -ci '^content-encoding')"
echo "missing $(code "$db/ID/GO-2099-9999.json.gz")"
echo "legacy $(code "$db/index.json")"
etag=$(curl -s -D - -o /dev/null "$db/index/db.json.gz" | tr -d '\r' | sed -n 's/^[Ee][Tt]ag: //p')
echo "conditional $(code -H "If-None-Match: $etag" "$db/index/db.json.gz")"
echo "slash $(code "$db//index/db.json.gz")"
EOF
    after=$(upstream_fetches)
    sed 's/^/  /' "$E2E_OUT/govulndb-paths.txt"
    lines=$(access_since "$since")
    summarise <<<"$lines"
    legacy=$(jq -r 'select(.path | endswith("/index.json")) | .result' <<<"$lines")
    echo "  legacy path's result: ${legacy:-none}, upstream requests $((after - before))"
    expect=$'gz 200\nsame yes\ncoding 0\nmissing 404\nlegacy 404\nconditional 304\nslash 200'
    [ "$(cat "$E2E_OUT/govulndb-paths.txt")" = "$expect" ]
    check $? "govulndb: plain and gzipped forms agree, nothing re-coded, missing and legacy 404, 304 from the cache"
    ;;

  revalidate)
    # Every file stale within 5 seconds; the store kept across the restart.
    configure "$(cache_block 'ttl = "5s"
rules = [{ path = "/ID/**", class = "mutable", ttl = "5s" }, { path = "/vulndb.zip", class = "mutable", ttl = "5s" }]')"
    ok=$?
    wait_ready || ok=1
    sleep 6
    m0=$(metrics)
    since=$(server_now)
    run "$BASE" revalidate || ok=1
    compare "$E2E_OUT/govulndb-revalidate.txt" "$E2E_OUT/govulndb-direct.txt" || ok=1
    m1=$(metrics)
    lines=$(access_since "$since")
    summarise <<<"$lines"
    revalidations=$(($(metric_sum cachedaddy_revalidations_total <<<"$m1") - $(metric_sum cachedaddy_revalidations_total <<<"$m0")))
    unchanged=$(($(metric_sum cachedaddy_not_modified_total <<<"$m1") - $(metric_sum cachedaddy_not_modified_total <<<"$m0")))
    files=$(jq -r 'select(.method == "GET") | .path' <<<"$lines" | sort -u | wc -l)
    echo "  files read $files, revalidations $revalidations, answered 304 upstream $unchanged"
    [ "$revalidations" -gt 0 ] && [ "$unchanged" = "$revalidations" ] || ok=1
    check "$ok" "govulndb: stale files revalidated by ETag, upstream answering 304 ($unchanged of $revalidations)"
    configure "$(cache_block)" && wait_ready
    check $? "govulndb: the preset's own freshness restored"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE" "$PARALLEL" "$CLIENT_LOCK" "$RUN" <<'EOF'
set -uo pipefail
dir=$1 db=$2 n=$3 lock=$4 runner=$5
# Many govulncheck processes need a good part of a small client's memory: one such run at a time.
exec 9>"$lock"
flock 9
base=$HOME/$dir
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do bash -c "$runner" -- "$dir" "$db" "p$i" >"$base/p$i.txt" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold govulncheck runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
sets=$(for i in $(seq 1 "$n"); do grep -E '^(FINDING|REPORT)' "$base/p$i.txt" | sha256sum | cut -c1-16; done | sort | uniq -c)
echo "  result sets: $sets"
[ "$(wc -l <<<"$sets")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do rm -f -- "$base/p$i.txt" "$base/p$i.json" "$base/p$i.log"; done
exit "$fail"
EOF
    check $? "govulndb: $PARALLEL parallel cold govulncheck runs got the same findings and reports"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by method, path, status and result:"; summarise <<<"$lines"
    # Each file is fetched once, by whichever request missed first: govulncheck's HEAD probe
    # fetches index/modules.json.gz, so its GETs are hits.
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  files $distinct, fetched upstream $fetched, upstream requests $((after - before))"
    [ "$twice" = 0 ] && [ "$fetched" = "$distinct" ] && [ "$((after - before))" = "$distinct" ]
    check $? "govulndb: $PARALLEL parallel cold runs fetched each file upstream once ($distinct)"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "govulndb: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    on_client "$DIR" <<'EOF'
set -u
base=$HOME/$1
if [ -d "$base" ]; then chmod -R u+w -- "$base"; rm -r -- "$base"; fi
echo "  deleted $base"
EOF
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
