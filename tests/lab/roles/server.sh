# shellcheck shell=bash
# The server host: what the end-to-end and load tests run beside cachedaddy (nginx for origins
# and the comparison, never its default site; perf for profiles, with libc's symbols; the
# PostgreSQL client for the backends checks). Runs as root after versions.sh. Idempotent.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get install -y -q --no-install-recommends nginx-light postgresql-client \
  "linux-tools-$(uname -r)" linux-tools-generic libc6-dbg >/dev/null
systemctl disable --now -q nginx 2>/dev/null || true
# perf for the test user without root: the kernel's own setting, lowered for profiling.
echo 'kernel.perf_event_paranoid = 1' >/etc/sysctl.d/60-cachedaddy-lab-perf.conf
echo 'kernel.kptr_restrict = 0' >>/etc/sysctl.d/60-cachedaddy-lab-perf.conf
sysctl -q -p /etc/sysctl.d/60-cachedaddy-lab-perf.conf
echo "server: $(nginx -v 2>&1 | cut -d/ -f2) nginx, perf $(perf --version | cut -d' ' -f3), psql $(psql --version | cut -d' ' -f3)"
