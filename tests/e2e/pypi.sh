#!/usr/bin/env bash
# The PyPI caches with real clients: pip, uv, poetry and pipx against pypi.org and the PyTorch
# CPU index, through their own unit on the server (so it can run beside the other e2e caches).
#   setup     installs the binary as unit E2E_PYPI_UNIT with its own user, configuration
#             (three caches: pypi, pytorch-cpu, and pypi-b, a second pypi.org cache) and data
#             directory; plain HTTP on E2E_PYPI_PORT; starts it on an empty store.
#   client    pins python, uv and poetry with mise in a client directory, and resolves the
#             requirement sets directly against the upstream indexes (metadata only), with hashes.
#   pages     a project page through the cache and directly: equal but for the file URLs, in
#             HTML and JSON; every file link and its .metadata served and hashing to the page's
#             digests; a yanked file's attribute kept; names normalised.
#   fresh     restarts the unit on an empty store.
#   pip       `pip install --require-hashes` of the set, cold then warm; the warm run fetches
#             nothing upstream. Then torch from the PyTorch index with pypi.org as an extra
#             index (two caches), cold then warm.
#   uv        the same with `uv pip install --require-hashes`. Run each on a fresh store
#             (`fresh pip fresh uv`): uv reads the PEP 658 metadata files, pip only the wheels,
#             so one's warm run is not the other's.
#   parallel  on an empty store, 16 `uv pip install`s of the set at once: upstream fetches
#             counted against the objects fetched.
#   clients   uv with [[tool.uv.index]] (lock and sync; the lock names the cache), poetry with a
#             primary source, pipx through PIP_INDEX_URL, pip with two caches as index and extra
#             index.
#   index-paths  on an empty store, the pypi cache's second index path: a project page under
#             /index/ equal to /simple/'s; `pip install --index-url <cache>/pypi/index/` of
#             E2E_PYPI_PATHS_SET, then `uv pip install` of it through /simple/, which must fetch
#             nothing upstream. Pins its own python and uv, so it needs no `client`.
#   legacy    lockfiles in another proxy's file layout (legacy_files), both shapes: `project`
#             (/pypi/index/<project>/<filename>, E2E_PYPI_LEGACY_SET from pypi.org) and `flat`
#             (/pytorch-cpu/whl/cpu/<filename>, E2E_PYPI_LEGACY_FLAT_SET from the PyTorch CPU
#             index, plus E2E_PYPI_LEGACY_LOCAL, a `+cpu` wheel, for pip). Each is locked with uv
#             through the cache under the old index path and its file URLs rewritten to the old
#             layout (pypi-legacy-lock.py), then, each on an empty store, `uv sync --locked` and
#             `pip install --require-hashes` of `name @ <old url>` lines, cold then warm: the
#             warm run fetches nothing upstream, and the old URLs are what the clients asked for.
#             Pins its own python and uv, so it needs no `client`.
#   large     on an empty store, E2E_PYPI_LARGE_FILE of E2E_PYPI_LARGE_PROJECT, a wheel above
#             fetch.parts_above (64 MiB by default): fetched in parts (the server's log says so),
#             its bytes hashing to the index's SHA-256, and a second request a hit. Needs no
#             `client`.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server, mise and pipx on the client. Usage: pypi.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_PYPI_UNIT:-cachedaddy-pypi}
E2E_ADMIN=${E2E_PYPI_ADMIN:-127.0.0.1:28102}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_PYPI_PORT:-18102}
HOST=${E2E_PYPI_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_PYPI_CLIENT_DIR:-e2e-pypi} # on the client, under its home
PYTHON=${E2E_PYPI_PYTHON:-3.12.15}
UV=${E2E_PYPI_UV:-0.13.9}
POETRY=${E2E_PYPI_POETRY:-2.5.1}
# The requirement set (one per line, pinned with hashes by `client`) and the large wheel.
REQUIREMENTS=${E2E_PYPI_REQUIREMENTS:-'requests
numpy
pandas
pydantic
fastapi'}
TORCH=${E2E_PYPI_TORCH:-torch==2.9.1+cpu}
PARALLEL=${E2E_PYPI_PARALLEL:-16}
# What `index-paths` installs through both index paths (small wheels, about 1 MB).
PATHS_SET=${E2E_PYPI_PATHS_SET:-requests==2.32.5}
# What `legacy` locks in each old layout (small wheels: about 1 MB and 0.1 MB), and the
# local-version wheel pip installs by its old flat URL (about 1.7 MB, its `+` quoted as `%2B`).
LEGACY_SET=${E2E_PYPI_LEGACY_SET:-requests==2.32.5}
LEGACY_FLAT_SET=${E2E_PYPI_LEGACY_FLAT_SET:-filelock==4.2.4 typing-extensions==4.16.0}
LEGACY_LOCAL=${E2E_PYPI_LEGACY_LOCAL:-torchvision-0.29.1%2Bcpu-cp312-cp312-manylinux_2_28_x86_64.whl}
# What `large` fetches: a wheel of about 69 MB, above the default fetch.parts_above.
LARGE_PROJECT=${E2E_PYPI_LARGE_PROJECT:-pymupdf}
LARGE_FILE=${E2E_PYPI_LARGE_FILE:-pymupdf-2.3-cp311-abi3-manylinux_2_28_x86_64.whl}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # <cache>: upstream requests so far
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
max_connections = 512

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi"
index_paths = ["/simple", "/index"]
legacy_files = ["project"]

[[cache]]
name = "pypi-b"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pypi-b"

[[cache]]
name = "pytorch-cpu"
type = "pypi"
hosts = ["$host"]
path_prefix = "/pytorch-cpu"
upstream = "https://download.pytorch.org/whl/cpu/"
file_hosts = ["download-r2.pytorch.org", "files.pythonhosted.org"]
index_paths = ["/simple", "/whl/cpu"]
legacy_files = ["flat"]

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
Description=cachedaddy PyPI end-to-end cache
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
    check $? "pypi: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$PYTHON" "$UV" "$POETRY" "$REQUIREMENTS" "$TORCH" <<'EOF'
set -euo pipefail
base=$HOME/$1 python=$2 uv=$3 poetry=$4 requirements=$5 torch=$6
mkdir -p "$base"
cd "$base"
printf '[tools]\npython = "%s"\nuv = "%s"\n"pipx:poetry" = "%s"\n' "$python" "$uv" "$poetry" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- python --version
mise exec -- uv --version
mise exec -- poetry --version
printf '%s\n' "$requirements" >set.in
printf '%s\n' "$torch" >torch.in
# The hashes come straight from the upstream indexes, never through the cache.
export UV_NO_CACHE=1
mise exec -- uv pip compile -q --generate-hashes --python-version 3.12 \
  --python-platform x86_64-manylinux_2_28 --index-url https://pypi.org/simple set.in -o set.txt
mise exec -- uv pip compile -q --generate-hashes --python-version 3.12 \
  --python-platform x86_64-manylinux_2_28 --index-url https://download.pytorch.org/whl/cpu \
  --extra-index-url https://pypi.org/simple --index-strategy unsafe-best-match torch.in -o torch.txt
echo "set: $(grep -c '==' set.txt) pinned, torch: $(grep -c '==' torch.txt) pinned"
EOF
    check $? "pypi: client tools pinned and the sets resolved directly"
    ;;

  pages)
    on_client "$BASE" <<'EOF'
set -euo pipefail
base=$1
work=$(mktemp -d -p "$HOME")
cd "$work"
fail=0
strip_html() { sed -E 's/href="[^"]*"//g' "$1"; }
for project in requests numpy; do
  curl -fsS -H 'Accept: text/html' "https://pypi.org/simple/$project/" -o direct.html
  curl -fsS -H 'Accept: text/html' "$base/pypi/simple/$project/" -o cached.html
  if cmp -s <(strip_html direct.html) <(strip_html cached.html); then
    echo "  $project html: equal but for the links"
  else echo "  $project html differs beyond the links"; fail=1; fi
  accept='application/vnd.pypi.simple.v1+json'
  curl -fsS -H "Accept: $accept" "https://pypi.org/simple/$project/" -o direct.json
  curl -fsS -D head.txt -H "Accept: $accept" "$base/pypi/simple/$project/" -o cached.json
  grep -qi "^content-type: $accept" head.txt || { echo "  $project json: wrong type"; fail=1; }
  if cmp -s <(jq -S 'del(.files[].url)' direct.json) <(jq -S 'del(.files[].url)' cached.json); then
    echo "  $project json: equal but for the urls ($(jq '.files | length' cached.json) files)"
  else echo "  $project json differs beyond the urls"; fail=1; fi
  bad=$(jq -r --arg b "$base/pypi/files/https/files.pythonhosted.org/" \
    '[.files[].url | select(startswith($b) | not)] | length' cached.json)
  [ "$bad" = 0 ] || { echo "  $project json: $bad urls not through the cache"; fail=1; }
done
# The last few files of requests and their metadata, against the page's digests.
for i in 1 2 3; do
  file=$(jq -c ".files[-$i]" <(curl -fsS -H 'Accept: application/vnd.pypi.simple.v1+json' "$base/pypi/simple/requests/"))
  url=$(jq -r .url <<<"$file")
  want=$(jq -r .hashes.sha256 <<<"$file")
  got=$(curl -fsS "$url" | sha256sum | cut -d' ' -f1)
  [ "$got" = "$want" ] || { echo "  $(jq -r .filename <<<"$file"): sha256 $got, page says $want"; fail=1; }
  meta=$(jq -r '."core-metadata" | if type == "object" then .sha256 else empty end' <<<"$file")
  if [ -n "$meta" ]; then
    got=$(curl -fsS "$url.metadata" | sha256sum | cut -d' ' -f1)
    [ "$got" = "$meta" ] || { echo "  metadata sha256 $got, page says $meta"; fail=1; }
  fi
done
echo "  files and metadata: checked against the page's digests"
# Yanked files keep their attribute (requests 2.32.0 and 2.32.1 were yanked).
direct=$(curl -fsS https://pypi.org/simple/requests/ | grep -c 'data-yanked' || true)
cached=$(curl -fsS "$base/pypi/simple/requests/" | grep -c 'data-yanked' || true)
echo "  yanked links: $direct direct, $cached cached"
[ "$direct" = "$cached" ] && [ "$direct" -gt 0 ] || fail=1
# Names are normalised; an unknown project is 404.
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/pypi/simple/Zope.Interface")" = 200 ] || fail=1
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/pypi/simple/no-such-project-e2e-x/")" = 404 ] || fail=1
# The PyTorch index: its links on download-r2.pytorch.org point at the cache too.
curl -fsS "$base/pytorch-cpu/simple/torch/" -o torch.html
other=$(grep -o 'href="[^"]*"' torch.html | grep -vc "href=\"$base/pytorch-cpu/files/" || true)
echo "  torch page: $(grep -c '<a ' torch.html) links, $other not through the cache"
[ "$other" = 0 ] || fail=1
for f in direct.html cached.html direct.json cached.json head.txt torch.html; do rm -f -- "$f"; done
cd "$HOME"; rmdir "$work"
exit "$fail"
EOF
    check $? "pypi: pages equal to upstream's but for the links; files and metadata verified"
    ;;

  fresh)
    fresh_store
    check $? "pypi: $E2E_UNIT restarted on an empty store"
    ;;

  pip | uv)
    tool=$step
    for set in set torch; do
      for run in cold warm; do
        before=$(metrics)
        on_client "$DIR" "$BASE" "$tool" "$set" "$run" "$HOST" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 tool=$3 set=$4 run=$5 host=$6
cd "$base"
venv=$base/venv-$tool-$set-$run
if [ -d "$venv" ]; then rm -r -- "$venv"; fi
mise exec -- python -m venv "$venv"
index=$cache/pypi/simple extra=()
if [ "$set" = torch ]; then index=$cache/pytorch-cpu/simple extra=(--extra-index-url "$cache/pypi/simple"); fi
start=$(date +%s.%N)
if [ "$tool" = pip ]; then
  PIP_INDEX_URL=$index PIP_TRUSTED_HOST=$host "$venv/bin/pip" install -q --no-cache-dir \
    --disable-pip-version-check --require-hashes --only-binary :all: "${extra[@]}" -r "$set.txt"
else
  UV_NO_CACHE=1 UV_DEFAULT_INDEX=$index mise exec -- uv pip install -q --python "$venv/bin/python" \
    --require-hashes --index-strategy unsafe-best-match "${extra[@]}" -r "$set.txt"
fi
end=$(date +%s.%N)
printf '  %s %s %s: %.1f s, %s packages\n' "$tool" "$set" "$run" "$(echo "$end - $start" | bc)" \
  "$("$venv/bin/python" -m pip list --disable-pip-version-check 2>/dev/null | tail -n +3 | wc -l)"
rm -r -- "$venv"
EOF
        ok=$?
        after=$(metrics)
        fetched=0
        for cache in pypi pytorch-cpu; do
          b=$(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$before")
          a=$(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$after")
          fetched=$((fetched + a - b))
        done
        echo "  upstream requests: $fetched"
        check "$ok" "pypi: $tool --require-hashes $set $run"
        if [ "$run" = warm ]; then
          [ "$fetched" = 0 ]
          check $? "pypi: $tool $set warm fetched nothing upstream ($fetched)"
        fi
      done
    done
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches pypi)
    on_client "$DIR" "$BASE" "$PARALLEL" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 n=$3
cd "$base"
# Without a cache uv unpacks into a temporary directory: on disk, not in a small /tmp.
mkdir -p "$base/tmp"
export TMPDIR=$base/tmp
for i in $(seq 1 "$n"); do
  if [ -d "par-$i" ]; then rm -r -- "par-$i"; fi
  mise exec -- uv venv -q "par-$i" --python "$(mise which python)"
done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  UV_NO_CACHE=1 UV_DEFAULT_INDEX=$cache/pypi/simple mise exec -- uv pip install -q \
    --python "par-$i/bin/python" --require-hashes -r set.txt >"par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold installs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
for i in $(seq 1 "$n"); do
  [ -s "par-$i.log" ] && { echo "  install $i:"; tail -5 "par-$i.log"; }
  rm -f -- "par-$i.log"; rm -r -- "par-$i"
done
exit "$fail"
EOF
    check $? "pypi: $PARALLEL parallel cold uv installs succeeded"
    after=$(upstream_fetches pypi)
    lines=$(access_since "$since" | jq -c 'select(.cache == "pypi")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    echo "  upstream requests $((after - before)), distinct objects fetched $distinct, misses $misses"
    [ "$((after - before))" = "$distinct" ] && [ "$misses" = "$distinct" ]
    check $? "pypi: one upstream fetch per object under $PARALLEL parallel installs"
    ;;

  clients)
    before=$(metrics)
    on_client "$DIR" "$BASE" "$HOST" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 host=$3
cd "$base"
fail=0
# uv with [[tool.uv.index]]: the lock records the cache's URLs.
for d in uvproj poetryproj; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
mkdir uvproj
cat >uvproj/pyproject.toml <<TOML
[project]
name = "e2e-uv"
version = "0"
requires-python = ">=3.12"
dependencies = ["requests==2.32.5", "pydantic==2.12.5"]

[[tool.uv.index]]
name = "cache"
url = "$cache/pypi/simple"
default = true
TOML
(cd uvproj && UV_NO_CACHE=1 mise exec -- uv lock -q && UV_NO_CACHE=1 mise exec -- uv sync -q --python "$(mise which python)") ||
  { echo "  uv project failed"; fail=1; }
urls=$(grep -c "url = \"$cache/pypi/files/" uvproj/uv.lock || true)
others=$(grep -E 'url = "https?://' uvproj/uv.lock | grep -vc "$cache/" || true)
echo "  uv.lock: $urls file urls through the cache, $others elsewhere"
[ "$urls" -gt 0 ] && [ "$others" = 0 ] || fail=1
# poetry with a primary source.
mkdir poetryproj
cat >poetryproj/pyproject.toml <<TOML
[project]
name = "e2e-poetry"
version = "0"
requires-python = ">=3.12"
dependencies = ["requests==2.32.5"]

[tool.poetry]
package-mode = false

[[tool.poetry.source]]
name = "cache"
url = "$cache/pypi/simple"
priority = "primary"
TOML
(cd poetryproj && POETRY_VIRTUALENVS_IN_PROJECT=true POETRY_CACHE_DIR="$base/poetry-cache" \
  mise exec -- poetry install -q --no-interaction) || { echo "  poetry failed"; fail=1; }
grep -q "$cache/pypi/files/" poetryproj/poetry.lock 2>/dev/null &&
  echo "  poetry.lock names the cache" || echo "  poetry.lock: no cache urls (it records only hashes)"
if [ -d "$base/poetry-cache" ]; then rm -r -- "$base/poetry-cache"; fi
# pipx, which runs pip, with only PIP_INDEX_URL set.
export PIPX_HOME=$base/pipx PIPX_BIN_DIR=$base/pipx-bin
PIP_INDEX_URL=$cache/pypi/simple PIP_TRUSTED_HOST=$host PIP_NO_CACHE_DIR=1 \
  pipx install -q --python "$(mise which python)" pycowsay >/dev/null || { echo "  pipx failed"; fail=1; }
"$PIPX_BIN_DIR/pycowsay" e2e | grep -q e2e && echo "  pipx: pycowsay runs" || fail=1
for d in pipx pipx-bin uvproj poetryproj; do if [ -d "$d" ]; then rm -r -- "$d"; fi; done
# pip with two caches as index and extra index: both are asked, and either may serve.
venv=$base/venv-extra
mise exec -- python -m venv "$venv"
PIP_TRUSTED_HOST=$host "$venv/bin/pip" install -q --no-cache-dir --disable-pip-version-check \
  --index-url "$cache/pypi-b/simple" --extra-index-url "$cache/pypi/simple" six==1.17.0 ||
  { echo "  pip with an extra index failed"; fail=1; }
rm -r -- "$venv"
exit "$fail"
EOF
    check $? "pypi: uv [[tool.uv.index]], poetry, pipx and pip --extra-index-url through the caches"
    after=$(metrics)
    for cache in pypi pypi-b; do
      printf '  %s: %s page or file requests upstream\n' "$cache" \
        "$(( $(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$after") - \
             $(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$before") ))"
    done
    ;;

  index-paths)
    fresh_store
    first=$(upstream_fetches pypi)
    on_client "$DIR-paths" "$BASE" "$HOST" "$PYTHON" "$UV" "$PATHS_SET" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 host=$3 python=$4 uv=$5 set=$6
mkdir -p "$base"
cd "$base"
printf '[tools]\npython = "%s"\nuv = "%s"\n' "$python" "$uv" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
# One project page, under both paths: the same bytes.
project=$(head -n 1 <<<"$set" | sed -E 's/[=<>!~;[ ].*//')
fail=0
for accept in text/html application/vnd.pypi.simple.v1+json; do
  curl -fsS -H "Accept: $accept" "$cache/pypi/simple/$project/" -o simple.page
  curl -fsS -H "Accept: $accept" "$cache/pypi/index/$project/" -o index.page
  if cmp -s simple.page index.page; then echo "  $project $accept: /index/ and /simple/ equal"
  else echo "  $project $accept: /index/ and /simple/ differ"; fail=1; fi
  rm -- simple.page index.page
done
printf '%s\n' "$set" >paths.in
venv=$base/venv-pip
if [ -d "$venv" ]; then rm -r -- "$venv"; fi
mise exec -- python -m venv "$venv"
"$venv/bin/pip" install -q --no-cache-dir --disable-pip-version-check --only-binary :all: \
  --trusted-host "$host" --index-url "$cache/pypi/index/" -r paths.in
echo "  pip through /index/: $("$venv/bin/pip" list --disable-pip-version-check 2>/dev/null | tail -n +3 | wc -l) packages"
rm -r -- "$venv"
exit "$fail"
EOF
    check $? "pypi: pip install --index-url <cache>/pypi/index/, its page equal to /simple/'s"
    second=$(upstream_fetches pypi)
    echo "  upstream requests for pip through /index/: $((second - first))"
    since=$(server_now)
    on_client "$DIR-paths" "$BASE" "$PATHS_SET" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 set=$3
cd "$base"
venv=$base/venv-uv
if [ -d "$venv" ]; then rm -r -- "$venv"; fi
mise exec -- uv venv -q "$venv" --python "$(mise which python)"
UV_NO_CACHE=1 UV_DEFAULT_INDEX=$cache/pypi/simple/ mise exec -- uv pip install -q \
  --python "$venv/bin/python" --only-binary :all: -r paths.in
echo "  uv through /simple/: $(mise exec -- uv pip list -q --python "$venv/bin/python" | tail -n +3 | wc -l) packages"
rm -r -- "$venv"
EOF
    ok=$?
    third=$(upstream_fetches pypi)
    echo "  upstream requests for uv through /simple/: $((third - second))"
    access_since "$since" | jq -r 'select(.cache == "pypi" and .result != "hit") | "    \(.result) \(.path)"'
    check "$ok" "pypi: uv pip install through /simple/ after pip through /index/"
    [ "$((second - first))" -gt 0 ] && [ "$((third - second))" = 0 ]
    check $? "pypi: the second path's install fetched nothing upstream ($((third - second)))"
    ;;

  legacy)
    for shape in project flat; do
      if [ "$shape" = project ]; then
        cache=pypi prefix=/pypi/index set=$LEGACY_SET local=
      else
        cache=pytorch-cpu prefix=/pytorch-cpu/whl/cpu set=$LEGACY_FLAT_SET local=$LEGACY_LOCAL
      fi
      # The lock a proxy with the old layout would have left: locked through the cache under the
      # old index path, its file URLs rewritten to the old layout.
      on_client "$DIR-legacy-$shape" "$BASE$prefix" "$PYTHON" "$UV" "$set" "$shape" "$local" \
        "$(cat "$E2E_DIR/pypi-legacy-lock.py")" <<'EOF'
set -euo pipefail
base=$HOME/$1 index=$2 python=$3 uv=$4 set=$5 shape=$6 local=$7 rewriter=$8
mkdir -p "$base"
cd "$base"
printf '[tools]\npython = "%s"\nuv = "%s"\n' "$python" "$uv" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
printf '%s\n' "$rewriter" >legacy-lock.py
deps=
for requirement in $set; do deps="$deps\"$requirement\", "; done
if [ -d proj ]; then rm -r -- proj; fi
mkdir proj
cat >proj/pyproject.toml <<TOML
[project]
name = "e2e-legacy"
version = "0"
requires-python = ">=3.12"
dependencies = [${deps%, }]

[tool.uv]
package = false

[[tool.uv.index]]
name = "old"
url = "$index"
default = true
TOML
(cd proj && UV_NO_CACHE=1 mise exec -- uv lock -q --python "$(mise which python)")
mise exec -- python -I legacy-lock.py "$shape" "$index" proj/uv.lock requirements.txt
if [ -n "$local" ]; then
  project=${local%%-*}
  sha=$(curl -fsS -H 'Accept: text/html' "$index/$project/" | grep -o "$local#sha256=[0-9a-f]*" |
    sed -n '1s/.*=//p')
  [ -n "$sha" ] || { echo "  $local is not on $index/$project/"; exit 1; }
  echo "$project @ $index/$local --hash=sha256:$sha" >>requirements.txt
fi
# The first wheel and its PEP 658 metadata by their old URLs, against the page's digests (an
# index with a JSON page: pypi.org's).
if [ "$shape" = project ]; then
  read -r project _ url _ < <(grep '\.whl ' requirements.txt | sed -n 1p)
  filename=${url##*/}
  file=$(curl -fsS -H 'Accept: application/vnd.pypi.simple.v1+json' "$index/$project/" |
    jq -c --arg f "$(printf '%b' "${filename//%/\\x}")" '.files[] | select(.filename == $f)')
  for suffix in '' .metadata; do
    if [ -z "$suffix" ]; then want=$(jq -r .hashes.sha256 <<<"$file")
    else want=$(jq -r '."core-metadata" | if type == "object" then .sha256 else empty end' <<<"$file"); fi
    [ -n "$want" ] || { echo "  $filename$suffix: the page publishes no digest"; continue; }
    got=$(curl -fsS "$url$suffix" | sha256sum | cut -d' ' -f1)
    [ "$got" = "$want" ] || { echo "  $url$suffix: sha256 $got, page says $want"; exit 1; }
    echo "  $filename$suffix by its old url: sha256 as the page publishes"
  done
fi
echo "  uv.lock, as the old proxy left it:"
grep -o 'url = "[^"]*"' proj/uv.lock | grep -v registry | sed -n '1,3s/^/    /p'
echo "  requirements.txt:"
cut -d' ' -f1-3 requirements.txt | sed 's/^/    /'
EOF
      check $? "pypi: a $shape-shape uv.lock and requirements file written in the old layout"
      for tool in uv pip; do
        fresh_store
        for run in cold warm; do
          before=$(upstream_fetches "$cache")
          # The journal's window starts on a whole second: the last run's lines stay out of it.
          sleep 1
          since=$(server_now)
          on_client "$DIR-legacy-$shape" "$tool" "$HOST" <<'EOF'
set -euo pipefail
base=$HOME/$1 tool=$2 host=$3
cd "$base"
venv=$base/venv-$tool
if [ -d "$venv" ]; then rm -r -- "$venv"; fi
mise exec -- uv venv -q "$venv" --python "$(mise which python)"
start=$(date +%s.%N)
if [ "$tool" = uv ]; then
  (cd proj && UV_NO_CACHE=1 UV_PROJECT_ENVIRONMENT=$venv mise exec -- uv sync -q --locked \
    --python "$venv/bin/python")
else
  mise exec -- uv pip install -q --python "$venv/bin/python" pip
  PIP_TRUSTED_HOST=$host "$venv/bin/python" -m pip install -q --no-cache-dir \
    --disable-pip-version-check --no-deps --require-hashes -r requirements.txt
fi
end=$(date +%s.%N)
printf '  %s: %.1f s, installed: %s\n' "$tool" "$(echo "$end - $start" | bc)" \
  "$(mise exec -- uv pip list -q --python "$venv/bin/python" | tail -n +3 | grep -v '^pip ' |
    awk '{print $1 "==" $2}' | tr '\n' ' ')"
rm -r -- "$venv"
EOF
          ok=$?
          fetched=$(($(upstream_fetches "$cache") - before))
          lines=$(access_since "$since" | jq -c --arg c "$cache" 'select(.cache == $c)')
          old=$(jq -r --arg p "$prefix/" 'select((.path | startswith($p)) and (.path | endswith("/") | not)) | .path' <<<"$lines" | wc -l)
          new=$(jq -r 'select(.path | contains("/files/")) | .path' <<<"$lines" | wc -l)
          echo "  upstream requests $fetched; old file urls asked $old, the cache's own $new; by result:"
          by_result <<<"$lines" | sed 's/^/    /'
          check "$ok" "pypi: $tool with a $shape-shape lock, $run"
          [ "$old" -gt 0 ] && [ "$new" = 0 ]
          check $? "pypi: $tool $shape $run asked for the old file urls ($old), never the cache's own"
          if [ "$run" = warm ]; then
            [ "$fetched" = 0 ]
            check $? "pypi: $tool $shape warm fetched nothing upstream ($fetched)"
          fi
        done
      done
    done
    ;;

  large)
    fresh_store
    since=$(server_now)
    on_client "$BASE" "$LARGE_PROJECT" "$LARGE_FILE" <<'EOF'
set -uo pipefail
base=$1 project=$2 file=$3
work=$(mktemp -d -p "$HOME")
cd "$work" || exit 1
accept='application/vnd.pypi.simple.v1+json'
curl -fsS -H "Accept: $accept" "$base/pypi/simple/$project/" -o page.json || exit 1
url=$(jq -r --arg f "$file" '.files[] | select(.filename == $f) | .url' page.json)
want=$(jq -r --arg f "$file" '.files[] | select(.filename == $f) | .hashes.sha256' page.json)
fail=0
if [ -z "$url" ] || [ -z "$want" ]; then echo "  $file is not on the page"; fail=1; fi
for try in cold warm; do
  [ "$fail" = 0 ] || break
  curl -sS -D head.txt "$url" -o file.whl || { echo "  $try: the download failed"; fail=1; }
  got=$(sha256sum file.whl | cut -d' ' -f1)
  echo "  $try: $(stat -c %s file.whl) bytes, sha256 $got;" \
    "$(grep -i '^cache-status:' head.txt | tr -d '\r')"
  [ "$got" = "$want" ] || { echo "  $try: not the index's sha256 $want"; fail=1; }
done
grep -qi '^cache-status:.*hit' head.txt || { echo "  warm: not a hit"; fail=1; }
for f in page.json head.txt file.whl; do rm -f -- "$f"; done
rmdir -- "$work"
exit "$fail"
EOF
    check $? "pypi: $LARGE_FILE served whole, hashing to the index's sha256, then a hit"
    on_server "$E2E_UNIT" "$since" <<'EOF'
journalctl -u "$1" --since "$2" -o cat --no-pager | grep '^{' |
  jq -c 'select(.fields.message? // "" | test("in parts|validator|changed upstream|a part"))
    | {level, message: .fields.message, key: .fields.key, size: .fields.size,
       connections: .fields.connections, reason: .fields.reason}' >parts.log
cat parts.log
grep -q '"fetching in parts"' parts.log && ! grep -q '"level":"WARN"' parts.log
status=$?
rm -- parts.log
exit "$status"
EOF
    check $? "pypi: $LARGE_FILE fetched in parts, with no part failing"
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
    check $? "pypi: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
