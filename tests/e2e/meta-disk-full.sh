#!/usr/bin/env bash
# The redb metadata store on a disk that fills up, and gets room again, with no restart.
#   setup  on the server: a unit E2E_META_UNIT running E2E_BINARY (already there, a release
#          build) with one generic HTTP cache in front of a local upstream (Python's http.server
#          on 127.0.0.1, serving files written for the purpose), its blobs on the ordinary disk
#          and its metadata on a tmpfs of E2E_META_SIZE, small enough to fill.
#   run    fetches files (stored), fills the metadata's disk to the last byte, fetches more:
#          a commit fails and the store goes out of service (503); frees the disk again and
#          checks, with no restart, that new fetches are stored and served as hits, that the
#          files stored before the disk filled are still hits, that the store logged going out
#          of service (WARN) and coming back (INFO), and that the unit's process never changed.
#   stop   stops the unit, unmounts the tmpfs and removes everything the setup installed.
# Needs sudo on the server, mise (lib.sh: the upstream) and curl there.
# Usage: meta-disk-full.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

: "${E2E_BINARY:?set E2E_BINARY to the release binary on the server, e.g. /home/admin/cachedaddy}"
UNIT=${E2E_META_UNIT:-cachedaddy-meta-full}
PORT=${E2E_META_PORT:-18197}
ADMIN=${E2E_META_ADMIN:-127.0.0.1:18198}
UPSTREAM=${E2E_META_UPSTREAM:-127.0.0.1:18196}
SIZE=${E2E_META_SIZE:-16m}
HOST=${E2E_META_HOST:-files.cache.example.test}
out=$E2E_OUT/meta-disk-full.txt
sync_repo "$E2E_SERVER" # the upstream is the repository's Python (lib.sh)

for step in "$@"; do
  echo "== $step" | tee -a "$out"
  case $step in
  setup)
    on_server "$UNIT" "$E2E_BINARY" "$PORT" "$ADMIN" "$UPSTREAM" "$SIZE" "$HOST" <<'EOF' | tee -a "$out"
set -eu
unit=$1 binary=$2 port=$3 admin=$4 upstream=$5 size=$6 host=$7
me=$(id -un)
for p in "$port" "${admin##*:}" "${upstream##*:}"; do
  if ss -ltn | grep -q ":$p "; then echo "port $p is taken" >&2; exit 1; fi
done
sudo install -d -m 0755 -o "$me" -g "$me" "/etc/$unit" "/var/lib/$unit" "/var/lib/$unit/files" "/var/lib/$unit/meta"
sudo mount -t tmpfs -o "size=$size,uid=$(id -u),gid=$(id -g),mode=0755" "$unit-meta" "/var/lib/$unit/meta"
for i in $(seq 1 400); do head -c 65536 /dev/urandom >"/var/lib/$unit/files/f$i"; done
cat >"/etc/$unit/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "127.0.0.1:$port"

[[cache]]
name = "files"
type = "http"
hosts = ["$host"]
upstream = "http://$upstream"
paths = ["/**"]
class = "immutable"

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/meta/metadata.redb"
cache_size = "1MiB"
TOML
sudo systemd-run --quiet --unit="$unit-upstream" -p User="$me" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:http-server -- --bind "${upstream%:*}" --directory "/var/lib/$unit/files" "${upstream##*:}"
sudo systemd-run --quiet --unit="$unit" -p User="$me" "$binary" serve --config "/etc/$unit/config.toml"
for _ in $(seq 50); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && { echo "  ready"; exit 0; }; sleep 0.2; done
sudo journalctl -u "$unit" --no-pager | tail -20
exit 1
EOF
    ;;
  run)
    on_server "$UNIT" "$PORT" "$HOST" <<'EOF' | tee -a "$out"
set -eu
unit=$1 port=$2 host=$3
meta=/var/lib/$unit/meta
# Fetches files <from>..<to>; prints how many of each status and cache result came back.
fetch() {
  for i in $(seq "$1" "$2"); do
    curl -s -o /dev/null -w '%{http_code}\n' -H "Host: $host" "http://127.0.0.1:$port/f$i" || echo 000
  done | sort | uniq -c | tr '\n' ' '
  echo
}
pid() { systemctl show -p MainPID --value "$unit"; }
since=$(date '+%Y-%m-%d %H:%M:%S')
before=$(pid)
fail=0
echo "stored before:   $(fetch 1 40)"
echo "hits before:     $(fetch 1 40)"
# Fill the metadata's disk: every byte, so the next commit that needs a page fails.
dd if=/dev/zero of="$meta/filler" bs=64k status=none 2>/dev/null || true
echo "metadata disk:   $(df -h --output=avail "$meta" | tail -1) free"
full=$(fetch 41 200)
echo "while full:      $full"
case $full in *503*) ;; *) echo "  FAIL: no 503 while the metadata's disk was full"; fail=1 ;; esac
rm -f -- "$meta/filler"
echo "metadata disk:   $(df -h --output=avail "$meta" | tail -1) free"
back=""
for _ in $(seq 1 50); do
  back=$(fetch 201 201)
  case $back in *" 200 "*) break ;; esac
  sleep 0.2
done
after=$(fetch 202 300)
echo "room again:      $after"
case $after in *" 200 "*) ;; *) echo "  FAIL: fetches did not recover"; fail=1 ;; esac
case $after in *503*|*500*) echo "  FAIL: errors after the disk had room"; fail=1 ;; esac
hits=$(fetch 202 300)
echo "hits after:      $hits"
sleep 1
old_since=$(date '+%Y-%m-%d %H:%M:%S')
old=$(fetch 1 40)
echo "stored before:   $old"
case "$hits$old" in *503*|*500*|*000*) echo "  FAIL: errors on hits after recovery"; fail=1 ;; esac
journal=$(sudo journalctl -u "$unit" --since "$since" -o cat --no-pager)
# The files stored before the disk filled, fetched last: each a hit.
results=$(sudo journalctl -u "$unit" --since "$old_since" -o cat --no-pager | grep '^{' |
  jq -rs 'map(select(.target == "cachedaddy::access") | .fields.result) | group_by(.) | map("\(.[0]) \(length)") | join(" ")')
echo "stored before, results: $results"
[ "$results" = "hit 40" ] || { echo "  FAIL: the files stored before are not all hits"; fail=1; }
warned=$(echo "$journal" | grep -c 'a write to the metadata store failed' || true)
reopened=$(echo "$journal" | grep -c 'the metadata store is open again' || true)
echo "logged:          out of service $warned, back $reopened"
[ "$warned" -ge 1 ] || { echo "  FAIL: no WARN on going out of service"; fail=1; }
[ "$reopened" -ge 1 ] || { echo "  FAIL: no INFO on coming back"; fail=1; }
after_pid=$(pid)
echo "process:         $before then $after_pid"
[ "$before" = "$after_pid" ] || { echo "  FAIL: the process changed (a restart)"; fail=1; }
if [ "$fail" = 0 ]; then echo "PASS"; else echo "FAIL"; fi
exit "$fail"
EOF
    ;;
  stop)
    on_server "$UNIT" <<'EOF' | tee -a "$out"
set -eu
unit=$1
sudo systemctl stop "$unit" "$unit-upstream" 2>/dev/null || true
if mountpoint -q "/var/lib/$unit/meta"; then sudo umount "/var/lib/$unit/meta"; fi
EOF
    uninstall_unit "$UNIT" | tee -a "$out"
    ;;
  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
