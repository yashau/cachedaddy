#!/usr/bin/env bash
# Test 5: ranges and HEAD on the HashiCorp cache.
#   On a cached file: single ranges, the first and last byte, a suffix, an open end, past the end
#   (416), several ranges (the whole object); every 206 body compared with the same bytes of the
#   whole file. HEAD on a hit; HEAD on a miss (it fills the cache: the next GET is a hit); a range
#   of a file still arriving; and `curl -C -` resuming a cut download.
# Each needs a file not cached yet for the miss cases: E2E_RANGE_COLD_HEAD, E2E_RANGE_COLD_ARRIVING,
# E2E_RANGE_COLD_RESUME (HashiCorp paths). Usage: 05-ranges.sh
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

HOT=${E2E_RANGE_HOT:-/terraform/1.14.0/terraform_1.14.0_linux_amd64.zip}
COLD_HEAD=${E2E_RANGE_COLD_HEAD:-/terraform/1.13.0/terraform_1.13.0_linux_amd64.zip}
COLD_ARRIVING=${E2E_RANGE_COLD_ARRIVING:-/terraform/1.12.0/terraform_1.12.0_linux_amd64.zip}
COLD_RESUME=${E2E_RANGE_COLD_RESUME:-/terraform/1.11.0/terraform_1.11.0_linux_amd64.zip}
out=$E2E_OUT/05-ranges.txt
since=$(server_now)

on_client "$E2E_CLIENT_DIR/05" "$(url hashicorp "$HOT")" "$(url hashicorp "$COLD_HEAD")" \
  "$(url hashicorp "$COLD_ARRIVING")" "$(url hashicorp "$COLD_RESUME")" \
  "https://releases.hashicorp.com$COLD_RESUME" <<'EOF' | tee "$out"
set -uo pipefail
dir=$HOME/$1 hot=$2 cold_head=$3 arriving=$4 resume=$5 direct_resume=$6
mkdir -p "$dir"; cd "$dir" || exit 1
curl -sS -o whole "$hot"; size=$(stat -c %s whole)
echo "hot file: $size bytes, sha256 $(sha256sum whole | cut -c1-16)"
fails=0
range() { # <label> <Range value> <expected status> <expected Content-Range> [first last]
  local h=$(mktemp) b=$(mktemp)
  code=$(curl -sS -D "$h" -o "$b" -w '%{http_code}' -H "Range: $2" "$hot")
  cr=$(tr -d '\r' <"$h" | awk 'BEGIN{IGNORECASE=1} /^content-range:/ {print $2, $3}')
  cl=$(tr -d '\r' <"$h" | awk 'BEGIN{IGNORECASE=1} /^content-length:/ {print $2}')
  same=n/a
  if [ $# -ge 6 ]; then
    if cmp -s "$b" <(tail -c +$(($5 + 1)) whole | head -c $(($6 - $5 + 1))); then same=yes; else same=NO; fi
  elif [ "$code" = 200 ]; then
    if cmp -s "$b" whole; then same=yes; else same=NO; fi
  fi
  ok=PASS
  [ "$code" = "$3" ] && [ "$cr" = "$4" ] && [ "$same" != NO ] || { ok=FAIL; fails=$((fails + 1)); }
  echo "$ok range $1 ($2): $code, Content-Range [$cr], Content-Length $cl, $(stat -c %s "$b") bytes, bytes match: $same"
  rm -f "$h" "$b"
}
last=$((size - 1))
range "first 100" "bytes=0-99" 206 "bytes 0-99/$size" 0 99
range "middle" "bytes=1000000-1999999" 206 "bytes 1000000-1999999/$size" 1000000 1999999
range "first byte" "bytes=0-0" 206 "bytes 0-0/$size" 0 0
range "last byte" "bytes=$last-$last" 206 "bytes $last-$last/$size" "$last" "$last"
range "suffix 1" "bytes=-1" 206 "bytes $last-$last/$size" "$last" "$last"
range "open end" "bytes=$((size - 1000))-" 206 "bytes $((size - 1000))-$last/$size" $((size - 1000)) "$last"
range "end clamped" "bytes=$((size - 10))-$((size + 1000))" 206 "bytes $((size - 10))-$last/$size" $((size - 10)) "$last"
range "at the end" "bytes=$size-" 416 "bytes */$size"
range "past the end" "bytes=$((size + 5))-$((size + 10))" 416 "bytes */$size"
range "two ranges" "bytes=0-9,20-29" 200 ""
range "bad unit" "items=0-9" 200 ""

head_line() { curl -sS -I "$1" | tr -d '\r' | awk 'BEGIN{IGNORECASE=1} NR==1 {s=$2} /^content-length:/ {l=$2} /^accept-ranges:/ {a=$2} /^etag:/ {e=$2} END {print "status " s ", Content-Length " l ", Accept-Ranges " a ", ETag " e}'; }
echo "HEAD hit: $(head_line "$hot")"
t0=$(date +%s.%N); echo "HEAD miss: $(head_line "$cold_head") in $(echo "$(date +%s.%N) - $t0" | bc) s"
sleep 3
echo "GET after HEAD miss: $(curl -sS -o /dev/null -w '%{http_code} %{size_download} %{time_total}s' "$cold_head")"

# A range near the end of a file still arriving: start the whole download, ask at once.
curl -sS -o arriving.whole "$arriving" & p=$!
sleep 0.2
code=$(curl -sS -o arriving.tail -w '%{http_code} %{time_total}s' -H 'Range: bytes=-4096' "$arriving")
wait $p
if cmp -s arriving.tail <(tail -c 4096 arriving.whole); then same=yes; else same=NO; fi
echo "range of a file still arriving: $code, $(stat -c %s arriving.tail) bytes, match: $same"

# Resume: cut a download after ~5 MB, then `curl -C -`.
rm -f resumed
curl -sS --limit-rate 5M --max-time 1 -o resumed "$resume" 2>/dev/null
part=$(stat -c %s resumed)
code=$(curl -sS -C - -o resumed -w '%{http_code} %{size_download}' "$resume")
curl -sS -o direct "$direct_resume"
if cmp -s resumed direct; then same=yes; else same=NO; fi
echo "resume: cut at $part bytes, then -C -: $code, whole $(stat -c %s resumed) bytes, equal to upstream's: $same"
rm -f whole arriving.whole arriving.tail resumed direct
echo "range failures: $fails"
EOF

echo "access results:" | tee -a "$out"
access_since "$since" | jq -r '"  \(.method) \(.path | sub(".*/"; "")) \(.status) \(.result) bytes=\(.bytes)"' | tee -a "$out"
fails=$(awk '/^range failures:/ {print $3}' "$out")
grep -q 'GET after HEAD miss: 200' "$out" && head_ok=0 || head_ok=1
check "$([ "${fails:-1}" = 0 ] && [ "$head_ok" = 0 ] && grep -q 'still arriving: 206.*match: yes' "$out" && grep -q 'resume:.*equal to upstream.s: yes' "$out"; echo $?)" \
  "ranges and HEAD: $fails range failures; see $out"
