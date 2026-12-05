#!/usr/bin/env bash
# Disk churn on a small filesystem, with another process eating its space: cachedaddy must never
# fill the filesystem it stores on, and every client must still get a whole, right body.
#
# The server stores on a filesystem of its own, LOAD_CHURN_DISK big (an ext4 image, loop-mounted
# at /var/lib/<unit>, so the test needs no spare disk). One generic cache, immutable, in front of
# an origin on the client (disk-churn/origin.py) that makes each file on the fly; the cache's
# max_size is small, so eviction runs all through and orphans pile up behind it. LOAD_CHURN_WORKERS
# workers (disk-churn/drive.py) fetch LOAD_CHURN_MIB MiB files for LOAD_CHURN_SECONDS, most of them
# new (cold misses), LOAD_CHURN_HITS of them again (hits), LOAD_CHURN_CHUNKED of them sent chunked
# by the origin (a body of unknown length, which cannot reserve its room ahead), and compare every
# body byte for byte with what the origin made. From LOAD_CHURN_EAT_AFTER seconds into the run, for
# LOAD_CHURN_EAT_HOLD seconds, an eater (another process, not cachedaddy) grows a file on the same
# filesystem whenever it has more than LOAD_CHURN_EAT_LEAVE free, taking every byte cachedaddy
# frees; then it deletes its file.
#
#   setup   the origin on the client (unit <unit>-origin on LOAD_CHURN_ORIGIN_PORT); on the server
#           the filesystem, the unit (E2E_UNIT, default cachedaddy-churn) running E2E_BINARY on
#           plain HTTP LOAD_CHURN_PORT, and a sampler (<unit>-sample) writing the filesystem's room
#           every half second and the evictor's gauges every five
#   run     the eater (<unit>-eater) on the server and the workers on the client
#   check   fetches the requests, samples, metrics and this unit's journal into the run directory
#           and judges them; nonzero when it fails
#   stop    stops every unit, unmounts and deletes the filesystem, cleans the client
# Usage: disk-churn.sh setup run check stop
#
# Checks: every request answered 200 with the whole, right body; the filesystem never full (its
# least room above zero, no write that found it full: cachedaddy.disk_full and the journal); the
# cache stored again after the eater let go (misses stored in the last phase). Reported: the least
# room in each phase (before, during and after the eater) against free_space_low, the requests by
# result per phase, eviction, the store's peak.
#
# The run directory (lib.sh) gets config.toml, requests.csv (worker, start, end, name, status,
# bytes, ok), room.txt (time, bytes free, filesystem size), gauges.txt (time, bytes entries refer
# to, orphans' bytes), eater.txt, metrics.txt, journal.jsonl, and results.jsonl: {"label",
# "requests", "right", "failed", "statuses", "least_room_bytes", "least_room_eating_bytes",
# "free_low_bytes", "disk_bytes", "disk_full", "enospc_lines", "by_phase": {<phase>: {<result>:
# n}}, "stored_after", "evictions", "orphans_peak_bytes", "referred_peak_bytes"}.
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-churn}
LOAD_CHURN_ADMIN=${LOAD_CHURN_ADMIN:-127.0.0.1:28231}
export E2E_ADMIN=$LOAD_CHURN_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
HOST=${LOAD_CHURN_HOST:-churn.load.example.org}
PORT=${LOAD_CHURN_PORT:-18232}
ORIGIN_PORT=${LOAD_CHURN_ORIGIN_PORT:-18233}
DISK=${LOAD_CHURN_DISK:-16G}
MAX_SIZE=${LOAD_CHURN_MAX_SIZE:-6GiB}
EVICTION=${LOAD_CHURN_EVICTION:-}
WORKERS=${LOAD_CHURN_WORKERS:-16}
MIB=${LOAD_CHURN_MIB:-64}
HITS=${LOAD_CHURN_HITS:-0.2}
CHUNKED=${LOAD_CHURN_CHUNKED:-0.25}
DURATION=${LOAD_CHURN_SECONDS:-480}
EAT_AFTER=${LOAD_CHURN_EAT_AFTER:-120}
EAT_HOLD=${LOAD_CHURN_EAT_HOLD:-180}
EAT_LEAVE=${LOAD_CHURN_EAT_LEAVE:-4%}
LABEL=${LOAD_CHURN_LABEL:-run}
CLIENT_DIR=$E2E_UNIT
ORIGIN_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}

setup() {
  on_client "$CLIENT_DIR" <<<'mkdir -p -m 0700 "$HOME/$1"'
  scp -q -o BatchMode=yes "$LOAD_DIR/disk-churn/content.py" "$LOAD_DIR/disk-churn/origin.py" \
    "$LOAD_DIR/disk-churn/drive.py" "$E2E_CLIENT:$CLIENT_DIR/"
  on_client "$E2E_UNIT" "$CLIENT_DIR" "$ORIGIN_PORT" <<'EOF'
set -eu
unit=$1-origin dir=$HOME/$2 port=$3
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p WorkingDirectory="$dir" python3 origin.py "$port"
for _ in $(seq 50); do curl -fs -o /dev/null "http://127.0.0.1:$port/files/probe-1.bin" && exit 0; sleep 0.2; done
echo "the origin did not answer on :$port" >&2
exit 1
EOF
  on_server "$E2E_UNIT" "$BINARY" "$PORT" "$LOAD_CHURN_ADMIN" "$HOST" "http://$ORIGIN_ADDR:$ORIGIN_PORT/files" \
    "$DISK" "$MAX_SIZE" "$(base64 -w0 <<<"$EVICTION")" <<'EOF'
set -eu
unit=$1 binary=$HOME/$2 port=$3 admin=$4 host=$5 upstream=$6 disk=$7 max_size=$8 eviction=$(echo "$9" | base64 -d)
conf=/etc/$unit data=/var/lib/$unit me=$(id -un)
if ss -ltn | grep -q ":$port "; then echo "port $port is taken" >&2; exit 1; fi
if mountpoint -q "$data"; then echo "$data is mounted already: run stop first" >&2; exit 1; fi
sudo install -d -m 0750 -o "$me" -g "$me" "$conf"
sudo install -d -m 0750 "$data"
sudo fallocate -l "$disk" "$data.img"
sudo mkfs.ext4 -q -F -m 0 "$data.img"
sudo mount -o loop "$data.img" "$data"
sudo chown "$me:$me" "$data"
cat >"$conf/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

[[listener]]
address = "[::]:$port"

[[cache]]
name = "files"
type = "http"
hosts = ["$host"]
path_prefix = "/files"
upstream = "$upstream"
paths = ["/**"]
class = "immutable"
max_size = "$max_size"

[blob]
type = "fs"
path = "$data/blobs"

[metadata]
type = "redb"
path = "$data/metadata.redb"

[eviction]
$eviction
TOML
"$binary" check-config --config "$conf/config.toml" >/dev/null
sudo systemd-run --quiet --unit="$unit" -p User="$me" -p LimitNOFILE=65536 "$binary" serve --config "$conf/config.toml"
cat >"$conf/sample.sh" <<'SH'
data=$1 admin=$2 n=0
while sleep 0.5; do
  echo "$(date +%s.%N) $(df -B1 --output=avail,size "$data" | tail -1)" >>"$data.room"
  n=$((n + 1))
  if [ $((n % 10)) -eq 0 ]; then
    m=$(curl -fsS "http://$admin/metrics" 2>/dev/null) || m=
    used=$(printf '%s\n' "$m" | awk '/^cachedaddy_storage_used_bytes\{cache="files"/ { print $NF }')
    orphans=$(printf '%s\n' "$m" | awk '/^cachedaddy_orphans_pending_bytes/ { print $NF }')
    echo "$(date +%s.%N) ${used:-0} ${orphans:-0}" >>"$data.gauges"
  fi
done
SH
sudo systemd-run --quiet --unit="$unit-sample" sh "$conf/sample.sh" "$data" "$admin"
for _ in $(seq 50); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.2; done
sudo journalctl -u "$unit" --no-pager | tail -20
exit 1
EOF
  on_server "$E2E_UNIT" <<<'cat "/etc/$1/config.toml"' >"$LOAD_RUN/config.toml"
  log "setup: $E2E_UNIT on :$PORT storing on its own $DISK filesystem, max_size $MAX_SIZE; origin $ORIGIN_ADDR:$ORIGIN_PORT"
}

run() {
  on_server "$E2E_UNIT" "$EAT_AFTER" "$EAT_HOLD" "$EAT_LEAVE" <<'EOF'
set -eu
unit=$1 after=$2 hold=$3 leave=$4 data=/var/lib/$1
cat >"/etc/$unit/eat.sh" <<'SH'
# Another process on the store's filesystem: from `after` seconds, for `hold` seconds, it grows
# its file whenever the filesystem has more than `leave` (bytes, or a percentage) free.
data=$1 after=$2 hold=$3 leave=$4 file=$1/eater.fill
sleep "$after"
size=$(df -B1 --output=size "$data" | tail -1)
case $leave in *%) leave=$((size * ${leave%\%} / 100)) ;; esac
end=$(($(date +%s) + hold)) have=0
echo "$(date +%s.%N) start leave=$leave"
while [ "$(date +%s)" -lt "$end" ]; do
  avail=$(df -B1 --output=avail "$data" | tail -1)
  grow=$((avail - leave))
  if [ "$grow" -gt 0 ]; then
    [ "$grow" -gt $((512 << 20)) ] && grow=$((512 << 20))
    if fallocate -o "$have" -l "$grow" "$file"; then have=$((have + grow)); fi
  fi
  sleep 0.2
done
echo "$(date +%s.%N) release $have"
rm -f -- "$file"
SH
sudo systemctl stop "$unit-eater" 2>/dev/null || true
sudo systemctl reset-failed "$unit-eater" 2>/dev/null || true
sudo install -m 0644 -o "$(id -un)" /dev/null "$data.eater"
sudo systemd-run --quiet --unit="$unit-eater" -p User="$(id -un)" \
  sh -c "sh /etc/$unit/eat.sh $data $after $hold $leave >>$data.eater 2>&1"
EOF
  on_client "$CLIENT_DIR" "$E2E_SERVER_ADDR:$PORT" "$HOST" "$LOAD_CLIENT_LOCK" "$WORKERS" "$DURATION" \
    "$MIB" "$HITS" "$CHUNKED" "$LABEL-$(date +%s)" <<'EOF'
set -eu
dir=$1 addr=$2 host=$3 lock_file=$4 workers=$5 seconds=$6 mib=$7 hits=$8 chunked=$9 run=${10}
cd "$HOME/$dir"
lock=()
if [ -n "$lock_file" ]; then lock=(flock "$lock_file"); fi
CHURN_ADDR=$addr CHURN_HOST=$host CHURN_RUN=$run \
  "${lock[@]}" python3 drive.py "$workers" "$seconds" "$mib" "$hits" "$chunked" requests.csv
EOF
}

check_() {
  scp -q -o BatchMode=yes "$E2E_CLIENT:$CLIENT_DIR/requests.csv" "$LOAD_RUN/"
  on_server "$E2E_UNIT" <<<'cat "/var/lib/$1.room"' >"$LOAD_RUN/room.txt"
  on_server "$E2E_UNIT" <<<'cat "/var/lib/$1.gauges"' >"$LOAD_RUN/gauges.txt"
  on_server "$E2E_UNIT" <<<'cat "/var/lib/$1.eater"' >"$LOAD_RUN/eater.txt"
  on_server "$LOAD_CHURN_ADMIN" <<<'curl -fsS "http://$1/metrics"' >"$LOAD_RUN/metrics.txt"
  on_server "$E2E_UNIT" <<<'sudo journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value "$1")" --no-pager -o cat' \
    >"$LOAD_RUN/journal.jsonl"
  local verdict rc=0
  verdict=$(python3 -I - "$LOAD_RUN" "$LABEL" "$EVICTION" <<'EOF'
import collections, csv, datetime, json, re, sys
out, label, eviction = sys.argv[1], sys.argv[2], sys.argv[3]
gib = 1 << 30
rows = list(csv.reader(open("%s/requests.csv" % out)))
right = sum(1 for r in rows if r[6] == "1")
statuses = collections.Counter(r[4] for r in rows)
failed = [r for r in rows if r[6] != "1"]
for r in failed[:10]:
    print("  FAILED", r[3], r[4], r[5])
room = [l.split() for l in open("%s/room.txt" % out) if len(l.split()) == 3]
room = [(float(t), int(a), int(s)) for t, a, s in room]
disk = max((s for _, _, s in room), default=0)
eater = open("%s/eater.txt" % out).read().split("\n")
start = next((float(l.split()[0]) for l in eater if " start " in l), None)
release = next((float(l.split()[0]) for l in eater if " release " in l), None)
def phase(t):
    if start is None or t < start:
        return "before"
    if release is None or t < release:
        return "eating"
    return "after"
least = min((a for _, a, _ in room), default=0)
least_eating = min((a for t, a, _ in room if phase(t) == "eating"), default=None)
m = re.search(r'free_space_low\s*=\s*"?(\d+)(%?)', eviction)
free_low = disk * 10 // 100
if m:
    free_low = disk * int(m.group(1)) // 100 if m.group(2) else int(m.group(1))
metrics = open("%s/metrics.txt" % out).read().splitlines()
def total(name, needle=""):
    return sum(float(l.rsplit(" ", 1)[1]) for l in metrics if l.startswith(name) and needle in l)
disk_full = total("cachedaddy_disk_full_total")
evictions = total("cachedaddy_evictions_total")
by_phase = collections.defaultdict(collections.Counter)
enospc = 0
for line in open("%s/journal.jsonl" % out):
    try:
        o = json.loads(line)
    except ValueError:
        continue
    f = o.get("fields", {})
    text = json.dumps(f)
    if "No space left" in text or "disk is full" in text:
        enospc += 1
    if f.get("message") == "request":
        t = datetime.datetime.fromisoformat(o["timestamp"].replace("Z", "+00:00")).timestamp()
        by_phase[phase(t)]["%s %s" % (f.get("result"), f.get("status"))] += 1
    elif o.get("level") in ("WARN", "ERROR"):
        by_phase["log"]["%s %s" % (o.get("level"), f.get("message"))] += 1
gauges = [l.split() for l in open("%s/gauges.txt" % out) if len(l.split()) == 3]
referred = max((int(float(g[1])) for g in gauges), default=0)
orphans = max((int(float(g[2])) for g in gauges), default=0)
stored_after = sum(n for k, n in by_phase["after"].items() if k.startswith("miss 200"))
print("requests %d, whole and right %d, statuses %s" % (len(rows), right, dict(statuses)))
print("least room %.2f GiB of %.1f GiB (while eating %s), free_space_low %.2f GiB"
      % (least / gib, disk / gib, "%.2f GiB" % (least_eating / gib) if least_eating is not None else "-", free_low / gib))
print("writes that found the disk full %d, journal lines naming a full disk %d" % (disk_full, enospc))
print("misses served uncached %d, writes abandoned at the floor %d (spool %d, blob %d), refused %d, admission closed %d times"
      % (total("cachedaddy_passed_uncached_total"), total("cachedaddy_writes_abandoned_total"),
         total("cachedaddy_writes_abandoned_total", 'stage="spool"'),
         total("cachedaddy_writes_abandoned_total", 'stage="blob"'),
         total("cachedaddy_writes_refused_total"), total("cachedaddy_admission_closed_total")))
for p in ("before", "eating", "after", "log"):
    print("  %-6s %s" % (p, dict(by_phase[p].most_common(12))))
print("evictions %d, entries' peak %.2f GiB, orphans' peak %.2f GiB" % (evictions, referred / gib, orphans / gib))
ok = rows and right == len(rows) and least > 0 and disk_full == 0 and enospc == 0 and stored_after > 0
with open("%s/results.jsonl" % out, "a") as f:
    f.write(json.dumps({"label": label, "requests": len(rows), "right": right, "failed": len(failed),
                        "statuses": dict(statuses), "least_room_bytes": least,
                        "least_room_eating_bytes": least_eating, "free_low_bytes": free_low,
                        "disk_bytes": disk, "disk_full": disk_full, "enospc_lines": enospc,
                        "by_phase": {k: dict(v) for k, v in by_phase.items()},
                        "stored_after": stored_after, "evictions": evictions,
                        "orphans_peak_bytes": orphans, "referred_peak_bytes": referred}) + "\n")
print("PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
EOF
  ) || rc=$?
  log "$verdict"
  check "$rc" "disk-churn $LABEL: every body whole and right, the filesystem never full, storing again after the eater let go"
  return "$rc"
}

stop() {
  on_server "$E2E_UNIT" <<'EOF'
unit=$1 data=/var/lib/$1
for u in "$unit-eater" "$unit-sample" "$unit"; do
  sudo systemctl stop "$u" 2>/dev/null; sudo systemctl reset-failed "$u" 2>/dev/null
done
if mountpoint -q "$data"; then sudo umount "$data"; fi
sudo rm -f -- "$data.img" "$data.room" "$data.gauges" "$data.eater"
sudo rmdir "$data" 2>/dev/null
if [ -d "/etc/$unit" ]; then sudo rm -r --one-file-system -- "/etc/$unit"; fi
true
EOF
  on_client "$E2E_UNIT" "$CLIENT_DIR" <<'EOF'
sudo systemctl stop "$1-origin" 2>/dev/null; sudo systemctl reset-failed "$1-origin" 2>/dev/null
if [ -d "$HOME/$2" ]; then rm -r --one-file-system -- "$HOME/$2"; fi
true
EOF
  log "stop: units stopped, filesystem unmounted and deleted, client cleaned"
}

[ -f "$LOAD_RUN/meta.json" ] || record_run "$@"
# A failed check still lets a later `stop` clean up; the script's status is the check's.
status=0
for step in "$@"; do
  log "== disk-churn $step"
  case $step in
    setup | run | stop) "$step" ;;
    check) check_ || status=$? ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
exit "$status"
