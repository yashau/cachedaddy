#!/usr/bin/env bash
# The CPU a cold fill costs on the S3 store (AGENTS.md, *Performance*, target 3: hash once while
# streaming): cachedaddy with a generic cache in front of a local origin and `[blob] type = "s3"`
# on a local RustFS, all on this one host, which must be a disposable test or build machine (it
# starts servers). Each of S3FILL_FILES files of S3FILL_MB MiB is fetched cold once; the result is
# cachedaddy's CPU seconds (user and system, from /proc) per GB, from the request until the blob
# is in the bucket. With S3FILL_PROFILE=1 the fills run under `perf record` (call stacks by frame
# pointer; use the profiling build) and the hottest functions are printed. With S3FILL_TLS=1
# RustFS listens with TLS (a certificate for 127.0.0.1 made for the run, which cachedaddy trusts
# by `ca_file`), so the store sends multipart parts unsigned, as it does to any https endpoint.
#
# Usage: s3-fill.sh <cachedaddy binary> [<run directory>]
#   S3FILL_FILES (default 4), S3FILL_MB (default 1024), S3FILL_PART_SIZE (default 16MiB),
#   S3FILL_TLS (default 0),
#   S3FILL_PORT (default 28330; the origin, RustFS and the admin listener take the next three)
# Needs: rustfs and curl (mise), the repository's mise.toml (uv, for the origin: the e2e:http-server
# task), openssl (the files), perf for a profile.
# Prints one line per fill and a summary; the run directory keeps the logs and the profile.
set -euo pipefail

binary=$(realpath "$1")
run=${2:-$(mktemp -d "${TMPDIR:-/var/tmp}/s3-fill.XXXXXX")}
mkdir -p "$run"
run=$(realpath "$run")
files=${S3FILL_FILES:-4}
mb=${S3FILL_MB:-1024}
part_size=${S3FILL_PART_SIZE:-16MiB}
port=${S3FILL_PORT:-28330}
origin_port=$((port + 1)) s3_port=$((port + 2)) admin_port=$((port + 3))
host=origin.s3-fill.example.test
bucket=s3-fill

pids=() origin=
cleanup() {
  # The origin is a session of its own (mise, uv and Python): its process group.
  if [ -n "$origin" ]; then kill -- -"$origin" 2>/dev/null || true; fi
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
  # Only what this run made: the bucket's data, the spool, the metadata and the files.
  for dir in rustfs data www; do
    if [ -d "$run/$dir" ]; then rm -r --one-file-system -- "${run:?}/$dir"; fi
  done
}
trap cleanup EXIT
wait_for() { # <url> <what>
  for _ in $(seq 100); do curl -sf --max-time 2 "${tls_curl[@]}" -o /dev/null "$1" && return 0; sleep 0.1; done
  echo "$2 did not start" >&2
  return 1
}

# Random (incompressible) files: AES-CTR over zeros.
mkdir -p "$run/www"
for i in $(seq 1 "$files"); do
  head -c $((mb << 20)) /dev/zero |
    openssl enc -aes-128-ctr -nosalt -pass "pass:$i-$(date +%s%N)" -pbkdf2 >"$run/www/f$i.bin"
done
MISE_TASK_RUN_AUTO_INSTALL=false setsid mise -C "$(dirname "$0")/../.." run --raw -q e2e:http-server -- \
  --bind 127.0.0.1 --directory "$run/www" "$origin_port" >"$run/origin.log" 2>&1 &
origin=$!

scheme=http s3_host=127.0.0.1 tls_curl=() tls_env=() ca_line=""
if [ "${S3FILL_TLS:-0}" = 1 ]; then
  # A CA for the run and a server certificate from it (a self-signed certificate used as the
  # server's own is refused by webpki); RustFS reads rustfs_cert.pem and rustfs_key.pem from
  # RUSTFS_TLS_PATH.
  tls=$run/data/tls
  mkdir -p "$tls"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
    -subj "/CN=s3-fill test CA" -keyout "$tls/ca_key.pem" -out "$tls/ca.pem" 2>/dev/null
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -subj /CN=localhost -keyout "$tls/rustfs_key.pem" -out "$tls/server.csr" 2>/dev/null
  printf 'basicConstraints=CA:FALSE\nsubjectAltName=IP:127.0.0.1,DNS:localhost\n' >"$tls/ext"
  openssl x509 -req -in "$tls/server.csr" -CA "$tls/ca.pem" -CAkey "$tls/ca_key.pem" \
    -CAcreateserial -days 1 -extfile "$tls/ext" -out "$tls/rustfs_cert.pem" 2>/dev/null
  scheme=https
  tls_curl=(--cacert "$tls/ca.pem")
  tls_env=(RUSTFS_TLS_PATH="$tls")
  ca_line="ca_file = \"$tls/ca.pem\""
fi
AWS_ACCESS_KEY_ID="fill-$(od -An -N8 -tx8 /dev/urandom | tr -d ' ')"
AWS_SECRET_ACCESS_KEY="$(od -An -N24 -tx8 /dev/urandom | tr -d ' \n')"
export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
mkdir -p "$run/rustfs/data"
env "${tls_env[@]}" RUSTFS_VOLUMES="$run/rustfs/data" RUSTFS_ADDRESS="127.0.0.1:$s3_port" \
  RUSTFS_CONSOLE_ENABLE=false RUSTFS_REGION=us-east-1 RUSTFS_ACCESS_KEY="$AWS_ACCESS_KEY_ID" \
  RUSTFS_SECRET_KEY="$AWS_SECRET_ACCESS_KEY" rustfs server >"$run/rustfs.log" 2>&1 &
pids+=($!)
wait_for "$scheme://$s3_host:$s3_port/health/ready" RustFS
wait_for_plain() { for _ in $(seq 100); do curl -sf --max-time 2 -o /dev/null "$1" && return 0; sleep 0.1; done; echo "$2 did not start" >&2; return 1; }
wait_for_plain "http://127.0.0.1:$origin_port/" "the origin"
s3() { # <method> <path> [curl args]
  local method=$1 path=$2
  shift 2
  printf 'user = "%s:%s"\n' "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" |
    curl -sS -K - "${tls_curl[@]}" -X "$method" --aws-sigv4 "aws:amz:us-east-1:s3" \
      "$scheme://$s3_host:$s3_port/$bucket$path" "$@"
}
s3 PUT "" -f

mkdir -p "$run/data"
cat >"$run/config.toml" <<TOML
[admin]
address = "127.0.0.1:$admin_port"

[spool]
path = "$run/data/spool"

[[listener]]
address = "127.0.0.1:$port"

[[cache]]
name = "origin"
type = "http"
hosts = ["$host"]
upstream = "http://127.0.0.1:$origin_port"
paths = ["/**"]
class = "immutable"

[blob]
type = "s3"
endpoint = "$scheme://$s3_host:$s3_port"
$ca_line
region = "us-east-1"
bucket = "$bucket"
part_size = "$part_size"

[metadata]
type = "redb"
path = "$run/data/metadata.redb"
TOML
"$binary" serve --config "$run/config.toml" >"$run/cachedaddy.log" 2>&1 &
server=$!
pids+=("$server")
wait_for_plain "http://127.0.0.1:$admin_port/readyz" cachedaddy

# The process's CPU time in clock ticks: utime and stime, fields 14 and 15 of /proc/<pid>/stat
# (counted after the command name, which may hold spaces).
ticks() { sed 's/.*) //' "/proc/$server/stat" | awk '{ print $12 + $13 }'; }
hz=$(getconf CLK_TCK)

if [ "${S3FILL_PROFILE:-}" = 1 ]; then
  perf record -F 999 -g --call-graph fp -p "$server" -o "$run/perf.data" >"$run/perf.log" 2>&1 &
  perf=$!
  sleep 1
fi

total_ticks=0 total_bytes=0
for i in $(seq 1 "$files"); do
  hex=$(sha256sum "$run/www/f$i.bin" | cut -d' ' -f1)
  key="/sha256/${hex:0:2}/${hex:2:2}/$hex"
  before=$(ticks)
  got=$(curl -sS -H "Host: $host" -o /dev/null -w '%{http_code} %{size_download} %{time_total}' \
    "http://127.0.0.1:$port/f$i.bin")
  read -r code size secs <<<"$got"
  if [ "$code" != 200 ] || [ "$size" != $((mb << 20)) ]; then
    echo "FAIL fill $i: $got" >&2
    exit 1
  fi
  # The put runs after the client has every byte: done once the object is in the bucket.
  for _ in $(seq 600); do
    s3 HEAD "$key" -o /dev/null -f -I 2>/dev/null && break
    sleep 0.1
  done
  s3 HEAD "$key" -o /dev/null -f -I
  sleep 0.5
  used=$(($(ticks) - before))
  total_ticks=$((total_ticks + used)) total_bytes=$((total_bytes + size))
  awk -v t="$used" -v hz="$hz" -v b="$size" -v s="$secs" -v i="$i" 'BEGIN {
    printf "fill %d: %.0f MB in %.2f s to the client, %.2f CPU s, %.2f CPU s per GB\n",
      i, b / 1e6, s, t / hz, t / hz / (b / 1e9) }'
done
awk -v t="$total_ticks" -v hz="$hz" -v b="$total_bytes" 'BEGIN {
  printf "total: %.0f MB, %.2f CPU s, %.3f CPU s per GB\n", b / 1e6, t / hz, t / hz / (b / 1e9) }'

if [ "${S3FILL_PROFILE:-}" = 1 ]; then
  kill -INT "$perf"
  wait "$perf" || true
  perf report -i "$run/perf.data" --no-children -g none --sort dso,symbol --stdio \
    >"$run/perf.top" 2>/dev/null || true
  grep -v '^#' "$run/perf.top" | grep -v '^$' | sed -n 1,25p
fi
