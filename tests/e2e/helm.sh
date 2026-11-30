#!/usr/bin/env bash
# Helm chart repository caches with the real helm client, Helm 3 and Helm 4: `helm repo add`,
# `helm pull` and `helm install --dry-run=client` of charts from public HTTP repositories
# through the cache, compared with the same commands straight from the repositories; parallel
# cold pulls. Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_HELM_UNIT with its own user, configuration (one
#             cache per repository of E2E_HELM_REPOS at /helm/<name>, every default) and data
#             directory; plain HTTP on E2E_HELM_PORT; starts it on an empty store.
#   direct    adds each repository straight from its server and pulls each chart of
#             E2E_HELM_CHARTS (its latest version): the version and SHA-256 every cached pull
#             must match, and that SHA-256 is the index's digest.
#   fresh     restarts the unit on an empty store.
#   cold      for each helm of E2E_HELM_BINS: `helm repo add` of the cache, `helm pull` of each
#   warm      chart, the same version and bytes as direct and the digest the cache's index
#             gives; `helm install --dry-run=client` of each (`helm template` with Helm 3, whose
#             client dry run still asks a cluster); a chart's provenance file where the
#             repository has one, equal to the direct one. HTTPS_PROXY points at a closed port so
#             helm reaches nothing but the cache. warm asks nothing upstream.
#   parallel  on an empty store, E2E_HELM_PARALLEL helm homes add the cache and pull every
#             chart at once: each chart fetched upstream once.
#   dependency  a chart whose Chart.yaml dependency names the cache as its repository:
#             `helm dependency update` and `helm template`, with the last helm of E2E_HELM_BINS.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; helm binaries on the client (E2E_HELM_BINS, under its home). Usage:
# helm.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_HELM_UNIT:-cachedaddy-helm}
E2E_ADMIN=${E2E_HELM_ADMIN:-127.0.0.1:28159}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_HELM_PORT:-18159}
HOST=${E2E_HELM_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_HELM_CLIENT_DIR:-e2e-helm} # on the client, under its home
# Repositories as <name>=<url>: charts beside the index (relative urls), and two on GitHub Pages
# whose charts are GitHub release assets.
REPOS=${E2E_HELM_REPOS:-jetstack=https://charts.jetstack.io ingress-nginx=https://kubernetes.github.io/ingress-nginx prometheus-community=https://prometheus-community.github.io/helm-charts}
CHARTS=${E2E_HELM_CHARTS:-jetstack/cert-manager ingress-nginx/ingress-nginx prometheus-community/prometheus-node-exporter}
# The helm binaries to run, under the client's home.
BINS=${E2E_HELM_BINS:-tools/helm/linux-amd64/helm tools/helm/v4/linux-amd64/helm}
PARALLEL=${E2E_HELM_PARALLEL:-16}
DATA=/var/lib/$E2E_UNIT

upstream_fetches() { # upstream requests of every cache so far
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

# The access lines since a time, summarised: requests by cache, kind and result.
summarise() {
  jq -r '[.cache, (if (.path | endswith("/index.yaml")) then "index"
       elif (.path | endswith(".prov")) then "prov" else "chart" end), .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# Adds repositories and pulls charts on the client, through the cache or directly. Arguments:
# the client directory, the run's name, the helm binary, the cache's URL ("" for direct), the
# repositories, then the charts. Prints one line per chart: chart, version, SHA-256, the index's
# digest for it, the dry-run install's result, the provenance file's SHA-256 (or none).
PULL='
set -uo pipefail
base=$HOME/$1 run=$2 helm=$HOME/$3 cache=$4 repos=$5; shift 5
work=$base/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work/charts"
export HELM_CACHE_HOME=$work/cache HELM_CONFIG_HOME=$work/config HELM_DATA_HOME=$work/data
if [ -n "$cache" ]; then export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9; fi
fail=0
for repo in $repos; do
  name=${repo%%=*} url=${repo#*=}
  [ -n "$cache" ] && url=$cache/helm/$name
  "$helm" repo add "$name" "$url" >"$work/add.log" 2>&1 || { echo "repo add $name FAILED: $(cat "$work/add.log")"; fail=1; }
done
for chart in "$@"; do
  name=${chart%%/*}
  rm -f -- "$work/charts/"*
  if ! "$helm" pull "$chart" -d "$work/charts" >"$work/pull.log" 2>&1; then
    echo "$chart FAILED $(tr "\n" " " <"$work/pull.log")"; fail=1; continue
  fi
  file=$(ls "$work/charts")
  version=${file%.tgz}; version=${version##*-}
  sum=$(sha256sum "$work/charts/$file" | cut -d" " -f1)
  index=$HELM_CACHE_HOME/repository/$name-index.yaml
  digest=$(awk -v f="$file" "/^    digest:/ { d = \$2 } /^    - / && index(\$0, f) { print d; exit }" "$index")
  link=$(awk -v f="$file" "/^    - / && index(\$0, f) { gsub(/^    - \"?|\"$/, \"\"); print; exit }" "$index")
  # Helm 4 renders a client dry run offline; Helm 3 still asks a cluster for its version, so
  # there it renders the chart with `helm template` instead.
  if "$helm" install demo "$work/charts/$file" --dry-run=client >"$work/install.log" 2>&1; then install=ok
  elif grep -q "cluster unreachable" "$work/install.log" && "$helm" template demo "$work/charts/$file" >"$work/install.log" 2>&1; then install=template
  else install=FAILED; fail=1; fi
  case $link in
    *://*) ;;
    *) for repo in $repos; do [ "${repo%%=*}" = "$name" ] && link=${repo#*=}/$link; done ;;
  esac
  prov=$(curl -fsSL "$link.prov" 2>/dev/null | sha256sum | cut -c1-16)
  [ "$prov" = "$(printf "" | sha256sum | cut -c1-16)" ] && prov=none
  printf "%s %s %s %s %s %s\n" "$chart" "$version" "$sum" "$digest" "$install" "$prov"
done
exit "$fail"
'

# Compares a run's lines with the direct run's: the same version, bytes and provenance; the
# bytes are the index's digest; the dry run installs.
compare() { # run-output direct-output
  local fail=0 chart version sum digest install prov
  while read -r chart version sum digest install prov; do
    want=$(awk -v c="$chart" '$1 == c { print $2, $3, $6 }' "$2")
    if [ "$version $sum $prov" = "$want" ] && [ "$sum" = "$digest" ] && [ "$install" != FAILED ]; then
      echo "  $chart $version: sha256 ${sum:0:16} equal to direct and to the index's digest, dry-run install $install, provenance $prov"
    else
      echo "  $chart $version: sha256 $sum digest $digest install $install prov $prov; direct: $want"; fail=1
    fi
  done <"$1"
  return "$fail"
}

cache_blocks() {
  local name
  for repo in $REPOS; do
    name=${repo%%=*}
    printf '[[cache]]\nname = "%s"\ntype = "helm"\nhosts = ["%s"]\npath_prefix = "/helm/%s"\nupstream = "%s"\n\n' \
      "$name" "$HOST" "$name" "${repo#*=}"
  done
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$(cache_blocks)" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 caches=$5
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

$caches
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
Description=cachedaddy Helm end-to-end cache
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
    check $? "helm: $E2E_UNIT serves on $BASE"
    ;;

  direct)
    bin=${BINS%% *}
    # shellcheck disable=SC2086
    printf '%s' "$PULL" | on_client "$DIR" direct "$bin" "" "$REPOS" $CHARTS >"$E2E_OUT/helm-direct.txt"
    ok=$?
    sed 's/^/  /' "$E2E_OUT/helm-direct.txt"
    while read -r chart _ sum digest _; do [ "$sum" = "$digest" ] || { echo "  $chart: sha256 $sum, index digest $digest"; ok=1; }; done <"$E2E_OUT/helm-direct.txt"
    check "$ok" "helm: direct pulls of $CHARTS, each the index's digest"
    ;;

  fresh)
    fresh_store
    check $? "helm: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    for bin in $BINS; do
      run=$step-$(basename "$(dirname "$(dirname "$bin")")")
      before=$(upstream_fetches)
      since=$(server_now)
      start=$(date +%s.%N)
      # shellcheck disable=SC2086
      printf '%s' "$PULL" | on_client "$DIR" "$run" "$bin" "$BASE" "$REPOS" $CHARTS >"$E2E_OUT/helm-$run.txt"
      ok=$?
      end=$(date +%s.%N)
      compare "$E2E_OUT/helm-$run.txt" "$E2E_OUT/helm-direct.txt" || ok=1
      after=$(upstream_fetches)
      lines=$(access_since "$since")
      printf '  %s: %.1f s, upstream requests %s; requests by cache, kind and result:\n' "$bin" "$(echo "$end - $start" | bc)" "$((after - before))"
      summarise <<<"$lines"
      check "$ok" "helm: $run ($bin) pulls through the cache equal the direct pulls"
      if [ "$step" = warm ]; then
        # A remembered 404 (a chart without a provenance file) is answered without upstream too.
        misses=$(jq -r 'select(.result != "hit" and .result != "negative") | .result' <<<"$lines" | wc -l)
        [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
        check $? "helm: $run asked nothing upstream (upstream requests $((after - before)))"
      fi
      # Only the first helm's cold run is cold; the next finds the cache warm.
      [ "$step" = cold ] && step=cold-again
    done
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$BASE" "${BINS%% *}" "$REPOS" "$CHARTS" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 cache=$3 helm=$HOME/$4 repos=$5 charts=$6
mkdir -p "$base/parallel"; cd "$base/parallel"
export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
one() {
  local home=$PWD/h$1
  if [ -d "$home" ]; then rm -r -- "$home"; fi
  mkdir -p "$home/charts"
  export HELM_CACHE_HOME=$home/cache HELM_CONFIG_HOME=$home/config HELM_DATA_HOME=$home/data
  for repo in $repos; do "$helm" repo add "${repo%%=*}" "$cache/helm/${repo%%=*}" >/dev/null || return 1; done
  for chart in $charts; do "$helm" pull "$chart" -d "$home/charts" || return 1; done
  (cd "$home/charts" && sha256sum ./* | sha256sum | cut -c1-16)
}
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do one "$i" >"r$i.txt" 2>"r$i.log" & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold helm homes, each adding %s and pulling %s: %.1f s\n' "$n" "$repos" "$charts" "$(echo "$end - $start" | bc)"
sums=$(cat r*.txt | sort | uniq -c)
echo "  chart sets: $sums"
[ "$(wc -l <<<"$sums")" = 1 ] || fail=1
for i in $(seq 1 "$n"); do
  [ -s "r$i.log" ] && { echo "  home $i:"; tail -3 "r$i.log"; fail=1; }
  rm -r -- "h$i"; rm -f -- "r$i.txt" "r$i.log"
done
exit "$fail"
EOF
    check $? "helm: $PARALLEL parallel cold helm homes pulled the same charts"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by cache, kind and result:"; summarise <<<"$lines"
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss")' <<<"$lines" | jq -s length)
    distinct=$(jq -r '.path' <<<"$lines" | sort -u | wc -l)
    echo "  objects $distinct, fetched upstream $fetched, upstream requests $((after - before))"
    [ "$misses" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "helm: $PARALLEL parallel cold homes fetched each object upstream once ($distinct)"
    ;;

  dependency)
    on_client "$DIR" "${BINS##* }" "$BASE" "${REPOS%%=*}" "${CHARTS%% *}" <<'EOF'
set -euo pipefail
base=$HOME/$1 helm=$HOME/$2 cache=$3 repo=$4 chart=${5#*/}
work=$base/dependency
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"; cd "$work"
export HELM_CACHE_HOME=$work/cache HELM_CONFIG_HOME=$work/config HELM_DATA_HOME=$work/data \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
"$helm" create app >/dev/null
# A dependency naming the cache as its repository, with no `helm repo add`.
printf 'dependencies:\n- name: %s\n  version: ">0.0.0-0"\n  repository: %s\n' "$chart" "$cache/helm/$repo" >>app/Chart.yaml
"$helm" dependency update app >/dev/null
echo "  helm dependency update: $(ls app/charts)"
"$helm" template demo app >/dev/null
rm -r -- "$work"
EOF
    check $? "helm: helm dependency update fetches a dependency from the cache"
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
    check $? "helm: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
