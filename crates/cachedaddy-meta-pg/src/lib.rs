//! The PostgreSQL metadata store, shared by replicas: `type = "postgres"`.
//!
//! The tables (`migrations/`, and docs/design.md) live in one schema of one database: entries,
//! blob records with their reference counts, the per-cache counts behind `cache_size`, sharded
//! size counters, the coordinator's lease table, state documents (ACME), the stats history and the
//! request budgets the replicas count together. Each [`MetadataStore`] call is one transaction,
//! so every count changes with the rows it describes or not at all, whichever replica makes the
//! call (`src/store/mod.rs` says how the locking keeps counts exact under concurrent writers).
//!
//! **Versions (R49).** Schema changes are `sqlx::migrate!` migrations, run when a store opens;
//! the `meta` table records the schema version, and a store of a newer version than this build's
//! is refused with what to do. PostgreSQL's own on-disk format is PostgreSQL's (`pg_upgrade`).
//!
//! **The dump** ([`export`], [`import`]) is the one every backend writes
//! (`cachedaddy_api::dump`), so `cachedaddy meta export` and `import` move metadata between redb
//! and PostgreSQL both ways.

mod config;
mod dump;
mod paged;
mod store;
#[cfg(feature = "testing")]
pub mod testing;

use std::error::Error as StdError;
use std::fmt::Write as _;
use std::sync::Arc;

use cachedaddy_api::{self as api, BoxFuture, Error, MetadataStore, Result};
use sqlx::migrate::{MigrateError, Migrator};
use sqlx::{AssertSqlSafe, PgPool};

pub use config::{Connection, DEFAULT_SCHEMA, Pool, RawConnection, Tls};
pub use dump::{export, export_from, import, import_into};
pub use store::{PgMetadataStore, check_counts, retried};

/// The configuration of `[metadata] type = "postgres"`: the connection.
pub type Config = Connection;

/// This build's schema version: the number of its last migration. A store migrated further, by a
/// newer build, is refused.
pub const SCHEMA_VERSION: i64 = 5;

/// The migrations, embedded at build time.
pub static MIGRATOR: Migrator = sqlx::migrate!();

/// The factory of `type = "postgres"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn MetadataStore;
    type Config = Config;
    const TYPE: &'static str = "postgres";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn MetadataStore>>> {
        Box::pin(async move { Ok(Arc::new(PgMetadataStore::open(&config).await?) as Arc<_>) })
    }
}

/// Opens a pool on the store `connection` names and brings its schema to this build's version:
/// the schema is created if absent, a newer version refused, then the migrations run (one replica
/// at a time: sqlx holds an advisory lock while it migrates). The coordinator opens its pool with
/// this too, since the lease table is part of the schema.
///
/// # Errors
///
/// [`Error::Unavailable`] if the server cannot be reached; [`Error::Invalid`] for a store of a
/// newer schema version; otherwise the server's error.
pub async fn connect(connection: &Connection) -> Result<PgPool> {
    let pool = connection.pool().await?;
    prepare(&pool, &connection.schema).await?;
    Ok(pool)
}

async fn schema_exists(pool: &PgPool, schema: &str) -> Result<bool> {
    sqlx::query_scalar("select exists (select 1 from pg_namespace where nspname = $1)")
        .bind(schema)
        .fetch_one(pool)
        .await
        .map_err(db)
}

async fn prepare(pool: &PgPool, schema: &str) -> Result<()> {
    if !schema_exists(pool, schema).await? {
        // The name is checked to be lowercase letters, digits and `_`, so it needs no escaping.
        let created = sqlx::query(AssertSqlSafe(format!(
            "create schema if not exists \"{schema}\""
        )))
        .execute(pool)
        .await;
        // Two replicas creating it at once: one of them fails, and finds it made.
        if let Err(error) = created
            && !schema_exists(pool, schema).await?
        {
            return Err(db(error));
        }
    }
    let recorded: Option<i64> =
        if sqlx::query_scalar::<_, Option<String>>("select to_regclass('meta')::text")
            .fetch_one(pool)
            .await
            .map_err(db)?
            .is_some()
        {
            sqlx::query_scalar("select value from meta where name = 'schema'")
                .fetch_optional(pool)
                .await
                .map_err(db)?
        } else {
            None
        };
    if let Some(version) = recorded.filter(|v| *v > SCHEMA_VERSION) {
        return Err(version_error(schema, version));
    }
    MIGRATOR.run(pool).await.map_err(|error| match error {
        MigrateError::VersionMissing(version) => version_error(schema, version),
        error => Error::Other(Box::new(error)),
    })
}

fn version_error(schema: &str, version: i64) -> Error {
    Error::Invalid(format!(
        "the metadata store in schema {schema} has schema version {version}, and this build \
         reads schema version {SCHEMA_VERSION}: run the build that migrated it, or export it with \
         that build (`cachedaddy meta export`) and import the dump with this one into another \
         schema (`cachedaddy meta import`)"
    ))
}

/// A PostgreSQL error as the plugin error: the server unreachable, or no connection free within
/// the pool's timeout, is [`Error::Unavailable`]; the rest keeps sqlx's error as its source.
pub(crate) fn db(error: sqlx::Error) -> Error {
    match error {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => Error::Unavailable(chain(&error)),
        error => Error::Other(Box::new(error)),
    }
}

/// An error with every cause in its chain, `: `-separated.
pub(crate) fn chain(error: &dyn StdError) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let said = cause.to_string();
        if !text.contains(&said) {
            let _ = write!(text, ": {said}");
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{MIGRATOR, SCHEMA_VERSION};

    #[test]
    fn the_schema_version_is_the_last_migration() {
        let last = MIGRATOR.iter().map(|m| m.version).max();
        assert_eq!(last, Some(SCHEMA_VERSION));
    }
}
