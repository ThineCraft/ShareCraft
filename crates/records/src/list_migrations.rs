//! Database side of type changes: column migrations copied in batches, item flags, and the
//! structure jobs that run a type update list by list.
//!
//! Every write to an item table runs with `set local lock_timeout = '2s'`, so a copy or a flag
//! never queues behind (or in front of) a schema change for longer than that.
//!
//! Column and rule migrations here read and write item tables (`lt_<n>`); a source or target in a
//! repeating group's table is refused. A group flip (`kind = 'group'`, see `flips`) is the one
//! migration that moves values between an item table and a group table.

use serde_json::Value;
use sqlx::{PgConnection, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::list_tables::{safe_column, safe_table};
use crate::{Db, DbError, SqlValue, WriteRefused, item_table};

mod flips;

pub use flips::{FieldMove, FlipField, FlipSpec, GroupFlip, entry_id};

/// Where a migration is in its life. The strings are the `state` column's check values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationState {
    /// Rows are being converted into the new column.
    Copying,
    /// The new column's index is being built.
    Indexing,
    /// The type, views and map are being switched to the new column.
    Switching,
    /// The old column is being dropped.
    Dropping,
    /// Finished.
    Done,
    /// Stopped with an error; see the row's `error`.
    Failed,
}

impl MigrationState {
    /// The stored text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copying => "copying",
            Self::Indexing => "indexing",
            Self::Switching => "switching",
            Self::Dropping => "dropping",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self, DbError> {
        Ok(match value {
            "copying" => Self::Copying,
            "indexing" => Self::Indexing,
            "switching" => Self::Switching,
            "dropping" => Self::Dropping,
            "done" => Self::Done,
            "failed" => Self::Failed,
            other => return Err(DbError::new(format!("unknown migration state {other:?}"))),
        })
    }
}

/// One migration row.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveMigration {
    /// The migration's identifier.
    pub id: Uuid,
    /// The list being migrated.
    pub list_id: Uuid,
    /// The structure job it belongs to, if any.
    pub job_id: Option<Uuid>,
    /// `column`, `group` or `rule`.
    pub kind: String,
    /// The replaced column (or group); for a `rule` row, the column the rule is on.
    pub old_id: Uuid,
    /// The replacing column (or group); equal to `old_id` for a `rule` row.
    pub new_id: Uuid,
    /// A serialized `table_core::convert::ConvertRule`, or `{"rule_kind": ...}` for `rule` rows.
    pub rule: Value,
    /// `{table, physical, group_id}` of the values being read.
    pub source: Value,
    /// `{table, physical, group_id}` of the values being written.
    pub target: Value,
    /// Where the migration is.
    pub state: MigrationState,
    /// The last row id the copy has finished with.
    pub last_id: Option<Uuid>,
    /// Rows the copy has finished with: written plus skipped.
    pub copied: i64,
    /// Rows flagged `unconverted` so far.
    pub unconverted: i64,
    /// Rows to copy, counted when the migration started.
    pub total: i64,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

/// A rule a column can be made to keep on the items it already has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuleKind {
    /// Every item has a value.
    Required,
    /// No two items have the same value.
    Unique,
}

impl RuleKind {
    /// The text stored in a `rule` migration's `rule_kind`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Unique => "unique",
        }
    }

    /// The kind stored as `text`, if it is one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "required" => Some(Self::Required),
            "unique" => Some(Self::Unique),
            _ => None,
        }
    }

    /// The reason an item that breaks the rule is flagged with.
    #[must_use]
    pub fn reason(self) -> FlagReason {
        match self {
            Self::Required => FlagReason::Required,
            Self::Unique => FlagReason::Unique,
        }
    }
}

impl ActiveMigration {
    /// The rule a `rule` migration checks, `None` for any other kind of migration.
    #[must_use]
    pub fn rule_kind(&self) -> Option<RuleKind> {
        if self.kind != "rule" {
            return None;
        }
        self.rule
            .get("rule_kind")
            .and_then(Value::as_str)
            .and_then(RuleKind::parse)
    }

    /// Whether a save still writes both the old and the new column: the migration has not
    /// switched, and has not stopped.
    #[must_use]
    pub fn writes_both(&self) -> bool {
        matches!(
            self.state,
            MigrationState::Copying | MigrationState::Indexing | MigrationState::Switching
        )
    }
}

/// A migration to start.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMigration {
    /// The new migration's identifier.
    pub id: Uuid,
    /// The list being migrated.
    pub list: Uuid,
    /// The structure job it belongs to, if any.
    pub job: Option<Uuid>,
    /// `column`, `group` or `rule`.
    pub kind: String,
    /// The replaced column or group.
    pub old_id: Uuid,
    /// The replacing column or group.
    pub new_id: Uuid,
    /// A serialized conversion rule.
    pub rule: Value,
    /// `{table, physical, group_id}` of the values being read.
    pub source: Value,
    /// `{table, physical, group_id}` of the values being written.
    pub target: Value,
    /// Rows to copy.
    pub total: i64,
}

/// What the copy decided for one row.
#[derive(Clone, Debug, PartialEq)]
pub enum BatchValue {
    /// A converted value, bound with the same rules as an item save.
    Value(SqlValue),
    /// The old value was empty; the new one is empty too.
    Empty,
    /// The old value has no conversion. The new column is left empty, the row is flagged
    /// `unconverted` and `old` is kept with the flag.
    Unconvertible {
        /// The old value as JSON.
        old: Value,
    },
}

/// One row of a batch: the id and version it was read with, and what to write.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchRow {
    /// The item's id.
    pub id: Uuid,
    /// The version the row had when it was read; the row is skipped if it has changed.
    pub version: String,
    /// What to write into the target column.
    pub value: BatchValue,
    /// The shown text that goes with a converted person or lookup value.
    pub shown: Option<String>,
    /// Whether the target column has a shown-text pair (person and lookup), which is then
    /// written too: `shown`, or empty.
    pub with_shown: bool,
}

/// One row read from the old column: its id, version, value as JSON (`None` when empty) and, for
/// a person or lookup column, the shown text stored beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceRow {
    /// The item's id.
    pub id: Uuid,
    /// The version the row has.
    pub version: String,
    /// The stored value as JSON.
    pub value: Option<Value>,
    /// The shown text, when asked for.
    pub shown: Option<String>,
}

/// A scanned row as the database returns it.
type ScanTuple = (Uuid, bool, bool, i64, Option<Value>, Option<String>);

/// One row read by the check before a structure change.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanRow {
    /// The item's id.
    pub id: Uuid,
    /// Whether the item is out of the bin.
    pub live: bool,
    /// Whether the item carries any flag.
    pub unconverted: bool,
    /// When it was created, in microseconds since the epoch.
    pub created: i64,
    /// The stored value as JSON, `None` when empty.
    pub value: Option<Value>,
    /// The shown text, when asked for.
    pub shown: Option<String>,
}

/// Which rows a read of the old column takes.
#[derive(Clone, Copy, Debug)]
pub enum RowScope<'a> {
    /// The next rows in id order after this one (the first rows when `None`).
    After(Option<Uuid>),
    /// These rows.
    Ids(&'a [Uuid]),
}

/// What one batch of a rule scan did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuleBatch {
    /// Rows looked at; none means the column is done.
    pub scanned: u64,
    /// Rows flagged.
    pub flagged: u64,
}

/// What one batch did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    /// Rows written.
    pub written: u64,
    /// Rows changed since they were read (saved, binned or restored), which are not written. A
    /// save has already written its row to both columns; the others need reading again.
    pub skipped: u64,
    /// The ids of the skipped rows.
    pub skipped_ids: Vec<Uuid>,
    /// Written rows that were flagged `unconverted`.
    pub unconverted: u64,
}

/// Why an item is flagged. The strings are the `reason` column's check values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagReason {
    /// The old value could not be converted.
    Unconverted,
    /// The field is required and empty.
    Required,
    /// The field is unique and the value is already used.
    Unique,
}

impl FlagReason {
    /// The stored text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconverted => "unconverted",
            Self::Required => "required",
            Self::Unique => "unique",
        }
    }

    fn parse(value: &str) -> Result<Self, DbError> {
        Ok(match value {
            "unconverted" => Self::Unconverted,
            "required" => Self::Required,
            "unique" => Self::Unique,
            other => return Err(DbError::new(format!("unknown flag reason {other:?}"))),
        })
    }
}

/// One flag on one item and column.
#[derive(Clone, Debug, PartialEq)]
pub struct Flag {
    /// The flagged item.
    pub item: Uuid,
    /// The column the flag is about.
    pub column: Uuid,
    /// Why it is flagged.
    pub reason: FlagReason,
    /// For `unconverted`, the old value as JSON.
    pub old_value: Option<Value>,
}

/// A list's place in a structure job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobListState {
    /// Not started.
    Waiting,
    /// Being copied now.
    Running,
    /// Finished.
    Done,
    /// Stopped with an error; the next list starts.
    Failed,
}

impl JobListState {
    /// The stored text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self, DbError> {
        Ok(match value {
            "waiting" => Self::Waiting,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            other => return Err(DbError::new(format!("unknown job list state {other:?}"))),
        })
    }
}

/// One list of a job, with the counts of its migrations.
#[derive(Clone, Debug, PartialEq)]
pub struct JobListProgress {
    /// The list.
    pub list: Uuid,
    /// Its order in the job, from zero.
    pub position: i32,
    /// Where it is.
    pub state: JobListState,
    /// Why it failed, when it did.
    pub error: Option<String>,
    /// Rows copied across the list's migrations in this job.
    pub copied: i64,
    /// Rows to copy across the list's migrations in this job.
    pub total: i64,
    /// Rows flagged `unconverted` across the list's migrations in this job.
    pub unconverted: i64,
    /// The list's name.
    pub name: String,
    /// The site holding the list.
    pub site: Uuid,
}

/// The newest structure job of a type.
#[derive(Clone, Debug, PartialEq)]
pub struct JobProgress {
    /// The job.
    pub job: Uuid,
    /// The type version the job brings its lists to.
    pub type_version: i32,
    /// Whether every list has finished (done or failed).
    pub finished: bool,
    /// Its lists in running order.
    pub lists: Vec<JobListProgress>,
}

/// The next list a job is waiting to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextJobList {
    /// The job.
    pub job: Uuid,
    /// The list.
    pub list: Uuid,
}

const LOCK_TIMEOUT: &str = "set local lock_timeout = '2s'";

const MIGRATION_COLUMNS: &str = "id, list_id, job_id, kind, old_id, new_id, rule, source, target, \
    state, last_id, copied, unconverted, total, error";

fn migration_from_row(row: &sqlx::postgres::PgRow) -> Result<ActiveMigration, DbError> {
    let state: String = row.try_get("state")?;
    Ok(ActiveMigration {
        id: row.try_get("id")?,
        list_id: row.try_get("list_id")?,
        job_id: row.try_get("job_id")?,
        kind: row.try_get("kind")?,
        old_id: row.try_get("old_id")?,
        new_id: row.try_get("new_id")?,
        rule: row.try_get("rule")?,
        source: row.try_get("source")?,
        target: row.try_get("target")?,
        state: MigrationState::parse(&state)?,
        last_id: row.try_get("last_id")?,
        copied: row.try_get("copied")?,
        unconverted: row.try_get("unconverted")?,
        total: row.try_get("total")?,
        error: row.try_get("error")?,
    })
}

/// A validated `{table, physical, group_id}`.
struct Location {
    table: String,
    physical: String,
}

fn location(value: &Value) -> Result<Location, DbError> {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let table = text("table").ok_or_else(|| DbError::new("migration location has no table"))?;
    let physical =
        text("physical").ok_or_else(|| DbError::new("migration location has no column"))?;
    if !safe_table(&table) || !safe_column(&physical) || physical.ends_with("_shown") {
        return Err(DbError::new("unsafe generated migration location"));
    }
    if table.contains("_g_") {
        return Err(DbError::new(
            "migrations in repeating group tables are not supported yet",
        ));
    }
    Ok(Location { table, physical })
}

fn push_value(query: &mut QueryBuilder<Postgres>, value: &SqlValue) {
    match value {
        SqlValue::Null => query.push("null"),
        SqlValue::Text(value) => query.push_bind(value.clone()),
        SqlValue::Decimal(value) => query.push_bind(value.clone()).push("::numeric"),
        SqlValue::Date(value) => query.push_bind(value.clone()).push("::date"),
        SqlValue::DateTime(value) => query.push_bind(value.clone()).push("::timestamptz"),
        SqlValue::Bool(value) => query.push_bind(*value),
        SqlValue::Uuid(value) => query.push_bind(*value),
        SqlValue::TextArray(value) => query.push_bind(value.clone()),
        SqlValue::UuidArray(value) => query.push_bind(value.clone()),
    };
}

async fn list_table(conn: &mut PgConnection, list: Uuid) -> Result<String, DbError> {
    let table_no: Option<i32> = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(list)
        .fetch_optional(&mut *conn)
        .await?;
    table_no
        .map(item_table)
        .ok_or_else(|| DbError::new("unknown list"))
}

/// The list's unfinished migrations (anything but `done`, a failed one included) as a save sees
/// them: each id with whether saves still write both columns, ordered by id. A `rule` migration
/// changes what a save writes in no way, so it is not one of them.
pub(crate) async fn unfinished_classes_on(
    conn: &mut PgConnection,
    list: Uuid,
) -> Result<Vec<(Uuid, bool)>, sqlx::Error> {
    sqlx::query_as(
        "select id, state in ('copying', 'indexing', 'switching') from list_migrations \
         where list_id = $1 and state <> 'done' and kind <> 'rule' order by id",
    )
    .bind(list)
    .fetch_all(conn)
    .await
}

/// A claim on one migration for the length of a step. Dropping it lets another process (or the
/// next tick) take the migration.
#[derive(Debug)]
pub struct MigrationLock(#[allow(dead_code)] PgConnection);

/// The numbers in an item table name and a column name: `lt_<n>` and `c_<k>`.
fn numbers(table: &str, physical: &str) -> Result<(i32, i32), DbError> {
    let table_no = table.strip_prefix("lt_").and_then(|n| n.parse().ok());
    let column_no = physical.strip_prefix("c_").and_then(|n| n.parse().ok());
    table_no
        .zip(column_no)
        .ok_or_else(|| DbError::new("unsafe generated migration location"))
}

/// Drops a physical column and its shown-text pair if they exist, in the caller's transaction.
async fn drop_physical_on(
    tx: &mut Transaction<'_, Postgres>,
    location: &Location,
) -> Result<(), DbError> {
    for column in [
        location.physical.clone(),
        format!("{}_shown", location.physical),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "alter table {} drop column if exists {column}",
            location.table
        )))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Upserts flags and raises the item rows' `unconverted` marker, inside the caller's transaction.
async fn flag_on(
    conn: &mut PgConnection,
    list: Uuid,
    table: &str,
    flags: &[Flag],
) -> Result<(), DbError> {
    for flag in flags {
        // Lock order everywhere: the item row, then its flags.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "select 1 from {table} where id = $1 for update"
        )))
        .bind(flag.item)
        .fetch_optional(&mut *conn)
        .await?;
        sqlx::query(
            "insert into list_item_flags (list_id, item_id, column_id, reason, old_value) \
             values ($1, $2, $3, $4, $5) \
             on conflict (list_id, item_id, column_id) do update set \
                 reason = excluded.reason, old_value = excluded.old_value, flagged_at = now()",
        )
        .bind(list)
        .bind(flag.item)
        .bind(flag.column)
        .bind(flag.reason.as_str())
        .bind(&flag.old_value)
        .execute(&mut *conn)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {table} set unconverted = true where id = $1"
        )))
        .bind(flag.item)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// [`Db::clear_flags_on`] with the database's own error, so a caller can tell a unique
/// violation: lowering an item's `unconverted` marker puts the row back under a unique index.
pub(crate) async fn clear_flags_raw(
    tx: &mut Transaction<'_, Postgres>,
    list: Uuid,
    item: Uuid,
    columns: &[Uuid],
) -> Result<u64, sqlx::Error> {
    let table = sqlx::query_scalar::<_, i32>("select table_no from lists where id = $1")
        .bind(list)
        .fetch_optional(&mut **tx)
        .await?
        .map(item_table)
        .ok_or(sqlx::Error::RowNotFound)?;
    // The row's marker says whether it has any flag at all (it is kept in step with them, and
    // read under the row lock): an item without one has nothing to clear.
    let marked: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select unconverted from {table} where id = $1 for update"
    )))
    .bind(item)
    .fetch_optional(&mut **tx)
    .await?;
    if marked == Some(false) {
        return Ok(0);
    }
    let cleared = sqlx::query(
        "delete from list_item_flags \
         where list_id = $1 and item_id = $2 and column_id = any($3)",
    )
    .bind(list)
    .bind(item)
    .bind(columns)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if cleared > 0 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {table} set unconverted = exists \
                 (select 1 from list_item_flags where list_id = $1 and item_id = $2) \
             where id = $2"
        )))
        .bind(list)
        .bind(item)
        .execute(&mut **tx)
        .await?;
    }
    Ok(cleared)
}

/// One list of a structure job as the progress query reads it: list, position, state, error,
/// copied, total, unconverted, name and site.
type JobListRow = (
    Uuid,
    i32,
    String,
    Option<String>,
    i64,
    i64,
    i64,
    String,
    Uuid,
);

impl Db {
    /// The list's migrations that are not done, oldest first. A failed one is included: its list
    /// keeps being served with the old column, and a save no longer writes the new one (see
    /// [`ActiveMigration::writes_both`]).
    pub async fn active_migrations(&self, list: Uuid) -> Result<Vec<ActiveMigration>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {MIGRATION_COLUMNS} from list_migrations \
             where list_id = $1 and state <> 'done' and retired_at is null \
             order by created_at, id"
        )))
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(migration_from_row).collect()
    }

    /// Column, group and rule migrations that have work to do (copying, indexing, switching or
    /// dropping), the one touched longest ago first, up to `limit`.
    pub async fn runnable_migrations(&self, limit: i64) -> Result<Vec<ActiveMigration>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {MIGRATION_COLUMNS} from list_migrations \
             where kind in ('column', 'group', 'rule') and state in ('copying', 'indexing', 'switching', 'dropping') \
             order by updated_at, id limit $1"
        )))
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(migration_from_row).collect()
    }

    /// Failed column migrations whose new column was never switched in and still has an index
    /// (one that `drop_migration_index` could not drop when the migration failed). Failed group
    /// flips are swept by `failed_flips_with_leftovers`.
    pub async fn failed_migrations_with_index(&self) -> Result<Vec<ActiveMigration>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {MIGRATION_COLUMNS} from list_migrations m \
             where kind = 'column' and state = 'failed' \
               and not exists (select 1 from list_column_map c \
                               where c.list_id = m.list_id and c.column_id = m.new_id) \
               and exists (select 1 from pg_indexes i \
                           where i.schemaname = current_schema() \
                             and i.indexname in \
                                 (m.target ->> 'table' || '_' || (m.target ->> 'physical') || '_ix', \
                                  m.target ->> 'table' || '_' || (m.target ->> 'physical') || '_ux')) \
             limit 20"
        )))
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(migration_from_row).collect()
    }

    /// Marks a migration as just looked at, so that ones waiting behind it are taken first.
    pub async fn touch_migration(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query("update list_migrations set updated_at = now() where id = $1")
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// One migration by identifier, in whatever state it is.
    pub async fn migration(&self, id: Uuid) -> Result<Option<ActiveMigration>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {MIGRATION_COLUMNS} from list_migrations where id = $1"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(migration_from_row).transpose()
    }

    /// Claims one migration for a step, or `None` when another process holds it.
    pub async fn try_migration_lock(&self, id: Uuid) -> Result<Option<MigrationLock>, DbError> {
        let mut connection = self.pool().acquire().await?.detach();
        let acquired: bool = sqlx::query_scalar(
            "select pg_try_advisory_lock(hashtextextended('list-migration:' || $1::text, 0))",
        )
        .bind(id)
        .fetch_one(&mut connection)
        .await?;
        Ok(acquired.then_some(MigrationLock(connection)))
    }

    /// Makes the new column's index with `CREATE INDEX CONCURRENTLY`, named as the structure run
    /// names it (`lt_<n>_c_<k>_ix` or `_ux`). A unique index leaves out deleted rows and rows
    /// flagged `unconverted`. An index left invalid by an earlier try is dropped first.
    pub async fn create_migration_index(
        &self,
        migration: &ActiveMigration,
        unique: bool,
    ) -> Result<(), DbError> {
        let target = location(&migration.target)?;
        let (table_no, column_no) = numbers(&target.table, &target.physical)?;
        let mut connection = self.pool().acquire().await?.detach();
        if list_table(&mut connection, migration.list_id).await? != target.table {
            return Err(DbError::new(
                "migration target is not the list's item table",
            ));
        }
        sqlx::query("set lock_timeout = '2s'")
            .execute(&mut connection)
            .await?;
        sqlx::query("set statement_timeout = '5min'")
            .execute(&mut connection)
            .await?;
        let name = format!(
            "lt_{table_no}_c_{column_no}_{}",
            if unique { "ux" } else { "ix" }
        );
        crate::list_tables::drop_invalid_index(&mut connection, &name).await?;
        let (kind, predicate) = if unique {
            ("unique ", " where deleted_at is null and not unconverted")
        } else {
            ("", "")
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "create {kind}index concurrently if not exists {name} \
             on {} ({}){predicate}",
            target.table, target.physical
        )))
        .execute(&mut connection)
        .await?;
        Ok(())
    }

    /// Drops the index a migration made on its new column (valid, or left invalid by a build that
    /// failed), so a stopped migration does not leave one behind. Nothing to drop is not an error.
    pub async fn drop_migration_index(&self, migration: &ActiveMigration) -> Result<(), DbError> {
        let target = location(&migration.target)?;
        let (table_no, column_no) = numbers(&target.table, &target.physical)?;
        let mut connection = self.pool().acquire().await?.detach();
        sqlx::query("set lock_timeout = '2s'")
            .execute(&mut connection)
            .await?;
        for suffix in ["ix", "ux"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "drop index concurrently if exists lt_{table_no}_c_{column_no}_{suffix}"
            )))
            .execute(&mut connection)
            .await?;
        }
        Ok(())
    }

    /// Switches a copied column in: in one transaction (the list row locked) the map row of the
    /// old column is replaced by one for the new column at its target physical column, the
    /// migration becomes `dropping`, and the list's structure generation goes up so every server
    /// serves the new column.
    ///
    /// `pg_type` is the new column's PostgreSQL type. Returns false, changing nothing, when the
    /// migration is no longer `switching`.
    pub async fn switch_migration(
        &self,
        migration: &ActiveMigration,
        pg_type: &str,
    ) -> Result<bool, DbError> {
        let source = location(&migration.source)?;
        let target = location(&migration.target)?;
        let group: Option<Uuid> = migration
            .target
            .get("group_id")
            .and_then(Value::as_str)
            .map(|text| Uuid::parse_str(text).map_err(DbError::new))
            .transpose()?;
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("select 1 from lists where id = $1 for update")
            .bind(migration.list_id)
            .fetch_optional(&mut *tx)
            .await?;
        let table = list_table(&mut tx, migration.list_id).await?;
        if source.table != table || target.table != table {
            return Err(DbError::new(
                "migration tables are not the list's item table",
            ));
        }
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if state.as_deref() != Some(MigrationState::Switching.as_str()) {
            return Ok(false);
        }
        sqlx::query("delete from list_column_map where list_id = $1 and column_id = $2")
            .bind(migration.list_id)
            .bind(migration.old_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "insert into list_column_map (list_id, column_id, group_id, physical, pg_type) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(migration.list_id)
        .bind(migration.new_id)
        .bind(group)
        .bind(&target.physical)
        .bind(pg_type)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update list_migrations set state = 'dropping', updated_at = now() where id = $1",
        )
        .bind(migration.id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update lists set structure_generation = structure_generation + 1 where id = $1",
        )
        .bind(migration.list_id)
        .execute(&mut *tx)
        .await?;
        // Lookups that show the replaced column show the new one's text from now on.
        crate::list_shown::queue_after_switch(&mut tx, migration.list_id, migration.old_id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Drops the old physical column (and its shown-text pair) once the switch is done. A lock
    /// that cannot be had within two seconds is an error with [`DbError::is_transient`];
    /// the drop is tried again later.
    pub async fn drop_migration_column(&self, migration: &ActiveMigration) -> Result<(), DbError> {
        let source = location(&migration.source)?;
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        if list_table(&mut tx, migration.list_id).await? != source.table {
            return Err(DbError::new(
                "migration source is not the list's item table",
            ));
        }
        drop_physical_on(&mut tx, &source).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Gives up a migration that has not switched: drops its new physical column and marks it
    /// failed with the error `abandoned`.
    ///
    /// Returns false, changing nothing, when the migration has switched or stopped meanwhile.
    pub async fn abandon_migration(&self, migration: &ActiveMigration) -> Result<bool, DbError> {
        let target = location(&migration.target)?;
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        if list_table(&mut tx, migration.list_id).await? != target.table {
            return Err(DbError::new(
                "migration target is not the list's item table",
            ));
        }
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        let before_switch = state
            .as_deref()
            .and_then(|state| MigrationState::parse(state).ok())
            .is_some_and(|state| {
                matches!(
                    state,
                    MigrationState::Copying | MigrationState::Indexing | MigrationState::Switching
                )
            });
        if !before_switch {
            return Ok(false);
        }
        drop_physical_on(&mut tx, &target).await?;
        sqlx::query(
            "update list_migrations set state = 'failed', error = 'abandoned', \
                 updated_at = now() where id = $1",
        )
        .bind(migration.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Raises a list's structure generation, so every server reads its map and type afresh.
    pub async fn bump_structure_generation(&self, list: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "update lists set structure_generation = structure_generation + 1 where id = $1",
        )
        .bind(list)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Starts a migration in the caller's transaction, in state `copying`.
    ///
    /// Returns false, changing nothing, when the column already has an unfinished migration.
    pub async fn start_migration_on(
        tx: &mut Transaction<'_, Postgres>,
        migration: &NewMigration,
    ) -> Result<bool, DbError> {
        // A migration started while its list's turn in a job is running belongs to that job.
        let job = match migration.job {
            Some(job) => Some(job),
            None => {
                sqlx::query_scalar(
                    "select jl.job_id from structure_job_lists jl \
                     join structure_jobs j on j.id = jl.job_id \
                     where jl.list_id = $1 and jl.state = 'running' \
                     order by j.created_at, j.id limit 1",
                )
                .bind(migration.list)
                .fetch_optional(&mut **tx)
                .await?
            }
        };
        let inserted = sqlx::query(
            "insert into list_migrations \
                 (id, list_id, job_id, kind, old_id, new_id, rule, source, target, state, total) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'copying', $10) \
             on conflict (list_id, old_id) where state not in ('done', 'failed') do nothing",
        )
        .bind(migration.id)
        .bind(migration.list)
        .bind(job)
        .bind(&migration.kind)
        .bind(migration.old_id)
        .bind(migration.new_id)
        .bind(&migration.rule)
        .bind(&migration.source)
        .bind(&migration.target)
        .bind(migration.total)
        .execute(&mut **tx)
        .await?;
        Ok(inserted.rows_affected() == 1)
    }

    /// Reads up to `limit` rows after `after`, in id order: `(id, version, source value)`.
    ///
    /// Rows in the list's bin are included. The value is JSON, `None` when the cell is empty;
    /// decimals come as JSON strings so that no digit is lost.
    pub async fn migration_batch(
        &self,
        migration: &ActiveMigration,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<(Uuid, String, Option<Value>)>, DbError> {
        let rows = self
            .read_migration_rows(migration, RowScope::After(after), limit, false)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.id, row.version, row.value))
            .collect())
    }

    /// Reads rows of the old column, as [`Db::migration_batch`] does, by `scope`; `shown` also
    /// reads the shown-text column beside a person or lookup column.
    pub async fn read_migration_rows(
        &self,
        migration: &ActiveMigration,
        scope: RowScope<'_>,
        limit: i64,
        shown: bool,
    ) -> Result<Vec<SourceRow>, DbError> {
        let source = location(&migration.source)?;
        let (table, physical) = (&source.table, &source.physical);
        let shown_select = if shown {
            format!("{physical}_shown")
        } else {
            "null::text".to_owned()
        };
        let (filter, after, ids): (&str, Option<Uuid>, Vec<Uuid>) = match scope {
            RowScope::After(after) => (
                "($1::uuid is null or id > $1) and $3::uuid[] is null",
                after,
                Vec::new(),
            ),
            RowScope::Ids(ids) => ("$1::uuid is null and id = any($3)", None, ids.to_vec()),
        };
        let rows: Vec<(Uuid, String, Option<Value>, Option<String>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select id, version, \
                     case when pg_typeof({physical})::text like 'numeric%' \
                          then to_jsonb({physical}::text) else to_jsonb({physical}) end, \
                     {shown_select} \
                 from {table} where {filter} order by id limit $2"
            )))
            .bind(after)
            .bind(limit)
            .bind(matches!(scope, RowScope::Ids(_)).then_some(ids))
            .fetch_all(self.pool())
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, version, value, shown)| SourceRow {
                id,
                version,
                value,
                shown,
            })
            .collect())
    }

    /// Reads up to `limit` rows of a column after `after`, in id order, for the check before a
    /// structure change. Unlike a migration's read it says whether the row is live, whether it is
    /// flagged, and when it was created (microseconds since the epoch). `column_no` of `None`
    /// reads no column (every value is empty); `shown` also reads the shown text beside a person or
    /// lookup column. Reads nothing and writes nothing else.
    pub async fn scan_column(
        &self,
        table_no: i32,
        column_no: Option<i32>,
        shown: bool,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<ScanRow>, DbError> {
        let table = item_table(table_no);
        let (value, shown_select) = match column_no {
            Some(number) => {
                let physical = format!("c_{number}");
                if !safe_column(&physical) {
                    return Err(DbError::new("unsafe generated column"));
                }
                let shown_select = if shown {
                    format!("{physical}_shown")
                } else {
                    "null::text".to_owned()
                };
                (
                    format!(
                        "case when pg_typeof({physical})::text like 'numeric%' \
                         then to_jsonb({physical}::text) else to_jsonb({physical}) end"
                    ),
                    shown_select,
                )
            }
            None => ("null::jsonb".to_owned(), "null::text".to_owned()),
        };
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated table"));
        }
        let rows: Vec<ScanTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select id, deleted_at is null, unconverted, \
                     (extract(epoch from created_at) * 1000000)::bigint, \
                     {value}, {shown_select} \
                 from {table} where ($1::uuid is null or id > $1) order by id limit $2"
        )))
        .bind(after)
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, live, unconverted, created, value, shown)| ScanRow {
                id,
                live,
                unconverted,
                created,
                value,
                shown,
            })
            .collect())
    }

    /// The value of one column, as JSON (`None` when empty), for each of these items.
    pub async fn column_of_items(
        &self,
        table_no: i32,
        column_no: i32,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Option<Value>)>, DbError> {
        let table = item_table(table_no);
        let physical = format!("c_{column_no}");
        if !safe_table(&table) || !safe_column(&physical) {
            return Err(DbError::new("unsafe generated column"));
        }
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select id, case when pg_typeof({physical})::text like 'numeric%' \
                 then to_jsonb({physical}::text) else to_jsonb({physical}) end \
             from {table} where id = any($1)"
        )))
        .bind(ids)
        .fetch_all(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Writes one converted batch in one transaction.
    ///
    /// A row is written only while its version is still the one it was read with; otherwise it
    /// was saved since (the save wrote both columns) and is skipped. An unconvertible row gets an
    /// `unconverted` flag holding its old value, and its item row's `unconverted` marker is
    /// raised, in the same transaction. The migration row then advances: `last_id` to the
    /// greatest id of the batch, `copied` by the rows handled (written plus skipped) and
    /// `unconverted` by the flags added.
    ///
    /// Fails if the migration is no longer `copying`.
    pub async fn write_migration_batch(
        &self,
        migration: &ActiveMigration,
        rows: &[BatchRow],
    ) -> Result<BatchOutcome, DbError> {
        self.write_rows(migration, rows, true).await
    }

    /// Writes rows again that an earlier batch skipped and that were read again since: the same
    /// as [`Db::write_migration_batch`], except the migration's `last_id` and `copied` stay as
    /// they are (the rows were counted when they were skipped); the flags added are counted.
    pub async fn rewrite_migration_rows(
        &self,
        migration: &ActiveMigration,
        rows: &[BatchRow],
    ) -> Result<BatchOutcome, DbError> {
        self.write_rows(migration, rows, false).await
    }

    async fn write_rows(
        &self,
        migration: &ActiveMigration,
        rows: &[BatchRow],
        advance: bool,
    ) -> Result<BatchOutcome, DbError> {
        let mut outcome = BatchOutcome::default();
        let Some(last) = rows.iter().map(|row| row.id).max() else {
            return Ok(outcome);
        };
        let target = location(&migration.target)?;
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let list_table = list_table(&mut tx, migration.list_id).await?;
        if location(&migration.source)?.table != list_table || target.table != list_table {
            return Err(DbError::new(
                "migration tables are not the list's item table",
            ));
        }
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if state.as_deref() != Some(MigrationState::Copying.as_str()) {
            return Err(DbError::new("migration is not copying"));
        }
        for row in rows {
            let mut update = QueryBuilder::<Postgres>::new(format!(
                "update {} set {} = ",
                target.table, target.physical
            ));
            match &row.value {
                BatchValue::Value(value) => push_value(&mut update, value),
                BatchValue::Empty | BatchValue::Unconvertible { .. } => {
                    update.push("null");
                }
            }
            if row.with_shown {
                update.push(format!(", {}_shown = ", target.physical));
                match (&row.value, &row.shown) {
                    (BatchValue::Value(_), Some(shown)) => update.push_bind(shown.clone()),
                    _ => update.push("null"),
                };
            }
            update.push(" where id = ").push_bind(row.id);
            update.push(" and version = ").push_bind(&row.version);
            let changed = update.build().execute(&mut *tx).await?.rows_affected();
            if changed == 0 {
                outcome.skipped += 1;
                outcome.skipped_ids.push(row.id);
                continue;
            }
            outcome.written += 1;
            if let BatchValue::Unconvertible { old } = &row.value {
                let flag = Flag {
                    item: row.id,
                    column: migration.new_id,
                    reason: FlagReason::Unconverted,
                    old_value: Some(old.clone()),
                };
                flag_on(&mut tx, migration.list_id, &target.table, &[flag]).await?;
                outcome.unconverted += 1;
            }
        }
        let handled = if advance {
            outcome.written + outcome.skipped
        } else {
            0
        };
        sqlx::query(
            "update list_migrations set last_id = case when $5 then $2 else last_id end, \
                 copied = copied + $3, unconverted = unconverted + $4, updated_at = now() \
             where id = $1",
        )
        .bind(migration.id)
        .bind(last)
        .bind(i64::try_from(handled).map_err(DbError::new)?)
        .bind(i64::try_from(outcome.unconverted).map_err(DbError::new)?)
        .bind(advance)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    /// Moves a migration to a new state, with the error when it failed.
    pub async fn set_migration_state(
        &self,
        id: Uuid,
        state: MigrationState,
        error: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update list_migrations set state = $2, error = $3, updated_at = now() where id = $1",
        )
        .bind(id)
        .bind(state.as_str())
        .bind(error)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Scans the next rows of a `rule` migration's column, in id order after its `last_id`, and
    /// flags the live ones that break the rule, in one transaction.
    ///
    /// `required` flags a row whose value is empty. `unique` flags a row whose value another live
    /// row has, unless it is the earliest created (by `created_at`, then id) of the rows that
    /// have it; the earliest is worked out over the whole column, not over the batch. A row that
    /// already has a flag on the column, or (for `unique`) is flagged on another column, is left
    /// as it is: the unique index leaves flagged rows out. Every flagged row's `unconverted`
    /// marker is raised.
    ///
    /// The migration's `last_id` moves to the greatest id scanned, `copied` grows by the rows
    /// scanned and `unconverted` by the rows flagged. `scanned == 0` means the column is done.
    ///
    /// Fails if the migration is no longer `copying`.
    pub async fn flag_rule_batch(
        &self,
        migration: &ActiveMigration,
        rule: RuleKind,
        limit: i64,
    ) -> Result<RuleBatch, DbError> {
        let target = location(&migration.target)?;
        let column = &target.physical;
        let table = &target.table;
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        if list_table(&mut tx, migration.list_id).await? != *table {
            return Err(DbError::new(
                "migration target is not the list's item table",
            ));
        }
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if state.as_deref() != Some(MigrationState::Copying.as_str()) {
            return Err(DbError::new("migration is not copying"));
        }
        // The rows of the batch are locked first, so none changes while it is judged.
        let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select id from {table} where ($1::uuid is null or id > $1) \
             order by id limit $2 for update"
        )))
        .bind(migration.last_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = ids.last().copied() else {
            return Ok(RuleBatch::default());
        };
        let breaking = match rule {
            RuleKind::Required => format!(
                "t.deleted_at is null and (t.{column} is null \
                 or to_jsonb(t.{column}) in ('\"\"'::jsonb, '[]'::jsonb))"
            ),
            RuleKind::Unique => format!(
                "t.deleted_at is null and not t.unconverted and t.{column} is not null \
                 and exists (select 1 from {table} o where o.{column} = t.{column} \
                     and o.deleted_at is null and not o.unconverted and o.id <> t.id \
                     and (o.created_at, o.id) < (t.created_at, t.id))"
            ),
        };
        let flagged: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "with picked as ( \
                 select t.id from {table} t where t.id = any($1) and {breaking} \
                 and not exists (select 1 from list_item_flags f \
                     where f.list_id = $2 and f.item_id = t.id and f.column_id = $3) \
             ), added as ( \
                 insert into list_item_flags (list_id, item_id, column_id, reason) \
                 select $2, id, $3, $4 from picked \
                 on conflict (list_id, item_id, column_id) do nothing \
                 returning item_id \
             ), marked as ( \
                 update {table} set unconverted = true \
                 where id in (select item_id from added) returning id \
             ) \
             select count(*) from added"
        )))
        .bind(&ids)
        .bind(migration.list_id)
        .bind(migration.old_id)
        .bind(rule.reason().as_str())
        .fetch_one(&mut *tx)
        .await?;
        let scanned = i64::try_from(ids.len()).map_err(DbError::new)?;
        sqlx::query(
            "update list_migrations set last_id = $2, copied = copied + $3, \
                 unconverted = unconverted + $4, updated_at = now() where id = $1",
        )
        .bind(migration.id)
        .bind(last)
        .bind(scanned)
        .bind(flagged)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(RuleBatch {
            scanned: u64::try_from(scanned).map_err(DbError::new)?,
            flagged: u64::try_from(flagged).map_err(DbError::new)?,
        })
    }

    /// Builds the unique index of a `unique` rule: `CREATE UNIQUE INDEX CONCURRENTLY` over the
    /// live rows that are not flagged. Returns false, with the half-built index dropped, when two
    /// rows still have the same value (one saved since the scan passed it), so the caller scans
    /// again.
    pub async fn create_rule_index(&self, migration: &ActiveMigration) -> Result<bool, DbError> {
        match self.create_migration_index(migration, true).await {
            Ok(()) => Ok(true),
            Err(error) if error.is_unique_violation() => {
                let target = location(&migration.target)?;
                let (table_no, column_no) = numbers(&target.table, &target.physical)?;
                let mut connection = self.pool().acquire().await?.detach();
                sqlx::query("set lock_timeout = '2s'")
                    .execute(&mut connection)
                    .await?;
                crate::list_tables::drop_invalid_index(
                    &mut connection,
                    &format!("lt_{table_no}_c_{column_no}_ux"),
                )
                .await?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Sends a rule migration back to the start of its scan: `copying` from the first row.
    pub async fn restart_rule_scan(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "update list_migrations set state = 'copying', last_id = null, copied = 0, \
                 updated_at = now() where id = $1 and kind = 'rule' and state = 'indexing'",
        )
        .bind(id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The rules switched on and finished for a list's columns.
    pub async fn applied_rules(&self, list: Uuid) -> Result<Vec<(Uuid, RuleKind)>, DbError> {
        let rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "select old_id, rule from list_migrations \
             where list_id = $1 and kind = 'rule' and state = 'done'",
        )
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(column, rule)| {
                rule.get("rule_kind")
                    .and_then(Value::as_str)
                    .and_then(RuleKind::parse)
                    .map(|kind| (column, kind))
            })
            .collect())
    }

    /// Switches a rule off for a column: stops its migration, takes the flags it made off the
    /// items in batches of `batch` (each its own transaction, items lowering their `unconverted`
    /// marker when no flag is left) and forgets that the rule was applied. A unique rule's index
    /// is dropped too.
    ///
    /// Safe to run again after a stop; nothing left to do is not an error.
    pub async fn clear_rule(
        &self,
        list: Uuid,
        table_no: i32,
        column: Uuid,
        rule: RuleKind,
        batch: i64,
    ) -> Result<(), sqlx::Error> {
        self.clear_flags_of(list, table_no, column, Some(rule), batch)
            .await
    }

    /// Forgets a column that has left the list (dropped, or switched away from by a migration):
    /// stops its rule scans, takes every flag on it off the items in batches and forgets its
    /// rules, so no item stays flagged for a column that is gone.
    pub async fn clear_column_flags(
        &self,
        list: Uuid,
        table_no: i32,
        column: Uuid,
    ) -> Result<(), sqlx::Error> {
        self.clear_flags_of(list, table_no, column, None, 10_000)
            .await
    }

    /// The batched work of [`Db::clear_rule`] (one rule) and [`Db::clear_column_flags`] (`None`:
    /// every rule and every reason).
    async fn clear_flags_of(
        &self,
        list: Uuid,
        table_no: i32,
        column: Uuid,
        rule: Option<RuleKind>,
        batch: i64,
    ) -> Result<(), sqlx::Error> {
        let table = item_table(table_no);
        let kind = rule.map(RuleKind::as_str);
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        // A scan still running is stopped first: its next batch finds it failed.
        sqlx::query(
            "update list_migrations set state = 'failed', error = 'abandoned', \
                 updated_at = now() \
             where list_id = $1 and kind = 'rule' and old_id = $2 \
                 and ($3::text is null or rule ->> 'rule_kind' = $3) \
                 and state in ('copying', 'indexing')",
        )
        .bind(list)
        .bind(column)
        .bind(kind)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        loop {
            let mut tx = self.pool().begin().await?;
            sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
            let items: Vec<Uuid> = sqlx::query_scalar(
                "select item_id from list_item_flags \
                 where list_id = $1 and column_id = $2 and ($3::text is null or reason = $3) \
                 order by item_id limit $4",
            )
            .bind(list)
            .bind(column)
            .bind(kind)
            .bind(batch)
            .fetch_all(&mut *tx)
            .await?;
            if items.is_empty() {
                break;
            }
            // The item rows first, then their flags.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select 1 from {table} where id = any($1) order by id for update"
            )))
            .bind(&items)
            .fetch_all(&mut *tx)
            .await?;
            sqlx::query(
                "delete from list_item_flags \
                 where list_id = $1 and column_id = $2 and ($3::text is null or reason = $3) \
                     and item_id = any($4)",
            )
            .bind(list)
            .bind(column)
            .bind(kind)
            .bind(&items)
            .execute(&mut *tx)
            .await?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update {table} set unconverted = exists \
                     (select 1 from list_item_flags where list_id = $1 and item_id = {table}.id) \
                 where id = any($2)"
            )))
            .bind(list)
            .bind(&items)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "delete from list_migrations \
             where list_id = $1 and kind = 'rule' and old_id = $2 \
                 and ($3::text is null or rule ->> 'rule_kind' = $3) \
                 and state in ('done', 'failed')",
        )
        .bind(list)
        .bind(column)
        .bind(kind)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Flags items in the caller's transaction and raises their rows' `unconverted` marker.
    /// A flag already there for the same item and column is replaced.
    ///
    /// The caller's transaction must already have set `lock_timeout = '2s'`; this does not
    /// change its settings. Each item row is locked (`for update`) before its flags are touched:
    /// the lock order is always the item row, then `list_item_flags`.
    pub async fn flag_items_on(
        tx: &mut Transaction<'_, Postgres>,
        list: Uuid,
        flags: &[Flag],
    ) -> Result<(), DbError> {
        if flags.is_empty() {
            return Ok(());
        }
        let table = list_table(tx, list).await?;
        flag_on(tx, list, &table, flags).await
    }

    /// Clears an item's flags on the named columns in the caller's transaction, and lowers the
    /// row's `unconverted` marker when none remain. Returns how many flags were cleared.
    ///
    /// The caller's transaction must already have set `lock_timeout = '2s'`; this does not
    /// change its settings. The item row is locked first (same order as [`Db::flag_items_on`]),
    /// so the check for remaining flags sees every flag committed by a concurrent flagger.
    pub async fn clear_flags_on(
        tx: &mut Transaction<'_, Postgres>,
        list: Uuid,
        item: Uuid,
        columns: &[Uuid],
    ) -> Result<u64, DbError> {
        Ok(clear_flags_raw(tx, list, item, columns).await?)
    }

    /// Takes the `unique` flags off an item that is saved without changing, and so puts its row
    /// back under the unique index: a value another live item still has is refused.
    ///
    /// # Errors
    /// `Unique` with the index's name when the item's value is still used by another item.
    pub async fn unflag_unique(&self, list: Uuid, item: Uuid) -> Result<(), WriteRefused> {
        // Most items have no flag: the row's marker says so without looking at the flags.
        let table_no: Option<i32> = sqlx::query_scalar("select table_no from lists where id = $1")
            .bind(list)
            .fetch_optional(self.pool())
            .await
            .map_err(|error| WriteRefused::Failed(error.into()))?;
        let Some(table_no) = table_no else {
            return Ok(());
        };
        let marked: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select unconverted from {} where id = $1",
            item_table(table_no)
        )))
        .bind(item)
        .fetch_optional(self.pool())
        .await
        .map_err(|error| WriteRefused::Failed(error.into()))?;
        if marked != Some(true) {
            return Ok(());
        }
        let columns: Vec<Uuid> = sqlx::query_scalar(
            "select column_id from list_item_flags \
             where list_id = $1 and item_id = $2 and reason = 'unique'",
        )
        .bind(list)
        .bind(item)
        .fetch_all(self.pool())
        .await
        .map_err(|error| WriteRefused::Failed(error.into()))?;
        if columns.is_empty() {
            return Ok(());
        }
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|error| WriteRefused::Failed(error.into()))?;
        sqlx::query(LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(|error| WriteRefused::Failed(error.into()))?;
        clear_flags_raw(&mut tx, list, item, &columns)
            .await
            .map_err(crate::list_tables::classify_error)?;
        tx.commit()
            .await
            .map_err(|error| WriteRefused::Failed(error.into()))
    }

    /// An item's flags.
    pub async fn flags(&self, list: Uuid, item: Uuid) -> Result<Vec<Flag>, DbError> {
        let rows: Vec<(Uuid, String, Option<Value>)> = sqlx::query_as(
            "select column_id, reason, old_value from list_item_flags \
             where list_id = $1 and item_id = $2 order by flagged_at, column_id",
        )
        .bind(list)
        .bind(item)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|(column, reason, old_value)| {
                Ok(Flag {
                    item,
                    column,
                    reason: FlagReason::parse(&reason)?,
                    old_value,
                })
            })
            .collect()
    }

    /// How many live items of a list (not the ones in its bin) carry at least one flag: the total
    /// a view asking for flagged items gives.
    ///
    /// A list with no flags answers 0 without reading its item table, which may not have its
    /// columns yet while the list's structure is pending.
    pub async fn flagged_count(&self, list: Uuid) -> Result<i64, DbError> {
        let table_no: Option<i32> = sqlx::query_scalar(
            "select table_no from lists where id = $1 \
             and exists (select 1 from list_item_flags where list_id = $1)",
        )
        .bind(list)
        .fetch_optional(self.pool())
        .await?;
        let Some(table_no) = table_no else {
            return Ok(0);
        };
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(*) from {} item_row where item_row.deleted_at is null and {}$1)",
            item_table(table_no),
            crate::FLAGGED_ROWS_SQL
        )))
        .bind(list)
        .fetch_one(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Creates a structure job for a type version over the given lists, in running order.
    pub async fn create_job(
        &self,
        type_id: Uuid,
        type_version: i32,
        started_by: Option<Uuid>,
        lists: &[Uuid],
    ) -> Result<Uuid, DbError> {
        let job = Uuid::new_v4();
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "insert into structure_jobs (id, type_id, type_version, started_by) \
             values ($1, $2, $3, $4)",
        )
        .bind(job)
        .bind(type_id)
        .bind(type_version)
        .bind(started_by)
        .execute(&mut *tx)
        .await?;
        for (position, list) in lists.iter().enumerate() {
            sqlx::query(
                "insert into structure_job_lists (job_id, list_id, position, state) \
                 values ($1, $2, $3, 'waiting')",
            )
            .bind(job)
            .bind(list)
            .bind(i32::try_from(position).map_err(DbError::new)?)
            .execute(&mut *tx)
            .await?;
        }
        if lists.is_empty() {
            sqlx::query("update structure_jobs set finished_at = now() where id = $1")
                .bind(job)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(job)
    }

    /// The newest job of a type, with each list's state and migration counts.
    pub async fn job_progress(&self, type_id: Uuid) -> Result<Option<JobProgress>, DbError> {
        let job: Option<(Uuid, i32, bool)> = sqlx::query_as(
            "select id, type_version, finished_at is not null from structure_jobs \
             where type_id = $1 order by created_at desc, id desc limit 1",
        )
        .bind(type_id)
        .fetch_optional(self.pool())
        .await?;
        let Some((job, type_version, finished)) = job else {
            return Ok(None);
        };
        let rows: Vec<JobListRow> = sqlx::query_as(
            "select jl.list_id, jl.position, jl.state, jl.error, \
                     coalesce(sum(m.copied), 0)::bigint, coalesce(sum(m.total), 0)::bigint, \
                     coalesce(sum(m.unconverted), 0)::bigint, coalesce(n.name, ''), l.site \
                 from structure_job_lists jl \
                 join lists l on l.id = jl.list_id \
                 left join nodes n on n.id = jl.list_id \
                 left join list_migrations m on m.job_id = jl.job_id and m.list_id = jl.list_id \
                     and m.retired_at is null \
                 where jl.job_id = $1 \
                 group by jl.list_id, jl.position, jl.state, jl.error, n.name, l.site \
                 order by jl.position",
        )
        .bind(job)
        .fetch_all(self.pool())
        .await?;
        let lists = rows
            .into_iter()
            .map(
                |(list, position, state, error, copied, total, unconverted, name, site)| {
                    Ok(JobListProgress {
                        list,
                        position,
                        state: JobListState::parse(&state)?,
                        error,
                        copied,
                        total,
                        unconverted,
                        name,
                        site,
                    })
                },
            )
            .collect::<Result<Vec<_>, DbError>>()?;
        Ok(Some(JobProgress {
            job,
            type_version,
            finished,
            lists,
        }))
    }

    /// Claims the next waiting list: the oldest job's lowest position, skipping any job that
    /// already has a running list (a job copies one list at a time). The list is marked
    /// `running` in the same statement, under a transaction-scoped advisory lock so that two
    /// callers cannot start two lists of one job.
    pub async fn claim_next_job_list(&self) -> Result<Option<NextJobList>, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('job-list-claim', 0))")
            .execute(&mut *tx)
            .await?;
        let next: Option<(Uuid, Uuid)> = sqlx::query_as(
            "update structure_job_lists set state = 'running' \
             where (job_id, list_id) = ( \
                 select jl.job_id, jl.list_id from structure_job_lists jl \
                 join structure_jobs j on j.id = jl.job_id \
                 join content_types ct on ct.id = j.type_id and ct.version >= j.type_version \
                 where jl.state = 'waiting' and not exists \
                     (select 1 from structure_job_lists r \
                      where r.job_id = jl.job_id and r.state = 'running') \
                 order by j.created_at, j.id, jl.position limit 1 for update of jl skip locked) \
             returning job_id, list_id",
        )
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(next.map(|(job, list)| NextJobList { job, list }))
    }

    /// Sets a job list's state (and error), and stamps the job finished once none of its lists
    /// is waiting or running.
    pub async fn set_job_list_state(
        &self,
        job: Uuid,
        list: Uuid,
        state: JobListState,
        error: Option<&str>,
    ) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "update structure_job_lists set state = $3, error = $4 \
             where job_id = $1 and list_id = $2",
        )
        .bind(job)
        .bind(list)
        .bind(state.as_str())
        .bind(error)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update structure_jobs set finished_at = case when exists \
                 (select 1 from structure_job_lists \
                  where job_id = $1 and state in ('waiting', 'running')) \
                 then null else coalesce(finished_at, now()) end \
             where id = $1",
        )
        .bind(job)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Deletes a job and its list rows (a type update that was not committed).
    pub async fn delete_job(&self, job: Uuid) -> Result<(), DbError> {
        sqlx::query("delete from structure_jobs where id = $1")
            .bind(job)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The lists a type update runs over, in running order: the type's own lists by name, then
    /// the lists of the types derived from it by name. Purged lists are left out.
    pub async fn job_lists_for_type(&self, type_id: Uuid) -> Result<Vec<Uuid>, DbError> {
        sqlx::query_scalar(
            "with recursive affected(id) as ( \
                 select $1::uuid union \
                 select child.id from content_types child join affected on child.parent = affected.id \
             ) \
             select lists.id from lists join affected on affected.id = lists.content_type \
             join nodes on nodes.id = lists.id \
             where nodes.purged_at is null \
             order by (lists.content_type <> $1::uuid), lower(nodes.name), nodes.name, lists.id",
        )
        .bind(type_id)
        .fetch_all(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// The job lists being run now (one at most per job), oldest job first.
    pub async fn running_job_lists(&self) -> Result<Vec<NextJobList>, DbError> {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "select jl.job_id, jl.list_id from structure_job_lists jl \
             join structure_jobs j on j.id = jl.job_id \
             where jl.state = 'running' order by j.created_at, j.id, jl.position",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(job, list)| NextJobList { job, list })
            .collect())
    }

    /// The state and error of every migration of a job on a list, oldest first, leaving out the
    /// failed ones a retry has set aside.
    pub async fn job_list_migrations(
        &self,
        job: Uuid,
        list: Uuid,
    ) -> Result<Vec<(MigrationState, Option<String>)>, DbError> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "select state, error from list_migrations \
             where job_id = $1 and list_id = $2 and retired_at is null \
             order by created_at, id",
        )
        .bind(job)
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|(state, error)| Ok((MigrationState::parse(&state)?, error)))
            .collect()
    }

    /// Whether the list is waiting for its turn in a job (and is not running in another): its
    /// migrations and rule scans are held back until it is claimed.
    pub async fn list_waits_for_turn(&self, list: Uuid) -> Result<bool, DbError> {
        sqlx::query_scalar(
            "select exists (select 1 from structure_job_lists where list_id = $1 \
                                 and state = 'waiting') \
                 and not exists (select 1 from structure_job_lists where list_id = $1 \
                                 and state = 'running')",
        )
        .bind(list)
        .fetch_one(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Puts a failed job list back to waiting. Its failed migrations stay as history and no
    /// longer hold their columns, so a new migration starts when its turn comes. Returns false
    /// when the list is not a failed list of the job.
    pub async fn retry_job_list(&self, job: Uuid, list: Uuid) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('job-list-claim', 0))")
            .execute(&mut *tx)
            .await?;
        let reset = sqlx::query(
            "update structure_job_lists set state = 'waiting', error = null \
             where job_id = $1 and list_id = $2 and state = 'failed'",
        )
        .bind(job)
        .bind(list)
        .execute(&mut *tx)
        .await?;
        if reset.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(
            "update list_migrations set retired_at = now() \
             where job_id = $1 and list_id = $2 and state = 'failed' and retired_at is null",
        )
        .bind(job)
        .bind(list)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update structure_jobs set finished_at = null where id = $1")
            .bind(job)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use revisions::ColumnKind;
    use serde_json::json;
    use sqlx::Row;
    use uuid::Uuid;

    use crate::test_support::TestDb;
    use crate::{ColumnMap, StructureStep, item_table};

    use super::{
        BatchRow, BatchValue, Flag, FlagReason, JobListState, MigrationState, NewMigration,
        SqlValue,
    };

    struct Fixture {
        test: TestDb,
        list: Uuid,
        table: String,
        type_id: Uuid,
        old: Uuid,
        new: Uuid,
    }

    /// A list whose item table has a text column `c_1` (old) and a numeric column `c_2` (new).
    async fn fixture() -> Fixture {
        let test = TestDb::create().await;
        let site = Uuid::new_v4();
        let list = Uuid::new_v4();
        let type_id = Uuid::new_v4();
        sqlx::query(
            "insert into nodes (id, kind, site_id, parent_id, name, created_at) \
             values ($1, 'site', $1, null, 'Site', now()), \
                    ($2, 'list', $1, $1, 'List', now())",
        )
        .bind(site)
        .bind(list)
        .execute(test.db.test_pool())
        .await
        .expect("insert nodes");
        sqlx::query(
            "insert into content_types \
                 (id, level_site, name, description, version, record, created_at, created_by) \
             values ($1, null, 'Type', '', 1, '{}'::jsonb, '', '{}'::jsonb)",
        )
        .bind(type_id)
        .execute(test.db.test_pool())
        .await
        .expect("insert type");
        let table_no: i32 = sqlx::query_scalar(
            "insert into lists (id, site, content_type) values ($1, $2, $3) returning table_no",
        )
        .bind(list)
        .bind(site)
        .bind(type_id)
        .fetch_one(test.db.test_pool())
        .await
        .expect("insert list");
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, kind) in [
            (
                old,
                ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
            ),
            (
                new,
                ColumnKind::Number {
                    decimals: None,
                    min: None,
                    max: None,
                },
            ),
        ] {
            sqlx::query(
                "insert into list_columns_def \
                     (id, name, description, grp, kind, created_at, created_by) \
                 values ($1, 'C', '', '', $2, '', '{}'::jsonb)",
            )
            .bind(id)
            .bind(serde_json::to_value(kind).expect("serialize kind"))
            .execute(test.db.test_pool())
            .await
            .expect("insert column definition");
        }
        let map = |column, number, pg_type: &str| ColumnMap {
            column,
            group: None,
            column_no: number,
            pg_type: pg_type.into(),
            indexed: false,
            unique: false,
        };
        test.db
            .apply_steps(
                list,
                0,
                &[
                    StructureStep::create_item_table(table_no),
                    StructureStep::add_column(table_no, None, map(old, 1, "text"), false),
                    StructureStep::add_column(table_no, None, map(new, 2, "numeric"), false),
                ],
            )
            .await
            .expect("create tables");
        Fixture {
            test,
            list,
            table: item_table(table_no),
            type_id,
            old,
            new,
        }
    }

    impl Fixture {
        async fn item(&self, version: &str, old: &str) -> Uuid {
            let id = Uuid::new_v4();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "insert into {} (id, version, type_version, created_at, created_by, \
                     modified_at, modified_by, c_1) \
                 values ($1, $2, 1, now(), $3, now(), $3, $4)",
                self.table
            )))
            .bind(id)
            .bind(version)
            .bind(Uuid::new_v4())
            .bind(old)
            .execute(self.test.db.test_pool())
            .await
            .expect("insert item");
            id
        }

        fn new_migration(&self, kind: &str, old: Uuid, new: Uuid) -> NewMigration {
            NewMigration {
                id: Uuid::new_v4(),
                list: self.list,
                job: None,
                kind: kind.into(),
                old_id: old,
                new_id: new,
                rule: json!({"rule": "plain"}),
                source: json!({"table": self.table, "physical": "c_1", "group_id": null}),
                target: json!({"table": self.table, "physical": "c_2", "group_id": null}),
                total: 3,
            }
        }

        async fn start(&self, kind: &str, old: Uuid, new: Uuid) -> bool {
            let mut tx = self.test.db.test_pool().begin().await.expect("begin");
            let started =
                crate::Db::start_migration_on(&mut tx, &self.new_migration(kind, old, new))
                    .await
                    .expect("start migration");
            tx.commit().await.expect("commit");
            started
        }

        async fn unconverted(&self, item: Uuid) -> bool {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select unconverted from {} where id = $1",
                self.table
            )))
            .bind(item)
            .fetch_one(self.test.db.test_pool())
            .await
            .expect("read marker")
        }
    }

    #[tokio::test]
    async fn one_active_migration_per_column() {
        let fx = fixture().await;
        assert!(fx.start("column", fx.old, fx.new).await);
        assert!(!fx.start("column", fx.old, Uuid::new_v4()).await);
        // A rule row on the same column is one more migration of it.
        assert!(!fx.start("rule", fx.old, fx.old).await);
        // Another column is unaffected, and a rule row is a valid kind.
        let other = Uuid::new_v4();
        assert!(fx.start("rule", other, other).await);
        assert_eq!(
            fx.test
                .db
                .active_migrations(fx.list)
                .await
                .expect("active")
                .len(),
            2
        );
        // Once the first is done, the column may be migrated again.
        let first = fx.test.db.active_migrations(fx.list).await.expect("active")[0].id;
        fx.test
            .db
            .set_migration_state(first, MigrationState::Done, None)
            .await
            .expect("finish");
        assert!(fx.start("column", fx.old, Uuid::new_v4()).await);
    }

    #[tokio::test]
    async fn batch_skips_rows_saved_since_read() {
        let fx = fixture().await;
        let (a, b, c) = (
            fx.item("v1", "1").await,
            fx.item("v1", "oops").await,
            fx.item("v1", "3").await,
        );
        fx.start("column", fx.old, fx.new).await;
        let migration = fx.test.db.active_migrations(fx.list).await.expect("active")[0].clone();
        let mut read = fx
            .test
            .db
            .migration_batch(&migration, None, 10)
            .await
            .expect("read");
        read.sort_by_key(|(id, _, _)| *id);
        assert_eq!(read.len(), 3);
        assert!(
            read.iter().any(|(id, version, value)| *id == a
                && version == "v1"
                && *value == Some(json!("1")))
        );
        // c is saved after it was read.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {} set version = 'v2', c_1 = '30', c_2 = 30 where id = $1",
            fx.table
        )))
        .bind(c)
        .execute(fx.test.db.test_pool())
        .await
        .expect("save c");
        let rows: Vec<BatchRow> = read
            .iter()
            .map(|(id, version, _)| BatchRow {
                id: *id,
                version: version.clone(),
                value: if *id == b {
                    BatchValue::Unconvertible { old: json!("oops") }
                } else {
                    BatchValue::Value(SqlValue::Decimal("99".into()))
                },
                shown: None,
                with_shown: false,
            })
            .collect();
        let outcome = fx
            .test
            .db
            .write_migration_batch(&migration, &rows)
            .await
            .expect("write");
        assert_eq!(
            (outcome.written, outcome.skipped, outcome.unconverted),
            (2, 1, 1)
        );

        let value = |item| {
            let table = fx.table.clone();
            let pool = fx.test.db.test_pool().clone();
            async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "select c_2::text from {table} where id = $1"
                )))
                .bind(item)
                .fetch_one(&pool)
                .await
                .expect("read value")
                .get::<Option<String>, _>(0)
            }
        };
        assert_eq!(value(a).await.as_deref(), Some("99"));
        assert_eq!(value(b).await, None);
        // The save's value wins over the copy's.
        assert_eq!(value(c).await.as_deref(), Some("30"));

        let flags = fx.test.db.flags(fx.list, b).await.expect("flags");
        assert_eq!(
            flags,
            vec![Flag {
                item: b,
                column: fx.new,
                reason: FlagReason::Unconverted,
                old_value: Some(json!("oops")),
            }]
        );
        assert!(fx.unconverted(b).await);
        assert!(!fx.unconverted(a).await);
        assert_eq!(fx.test.db.flagged_count(fx.list).await.expect("count"), 1);

        let after = fx.test.db.active_migrations(fx.list).await.expect("active")[0].clone();
        assert_eq!((after.copied, after.unconverted), (3, 1));
        assert_eq!(after.last_id, read.iter().map(|(id, _, _)| *id).max());
        // The next page starts after it.
        assert!(
            fx.test
                .db
                .migration_batch(&after, after.last_id, 10)
                .await
                .expect("next page")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn flags_keep_the_row_flag_in_step() {
        let fx = fixture().await;
        let item = fx.item("v1", "x").await;
        let other = Uuid::new_v4();
        let flag = |column, reason| Flag {
            item,
            column,
            reason,
            old_value: None,
        };
        let mut tx = fx.test.db.test_pool().begin().await.expect("begin");
        crate::Db::flag_items_on(
            &mut tx,
            fx.list,
            &[
                flag(fx.new, FlagReason::Required),
                flag(other, FlagReason::Unique),
            ],
        )
        .await
        .expect("flag");
        tx.commit().await.expect("commit");
        assert!(fx.unconverted(item).await);
        assert_eq!(
            fx.test.db.flags(fx.list, item).await.expect("flags").len(),
            2
        );

        // One flag cleared: the row stays flagged.
        let mut tx = fx.test.db.test_pool().begin().await.expect("begin");
        let cleared = crate::Db::clear_flags_on(&mut tx, fx.list, item, &[fx.new])
            .await
            .expect("clear");
        assert_eq!(cleared, 1);
        tx.commit().await.expect("commit");
        assert!(fx.unconverted(item).await);

        // The last one cleared: the row is unflagged, and a rolled-back clear changes nothing.
        let mut tx = fx.test.db.test_pool().begin().await.expect("begin");
        crate::Db::clear_flags_on(&mut tx, fx.list, item, &[other])
            .await
            .expect("clear");
        tx.rollback().await.expect("rollback");
        assert!(fx.unconverted(item).await);
        let mut tx = fx.test.db.test_pool().begin().await.expect("begin");
        crate::Db::clear_flags_on(&mut tx, fx.list, item, &[other])
            .await
            .expect("clear");
        tx.commit().await.expect("commit");
        assert!(!fx.unconverted(item).await);
        assert_eq!(fx.test.db.flagged_count(fx.list).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn clearing_waits_for_a_concurrent_flag_and_keeps_the_marker() {
        let fx = fixture().await;
        let item = fx.item("v1", "x").await;
        let other = Uuid::new_v4();
        let flag = |column, reason| Flag {
            item,
            column,
            reason,
            old_value: None,
        };
        let pool = fx.test.db.test_pool().clone();
        let mut setup = pool.begin().await.expect("begin");
        crate::Db::flag_items_on(&mut setup, fx.list, &[flag(other, FlagReason::Unique)])
            .await
            .expect("flag other");
        setup.commit().await.expect("commit");

        // tx1 adds a flag and holds the item row.
        let mut tx1 = pool.begin().await.expect("begin");
        crate::Db::flag_items_on(&mut tx1, fx.list, &[flag(fx.new, FlagReason::Required)])
            .await
            .expect("flag new");
        // tx2 clears the other flag: it must wait for tx1.
        let (list, pool2) = (fx.list, pool.clone());
        let clearing = tokio::spawn(async move {
            let mut tx2 = pool2.begin().await.expect("begin");
            crate::Db::clear_flags_on(&mut tx2, list, item, &[other])
                .await
                .expect("clear");
            tx2.commit().await.expect("commit");
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(!clearing.is_finished(), "the clear must wait for the flag");
        tx1.commit().await.expect("commit");
        clearing.await.expect("clear task");
        assert!(fx.unconverted(item).await);
        assert_eq!(
            fx.test.db.flags(fx.list, item).await.expect("flags").len(),
            1
        );
    }

    #[tokio::test]
    async fn batch_refuses_tables_that_are_not_the_lists() {
        let fx = fixture().await;
        fx.start("column", fx.old, fx.new).await;
        let mut migration = fx.test.db.active_migrations(fx.list).await.expect("active")[0].clone();
        migration.target = json!({"table": "lt_999999", "physical": "c_2", "group_id": null});
        let row = BatchRow {
            id: Uuid::new_v4(),
            version: "v1".into(),
            value: BatchValue::Empty,
            shown: None,
            with_shown: false,
        };
        assert!(
            fx.test
                .db
                .write_migration_batch(&migration, &[row])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn job_lists_run_in_position_order() {
        let fx = fixture().await;
        let lists = [fx.list, Uuid::new_v4(), Uuid::new_v4()];
        // Two more real lists so the foreign keys hold.
        for list in &lists[1..] {
            sqlx::query(
                "insert into nodes (id, kind, site_id, parent_id, name, created_at) \
                 select $1, 'list', site_id, site_id, left($1::text, 8), now() from nodes where id = $2",
            )
            .bind(list)
            .bind(fx.list)
            .execute(fx.test.db.test_pool())
            .await
            .expect("insert node");
            sqlx::query(
                "insert into lists (id, site, content_type) \
                 select $1, site, content_type from lists where id = $2",
            )
            .bind(list)
            .bind(fx.list)
            .execute(fx.test.db.test_pool())
            .await
            .expect("insert list");
        }
        assert!(
            fx.test
                .db
                .claim_next_job_list()
                .await
                .expect("none")
                .is_none()
        );
        let job = fx
            .test
            .db
            .create_job(fx.type_id, 1, None, &lists)
            .await
            .expect("create job");
        let db = &fx.test.db;
        for (index, list) in lists.iter().enumerate() {
            let next = db
                .claim_next_job_list()
                .await
                .expect("next")
                .expect("a list");
            assert_eq!((next.job, next.list), (job, *list), "position {index}");
            // One list runs at a time.
            assert!(db.claim_next_job_list().await.expect("blocked").is_none());
            let progress = db
                .job_progress(fx.type_id)
                .await
                .expect("progress")
                .expect("job");
            assert!(!progress.finished);
            let state = if index == 1 {
                JobListState::Failed
            } else {
                JobListState::Done
            };
            let error = (index == 1).then_some("lock timeout");
            db.set_job_list_state(job, *list, state, error)
                .await
                .expect("finish list");
        }
        assert!(db.claim_next_job_list().await.expect("none left").is_none());
        let progress = db
            .job_progress(fx.type_id)
            .await
            .expect("progress")
            .expect("job");
        assert!(progress.finished);
        assert_eq!(progress.type_version, 1);
        let states: Vec<_> = progress
            .lists
            .iter()
            .map(|l| (l.position, l.state))
            .collect();
        assert_eq!(
            states,
            vec![
                (0, JobListState::Done),
                (1, JobListState::Failed),
                (2, JobListState::Done)
            ]
        );
        assert_eq!(progress.lists[1].error.as_deref(), Some("lock timeout"));
    }
}
