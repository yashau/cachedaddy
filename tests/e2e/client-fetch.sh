# shellcheck shell=bash
# Run on the client (piped by the tests): downloads URLs and prints, per download, one line:
#   label status bytes seconds sha256 content-length etag content-type accept-ranges
# with `-` for a header that is absent. Bodies go under ~/$1, the headers beside them.
# Arguments: <dir> then pairs of <label> <url>. Redirects are followed (direct downloads).
set -euo pipefail
dir=$HOME/$1; shift
mkdir -p "$dir"
header() { # the last response's value of a header, or -
  awk -v h="$1" 'BEGIN{IGNORECASE=1} /^HTTP\//{v="-"} tolower($0) ~ "^" h ":" {sub(/^[^:]*:[ \t]*/,""); sub(/\r$/,""); v=$0} END{print (v==""?"-":v)}' "$2"
}
while [ $# -ge 2 ]; do
  label=$1 u=$2; shift 2
  body=$dir/$label.body hdr=$dir/$label.headers
  read -r code size secs < <(curl -sS -L -D "$hdr" -o "$body" -w '%{http_code} %{size_download} %{time_total}\n' "$u")
  sum=$(sha256sum "$body" | cut -c1-64)
  printf '%s %s %s %s %s %s %s %s %s\n' "$label" "$code" "$size" "$secs" "$sum" \
    "$(header content-length "$hdr")" "$(header etag "$hdr" | tr ' ' '_')" \
    "$(header content-type "$hdr" | tr ' ' '_')" "$(header accept-ranges "$hdr")"
done
