//! What the PostgreSQL tests share (this crate's and the coordinator's): the server they run
//! against, named by the environment, and a schema of each test's own, dropped when it ends.
//!
//! They need a real PostgreSQL server, so they run only where `CACHEDADDY_TEST_PG=1` is set (CI,
//! which starts one, and the test VMs), and skip with a message elsewhere:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `CACHEDADDY_TEST_PG` | `1` to run them |
//! | `PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE` | the server and the role, as libpq reads them; the role needs `CREATE` on the database |
//! | `CACHEDADDY_TEST_PG_TLS` | the `tls` setting, default `verify-full` |
//! | `CACHEDADDY_TEST_PG_CA_FILE` | the `ca_file` setting, if the server's certificate needs one |

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::{AssertSqlSafe, Connection as _, PgConnection};

use crate::{Connection, Pool, Tls};

/// Why the tests are skipped, or `None` if they run here.
#[must_use]
pub fn skip() -> Option<String> {
    (std::env::var("CACHEDADDY_TEST_PG").as_deref() != Ok("1")).then(|| {
        "needs a PostgreSQL server: set CACHEDADDY_TEST_PG=1 and libpq's PGHOST, PGUSER, PGPASSWORD and PGDATABASE (CI and the test VMs do; see cachedaddy-meta-pg's src/testing.rs)".to_owned()
    })
}

/// A schema of one test's own, dropped with everything in it when this is dropped.
#[derive(Debug)]
pub struct Scratch {
    /// Its name.
    pub schema: String,
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

impl Scratch {
    /// A fresh schema name (the schema itself is made when a store first opens it).
    #[must_use]
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let micros = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
            % 1_000_000_000_000;
        Self {
            schema: format!(
                "test_{}_{micros}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ),
        }
    }

    /// The connection to this schema, from the environment, with a small pool.
    ///
    /// # Panics
    ///
    /// If `CACHEDADDY_TEST_PG_TLS` is not a `tls` setting.
    #[must_use]
    pub fn connection(&self) -> Connection {
        let tls = match std::env::var("CACHEDADDY_TEST_PG_TLS").as_deref() {
            Err(_) | Ok("verify-full") => Tls::VerifyFull,
            Ok("verify-ca") => Tls::VerifyCa,
            Ok("require") => Tls::Require,
            Ok("disable") => Tls::Disable,
            Ok(other) => panic!("CACHEDADDY_TEST_PG_TLS={other} is not a tls setting"),
        };
        Connection {
            url: None,
            host: None,
            hostaddr: None,
            port: None,
            user: None,
            password: None,
            database: None,
            schema: self.schema.clone(),
            tls,
            ca_file: std::env::var_os("CACHEDADDY_TEST_PG_CA_FILE").map(PathBuf::from),
            pool: Pool {
                max_connections: 6,
                ..Pool::default()
            },
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if skip().is_some() {
            return;
        }
        let connection = self.connection();
        let schema = self.schema.clone();
        // A thread of its own, since a test's runtime may be the one dropping this.
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(async move {
                let options = connection.options().map_err(|error| error.to_string())?;
                let mut conn = PgConnection::connect_with(&options)
                    .await
                    .map_err(|error| error.to_string())?;
                sqlx::query(AssertSqlSafe(format!(
                    "drop schema if exists \"{schema}\" cascade"
                )))
                .execute(&mut conn)
                .await
                .map_err(|error| error.to_string())?;
                conn.close().await.map_err(|error| error.to_string())
            })
        })
        .join();
        match dropped {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("cannot drop the test schema {}: {error}", self.schema),
            Err(_) => eprintln!("dropping the test schema {} panicked", self.schema),
        }
    }
}
