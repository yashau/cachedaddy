//! The PostgreSQL coordinator: `[coordination] type = "postgres"`. Leases in a table (`leases`,
//! in the metadata store's schema), so concurrent misses on several replicas make one upstream
//! fetch (R26).
//!
//! A table rather than advisory locks, because an advisory lock belongs to one session, and a
//! pooled connection is not one fetch's. Every decision is one statement, judged by the database's
//! clock (`clock_timestamp()`), never a replica's:
//!
//! - **acquire** inserts the key's row, or takes over a row whose `expires_at` has passed, with a
//!   new fencing token from the `lease_tokens` sequence; a live row is reported as held, with its
//!   owner;
//! - **renew** moves `expires_at` on for the row with the lease's key *and token*;
//! - **release** deletes the row with the lease's key and token.
//!
//! The token is what makes a lost lease harmless: once a lapsed lease is taken over, the row has a
//! larger token, so the old holder's renewal finds nothing (it learns it lost) and its release
//! deletes nothing. A lease that lapsed but that nobody took over still has its token, and is
//! renewed. What a holder is told about expiry is a duration, converted to its own clock when the
//! answer arrives, so a replica's clock skew only moves when it renews, never who holds a lease.

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    self as api, Acquired, BoxFuture, Coordinator, Digest, Error, HumanDuration, Lease, LeaseKey,
    Result, Secret,
};
use cachedaddy_meta_pg::{Connection, Pool, RawConnection, Tls, connect};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// The configuration of `[coordination] type = "postgres"`: the connection keys of
/// `[metadata] type = "postgres"` (normally the same database and schema), and these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Config {
    /// How long a lease lasts unless renewed (default `30s`, at least `1s`); a fetch renews it
    /// every third of what is left.
    pub lease: HumanDuration,
    /// What other replicas are told holds a lease: with `[internal]`, which sets it, this
    /// replica's internal endpoint (`http://host:port`), which they stream its fetches from;
    /// otherwise a name for the logs, by default its host name and process id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The connection.
    #[serde(flatten)]
    pub connection: Connection,
}

impl<'de> Deserialize<'de> for Config {
    /// The section's own keys and the connection's, read as one struct's fields (not as a map,
    /// so a `<key>_file` the binary reads secrets from is told apart from `ca_file`, a path).
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            lease: Option<HumanDuration>,
            owner: Option<String>,
            url: Option<Secret>,
            host: Option<String>,
            hostaddr: Option<IpAddr>,
            port: Option<u16>,
            user: Option<String>,
            password: Option<Secret>,
            database: Option<String>,
            schema: Option<String>,
            #[serde(default)]
            tls: Tls,
            ca_file: Option<PathBuf>,
            #[serde(default)]
            pool: Pool,
        }

        let raw = Raw::deserialize(deserializer)?;
        let connection = Connection::try_from(RawConnection {
            url: raw.url,
            host: raw.host,
            hostaddr: raw.hostaddr,
            port: raw.port,
            user: raw.user,
            password: raw.password,
            database: raw.database,
            schema: raw.schema,
            tls: raw.tls,
            ca_file: raw.ca_file,
            pool: raw.pool,
        })
        .map_err(D::Error::custom)?;
        let lease = raw.lease.unwrap_or(HumanDuration(DEFAULT_LEASE));
        if lease.0 < Duration::from_secs(1) {
            return Err(D::Error::custom("lease must be at least 1s"));
        }
        if raw.owner.as_deref().is_some_and(str::is_empty) {
            return Err(D::Error::custom("owner must not be empty"));
        }
        Ok(Self {
            lease,
            owner: raw.owner,
            connection,
        })
    }
}

/// The lease when none is configured: the in-process coordinator's.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(30);

/// The factory of `type = "postgres"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn Coordinator;
    type Config = Config;
    const TYPE: &'static str = "postgres";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn Coordinator>>> {
        Box::pin(async move { Ok(Arc::new(PgCoordinator::open(&config).await?) as Arc<_>) })
    }
}

/// Leases in PostgreSQL.
pub struct PgCoordinator {
    pool: PgPool,
    lease: Duration,
    owner: String,
    holder: String,
}

impl fmt::Debug for PgCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgCoordinator")
            .field("owner", &self.owner)
            .field("holder", &self.holder)
            .finish_non_exhaustive()
    }
}

/// Leases that lapsed this long ago are deleted when a coordinator starts: their holders are
/// gone, and a lapsed lease nobody took over is otherwise kept for its holder to renew.
const STALE: &str = "1 hour";

impl PgCoordinator {
    /// Connects (and creates or migrates the schema, as the metadata store does), and deletes
    /// leases that lapsed long ago.
    ///
    /// # Errors
    ///
    /// As `cachedaddy_meta_pg::connect`.
    pub async fn open(config: &Config) -> Result<Self> {
        let pool = connect(&config.connection).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "delete from leases where expires_at < clock_timestamp() - interval '{STALE}'"
        )))
        .execute(&pool)
        .await
        .map_err(db)?;
        let holder = holder();
        Ok(Self {
            pool,
            lease: config.lease.0,
            owner: config.owner.clone().unwrap_or_else(|| holder.clone()),
            holder,
        })
    }
}

/// This process: its host name, process id and start time, unique per start.
fn holder() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown-host".to_owned());
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    format!("{host} (pid {}, started {started})", std::process::id())
}

fn db(error: sqlx::Error) -> Error {
    match error {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => Error::Unavailable(error.to_string()),
        error => Error::Other(Box::new(error)),
    }
}

/// A key's columns: a fetch's cache, key and part (-1 for the whole entry); the other leases
/// under the cache `""`, which no cache can be named: `blob/<hex>`, `read/<hex>` with the reader
/// as the part, and `sweep`.
fn columns(key: &LeaseKey) -> Result<(&str, String, i64)> {
    let part = |n: u64| i64::try_from(n).map_err(|_| Error::Invalid(format!("{n} is too large")));
    Ok(match key {
        LeaseKey::Fetch { entry, part: p } => (
            entry.cache.as_str(),
            entry.key.as_str().to_owned(),
            p.map_or(Ok(-1), part)?,
        ),
        LeaseKey::Blob(digest) => (INTERNAL, format!("blob/{digest}"), -1),
        LeaseKey::Read { digest, reader } => (INTERNAL, format!("read/{digest}"), part(*reader)?),
        LeaseKey::Sweep => (INTERNAL, "sweep".to_owned(), -1),
    })
}

/// The `cache` column of the leases that are not a fetch's.
const INTERNAL: &str = "";

/// A token as stored.
fn token(stored: i64) -> Result<u64> {
    u64::try_from(stored).map_err(|_| Error::Other("a lease token is negative".into()))
}

/// When a lease lapses on this replica's monotonic clock, given what the database says is left of
/// it: never the wall clock, which can be stepped back (see [`Lease::expires_at`]).
fn expires_at(left_micros: i64) -> Instant {
    Instant::now() + Duration::from_micros(u64::try_from(left_micros).unwrap_or(0))
}

impl Coordinator for PgCoordinator {
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>> {
        Box::pin(async move {
            let (cache, k, part) = columns(&key)?;
            // A row released between the two statements is tried again; twice is plenty.
            for _ in 0..3 {
                let granted: Option<(i64, i64)> = sqlx::query_as(
                    "insert into leases as l (cache, key, part, token, owner, holder, expires_at) \
                     values ($1, $2, $3, nextval('lease_tokens'), $4, $5, \
                             clock_timestamp() + $6::float8 * interval '1 second') \
                     on conflict (cache, key, part) do update \
                       set token = excluded.token, owner = excluded.owner, \
                           holder = excluded.holder, expires_at = excluded.expires_at \
                       where l.expires_at <= clock_timestamp() \
                     returning token, \
                       (extract(epoch from expires_at - clock_timestamp()) * 1000000)::bigint",
                )
                .bind(cache)
                .bind(&k)
                .bind(part)
                .bind(&self.owner)
                .bind(&self.holder)
                .bind(self.lease.as_secs_f64())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
                if let Some((stored, left)) = granted {
                    return Ok(Acquired::Granted(Lease {
                        key,
                        token: token(stored)?,
                        expires_at: expires_at(left),
                    }));
                }
                let owner: Option<String> = sqlx::query_scalar(
                    "select owner from leases where cache = $1 and key = $2 and part = $3",
                )
                .bind(cache)
                .bind(&k)
                .bind(part)
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
                if let Some(owner) = owner {
                    return Ok(Acquired::Held { owner });
                }
            }
            Err(Error::Unavailable(
                "the lease kept being released and taken while it was asked for".to_owned(),
            ))
        })
    }

    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>> {
        Box::pin(async move {
            let (cache, k, part) = columns(&lease.key)?;
            let stored = i64::try_from(lease.token).map_err(|_| {
                Error::Invalid(format!(
                    "token {} is not one this store grants",
                    lease.token
                ))
            })?;
            let left: Option<i64> = sqlx::query_scalar(
                "update leases set expires_at = clock_timestamp() + $5::float8 * interval '1 second' \
                 where cache = $1 and key = $2 and part = $3 and token = $4 \
                 returning (extract(epoch from expires_at - clock_timestamp()) * 1000000)::bigint",
            )
            .bind(cache)
            .bind(&k)
            .bind(part)
            .bind(stored)
            .bind(self.lease.as_secs_f64())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
            Ok(left.map(|left| Lease {
                expires_at: expires_at(left),
                ..lease
            }))
        })
    }

    fn release(&self, lease: Lease) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (cache, k, part) = columns(&lease.key)?;
            let Ok(stored) = i64::try_from(lease.token) else {
                // No lease of ours has it: nothing to release.
                return Ok(());
            };
            sqlx::query(
                "delete from leases where cache = $1 and key = $2 and part = $3 and token = $4",
            )
            .bind(cache)
            .bind(&k)
            .bind(part)
            .bind(stored)
            .execute(&self.pool)
            .await
            .map_err(db)?;
            Ok(())
        })
    }

    fn reading(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move {
            sqlx::query_scalar(
                "select exists (select 1 from leases where cache = $1 and key = $2 \
                 and expires_at > clock_timestamp())",
            )
            .bind(INTERNAL)
            .bind(format!("read/{digest}"))
            .fetch_one(&self.pool)
            .await
            .map_err(db)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|error| error.message().to_owned())
    }

    #[test]
    fn its_keys_and_the_connections() {
        let config =
            parse("host = 'db'\npassword = 'hunter2'\nlease = '10s'\nowner = 'a:1'").unwrap();
        assert_eq!(config.lease, HumanDuration(Duration::from_secs(10)));
        assert_eq!(config.owner.as_deref(), Some("a:1"));
        assert_eq!(config.connection.host.as_deref(), Some("db"));
        let printed = toml::to_string(&config).unwrap();
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("lease = \"10s\""), "{printed}");
        let defaults = parse("").unwrap();
        assert_eq!(defaults.lease, HumanDuration(DEFAULT_LEASE));
        assert_eq!(defaults.connection.schema, "cachedaddy");
    }

    #[test]
    fn mistakes_are_refused() {
        for (text, expected) in [
            ("lease = '500ms'", "at least 1s"),
            ("owner = ''", "must not be empty"),
            ("lease = 'soon'", "duration"),
            ("leese = '1s'", "unknown field"),
            ("schema = 'Bad'", "not a schema name"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }
}
