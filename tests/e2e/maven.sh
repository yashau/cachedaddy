#!/usr/bin/env bash
# The Maven caches with real clients: Maven and Gradle resolving a Spring Boot web application
# against Maven Central and the Gradle plugin portal, through their own unit on the server (so
# it can run beside the other e2e caches).
#   setup     installs the binary as unit E2E_MAVEN_UNIT with its own user, configuration (two
#             caches: maven-central at /maven2 and gradle-plugins at /gradle-plugins) and data
#             directory, and google and spring-milestone for `extras`; plain HTTP on
#             E2E_MAVEN_PORT; starts it on an empty store.
#   client    pins gradle with mise in a client directory and writes the two projects (a Maven
#             pom and a Gradle build of the same dependencies) and the Maven settings.
#   direct    (or direct-maven, direct-gradle for one) resolves both projects straight from Central and the plugin portal: Maven's
#             `dependency:go-offline` into its own local repository (each file's sha1 listed),
#             Gradle's `--write-verification-metadata sha256` (the sha256 of every file).
#   fresh     restarts the unit on an empty store.
#   maven     `mvn dependency:go-offline` through a settings.xml `<mirror>` (mirrorOf `*`), cold
#             then warm, each into an empty local repository: the files' sha1s equal the direct
#             run's, the warm run fetches nothing upstream, and the `.sha1` requests Maven
#             makes are counted (the replayed `x-checksum-sha1` should spare them), and so are
#             the checksum files it asks for.
#   gradle    the Gradle build through the caches (`repositories { maven { url } }`, plugins
#             through settings.gradle.kts `pluginManagement`), cold then warm, each with an
#             empty Gradle home: cold writes verification metadata equal to the direct run's,
#             warm resolves every configuration under strict verification with the direct
#             run's metadata, fetching nothing upstream.
#   parallel  on an empty store, E2E_MAVEN_PARALLEL `mvn -q dependency:go-offline`s at once,
#             each with its own local repository: upstream fetches counted against the objects
#             fetched, and every run's files equal to the direct run's.
#   extras    a release file's checksum fields against Central's, a 404 remembered, a path
#             outside the layout and a deploy refused without asking upstream; a Central jar
#             verified against its .sha512 (fetched beside it and kept, so the client's own request
#             for it is a hit), and a pom without one served all the same; a jar of Google's
#             repository verified against its .sha256 (two more caches: google, with
#             `checksum_files = ["sha256"]`, and spring-milestone, an Artifactory sending
#             x-checksum-sha256).
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on the server; Maven, a JDK and mise on the client. Usage: maven.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_MAVEN_UNIT:-cachedaddy-maven}
E2E_ADMIN=${E2E_MAVEN_ADMIN:-127.0.0.1:28105}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
# A failed step is recorded as a FAIL by `check`, and the run goes on.
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_MAVEN_PORT:-18105}
HOST=${E2E_MAVEN_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
DIR=${E2E_MAVEN_CLIENT_DIR:-e2e-maven} # on the client, under its home
GRADLE=${E2E_MAVEN_GRADLE:-9.8.2}
# Apache's own Maven distribution, pinned with mise; empty for the system's `mvn`. Ubuntu's
# package ships without Maven Resolver's HTTP transporter and falls back to Wagon, which reads
# no checksum fields.
MAVEN=${E2E_MAVEN_MAVEN:-3.9.12}
SPRING_BOOT=${E2E_MAVEN_SPRING_BOOT:-4.0.10}
DEPENDENCY_MANAGEMENT=${E2E_MAVEN_DEPENDENCY_MANAGEMENT:-1.1.7}
DEPENDENCY_PLUGIN=${E2E_MAVEN_DEPENDENCY_PLUGIN:-3.9.0}
# The starters both projects depend on.
STARTERS=${E2E_MAVEN_STARTERS:-'spring-boot-starter-web
spring-boot-starter-actuator
spring-boot-starter-validation'}
PARALLEL=${E2E_MAVEN_PARALLEL:-16}
# The Central cache's checksum_files, as TOML (e.g. '[]' to compare without); empty for its
# default, ["sha512"].
CENTRAL_CHECKSUM_FILES=${E2E_MAVEN_CENTRAL_CHECKSUM_FILES:-}
# Sixteen JVMs on a small client: a small heap each.
PARALLEL_OPTS=${E2E_MAVEN_PARALLEL_OPTS:--Xmx128m -XX:+UseSerialGC -XX:TieredStopAtLevel=1 -XX:ReservedCodeCacheSize=32m}
DATA=/var/lib/$E2E_UNIT
CENTRAL=https://repo.maven.apache.org/maven2
# A file of Google's repository (which publishes .sha256 files) and of Spring's milestone
# repository (Artifactory, which sends x-checksum-sha256); a Central jar with a .sha512 beside
# it, and a pom without one.
SHA512_FILE=${E2E_MAVEN_SHA512_FILE:-/com/google/guava/guava/33.5.0-jre/guava-33.5.0-jre.jar}
NO_SHA512_FILE=${E2E_MAVEN_NO_SHA512_FILE:-/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom}
GOOGLE_FILE=${E2E_MAVEN_GOOGLE_FILE:-/androidx/annotation/annotation-jvm/1.9.1/annotation-jvm-1.9.1.jar}
SPRING_FILE=${E2E_MAVEN_SPRING_FILE:-/org/springframework/spring-core/7.0.0-M9/spring-core-7.0.0-M9.pom}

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

# Upstream requests of both caches between two /metrics scrapes.
fetched_between() { # <before> <after>
  local total=0 cache b a
  for cache in maven-central gradle-plugins; do
    b=$(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$1")
    a=$(metric_sum http_client_request_duration_seconds_count "cache=\"$cache\"" <<<"$2")
    total=$((total + a - b))
  done
  echo "$total"
}

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$CENTRAL_CHECKSUM_FILES" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 central_checksums=$6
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
name = "maven-central"
type = "maven"
hosts = ["$host"]
path_prefix = "/maven2"
${central_checksums:+checksum_files = $central_checksums}

[[cache]]
name = "gradle-plugins"
type = "maven"
hosts = ["$host"]
path_prefix = "/gradle-plugins"
upstream = "https://plugins.gradle.org/m2"
fetch = { redirect_hosts = ["plugins-artifacts.gradle.org", "repo.maven.apache.org"] }

[[cache]]
name = "google"
type = "maven"
hosts = ["$host"]
path_prefix = "/google"
upstream = "https://dl.google.com/dl/android/maven2"
checksum_files = ["sha256"]

[[cache]]
name = "spring-milestone"
type = "maven"
hosts = ["$host"]
path_prefix = "/spring-milestone"
upstream = "https://repo.spring.io/milestone"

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
Description=cachedaddy Maven end-to-end cache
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
    check $? "maven: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$BASE" "$GRADLE" "$SPRING_BOOT" "$DEPENDENCY_MANAGEMENT" \
      "$DEPENDENCY_PLUGIN" "$STARTERS" "$MAVEN" <<'EOF'
set -euo pipefail
base=$HOME/$1 cache=$2 gradle=$3 boot=$4 management=$5 plugin=$6 starters=$7 maven=$8
mkdir -p "$base"
cd "$base"
printf '[tools]\ngradle = "%s"\n' "$gradle" >mise.toml
if [ -n "$maven" ]; then printf 'maven = "%s"\n' "$maven" >>mise.toml; fi
mise trust -q mise.toml
mise install -q >/dev/null
mise exec -- gradle --version | grep -E '^(Gradle|Launcher JVM)'
echo "$(mise exec -- mvn -v | head -1) at $(mise exec -- which mvn)"
# The Maven project.
mkdir -p mvn
{
  cat <<POM
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.springframework.boot</groupId>
    <artifactId>spring-boot-starter-parent</artifactId>
    <version>$boot</version>
  </parent>
  <groupId>e2e</groupId>
  <artifactId>e2e-maven</artifactId>
  <version>0</version>
  <dependencies>
POM
  while read -r starter; do
    printf '    <dependency><groupId>org.springframework.boot</groupId><artifactId>%s</artifactId></dependency>\n' "$starter"
  done <<<"$starters"
  cat <<POM
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-dependency-plugin</artifactId>
        <version>$plugin</version>
      </plugin>
    </plugins>
  </build>
</project>
POM
} >mvn/pom.xml
# Settings: none for the direct run (no ~/.m2/settings.xml is read), a mirror for the cache.
printf '<settings/>\n' >settings-direct.xml
cat >settings-cache.xml <<XML
<settings>
  <mirrors>
    <mirror>
      <id>cachedaddy</id>
      <mirrorOf>*</mirrorOf>
      <url>$cache/maven2</url>
    </mirror>
  </mirrors>
</settings>
XML
# The Gradle build, twice: straight from upstream, and through the caches.
for kind in direct cache; do
  mkdir -p "gradle-$kind"
  if [ "$kind" = direct ]; then
    plugins='gradlePluginPortal()' repos='mavenCentral()'
  else
    plugins="maven { url = uri(\"$cache/gradle-plugins\"); isAllowInsecureProtocol = true }"
    repos="maven { url = uri(\"$cache/maven2\"); isAllowInsecureProtocol = true }"
  fi
  cat >"gradle-$kind/settings.gradle.kts" <<KTS
pluginManagement { repositories { $plugins } }
rootProject.name = "e2e-gradle"
KTS
  {
    cat <<KTS
plugins {
  java
  id("org.springframework.boot") version "$boot"
  id("io.spring.dependency-management") version "$management"
}
repositories { $repos }
dependencies {
KTS
    while read -r starter; do printf '  implementation("org.springframework.boot:%s")\n' "$starter"; done <<<"$starters"
    cat <<'KTS'
}
// The client may have a JRE alone: resolve without asking a compiler toolchain for its version.
java { disableAutoTargetJvm() }
// Downloads every resolvable configuration's files.
tasks.register("resolveAll") {
  doLast { configurations.filter { it.isCanBeResolved }.forEach { it.files } }
}
KTS
  } >"gradle-$kind/build.gradle.kts"
done
echo "  projects written: $(grep -c '<dependency>' mvn/pom.xml) starters"
EOF
    check $? "maven: gradle pinned, projects and settings written"
    ;;

  direct | direct-maven)
    on_client "$DIR" <<'EOF'
set -euo pipefail
base=$HOME/$1
cd "$base"
if [ -d repo-direct ]; then rm -r -- repo-direct; fi
start=$(date +%s.%N)
(cd mvn && mise exec -- mvn -B -q -s ../settings-direct.xml -Dmaven.repo.local="$base/repo-direct" dependency:go-offline)
end=$(date +%s.%N)
# Every artefact (jars, poms and the rest) with its sha1: what each cached run must equal.
(cd repo-direct && find . -type f ! -name '_remote.repositories' ! -name '*.lastUpdated' \
  ! -name '*.sha1' ! -name '*.md5' ! -name '*.sha256' ! -name '*.sha512' ! -name 'resolver-status.properties' \
  ! -name 'maven-metadata-*.xml' -exec sha1sum {} + | sort -k2) >direct.sha1
printf '  maven direct: %.1f s, %s files, %s MB\n' "$(echo "$end - $start" | bc)" \
  "$(wc -l <direct.sha1)" "$(du -sm repo-direct | cut -f1)"
EOF
    check $? "maven: the Maven project resolved directly against Central"
    ;;&

  direct | direct-gradle)
    on_client "$DIR" <<'EOF'
set -euo pipefail
base=$HOME/$1
cd "$base"
if [ -d gradle-home-direct ]; then rm -r -- gradle-home-direct; fi
rm -f gradle-direct/gradle/verification-metadata.xml
start=$(date +%s.%N)
(cd gradle-direct && GRADLE_USER_HOME="$base/gradle-home-direct" mise exec -- gradle -q \
  --no-configuration-cache --no-daemon --write-verification-metadata sha256 help >/dev/null)
(cd gradle-direct && GRADLE_USER_HOME="$base/gradle-home-direct" mise exec -- gradle -q \
  --no-configuration-cache --no-daemon resolveAll)
end=$(date +%s.%N)
cp gradle-direct/gradle/verification-metadata.xml verification-direct.xml
printf '  gradle direct: %.1f s, %s components with sha256, %s files\n' "$(echo "$end - $start" | bc)" \
  "$(grep -c '<component ' verification-direct.xml)" \
  "$(find gradle-home-direct/caches/modules-2/files-2.1 -type f | wc -l)"
EOF
    check $? "maven: the Gradle build resolved directly against Central and the plugin portal"
    ;;

  fresh)
    fresh_store
    check $? "maven: $E2E_UNIT restarted on an empty store"
    ;;

  maven)
    for run in cold warm; do
      before=$(metrics)
      since=$(server_now)
      on_client "$DIR" "$run" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2
cd "$base"
repo=$base/repo-$run
if [ -d "$repo" ]; then rm -r -- "$repo"; fi
start=$(date +%s.%N)
(cd mvn && mise exec -- mvn -B -q -s ../settings-cache.xml -Dmaven.repo.local="$repo" dependency:go-offline)
end=$(date +%s.%N)
(cd "$repo" && find . -type f ! -name '_remote.repositories' ! -name '*.lastUpdated' \
  ! -name '*.sha1' ! -name '*.md5' ! -name '*.sha256' ! -name '*.sha512' ! -name 'resolver-status.properties' \
  ! -name 'maven-metadata-*.xml' -exec sha1sum {} + | sort -k2) >"$run.sha1"
printf '  maven %s: %.1f s, %s files\n' "$run" "$(echo "$end - $start" | bc)" "$(wc -l <"$run.sha1")"
if cmp -s direct.sha1 "$run.sha1"; then
  echo "  every file's sha1 equals the direct run's"
else
  echo "  files differ from the direct run's:"; diff direct.sha1 "$run.sha1" | head -10; exit 1
fi
# Maven wrote the checksums it checked: from the replayed fields when it read no .sha1 file.
echo "  .sha1 files Maven kept: $(find "$repo" -name '*.sha1' | wc -l)"
EOF
      ok=$?
      after=$(metrics)
      lines=$(access_since "$since" | jq -c 'select(.cache == "maven-central")')
      fetched=$(fetched_between "$before" "$after")
      echo "  requests $(wc -l <<<"$lines"), upstream $fetched; by result:"
      by_result <<<"$lines" | sed 's/^/    /'
      for extension in sha1 md5 sha256 sha512; do
        printf '  .%s asked: %s' "$extension" "$(jq -r '.path' <<<"$lines" | grep -c "\\.$extension\$")"
      done
      echo
      check "$ok" "maven: go-offline through the mirror, $run, files equal to the direct run's"
      if [ "$run" = warm ]; then
        [ "$fetched" = 0 ]
        check $? "maven: the warm run fetched nothing upstream ($fetched)"
      fi
    done
    ;;

  gradle)
    for run in cold warm; do
      before=$(metrics)
      since=$(server_now)
      on_client "$DIR" "$run" <<'EOF'
set -euo pipefail
base=$HOME/$1 run=$2
cd "$base/gradle-cache"
home=$base/gradle-home-$run
if [ -d "$home" ]; then rm -r -- "$home"; fi
mkdir -p gradle
start=$(date +%s.%N)
if [ "$run" = cold ]; then
  rm -f gradle/verification-metadata.xml
  GRADLE_USER_HOME=$home mise exec -- gradle -q --no-configuration-cache --no-daemon \
    --write-verification-metadata sha256 help >/dev/null
  GRADLE_USER_HOME=$home mise exec -- gradle -q --no-configuration-cache --no-daemon resolveAll
  # Through the cache, the same components with the same sha256 as directly (the origin
  # comments aside).
  if cmp -s <(grep -v '<!--\|origin=' "$base/verification-direct.xml") \
            <(grep -v '<!--\|origin=' gradle/verification-metadata.xml); then
    echo "  verification metadata equals the direct run's"
  else
    echo "  verification metadata differs:"
    diff <(grep -v '<!--\|origin=' "$base/verification-direct.xml") \
         <(grep -v '<!--\|origin=' gradle/verification-metadata.xml) | head -10
    exit 1
  fi
else
  # Strict verification against the direct run's metadata.
  cp "$base/verification-direct.xml" gradle/verification-metadata.xml
  GRADLE_USER_HOME=$home mise exec -- gradle -q --no-configuration-cache --no-daemon \
    --dependency-verification strict resolveAll
fi
end=$(date +%s.%N)
printf '  gradle %s: %.1f s, %s files in its cache\n' "$run" "$(echo "$end - $start" | bc)" \
  "$(find "$home/caches/modules-2/files-2.1" -type f | wc -l)"
rm -r -- "$home"
EOF
      ok=$?
      after=$(metrics)
      lines=$(access_since "$since" | jq -c 'select(.cache == "maven-central" or .cache == "gradle-plugins")')
      fetched=$(fetched_between "$before" "$after")
      echo "  requests $(wc -l <<<"$lines"), upstream $fetched; by cache and result:"
      jq -r '"\(.cache) \(.result)"' <<<"$lines" | sort | uniq -c | sed 's/^ */    /'
      echo "  methods: $(jq -r '.method' <<<"$lines" | sort | uniq -c | tr '\n' ' ')"
      for extension in sha1 md5 sha256 sha512; do
        printf '  .%s asked: %s' "$extension" "$(jq -r '.path' <<<"$lines" | grep -c "\\.$extension\$")"
      done
      echo
      if [ "$run" = cold ]; then
        check "$ok" "maven: gradle cold through the caches, verification metadata equal to the direct run's"
      else
        check "$ok" "maven: gradle warm passes strict verification with the direct run's metadata"
        [ "$fetched" = 0 ]
        check $? "maven: the gradle warm run fetched nothing upstream ($fetched)"
      fi
    done
    ;;

  parallel)
    fresh_store
    since=$(server_now)
    before=$(upstream_fetches maven-central)
    on_client "$DIR" "$PARALLEL" "$PARALLEL_OPTS" <<'EOF'
set -euo pipefail
base=$HOME/$1 n=$2 opts=$3
cd "$base/mvn"
for i in $(seq 1 "$n"); do if [ -d "$base/par-$i" ]; then rm -r -- "$base/par-$i"; fi; done
start=$(date +%s.%N)
pids=()
for i in $(seq 1 "$n"); do
  MAVEN_OPTS=$opts mise exec -- mvn -B -q -s ../settings-cache.xml -Dmaven.repo.local="$base/par-$i" \
    dependency:go-offline >"$base/par-$i.log" 2>&1 &
  pids+=($!)
done
fail=0
for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
end=$(date +%s.%N)
printf '  %s parallel cold go-offline runs: %.1f s\n' "$n" "$(echo "$end - $start" | bc)"
cd "$base"
for i in $(seq 1 "$n"); do
  [ -s "par-$i.log" ] && { echo "  run $i:"; tail -5 "par-$i.log"; }
  (cd "par-$i" && find . -type f ! -name '_remote.repositories' ! -name '*.lastUpdated' \
    ! -name '*.sha1' ! -name '*.md5' ! -name '*.sha256' ! -name '*.sha512' ! -name 'resolver-status.properties' \
    ! -name 'maven-metadata-*.xml' -exec sha1sum {} + | sort -k2) >"par-$i.sha1"
  cmp -s direct.sha1 "par-$i.sha1" || { echo "  run $i: files differ from the direct run's"; fail=1; }
  rm -f -- "par-$i.log" "par-$i.sha1"; rm -r -- "par-$i"
done
exit "$fail"
EOF
    check $? "maven: $PARALLEL parallel cold go-offline runs succeeded, each equal to the direct run"
    after=$(upstream_fetches maven-central)
    lines=$(access_since "$since" | jq -c 'select(.cache == "maven-central")')
    echo "  access lines by result:"; by_result <<<"$lines" | sed 's/^/    /'
    distinct=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u | wc -l)
    misses=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | wc -l)
    notfound=$(jq -r 'select(.status == 404) | .path' <<<"$lines" | sort -u | wc -l)
    # Each release artefact's miss also fetches its .sha512 first (no access line of its own).
    artefacts=$(jq -r 'select(.result == "miss") | .path' <<<"$lines" | sort -u |
      grep -Evc '(\.(sha1|md5|sha256|sha512|asc)|maven-metadata\.xml|SNAPSHOT[^/]*)$')
    echo "  requests $(wc -l <<<"$lines"), upstream $((after - before)), distinct objects fetched $distinct, misses $misses, distinct 404s $notfound, artefacts $artefacts"
    [ "$misses" = "$distinct" ] && [ "$((after - before))" -le "$((distinct + notfound + artefacts))" ]
    check $? "maven: one upstream fetch per object under $PARALLEL parallel runs"
    ;;

  extras)
    before=$(upstream_fetches maven-central)
    on_client "$BASE" "$CENTRAL" <<'EOF'
set -euo pipefail
cache=$1 central=$2
fail=0
pom=/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom
for name in x-checksum-sha1 x-checksum-md5; do
  want=$(curl -fsSI "$central$pom" | tr -d '\r' | awk -v n="$name:" 'tolower($1) == n { print $2 }')
  for run in cold warm; do
    got=$(curl -fsSI "$cache/maven2$pom" | tr -d '\r' | awk -v n="$name:" 'tolower($1) == n { print $2 }')
    [ -n "$want" ] && [ "$got" = "$want" ] || { echo "  $name $run: $got, Central says $want"; fail=1; }
  done
done
sha1=$(curl -fsS "$cache/maven2$pom" | sha1sum | cut -d' ' -f1)
[ "$sha1" = "$(curl -fsS "$cache/maven2$pom.sha1")" ] || { echo "  the pom's .sha1 does not match it"; fail=1; }
echo "  the pom's checksum fields equal Central's, cold and warm"
for _ in 1 2 3; do
  status=$(curl -s -o /dev/null -w '%{http_code}' "$cache/maven2/org/example/e2e-none/1.0/e2e-none-1.0.pom")
  [ "$status" = 404 ] || { echo "  a missing pom: $status"; fail=1; }
done
for path in /robots.txt /com/google/guava/guava/ /com/google/guava/guava/33.3.1-jre/other-33.3.1-jre.jar; do
  status=$(curl -s -o /dev/null -w '%{http_code}' "$cache/maven2$path")
  [ "$status" = 404 ] || { echo "  $path: $status"; fail=1; }
done
status=$(curl -s -o /dev/null -w '%{http_code}' -X PUT --data x "$cache/maven2/org/example/e2e/1.0/e2e-1.0.pom")
[ "$status" = 405 ] || { echo "  a deploy: $status"; fail=1; }
exit "$fail"
EOF
    check $? "maven: checksum fields replayed, 404s, the strict layout and deploys"
    # A Central artefact with a .sha512: fetched beside it and verified against, then the client's
    # own request for it is a hit; one without: a 404, and the artefact served all the same.
    since=$(server_now)
    on_client "$BASE" "$CENTRAL" "$SHA512_FILE" "$NO_SHA512_FILE" <<'EOF'
set -euo pipefail
cache=$1 central=$2 summed=$3 unsummed=$4
fail=0
want=$(curl -fsS "$central$summed.sha512" | cut -d' ' -f1)
got=$(curl -fsS "$cache/maven2$summed" | sha512sum | cut -d' ' -f1)
[ -n "$want" ] && [ "$got" = "$want" ] || { echo "  $summed: $got, its .sha512 says $want"; fail=1; }
[ "$(curl -fsS "$cache/maven2$summed.sha512")" = "$(curl -fsS "$central$summed.sha512")" ] ||
  { echo "  the .sha512 served differs from Central's"; fail=1; }
status=$(curl -s -o /dev/null -w '%{http_code}' "$cache/maven2$unsummed.sha512")
[ "$status" = 404 ] || { echo "  $unsummed.sha512: $status"; fail=1; }
cmp -s <(curl -fsS "$cache/maven2$unsummed") <(curl -fsS "$central$unsummed") ||
  { echo "  $unsummed differs from Central's"; fail=1; }
echo "  a .sha512 checked and served from the cache; a missing one breaks nothing"
exit "$fail"
EOF
    check $? "maven: an artefact verified against its .sha512, one without served"
    lines=$(access_since "$since" | jq -c 'select(.cache == "maven-central")')
    jq -r '"  \(.result) \(.status) \(.path)"' <<<"$lines"
    [ "$(jq -r 'select(.path | endswith(".jar.sha512")) | .result' <<<"$lines")" = hit ]
    check $? "maven: the .sha512 the artefact's fetch kept is a hit for the client"
    before=$(upstream_fetches maven-central)
    # The two ways an artefact is verified against upstream's SHA-256: Google's .sha256 files
    # (fetched beside the file), Artifactory's x-checksum-sha256 field.
    since=$(server_now)
    on_client "$BASE" "$GOOGLE_FILE" "$SPRING_FILE" <<'EOF'
set -euo pipefail
cache=$1 google=$2 spring=$3
fail=0
want=$(curl -fsS "https://dl.google.com/dl/android/maven2$google.sha256")
got=$(curl -fsS "$cache/google$google" | sha256sum | cut -d' ' -f1)
[ "$got" = "$want" ] || { echo "  google: $got, its .sha256 says $want"; fail=1; }
want=$(curl -fsSI "https://repo.spring.io/milestone$spring" | tr -d '\r' |
  awk 'tolower($1) == "x-checksum-sha256:" { print $2 }')
got=$(curl -fsS -D head.txt "$cache/spring-milestone$spring" | sha256sum | cut -d' ' -f1)
replayed=$(tr -d '\r' <head.txt | awk 'tolower($1) == "x-checksum-sha256:" { print $2 }')
rm -f head.txt
[ -n "$want" ] && [ "$got" = "$want" ] && [ "$replayed" = "$want" ] ||
  { echo "  spring: $got, replayed $replayed, upstream says $want"; fail=1; }
echo "  google's and Artifactory's sha256 match the bytes served"
exit "$fail"
EOF
    check $? "maven: artefacts from a .sha256 repository and an Artifactory one served intact"
    access_since "$since" | jq -r 'select(.cache == "google") | "  google: \(.result) \(.path)"'
    # The jar's miss made two upstream requests: the jar and its .sha256.
    google=$(upstream_fetches google)
    echo "  google upstream requests: $google"
    [ "$google" = 2 ]
    check $? "maven: the google cache fetched the .sha256 too ($google requests for one jar)"
    after=$(upstream_fetches maven-central)
    # Two HEADs and a GET of the pom are one fetch, the 404 one, the rest none.
    echo "  upstream requests: $((after - before))"
    [ "$((after - before))" -le 3 ]
    check $? "maven: the extras made at most 3 upstream requests ($((after - before)))"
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
    check $? "maven: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  direct-maven) ;; # done above, falling through to the Gradle arm

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
