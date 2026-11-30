#!/usr/bin/env bash
# The Go module cache with the real go command: a small program depending on cobra, viper, gin,
# BurntSushi/toml (a case-encoded path) and part of the AWS SDK v2, resolved and downloaded
# through the cache as its only proxy, with GOSUMDB at its default, so every module is verified
# through the cache's /sumdb/sum.golang.org/ too. Its own unit on the server (so it runs beside
# the other e2e caches).
#   setup     installs the binary as unit E2E_GO_UNIT with its own user, configuration (one
#             cache, `go` at /go, every default: proxy.golang.org and sum.golang.org) and data
#             directory; plain HTTP on E2E_GO_PORT; starts it on an empty store.
#   client    pins Go with mise in a client directory and writes the program.
#   direct    `go mod tidy` and `go build` straight from proxy.golang.org and sum.golang.org:
#             the go.sum every cached run must equal.
#   fresh     restarts the unit on an empty store.
#   cold      `go mod tidy` (no go.sum: every module looked up in the checksum database),
#   warm      `go build` and `go mod download` through the cache, each with an empty module
#             cache and GOPATH and HTTPS_PROXY pointed at a closed port, so the go command can
#             reach nothing but the cache: go.sum equals the direct run's; warm fetches nothing
#             upstream.
#   parallel  on an empty store, E2E_GO_PARALLEL `go mod download`s at once (the direct
#             go.sum given), each with its own module cache: upstream fetches counted against
#             the objects fetched.
#   extras    `go get` of @latest and of a branch (a query), `go list -m -versions`, a module
#             that does not exist (a clean 404 error), paths outside the protocol and a write
#             refused without asking upstream.
#   toolchain a go.mod needing a newer Go (E2E_GO_TOOLCHAIN) with GOTOOLCHAIN=auto: the
#             toolchain module downloaded and verified through the cache (about 75 MB).
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; mise on the client. Usage: go.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_GO_UNIT:-cachedaddy-go}
E2E_ADMIN=${E2E_GO_ADMIN:-127.0.0.1:28106}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_GO_PORT:-18106}
HOST=${E2E_GO_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_GO_CLIENT_DIR:-e2e-go} # on the client, under its home
GO=${E2E_GO_VERSION:-1.27.3}
# A newer release the toolchain step makes the go command download.
TOOLCHAIN=${E2E_GO_TOOLCHAIN:-1.27.4}
PARALLEL=${E2E_GO_PARALLEL:-16}
# The program's direct dependencies, at the versions `go get` records.
REQUIRES=${E2E_GO_REQUIRES:-'github.com/spf13/cobra@v1.10.2
github.com/spf13/viper@v1.21.0
github.com/gin-gonic/gin@v1.11.0
github.com/BurntSushi/toml@v1.5.0
github.com/aws/aws-sdk-go-v2/config@v1.31.0
github.com/aws/aws-sdk-go-v2/service/s3@v1.87.0'}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of the go cache so far
  metrics | metric_sum http_client_request_duration_seconds_count 'cache="go"'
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

# The go command's environment for a run through the cache: the cache as the only proxy,
# GOSUMDB and GONOSUMDB untouched, and HTTPS_PROXY at a closed port so any request to anything
# else (proxy.golang.org, sum.golang.org, a VCS host) fails.
CACHED_ENV='env -u GOFLAGS -u GONOSUMDB -u GONOSUMCHECK -u GOPRIVATE -u GOSUMDB -u HTTP_PROXY -u http_proxy HTTPS_PROXY=http://127.0.0.1:9 GOTOOLCHAIN=local'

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
name = "go"
type = "go"
hosts = ["$host"]
path_prefix = "/go"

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
Description=cachedaddy Go end-to-end cache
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
    check $? "go: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$GO" "$REQUIRES" <<'EOF'
set -euo pipefail
base=$HOME/$1 go=$2 requires=$3
mkdir -p "$base/app"
cd "$base"
printf '[tools]\ngo = "%s"\n' "$go" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- go version
cd app
cat >main.go <<'GO'
package main

import (
	"context"
	"fmt"

	"github.com/BurntSushi/toml"
	"github.com/aws/aws-sdk-go-v2/config"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	"github.com/gin-gonic/gin"
	"github.com/spf13/cobra"
	"github.com/spf13/viper"
)

func main() {
	cfg, _ := config.LoadDefaultConfig(context.Background())
	_ = s3.NewFromConfig(cfg)
	_ = gin.New()
	_ = viper.New()
	var v map[string]any
	_, _ = toml.Decode("a = 1", &v)
	cmd := &cobra.Command{Use: "e2e", Run: func(*cobra.Command, []string) { fmt.Println("ok", v["a"]) }}
	_ = cmd.Execute()
}
GO
# go.mod with only the direct requirements; `go mod tidy` fills in the rest.
{
  printf 'module e2e/app\n\ngo %s\n\nrequire (\n' "$go"
  while read -r req; do printf '\t%s %s\n' "${req%@*}" "${req#*@}"; done <<<"$requires"
  printf ')\n'
} >go.mod.in
echo "  program written: $(grep -c '^	' go.mod.in) direct requirements"
EOF
    check $? "go: Go $GO pinned, the program written"
    ;;

  direct)
    on_client "$DIR" <<'EOF'
set -euo pipefail
base=$HOME/$1
cd "$base/app"
for d in "$base/gopath-direct"; do if [ -d "$d" ]; then chmod -R u+w "$d"; rm -r -- "$d"; fi; done
cp go.mod.in go.mod
rm -f go.sum
export GOPATH=$base/gopath-direct GOMODCACHE=$base/gopath-direct/pkg/mod GOPROXY=https://proxy.golang.org GOTOOLCHAIN=local
start=$(date +%s.%N)
mise exec -- go mod tidy
mise exec -- go build -o e2e-direct .
end=$(date +%s.%N)
./e2e-direct
cp go.mod go.mod.direct
cp go.sum go.sum.direct
printf '  direct: %.1f s, %s go.sum lines, %s modules, %s MB of zips\n' "$(echo "$end - $start" | bc)" \
  "$(wc -l <go.sum)" "$(mise exec -- go list -m all | wc -l)" \
  "$(find "$GOMODCACHE/cache/download" -name '*.zip' -print0 | du -cm --files0-from=- | tail -1 | cut -f1)"
EOF
    check $? "go: the program resolved and built directly against proxy.golang.org"
    ;;

  fresh)
    fresh_store
    check $? "go: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    run=$step
    before=$(upstream_fetches)
    since=$(server_now)
    on_client "$DIR" "$run" "$BASE/go" "$CACHED_ENV" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 proxy=$3 cached_env=$4
cd "$base/app"
gopath=$base/gopath-$run
if [ -d "$gopath" ]; then chmod -R u+w "$gopath"; rm -r -- "$gopath"; fi
cp go.mod.in go.mod
rm -f go.sum
# shellcheck disable=SC2086
go() { $cached_env GOPATH="$gopath" GOMODCACHE="$gopath/pkg/mod" GOPROXY="$proxy" mise exec -- go "$@"; }
start=$(date +%s.%N)
go mod tidy
go build -o "e2e-$run" .
go mod download
end=$(date +%s.%N)
"./e2e-$run"
printf '  %s: %.1f s, %s go.sum lines\n' "$run" "$(echo "$end - $start" | bc)" "$(wc -l <go.sum)"
fail=0
cmp -s go.sum go.sum.direct && echo "  go.sum equals the direct run's" ||
  { echo "  go.sum differs:"; diff go.sum.direct go.sum | head; fail=1; }
cmp -s go.mod go.mod.direct || { echo "  go.mod differs:"; diff go.mod.direct go.mod | head; fail=1; }
# The checksum database was asked through the cache: the go command keeps its tree here.
[ -s "$gopath/pkg/sumdb/sum.golang.org/latest" ] && echo "  sum.golang.org tree verified: $(sed -n 2p "$gopath/pkg/sumdb/sum.golang.org/latest") records" ||
  { echo "  no checksum database tree was kept"; fail=1; }
cp go.sum "go.sum.$run"
exit "$fail"
EOF
    ok=$?
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "go")')
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)); by kind and result:"
    jq -r '.path | if test("/sumdb/[^/]+/lookup/") then "lookup" elif test("/sumdb/[^/]+/tile/") then "tile"
      elif test("/sumdb/") then "sumdb-other" elif test("\\.zip$") then "zip" elif test("\\.mod$") then "mod"
      elif test("\\.info$") then "info" elif test("/@v/list$") then "list" elif test("/@latest$") then "latest"
      else "other" end' <<<"$lines" | paste -d' ' - <(jq -r '.result' <<<"$lines") | sort | uniq -c | sed 's/^ */    /'
    supported=$(jq -r 'select(.path | endswith("/sumdb/sum.golang.org/supported")) | .status' <<<"$lines" | sort -u | tr '\n' ' ')
    echo "  supported answered: $supported"
    check "$ok" "go: tidy, build and download through the cache only, $run, go.sum equal to the direct run's"
    lookups=$(jq -r 'select(.path | test("/sumdb/sum.golang.org/lookup/")) | .path' <<<"$lines" | wc -l)
    [ "$lookups" -gt 0 ]
    check $? "go: the go command verified through the cache's sumdb ($lookups lookups, supported $supported)"
    if [ "$run" = warm ]; then
      # Every module file and lookup is a hit. A checksum database tile may still be new: each
      # lookup carries the tree head current when the cache fetched it, and the go command
      # proves the heads it meets consistent in the order it meets them, so a run in another
      # order can need a partial tile no run asked for before (a new object, fetched once).
      others=$(jq -r 'select(.result != "hit" and .result != "synthesised" and (.path | test("/sumdb/[^/]+/tile/") | not)) | .path' <<<"$lines" | wc -l)
      tiles=$(jq -r 'select(.result == "miss" and (.path | test("/sumdb/[^/]+/tile/"))) | .path' <<<"$lines" | wc -l)
      [ "$others" = 0 ] && [ "$((after - before))" = "$tiles" ]
      check $? "go: the warm run fetched no module file or lookup upstream (upstream $((after - before)): $tiles new tiles)"
    fi
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE/go" "$CACHED_ENV" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 proxy=$3 cached_env=$4
cd "$base/app"
cp go.mod.direct go.mod
cp go.sum.direct go.sum
for i in $(seq 1 "$n"); do
  d=$base/par-$i
  if [ -d "$d" ]; then chmod -R u+w "$d"; rm -r -- "$d"; fi
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  # shellcheck disable=SC2086
  $cached_env GOPATH="$base/par-$i" GOMODCACHE="$base/par-$i/pkg/mod" GOPROXY="$proxy" \
    mise exec -- go mod download >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold go mod downloads: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
# Every run's zips equal the direct run's (the go command checked each against go.sum).
(cd "$base/gopath-direct/pkg/mod/cache/download" && find . -name '*.zip' -exec sha256sum {} + | LC_ALL=C sort) >"$base/direct.zips"
for i in $(seq 1 "$n"); do
  [ -s "$base/par-$i.log" ] && { echo "  run $i:"; tail -5 "$base/par-$i.log"; }
  (cd "$base/par-$i/pkg/mod/cache/download" && find . -name '*.zip' -exec sha256sum {} + | LC_ALL=C sort) >"$base/par-$i.zips"
  # The direct run built and tidied too, so it holds more zips; each run's must be among them.
  if [ -n "$(LC_ALL=C comm -13 "$base/direct.zips" "$base/par-$i.zips")" ] || [ ! -s "$base/par-$i.zips" ]; then
    echo "  run $i: zips differ from the direct run's"; fail=1
  fi
  rm -f -- "$base/par-$i.log" "$base/par-$i.zips"
  chmod -R u+w "$base/par-$i"; rm -r -- "$base/par-$i"
done
echo "  $(wc -l <"$base/direct.zips") zips in the direct run's module cache"
rm -f -- "$base/direct.zips"
exit "$fail"
EOF
    check $? "go: $PARALLEL parallel cold go mod downloads succeeded, their zips equal to the direct run's"
    after=$(upstream_fetches)
    lines=$(access_since "$since" | jq -c 'select(.cache == "go")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)), distinct objects fetched $distinct, misses $misses"
    [ "$misses" = "$distinct" ] && [ "$((after - before))" = "$distinct" ]
    check $? "go: one upstream fetch per object under $PARALLEL parallel runs"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE/go" "$CACHED_ENV" <<'EOF'
set -euo pipefail
base=$HOME/$1 proxy=$2 cached_env=$3
fail=0
mkdir -p "$base/extras"
cd "$base/extras"
gopath=$base/gopath-extras
if [ -d "$gopath" ]; then chmod -R u+w "$gopath"; rm -r -- "$gopath"; fi
printf 'module e2e/extras\n\ngo 1.21\n' >go.mod
rm -f go.sum
# shellcheck disable=SC2086
go() { $cached_env GOPATH="$gopath" GOMODCACHE="$gopath/pkg/mod" GOPROXY="$proxy" mise exec -- go "$@"; }
go get github.com/spf13/pflag@latest >/dev/null 2>&1 || { echo "  go get @latest failed"; fail=1; }
# A branch: resolved by the proxy to a pseudo-version (.info of a query), then verified.
go get golang.org/x/example/hello@master >/dev/null 2>&1 || { echo "  go get @master failed"; fail=1; }
grep -E 'pflag|x/example' go.mod | sed 's/^/  /'
versions=$(go list -m -versions github.com/BurntSushi/toml)
[ "$(wc -w <<<"$versions")" -gt 5 ] && echo "  go list -m -versions: ${versions:0:60}..." || { echo "  versions: $versions"; fail=1; }
out=$(go get example.com/e2e-does-not-exist@v1.0.0 2>&1) && { echo "  a missing module was found"; fail=1; }
grep -q '404 Not Found' <<<"$out" && echo "  a missing module: $(tail -1 <<<"$out" | cut -c1-120)" ||
  { echo "  a missing module, not a 404: $out"; fail=1; }
for path in /robots.txt /github.com/spf13/pflag/@v/master.zip /github.com/SPF13/pflag/@v/list /sumdb/other.example/supported; do
  status=$(curl -s -o /dev/null -w '%{http_code}' "$proxy$path")
  [ "$status" = 404 ] || { echo "  $path: $status"; fail=1; }
done
status=$(curl -s -o /dev/null -w '%{http_code}' -X PUT --data x "$proxy/github.com/spf13/pflag/@v/v1.0.5.zip")
[ "$status" = 405 ] || { echo "  a write: $status"; fail=1; }
[ "$(curl -s -o /dev/null -w '%{http_code}' "$proxy/sumdb/sum.golang.org/supported")" = 200 ] ||
  { echo "  supported is not 200"; fail=1; }
# What sum.golang.org and the cache serve for a lookup and a tile are the same bytes.
for path in lookup/github.com/spf13/pflag@v1.0.5 tile/8/0/000; do
  [ "$(curl -fsS "$proxy/sumdb/sum.golang.org/$path" | sha256sum)" = "$(env -u HTTPS_PROXY curl -fsS "https://sum.golang.org/$path" | sha256sum)" ] ||
    { echo "  $path differs from sum.golang.org's"; fail=1; }
done
exit "$fail"
EOF
    check $? "go: go get @latest and @branch, versions, a missing module's 404, refusals, sumdb bytes"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
    ;;

  toolchain)
    before=$(upstream_fetches)
    on_client "$DIR" "$BASE/go" "$CACHED_ENV" "$TOOLCHAIN" <<'EOF'
set -euo pipefail
base=$HOME/$1 proxy=$2 cached_env=$3 toolchain=$4
mkdir -p "$base/toolchain"
cd "$base/toolchain"
gopath=$base/gopath-toolchain
if [ -d "$gopath" ]; then chmod -R u+w "$gopath"; rm -r -- "$gopath"; fi
printf 'module e2e/toolchain\n\ngo %s\n' "$toolchain" >go.mod
# shellcheck disable=SC2086
got=$(${cached_env/GOTOOLCHAIN=local/GOTOOLCHAIN=auto} GOPATH="$gopath" GOMODCACHE="$gopath/pkg/mod" GOPROXY="$proxy" \
  mise exec -- go version)
echo "  $got"
chmod -R u+w "$gopath"; rm -r -- "$gopath"
grep -q "go$toolchain " <<<"$got"
EOF
    check $? "go: GOTOOLCHAIN=auto downloaded and verified go$TOOLCHAIN through the cache"
    after=$(upstream_fetches)
    echo "  upstream requests: $((after - before))"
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
    check $? "go: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
