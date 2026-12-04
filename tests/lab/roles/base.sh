# shellcheck shell=bash
# Every host: the OS packages the tests need, UTC, and mise (pinned, checksummed) in
# /usr/local/bin. Runs as root after versions.sh. Arguments: extra apt packages, if any.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1

. /etc/os-release
if [ "$ID" != "$LAB_OS_ID" ] || [ "$VERSION_ID" != "$LAB_OS_VERSION" ]; then
  echo "warning: written for $LAB_OS_ID $LAB_OS_VERSION, this is $ID $VERSION_ID" >&2
fi
# A cloud image may still be finishing its first boot (2 = done with warnings).
if command -v cloud-init >/dev/null; then cloud-init status --wait >/dev/null || [ $? -eq 2 ]; fi

apt-get update -q >/dev/null
apt-get install -y -q --no-install-recommends ca-certificates curl git jq bc unzip zstd xz-utils \
  python3 openssl nftables sysstat iperf3 rsync build-essential pkg-config "$@" >/dev/null
timedatectl set-timezone UTC

# mise, the release CI pins, checked against the digest above and the release's SHASUMS256.txt.
if [ "$(/usr/local/bin/mise --version 2>/dev/null | cut -d' ' -f1)" != "$MISE_VERSION" ]; then
  d=$(mktemp -d /var/tmp/lab-mise.XXXXXX)
  f=mise-v$MISE_VERSION-linux-x64.tar.gz
  curl -fsSL -o "$d/$f" "https://github.com/jdx/mise/releases/download/v$MISE_VERSION/$f"
  curl -fsSL -o "$d/SHASUMS256.txt" "https://github.com/jdx/mise/releases/download/v$MISE_VERSION/SHASUMS256.txt"
  grep -E "^$MISE_SHA256 +(\./)?$f\$" "$d/SHASUMS256.txt" >/dev/null
  echo "$MISE_SHA256  $d/$f" | sha256sum -c --quiet -
  tar -xzf "$d/$f" -C "$d" mise/bin/mise
  install -m 0755 "$d/mise/bin/mise" /usr/local/bin/mise
  rm -- "$d/$f" "$d/SHASUMS256.txt" "$d/mise/bin/mise"
  rmdir "$d/mise/bin" "$d/mise" "$d"
fi
echo "$(hostname): $PRETTY_NAME, kernel $(uname -r), $(mise --version)"
