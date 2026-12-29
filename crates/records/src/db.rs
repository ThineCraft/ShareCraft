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
pub struct DbError(String, Option<String>, bool);

impl DbError {
    /// A database failure described by `cause`.
    pub fn new(cause: impl fmt::Display) -> Self {
        DbError(cause.to_string(), None, false)
    }

    /// Whether the failure is of the kind that goes away by itself and the work can be tried
    /// again: a lock timeout, a deadlock (40P01), a serialization failure (40001), or a pool or
    /// connection that was busy or closed.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.2 || matches!(self.1.as_deref(), Some("55P03" | "40P01" | "40001"))
    }

    /// Whether a unique index or constraint refused a value (23505).
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        self.1.as_deref() == Some("23505")
    }
}

impl From<sqlx::Error> for DbError {
    fn from(e: sqlx::Error) -> Self {
        let code = e
            .as_database_error()
            .and_then(|error| error.code())
            .map(|code| code.into_owned());
        let transient = matches!(
            e,
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_)
        );
        DbError(e.to_string(), code, transient)
    }
}

impl From<sqlx::migrate::MigrateError> for DbError {
    fn from(e: sqlx::migrate::MigrateError) -> Self {
        DbError::new(e)
    }
}

/// What [`Db::facts`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseFacts {
    /// `server_version_num`, for example 180001 for PostgreSQL 18.1.
    pub version_num: i32,
    /// The tables, views and foreign tables in the `public` schema, by name.
    pub tables: Vec<String>,
    /// Whether the account may create tables in `public`.
    pub can_create: bool,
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

    /// What `sharecraft-server setup` checks before using a database: the server's version, the
    /// tables and views in the `public` schema, and whether this account may create tables
    /// there.
    pub async fn facts(&self) -> Result<DatabaseFacts, DbError> {
        let version_num: i32 =
            sqlx::query_scalar("select current_setting('server_version_num')::int")
                .fetch_one(&self.pool)
                .await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "select c.relname::text from pg_class c \
             join pg_namespace n on n.oid = c.relnamespace \
             where n.nspname = 'public' and c.relkind in ('r', 'p', 'v', 'm', 'f') \
             order by c.relname",
        )
        .fetch_all(&self.pool)
        .await?;
        let can_create: bool = sqlx::query_scalar(
            "select coalesce((select has_schema_privilege(current_user, 'public', 'CREATE') \
             where exists (select 1 from pg_namespace where nspname = 'public')), false)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(DatabaseFacts {
            version_num,
            tables,
            can_create,
        })
    }

    /// Makes the login role `name` with `password` and the database `name` it owns, signed in
    /// to the PostgreSQL at 127.0.0.1:`port` as `superuser`: for `sharecraft-server setup
    /// --database own`, on the cluster it has just made. The server logs neither statement, even
    /// if one fails.
    ///
    /// # Errors
    /// If `name` is not a lower-case letter then lower-case letters, digits and `_`, or
    /// `password` is not letters and digits (both are written into the statements), or the server
    /// refuses. No message holds either password.
    pub async fn create_owned_database(
        port: u16,
        superuser: &str,
        superuser_password: &str,
        name: &str,
        password: &str,
    ) -> Result<(), DbError> {
        use sqlx::Connection;
        use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};

        let plain_name = name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !plain_name {
            return Err(DbError::new(
                "the database name must be lower-case letters, digits and _",
            ));
        }
        if password.is_empty() || !password.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(DbError::new(
                "the database password must be letters and digits",
            ));
        }
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(port)
            .username(superuser)
            .password(superuser_password)
            .database("postgres")
            .ssl_mode(PgSslMode::Disable);
        let mut connection = PgConnection::connect_with(&options).await?;
        // Each on its own: CREATE DATABASE may not run inside a transaction.
        for statement in [
            "set log_statement = 'none'".to_owned(),
            "set log_min_error_statement = panic".to_owned(),
            format!("create role {name} login password '{password}'"),
            format!("create database {name} owner {name} encoding 'UTF8' template template0"),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&mut connection)
                .await?;
        }
        connection.close().await?;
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
