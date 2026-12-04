//! The connection settings of `[metadata] type = "postgres"`, which the PostgreSQL coordinator
//! (`[coordination] type = "postgres"`) shares, and the pool they open.

use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use cachedaddy_api::{Error, HumanDuration, Result, Secret};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};

/// How the connection is encrypted and the server checked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tls {
    /// TLS, with the server's certificate checked against the trusted roots and its name against
    /// `host` (the default).
    #[default]
    VerifyFull,
    /// TLS, with the certificate checked against the trusted roots but not its name.
    VerifyCa,
    /// TLS without checking the certificate (encrypted, not authenticated); with a `ca_file`,
    /// PostgreSQL's rule makes it `verify-ca`.
    Require,
    /// No TLS: the password and every query in the clear.
    Disable,
}

impl Tls {
    fn mode(self) -> PgSslMode {
        match self {
            Self::VerifyFull => PgSslMode::VerifyFull,
            Self::VerifyCa => PgSslMode::VerifyCa,
            Self::Require => PgSslMode::Require,
            Self::Disable => PgSslMode::Disable,
        }
    }
}

/// The pool of connections a store (or the coordinator) keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Pool {
    /// The most connections open at once (default 16).
    pub max_connections: u32,
    /// Connections kept open even when idle (default 0).
    pub min_connections: u32,
    /// How long a call waits for a connection, a new one included, before it fails (default
    /// `10s`).
    pub acquire_timeout: HumanDuration,
    /// An idle connection is closed after this (default `10m`).
    pub idle_timeout: HumanDuration,
    /// A connection is closed and replaced after this, so none outlives a failover or a
    /// credential rotation for long (default `30m`).
    pub max_lifetime: HumanDuration,
    /// The longest any one statement may run (`statement_timeout`, default `30s`).
    pub statement_timeout: HumanDuration,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            max_connections: 16,
            min_connections: 0,
            acquire_timeout: HumanDuration(Duration::from_secs(10)),
            idle_timeout: HumanDuration(Duration::from_mins(10)),
            max_lifetime: HumanDuration(Duration::from_mins(30)),
            statement_timeout: HumanDuration(Duration::from_secs(30)),
        }
    }
}

/// Where the store is and how to reach it.
///
/// Either `url` (a `postgres://user:password@host:port/database` URL, a secret as a whole) or the
/// separate keys. Every connection key left out is taken from PostgreSQL's own environment
/// variables, as libpq does (`PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`,
/// `PGDATABASE`, `PGAPPNAME`), then from `~/.pgpass`, then libpq's defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Connection {
    /// The whole connection as a URL; a secret, since it usually holds the password. It must not
    /// carry `sslmode`: `tls` says that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<Secret>,
    /// The server's name: what is connected to, and what its certificate must name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The server's address, connected to instead of resolving `host` (whose name the
    /// certificate is still checked for).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostaddr: Option<IpAddr>,
    /// The server's port (5432 when absent here and in the environment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The role to log in as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Its password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<Secret>,
    /// The database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The schema the tables live in, created if absent (default `cachedaddy`). Several stores
    /// can share a database under different schemas.
    pub schema: String,
    /// TLS (default `verify-full`).
    pub tls: Tls,
    /// A PEM file of CA certificates trusted besides the built-in Mozilla roots, for a private
    /// server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// The pool.
    pub pool: Pool,
}

/// The connection keys, before they are checked: what a section that adds keys of its own to
/// the connection's (the coordinator's) reads them into, as struct fields, before
/// `Connection::try_from` checks them.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(missing_docs, reason = "each is the Connection field of the same name")]
pub struct RawConnection {
    pub url: Option<Secret>,
    pub host: Option<String>,
    pub hostaddr: Option<IpAddr>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<Secret>,
    pub database: Option<String>,
    pub schema: Option<String>,
    #[serde(default)]
    pub tls: Tls,
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub pool: Pool,
}

/// The schema when none is given.
pub const DEFAULT_SCHEMA: &str = "cachedaddy";

impl TryFrom<RawConnection> for Connection {
    type Error = String;

    fn try_from(raw: RawConnection) -> Result<Self, String> {
        if let Some(url) = &raw.url {
            let named = [
                ("host", raw.host.is_some()),
                ("hostaddr", raw.hostaddr.is_some()),
                ("port", raw.port.is_some()),
                ("user", raw.user.is_some()),
                ("password", raw.password.is_some()),
                ("database", raw.database.is_some()),
            ];
            if let Some((key, _)) = named.iter().find(|(_, set)| *set) {
                return Err(format!(
                    "url and {key} both name the connection: give the URL, or the keys"
                ));
            }
            check_url(url.expose())?;
        }
        let schema = raw.schema.unwrap_or_else(|| DEFAULT_SCHEMA.to_owned());
        check_schema(&schema)?;
        let pool = raw.pool;
        if pool.max_connections == 0 {
            return Err("pool.max_connections must be at least 1".to_owned());
        }
        if pool.min_connections > pool.max_connections {
            return Err("pool.min_connections is more than pool.max_connections".to_owned());
        }
        for (key, value) in [
            ("acquire_timeout", pool.acquire_timeout),
            ("idle_timeout", pool.idle_timeout),
            ("max_lifetime", pool.max_lifetime),
            ("statement_timeout", pool.statement_timeout),
        ] {
            if value.0.is_zero() {
                return Err(format!("pool.{key} must be longer than 0ms"));
            }
        }
        Ok(Self {
            url: raw.url,
            host: raw.host,
            hostaddr: raw.hostaddr,
            port: raw.port,
            user: raw.user,
            password: raw.password,
            database: raw.database,
            schema,
            tls: raw.tls,
            ca_file: raw.ca_file,
            pool,
        })
    }
}

/// A URL is parsed when the configuration is loaded, so a bad one is a configuration error;
/// what it says is never printed, since it may hold the password.
fn check_url(url: &str) -> Result<(), String> {
    if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
        return Err("url must start with postgres:// or postgresql://".to_owned());
    }
    if url
        .split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|pair| pair.starts_with("sslmode=")))
    {
        return Err("url must not set sslmode: set tls instead".to_owned());
    }
    PgConnectOptions::from_str(url)
        .map(drop)
        .map_err(|_| "url is not a PostgreSQL connection URL".to_owned())
}

/// A schema name used unquoted-safe: lowercase letters, digits and `_`, not starting with a digit
/// nor `pg_`, at most 63 bytes (PostgreSQL's limit).
fn check_schema(schema: &str) -> Result<(), String> {
    let valid = !schema.is_empty()
        && schema.len() <= 63
        && schema
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !schema.as_bytes()[0].is_ascii_digit()
        && !schema.starts_with("pg_");
    if valid {
        Ok(())
    } else {
        Err(format!(
            "schema {schema:?} is not a schema name: 1 to 63 of a-z, 0-9 and _, not starting with a digit or pg_"
        ))
    }
}

impl Connection {
    /// The connection settings sqlx opens with.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a URL sqlx refuses (already checked when the configuration was
    /// loaded).
    pub fn options(&self) -> Result<PgConnectOptions> {
        let mut options = match &self.url {
            Some(url) => PgConnectOptions::from_str(url.expose())
                .map_err(|_| Error::Invalid("url is not a PostgreSQL connection URL".to_owned()))?,
            None => PgConnectOptions::new(),
        };
        if let Some(host) = &self.host {
            options = options.host(host);
        }
        if let Some(hostaddr) = self.hostaddr {
            options = options.hostaddr(hostaddr);
        }
        if let Some(port) = self.port {
            options = options.port(port);
        }
        if let Some(user) = &self.user {
            options = options.username(user);
        }
        if let Some(password) = &self.password {
            options = options.password(password.expose());
        }
        if let Some(database) = &self.database {
            options = options.database(database);
        }
        options = options.ssl_mode(self.tls.mode());
        if let Some(ca_file) = &self.ca_file {
            options = options.ssl_root_cert(ca_file);
        }
        if options.get_application_name().is_none() {
            options = options.application_name("cachedaddy");
        }
        // Every session: the store's schema alone on the search path, READ COMMITTED whatever
        // the server's default (the locking in `store/mod.rs` is designed for it), and a bound on
        // every statement.
        Ok(options.options([
            ("search_path", self.schema.clone()),
            ("default_transaction_isolation", "read committed".to_owned()),
            (
                "statement_timeout",
                format!("{}ms", self.pool.statement_timeout.0.as_millis()),
            ),
        ]))
    }

    /// Opens a pool. Connects once, so a server that cannot be reached, or refuses the
    /// credentials or the certificate, fails here.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] with the cause.
    pub async fn pool(&self) -> Result<PgPool> {
        let options = self.options()?;
        PgPoolOptions::new()
            .max_connections(self.pool.max_connections)
            .min_connections(self.pool.min_connections)
            .acquire_timeout(self.pool.acquire_timeout.0)
            .idle_timeout(self.pool.idle_timeout.0)
            .max_lifetime(self.pool.max_lifetime.0)
            .connect_with(options)
            .await
            .map_err(|error| {
                Error::Unavailable(format!(
                    "cannot connect to PostgreSQL{}: {}",
                    self.target(),
                    crate::chain(&error)
                ))
            })
    }

    /// Where the connection goes, for messages: never the URL, which may hold the password.
    #[must_use]
    pub fn target(&self) -> String {
        match (&self.url, &self.host, self.hostaddr) {
            (Some(_), ..) => " (at the configured url)".to_owned(),
            (None, Some(host), _) => format!(" at {host}"),
            (None, None, Some(address)) => format!(" at {address}"),
            (None, None, None) => String::new(),
        }
    }
}

impl<'de> Deserialize<'de> for Connection {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawConnection::deserialize(deserializer)?;
        Self::try_from(raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Connection, String> {
        toml::from_str::<Connection>(text).map_err(|error| error.message().to_owned())
    }

    #[test]
    fn defaults_and_redaction() {
        let connection = parse("host = 'db'\npassword = 'hunter2'").unwrap();
        assert_eq!(connection.schema, "cachedaddy");
        assert_eq!(connection.tls, Tls::VerifyFull);
        assert_eq!(connection.pool, Pool::default());
        let printed = toml::to_string(&connection).unwrap();
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("password = \"<redacted>\""), "{printed}");
        let url = parse("url = 'postgres://u:hunter2@db/x'").unwrap();
        let printed = toml::to_string(&url).unwrap();
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(!format!("{url:?}").contains("hunter2"));
    }

    #[test]
    fn mistakes_are_refused() {
        for (text, expected) in [
            (
                "url = 'postgres://u:p@db/x'\nhost = 'db'",
                "url and host both name the connection",
            ),
            ("url = 'mysql://db/x'", "must start with postgres://"),
            (
                "url = 'postgres://db/x?sslmode=disable'",
                "must not set sslmode",
            ),
            ("schema = 'Bad'", "not a schema name"),
            ("schema = 'pg_x'", "not a schema name"),
            ("schema = '1x'", "not a schema name"),
            ("pool = { max_connections = 0 }", "at least 1"),
            (
                "pool = { min_connections = 5, max_connections = 2 }",
                "more than",
            ),
            ("pool = { statement_timeout = '0ms' }", "longer than 0ms"),
            ("tls = 'prefer'", "unknown variant"),
            ("hots = 'db'", "unknown field"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(expected), "{text}: {error}");
            assert!(!error.contains("p@db"), "{error}");
        }
    }

    #[test]
    fn the_session_settings_are_sent() {
        let connection = parse("host = 'db'\nschema = 'cache_1'").unwrap();
        let options = connection.options().unwrap();
        let sent = options.get_options().unwrap();
        assert!(sent.contains("search_path=cache_1"), "{sent}");
        assert!(sent.contains("statement_timeout=30000ms"), "{sent}");
        assert!(
            sent.contains("default_transaction_isolation=read\\ committed"),
            "{sent}"
        );
        assert_eq!(options.get_host(), "db");
        assert!(matches!(options.get_ssl_mode(), PgSslMode::VerifyFull));
    }

    #[test]
    fn an_ipv6_server_is_reached_by_its_address() {
        // In a URL the address is bracketed (sqlx connects to it without the brackets, and
        // names it so to TLS); as `host` it is written bare.
        for text in [
            "url = 'postgres://cachedaddy@[2001:db8::5]:5433/cache'",
            "host = '2001:db8::5'\nport = 5433",
        ] {
            let options = parse(text).unwrap().options().unwrap();
            assert_eq!(
                options.get_host().trim_matches(['[', ']']),
                "2001:db8::5",
                "{text}"
            );
            assert_eq!(options.get_port(), 5433, "{text}");
        }
        assert!(parse("host = 'db.example.org'\nhostaddr = '2001:db8::5'").is_ok());
    }
}
