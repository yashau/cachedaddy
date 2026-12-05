#!/usr/bin/env bash
# Actions cache uploads under load and eviction: about thirty concurrent saves of 200 MiB and
# 1.5 GiB entries in 64 MiB blocks, each restored at once, against a cache whose size per
# repository is small enough that eviction runs all through the run. Checks that no upload is
# lost to eviction (no 404, nothing in cachedaddy.actions.uploads_gone, no "upload is gone"
# warning), that every save is restored whole, and that eviction did run. A save refused at the
# uploads' cap (uploads_share) is no failure, as for the toolkit: it is counted, with the
# refusals the server logged and counted. Every 10 s it samples the store: what entries and
# uploads refer to must stay within max_size plus one save per worker (eviction runs within a
# second of a commit), and the disk's room above free_space_low (LOAD_UPLOADS_FREE_LOW per cent,
# the server's default 10); the size on disk, orphans in their grace included, is reported beside
# them. It also reports what the saves sent per server CPU-second.
#   setup   a throwaway test issuer (actions-uploads/mint.py: an RSA key, its key set and one job
#           token a repository, in LOAD_STATE, never in the run directory: repositories 1 to 6
#           for the small workers, one each from 7 for the big ones); on the server a unit
#           (E2E_UNIT, default cachedaddy-actions-load) running E2E_BINARY with one `actions`
#           cache at LOAD_UPLOADS_HOST on plain HTTP LOAD_UPLOADS_PORT, a fresh signing key, the
#           issuer's key set and data in /var/lib/<unit>, and a unit <unit>-du sampling the
#           store (its size on disk, the disk's room and size, the evictor's gauges); on the
#           client: client.py, drive.py and the tokens in ~/<unit>
#   run     the load on the client (drive.py): LOAD_UPLOADS_SMALL + LOAD_UPLOADS_BIG workers for
#           LOAD_UPLOADS_SECONDS, under `flock LOAD_CLIENT_LOCK` when set (lib.sh)
#   check   fetches the jobs, the server's metrics, the store's samples, its CPU time and this unit's journal
#           into the run directory and judges them; nonzero when it fails
#   stop    stops both units and removes their configuration, data, the client's directory and
#           LOAD_STATE
# Usage: actions-uploads.sh setup run check stop
#
# Needs sudo on the server, mise on the client and here (lib.sh: the driver, the issuer, the
# verdict), and openssl here. Variables: lib.sh's
# (E2E_SERVER, E2E_CLIENT, E2E_SERVER_ADDR, the run directory), E2E_BINARY (the cachedaddy binary
# on the server, relative to the SSH user's home), E2E_UNIT, LOAD_STATE and the LOAD_UPLOADS_*
# below. The run directory (lib.sh) gets meta.json, config.toml, checks.txt, results.txt, the
# jobs (jobs-<label>.csv: label, worker, step, key, start, end, seconds, exit code, last output
# line; exit code 6 is a refused save), metrics.txt, samples.txt (every 10 s: bytes on disk,
# room, disk size, bytes entries and uploads refer to, orphans' bytes), cpu-ns.txt,
# journal.jsonl and results.jsonl: one object per check {"label", "saves", "restores", "failed",
# "saves_refused", "refused_counted", "refused_logged", "store_peak_bytes", "referred_peak_bytes",
# "referred_bound_bytes", "orphans_peak_bytes", "least_room_bytes", "free_low_bytes",
# "max_size_bytes", "saved_mb", "cpu_s", "not_found",
# "uploads_gone", "gone_warnings", "evictions", "evictions_by_reason", "other_warnings",
# "steps": {<step>: {"n", "median_s", "max_s"}}}.
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_UNIT:-cachedaddy-actions-load}
LOAD_UPLOADS_ADMIN=${LOAD_UPLOADS_ADMIN:-127.0.0.1:18198}
export E2E_ADMIN=$LOAD_UPLOADS_ADMIN
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy}
HOST=${LOAD_UPLOADS_HOST:-actions.load.example.org}
PORT=${LOAD_UPLOADS_PORT:-18197}
ALLOW=${LOAD_UPLOADS_ALLOW:-'"10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8"'}
PER_REPOSITORY=${LOAD_UPLOADS_PER_REPOSITORY:-2GiB}
MAX_SIZE=${LOAD_UPLOADS_MAX_SIZE:-20GiB}
SHARE=${LOAD_UPLOADS_SHARE:-50}
FREE_LOW=${LOAD_UPLOADS_FREE_LOW:-10}
SMALL=${LOAD_UPLOADS_SMALL:-26}
BIG=${LOAD_UPLOADS_BIG:-4}
SMALL_MIB=${LOAD_UPLOADS_SMALL_MIB:-200}
BIG_MIB=${LOAD_UPLOADS_BIG_MIB:-1536}
DURATION=${LOAD_UPLOADS_SECONDS:-720}
LABEL=${LOAD_UPLOADS_LABEL:-run}
STATE=${LOAD_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/cachedaddy-load/$E2E_UNIT}
CLIENT_DIR=$E2E_UNIT

setup() {
  install -d -m 0700 "$STATE"
  # Repositories 1 to 6 for the small workers, one each from 7 for the big ones.
  local_task load:actions-uploads-mint "$STATE" $((6 + BIG)) 4
  on_server "$PORT" <<<'if ss -ltn | grep -q ":$1 "; then echo "port $1 is taken" >&2; exit 1; fi'
  on_server "$E2E_UNIT" "$BINARY" "$PORT" "$LOAD_UPLOADS_ADMIN" "$HOST" "$PER_REPOSITORY" "$MAX_SIZE" \
    "$ALLOW" "$(base64 -w0 "$STATE/jwks.json")" "$SHARE" <<'EOF'
set -eu
unit=$1 binary=$HOME/$2 port=$3 admin=$4 host=$5 per_repository=$6 max_size=$7 allow=$8 jwks=$9
share=${10}
me=$(id -un)
sudo install -d -m 0750 -o "$me" -g "$me" "/etc/$unit" "/var/lib/$unit"
echo "$jwks" | base64 -d >"/etc/$unit/jwks.json"
openssl rand -base64 48 >"/etc/$unit/signing-key"
chmod 0600 "/etc/$unit/signing-key"
cat >"/etc/$unit/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "[::]:$port"
allow = [$allow]

[[cache]]
name = "actions"
type = "actions"
hosts = ["$host"]
max_request_body = "16MiB"
signing_key_file = "/etc/$unit/signing-key"
idle = "30d"
max_size_per_repository = "$per_repository"
max_size = "$max_size"
uploads_share = $share

[cache.job_token]
type = "github"
issuer = "https://load-issuer.example.org"
jwks_file = "/etc/$unit/jwks.json"

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$me" "$binary" serve --config "/etc/$unit/config.toml"
# Every 10 s, for the check: the store's size on disk, the disk's room and size, and the
# evictor's gauges, the bytes the cache's entries and uploads refer to and the orphans' bytes.
cat >"/var/lib/$unit/sample.sh" <<'SH'
blobs=$1 admin=$2
while sleep 10; do
  m=$(curl -fsS "http://$admin/metrics" 2>/dev/null) || m=
  used=$(printf '%s\n' "$m" | awk '/^cachedaddy_storage_used_bytes\{cache="actions"/ { print $NF }')
  orphans=$(printf '%s\n' "$m" | awk '/^cachedaddy_orphans_pending_bytes/ { print $NF }')
  echo "$(du -sb "$blobs" | cut -f1) $(df -B1 --output=avail,size "$blobs" | tail -1) ${used:-0} ${orphans:-0}"
done
SH
sudo systemd-run --quiet --unit="$unit-du" -p User="$me" \
  sh -c "sh /var/lib/$unit/sample.sh /var/lib/$unit/blobs $admin >>/var/lib/$unit/samples.log"
for _ in $(seq 50); do curl -fsS "http://$admin/metrics" >/dev/null 2>&1 && exit 0; sleep 0.2; done
sudo journalctl -u "$unit" --no-pager | tail -20
exit 1
EOF
  on_server "$E2E_UNIT" <<<'cat "/etc/$1/config.toml"' >"$LOAD_RUN/config.toml"
  on_client "$CLIENT_DIR" <<<'mkdir -p -m 0700 "$HOME/$1"'
  # The driver runs from the repository's copy on the client (lib.sh), in this directory.
  scp -q -o BatchMode=yes "$STATE/tokens.json" "$E2E_CLIENT:$CLIENT_DIR/"
  sync_repo "$E2E_CLIENT"
  log "setup: $E2E_UNIT on :$PORT ($HOST), $PER_REPOSITORY per repository, $MAX_SIZE in all"
}

run() {
  sync_repo "$E2E_CLIENT"
  on_client "$CLIENT_DIR" "$E2E_SERVER_ADDR:$PORT" "$HOST" "$LOAD_CLIENT_LOCK" "$SMALL" "$BIG" \
    "$DURATION" "$LABEL" "$SMALL_MIB" "$BIG_MIB" <<'EOF'
set -eu
dir=$1 addr=$2 host=$3 lock_file=$4 small=$5 big=$6 seconds=$7 label=$8 small_mib=$9 big_mib=${10}
cd "$HOME/$dir"
lock=()
if [ -n "$lock_file" ]; then lock=(flock "$lock_file"); fi
LOAD_ADDR=$addr LOAD_HOST=$host SMALL_MIB=$small_mib BIG_MIB=$big_mib \
  "${lock[@]}" mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q load:actions-uploads-drive -- "$small" "$big" "$seconds" "$label"
EOF
}

check_() {
  scp -q -o BatchMode=yes "$E2E_CLIENT:$CLIENT_DIR/jobs-$LABEL.csv" "$LOAD_RUN/"
  on_server "$LOAD_UPLOADS_ADMIN" <<<'curl -fsS "http://$1/metrics"' >"$LOAD_RUN/metrics.txt"
  on_server "$E2E_UNIT" <<<'cat "/var/lib/$1/samples.log"' >"$LOAD_RUN/samples.txt"
  on_server "$E2E_UNIT" <<<'systemctl show -p CPUUsageNSec --value "$1"' >"$LOAD_RUN/cpu-ns.txt"
  # This run's lines only: a unit of the same name run before keeps its journal.
  on_server "$E2E_UNIT" <<<'sudo journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value "$1")" --no-pager -o cat' \
    >"$LOAD_RUN/journal.jsonl"
  local verdict rc=0
  verdict=$(local_task e2e:py -I - "$LOAD_RUN" "$LABEL" "$MAX_SIZE" "$SMALL" "$BIG" "$SMALL_MIB" "$BIG_MIB" \
    "$FREE_LOW" <<'EOF'
import collections, csv, json, sys
out, label, max_size = sys.argv[1], sys.argv[2], sys.argv[3]
small, big, small_mib, big_mib, free_low = (int(a) for a in sys.argv[4:9])
rows = list(csv.reader(open("%s/jobs-%s.csv" % (out, label))))
by = collections.Counter((r[2], r[7]) for r in rows)
print("steps (step, exit code):", dict(sorted(by.items())))
failed = [r for r in rows if r[7] not in ("0", "6")]
refused_saves = sum(1 for r in rows if r[2].endswith("-save") and r[7] == "6")
for r in failed[:20]:
    print("  FAILED", r[2], r[3], "rc", r[7], r[8])
saves = sum(1 for r in rows if r[2].endswith("-save") and r[7] == "0")
restores = sum(1 for r in rows if r[2].endswith("-restore") and r[7] == "0")
secs = collections.defaultdict(list)
for r in rows:
    if r[7] == "0":
        secs[r[2]].append(float(r[6]))
steps = {}
for step, s in sorted(secs.items()):
    s.sort()
    steps[step] = {"n": len(s), "median_s": s[len(s) // 2], "max_s": s[-1]}
    print("  %-14s n=%4d median %6.1f s  max %6.1f s" % (step, len(s), s[len(s) // 2], s[-1]))
metrics = open("%s/metrics.txt" % out).read().splitlines()
def total(name, needle=""):
    return sum(float(l.rsplit(" ", 1)[1]) for l in metrics if l.startswith(name) and needle in l)
gone = total("cachedaddy_actions_uploads_gone_total")
refused = total("cachedaddy_actions_reservations_refused_total")
evicted = total("cachedaddy_evictions_total", 'cache="actions"')
by_reason = collections.Counter()
for l in metrics:
    if l.startswith("cachedaddy_evictions_total") and 'cache="actions"' in l:
        by_reason[l.split('reason="')[1].split('"')[0]] += float(l.rsplit(" ", 1)[1])
not_found = warned = refusal_lines = errors = 0
for line in open("%s/journal.jsonl" % out):
    try:
        o = json.loads(line)
    except ValueError:
        continue
    f = o.get("fields", {})
    if f.get("message") == "request" and f.get("status") == 404:
        not_found += 1
    if "upload is gone" in f.get("message", ""):
        warned += 1
    if "reservation is refused" in f.get("message", ""):
        refusal_lines += 1
        continue
    if o.get("level") in ("ERROR",) or (o.get("level") == "WARN" and "upload is gone" not in f.get("message", "")):
        errors += 1
        print("  log:", o.get("level"), f.get("message"))
units = {"KiB": 1 << 10, "MiB": 1 << 20, "GiB": 1 << 30, "TiB": 1 << 40}
limit = int(max_size[:-3]) * units[max_size[-3:]] if max_size[-3:] in units else int(max_size)
print("saves %d, restores %d, failed steps %d, saves refused %d (server: counted %d, logged %d)"
      % (saves, restores, len(failed), refused_saves, refused, refusal_lines))
# The store: what entries and uploads refer to is held to max_size by eviction, which runs within
# a second of each commit; past it by at most one save per worker landing before that pass. The
# disk also holds orphans for their grace while it has room (the docs, *Sizing the disk*), so
# its size on disk is reported, not judged; its room is judged instead: writes reserve theirs, so
# it stays above free_space_low.
gib = 1 << 30
samples = [[int(float(v)) for v in l.split()] for l in open("%s/samples.txt" % out) if len(l.split()) == 5]
peak = max((s[0] for s in samples), default=0)
referred = max((s[3] for s in samples), default=0)
orphans = max((s[4] for s in samples), default=0)
room = min((s[1] for s in samples), default=0)
disk = max((s[2] for s in samples), default=0)
bound = limit + (small * small_mib + big * big_mib) * (1 << 20)
margin = disk * free_low // 100
print("store peak %.1f GiB on disk: entries and uploads %.1f GiB against max_size %.1f GiB (bound %.1f GiB), orphans %.1f GiB"
      % (peak / gib, referred / gib, limit / gib, bound / gib, orphans / gib))
print("least room %.1f GiB of %.1f GiB against free_space_low %.1f GiB (%d%%), %d samples"
      % (room / gib, disk / gib, margin / gib, free_low, len(samples)))
# The write path's cost: what the saves that went through sent, per second and per server CPU-second.
mib = {"small": small_mib, "big": big_mib}
saved = sum(mib[r[2].split("-")[0]] for r in rows if r[2].endswith("-save") and r[7] == "0") * 1.048576
span = (max(float(r[5]) for r in rows) - min(float(r[4]) for r in rows)) if rows else 0
cpu = int(open("%s/cpu-ns.txt" % out).read().strip() or "0") / 1e9
print("saved %.0f MB in %.0f s: %.0f MB/s, server CPU %.0f s, %.0f MB per CPU-second"
      % (saved, span, saved / span if span else 0, cpu, saved / cpu if cpu else 0))
print("404s %d, uploads gone %d (warned %d), evictions %d %s, other warnings and errors %d"
      % (not_found, gone, warned, evicted, dict(by_reason), errors))
ok = not failed and saves == restores and saves > 0 and not_found == 0 and gone == 0 and warned == 0 and evicted > 0
ok = ok and refused == refused_saves == refusal_lines
ok = ok and bool(samples) and referred <= bound and room >= margin
with open("%s/results.jsonl" % out, "a") as f:
    f.write(json.dumps({"label": label, "saves": saves, "restores": restores, "failed": len(failed),
                        "saves_refused": refused_saves, "refused_counted": refused,
                        "refused_logged": refusal_lines, "store_peak_bytes": peak,
                        "referred_peak_bytes": referred, "referred_bound_bytes": bound,
                        "orphans_peak_bytes": orphans, "least_room_bytes": room,
                        "free_low_bytes": margin, "saved_mb": saved, "cpu_s": cpu,
                        "max_size_bytes": limit, "not_found": not_found, "uploads_gone": gone, "gone_warnings": warned,
                        "evictions": evicted, "evictions_by_reason": dict(by_reason),
                        "other_warnings": errors, "steps": steps}) + "\n")
print("PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
EOF
  ) || rc=$?
  log "$verdict"
  check "$rc" "actions-uploads $LABEL: every save restored, none lost to eviction, eviction ran, entries within max_size, room above free_space_low"
  return "$rc"
}

stop() {
  on_server "$E2E_UNIT-du" <<<'sudo systemctl stop "$1" 2>/dev/null; sudo systemctl reset-failed "$1" 2>/dev/null; true'
  uninstall_unit "$E2E_UNIT"
  on_client "$CLIENT_DIR" <<<'if [ -d "$HOME/$1" ]; then rm -r --one-file-system -- "$HOME/$1"; fi'
  for f in issuer.key jwks.json tokens.json; do rm -f -- "$STATE/$f"; done
  rmdir "$STATE" 2>/dev/null || true
  log "stop: unit removed, client cleaned, test issuer deleted"
}

[ -f "$LOAD_RUN/meta.json" ] || record_run "$@"
for step in "$@"; do
  log "== actions-uploads $step"
  case $step in
    setup | run | stop) "$step" ;;
    check) check_ ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
