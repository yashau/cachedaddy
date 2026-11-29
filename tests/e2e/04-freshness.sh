#!/usr/bin/env bash
# Test 4: freshness, on the HashiCorp cache (its mutable rules have a 1m TTL in the example
# configuration).
#   revalidate  a mutable path past its TTL is revalidated: upstream answers 304, the access line
#               says `revalidated` with an upstream time; within the TTL it is a `hit`.
#   stale       upstream blocked on the server (an nftables rule on the server itself, rejecting
#               its connections to the upstream's addresses): the stale copy is served with a
#               Warning header; a path never cached fails visibly (5xx). The rule is removed after.
#   negative    an upstream 404 is remembered for the negative TTL, then asked again.
# Needs nft and sudo on the server. Usage: 04-freshness.sh [revalidate|stale|negative]...
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

TTL=${E2E_FRESH_TTL:-60}             # seconds: the mutable rules' ttl
NEGATIVE_TTL=${E2E_NEGATIVE_TTL:-60} # seconds: the cache's negative_ttl
MUTABLE=${E2E_FRESH_PATH:-/terraform/index.json}
UPSTREAM_HOST=${E2E_FRESH_UPSTREAM:-releases.hashicorp.com}
MISSING=${E2E_FRESH_MISSING:-/terraform/0.0.0/terraform_0.0.0_linux_amd64.zip}
COLD=${E2E_FRESH_COLD:-/terraform/1.13.0/terraform_1.13.0_SHA256SUMS}
out=$E2E_OUT/04-freshness.txt

# One request from the client: prints `status bytes warning`.
get() {
  on_client "$1" <<'EOF'
h=$(mktemp); r=$(curl -sS -D "$h" -o /dev/null -w '%{http_code} %{size_download}' "$1")
w=$(tr -d '\r' <"$h" | awk 'BEGIN{IGNORECASE=1} /^warning:/ {sub(/^[^:]*: */,""); print}'); rm -f "$h"
echo "$r warning=[${w:-none}]"
EOF
}
# The last access line for a path since a time: `result status upstream_ms`.
last_line() {
  access_since "$1" | jq -r --arg p "/hashicorp$2" 'select(.path == $p) | "\(.result) \(.status) upstream_ms=\(.upstream_ms // "-")"' | tail -1
}
step() { # <label> <path>: one request, its answer and its access line
  local since r l
  since=$(server_now); r=$(get "$(url hashicorp "$2")"); sleep 0.5; l=$(last_line "$since" "$2")
  echo "$1: $r | $l" | tee -a "$out" >&2
  printf '%s | %s\n' "$r" "$l"
}

block() { # add or remove the rule rejecting the server's connections to the upstream
  on_server "$1" "$UPSTREAM_HOST" <<'EOF'
if [ "$1" = on ]; then
  addrs=$(for _ in 1 2 3; do getent ahostsv4 "$2"; done | awk '{print $1}' | sort -u | paste -sd, -)
  sudo nft -f - <<NFT
table inet e2e_block {
  chain output {
    type filter hook output priority 0; policy accept;
    ip daddr { $addrs } meta l4proto tcp counter reject with tcp reset
    ip daddr { $addrs } counter drop
  }
}
NFT
  echo "blocked $2: $addrs" >&2
else
  sudo nft list table inet e2e_block | grep counter | sed 's/^ */  rule hit: /' >&2
  sudo nft delete table inet e2e_block 2>/dev/null; echo "unblocked $2" >&2
fi
EOF
}

for t in "${@:-revalidate stale negative}"; do for t1 in $t; do case $t1 in
revalidate)
  echo "== revalidate $MUTABLE (ttl ${TTL}s)" | tee -a "$out"
  b=$(mktemp -p "$E2E_OUT"); a=$(mktemp -p "$E2E_OUT"); snapshot 'cache="hashicorp"' >"$b"
  first=$(step "first" "$MUTABLE")
  second=$(step "within ttl" "$MUTABLE")
  echo "waiting $((TTL + 5)) s" | tee -a "$out"; sleep $((TTL + 5))
  third=$(step "past ttl" "$MUTABLE")
  snapshot 'cache="hashicorp"' >"$a"; delta "$b" "$a" | tee -a "$out"
  nm=$(join <(sort "$b") <(sort "$a") | awk '$1=="cachedaddy_not_modified_total" {print $3-$2}')
  check "$([[ $second == *"| hit 200"* ]] && [[ $third == *"| revalidated 200 upstream_ms="[0-9]* ]] && [ "$nm" -ge 1 ]; echo $?)" \
    "revalidate: within ttl [$second], past ttl [$third], not_modified +$nm (first [$first])"
  rm -f "$b" "$a" ;;
stale)
  echo "== stale on error: $MUTABLE with $UPSTREAM_HOST blocked" | tee -a "$out"
  step "warm it" "$MUTABLE" >/dev/null
  echo "waiting $((TTL + 5)) s for it to go stale" | tee -a "$out"; sleep $((TTL + 5))
  b=$(mktemp -p "$E2E_OUT"); a=$(mktemp -p "$E2E_OUT"); snapshot 'cache="hashicorp"' >"$b"
  block on
  stale=$(step "blocked, stale copy" "$MUTABLE")
  cold=$(step "blocked, never cached" "$COLD")
  block off
  snapshot 'cache="hashicorp"' >"$a"; delta "$b" "$a" | tee -a "$out"
  after=$(step "unblocked" "$MUTABLE")
  check "$([[ $stale == "200 "*"110 "*"| stale 200"* ]] && [[ $cold == 5* ]]; echo $?)" \
    "stale: [$stale]; cold path while blocked [$cold]; after unblocking [$after]"
  rm -f "$b" "$a" ;;
negative)
  echo "== negative: $MISSING (negative ttl ${NEGATIVE_TTL}s)" | tee -a "$out"
  first=$(step "first" "$MISSING")
  second=$(step "again" "$MISSING")
  echo "waiting $((NEGATIVE_TTL + 5)) s" | tee -a "$out"; sleep $((NEGATIVE_TTL + 5))
  third=$(step "past negative ttl" "$MISSING")
  check "$([[ $first == "404 "*"| miss 404 upstream_ms="[0-9]* ]] && [[ $second == "404 "*"| negative 404 upstream_ms=-"* ]] && [[ $third == "404 "*"| miss 404 upstream_ms="[0-9]* ]]; echo $?)" \
    "negative: [$first] then [$second] then, past the ttl, [$third]" ;;
esac; done; done
