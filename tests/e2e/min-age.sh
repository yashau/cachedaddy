#!/usr/bin/env bash
# A minimum release age with real clients: npm, pnpm, pip, uv, cargo, go and Composer resolving
# packages that publish often (the AWS SDKs, by default) through a cache with E2E_MINAGE_AGE of
# min_age, beside the same caches without one, in one unit on the server.
#   setup     installs the binary as unit E2E_MINAGE_UNIT with its own user, configuration (each
#             ecosystem twice: at /aged/<eco> with the age, at /plain/<eco> without) and data
#             directory; plain HTTP on E2E_MINAGE_PORT; starts it on an empty store.
#   client    pins node, pnpm, python, uv, rust and go with mise in a client directory, and
#             installs PHP and Composer.
#   npm pnpm pip uv cargo go composer
#             each resolves its package through both caches: through /plain the newest version
#             upstream has, through /aged a version released before the cutoff (now minus the
#             age, read from upstream's own metadata); then asks for the newest version by exact
#             pin through /aged, which must fail as that client reports a missing version (Go:
#             403). When upstream has no version younger than the age, the run says so and the
#             age-specific checks are skipped.
#   metrics   what the server counted (cachedaddy_min_age_withheld_total) and logged.
#   stop      stops the unit and uninstalls it: data, configuration, binary, user.
# Needs sudo on both hosts; mise, curl and jq on the client. Usage: min-age.sh <step>...
# Remote snippets are single-quoted on purpose: they expand on the server or the client.
# shellcheck disable=SC2016
E2E_UNIT=${E2E_MINAGE_UNIT:-cachedaddy-minage}
E2E_ADMIN=${E2E_MINAGE_ADMIN:-127.0.0.1:28156}
# shellcheck source=lib.sh
. "$(dirname "$0")/lib.sh"
set +e

E2E_BINARY=${E2E_BINARY:-cachedaddy/target/release/cachedaddy} # on the server, from its home
PORT=${E2E_MINAGE_PORT:-18156}
HOST=${E2E_MINAGE_HOST:-$E2E_SERVER_ADDR}
BASE="http://$HOST:$PORT"
AGE_DAYS=${E2E_MINAGE_AGE_DAYS:-3}
DIR=${E2E_MINAGE_CLIENT_DIR:-e2e-minage} # on the client, under its home
NODE=${E2E_MINAGE_NODE:-26.13.1}
PNPM=${E2E_MINAGE_PNPM:-12.21.0}
PYTHON=${E2E_MINAGE_PYTHON:-3.14}
UV=${E2E_MINAGE_UV:-0.11.7}
RUST=${E2E_MINAGE_RUST:-1.100.0}
GO=${E2E_MINAGE_GO:-1.27.3}
COMPOSER_VERSION=${E2E_MINAGE_COMPOSER_VERSION:-2.11.3}
COMPOSER_SHA256=${E2E_MINAGE_COMPOSER_SHA256:-04f8b003da4e3a2459056591fbfebd02b4dc3e5adeb158616b90cf55a65113ec}
NPM_PACKAGE=${E2E_MINAGE_NPM_PACKAGE:-@aws-sdk/client-s3}
PYPI_PACKAGE=${E2E_MINAGE_PYPI_PACKAGE:-boto3}
CRATE=${E2E_MINAGE_CRATE:-aws-sdk-s3}
GO_MODULE=${E2E_MINAGE_GO_MODULE:-github.com/aws/aws-sdk-go-v2/service/s3}
COMPOSER_PACKAGE=${E2E_MINAGE_COMPOSER_PACKAGE:-aws/aws-sdk-php}
DATA=/var/lib/$E2E_UNIT

# Runs a check script on the client with the common arguments first: the client directory, the
# cache's base URL, the age in days, then the step's own.
client_step() {
  local name=$1; shift
  on_client "$DIR" "$BASE" "$AGE_DAYS" "$@" <<EOF
set -uo pipefail
base=\$HOME/\$1 cache=\$2 age_days=\$3; shift 3
cd "\$base" || exit 1
cutoff=\$(( \$(date +%s) - age_days * 86400 ))
# Prints the verdict of one version: its release time against the cutoff.
judge() { # judge <label> <version> <release time, RFC 3339>
  local at; at=\$(date -d "\$3" +%s)
  if [ "\$at" -le "\$cutoff" ]; then echo "  \$1 \$2 released \$3: before the cutoff"; return 0; fi
  echo "  \$1 \$2 released \$3: AFTER the cutoff"; return 1
}
$(cat)
EOF
  check $? "min_age: $name"
}

for step in "$@"; do
  case "$step" in
  setup)
    on_server "$E2E_BINARY" "$E2E_UNIT" "$PORT" "$E2E_ADMIN" "$HOST" "$AGE_DAYS" <<'EOF'
set -eu
binary=$HOME/$1 unit=$2 port=$3 admin=$4 host=$5 age=$6
user=$unit
id "$user" >/dev/null 2>&1 ||
  sudo useradd --system --home-dir "/var/lib/$unit" --no-create-home --shell /usr/sbin/nologin "$user"
sudo install -d -m 0755 "/usr/local/lib/$unit"
sudo install -m 0755 "$binary" "/usr/local/lib/$unit/cachedaddy"
sudo install -d -m 0750 -o root -g "$user" "/etc/$unit"
config=$(mktemp -p "$HOME")
caches() { # caches <prefix> <min_age table>
  cat <<TOML
[[cache]]
name = "$1-npm"
type = "npm"
hosts = ["$host"]
path_prefix = "/$1/npm"
min_age = $2

[[cache]]
name = "$1-pypi"
type = "pypi"
hosts = ["$host"]
path_prefix = "/$1/pypi"
min_age = $2

[[cache]]
name = "$1-crates"
type = "crates"
hosts = ["$host"]
path_prefix = "/$1/crates"
min_age = $2

[[cache]]
name = "$1-go"
type = "go"
hosts = ["$host"]
path_prefix = "/$1/go"
min_age = $2

[[cache]]
name = "$1-composer"
type = "composer"
hosts = ["$host"]
path_prefix = "/$1/composer"
min_age = $2

TOML
}
{
  cat <<TOML
[log]
format = "json"

[limits]
memory = "1GiB"

[admin]
address = "$admin"

[spool]
path = "/var/lib/$unit/spool"

[[listener]]
address = "0.0.0.0:$port"

[blob]
type = "fs"
path = "/var/lib/$unit/blobs"

[metadata]
type = "redb"
path = "/var/lib/$unit/metadata.redb"

TOML
  caches aged "{ age = \"${age}d\" }"
  caches plain '{ age = "0ms" }'
} >"$config"
sudo install -m 0640 -o root -g "$user" "$config" "/etc/$unit/config.toml"
rm -- "$config"
sudo -u "$user" "/usr/local/lib/$unit/cachedaddy" check-config --config "/etc/$unit/config.toml" >/dev/null
sudo tee "/etc/systemd/system/$unit.service" >/dev/null <<UNIT
[Unit]
Description=cachedaddy min_age end-to-end cache
After=network-online.target
Wants=network-online.target

[Service]
Type=exec
User=$user
Group=$user
ExecStart=/usr/local/lib/$unit/cachedaddy serve --config /etc/$unit/config.toml
LimitNOFILE=65536
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/var/lib/$unit
StateDirectory=$unit
StateDirectoryMode=0750

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemctl enable -q "$unit"
sudo systemctl restart "$unit"
EOF
    wait_ready
    check $? "min_age: $E2E_UNIT serves on $BASE"
    ;;

  client)
    on_client "$DIR" "$NODE" "$PNPM" "$PYTHON" "$UV" "$RUST" "$GO" "$COMPOSER_VERSION" "$COMPOSER_SHA256" <<'EOF'
set -euo pipefail
base=$HOME/$1 node=$2 pnpm=$3 python=$4 uv=$5 rust=$6 go=$7 composer=$8 sha=$9
mkdir -p "$base"
cd "$base"
printf '[tools]\nnode = "%s"\n"aqua:pnpm/pnpm" = "%s"\npython = "%s"\nuv = "%s"\nrust = { version = "%s", profile = "minimal" }\ngo = "%s"\n' \
  "$node" "$pnpm" "$python" "$uv" "$rust" "$go" >mise.toml
mise trust -q mise.toml
mise install -q >/dev/null
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q php-cli php-curl php-zip php-mbstring php-xml unzip >/dev/null
if ! echo "$sha  composer.phar" | sha256sum -c --status >/dev/null 2>&1; then
  curl -fsSL -o composer.phar "https://getcomposer.org/download/$composer/composer.phar"
  echo "$sha  composer.phar" | sha256sum -c --quiet
fi
mise exec -- sh -c 'node --version; pnpm --version; python --version; uv --version; cargo --version; go version'
php composer.phar --version 2>/dev/null
EOF
    check $? "min_age: clients pinned"
    ;;

  npm | pnpm)
    client_step "$step resolves $NPM_PACKAGE older than the cutoff, the newest without the policy, and an exact pin of a held version fails" "$step" "$NPM_PACKAGE" <<'EOS'
client=$1 package=$2
meta=$(curl -fsS "https://registry.npmjs.org/${package/\//%2f}")
newest=$(jq -r '.["dist-tags"].latest' <<<"$meta")
released() { jq -r --arg v "$1" '.time[$v]' <<<"$meta"; }
install() { # install <prefix> <spec> <dir>
  rm -rf -- "$3"; mkdir -p "$3"; cd "$3" || return 1
  echo '{"name":"e2e","version":"0.0.0"}' >package.json
  if [ "$client" = npm ]; then
    mise exec -- npm install --no-audit --no-fund --ignore-scripts --registry "$cache/$1/npm/" --cache "$PWD/.npm" "$2" >out.txt 2>&1
  else
    # pnpm's own minimumReleaseAge is set to none, so only the cache's policy applies.
    mise exec -- pnpm add --ignore-scripts --registry "$cache/$1/npm/" --store-dir "$PWD/.store" \
      --config.minimum-release-age=0 "$2" >out.txt 2>&1
  fi
  local status=$?; cd ..; return $status
}
version_in() { jq -r .version "$1/node_modules/$package/package.json"; }
install plain "$package" "$client-plain" || { tail -20 "$client-plain/out.txt"; exit 1; }
plain=$(version_in "$client-plain")
echo "  newest upstream $newest released $(released "$newest"); through /plain: $plain"
[ "$plain" = "$newest" ] || exit 1
install aged "$package" "$client-aged" || { tail -20 "$client-aged/out.txt"; exit 1; }
aged=$(version_in "$client-aged")
judge "through /aged:" "$aged" "$(released "$aged")" || exit 1
if judge "newest:" "$newest" "$(released "$newest")" >/dev/null; then
  echo "  SKIP: upstream has no version younger than ${age_days}d"; exit 0
fi
[ "$aged" != "$newest" ] || exit 1
if install aged "$package@$newest" "$client-pin"; then echo "  the exact pin installed"; exit 1; fi
echo "  exact pin $newest: $(grep -m1 -E 'E404|ETARGET|No matching|ERR_PNPM|404' "$client-pin/out.txt")"
EOS
    ;;

  pip | uv)
    client_step "$step resolves $PYPI_PACKAGE older than the cutoff, the newest without the policy, and an exact pin of a held version fails" "$step" "$PYPI_PACKAGE" <<'EOS'
client=$1 package=$2
meta=$(curl -fsS "https://pypi.org/pypi/$package/json")
newest=$(jq -r .info.version <<<"$meta")
released() { jq -r --arg v "$1" '[.releases[$v][].upload_time_iso_8601] | max' <<<"$meta"; }
resolve() { # resolve <prefix> <requirement>: prints the version resolved
  if [ "$client" = pip ]; then
    rm -rf -- pipdl; mise exec -- python -m pip download --no-deps --no-cache-dir -q -d pipdl \
      --index-url "$cache/$1/pypi/simple" --trusted-host "${cache#http://}" "$2" >out.txt 2>&1 || return 1
    ls pipdl | sed -E "s/^${package}-([^-]+)(-|\.tar).*/\1/"
  else
    echo "$2" | mise exec -- uv pip compile - --no-deps --no-cache --no-header \
      --index-url "$cache/$1/pypi/simple" 2>out.txt | sed -n "s/^${package}==//p"
    [ "${PIPESTATUS[1]}" = 0 ]
  fi
}
plain=$(resolve plain "$package") || { tail -20 out.txt; exit 1; }
echo "  newest upstream $newest released $(released "$newest"); through /plain: $plain"
[ "$plain" = "$newest" ] || exit 1
aged=$(resolve aged "$package") || { tail -20 out.txt; exit 1; }
judge "through /aged:" "$aged" "$(released "$aged")" || exit 1
if judge "newest:" "$newest" "$(released "$newest")" >/dev/null; then
  echo "  SKIP: upstream has no version younger than ${age_days}d"; exit 0
fi
if resolve aged "$package==$newest" >/dev/null; then echo "  the exact pin resolved"; exit 1; fi
echo "  exact pin $newest: $(grep -m1 -iE 'no matching|not found|unsatisfiable|no version|because' out.txt)"
EOS
    ;;

  cargo)
    client_step "cargo resolves $CRATE older than the cutoff, the newest without the policy, and an exact pin of a held version fails" "$CRATE" <<'EOS'
crate=$1
prefix() { case ${#1} in 1) echo 1;; 2) echo 2;; 3) echo "3/${1:0:1}";; *) echo "${1:0:2}/${1:2:2}";; esac; }
index=$(curl -fsS "https://index.crates.io/$(prefix "$crate")/$crate")
newest=$(jq -rs '[.[] | select(.yanked | not) | select(.vers | test("-") | not)] | last | .vers' <<<"$index")
released() { jq -rs --arg v "$1" '.[] | select(.vers == $v) | .pubtime' <<<"$index"; }
resolve() { # resolve <prefix> <requirement>
  rm -rf -- "cargo-$1"; mkdir -p "cargo-$1/src"; cd "cargo-$1" || return 1
  printf '[package]\nname = "e2e"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n%s = "%s"\n' "$crate" "$2" >Cargo.toml
  echo 'fn main() {}' >src/main.rs
  CARGO_HOME=$PWD/.cargo mise exec -- cargo generate-lockfile \
    --config 'source.crates-io.replace-with="cache"' \
    --config "source.cache.registry=\"sparse+$cache/$1/crates/index/\"" >../out.txt 2>&1
  local status=$?
  awk -v c="$crate" '$0 == "name = \"" c "\"" { getline; gsub(/version = |"/, ""); print }' Cargo.lock 2>/dev/null
  cd ..; return $status
}
plain=$(resolve plain "*") || { tail -20 out.txt; exit 1; }
echo "  newest upstream $newest released $(released "$newest"); through /plain: $plain"
[ "$plain" = "$newest" ] || exit 1
aged=$(resolve aged "*") || { tail -20 out.txt; exit 1; }
judge "through /aged:" "$aged" "$(released "$aged")" || exit 1
if judge "newest:" "$newest" "$(released "$newest")" >/dev/null; then
  echo "  SKIP: upstream has no version younger than ${age_days}d"; exit 0
fi
if resolve aged "=$newest" >/dev/null; then echo "  the exact pin resolved"; exit 1; fi
echo "  exact pin $newest: $(grep -m1 -E 'failed to select|no matching' out.txt)"
status=$(curl -s -o /dev/null -w '%{http_code}' "$cache/aged/crates/crates/$crate/$newest/download")
echo "  its crate file through /aged: $status"
[ "$status" = 404 ]
EOS
    ;;

  go)
    client_step "go resolves $GO_MODULE@latest older than the cutoff, the newest without the policy, and an exact version of a held one fails with 403" "$GO_MODULE" <<'EOS'
module=$1
escaped=$(sed -E 's/([A-Z])/!\L\1/g' <<<"$module")
latest=$(curl -fsS "https://proxy.golang.org/$escaped/@latest")
newest=$(jq -r .Version <<<"$latest")
released() { curl -fsS "https://proxy.golang.org/$escaped/@v/$1.info" | jq -r .Time; }
resolve() { # resolve <prefix> <query>
  rm -rf -- "go-$1"; mkdir -p "go-$1"; cd "go-$1" || return 1
  GOPATH=$PWD/gopath GOMODCACHE=$PWD/modcache GOPROXY="$cache/$1/go" GOFLAGS=-modcacherw GOTOOLCHAIN=local \
    mise exec -- go list -m -json "$module@$2" >list.json 2>../out.txt
  local status=$?; jq -r .Version list.json 2>/dev/null; cd ..; return $status
}
plain=$(resolve plain latest) || { tail -20 out.txt; exit 1; }
echo "  newest upstream $newest released $(released "$newest"); through /plain: $plain"
[ "$plain" = "$newest" ] || exit 1
aged=$(resolve aged latest) || { tail -20 out.txt; exit 1; }
judge "through /aged:" "$aged" "$(released "$aged")" || exit 1
if judge "newest:" "$newest" "$(released "$newest")" >/dev/null; then
  echo "  SKIP: upstream has no version younger than ${age_days}d"; exit 0
fi
if resolve aged "$newest" >/dev/null; then echo "  the exact version resolved"; exit 1; fi
echo "  exact version $newest: $(grep -m1 -E '403|Forbidden' out.txt)"
grep -q 403 out.txt
EOS
    ;;

  composer)
    client_step "composer resolves $COMPOSER_PACKAGE older than the cutoff, the newest without the policy, and an exact pin of a held version fails" "$COMPOSER_PACKAGE" <<'EOS'
package=$1
meta=$(curl -fsS "https://repo.packagist.org/p2/$package.json")
newest=$(jq -r --arg p "$package" '.packages[$p][0].version' <<<"$meta")
released() { # the minified list carries `time` forward from the version before
  jq -r --arg p "$package" --arg v "$1" 'reduce .packages[$p][] as $e ({}; . + $e | if .version == $v then (.found = .time) else . end) | .found' <<<"$meta"
}
resolve() { # resolve <prefix> <constraint>
  rm -rf -- "composer-$1"; mkdir -p "composer-$1/home"; cd "composer-$1" || return 1
  export COMPOSER_HOME=$PWD/home COMPOSER_CACHE_DIR=$PWD/home/cache COMPOSER_NO_INTERACTION=1
  php ../composer.phar config -g secure-http false >/dev/null 2>&1
  php ../composer.phar config -g repos.packagist composer "$cache/$1/composer" >/dev/null 2>&1
  echo '{"name":"e2e/min-age","config":{"audit":{"block-insecure":false}}}' >composer.json
  php ../composer.phar require --no-install --no-plugins --no-scripts "$package:$2" >../out.txt 2>&1
  local status=$?
  jq -r --arg p "$package" '.packages[] | select(.name == $p) | .version' composer.lock 2>/dev/null
  cd ..; return $status
}
plain=$(resolve plain '*') || { tail -20 out.txt; exit 1; }
echo "  newest upstream $newest released $(released "$newest"); through /plain: $plain"
[ "$plain" = "$newest" ] || exit 1
aged=$(resolve aged '*') || { tail -20 out.txt; exit 1; }
judge "through /aged:" "$aged" "$(released "$aged")" || exit 1
if judge "newest:" "$newest" "$(released "$newest")" >/dev/null; then
  echo "  SKIP: upstream has no version younger than ${age_days}d"; exit 0
fi
if resolve aged "$newest" >/dev/null; then echo "  the exact pin resolved"; exit 1; fi
echo "  exact pin $newest: $(grep -m1 -iE 'could not be resolved|not found|no matching' out.txt)"
EOS
    ;;

  metrics)
    echo "  withheld, by cache, what and mode:"
    metrics | grep '^cachedaddy_min_age_withheld_total' | sed 's/^/    /'
    on_server "$E2E_UNIT" <<'EOF'
journalctl -u "$1" -o cat --no-pager | grep '^{' |
  jq -r 'select(.fields.message? // "" | startswith("min_age")) | "    \(.fields.message) \(.fields.cache // "") \(.fields.package // "") \(.fields.held // "")"' |
  sort | uniq -c | sort -rn | head -20
EOF
    check $? "min_age: metrics and logs read"
    ;;

  stop)
    on_server "$E2E_UNIT" "$DATA" <<'EOF'
set -eu
unit=$1 data=$2
sudo systemctl disable --now -q "$unit"
if sudo test -d "$data"; then sudo rm -r -- "$data"; fi
echo "  stopped and disabled $unit, deleted $data"
EOF
    uninstall_unit "$E2E_UNIT"
    check $? "min-age: $E2E_UNIT uninstalled (unit file, configuration, binary, data, user)"
    ;;

  *) echo "unknown step $step" >&2; exit 2 ;;
  esac
done
