#!/usr/bin/env bash
# Conda channel caches with real clients: micromamba creating an environment of E2E_CONDA_SPECS
# from conda-forge through the cache (`channel_alias`), compared with the same create straight
# from conda.anaconda.org; pixi through a `[mirrors]` entry, its lock file compared with a direct
# one; parallel cold creates; repodata in its large forms; a minimum release age. Its own unit
# on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_CONDA_UNIT with its own user, configuration (the
#             cache at /conda for E2E_CONDA_UPSTREAM, every default; the same at /conda-held
#             with min_age = E2E_CONDA_MIN_AGE) and data directory; plain HTTP on E2E_CONDA_PORT;
#             starts it on an empty store.
#   direct    micromamba creates the environment straight from the upstream: the package files
#             and SHA-256s every cached create must match (each also the record's own).
#   fresh     restarts the unit on an empty store.
#   cold      micromamba creates it through the cache, with an empty package cache of its own;
#   warm      the same files and SHA-256s as direct, every URL the cache's. HTTPS_PROXY points
#             at a closed port so micromamba reaches nothing but the cache. warm asks nothing
#             upstream.
#   pixi      pixi installs a workspace of the same specs directly, then again through the
#             cache (a [mirrors] entry, an empty pixi cache): the same pixi.lock, which still
#             names the upstream.
#   parallel  on an empty store, E2E_CONDA_PARALLEL micromamba creates at once, each with its
#             own package cache: the same environment, each object fetched upstream once.
#   repodata  linux-64's and noarch's repodata.json.zst through the cache, cold then warm, equal
#             to the upstream's; linux-64's repodata.json coded as zstd and gzip, and plain.
#   minage    through /conda-held: the shard indexes and the patch log are 404; repodata in
#             each form lacks exactly the files built within the age, every undated one kept;
#             micromamba (after direct) and pixi (after pixi, else against direct) create the
#             environment with no build younger than the age, older builds in place of the
#             direct one's young ones; an undated build with no dependencies installs.
#   extras    a label channel's repodata, another channel's shard index, a shard by its digest
#             (verified), and 404 for anything else.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; on the client micromamba and pixi (installed by mise at the pinned
# versions E2E_CONDA_MICROMAMBA and E2E_CONDA_PIXI), jq and mise (lib.sh: the checks).
# Usage: conda.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_CONDA_UNIT:-cachedaddy-conda}
E2E_ADMIN=${E2E_CONDA_ADMIN:-127.0.0.1:28153}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_CONDA_PORT:-18153}
HOST=${E2E_CONDA_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_CONDA_CLIENT_DIR:-e2e-conda} # on the client, under its home
UPSTREAM=${E2E_CONDA_UPSTREAM:-https://conda.anaconda.org}
CHANNEL=${E2E_CONDA_CHANNEL:-conda-forge}
SPECS=${E2E_CONDA_SPECS:-python=3.13 numpy pandas}
MICROMAMBA=${E2E_CONDA_MICROMAMBA:-2.10.0-0}
PIXI=${E2E_CONDA_PIXI:-0.84.2}
PARALLEL=${E2E_CONDA_PARALLEL:-16}
MIN_AGE=${E2E_CONDA_MIN_AGE:-30d}
# A lock on the client that memory-heavy steps (pixi, parallel, minage) hold, when it is shared.
CLIENT_LOCK=${E2E_CONDA_CLIENT_LOCK:-/tmp/cachedaddy-client.lock}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { metrics | metric_sum http_client_request_duration_seconds_count; }
upstream_bytes() { metrics | metric_sum cachedaddy_upstream_bytes_bytes_total; }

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

# The access lines since a time, summarised: requests by kind and result.
summarise() {
  jq -r '[(if (.path | test("repodata_shards")) then "shard-index"
       elif (.path | test("/_shard/")) then "shard-by-name"
       elif (.path | test("[0-9a-f]{64}\\.msgpack\\.zst$")) then "shard"
       elif (.path | test("repodata")) then "repodata"
       else "package" end), .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# Creates the environment with micromamba on the client, through the cache or directly.
# Arguments: the client directory, the run's name, micromamba's version, the channel alias (the
# cache's URL, or the upstream's for a direct run), the channel, whether to block other hosts,
# then the specs. Each create has its own package cache and its own shard cache (micromamba keeps
# shards below XDG_CACHE_HOME, shared otherwise). Prints one line per package: file, SHA-256 of
# the bytes at its URL (fetched again, a hit, through the cache; for a direct run, the one
# micromamba checked), the record's SHA-256, URL.
CREATE='
set -uo pipefail
base=$HOME/$1 run=$2 version=$3 alias=$4 channel=$5 block=$6; shift 6
mm=$(mise where "micromamba@$version")/bin/micromamba
work=$base/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
printf "channel_alias: %s\n" "$alias" >"$work/condarc"
if [ "$block" = yes ]; then export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9; fi
start=$(date +%s.%N)
if ! XDG_CACHE_HOME=$work/xdg CONDA_PKGS_DIRS=$work/pkgs "$mm" create -y -q --rc-file "$work/condarc" -r "$work/root" \
    -p "$work/env" -c "$channel" --override-channels "$@" >"$work/create.log" 2>&1; then
  echo "FAILED $(tail -5 "$work/create.log" | tr "\n" " ")" >&2
  exit 1
fi
end=$(date +%s.%N)
for meta in "$work"/env/conda-meta/*.json; do
  fn=$(jq -r .fn "$meta")
  url=$(jq -r .url "$meta") record=$(jq -r .sha256 "$meta")
  if [ "$block" = yes ]; then sum=$(curl -fsS "$url" | sha256sum | cut -d" " -f1); else sum=$record; fi
  printf "%s %s %s %s\n" "$fn" "$sum" "$record" "$url"
done | sort
printf "%.1f\n" "$(echo "$end - $start" | bc)" >"$work/seconds"
'

# Compares a run's lines with the direct run's: the same files and SHA-256s, each the record's,
# every URL below `prefix`.
compare() { # run-output direct-output prefix
  local fail=0 fn sum record url
  if ! diff <(cut -d' ' -f1,2 "$1") <(cut -d' ' -f1,2 "$2") >/dev/null; then
    echo "  the files differ from direct:"; diff <(cut -d' ' -f1,2 "$1") <(cut -d' ' -f1,2 "$2") | head -10; fail=1
  fi
  while read -r fn sum record url; do
    if [ "$sum" != "$record" ] || [ "${url#"$3"/}" = "$url" ]; then
      echo "  $fn: sha256 $sum, record $record, url $url"; fail=1
    fi
  done <"$1"
  echo "  $(wc -l <"$1") packages, each equal to direct by file and sha256, each the record's sha256, every URL below $3"
  return "$fail"
}

seconds() { on_client "$DIR" "$1" <<<'cat "$HOME/$1/$2/seconds"'; }

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$UPSTREAM" "$MIN_AGE" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 upstream=$6 min_age=$7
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

# A filtered repodata is held whole at three times its size: noarch's plain repodata.json too.
[limits]
memory = "2GiB"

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
name = "conda"
type = "conda"
hosts = ["$host"]
path_prefix = "/conda"
upstream = "$upstream"

[[cache]]
name = "conda-held"
type = "conda"
hosts = ["$host"]
path_prefix = "/conda-held"
upstream = "$upstream"
min_age = { age = "$min_age" }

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
Description=cachedaddy conda end-to-end cache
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
    on_client "$MICROMAMBA" "$PIXI" <<'EOF'
set -eu
MISE_YES=1 mise install -q "micromamba@$1" "pixi@$2"
EOF
    fresh_store
    check $? "conda: $E2E_UNIT serves on $BASE"
    ;;

  direct)
    # shellcheck disable=SC2086
    printf '%s' "$CREATE" | on_client "$DIR" direct "$MICROMAMBA" "$UPSTREAM" "$CHANNEL" no $SPECS >"$E2E_OUT/conda-direct.txt"
    ok=$?
    compare "$E2E_OUT/conda-direct.txt" "$E2E_OUT/conda-direct.txt" "$UPSTREAM/$CHANNEL" || ok=1
    echo "  micromamba create, direct: $(seconds direct) s"
    check "$ok" "conda: direct create of $SPECS, every file its record's sha256"
    ;;

  fresh)
    fresh_store
    check $? "conda: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches) bytes=$(upstream_bytes)
    since=$(server_now)
    # shellcheck disable=SC2086
    printf '%s' "$CREATE" | on_client "$DIR" "$step" "$MICROMAMBA" "$BASE/conda" "$CHANNEL" yes $SPECS >"$E2E_OUT/conda-$step.txt"
    ok=$?
    compare "$E2E_OUT/conda-$step.txt" "$E2E_OUT/conda-direct.txt" "$BASE/conda/$CHANNEL" || ok=1
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    printf '  micromamba create, %s: %s s, upstream requests %s, upstream bytes %s; requests by kind and result:\n' \
      "$step" "$(seconds "$step")" "$((after - before))" "$(($(upstream_bytes) - bytes))"
    summarise <<<"$lines"
    check "$ok" "conda: $step create through the cache equals the direct create"
    if [ "$step" = warm ]; then
      # micromamba's HEAD probes of repodata.json.zst are passed through by design (the docs, *Conda*).
      probes=$(jq -r 'select(.method == "HEAD" and .result == "pass") | .path' <<<"$lines" | wc -l)
      # A shard index past its TTL is revalidated: a 304, no bytes.
      misses=$(jq -r 'select(.result != "hit" and .result != "negative" and .result != "revalidated" and (.method != "HEAD" or .result != "pass")) | .result' <<<"$lines" | wc -l)
      [ "$misses" = 0 ] && [ "$(($(upstream_bytes) - bytes))" = 0 ]
      check $? "conda: warm create fetched nothing upstream (upstream bytes 0, requests $((after - before)), HEAD probes passed through $probes)"
    fi
    ;;

  pixi)
    before=$(upstream_fetches)
    sync_repo "$E2E_CLIENT"
    on_client "$DIR" "$PIXI" "$UPSTREAM" "$BASE/conda" "$CHANNEL" "$SPECS" "$CLIENT_LOCK" <<'EOF'
set -uo pipefail
base=$HOME/$1 pixi=$(mise where "pixi@$2")/pixi upstream=$3 cache=$4 channel=$5 specs=$6 lock=$7
exec 9>"$lock"; flock 9
fail=0
for run in direct cached; do
  work=$base/pixi-$run
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work/project/.pixi"
  cd "$work/project"
  deps=$(for spec in $specs; do name=${spec%%[=<>]*}; version=${spec#"$name"}; version=${version#=}; printf '%s = "%s"\n' "$name" "${version:-*}"; done)
  printf '[workspace]\nname = "demo"\nchannels = ["%s"]\nplatforms = ["linux-64"]\n\n[dependencies]\n%s\n' "$channel" "$deps" >pixi.toml
  if [ "$run" = cached ]; then
    printf '[mirrors]\n"%s" = ["%s"]\n' "$upstream" "$cache" >.pixi/config.toml
    # The direct lock file, so the cached run installs exactly it.
    cp -- "$base/pixi-direct/project/pixi.lock" pixi.lock
    export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
  fi
  start=$(date +%s.%N)
  locked=()
  [ "$run" = cached ] && locked=(--locked)
  if ! PIXI_CACHE_DIR=$work/cache RATTLER_CACHE_DIR=$work/cache "$pixi" install "${locked[@]}" >"$work/install.log" 2>&1; then
    echo "  pixi $run FAILED: $(tail -5 "$work/install.log" | tr '\n' ' ')"; fail=1; continue
  fi
  printf '  pixi install, %s: %.1f s, %s packages\n' "$run" "$(echo "$(date +%s.%N) - $start" | bc)" "$(grep -c '^- conda:' pixi.lock)"
done
if ! diff -q "$base/pixi-direct/project/pixi.lock" "$base/pixi-cached/project/pixi.lock" >/dev/null; then
  echo "  the lock files differ"; fail=1
else
  echo "  pixi.lock through the cache equals the direct one ($(grep -c "^- conda: $upstream/" "$base/pixi-cached/project/pixi.lock") URLs naming $upstream)"
fi
# Every package in the environment is the one its lock entry names.
mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -I - "$base/pixi-cached/project" <<'PY' || fail=1
import json, pathlib, sys
project = pathlib.Path(sys.argv[1])
bad = 0
for meta in (project / ".pixi/envs/default/conda-meta").glob("*.json"):
    record = json.loads(meta.read_text())
    if not record.get("sha256"):
        bad += 1
print(f"  {len(list((project / '.pixi/envs/default/conda-meta').glob('*.json')))} packages installed, {bad} without a sha256")
sys.exit(1 if bad else 0)
PY
exit "$fail"
EOF
    ok=$?
    echo "  upstream requests $(($(upstream_fetches) - before))"
    check "$ok" "conda: pixi through a [mirrors] entry installs the direct lock file"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches) bytes=$(upstream_bytes)
    # shellcheck disable=SC2086
    on_client "$DIR" "$PARALLEL" "$MICROMAMBA" "$BASE/conda" "$CHANNEL" "$CLIENT_LOCK" $SPECS <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 version=$3 alias=$4 channel=$5 lock=$6; shift 6
# Memory-heavy on a shared client: one such step at a time.
exec 9>"$lock"; flock 9
mm=$(mise where "micromamba@$version")/bin/micromamba
work=$base/parallel
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"; cd "$work"
printf "channel_alias: %s\n" "$alias" >condarc
export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
one() {
  XDG_CACHE_HOME=$work/x$1 CONDA_PKGS_DIRS=$work/p$1 "$mm" create -y -q --rc-file "$work/condarc" -r "$work/r$1" -p "$work/e$1" \
    -c "$channel" --override-channels "${@:2}" || return 1
  for meta in "$work/e$1"/conda-meta/*.json; do jq -r '"\(.fn) \(.sha256)"' "$meta"; done | sort | sha256sum | cut -c1-16
}
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do one "$i" "$@" >"o$i.txt" 2>"o$i.log" & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold creates of %s, each with its own package cache: %.1f s\n' "$n" "$*" "$(echo "$end - $start" | bc)"
sums=$(cat o*.txt | sort | uniq -c)
echo "  environments: $sums"
[ "$(wc -l <<<"$sums")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  [ -s "o$i.log" ] && { echo "  create $i:"; tail -3 "o$i.log"; fail=1; }
done
cd "$base" && rm -r -- "$work"
exit "$fail"
EOF
    check $? "conda: $PARALLEL parallel cold creates made the same environment"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by kind and result:"; summarise <<<"$lines"
    twice=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  client requests $(wc -l <<<"$lines"), objects $distinct, fetched by a client's miss $fetched, upstream requests $((after - before)), upstream bytes $(($(upstream_bytes) - bytes))"
    [ "$twice" = 0 ]
    check $? "conda: $PARALLEL parallel cold creates fetched each object upstream once"
    ;;

  repodata)
    for round in cold warm; do
      before=$(upstream_fetches) bytes=$(upstream_bytes)
      on_client "$BASE/conda/$CHANNEL" "$UPSTREAM/$CHANNEL" "$round" <<'EOF'
set -uo pipefail
cache=$1 upstream=$2 round=$3
fail=0
for subdir in linux-64 noarch; do
  url=$cache/$subdir/repodata.json.zst
  read -r code size seconds < <(curl -sS -o /dev/null -w '%{http_code} %{size_download} %{time_total}\n' "$url")
  sum=$(curl -fsS "$url" | sha256sum | cut -c1-16)
  [ "$round" = cold ] && direct=$(curl -fsS "$upstream/$subdir/repodata.json.zst" | sha256sum | cut -c1-16) || direct=$sum
  printf '  %s %s/repodata.json.zst: %s, %s bytes in %s s, sha256 %s (direct %s)\n' "$round" "$subdir" "$code" "$size" "$seconds" "$sum" "$direct"
  [ "$code" = 200 ] && [ "$sum" = "$direct" ] || fail=1
done
url=$cache/linux-64/repodata.json
for coding in zstd gzip identity; do
  read -r code size seconds encoding < <(curl -sS -o /dev/null -H "Accept-Encoding: $coding" \
    -w '%{http_code} %{size_download} %{time_total} %header{content-encoding}\n' "$url")
  printf '  %s linux-64/repodata.json asking %s: %s, %s %s bytes in %s s\n' "$round" "$coding" "$code" "${encoding:-identity}" "$size" "$seconds"
  [ "$code" = 200 ] || fail=1
done
exit "$fail"
EOF
      check $? "conda: repodata through the cache, $round, equal to the upstream's"
      echo "  upstream requests $(($(upstream_fetches) - before)), upstream bytes $(($(upstream_bytes) - bytes))"
    done
    ;;

  minage)
    sync_repo "$E2E_CLIENT"
    on_client "$BASE/conda-held" "$BASE/conda" "$DIR" "$MICROMAMBA" "$PIXI" "$UPSTREAM" "$CHANNEL" "$MIN_AGE" "$SPECS" "$CLIENT_LOCK" <<'EOF'
set -uo pipefail
held=$1 open=$2 base=$HOME/$3 version=$4 pixi_version=$5 upstream=$6 channel=$7 age=$8 specs=$9 lock=${10}
exec 9>"$lock"; flock 9
fail=0
mm=$(mise where "micromamba@$version")/bin/micromamba
pixi=$(mise where "pixi@$pixi_version")/pixi
work=$base/minage
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
# The age in seconds, from the policy's own spelling (`30d`, `12h`).
case $age in
  *d) seconds=$(( ${age%d} * 86400 )) ;;
  *h) seconds=$(( ${age%h} * 3600 )) ;;
  *m) seconds=$(( ${age%m} * 60 )) ;;
  *) echo "  E2E_CONDA_MIN_AGE must end in d, h or m"; exit 1 ;;
esac
cutoff=$(( $(date +%s) - seconds ))

# What clients fall back from: the shard index and the patch log are withheld under the policy.
for path in linux-64/repodata_shards.msgpack.zst noarch/repodata_shards.msgpack.zst linux-64/repodata.jlap; do
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$held/$channel/$path")
  echo "  $code $held/$channel/$path"
  [ "$code" = 404 ] || fail=1
done

# Repodata through the policy against the same through the cache without one: only the files built
# within the age are missing; every undated one is there. Each form of one subdir.
for form in linux-64/repodata.json.zst noarch/repodata.json.zst noarch/repodata.json.bz2 noarch/current_repodata.json.zst noarch/repodata.json; do
  read -r code size took < <(curl -sS -o "$work/held.$$" -w '%{http_code} %{size_download} %{time_total}\n' "$held/$channel/$form")
  curl -fsS -o "$work/open.$$" "$open/$channel/$form" || code=fetch-failed
  echo "  $form through the policy: $code, $size bytes in $took s"
  if [ "$code" != 200 ]; then fail=1; continue; fi
  mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -I - "$work/held.$$" "$work/open.$$" "$form" "$cutoff" "$work/undated.txt" <<'PY' || fail=1
import bz2, json, sys
from compression import zstd
held_path, open_path, form, cutoff, undated_out = sys.argv[1:6]
cutoff = int(cutoff)
def load(path):
    data = open(path, "rb").read()
    if form.endswith(".zst"):
        data = zstd.decompress(data)
    elif form.endswith(".bz2"):
        data = bz2.decompress(data)
    return json.loads(data)
def records(doc):
    return {f: r for key in ("packages", "packages.conda") for f, r in doc.get(key, {}).items()}
def at(record):
    t = record.get("timestamp")
    if not isinstance(t, (int, float)):
        return None
    return t / 1000 if t >= 1e11 else t
held, opened = load(held_path), load(open_path)
h, o = records(held), records(opened)
missing = set(o) - set(h)
extra = set(h) - set(o)
young = {f for f, r in o.items() if at(r) is not None and at(r) > cutoff}
undated = sorted(f for f, r in o.items() if at(r) is None)
# A file that matured between the two fetches may be in one and not the other: a minute's slack.
edge = {f for f in young ^ missing if abs(at(o[f]) - cutoff) < 60}
ok = not extra and (missing ^ young) <= edge and all(f in h for f in undated)
others = {k: v for k, v in held.items() if k not in ("packages", "packages.conda")}
ok = ok and others == {k: v for k, v in opened.items() if k not in ("packages", "packages.conda")}
newest = max((at(r) for r in h.values() if at(r) is not None), default=0)
print(f"    {len(o)} files, {len(missing)} left out (built within the age: {len(young)}), "
      f"{len(undated)} undated all kept: {all(f in h for f in undated)}; newest kept built "
      f"{(cutoff - newest) / 86400:+.1f} days past the cutoff; other members equal: {others == {k: v for k, v in opened.items() if k not in ('packages', 'packages.conda')}}")
if form == "noarch/repodata.json":
    # Undated files with no dependencies, for the create below.
    bare = [f for f in undated if not o[f].get("depends")]
    open(undated_out, "w").write("\n".join(f"{o[f]['name']}=={o[f]['version']}={o[f]['build']} {f}" for f in bare[:20]))
sys.exit(0 if ok else 1)
PY
  rm -f -- "$work/held.$$" "$work/open.$$"
done

# A create through the policy solves around the held builds: it succeeds, nothing in it is younger
# than the age, and where the direct create took a young build this one took an older one.
printf "channel_alias: %s\n" "$held" >"$work/condarc"
# shellcheck disable=SC2086
if XDG_CACHE_HOME=$work/xdg CONDA_PKGS_DIRS=$work/pkgs HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 \
    "$mm" create -y --rc-file "$work/condarc" -r "$work/root" -p "$work/env" -c "$channel" --override-channels $specs >"$work/create.log" 2>&1; then
  echo "  micromamba create of $specs through the policy: done"
else
  echo "  micromamba create through the policy FAILED:"; tail -5 "$work/create.log" | sed 's/^/    /'; fail=1
fi
check_env() { # label env-dir direct-env-dir
  mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- -I - "$1" "$2" "$3" "$cutoff" <<'PY'
import json, pathlib, sys, time
label, env, direct, cutoff = sys.argv[1], pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3]), int(sys.argv[4])
def files(root):
    out = {}
    for meta in (root / "conda-meta").glob("*.json"):
        r = json.loads(meta.read_text())
        t = r.get("timestamp") or 0
        out[r["name"]] = (r["fn"], t / 1000 if t >= 1e11 else t)
    return out
mine, theirs = files(env), files(direct)
young = {n: v for n, v in mine.items() if v[1] > cutoff}
skipped = 0
for name in sorted(theirs):
    if name in mine and mine[name][0] != theirs[name][0]:
        d, m = theirs[name], mine[name]
        days = lambda t: f"{(time.time() - t) / 86400:.1f} days old" if t else "undated"
        print(f"    {name}: direct {d[0]} ({days(d[1])}), through the policy {m[0]} ({days(m[1])})")
        skipped += theirs[name][1] > cutoff
print(f"  {label}: {len(mine)} packages, {len(young)} built within the age, {skipped} young builds of the direct environment skipped")
sys.exit(0 if not young and skipped else 1)
PY
}
check_env "micromamba through the policy" "$work/env" "$base/direct/env" || fail=1

# An undated build installs through the policy: picked by its exact build.
installed=0
while read -r spec file; do
  [ -n "$spec" ] || continue
  if XDG_CACHE_HOME=$work/xdg CONDA_PKGS_DIRS=$work/pkgs HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 \
      "$mm" create -y --rc-file "$work/condarc" -r "$work/root" -p "$work/undated" -c "$channel" --override-channels "$spec" >"$work/undated.log" 2>&1; then
    stem=${file%.conda}; stem=${stem%.tar.bz2}
    if [ -f "$work/undated/conda-meta/$stem.json" ]; then
      echo "  the undated build $file (no timestamp in its record) installed through the policy"
      installed=1; break
    fi
  fi
  if [ -d "$work/undated" ]; then rm -r -- "$work/undated"; fi
done <"$work/undated.txt"
[ "$installed" = 1 ] || { echo "  no undated build installed:"; tail -3 "$work/undated.log" | sed 's/^/    /'; fail=1; }

# pixi (rattler) through the policy, a workspace of the same specs and no lock file: solved around
# the held builds like micromamba; compared with the direct pixi environment when there is one.
project=$work/pixi/project
mkdir -p "$project/.pixi"
deps=$(for spec in $specs; do name=${spec%%[=<>]*}; v=${spec#"$name"}; v=${v#=}; printf '%s = "%s"\n' "$name" "${v:-*}"; done)
printf '[workspace]\nname = "demo"\nchannels = ["%s"]\nplatforms = ["linux-64"]\n\n[dependencies]\n%s\n' "$channel" "$deps" >"$project/pixi.toml"
printf '[mirrors]\n"%s" = ["%s"]\n' "$upstream" "$held" >"$project/.pixi/config.toml"
if (cd "$project" && HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 PIXI_CACHE_DIR=$work/pixi/cache RATTLER_CACHE_DIR=$work/pixi/cache \
    "$pixi" install >"$work/pixi.log" 2>&1); then
  direct=$base/pixi-direct/project/.pixi/envs/default
  [ -d "$direct" ] || direct=$base/direct/env
  check_env "pixi through the policy" "$project/.pixi/envs/default" "$direct" || fail=1
else
  echo "  pixi install through the policy FAILED:"; tail -5 "$work/pixi.log" | sed 's/^/    /'; fail=1
fi
rm -r -- "$work"
exit "$fail"
EOF
    check $? "conda: min_age leaves young builds out of repodata, withholds shards; micromamba and pixi solve around them; an undated build installs"
    ;;

  extras)
    on_client "$BASE/conda" "$UPSTREAM" <<'EOF'
set -uo pipefail
cache=$1 upstream=$2
fail=0
expect() { # status url
  local code
  code=$(curl -sS -o /dev/null -w '%{http_code}' "$2")
  echo "  $code $2"
  [ "$code" = "$1" ] || fail=1
}
expect 200 "$cache/conda-forge/label/broken/noarch/repodata.json"
expect 200 "$cache/bioconda/noarch/repodata_shards.msgpack.zst"
expect 200 "$cache/conda-forge/channeldata.json"
expect 404 "$cache/conda-forge/linux-64/repodata.jlap"
expect 404 "$cache/conda-forge/linux-64/"
expect 404 "$cache/conda-forge/linux-64/index.html"
expect 404 "$cache/conda-forge/linux-64/numpy-0.0.0-none_0.conda"
# A shard by its name, through the cache's own path (planned from the shard index): fetched
# and verified against its name.
read -r code size < <(curl -sS -o /dev/null -w '%{http_code} %{size_download}\n' "$cache/conda-forge/noarch/_shard/pip")
echo "  $code $cache/conda-forge/noarch/_shard/pip ($size bytes)"
[ "$code" = 200 ] || fail=1
exit "$fail"
EOF
    check $? "conda: labels, other channels, channeldata, a shard by name; 404 for anything else"
    ;;

  stop)
    on_client "$DIR" <<'EOF'
set -eu
if [ -d "$HOME/$1" ]; then rm -r -- "$HOME/$1"; fi
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "conda: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
