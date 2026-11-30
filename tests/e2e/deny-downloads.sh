#!/usr/bin/env bash
# The version denylist where listings are signed or name no versions, so only downloads are
# refused: an OCI, a Maven and an apt cache on one unit (E2E_DENY_UNIT, plain HTTP on
# E2E_DENY_PORT) in front of ghcr.io, Maven Central and archive.ubuntu.com.
#   setup     installs the binary as the unit with its own user, configuration and data
#             directory: OCI denies E2E_DENY_OCI, Maven E2E_DENY_MAVEN (written as `3.17`, which
#             Maven compares equal to `3.17.0`), apt E2E_DENY_APT.
#   downloads podman pulls the denied tag (refused) and another (pulled); mvn fetches the denied
#             version (refused) and another (fetched); apt-get downloads the denied package
#             (refused) and another (downloaded). Every refusal is a 403 the client reports,
#             and nothing denied is fetched upstream.
#   stop      stops the unit and uninstalls it: files, user.
# Needs sudo on the server; podman, mvn and apt-get on the client. Usage: deny-downloads.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_DENY_UNIT:-cachedaddy-policy}
E2E_ADMIN=${E2E_DENY_ADMIN:-127.0.0.1:28157}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_DENY_PORT:-18157}
HOST=$E2E_SERVER_ADDR
BASE="http://$HOST:$PORT"
DIR=${E2E_DENY_CLIENT_DIR:-e2e-deny-downloads} # on the client, under its home
# Each: the denylist entry, what the client asks for that it refuses, and what it still gets.
OCI_DENY=${E2E_DENY_OCI:-ghcr.io/containerd/busybox@1.36}
OCI_DENIED=${E2E_DENY_OCI_DENIED:-ghcr.io/containerd/busybox:1.36}
OCI_KEPT=${E2E_DENY_OCI_KEPT:-ghcr.io/containerd/busybox:1.32}
MAVEN_DENY=${E2E_DENY_MAVEN:-org.apache.commons:commons-lang3@3.17}
MAVEN_DENIED=${E2E_DENY_MAVEN_DENIED:-org.apache.commons:commons-lang3:3.17.0}
MAVEN_KEPT=${E2E_DENY_MAVEN_KEPT:-org.apache.commons:commons-lang3:3.16.0}
APT_DENY=${E2E_DENY_APT:-jq@*}
APT_DENIED=${E2E_DENY_APT_DENIED:-jq}
APT_KEPT=${E2E_DENY_APT_KEPT:-libonig5}

# Runs a client command on the client host in a fresh directory: client <name> <command>.
client() {
  on_client "$DIR/$1" "$BASE" "$HOST:$PORT" "$2" <<'EOF'
work=$HOME/$1 base=$2 authority=$3
if [ -e "$work" ]; then chmod -R u+w "$work" 2>/dev/null; rm -r -- "$work"; fi
mkdir -p "$work" && cd "$work" || exit 1
export HOME=$work XDG_RUNTIME_DIR=$work/run
mkdir -p run
pull() { podman --root "$work/storage" --runroot "$work/run" pull --retry 0 --tls-verify=false "$authority/$1"; }
mvn_get() {
  mkdir -p .m2
  echo "<settings><mirrors><mirror><id>cache</id><mirrorOf>*</mirrorOf><url>$base/maven2</url></mirror></mirrors></settings>" >.m2/settings.xml
  mvn -B -q -s .m2/settings.xml -Dmaven.repo.local="$work/repo" dependency:get -Dartifact="$1" -Dtransitive=false
}
apt_download() {
  mkdir -p lists/partial cache/archives/partial && : >status
  # The client's own release, so its apt reads the indexes; no installed packages besides them.
  echo "deb [trusted=yes] $base/apt/ubuntu $(. /etc/os-release && echo "$VERSION_CODENAME") main universe" >sources.list
  o="-o Dir::Etc::SourceList=$work/sources.list -o Dir::Etc::SourceParts=- -o Dir::State::Lists=$work/lists -o Dir::State::status=$work/status -o Dir::Cache=$work/cache -o Acquire::Retries=0 -o APT::Sandbox::User=root -o Debug::NoLocking=1"
  # shellcheck disable=SC2086
  apt-get -q $o update >/dev/null && apt-get -q $o download "$1"
}
eval "$4" 2>&1
echo "exit $?"
EOF
}

for step in "$@"; do
  case $step in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$OCI_DENY" "$MAVEN_DENY" "$APT_DENY" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 oci=$6 maven=$7 apt=$8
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

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "oci"
type = "oci"
hosts = ["$host"]
deny = ["$oci"]
fetch = { redirect_hosts = ["pkg-containers.githubusercontent.com"] }

[[cache]]
name = "maven"
type = "maven"
hosts = ["$host"]
path_prefix = "/maven2"
deny = ["$maven"]

[[cache]]
name = "apt"
type = "apt"
hosts = ["$host"]
path_prefix = "/apt"
deny = ["$apt"]

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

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
Description=cachedaddy denylist end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
KillSignal=SIGTERM
TimeoutStopSec=30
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
sudo systemctl restart "$unit"
EOF
    check $? "deny-downloads: $E2E_UNIT installed"
    wait_ready
    ;;

  downloads)
    since=$(server_now)
    expect() { # <refused|kept> <what> <output>
      local got
      got=$(tail -1 <<<"$3")
      echo "  $2: $got; $(grep -m1 -iE '403|forbidden|denylist' <<<"$3")"
      if [ "$1" = refused ]; then
        [ "$got" != "exit 0" ] && grep -qiE '403|forbidden' <<<"$3"
      else
        [ "$got" = "exit 0" ]
      fi
    }
    expect refused "podman pull $OCI_DENIED" "$(client oci-denied "pull $OCI_DENIED")"
    check $? "deny-downloads: podman is refused the denied tag"
    expect kept "podman pull $OCI_KEPT" "$(client oci-kept "pull $OCI_KEPT")"
    check $? "deny-downloads: podman pulls another tag"
    expect refused "mvn $MAVEN_DENIED" "$(client maven-denied "mvn_get $MAVEN_DENIED")"
    check $? "deny-downloads: mvn is refused the denied version (denied as ${MAVEN_DENY#*@})"
    expect kept "mvn $MAVEN_KEPT" "$(client maven-kept "mvn_get $MAVEN_KEPT")"
    check $? "deny-downloads: mvn fetches another version"
    expect refused "apt-get download $APT_DENIED" "$(client apt-denied "apt_download $APT_DENIED")"
    check $? "deny-downloads: apt-get is refused the denied package"
    expect kept "apt-get download $APT_KEPT" "$(client apt-kept "apt_download $APT_KEPT")"
    check $? "deny-downloads: apt-get downloads another package"
    lines=$(access_since "$since")
    echo "$lines" | jq -r 'select(.status == 403) | "  403 \(.cache) \(.path)"' | sort | uniq -c
    # A refused download is refused before any fetch: no 403 line has an upstream time.
    if [ "$(echo "$lines" | jq -r 'select(.status == 403 and .upstream_ms != null)' | wc -l)" = 0 ]; then ok=0; else ok=1; fi
    check "$ok" "deny-downloads: nothing denied was fetched upstream"
    echo "  cachedaddy_denied_total: $(metric_sum cachedaddy_denied_total <<<"$(metrics)")"
    ;;

  stop)
    on_server "$E2E_UNIT" <<'EOF'
unit=$1
sudo systemctl disable --now -q "$unit"
for path in "/etc/systemd/system/$unit.service" "/etc/$unit/config.toml"; do
  if sudo test -e "$path"; then sudo rm -- "$path"; fi
done
sudo rmdir "/etc/$unit" 2>/dev/null
for path in "/var/lib/$unit/blobs" "/var/lib/$unit/spool" "/var/lib/$unit/metadata.redb"; do
  if sudo test -e "$path"; then sudo rm -r -- "$path"; fi
done
sudo rmdir "/var/lib/$unit" 2>/dev/null
sudo systemctl daemon-reload
EOF
    on_client "$DIR" <<'EOF'
if [ -e "$HOME/$1" ]; then chmod -R u+w "$HOME/$1" 2>/dev/null; rm -r -- "$HOME/$1"; fi
EOF
    check $? "deny-downloads: stopped and cleaned up"
    uninstall_unit "$E2E_UNIT"
    check $? "deny-downloads: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
