#!/usr/bin/env bash
# Test 1: for each cache, a real file downloaded directly from upstream and through cachedaddy,
# cold then warm. The three sha256 sums must be equal, and Content-Length, ETag, Content-Type
# and Accept-Ranges are compared. Run against an empty cache (or new files): `cold` must miss.
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"

# What to fetch: each line is `label cache path direct-url ranges`, where `ranges` is what the
# cache must answer in Accept-Ranges: `bytes`, or `-` for a compressible document, which is
# served whole whatever the upstream offers (design.md, *Ranges*). Which documents those are is
# the cache's configuration, so the list says it. Override with E2E_CORRECTNESS_LIST (a file of
# such lines). The defaults are public files: a ~124 MB GitHub release asset, a
# release's `latest/download` file, a codeload tarball by full commit and by branch, mise's
# version list, a Playwright WebKit archive (behind a redirect) and a HashiCorp zip.
CODELOAD_REPO=${E2E_CODELOAD_REPO:-BurntSushi/ripgrep}
CODELOAD_SHA=${E2E_CODELOAD_SHA:-3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f}
CODELOAD_BRANCH=${E2E_CODELOAD_BRANCH:-master}
default_list() {
  cat <<EOF
gh-electron github /electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-x64.zip https://github.com/electron/electron/releases/download/v45.5.0/electron-v45.5.0-linux-x64.zip bytes
gh-latest github /jqlang/jq/releases/latest/download/jq-linux-amd64 https://github.com/jqlang/jq/releases/latest/download/jq-linux-amd64 bytes
codeload-sha codeload /$CODELOAD_REPO/tar.gz/$CODELOAD_SHA https://codeload.github.com/$CODELOAD_REPO/tar.gz/$CODELOAD_SHA bytes
codeload-branch codeload /$CODELOAD_REPO/tar.gz/$CODELOAD_BRANCH https://codeload.github.com/$CODELOAD_REPO/tar.gz/$CODELOAD_BRANCH bytes
mise-jq mise /data/jq.toml https://mise-versions.jdx.dev/data/jq.toml -
mise-node mise /data/node.toml https://mise-versions.jdx.dev/data/node.toml -
pw-webkit playwright /dbazure/download/playwright/builds/webkit/2388/webkit-ubuntu-24.04.zip https://cdn.playwright.dev/dbazure/download/playwright/builds/webkit/2388/webkit-ubuntu-24.04.zip bytes
hc-terraform hashicorp /terraform/1.14.0/terraform_1.14.0_linux_amd64.zip https://releases.hashicorp.com/terraform/1.14.0/terraform_1.14.0_linux_amd64.zip bytes
hc-index hashicorp /terraform/index.json https://releases.hashicorp.com/terraform/index.json -
EOF
}
if [ -n "${E2E_CORRECTNESS_LIST:-}" ]; then list=$(cat "$E2E_CORRECTNESS_LIST"); else list=$(default_list); fi

out=$E2E_OUT/01-correctness.txt
: >"$out"
before=$(mktemp -p "$E2E_OUT"); after=$(mktemp -p "$E2E_OUT")
snapshot >"$before"
since=$(server_now)
while read -r label cache path direct ranges; do
  [ -n "$label" ] || continue
  cached=$(url "$cache" "$path")
  rows=$(on_client "$E2E_CLIENT_DIR/01/$label" direct "$direct" cold "$cached" warm "$cached" \
    <"$E2E_DIR/client-fetch.sh")
  printf '%s\n' "$rows" | sed "s/^/$label /" | tee -a "$out"
  # Fields: label which status bytes secs sha cl etag ct ar
  read -r _ _ ds _ _ dsum dcl detag dct _ <<<"$(sed -n 1p <<<"$rows" | sed "s/^/$label /")"
  for which in cold warm; do
    read -r _ _ s _ _ sum cl etag ct ar <<<"$(grep "^$which " <<<"$rows" | sed "s/^/$label /")"
    same=1; [ "$s" = "$ds" ] && [ "$sum" = "$dsum" ] && same=0
    check "$same" "$label $which: status $s, sha256 ${sum:0:12} (direct ${dsum:0:12})"
    [ "$cl" = "$dcl" ] || echo "NOTE $label $which: Content-Length $cl, direct $dcl" | tee -a "$out"
    [ "$etag" = "$detag" ] || echo "NOTE $label $which: ETag $etag, direct $detag" | tee -a "$out"
    [ "$ct" = "$dct" ] || echo "NOTE $label $which: Content-Type $ct, direct $dct" | tee -a "$out"
    # A compressible document is served whole, without Accept-Ranges, whatever the upstream
    # offers. Decoded for a client sending no Accept-Encoding (as curl here does), its ETag is
    # weak, and only then.
    check "$([ "$ar" = "${ranges:-bytes}" ]; echo $?)" "$label $which: Accept-Ranges $ar (want ${ranges:-bytes})"
    if [[ $etag == W/* && $detag != W/* ]]; then
      check "$([ "${ranges:-bytes}" = - ]; echo $?)" "$label $which: weak ETag $etag only on a compressible document"
    fi
  done
done <<<"$list"
snapshot >"$after"
echo "counters:" | tee -a "$out"; delta "$before" "$after" | tee -a "$out"
echo "access results:" | tee -a "$out"
access_since "$since" | jq -r '"\(.cache) \(.path) \(.status) \(.result) bytes=\(.bytes) upstream_ms=\(.upstream_ms // "-")"' | tee -a "$out"
rm -f "$before" "$after"
on_client "$E2E_CLIENT_DIR/01" <<'EOF'
find "$HOME/$1" -name '*.body' -delete
EOF
