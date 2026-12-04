# shellcheck shell=bash
# The build host (the server itself unless the inventory names another): the C toolchain the
# crates' build scripts use, and sccache (pinned, checksummed) as a system service shared by every
# build on the host. Runs as root after versions.sh. Argument: the user that builds. Idempotent.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
user=$1
apt-get install -y -q --no-install-recommends clang libclang-dev cmake perl >/dev/null

if [ "$(/usr/local/bin/sccache --version 2>/dev/null | cut -d' ' -f2)" != "$SCCACHE_VERSION" ]; then
  f=sccache-v$SCCACHE_VERSION-x86_64-unknown-linux-musl
  d=$(mktemp -d /var/tmp/lab-sccache.XXXXXX)
  curl -fsSL -o "$d/$f.tar.gz" "https://github.com/mozilla/sccache/releases/download/v$SCCACHE_VERSION/$f.tar.gz"
  echo "$SCCACHE_SHA256  $d/$f.tar.gz" | sha256sum -c --quiet -
  tar -xzf "$d/$f.tar.gz" -C "$d" "$f/sccache"
  install -m 0755 "$d/$f/sccache" /usr/local/bin/sccache
  rm -- "$d/$f.tar.gz" "$d/$f/sccache"
  rmdir "$d/$f" "$d"
fi
install -d -m 0755 -o "$user" -g "$user" /srv/sccache
install -d -m 0755 /etc/cachedaddy-lab
cat >/etc/cachedaddy-lab/sccache.env <<'ENV'
SCCACHE_DIR=/srv/sccache
SCCACHE_CACHE_SIZE=50G
SCCACHE_IDLE_TIMEOUT=0
SCCACHE_START_SERVER=1
SCCACHE_NO_DAEMON=1
SCCACHE_LOG=warn
ENV
# What every build on this host sources (lab.sh's build step does).
cat >/etc/cachedaddy-lab/build.env <<'ENV'
export RUSTC_WRAPPER=/usr/local/bin/sccache
export CARGO_INCREMENTAL=0
ENV
cat >/etc/systemd/system/lab-sccache.service <<UNIT
[Unit]
Description=sccache server for cachedaddy builds
After=network.target

[Service]
User=$user
Group=$user
EnvironmentFile=/etc/cachedaddy-lab/sccache.env
ExecStart=/usr/local/bin/sccache
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable -q --now lab-sccache.service
systemctl is-active -q lab-sccache.service
echo "build: $(sccache --version), clang $(clang --version | sed -n '1s/.*version \([^ ]*\).*/\1/p'), cmake $(cmake --version | sed -n '1s/.* //p')"
