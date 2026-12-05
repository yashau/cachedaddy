#!/usr/bin/env bash
# The cran cache with the real client: R's install.packages and download.packages fetching from
# CRAN (and Bioconductor) through its own unit on the server, so it runs beside the other e2e
# caches.
#   setup     installs the binary as unit E2E_CRAN_UNIT with its own user, configuration (CRAN at
#             /cran, Bioconductor at /bioc, every default) and data directory; plain HTTP on
#             E2E_CRAN_PORT; starts it on an empty store.
#   client    installs R from the client's distribution (E2E_CRAN_APT, with r-base-dev for
#             compiling packages), under the client lock.
#   direct    download.packages of E2E_CRAN_PACKAGES and their dependencies straight from
#             E2E_CRAN_UPSTREAM: the sha256 of every tarball is what the cached runs must equal.
#   fresh     restarts the unit on an empty store.
#   install   through the cache with an empty library and download directory and http_proxy and
#             https_proxy at a closed port, so R reaches nothing but the cache: cold
#             install.packages (compiled, loaded), then warm (nothing fetched upstream); the
#             tarballs equal to the direct run's.
#   parallel  on an empty store, E2E_CRAN_PARALLEL R processes at once each downloading the set:
#             every object fetched upstream once.
#   binaries  download.packages of the set's Windows and macOS (arm64) binaries, directly and
#             through the cache: the same bytes.
#   archive   an index naming a version CRAN has since archived (the current index with the
#             package's version replaced, as a stale index would read): download.packages and
#             install.packages through the cache fetch it at its old path, from the archive;
#             byte for byte the archived file; its archived path is then a hit.
#   extras    indexes byte for byte equal to upstream's; Bioconductor's index and a package
#             through /bioc; 404 for a path outside the layout and 405 for a write, without
#             asking upstream.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server and the client, curl and jq on the client.
# Usage: cran.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CRAN_UNIT:-cachedaddy-cran}
E2E_ADMIN=${E2E_CRAN_ADMIN:-127.0.0.1:28250}
# The run's logs and checks name the test machines: kept outside the repository.
E2E_OUT=${E2E_OUT:-${TMPDIR:-/tmp}/cachedaddy-e2e-cran}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CRAN_PORT:-18250}
HOST=${E2E_CRAN_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT/cran"
BIOC="http://$HOST:$PORT/bioc"
UPSTREAM=${E2E_CRAN_UPSTREAM:-https://cloud.r-project.org}
BIOC_UPSTREAM=${E2E_CRAN_BIOC_UPSTREAM:-https://bioconductor.org/packages}
BIOC_VERSION=${E2E_CRAN_BIOC_VERSION:-3.22}
DIR=${E2E_CRAN_CLIENT_DIR:-e2e-cran} # on the client, under its home
APT=${E2E_CRAN_APT:-r-base-core r-base-dev}
# The packages installed; their dependencies come along.
PACKAGES=${E2E_CRAN_PACKAGES:-jsonlite R6 glue digest yaml withr cli rlang magrittr}
# A package and an archived version of it, for `archive`.
ARCHIVED=${E2E_CRAN_ARCHIVED:-R6 2.5.0}
PARALLEL=${E2E_CRAN_PARALLEL:-16}
# A lock on the client that memory-heavy steps (client, install, parallel) hold, when it is shared.
CLIENT_LOCK=${E2E_CRAN_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { metrics | metric_sum http_client_request_duration_seconds_count 'cache="cran'; }
upstream_bytes() { metrics | metric_sum cachedaddy_upstream_bytes_bytes_total 'cache="cran'; }

# Writes the unit's configuration and (re)starts it on its store.
configure() {
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$BIOC_UPSTREAM" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 upstream=$5 bioc=$6
user=$unit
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
name = "cran"
type = "cran"
hosts = ["$host"]

[[cache.repository]]
path = "/cran"
upstream = "$upstream"

[[cache.repository]]
path = "/bioc"
upstream = "$bioc"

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
sudo systemctl restart "$unit"
EOF
  wait_ready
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

# Runs R code on the client in a fresh work directory below the client dir, under the client
# lock, with the repository URL as `repos`, the package set as `pkgs`, an empty library `lib` and
# download directory `dl`; through the cache, R reaches nothing else (its proxies point at a
# closed port). Arguments: the run's name, `direct` or the cache's
# URL, the R code.
r_run() {
  on_client "$DIR" "$1" "$2" "$UPSTREAM" "$PACKAGES" "$3" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2 via=$3 upstream=$4 pkgs=$5 code=$6 lock=$7
mkdir -p "$base" && cd "$base"
work=$base/work-$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work/lib" "$work/dl"
repos=$upstream
if [ "$via" != direct ]; then
  repos=$via
  # Everything but the cache is behind a closed proxy.
  host=${via#*://} && host=${host%%[:/]*}
  export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host
fi
export E2E_REPOS=$repos E2E_PKGS=$pkgs E2E_WORK=$work
cd "$work"
start=$(date +%s.%N)
flock "$lock" Rscript --vanilla -e '
  repos <- Sys.getenv("E2E_REPOS"); pkgs <- strsplit(Sys.getenv("E2E_PKGS"), " ")[[1]]
  lib <- file.path(Sys.getenv("E2E_WORK"), "lib"); dl <- file.path(Sys.getenv("E2E_WORK"), "dl")
  options(repos = c(CRAN = repos), timeout = 300, warn = 1)
  # The set and everything it needs, as install.packages resolves it.
  deps <- function(db) {
    all <- unique(c(pkgs, unlist(tools::package_dependencies(pkgs, db = db, recursive = TRUE))))
    intersect(all, rownames(db))
  }
' -e "$code" >"$base/$run.log" 2>&1 || { tail -30 "$base/$run.log"; exit 1; }
end=$(date +%s.%N)
(cd "$work/dl" && find . -type f -name '*_*' -printf '%P\n' | sort | xargs -r sha256sum) >"$base/$run.sha256"
printf '  %s: %.1f s, %s files, %s KB\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(wc -l <"$base/$run.sha256")" "$(du -sk "$work/dl" | cut -f1)"
grep -h '^E2E ' "$base/$run.log" | sed 's/^E2E /  /' || true
rm -r -- "$work"
EOF
}

# Compares a run's sha256 list with another's on the client.
same_files() { # <run> <reference run>
  on_client "$DIR" "$1" "$2" <<'EOF'
set -eu
cd "$HOME/$1"
if cmp -s "$3.sha256" "$2.sha256"; then echo "  every file's sha256 equals the $3 run's"; else
  echo "  files differ from the $3 run's:"; diff "$3.sha256" "$2.sha256" | head; exit 1
fi
EOF
}

DOWNLOAD='db <- available.packages(); got <- download.packages(deps(db), destdir = dl, available = db, quiet = TRUE)
cat("E2E downloaded", nrow(got), "of", length(deps(db)), "packages\n")'
INSTALL='install.packages(pkgs, lib = lib, destdir = dl, Ncpus = 4, quiet = TRUE)
for (p in pkgs) library(p, lib.loc = lib, character.only = TRUE)
cat("E2E installed and loaded:", paste(sort(rownames(installed.packages(lib))), collapse = " "), "\n")'

# The upstream requests and access lines of one client run (the commands after `--`).
measured() { # <label> -- <command>...
  local label=$1 before bytes since lines ok
  shift 2
  before=$(upstream_fetches)
  bytes=$(upstream_bytes)
  since=$(server_now)
  "$@"
  ok=$?
  FETCHED=$(($(upstream_fetches) - before))
  lines=$(access_since "$since" | jq -c 'select(.cache == "cran")')
  echo "  $label: requests $(grep -c . <<<"$lines"), upstream $FETCHED ($(( ($(upstream_bytes) - bytes) / 1024 )) KB); by kind, result and status:"
  jq -r '(.path | if test("/PACKAGES") then "index" elif test("/Archive/") then "archived"
      elif test("[.]tar[.]gz$") then "source" elif test("[.](zip|tgz)$") then "binary" else . end)
      + " " + .result + " " + (.status | tostring)' <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
  return "$ok"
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
Description=cachedaddy cran end-to-end cache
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
    configure && fresh_store
    check $? "cran: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$APT" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 apt=$2 lock=$3
# shellcheck disable=SC2086 # the package list splits on purpose
flock "$lock" sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $apt curl jq bc >/dev/null
mkdir -p "$base"
echo "  $(R --version | head -1)"
EOF
    check $? "cran: R installed on the client"
    ;;

  direct)
    r_run direct direct "$DOWNLOAD"
    check $? "cran: the set downloaded directly from $UPSTREAM"
    ;;

  fresh)
    fresh_store
    check $? "cran: $E2E_UNIT restarted on an empty store"
    ;;

  install)
    measured cold -- r_run cold "$BASE" "$DOWNLOAD
$INSTALL"
    check $? "cran: cold install.packages through the cache, every package compiled and loaded"
    cold=$FETCHED
    same_files cold direct
    check $? "cran: the cold run's tarballs equal the direct run's"
    measured warm -- r_run warm "$BASE" "$DOWNLOAD
$INSTALL"
    warm=$?
    check "$warm" "cran: warm install.packages through the cache"
    same_files warm direct
    check $? "cran: the warm run's tarballs equal the direct run's"
    [ "$warm" = 0 ] && [ "$FETCHED" = 0 ]
    check $? "cran: the warm run fetched nothing upstream ($FETCHED; cold $cold)"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    bytes=$(upstream_bytes)
    on_client "$DIR" "$PARALLEL" "$BASE" "$PACKAGES" "$CLIENT_LOCK" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 cache=$3 pkgs=$4 lock=$5
host=${cache#*://} && host=${host%%[:/]*}
cd "$base"
exec 9>"$lock"
flock 9
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work"
  (export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 no_proxy=$host E2E_REPOS=$cache E2E_PKGS=$pkgs \
      E2E_WORK=$work && Rscript --vanilla -e '
    options(repos = c(CRAN = Sys.getenv("E2E_REPOS")), timeout = 300)
    pkgs <- strsplit(Sys.getenv("E2E_PKGS"), " ")[[1]]
    db <- available.packages()
    all <- intersect(unique(c(pkgs, unlist(tools::package_dependencies(pkgs, db = db, recursive = TRUE)))), rownames(db))
    got <- download.packages(all, destdir = Sys.getenv("E2E_WORK"), available = db, quiet = TRUE)
    stopifnot(nrow(got) == length(all))') >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
flock -u 9
printf '  %s parallel cold download.packages: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  work=$base/work-par-$i
  (cd "$work" && find . -type f -name '*_*' -printf '%P\n' | sort | xargs -r sha256sum) >"par-$i.sha256"
  if cmp -s direct.sha256 "par-$i.sha256"; then :; else
    echo "  run $i: files differ"; tail -5 "par-$i.log"; fail=1
  fi
  rm -f -- "par-$i.log" "par-$i.sha256"; rm -r -- "$work"
done
[ "$fail" = 0 ] && echo "  every run's tarballs equal the direct run's"
exit "$fail"
EOF
    check $? "cran: $PARALLEL parallel cold download.packages succeeded, each with tarballs equal to the direct run's"
    lines=$(access_since "$since" | jq -c 'select(.cache == "cran")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    fetched=$(($(upstream_fetches) - before))
    echo "  requests $(wc -l <<<"$lines"), upstream $fetched ($(( ($(upstream_bytes) - bytes) / 1024 )) KB), distinct objects missed $distinct, misses $misses"
    [ "$misses" -gt 0 ] && [ "$misses" = "$distinct" ] && [ "$fetched" = "$distinct" ]
    check $? "cran: one upstream fetch per object under $PARALLEL parallel download.packages"
    ;;

  binaries)
    for type in win.binary mac.binary.big-sur-arm64; do
      code="options(pkgType = '$type'); $DOWNLOAD"
      r_run "direct-$type" direct "$code"
      check $? "cran: the set's $type packages downloaded directly"
      measured "$type" -- r_run "cache-$type" "$BASE" "$code"
      check $? "cran: the set's $type packages downloaded through the cache"
      same_files "cache-$type" "direct-$type"
      check $? "cran: $type packages through the cache equal the direct ones"
    done
    ;;

  archive)
    read -r name version <<<"$ARCHIVED"
    before=$(upstream_fetches)
    code="db <- available.packages()
stopifnot(db['$name', 'Version'] != '$version')
db['$name', 'Version'] <- '$version'
got <- download.packages('$name', destdir = dl, available = db, quiet = TRUE)
cat('E2E stale index: downloaded', basename(got[1, 2]), '\n')
install.packages(got[1, 2], lib = lib, repos = NULL, type = 'source', quiet = TRUE)
cat('E2E installed', '$name', format(packageVersion('$name', lib.loc = lib)), '\n')
stopifnot(packageVersion('$name', lib.loc = lib) == '$version')"
    measured "stale index" -- r_run archive "$BASE" "$code"
    check $? "cran: $name $version, archived since, fetched through its old path by an index naming it, and installed"
    on_client "$DIR" "$BASE" "$UPSTREAM" "$name" "$version" <<'EOF'
set -euo pipefail
cd "$HOME/$1"; cache=$2 upstream=$3 name=$4 version=$5
file=${name}_$version.tar.gz
theirs=$(curl -fsS "$upstream/src/contrib/Archive/$name/$file" | sha256sum | cut -d' ' -f1)
mine=$(grep " $file\$" archive.sha256 | cut -d' ' -f1)
current=$(curl -s -o /dev/null -w '%{http_code}' "$upstream/src/contrib/$file")
echo "  upstream answers $current at src/contrib/$file"
[ "$current" = 404 ] && [ "$mine" = "$theirs" ] && echo "  equal to the archive's file"
[ "$(curl -fsS "$cache/src/contrib/Archive/$name/$file" | sha256sum | cut -d' ' -f1)" = "$theirs" ]
EOF
    check $? "cran: the file equals upstream's archived one, which upstream no longer serves at the old path"
    fetched=$(($(upstream_fetches) - before))
    after=$(upstream_fetches)
    on_client "$BASE" "$name" "$version" <<'EOF'
curl -fsS -o /dev/null "$1/src/contrib/Archive/$2/$2_$3.tar.gz"
EOF
    [ "$(upstream_fetches)" = "$after" ]
    check $? "cran: the archived path is the same entry: a hit ($fetched upstream requests for the stale-index run)"
    ;;

  extras)
    before=$(upstream_fetches)
    on_client "$BASE" "$UPSTREAM" "$BIOC" "$BIOC_UPSTREAM" "$BIOC_VERSION" <<'EOF'
set -euo pipefail
cache=$1 upstream=$2 bioc=$3 bioc_upstream=$4 bioc_version=$5
fail=0
for path in src/contrib/PACKAGES.rds src/contrib/PACKAGES.gz bin/windows/contrib/4.5/PACKAGES.rds; do
  mine=$(curl -fsS "$cache/$path" | sha256sum | cut -d' ' -f1)
  theirs=$(curl -fsS "$upstream/$path" | sha256sum | cut -d' ' -f1)
  [ "$mine" = "$theirs" ] && echo "  $path: equal to upstream's" || { echo "  $path differs"; fail=1; }
done
index=$bioc_version/bioc/src/contrib/PACKAGES
curl -fsS "$bioc/$index" -o bioc-PACKAGES
file=$(awk '/^Package: BiocGenerics$/ { p = 1 } p && /^Version:/ { print "BiocGenerics_" $2 ".tar.gz"; exit }' bioc-PACKAGES)
mine=$(curl -fsS "$bioc/$bioc_version/bioc/src/contrib/$file" | sha256sum | cut -d' ' -f1)
theirs=$(curl -fsSL "$bioc_upstream/$bioc_version/bioc/src/contrib/$file" | sha256sum | cut -d' ' -f1)
rm -f bioc-PACKAGES
[ "$mine" = "$theirs" ] && echo "  Bioconductor $bioc_version: $file equal to upstream's" || { echo "  $file differs"; fail=1; }
exit "$fail"
EOF
    check $? "cran: indexes and a Bioconductor package byte for byte equal to upstream's"
    after=$(upstream_fetches)
    on_client "$BASE" <<'EOF'
set -u
cache=$1
web=$(curl -s -o /dev/null -w '%{http_code}' "$cache/web/packages/R6/index.html")
listing=$(curl -s -o /dev/null -w '%{http_code}' "$cache/src/contrib/Archive/R6/")
write=$(curl -s -o /dev/null -w '%{http_code}' -X PUT --data x "$cache/src/contrib/PACKAGES")
echo "  web/: $web, a directory: $listing, PUT: $write"
[ "$web" = 404 ] && [ "$listing" = 404 ] && [ "$write" = 405 ]
EOF
    ok=$?
    [ "$ok" = 0 ] && [ "$(upstream_fetches)" = "$after" ]
    check $? "cran: 404 outside the layout and 405 for a write, without asking upstream"
    ;;

  stop)
    uninstall_unit "$E2E_UNIT"
    check $? "cran: $E2E_UNIT uninstalled"
    ;;

  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
