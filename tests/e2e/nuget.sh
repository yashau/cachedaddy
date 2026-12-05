#!/usr/bin/env bash
# NuGet v3 feed cache with the real .NET SDK: `dotnet restore` of a console project with
# Newtonsoft.Json, Serilog, Polly and Microsoft.Extensions.Hosting through a cache of nuget.org,
# compared with a restore straight from nuget.org; parallel cold restores; the other commands
# that read the feed. Its own unit on the server, so it runs beside the other e2e caches.
#   setup     installs the binary as unit E2E_NUGET_UNIT with its own user, configuration (one
#             `nuget` cache at /nuget, every default: nuget.org) and data directory; plain HTTP on
#             E2E_NUGET_PORT; starts it on an empty store.
#   client    installs the .NET SDK E2E_NUGET_SDK on the client under E2E_NUGET_CLIENT_DIR, from
#             Microsoft's release archive, its SHA-512 checked against Microsoft's release
#             metadata; and writes the project.
#   direct    restores the project straight from nuget.org: the lock file and the packages every
#             cached restore must match. Each package's `x-ms-meta-sha512` from nuget.org is
#             compared with the SHA-512 the SDK computed of it.
#   fresh     restarts the unit on an empty store.
#   cold      restores, builds and runs the project through the cache, with nuget.config
#   warm      `<clear />` and the cache's service index alone, a new packages folder and HTTP
#             cache each run: the lock file equal to direct's, the packages' SHA-512s too, no
#             NU1900 (vulnerability data out of reach) or NU1301 (source failed) in the output.
#             HTTPS_PROXY points at a closed port, so the SDK reaches nothing but the cache. warm
#             asks nothing upstream.
#   tools     a nuget.config made with `dotnet new nugetconfig` and `dotnet nuget add source` /
#             `remove source`; through it `dotnet list package --outdated` (registrations),
#             `dotnet package search` (search) and `dotnet nuget push` (refused with 405).
#   parallel  on an empty store, E2E_NUGET_PARALLEL restores at once, each with its own
#             packages folder and HTTP cache: each object fetched upstream once.
#   minage    the unit restarted with a 3-day `min_age` and a denylist entry (E2E_NUGET_DENIED,
#             an old version): the versions of E2E_NUGET_YOUNG (a package that releases often)
#             published in the last 3 days, by nuget.org's registration, are left out of its
#             version list and registration; a floating restore (`Version="*"`) resolves an
#             older one, a pin of the newest fails, its .nupkg is 404; the denied version is left
#             out of its version list, its .nupkg 403, a pin of it fails. Then the unit is
#             configured as before.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; curl, jq and python3 on the client. Usage: nuget.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_NUGET_UNIT:-cachedaddy-nuget}
E2E_ADMIN=${E2E_NUGET_ADMIN:-127.0.0.1:28152}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_NUGET_PORT:-18152}
HOST=${E2E_NUGET_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
SOURCE="$BASE/nuget/v3/index.json"
DIR=${E2E_NUGET_CLIENT_DIR:-e2e-nuget} # on the client, under its home
SDK=${E2E_NUGET_SDK:-10.0.404}
# The project's packages: `<id>=<version>` each.
PACKAGES=${E2E_NUGET_PACKAGES:-Newtonsoft.Json=13.0.3 Serilog=4.3.1 Serilog.Sinks.Console=6.1.1 Polly=8.9.1 Microsoft.Extensions.Hosting=10.0.15}
PARALLEL=${E2E_NUGET_PARALLEL:-16}
YOUNG=${E2E_NUGET_YOUNG:-AWSSDK.Core}
DENIED=${E2E_NUGET_DENIED:-Newtonsoft.Json@13.0.2}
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

# Writes the unit's configuration, with the cache settings given (one per line) added to its
# cache, and restarts it if it runs.
configure() { # [<settings>]
  on_server "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "${1:-}" <<'EOF'
set -eu
unit=$1 port=$2 admin=$3 host=$4 extra=$5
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
name = "nuget"
type = "nuget"
hosts = ["$host"]
path_prefix = "/nuget"
$extra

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
if systemctl is-active -q "$unit"; then sudo systemctl restart "$unit"; fi
EOF
}

# The access lines since a time, summarised: requests by kind of link and result.
summarise() {
  jq -r '[(.path | sub("^/nuget/"; "") | split("/")[0]),
     (if (.path | endswith(".nupkg")) then "nupkg" elif (.path | endswith(".nuspec")) then "nuspec"
      else "json" end), .result] | join(" ")' |
    sort | uniq -c | sed 's/^ */    /'
}

# Restores, builds and runs the project on the client. Arguments: the client directory, the run's
# name, the source's service index URL (nuget.org's for direct), whether to block every other
# host (1 or 0). Prints the lock file's SHA-256, then one line per package: `<id>/<version>
# <sha512>` as the SDK wrote it beside the package.
RESTORE='
set -uo pipefail
base=$HOME/$1 run=$2 source=$3 isolate=$4
export DOTNET_ROOT=$base/sdk PATH=$base/sdk:$PATH DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 \
  DOTNET_SKIP_FIRST_TIME_EXPERIENCE=1 DOTNET_CLI_HOME=$base/home/$run
work=$base/runs/$run
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work" "$DOTNET_CLI_HOME"
cp -r "$base/project/." "$work/"
cat >"$work/nuget.config" <<XML
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="feed" value="$source" allowInsecureConnections="true" />
  </packageSources>
</configuration>
XML
export NUGET_PACKAGES=$work/packages NUGET_HTTP_CACHE_PATH=$work/http-cache \
  NUGET_PLUGINS_CACHE_PATH=$work/plugins-cache
if [ "$isolate" = 1 ]; then export HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9; fi
cd "$work"
fail=0
dotnet restore >"$work/restore.log" 2>&1 || { echo "restore FAILED: $(tail -20 restore.log)" >&2; fail=1; }
if grep -E "NU1900|NU1301|NU1101|NU3" "$work/restore.log" >&2; then fail=1; fi
dotnet build --no-restore -v q -nologo >"$work/build.log" 2>&1 || { echo "build FAILED: $(tail -20 build.log)" >&2; fail=1; }
dotnet bin/Debug/*/app.dll >"$work/run.log" 2>&1 || { echo "run FAILED: $(cat run.log)" >&2; fail=1; }
sha256sum packages.lock.json | cut -c1-64
(cd "$NUGET_PACKAGES" && for f in */*/*.nupkg.sha512; do
  printf "%s/%s %s\n" "${f%%/*}" "$(basename "$(dirname "$f")")" "$(cat "$f")"
done) | sort
exit "$fail"
'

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
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy NuGet end-to-end cache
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
    configure
    fresh_store
    check $? "nuget: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$SDK" "$PACKAGES" <<'EOF'
set -euo pipefail
base=$HOME/$1 version=$2 packages=$3
mkdir -p "$base"
channel=$(echo "$version" | cut -d. -f1,2)
if [ ! -x "$base/sdk/dotnet" ] || [ "$("$base/sdk/dotnet" --version)" != "$version" ]; then
  archive=dotnet-sdk-$version-linux-x64.tar.gz
  # The release metadata names each SDK's files generically, with their URL and SHA-512.
  file=$(curl -fsSL "https://builds.dotnet.microsoft.com/dotnet/release-metadata/$channel/releases.json" |
    jq -c --arg v "$version" \
      '[.releases[].sdks[]? | select(.version == $v) | .files[] | select(.name == "dotnet-sdk-linux-x64.tar.gz")][0]')
  url=$(jq -r '.url // empty' <<<"$file")
  want=$(jq -r '.hash // empty' <<<"$file")
  if [ -z "$want" ] || [ "${url##*/}" != "$archive" ]; then
    echo "no $archive in Microsoft's release metadata" >&2; exit 1
  fi
  curl -fsSL "$url" -o "$base/$archive"
  echo "$want  $base/$archive" | sha512sum -c --quiet -
  if [ -d "$base/sdk" ]; then rm -r -- "$base/sdk"; fi
  mkdir -p "$base/sdk"
  tar -xzf "$base/$archive" -C "$base/sdk"
  rm -- "$base/$archive"
fi
echo "  .NET SDK $("$base/sdk/dotnet" --version), SHA-512 checked against Microsoft's release metadata"
tfm=net$(echo "$version" | cut -d. -f1).0
if [ -d "$base/project" ]; then rm -r -- "$base/project"; fi
mkdir -p "$base/project"
{
  echo '<Project Sdk="Microsoft.NET.Sdk">'
  echo '  <PropertyGroup>'
  echo '    <OutputType>Exe</OutputType>'
  echo "    <TargetFramework>$tfm</TargetFramework>"
  echo '    <AssemblyName>app</AssemblyName>'
  echo '    <Nullable>enable</Nullable>'
  echo '    <ImplicitUsings>enable</ImplicitUsings>'
  echo '    <RestorePackagesWithLockFile>true</RestorePackagesWithLockFile>'
  echo '  </PropertyGroup>'
  echo '  <ItemGroup>'
  for package in $packages; do
    echo "    <PackageReference Include=\"${package%%=*}\" Version=\"${package#*=}\" />"
  done
  echo '  </ItemGroup>'
  echo '</Project>'
} >"$base/project/app.csproj"
cat >"$base/project/Program.cs" <<'CS'
using Microsoft.Extensions.Hosting;
using Newtonsoft.Json;
using Polly;
using Serilog;

Log.Logger = new LoggerConfiguration().WriteTo.Console().CreateLogger();
var pipeline = new ResiliencePipelineBuilder().AddRetry(new()).Build();
var text = pipeline.Execute(() => JsonConvert.SerializeObject(new { restored = true }));
var builder = Host.CreateApplicationBuilder(args);
Log.Information("{Text} with {Environment}", text, builder.Environment.EnvironmentName);
CS
echo "  project: $packages ($tfm)"
EOF
    check $? "nuget: .NET SDK $SDK and the project on the client"
    ;;

  direct)
    printf '%s' "$RESTORE" | on_client "$DIR" direct https://api.nuget.org/v3/index.json 0 >"$E2E_OUT/nuget-direct.txt"
    ok=$?
    echo "  lock file $(head -1 "$E2E_OUT/nuget-direct.txt" | cut -c1-16), $(($(wc -l <"$E2E_OUT/nuget-direct.txt") - 1)) packages"
    check "$ok" "nuget: direct restore, build and run from nuget.org"
    # nuget.org's storage names each package's SHA-512: the one the cache verifies against.
    on_client "$(tail -n +2 "$E2E_OUT/nuget-direct.txt")" <<'EOF'
set -uo pipefail
same=0 differ=0 none=0
while read -r package sha; do
  id=${package%%/*} version=${package#*/}
  field=$(curl -fsSI "https://api.nuget.org/v3-flatcontainer/$id/$version/$id.$version.nupkg" |
    tr -d '\r' | awk -F': ' 'tolower($1) == "x-ms-meta-sha512" { print $2 }')
  if [ -z "$field" ]; then none=$((none + 1)); echo "  $package: no x-ms-meta-sha512"
  elif [ "$field" = "$sha" ]; then same=$((same + 1))
  else differ=$((differ + 1)); echo "  $package: x-ms-meta-sha512 $field, restored $sha"; fi
done <<<"$1"
echo "  x-ms-meta-sha512 equal to the restored package's SHA-512: $same; different: $differ; missing: $none"
[ "$differ" = 0 ] && [ "$none" = 0 ]
EOF
    check $? "nuget: every package's x-ms-meta-sha512 on nuget.org is its SHA-512"
    ;;

  fresh)
    fresh_store
    check $? "nuget: $E2E_UNIT restarted on an empty store"
    ;;

  cold | warm)
    before=$(upstream_fetches)
    since=$(server_now)
    start=$(date +%s.%N)
    printf '%s' "$RESTORE" | on_client "$DIR" "$step" "$SOURCE" 1 >"$E2E_OUT/nuget-$step.txt"
    ok=$?
    end=$(date +%s.%N)
    after=$(upstream_fetches)
    if diff "$E2E_OUT/nuget-direct.txt" "$E2E_OUT/nuget-$step.txt" >/dev/null; then
      echo "  lock file and $(($(wc -l <"$E2E_OUT/nuget-$step.txt") - 1)) packages' SHA-512s equal to direct"
    else
      diff "$E2E_OUT/nuget-direct.txt" "$E2E_OUT/nuget-$step.txt" | sed 's/^/  /'; ok=1
    fi
    lines=$(access_since "$since")
    printf '  %.1f s, upstream requests %s; requests by kind and result:\n' "$(echo "$end - $start" | bc)" "$((after - before))"
    summarise <<<"$lines"
    check "$ok" "nuget: $step restore, build and run through the cache equal the direct restore"
    if [ "$step" = warm ]; then
      misses=$(jq -r 'select(.result != "hit" and .result != "negative") | .result' <<<"$lines" | wc -l)
      [ "$ok" = 0 ] && [ "$misses" = 0 ] && [ "$((after - before))" = 0 ]
      check $? "nuget: warm asked nothing upstream (upstream requests $((after - before)))"
    fi
    ;;

  tools)
    on_client "$DIR" "$SOURCE" <<'EOF'
set -uo pipefail
base=$HOME/$1 source=$2
export DOTNET_ROOT=$base/sdk PATH=$base/sdk:$PATH DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 \
  DOTNET_CLI_HOME=$base/home/tools HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
work=$base/runs/tools
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"; cp -r "$base/project/." "$work/"; cd "$work"
export NUGET_PACKAGES=$work/packages NUGET_HTTP_CACHE_PATH=$work/http-cache
fail=0
dotnet new nugetconfig >/dev/null
dotnet nuget add source "$source" --name cache --allow-insecure-connections --configfile nuget.config >/dev/null || fail=1
dotnet nuget remove source nuget --configfile nuget.config >/dev/null || fail=1
echo "  sources: $(dotnet nuget list source --configfile nuget.config --format short | tr '\n' ' ')"
dotnet restore >restore.log 2>&1 || { tail -5 restore.log; fail=1; }
if dotnet list package --outdated >outdated.log 2>&1 && grep -q "Newtonsoft.Json" outdated.log; then
  echo "  dotnet list package --outdated: $(grep -c '^   >' outdated.log) outdated top-level packages"
else tail -5 outdated.log; fail=1; fi
if dotnet package search Serilog --source cache --take 3 --format json >search.json 2>search.log &&
  jq -e '[.searchResult[].packages[]?.id] | index("Serilog")' search.json >/dev/null; then
  echo "  dotnet package search: $(jq -r '[.searchResult[].packages[].id] | join(", ")' search.json)"
else cat search.log search.json; fail=1; fi
mkdir -p push && printf 'not a package' >push/demo.1.0.0.nupkg
if dotnet nuget push push/demo.1.0.0.nupkg --source cache --api-key none >push.log 2>&1; then
  echo "  push was accepted"; fail=1
elif grep -q "405" push.log; then echo "  dotnet nuget push: $(grep -m1 "405" push.log | sed 's/^ *//')"
else cat push.log; fail=1; fi
exit "$fail"
EOF
    check $? "nuget: dotnet nuget add source, list package --outdated, package search and a refused push"
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches)
    on_client "$DIR" "$PARALLEL" "$SOURCE" <<'EOF'
set -uo pipefail
base=$HOME/$1 n=$2 source=$3
export DOTNET_ROOT=$base/sdk PATH=$base/sdk:$PATH DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 \
  HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9
work=$base/runs/parallel
if [ -d "$work" ]; then rm -r -- "$work"; fi
mkdir -p "$work"
one() {
  local dir=$work/p$1
  mkdir -p "$dir"; cp -r "$base/project/." "$dir/"
  printf '<configuration><packageSources><clear /><add key="feed" value="%s" allowInsecureConnections="true" /></packageSources></configuration>\n' "$source" >"$dir/nuget.config"
  cd "$dir"
  DOTNET_CLI_HOME=$dir/home NUGET_PACKAGES=$dir/packages NUGET_HTTP_CACHE_PATH=$dir/http-cache \
    dotnet restore >restore.log 2>&1 || { tail -5 restore.log; return 1; }
  sha256sum packages.lock.json | cut -c1-16
}
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do one "$i" >"$work/r$i.txt" 2>&1 & pids+=($!); done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold restores, each with its own packages folder and HTTP cache: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
locks=$(cat "$work"/r*.txt | sort | uniq -c)
echo "  lock files: $locks"
[ "$(wc -l <<<"$locks")" = 1 ] || fail=1
rm -r -- "$work"
exit "$fail"
EOF
    check $? "nuget: $PARALLEL parallel cold restores wrote the same lock file"
    after=$(upstream_fetches)
    lines=$(access_since "$since")
    echo "  requests by kind and result:"; summarise <<<"$lines"
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort | uniq -d | wc -l)
    fetched=$(jq -r 'select(.result == "miss")' <<<"$lines" | jq -s length)
    distinct=$(jq -r 'select(.result != "pass") | .path' <<<"$lines" | sort -u | wc -l)
    echo "  objects $distinct, fetched upstream $fetched, upstream requests $((after - before))"
    [ "$distinct" -gt 0 ] && [ "$misses" = 0 ] && [ "$fetched" = "$distinct" ]
    check $? "nuget: $PARALLEL parallel cold restores fetched each object upstream once ($distinct)"
    ;;

  minage)
    configure "min_age = { age = \"3d\" }
deny = [\"$DENIED\"]"
    wait_ready
    on_client "$DIR" "$BASE" "$YOUNG" "$DENIED" <<'EOF'
set -uo pipefail
base=$HOME/$1 cache=$2 young=$3 denied=$4
export DOTNET_ROOT=$base/sdk PATH=$base/sdk:$PATH DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 \
  DOTNET_SKIP_FIRST_TIME_EXPERIENCE=1
id=$(tr '[:upper:]' '[:lower:]' <<<"$young")
flat=$cache/nuget/flat/https/api.nuget.org/v3-flatcontainer
hive=https://api.nuget.org/v3/registration5-gz-semver2
cutoff=$(date -u -d '3 days ago' +%Y-%m-%dT%H:%M:%S)
fail=0
# The versions nuget.org's registration dates within the last 3 days: on the last page, inlined or
# linked.
index=$(curl -fsS --compressed "$hive/$id/index.json")
page=$(jq -c '.items[-1]' <<<"$index")
if ! jq -e '.items' <<<"$page" >/dev/null; then
  page=$(curl -fsS --compressed "$(jq -r '."@id"' <<<"$page")")
fi
young_versions=$(jq -r --arg c "$cutoff" '.items[].catalogEntry | select(.listed != false and .published > $c) |
  .version | ascii_downcase | sub("\\+.*"; "")' <<<"$page")
newest_direct=$(curl -fsS "https://api.nuget.org/v3-flatcontainer/$id/index.json" | jq -r '.versions[-1]')
listed=$(curl -fsS "$flat/$id/index.json")
echo "  $young: newest $newest_direct directly, $(jq -r '.versions[-1]' <<<"$listed") through the cache; published since $cutoff: $(echo $young_versions)"
[ -n "$young_versions" ] || { echo "  no release of $young in the last 3 days: pick another E2E_NUGET_YOUNG"; exit 1; }
for version in $young_versions; do
  jq -e --arg v "$version" '.versions | index($v)' <<<"$listed" >/dev/null && { echo "  $version is still listed"; fail=1; }
done
registered=$(curl -fsS --compressed "$cache/nuget/registration/https/api.nuget.org/v3/registration5-gz-semver2/$id/index.json")
echo "  its registration through the cache: $(jq '[.items[].count] | add' <<<"$registered") versions in $(jq '.items | length' <<<"$registered") pages"
# A restore of `*` resolves an older one, a pin of the newest fails.
restore() { # <run> <id> <version>
  local work=$base/runs/minage-$1
  if [ -d "$work" ]; then rm -r -- "$work"; fi
  mkdir -p "$work" && cd "$work" || return 1
  printf '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>%s</TargetFramework></PropertyGroup><ItemGroup><PackageReference Include="%s" Version="%s" /></ItemGroup></Project>\n' \
    "$(sed -n 's:.*<TargetFramework>\(.*\)</TargetFramework>.*:\1:p' "$base/project/app.csproj")" "$2" "$3" >app.csproj
  printf '<configuration><packageSources><clear /><add key="feed" value="%s" allowInsecureConnections="true" /></packageSources></configuration>\n' "$cache/nuget/v3/index.json" >nuget.config
  DOTNET_CLI_HOME=$work/home NUGET_PACKAGES=$work/packages NUGET_HTTP_CACHE_PATH=$work/http-cache \
    HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 \
    flock /tmp/cachedaddy-client.lock dotnet restore >restore.log 2>&1
}
if restore float "$young" '*'; then
  resolved=$(ls "$base/runs/minage-float/packages/$id")
  echo "  a restore of $young * through the cache: $resolved"
  for version in $young_versions; do [ "$resolved" != "$version" ] || fail=1; done
else echo "  a restore of $young * failed: $(grep -m1 -E 'error' "$base/runs/minage-float/restore.log")"; fail=1; fi
pin=$(head -1 <<<"$(sort -V -r <<<"$young_versions")")
if restore pin "$young" "[$pin]"; then echo "  a pin of $pin resolved"; fail=1
else echo "  a pin of $pin: $(grep -m1 -o 'NU1[0-9]*: .*' "$base/runs/minage-pin/restore.log")"; fi
code=$(curl -sS -o /dev/null -w '%{http_code}' "$flat/$id/$pin/$id.$pin.nupkg")
echo "  $id.$pin.nupkg: $code"; [ "$code" = 404 ] || fail=1
# The denied version: out of its list, its package 403, a pin of it fails.
did=$(tr '[:upper:]' '[:lower:]' <<<"${denied%@*}") dversion=${denied##*@}
curl -fsS "$flat/$did/index.json" | jq -e --arg v "$dversion" '.versions | index($v)' >/dev/null &&
  { echo "  $denied is still listed"; fail=1; }
code=$(curl -sS -o /dev/null -w '%{http_code}' "$flat/$did/$dversion/$did.$dversion.nupkg")
echo "  $did.$dversion.nupkg (denied): $code"; [ "$code" = 403 ] || fail=1
if restore deny "${denied%@*}" "[$dversion]"; then echo "  a pin of $denied resolved"; fail=1
else echo "  a pin of $denied: $(grep -m1 -o 'NU1[0-9]*: .*' "$base/runs/minage-deny/restore.log")"; fi
cd "$base" && for run in float pin deny; do rm -r -- "$base/runs/minage-$run"; done
exit "$fail"
EOF
    check $? "nuget: with min_age and deny, young and denied versions left out, resolved around, refused"
    configure
    wait_ready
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
    check $? "nuget: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
