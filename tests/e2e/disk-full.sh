#!/usr/bin/env bash
# The whole cache on a disk that fills up under load, and gets room again, with no restart.
#   setup  on the server: a unit E2E_DISKFULL_UNIT running E2E_BINARY (already there, a release
#          build) with one generic HTTP cache in front of a local origin (Python's http.server on
#          127.0.0.1, serving files written for the purpose on the ordinary disk). What the cache
#          keeps (blobs and redb metadata) is on one ext4 image of E2E_DISKFULL_SIZE, loop-mounted,
#          small enough to fill; the spool too with E2E_DISKFULL_SPOOL=image (by default it is on
#          the ordinary disk, so misses while full stream from it: a full spool aborts them); with
#          E2E_DISKFULL_BLOBS=disk the blobs are on the ordinary disk, leaving the metadata alone
#          on the image (its writes are then the ones the full disk refuses). The
#          evictor's free-space round is off (free_space_low = "0%"): the test is what happens when
#          the disk fills anyway.
#   run    stores E2E_DISKFULL_WARM files, then runs E2E_DISKFULL_WORKERS parallel fetchers for the
#          whole run on the stored files (hits), with E2E_DISKFULL_MISS_RATE fetches a second of
#          files never fetched among them (misses, stored as they come). After E2E_DISKFULL_BEFORE
#          seconds it fills the image to the last byte, holds it full for E2E_DISKFULL_HOLD
#          seconds, frees it, and goes on for E2E_DISKFULL_AFTER seconds. Prints each phase's
#          answers by kind and status, and checks: while full, every hit is still served (200) and
#          no miss fails (each served, uncached); from E2E_DISKFULL_GRACE seconds after the disk
#          has room, every answer is a 200; the stored files are hits again; the store, if it
#          went out of service, came back; /readyz is ready at the end; the process never changed
#          (no restart).
#   stop   stops the unit, unmounts and deletes the image and removes everything the setup made.
# Needs sudo, mise (lib.sh: the origin and the load), curl and mkfs.ext4 on the server.
# Usage: disk-full.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

: "${E2E_BINARY:?set E2E_BINARY to the release binary on the server, e.g. /home/admin/cachedaddy}"
UNIT=${E2E_DISKFULL_UNIT:-cachedaddy-disk-full}
PORT=${E2E_DISKFULL_PORT:-18273}
ADMIN=${E2E_DISKFULL_ADMIN:-127.0.0.1:18274}
UPSTREAM=${E2E_DISKFULL_UPSTREAM:-127.0.0.1:18272}
SIZE=${E2E_DISKFULL_SIZE:-256M}
HOST=${E2E_DISKFULL_HOST:-files.cache.example.test}
FILES=${E2E_DISKFULL_FILES:-4000}
FILE_KIB=${E2E_DISKFULL_FILE_KIB:-16}
MISS_RATE=${E2E_DISKFULL_MISS_RATE:-20}
SPOOL=${E2E_DISKFULL_SPOOL:-disk}
BLOBS=${E2E_DISKFULL_BLOBS:-image}
WARM=${E2E_DISKFULL_WARM:-200}
WORKERS=${E2E_DISKFULL_WORKERS:-16}
BEFORE=${E2E_DISKFULL_BEFORE:-10}
HOLD=${E2E_DISKFULL_HOLD:-30}
AFTER=${E2E_DISKFULL_AFTER:-30}
GRACE=${E2E_DISKFULL_GRACE:-5}
out=$E2E_OUT/disk-full.txt
sync_repo "$E2E_SERVER" # the origin and the load are the repository's Python (lib.sh)

for step in "$@"; do
  echo "== $step" | tee -a "$out"
  case $step in
  setup)
    on_server "$UNIT" "$E2E_BINARY" "$PORT" "$ADMIN" "$UPSTREAM" "$SIZE" "$HOST" "$FILES" "$FILE_KIB" "$SPOOL" "$BLOBS" <<'EOF' | tee -a "$out"
set -eu
unit=$1 binary=$2 port=$3 admin=$4 upstream=$5 size=$6 host=$7 files=$8 kib=$9 spool=${10} blobs=${11}
me=$(id -un)
for p in "$port" "${admin##*:}" "${upstream##*:}"; do
  if ss -ltn | grep -q ":$p "; then echo "port $p is taken" >&2; exit 1; fi
done
lib=/var/lib/$unit
sudo install -d -m 0755 -o "$me" -g "$me" "/etc/$unit" "$lib" "$lib/files" "$lib/disk"
truncate -s "$size" "$lib/disk.img"
mkfs.ext4 -q -F -m 0 "$lib/disk.img"
sudo mount -o loop "$lib/disk.img" "$lib/disk"
sudo chown "$me:$me" "$lib/disk"
echo "  image: $(df -h --output=size,avail "$lib/disk" | tail -1)"
for i in $(seq 1 "$files"); do head -c "$((kib * 1024))" /dev/urandom >"$lib/files/f$i"; done
cat >"/etc/$unit/config.toml" <<TOML
[log]
format = "json"
# Hundreds of thousands of requests: the journal would drop lines. The checks count by metrics.
access = false

[admin]
address = "$admin"

[spool]
path = "$lib/$( [ "$spool" = image ] && echo disk/spool || echo spool )"

[eviction]
free_space_low = "0%"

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
path = "$lib/$( [ "$blobs" = image ] && echo disk/blobs || echo blobs )"

[metadata]
type = "redb"
path = "$lib/disk/meta/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit-upstream" -p User="$me" -E HOME="$HOME" "$(command -v mise)" -C "$HOME/.cache/cachedaddy-e2e/repo" \
  run --raw -q e2e:http-server -- --bind "${upstream%:*}" --directory "$lib/files" "${upstream##*:}"
sudo systemd-run --quiet --unit="$unit" -p User="$me" "$binary" serve --config "/etc/$unit/config.toml"
for _ in $(seq 50); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && { echo "  ready"; exit 0; }; sleep 0.2; done
sudo journalctl -u "$unit" --no-pager | tail -20
exit 1
EOF
    ;;
  run)
    on_server "$UNIT" "$PORT" "$ADMIN" "$HOST" "$FILES" "$WARM" "$WORKERS" "$BEFORE" "$HOLD" "$AFTER" "$GRACE" "$MISS_RATE" <<'EOF' | tee -a "$out"
set -eu
unit=$1 port=$2 admin=$3 host=$4 files=$5 warm=$6 workers=$7 before=$8 hold=$9 after=${10} grace=${11} rate=${12}
lib=/var/lib/$unit
disk=$lib/disk
work=$(mktemp -d "$HOME/disk-full.XXXXXX")
pid() { systemctl show -p MainPID --value "$unit"; }
since=$(date '+%Y-%m-%d %H:%M:%S')
first_pid=$(pid)
fail=0
# Stores the warm set, then checks each is a hit.
for pass in stored hits; do
  for i in $(seq 1 "$warm"); do
    curl -s -o /dev/null -w '%{http_code}\n' -H "Host: $host" "http://127.0.0.1:$port/f$i" || echo 000
  done | sort | uniq -c | tr '\n' ' ' | sed "s/^/  warm $pass: /"
  echo
done
# The load: workers fetch stored files, and a file never fetched (each cold file once) whenever
# one is due at `rate` a second (each worker at most every other request); one line per answer:
# seconds since the start, kind, status.
cat >"$work/load.py" <<'PY'
import http.client, random, sys, threading, time
port, host, warm, files, workers, seconds, rate, out = sys.argv[1:9]
port, warm, files, workers = int(port), int(warm), int(files), int(workers)
seconds, rate = float(seconds), float(rate)
cold = list(range(warm + 1, files + 1))
random.shuffle(cold)
lock = threading.Lock()
lines = []
start = time.monotonic()
due = [start]
def worker(n):
    rng = random.Random(n)
    conn = None
    kind = "miss"
    while time.monotonic() - start < seconds:
        # A miss at most every other request, so hits go on however many misses are due.
        last, kind, i = kind, "hit", rng.randint(1, warm)
        with lock:
            if last == "hit" and cold and time.monotonic() >= due[0]:
                due[0] += 1 / rate
                kind, i = "miss", cold.pop()
        status = 0
        try:
            if conn is None:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            conn.request("GET", "/f%d" % i, headers={"Host": host})
            r = conn.getresponse()
            r.read()
            status = r.status
            if r.getheader("connection", "").lower() == "close":
                conn.close(); conn = None
        except Exception:
            if conn is not None:
                conn.close()
            conn = None
        with lock:
            lines.append("%.3f %s %d" % (time.monotonic() - start, kind, status))
threads = [threading.Thread(target=worker, args=(n,)) for n in range(workers)]
for t in threads: t.start()
for t in threads: t.join()
with open(out, "w") as f:
    f.write("\n".join(lines) + "\n")
PY
# /readyz once a second, for the whole run.
( end=$((SECONDS + before + hold + after)); while [ "$SECONDS" -lt "$end" ]; do
    printf '%s %s\n' "$(date +%s.%N)" "$(curl -s -o /dev/null -w '%{http_code}' "http://$admin/readyz" || echo 000)"
    sleep 1
  done >"$work/readyz.txt" ) &
ready_pid=$!
t0=$(date +%s.%N)
mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- "$work/load.py" "$port" "$host" "$warm" "$files" "$workers" "$((before + hold + after))" "$rate" "$work/answers.txt" &
load=$!
sleep "$before"
# Fill the disk: every byte, so the next write that needs a block fails.
dd if=/dev/zero of="$disk/filler" bs=64k status=none 2>/dev/null || true
t_full=$(date +%s.%N)
echo "  full at +$(awk "BEGIN{print $t_full - $t0}")s: $(df -B1 --output=avail "$disk" | tail -1) bytes free"
sleep "$hold"
echo "  before freeing: $(df -B1 --output=avail "$disk" | tail -1) bytes free"
rm -f -- "$disk/filler"
t_free=$(date +%s.%N)
echo "  freed at +$(awk "BEGIN{print $t_free - $t0}")s: $(df -h --output=avail "$disk" | tail -1) free"
wait "$load"
wait "$ready_pid" || true
full=$(awk "BEGIN{print $t_full - $t0}")
freed=$(awk "BEGIN{print $t_free - $t0}")
# Each phase's answers: before, full, the grace after freeing, after.
summary=$(mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- - "$work/answers.txt" "$full" "$freed" "$grace" <<'PY'
import collections, sys
path, full, freed, grace = sys.argv[1], float(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4])
phases = collections.OrderedDict((p, collections.Counter()) for p in ("before", "full", "grace", "after"))
for line in open(path):
    t, kind, status = line.split()
    t = float(t)
    p = "before" if t < full else "full" if t < freed else "grace" if t < freed + grace else "after"
    phases[p][(kind, status)] += 1
for p, c in phases.items():
    print(p, " ".join("%s=%s:%d" % (k, s, n) for (k, s), n in sorted(c.items())))
PY
)
echo "$summary" | sed 's/^/  answers /'
line() { echo "$summary" | grep "^$1 "; }
case " $(line full) " in *" hit=200:"*) ;; *) echo "  FAIL: no hit served while full"; fail=1 ;; esac
if line full | tr ' ' '\n' | grep '^hit=' | grep -vq '^hit=200:'; then
  echo "  FAIL: a hit failed while the disk was full"; fail=1
fi
if line full | tr ' ' '\n' | grep '^miss=' | grep -vq '^miss=200:'; then
  echo "  FAIL: a miss failed while the disk was full"; fail=1
fi
if line after | tr ' ' '\n' | sed 1d | grep -vq '=200:'; then
  echo "  FAIL: errors ${grace}s after the disk had room"; fail=1
fi
case " $(line after) " in *" miss=200:"*) ;; *) echo "  FAIL: no miss after the disk had room"; fail=1 ;; esac
# The stored files once more, alone: each a hit (counted by the hits metric).
sleep 1
hits() { curl -s "http://$admin/metrics" | awk '/^cachedaddy_hits_total/ { s += $NF } END { printf "%.0f", s }'; }
hits_before=$(hits)
statuses=$(for i in $(seq 1 "$warm"); do
  curl -s -o /dev/null -w '%{http_code}\n' -H "Host: $host" "http://127.0.0.1:$port/f$i" || echo 000
done | sort | uniq -c | tr '\n' ' ')
hits_after=$(hits)
echo "  warm set again: $statuses, hits +$((hits_after - hits_before))"
[ "$(echo $statuses)" = "$warm 200" ] && [ "$((hits_after - hits_before))" = "$warm" ] ||
  { echo "  FAIL: the stored files are not all hits"; fail=1; }
# /readyz: not ready at some point while full, ready at the end.
mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:py -- - "$work/readyz.txt" "$t0" "$t_full" "$t_free" <<'PY' | sed 's/^/  readyz /'
import sys
path, t0, full, freed = sys.argv[1], *map(float, sys.argv[2:])
rows = [l.split() for l in open(path)]
for phase, lo, hi in (("before", t0, full), ("full", full, freed), ("after", freed, 1e18)):
    seen = [s for t, s in rows if lo <= float(t) < hi]
    print(phase, " ".join("%s:%d" % (s, seen.count(s)) for s in sorted(set(seen))))
PY
last=$(tail -1 "$work/readyz.txt" | cut -d' ' -f2)
[ "$last" = 200 ] || { echo "  FAIL: /readyz is $last at the end"; fail=1; }
journal=$(sudo journalctl -u "$unit" --since "$since" -o cat --no-pager)
count() { echo "$journal" | grep -c "$1" || true; }
echo "  logged: out of service $(count 'out of service until it is opened again'), back $(count 'open again and back in service'), previous I/O $(count 'Previous I/O'), no space $(count 'No space left')"
[ "$(count 'open again and back in service')" -ge 1 ] || [ "$(count 'out of service until it is opened again')" = 0 ] ||
  { echo "  FAIL: out of service and never back"; fail=1; }
curl -s "http://$admin/metrics" | grep -E '^cachedaddy_meta' | sed 's/^/  metric /' || true
last_pid=$(pid)
echo "  process: $first_pid then $last_pid"
[ "$first_pid" = "$last_pid" ] || { echo "  FAIL: the process changed (a restart)"; fail=1; }
cp "$work/answers.txt" "$work/readyz.txt" "$HOME/" 2>/dev/null || true
for f in load.py answers.txt readyz.txt; do rm -f -- "$work/$f"; done
rmdir -- "$work"
if [ "$fail" = 0 ]; then echo "PASS"; else echo "FAIL"; fi
exit "$fail"
EOF
    ;;
  stop)
    on_server "$UNIT" <<'EOF' | tee -a "$out"
set -eu
unit=$1
sudo systemctl stop "$unit" "$unit-upstream" 2>/dev/null || true
sudo systemctl reset-failed "$unit" "$unit-upstream" 2>/dev/null || true
if mountpoint -q "/var/lib/$unit/disk"; then sudo umount "/var/lib/$unit/disk"; fi
sudo rm -f -- "/var/lib/$unit/disk.img"
EOF
    uninstall_unit "$UNIT" | tee -a "$out"
    ;;
  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
