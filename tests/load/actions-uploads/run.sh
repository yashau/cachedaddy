#!/usr/bin/env bash
# Actions cache uploads under load and eviction: about thirty concurrent saves of 200 MiB and
# 1.5 GiB entries in 64 MiB blocks, each restored at once, against a cache whose size per
# repository is small enough that eviction runs all through the run. Checks that no upload is
# lost to eviction (no 404, nothing in cachedaddy.actions.uploads_gone, no "upload is gone"
# warning), that every save is restored whole, and that eviction did run. A save refused at the
# uploads' cap (uploads_share) is no failure, as for the toolkit: it is counted, with the
# refusals the server logged and counted, and the store's largest size (sampled every 10 s)
# against max_size.
#   setup   on the server: a unit LOAD_UNIT running LOAD_BINARY (already there, a release
#           build) with one `actions` cache at LOAD_HOST on plain HTTP LOAD_PORT, a fresh signing
#           key, a throwaway test issuer's key set (mint.py, here in LOAD_OUT) and data in
#           /var/lib/LOAD_UNIT; on the client: client.py, drive.py and the tokens in ~/LOAD_UNIT.
#   run     the load on the client (drive.py), LOAD_SMALL + LOAD_BIG workers for LOAD_SECONDS,
#           under `flock LOAD_CLIENT_LOCK` when set (a shared client).
#   check   fetches the results to LOAD_OUT and prints the verdict; nonzero when it fails.
#   stop    stops the unit and removes its configuration, data and the client's directory.
# Needs sudo on the server, python3 on the client, openssl here. Usage: run.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the remote host.
# shellcheck disable=SC2016
set -euo pipefail

: "${LOAD_SERVER:?set LOAD_SERVER to the SSH target of the server, e.g. admin@server.example.test}"
: "${LOAD_CLIENT:?set LOAD_CLIENT to the SSH target of the client, e.g. admin@client.example.test}"
: "${LOAD_BINARY:?set LOAD_BINARY to the release binary on the server, e.g. /home/admin/cachedaddy}"
LOAD_SERVER_ADDR=${LOAD_SERVER_ADDR:-${LOAD_SERVER#*@}} # the address the client reaches it at
LOAD_HOST=${LOAD_HOST:-actions.load.example.org}
LOAD_PORT=${LOAD_PORT:-18197}
LOAD_ADMIN=${LOAD_ADMIN:-127.0.0.1:18198}
LOAD_UNIT=${LOAD_UNIT:-cachedaddy-actions-load}
LOAD_ALLOW=${LOAD_ALLOW:-'"10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8"'}
LOAD_PER_REPOSITORY=${LOAD_PER_REPOSITORY:-2GiB}
LOAD_MAX_SIZE=${LOAD_MAX_SIZE:-20GiB}
LOAD_UPLOADS_SHARE=${LOAD_UPLOADS_SHARE:-50}
LOAD_SMALL=${LOAD_SMALL:-26}
LOAD_BIG=${LOAD_BIG:-4}
LOAD_SECONDS=${LOAD_SECONDS:-720}
LOAD_LABEL=${LOAD_LABEL:-run}
LOAD_CLIENT_LOCK=${LOAD_CLIENT_LOCK:-}
LOAD_OUT=${LOAD_OUT:-./load-out}
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$LOAD_OUT"

ssh_to() { ssh -o BatchMode=yes "$@"; }

for step in "$@"; do
  echo "== $step"
  case $step in
  setup)
    # Repositories 1 to 6 for the small workers, one each from 7 for the big ones.
    python3 "$HERE/mint.py" "$LOAD_OUT" $((6 + LOAD_BIG)) 4
    ssh_to "$LOAD_SERVER" "ss -ltn | grep -q ':$LOAD_PORT ' && { echo 'port $LOAD_PORT is taken' >&2; exit 1; } || true"
    # ssh joins its arguments into one command line: each is quoted for the remote shell.
    args=$(printf '%q ' "$LOAD_UNIT" "$LOAD_BINARY" "$LOAD_PORT" "$LOAD_ADMIN" "$LOAD_HOST" \
      "$LOAD_PER_REPOSITORY" "$LOAD_MAX_SIZE" "$LOAD_ALLOW" "$(base64 -w0 "$LOAD_OUT/jwks.json")" \
      "$LOAD_UPLOADS_SHARE")
    ssh_to "$LOAD_SERVER" "bash -s -- $args" <<'EOF'
set -eu
unit=$1 binary=$2 port=$3 admin=$4 host=$5 per_repository=$6 max_size=$7 allow=$8 jwks=$9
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
# The store's size every 10 s, for the check's peak.
sudo systemd-run --quiet --unit="$unit-du" -p User="$me" sh -c \
  "while sleep 10; do du -sb /var/lib/$unit/blobs >>/var/lib/$unit/du.log; done"
for _ in $(seq 50); do curl -fsS "http://$admin/metrics" >/dev/null 2>&1 && exit 0; sleep 0.2; done
sudo journalctl -u "$unit" --no-pager | tail -20
exit 1
EOF
    ssh_to "$LOAD_CLIENT" "mkdir -p -m 0700 '$LOAD_UNIT'"
    scp -q -o BatchMode=yes "$HERE/client.py" "$HERE/drive.py" "$LOAD_OUT/tokens.json" "$LOAD_CLIENT:$LOAD_UNIT/"
    ;;
  run)
    lock=()
    [ -n "$LOAD_CLIENT_LOCK" ] && lock=(flock "$LOAD_CLIENT_LOCK")
    ssh_to "$LOAD_CLIENT" "cd '$LOAD_UNIT' && LOAD_ADDR='$LOAD_SERVER_ADDR:$LOAD_PORT' LOAD_HOST='$LOAD_HOST' \
      ${lock[*]} python3 drive.py $LOAD_SMALL $LOAD_BIG $LOAD_SECONDS '$LOAD_LABEL'"
    ;;
  check)
    scp -q -o BatchMode=yes "$LOAD_CLIENT:$LOAD_UNIT/jobs-$LOAD_LABEL.csv" "$LOAD_OUT/"
    ssh_to "$LOAD_SERVER" "curl -fsS 'http://$LOAD_ADMIN/metrics'" >"$LOAD_OUT/metrics.txt"
    # This run's lines only: a unit of the same name run before keeps its journal.
    ssh_to "$LOAD_SERVER" "cut -f1 '/var/lib/$LOAD_UNIT/du.log' | sort -n | tail -1" >"$LOAD_OUT/du-peak.txt"
    ssh_to "$LOAD_SERVER" "sudo journalctl _SYSTEMD_INVOCATION_ID=\$(systemctl show -p InvocationID --value '$LOAD_UNIT') --no-pager -o cat" >"$LOAD_OUT/journal.jsonl"
    python3 - "$LOAD_OUT" "$LOAD_LABEL" "$LOAD_MAX_SIZE" <<'EOF'
import collections, csv, json, sys
out, label, max_size = sys.argv[1], sys.argv[2], sys.argv[3]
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
for step, s in sorted(secs.items()):
    s.sort()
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
peak = int((open("%s/du-peak.txt" % out).read().strip() or "0"))
print("saves %d, restores %d, failed steps %d, saves refused %d (server: counted %d, logged %d)"
      % (saves, restores, len(failed), refused_saves, refused, refusal_lines))
print("store peak %.1f GiB against max_size %.1f GiB (%.0f%%)" % (peak / (1 << 30), limit / (1 << 30), 100 * peak / limit))
print("404s %d, uploads gone %d (warned %d), evictions %d %s, other warnings and errors %d"
      % (not_found, gone, warned, evicted, dict(by_reason), errors))
ok = not failed and saves == restores and saves > 0 and not_found == 0 and gone == 0 and warned == 0 and evicted > 0
ok = ok and refused == refused_saves == refusal_lines
print("PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
EOF
    ;;
  stop)
    ssh_to "$LOAD_SERVER" "sudo systemctl stop '$LOAD_UNIT' 2>/dev/null; sudo systemctl reset-failed '$LOAD_UNIT' 2>/dev/null; \
      sudo systemctl stop '$LOAD_UNIT-du' 2>/dev/null; sudo systemctl reset-failed '$LOAD_UNIT-du' 2>/dev/null; \
      sudo rm -r '/etc/$LOAD_UNIT' '/var/lib/$LOAD_UNIT'" || true
    ssh_to "$LOAD_CLIENT" "rm -r '$LOAD_UNIT'" || true
    ;;
  *)
    echo "unknown step $step" >&2
    exit 2
    ;;
  esac
done
