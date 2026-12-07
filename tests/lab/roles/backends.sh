# shellcheck shell=bash
# The backends host: PostgreSQL (TLS, scram-sha-256) and RustFS (S3 on plain HTTP), each the
# exact release backends/mise.toml pins (checksums in backends/mise.lock), installed by mise
# into /opt/cachedaddy-lab and run as systemd services. Runs as root after versions.sh, with
# backends/mise.toml and mise.lock and the TLS files in $LAB_UPLOAD. Idempotent.
# Arguments: <bucket> <client CIDR>... The secrets arrive in the script itself, on SSH's standard
# input (LAB_PG_PASSWORD, LAB_S3_ACCESS_KEY, LAB_S3_SECRET_KEY), never on a command line.
set -euo pipefail
pw=$LAB_PG_PASSWORD ak=$LAB_S3_ACCESS_KEY sk=$LAB_S3_SECRET_KEY bucket=$1; shift
up=$LAB_UPLOAD opt=/opt/cachedaddy-lab
install -d -m 0755 "$opt" "$opt/backends"
install -m 0644 "$up/mise.toml" "$up/mise.lock" "$opt/backends/"
export MISE_DATA_DIR=$opt/mise MISE_CACHE_DIR=$opt/mise-cache MISE_CONFIG_DIR=$opt/mise-config \
  MISE_TRUSTED_CONFIG_PATHS=$opt/backends MISE_YES=1 MISE_LOCKED=1
cd "$opt/backends"
mise install -q
pgbin=$(mise where github:theseus-rs/postgresql-binaries)/bin
rustfs=$(mise where github:rustfs/rustfs)/rustfs
chmod -R a+rX "$opt"
"$pgbin/postgres" --version
"$rustfs" --version | head -1

# PostgreSQL: a cluster of its own in /srv/postgresql, a system user, TLS with the lab CA's leaf.
id postgres >/dev/null 2>&1 || useradd --system --home-dir /srv/postgresql --shell /usr/sbin/nologin postgres
install -d -m 0700 -o postgres -g postgres /srv/postgresql
pgdata=/srv/postgresql/data
if [ ! -f "$pgdata/PG_VERSION" ]; then
  runuser -u postgres -- "$pgbin/initdb" -D "$pgdata" --auth-local=peer --auth-host=scram-sha-256 \
    --encoding=UTF8 --locale=C.UTF-8 >/dev/null
fi
install -m 0644 -o postgres -g postgres "$up/pg-cert.pem" "$pgdata/server.crt"
install -m 0600 -o postgres -g postgres "$up/pg-key.pem" "$pgdata/server.key"
# Settings in conf.d/, which postgresql.conf includes last: the lab's own, and those a test adds
# for its run (tests/e2e/ipv6.sh's listen addresses).
install -d -m 0700 -o postgres -g postgres "$pgdata/conf.d"
cat >"$pgdata/conf.d/00-lab.conf" <<CONF
listen_addresses = '*'
password_encryption = scram-sha-256
ssl = on
ssl_cert_file = 'server.crt'
ssl_key_file = 'server.key'
max_connections = 300
unix_socket_directories = '/run/postgresql'
CONF
chown postgres:postgres "$pgdata/conf.d/00-lab.conf"
grep -q "^include_dir = 'conf.d'" "$pgdata/postgresql.conf" ||
  echo "include_dir = 'conf.d'" >>"$pgdata/postgresql.conf"
{
  echo "local all postgres peer"
  for cidr in "$@"; do echo "hostssl cachedaddy cachedaddy $cidr scram-sha-256"; done
} >"$pgdata/pg_hba.conf"
chown postgres:postgres "$pgdata/pg_hba.conf"
cat >/etc/systemd/system/lab-postgresql.service <<UNIT
[Unit]
Description=PostgreSQL for the cachedaddy test lab
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=postgres
Group=postgres
RuntimeDirectory=postgresql
RuntimeDirectoryPreserve=yes
ExecStart=$pgbin/postgres -D $pgdata
ExecReload=/bin/kill -HUP \$MAINPID
KillMode=mixed
KillSignal=SIGINT
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable -q lab-postgresql.service
systemctl restart lab-postgresql.service
for _ in $(seq 1 50); do runuser -u postgres -- "$pgbin/pg_isready" -q -h /run/postgresql && break; sleep 0.2; done
runuser -u postgres -- "$pgbin/psql" -h /run/postgresql -X -q -v ON_ERROR_STOP=1 -v pw="$pw" <<'SQL'
SELECT format('CREATE ROLE cachedaddy LOGIN PASSWORD %L', :'pw') WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'cachedaddy') \gexec
SELECT format('ALTER ROLE cachedaddy PASSWORD %L', :'pw') \gexec
SELECT 'CREATE DATABASE cachedaddy OWNER cachedaddy' WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = 'cachedaddy') \gexec
SQL
echo "postgresql: $(runuser -u postgres -- "$pgbin/psql" -h /run/postgresql -XtAc 'show server_version'), :5432, TLS"

# RustFS: S3 on :9000, keys as systemd credentials, one bucket made by the check from the server.
id rustfs >/dev/null 2>&1 || useradd --system --home-dir /srv/rustfs --no-create-home --shell /usr/sbin/nologin rustfs
install -d -m 0750 -o rustfs -g rustfs /srv/rustfs /srv/rustfs/data
install -d -m 0700 /etc/rustfs
(umask 077; printf '%s' "$ak" >/etc/rustfs/access_key; printf '%s' "$sk" >/etc/rustfs/secret_key)
cat >/etc/systemd/system/lab-rustfs.service <<UNIT
[Unit]
Description=RustFS S3 object store for the cachedaddy test lab
After=network-online.target
Wants=network-online.target

[Service]
User=rustfs
Group=rustfs
WorkingDirectory=/srv/rustfs
LoadCredential=access_key:/etc/rustfs/access_key
LoadCredential=secret_key:/etc/rustfs/secret_key
Environment=RUSTFS_VOLUMES=/srv/rustfs/data
Environment=RUSTFS_ADDRESS=:9000
Environment=RUSTFS_CONSOLE_ENABLE=false
Environment=RUSTFS_REGION=us-east-1
Environment=RUSTFS_ACCESS_KEY_FILE=%d/access_key
Environment=RUSTFS_SECRET_KEY_FILE=%d/secret_key
ExecStart=$rustfs server
Restart=on-failure
RestartSec=5
LimitNOFILE=1048576
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/srv/rustfs

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable -q lab-rustfs.service
systemctl restart lab-rustfs.service
for _ in $(seq 1 60); do curl -fs -o /dev/null http://127.0.0.1:9000/health && break; sleep 0.5; done
curl -fsS -o /dev/null http://127.0.0.1:9000/health
echo "rustfs: $("$rustfs" --version | head -1), :9000, bucket $bucket (made from the server)"

# RustFS 1.0.6 moves a deleted object's data into .rustfs.sys/tmp/.trash and empties it only
# much later: under a load that writes and evicts tens of GB (tests/load/ci-load.sh's Actions
# saves) the trash filled a 58 GB disk. With LAB_RUSTFS_TRASH_MINUTES, a timer deletes trash
# entries older than that every minute; without, there is no timer.
trash=/srv/rustfs/data/.rustfs.sys/tmp/.trash
if [ -n "${LAB_RUSTFS_TRASH_MINUTES:-}" ]; then
  case $LAB_RUSTFS_TRASH_MINUTES in *[!0-9]*) echo "LAB_RUSTFS_TRASH_MINUTES is not a number" >&2; exit 1 ;; esac
  cat >/etc/systemd/system/lab-rustfs-trash.service <<UNIT
[Unit]
Description=Empty RustFS's trash of entries older than $LAB_RUSTFS_TRASH_MINUTES minutes

[Service]
Type=oneshot
ExecCondition=/usr/bin/test -d $trash
ExecStart=/usr/bin/find $trash -mindepth 1 -maxdepth 1 -mmin +$LAB_RUSTFS_TRASH_MINUTES -exec rm -r --one-file-system -- {} +
UNIT
  cat >/etc/systemd/system/lab-rustfs-trash.timer <<UNIT
[Unit]
Description=Empty RustFS's trash every minute

[Timer]
OnActiveSec=1min
OnUnitActiveSec=1min

[Install]
WantedBy=timers.target
UNIT
  systemctl daemon-reload
  systemctl enable -q --now lab-rustfs-trash.timer
  echo "rustfs: its trash emptied every minute of entries older than $LAB_RUSTFS_TRASH_MINUTES minutes"
elif [ -e /etc/systemd/system/lab-rustfs-trash.timer ]; then
  systemctl disable -q --now lab-rustfs-trash.timer
  rm -f /etc/systemd/system/lab-rustfs-trash.timer /etc/systemd/system/lab-rustfs-trash.service
  systemctl daemon-reload
fi
for f in pg-cert.pem pg-key.pem mise.toml mise.lock; do rm -f -- "$up/$f"; done
