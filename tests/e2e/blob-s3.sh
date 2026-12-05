#!/usr/bin/env bash
# The S3 blob store end to end: cachedaddy on the server with a generic HTTP cache in front of an
# origin on the client, `[blob] type = "s3"` on an S3-compatible store, redb metadata.
#   origin   start a plain HTTP origin on the client serving made-up files (no internet)
#   s3       a 1 GiB file cold, then warm (best of 3), then N parallel warm downloads (default
#            32), each checked by size and SHA-256 against the origin, with upstream fetches
#            counted; on the S3 store
#   fs       the same on the filesystem store, for comparison
#   evict    on the S3 store: a budget evicting the least recently used blob and the orphan
#            sweep deleting its object, while a slow client reads another (pinned) blob to the
#            end; a stray object adopted by reconciliation and swept; an object deleted behind
#            the store's back evicted by reconciliation and fetched again
#   clean    stop the unit, delete its data, empty the key prefix, stop the origin
# Usage: blob-s3.sh origin s3 fs evict clean
#
# The S3 store is named by an environment file on the server (E2E_S3_ENV) with S3_ENDPOINT,
# S3_BUCKET, S3_REGION, AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY. The keys reach cachedaddy
# through its unit's EnvironmentFile (the store's AWS credential chain) and curl through a
# config on its standard input: never a command line, a log or the configuration file.
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

S3_ENV=${E2E_S3_ENV:-/etc/cachedaddy-test/secrets.env}
S3_PREFIX=${E2E_S3_PREFIX:-blob-s3-test/}
UNIT=${E2E_S3_UNIT:-cachedaddy-blob-s3}
PORT=${E2E_S3_PORT:-18120}
ADMIN=${E2E_S3_ADMIN:-127.0.0.1:19120}
DATA=${E2E_S3_DATA:-/var/lib/cachedaddy-blob-s3}
CONF=${E2E_S3_CONF:-/etc/cachedaddy-blob-s3}
BINARY=${E2E_S3_BINARY:-${E2E_BINARY:-cachedaddy/target/release/cachedaddy}}
CLIENT_ADDR=${E2E_CLIENT_ADDR:-${E2E_CLIENT#*@}}
ORIGIN_PORT=${E2E_ORIGIN_PORT:-18190}
ORIGIN_DIR=${E2E_ORIGIN_DIR:-e2e-blob-s3}
N=${E2E_S3_CLIENTS:-32}
HOST=origin.blob-s3.test
out=$E2E_OUT/blob-s3.txt
log() { echo "$*" | tee -a "$out"; }
# 0 if the command succeeds, else 1 (`holds`), or the other way round (`lacks`), for `check`.
holds() { if "$@"; then echo 0; else echo 1; fi; }
lacks() { if "$@"; then echo 1; else echo 0; fi; }

# A signed S3 request on the server, keys from the environment file:
# `s3 <method> <key-or-query> [<file on the server to send>]`.
s3() {
  on_server "$S3_ENV" "$1" "$2" "${3:-}" <<'EOF'
set -a; . "$1"; set +a
printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
  curl -sfS -K - -X "$2" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$S3_ENDPOINT/$S3_BUCKET/$3" ${4:+--data-binary "@$4"}
EOF
}
# The keys under the prefix, one per line, relative to it.
s3_keys() {
  s3 GET "?list-type=2&prefix=${S3_PREFIX//\//%2F}" | grep -o '<Key>[^<]*</Key>' |
    sed -e 's/<Key>//' -e 's#</Key>##' -e "s#^$S3_PREFIX##" || true
}

empty_prefix() { for key in $(s3_keys); do s3 DELETE "$S3_PREFIX$key" >/dev/null; done; }

# Writes the configuration for a blob store (`s3` or `fs`) and extra TOML, and (re)starts the
# unit on a fresh data directory unless `keep` is given.
start() { # <blob> <extra toml> [keep]
  on_server "$1" "$2" "${3:-}" "$UNIT" "$PORT" "$ADMIN" "$DATA" "$CONF" "$BINARY" "$S3_ENV" \
    "$S3_PREFIX" "$CLIENT_ADDR" "$ORIGIN_PORT" "$HOST" <<'EOF'
set -eu
blob=$1 extra=$2 keep=$3 unit=$4 port=$5 admin=$6 data=$7 conf=$8 binary=$9 env=${10}
prefix=${11} client=${12} origin=${13} host=${14}
sudo systemctl stop "$unit" 2>/dev/null || true
sudo systemctl reset-failed "$unit" 2>/dev/null || true
if [ -z "$keep" ] && [ -d "$data" ]; then sudo rm -r --one-file-system -- "$data"; fi
sudo install -d -o "$(id -un)" "$data" "$conf"
if [ "$blob" = s3 ]; then
  endpoint=$(set -a; . "$env"; echo "$S3_ENDPOINT"); bucket=$(set -a; . "$env"; echo "$S3_BUCKET")
  region=$(set -a; . "$env"; echo "$S3_REGION")
  store="type = \"s3\"
endpoint = \"$endpoint\"
region = \"$region\"
bucket = \"$bucket\"
prefix = \"$prefix\""
else
  store="type = \"fs\"
path = \"$data/blobs\""
fi
cat > "$conf/config.toml" <<TOML
[log]
format = "json"

[admin]
address = "$admin"

[spool]
path = "$data/spool"

$extra

[[listener]]
address = "0.0.0.0:$port"

[[cache]]
name = "origin"
type = "http"
hosts = ["$host"]
upstream = "http://$client:$origin"
paths = ["/**"]
class = "immutable"

[blob]
$store

[metadata]
type = "redb"
path = "$data/metadata.redb"
TOML
sudo systemd-run --quiet --unit="$unit" -p User="$(id -un)" -p EnvironmentFile="$env" \
  "$HOME/$binary" serve --config "$conf/config.toml"
for _ in $(seq 1 100); do curl -fsS "http://$admin/readyz" >/dev/null 2>&1 && exit 0; sleep 0.1; done
echo "$unit is not ready" >&2; journalctl -u "$unit" -n 30 --no-pager >&2; exit 1
EOF
}
admin_metrics() { ssh -o BatchMode=yes "$E2E_SERVER" curl -fsS "http://$ADMIN/metrics"; }
upstream_fetches() { admin_metrics | metric_sum http_client_request_duration_seconds_count; }
url() { printf 'http://%s:%s/%s\n' "$E2E_SERVER_ADDR" "$PORT" "$1"; }
origin_sha() { on_client "$ORIGIN_DIR" "$1" <<<'sha256sum "$HOME/$1/www/$2" | cut -d" " -f1'; }

# Cold, warm and N parallel warm downloads of the 1 GiB file, on the store the unit has.
throughput() { # <label>
  local label=$1 want before cold warm par
  want=$(origin_sha big.bin)
  before=$(upstream_fetches)
  cold=$(on_client "$(url big.bin)" "$HOST" "$ORIGIN_DIR" <<'EOF'
curl -sS -H "Host: $2" -o "$HOME/$3/got.bin" -w '%{speed_download} %{time_total} %{http_code}\n' "$1"
EOF
  )
  got=$(on_client "$ORIGIN_DIR" <<<'sha256sum "$HOME/$1/got.bin" | cut -d" " -f1; rm -f "$HOME/$1/got.bin"')
  check "$(holds [ "$got" = "$want" ])" "$label cold download has the origin's SHA-256"
  read -r bps secs code <<<"$cold"
  log "$label cold: $code $(awk -v b="$bps" 'BEGIN { printf "%.0f MB/s", b / 1e6 }') in $secs s"
  sleep 2 # the commit (blob put, then entry) finishes after the client has every byte
  warm=$(on_client "$(url big.bin)" "$HOST" <<'EOF'
for _ in 1 2 3; do curl -sS -H "Host: $2" -o /dev/null -w '%{speed_download} %{time_total}\n' "$1"; done | sort -n | tail -1
EOF
  )
  read -r bps secs <<<"$warm"
  log "$label warm: best of 3 $(awk -v b="$bps" 'BEGIN { printf "%.0f MB/s", b / 1e6 }') in $secs s"
  par=$(on_client "$(url big.bin)" "$HOST" "$N" <<'EOF'
start=$(date +%s.%N)
for _ in $(seq 1 "$3"); do curl -sS -H "Host: $2" -o /dev/null -w '%{size_download} %{http_code}\n' "$1" & done | sort | uniq -c
wait
echo "wall $(echo "$(date +%s.%N) - $start" | bc)"
EOF
  )
  bytes=$(awk '$3 == 200 && $2 == 1073741824 { s += $1 * $2 } END { print s + 0 }' <<<"$par")
  wall=$(awk '/^wall/ { print $2 }' <<<"$par")
  check "$(holds [ "$bytes" = $((N * 1073741824)) ])" "$label $N parallel warm downloads are all whole 200s"
  log "$label $N parallel: $(awk -v b="$bytes" -v w="$wall" 'BEGIN { printf "%.1f GB in %.2f s = %.0f MB/s", b / 1e9, w, b / w / 1e6 }')"
  local fetched
  fetched=$(( $(upstream_fetches) - before ))
  check "$(holds [ "$fetched" = 1 ])" "$label fetched upstream once in all ($fetched)"
}

for step in "$@"; do
  case "$step" in
    origin)
      sync_repo "$E2E_CLIENT"
      on_client "$ORIGIN_DIR" "$CLIENT_ADDR" "$ORIGIN_PORT" <<'EOF'
mkdir -p "$HOME/$1/www"; cd "$HOME/$1/www"
for f in big:1024 a:100 b:100 c:100; do
  [ -f "${f%%:*}.bin" ] || head -c "${f##*:}M" /dev/urandom > "${f%%:*}.bin"
done
pkill -f "http.server $3" || true
nohup mise -C "$HOME/.cache/cachedaddy-e2e/repo" run --raw -q e2e:http-server -- "$3" --bind "$2" \
  > ../origin.log 2>&1 < /dev/null &
sleep 1; curl -fsS -o /dev/null "http://$2:$3/a.bin"
EOF
      ;;
    s3) start s3 '[limits]
memory = "1GiB"'
      throughput s3
      log "s3 objects under the prefix: $(s3_keys | wc -l)" ;;
    fs) start fs '[limits]
memory = "1GiB"'
      throughput fs ;;
    evict)
      empty_prefix # what earlier steps stored would be adopted and swept meanwhile
      start s3 '[limits]
memory = "1GiB"
max_size = "250MiB"

[eviction]
interval = "1s"
orphan_grace = "3s"'
      for f in a b; do
        on_client "$(url "$f.bin")" "$HOST" <<<'curl -fsS -H "Host: $2" -o /dev/null "$1"'
      done
      sleep 2
      check "$(holds [ "$(s3_keys | wc -l)" = 2 ])" "evict: two objects stored"
      # A client reading a (100 MiB at 20 MB/s, about 5 s) while c pushes the store past its
      # budget: a is pinned while it streams, so b, the next least recently used, goes.
      on_client "$(url a.bin)" "$HOST" "$ORIGIN_DIR" <<'EOF'
nohup curl -sS -H "Host: $2" --limit-rate 20M -o "$HOME/$3/slow.bin" "$1" > /dev/null 2>&1 < /dev/null &
EOF
      sleep 0.5
      on_client "$(url c.bin)" "$HOST" <<<'curl -fsS -H "Host: $2" -o /dev/null "$1"'
      sleep 8
      got=$(on_client "$ORIGIN_DIR" <<<'while pgrep -f "$HOME/$1/slow.bin" >/dev/null; do sleep 0.5; done; sha256sum "$HOME/$1/slow.bin" | cut -d" " -f1; rm -f "$HOME/$1/slow.bin"')
      check "$(holds [ "$got" = "$(origin_sha a.bin)" ])" "evict: the client reading during the eviction got the whole object"
      m=$(admin_metrics)
      log "evict: evictions $(metric_sum cachedaddy_evictions_total 'reason="budget"' <<<"$m"), orphans deleted $(metric_sum cachedaddy_orphans_deleted_total <<<"$m")"
      keys=$(s3_keys)
      b=$(origin_sha b.bin)
      check "$(lacks grep -q "$b" <<<"$keys")" "evict: the sweep deleted the evicted blob's object"
      check "$(holds [ "$(wc -l <<<"$keys")" = 2 ])" "evict: two objects left (the read one and the new one)"

      # A stray object (a put whose entry never landed) is adopted at startup and swept.
      stray=$(on_server <<<'f=$(mktemp); head -c 4096 /dev/urandom > "$f"; echo "$f $(sha256sum "$f" | cut -d" " -f1)"')
      read -r file hex <<<"$stray"
      s3 PUT "${S3_PREFIX}sha256/${hex:0:2}/${hex:2:2}/$hex" "$file" >/dev/null
      on_server "$file" <<<'rm -f "$1"'
      # And an object deleted behind the store's back: c's.
      c=$(origin_sha c.bin)
      s3 DELETE "${S3_PREFIX}sha256/${c:0:2}/${c:2:2}/$c" >/dev/null
      start s3 '[limits]
memory = "1GiB"
max_size = "250MiB"

[eviction]
interval = "1s"
orphan_grace = "3s"' keep
      sleep 8
      m=$(admin_metrics)
      log "evict: reconciled stray $(metric_sum cachedaddy_reconciled_total 'result="stray-blob"' <<<"$m"), missing $(metric_sum cachedaddy_reconciled_total 'result="missing-blob"' <<<"$m"), orphans deleted $(metric_sum cachedaddy_orphans_deleted_total <<<"$m")"
      check "$(lacks grep -q "$hex" <<<"$(s3_keys)")" "evict: the stray object was adopted and swept"
      before=$(upstream_fetches)
      on_client "$(url c.bin)" "$HOST" <<<'curl -fsS -H "Host: $2" -o /dev/null "$1"'
      check "$(holds [ $(( $(upstream_fetches) - before )) = 1 ])" "evict: the entry whose object was gone is fetched again"
      ;;
    clean)
      on_server "$UNIT" "$DATA" "$CONF" <<'EOF'
sudo systemctl stop "$1" 2>/dev/null || true
sudo systemctl reset-failed "$1" 2>/dev/null || true
for dir in "$2" "$3"; do [ -d "$dir" ] && sudo rm -r --one-file-system -- "$dir"; done
EOF
      empty_prefix
      check "$(holds [ -z "$(s3_keys)" ])" "clean: the key prefix is empty"
      on_client "$ORIGIN_DIR" "$ORIGIN_PORT" <<'EOF'
pkill -f "http.server $2" || true
rm -f "$HOME/$1"/www/*.bin "$HOME/$1/origin.log"; rmdir "$HOME/$1/www" "$HOME/$1" 2>/dev/null || true
EOF
      ;;
    *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
