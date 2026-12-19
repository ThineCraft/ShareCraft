//! The connection pool and migrations.

use std::fmt;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const MAX_CONNECTIONS: u32 = 10;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// A database failure.
///
/// Carries the underlying error as text, so callers do not depend on the database library used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DbError(String);

impl DbError {
    /// A database failure described by `cause`.
    pub fn new(cause: impl fmt::Display) -> Self {
        DbError(cause.to_string())
    }

    /// Whether PostgreSQL gave up waiting for a lock (`lock_timeout`), so the work can be tried
    /// again later.
    #[must_use]
    pub fn is_lock_timeout(&self) -> bool {
        self.0.contains("lock timeout")
    }
}

impl From<sqlx::Error> for DbError {
    fn from(e: sqlx::Error) -> Self {
        DbError::new(e)
    }
}

impl From<sqlx::migrate::MigrateError> for DbError {
    fn from(e: sqlx::migrate::MigrateError) -> Self {
        DbError::new(e)
    }
}

/// A pool of connections to the database. Cloning shares the pool.
#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl fmt::Debug for Db {
    /// Prints no connection details: the URL holds the password.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Connects to the database at `url`, with at most ten connections.
    pub async fn connect(url: &str) -> Result<Db, DbError> {
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect(url)
            .await?;
        crate::accounts::warm_up().await?;
        Ok(Db { pool })
    }

    /// Brings the schema up to date.
    pub async fn migrate(&self) -> Result<(), DbError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    /// The underlying pool, for the queries in this crate.
    #[cfg_attr(not(feature = "test-support"), allow(dead_code))]
    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[cfg(feature = "test-support")]
impl Db {
    /// Brings the schema up to migration `version` and no further, for testing an upgrade.
    pub async fn migrate_to(&self, version: i64) -> Result<(), DbError> {
        sqlx::migrate!("./migrations")
            .run_to(version, &self.pool)
            .await?;
        Ok(())
    }

    /// The underlying pool, for tests that inspect the database directly.
    pub fn test_pool(&self) -> &PgPool {
        &self.pool
    }
}
