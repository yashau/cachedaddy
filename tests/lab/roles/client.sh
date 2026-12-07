# shellcheck shell=bash
# The client host, run as the SSH user (sudo for apt): Ubuntu's podman, Docker (for the Actions
# runner's container jobs, tests/e2e/actions.sh), maven and friends, and the pinned tools of
# client/mise.toml (checksums in its mise.lock) for this user, activated in ~/.bashrc. Expects client/mise.toml and mise.lock in $LAB_UPLOAD. Idempotent.
# Remote snippets are single-quoted on purpose: they expand on the hosts.
# shellcheck disable=SC2016
set -euo pipefail
sudo DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get install -y -q --no-install-recommends podman uidmap slirp4netns passt \
  docker.io maven default-jdk-headless nginx-light libnginx-mod-stream >/dev/null
# Docker's daemon runs for the Actions runner's container jobs; actions.sh adds the runner's user to
# the docker group.
sudo systemctl enable --now -q docker
# nginx is installed for tests that start their own (origins, comparisons, ci-load.sh's balancer in
# front of replicas, with the stream module): never the default site.
sudo systemctl disable --now -q nginx 2>/dev/null || true

dir=$HOME/.config/cachedaddy-lab
mkdir -p "$dir"
install -m 0644 "$LAB_UPLOAD/mise.toml" "$LAB_UPLOAD/mise.lock" "$dir/"
rm -f -- "$LAB_UPLOAD/mise.toml" "$LAB_UPLOAD/mise.lock"
export MISE_TRUSTED_CONFIG_PATHS=$dir MISE_YES=1 MISE_LOCKED=1
# The lab's tools are this user's global tools: the end-to-end scripts run them from any directory.
mkdir -p "$HOME/.config/mise"
ln -sfn "$dir/mise.toml" "$HOME/.config/mise/config.toml"
ln -sfn "$dir/mise.lock" "$HOME/.config/mise/mise.lock"
mise install -q
grep -q 'mise activate bash' "$HOME/.bashrc" || echo 'eval "$(/usr/local/bin/mise activate bash)"' >>"$HOME/.bashrc"
# Non-interactive SSH commands do not read .bashrc's interactive part: the shims, first on PATH.
grep -q 'mise/shims' "$HOME/.profile" 2>/dev/null ||
  echo 'PATH="$HOME/.local/share/mise/shims:$PATH"' >>"$HOME/.profile"
grep -q 'mise/shims' "$HOME/.bashrc" ||
  sed -i '1i PATH="$HOME/.local/share/mise/shims:$PATH"' "$HOME/.bashrc"
eval "$(mise activate bash --shims)"
echo "client: node $(node --version), python $(python --version | cut -d' ' -f2), pnpm $(pnpm --version)," \
  "uv $(uv --version | cut -d' ' -f2), oras $(oras version | sed -n 's/^Version: *//p'), crane $(crane version)," \
  "$(podman --version), $(docker --version | cut -d, -f1), maven $(mvn -B -v 2>/dev/null | sed -n '1s/Apache Maven \([^ ]*\).*/\1/p'), curl $(curl --version | sed -n '1s/curl \([^ ]*\).*/\1/p')"
