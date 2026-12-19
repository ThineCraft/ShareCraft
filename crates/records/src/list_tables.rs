//! Physical PostgreSQL tables generated for each list.

use std::{collections::HashMap, future::Future};

use collab_core::ids::{NodeId, UserId};
use revisions::ColumnKind;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder, Row, Transaction};
use table_core::convert::ConvertRule;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::events::record;
use crate::list_migrations::unfinished_classes_on;
use crate::{
    AccessError, Db, DbError, FieldMove, Flag, FlipSpec, GroupFlip, NewEvent, NodeKind, Perms,
    RuleKind,
};

/// How many flags a switched-off rule takes off items in one transaction.
const CLEAR_BATCH: i64 = 10_000;

const LOCK_NOT_AVAILABLE: &str = "55P03";
const QUERY_CANCELED: &str = "57014";
const UNIQUE_VIOLATION: &str = "23505";
const UNDEFINED_TABLE: &str = "42P01";
const UNDEFINED_COLUMN: &str = "42703";
/// One list's structure lock, keyed by its identifier so that schemas sharing a database never
/// contend (see [`Db::with_list_structure_lock`]).
const LIST_STRUCTURE_TRY_LOCK: &str =
    "select pg_try_advisory_lock(hashtextextended('list-structure:' || $1::text, 0))";
const LIST_STRUCTURE_UNLOCK: &str =
    "select pg_advisory_unlock(hashtextextended('list-structure:' || $1::text, 0))";
/// The same lock taken for the rest of a transaction, by a purge.
const LIST_STRUCTURE_TRY_XACT_LOCK: &str =
    "select pg_try_advisory_xact_lock(hashtextextended('list-structure:' || $1::text, 0))";
const PENDING_LIST_LIMIT: i64 = 10;

/// Drops one list's generated tables and removes its metadata on an existing connection, which
/// must be inside a transaction.
///
/// Returns false, leaving the metadata pending for a later retry, when a structure run holds the
/// list's structure lock or a drop waits longer than two seconds for a table lock. The two-second
/// lock timeout applies only to the drops: the transaction's own timeout is restored afterwards.
pub(crate) async fn purge_list_on(conn: &mut PgConnection, list: Uuid) -> Result<bool, DbError> {
    let table_no: Option<i32> =
        sqlx::query_scalar("select table_no from lists where id = $1 for update")
            .bind(list)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(table_no) = table_no else {
        return Ok(true);
    };
    // Held to the end of the transaction, so no structure run starts on the list meanwhile.
    let locked: bool = sqlx::query_scalar(LIST_STRUCTURE_TRY_XACT_LOCK)
        .bind(list)
        .fetch_one(&mut *conn)
        .await?;
    if !locked {
        mark_purge_pending(conn, list).await?;
        return Ok(false);
    }
    let lock_timeout: String = sqlx::query_scalar("select current_setting('lock_timeout')")
        .fetch_one(&mut *conn)
        .await?;
    let purged = drop_list_tables(conn, list, table_no).await;
    // A rollback to the savepoint already undoes the local setting; a released savepoint keeps
    // it, so it is put back on every path that leaves the transaction usable.
    if purged.is_ok() {
        sqlx::query("select set_config('lock_timeout', $1, true)")
            .bind(&lock_timeout)
            .execute(&mut *conn)
            .await?;
    }
    purged
}

/// Marks a list whose purge could not finish pending, and advances its structure generation so
/// that a structure run already under way cannot clear the flag when it completes.
async fn mark_purge_pending(conn: &mut PgConnection, list: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "update lists set structure_pending = true, \
             structure_generation = structure_generation + 1 \
         where id = $1",
    )
    .bind(list)
    .execute(conn)
    .await?;
    Ok(())
}

async fn drop_list_tables(
    conn: &mut PgConnection,
    list: Uuid,
    table_no: i32,
) -> Result<bool, DbError> {
    let physicals: Vec<String> = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and physical is not null",
    )
    .bind(list)
    .fetch_all(&mut *conn)
    .await?;
    let prefix = format!("{}_g_", item_table(table_no));
    let mut group_nos = physicals
        .iter()
        .map(|physical| number_after(physical, &prefix))
        .collect::<Result<Vec<i32>, DbError>>()?;
    // Nested group tables reference their parent group's table, so drop the
    // newest (deepest) first.
    group_nos.sort_unstable_by(|a, b| b.cmp(a));
    sqlx::query("savepoint purge_list_tables")
        .execute(&mut *conn)
        .await?;
    sqlx::query("set local lock_timeout = '2s'")
        .execute(&mut *conn)
        .await?;
    for group_no in group_nos {
        let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop table if exists {}",
            group_table(table_no, group_no)
        )))
        .execute(&mut *conn)
        .await;
        if leave_purge_pending(conn, list, dropped).await? {
            return Ok(false);
        }
    }
    let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table if exists {}",
        item_table(table_no)
    )))
    .execute(&mut *conn)
    .await;
    if leave_purge_pending(conn, list, dropped).await? {
        return Ok(false);
    }
    sqlx::query("delete from lists where id = $1")
        .bind(list)
        .execute(&mut *conn)
        .await?;
    sqlx::query("release savepoint purge_list_tables")
        .execute(conn)
        .await?;
    Ok(true)
}

async fn leave_purge_pending(
    conn: &mut PgConnection,
    list: Uuid,
    result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>,
) -> Result<bool, DbError> {
    match result {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error))
            if matches!(
                error.code().as_deref(),
                Some(LOCK_NOT_AVAILABLE) | Some(QUERY_CANCELED)
            ) =>
        {
            sqlx::query("rollback to savepoint purge_list_tables")
                .execute(&mut *conn)
                .await?;
            mark_purge_pending(conn, list).await?;
            Ok(true)
        }
        Err(error) => Err(DbError::from(error)),
    }
}

/// The generated item-table name for a list's permanent table number.
#[must_use]
pub fn item_table(table_no: i32) -> String {
    format!("lt_{table_no}")
}

/// The generated table name for one repeating group of a list.
#[must_use]
pub fn group_table(table_no: i32, group_no: i32) -> String {
    format!("lt_{table_no}_g_{group_no}")
}

fn column_name(column_no: i32) -> String {
    format!("c_{column_no}")
}

fn shown_name(column_no: i32) -> String {
    format!("c_{column_no}_shown")
}

/// The PostgreSQL value type for a column kind and whether it also has a shown-text column.
#[must_use]
pub fn pg_type(kind: &ColumnKind) -> (&'static str, bool) {
    match kind {
        ColumnKind::Text { .. } => ("text", false),
        ColumnKind::Number { .. } => ("numeric", false),
        ColumnKind::Currency { .. } => ("numeric(19,4)", false),
        ColumnKind::Date { time: false } => ("date", false),
        ColumnKind::Date { time: true } => ("timestamptz", false),
        ColumnKind::YesNo { .. } => ("boolean", false),
        ColumnKind::Choice {
            multiple: false, ..
        } => ("text", false),
        ColumnKind::Choice { multiple: true, .. } => ("text[]", false),
        ColumnKind::Person {
            multiple: false, ..
        }
        | ColumnKind::Lookup { .. } => ("uuid", true),
        ColumnKind::Person { multiple: true, .. } => ("uuid[]", true),
    }
}

/// One field's stable mapping to a generated physical column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnMap {
    /// The reusable column definition.
    pub column: Uuid,
    /// The repeating group whose table holds it, or the item table when absent.
    pub group: Option<Uuid>,
    /// The number in its generated `c_<n>` name.
    pub column_no: i32,
    /// The PostgreSQL type recorded when the column was created.
    pub pg_type: String,
    /// Whether an index currently covers the physical value column.
    pub indexed: bool,
    /// Whether that covering index is unique.
    pub unique: bool,
}

impl ColumnMap {
    fn shown(&self) -> bool {
        matches!(self.pg_type.as_str(), "uuid" | "uuid[]")
    }
}

/// One content-type group's stable mapping to an optional generated table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMap {
    /// The group's lasting identifier.
    pub group: Uuid,
    /// Its nearest repeating ancestor, if one exists.
    pub parent_group: Option<Uuid>,
    /// Whether this group gets its own table.
    pub repeating: bool,
    /// The number in its generated group-table name, only for repeating groups.
    pub group_no: Option<i32>,
    /// Whether the repeating table has its `item_id` index.
    pub item_indexed: bool,
    /// Whether the repeating table has its `parent_entry_id` index.
    pub parent_indexed: bool,
}

/// The physical mapping and allocation counters for one list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListMap {
    /// The list's identifier.
    pub list: Uuid,
    /// The number in its generated item-table name.
    pub table_no: i32,
    /// The next unused generated field-column number.
    pub next_column: i32,
    /// The next unused generated repeating-group number.
    pub next_group: i32,
    /// Whether a previous structure run stopped before finishing.
    pub structure_pending: bool,
    /// Whether the generated item table already exists.
    pub item_exists: bool,
    /// Field mappings by column identifier.
    pub columns: HashMap<Uuid, ColumnMap>,
    /// Group mappings by group identifier.
    pub groups: HashMap<Uuid, GroupMap>,
    /// The rules that were switched on for a column and finished flagging the items that broke
    /// them. A plan that sees a rule wanted and not here starts it; one that sees a rule here
    /// and not wanted clears it.
    pub rules: Vec<(Uuid, RuleKind)>,
    /// Whether a refill of the item rows from Git is still to be done (columns were added): rule
    /// scans wait for it, or they would judge empty rows that are about to be filled.
    pub refill_pending: bool,
    /// The group flips (single to repeating or back) that are finished, oldest first: a rebuild
    /// from Git reads an item saved before one in the shape the group had then.
    pub flips: Vec<GroupFlip>,
    /// The moves of fields between the item level and a repeating group that are switched in,
    /// oldest first: a rebuild from Git reads an item saved before one in the old shape.
    pub moves: Vec<FieldMove>,
}

/// One value bound into a generated list column.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    /// SQL null.
    Null,
    /// Plain text.
    Text(String),
    /// A decimal encoded as text and cast by PostgreSQL.
    Decimal(String),
    /// An ISO calendar date.
    Date(String),
    /// An RFC 3339 instant.
    DateTime(String),
    /// A boolean.
    Bool(bool),
    /// A UUID.
    Uuid(Uuid),
    /// A text array.
    TextArray(Vec<String>),
    /// A UUID array.
    UuidArray(Vec<Uuid>),
}

/// One repeating-group row ready for a generated table.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupRow {
    /// Logical group identifier used to find its generated table.
    pub group: Uuid,
    /// Lasting entry identifier.
    pub id: Uuid,
    /// Parent repeating entry, when nested.
    pub parent_entry_id: Option<Uuid>,
    /// Zero-based order within its group and parent.
    pub pos: i32,
    /// Generated column names and checked values.
    pub values: Vec<(String, SqlValue)>,
}

/// The entries a save writes into the new group table of a group flip that is copying: the item's
/// rows in that table are replaced by `rows`.
#[derive(Clone, Debug, PartialEq)]
pub struct DualGroup {
    /// The generated group table, which the group's map does not name yet.
    pub table: String,
    /// The item's entries there, none when the group has no value.
    pub rows: Vec<GroupRow>,
}

/// The generated item row and repeating-group rows for one complete item.
#[derive(Clone, Debug, PartialEq)]
pub struct RowSet {
    /// Item identifier.
    pub id: Uuid,
    /// Content-type version.
    pub type_version: u32,
    /// Creation timestamp.
    pub created_at: String,
    /// Creator identifier.
    pub created_by: Uuid,
    /// Latest timestamp.
    pub modified_at: String,
    /// Latest actor identifier.
    pub modified_by: Uuid,
    /// Generated item-column names and values.
    pub item: Vec<(String, SqlValue)>,
    /// Complete repeating-group rows.
    pub groups: Vec<GroupRow>,
    /// Converted values for the new columns of migrations that are copying, written in the same
    /// statement as `item`: physical column and value.
    pub dual: Vec<(String, SqlValue)>,
    /// The entries of the new group tables of group flips that are copying, written with the
    /// item's own group rows.
    pub dual_groups: Vec<DualGroup>,
    /// The `unconverted` flags this item has for the columns in `flag_scope`.
    pub flags: Vec<Flag>,
    /// The columns whose `unconverted` flag this row set decides: a flag on one of them that is
    /// not in `flags` is cleared.
    pub flag_scope: Vec<Uuid>,
    /// The unfinished migrations the rows were made with: each id, and whether it still writes
    /// both columns (before its switch). A save is refused if they differ inside its transaction.
    /// A repair passes `Some` too, built from the migrations it read when it made the rows.
    pub planned: Option<Vec<(Uuid, bool)>>,
}

/// One authoritative item row prepared for a batched list repair transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct ListItemRepair {
    /// Accepted list-ref commit mirrored as the row version.
    pub version: String,
    /// Generated item and group rows.
    pub rows: RowSet,
    /// Bin deletion time, when the item is deleted.
    pub deleted_at: Option<String>,
    /// Bin stage 1 or 2, when the item is deleted.
    pub bin_stage: Option<i16>,
}

async fn insert_repaired_item(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    physicals: &HashMap<Uuid, String>,
    repair: &ListItemRepair,
    marked: bool,
) -> Result<(), DbError> {
    let rows = &repair.rows;
    let type_version = i32::try_from(rows.type_version).map_err(DbError::new)?;
    let mut item_query = QueryBuilder::<Postgres>::new(format!(
        "insert into {table} (id, version, type_version, created_at, created_by, \
         modified_at, modified_by, deleted_at, bin_stage, deleted_with, unconverted"
    ));
    for (column, _) in rows.item.iter().chain(&rows.dual) {
        item_query.push(", ").push(column);
    }
    item_query.push(") values (");
    item_query
        .push_bind(rows.id)
        .push(", ")
        .push_bind(&repair.version)
        .push(", ")
        .push_bind(type_version)
        .push(", ")
        .push_bind(&rows.created_at)
        .push("::timestamptz, ")
        .push_bind(rows.created_by)
        .push(", ")
        .push_bind(&rows.modified_at)
        .push("::timestamptz, ")
        .push_bind(rows.modified_by)
        .push(", ")
        .push_bind(repair.deleted_at.as_deref())
        .push("::timestamptz, ")
        .push_bind(repair.bin_stage)
        .push(", ")
        .push_bind(repair.deleted_at.as_ref().map(|_| rows.id))
        .push(", ")
        .push_bind(marked);
    for (column, value) in rows.item.iter().chain(&rows.dual) {
        item_query.push(", ");
        set_value(&mut item_query, column, value)
            .map_err(|error| DbError::new(error.to_string()))?;
    }
    item_query.push(")").build().execute(&mut **tx).await?;

    for dual in &rows.dual_groups {
        if !safe_table(&dual.table) {
            return Err(DbError::new("unsafe generated group table identifier"));
        }
        for group in &dual.rows {
            insert_entry(tx, &dual.table, rows.id, group).await?;
        }
    }
    for group in &rows.groups {
        let physical = physicals
            .get(&group.group)
            .ok_or_else(|| DbError::new("repaired item group has no physical table"))?;
        let mut group_query = QueryBuilder::<Postgres>::new(format!(
            "insert into {physical} (id, item_id, parent_entry_id, pos"
        ));
        for (column, _) in &group.values {
            group_query.push(", ").push(column);
        }
        group_query.push(") values (");
        group_query
            .push_bind(group.id)
            .push(", ")
            .push_bind(rows.id)
            .push(", ")
            .push_bind(group.parent_entry_id)
            .push(", ")
            .push_bind(group.pos);
        for (column, value) in &group.values {
            group_query.push(", ");
            set_value(&mut group_query, column, value)
                .map_err(|error| DbError::new(error.to_string()))?;
        }
        group_query.push(")").build().execute(&mut **tx).await?;
    }
    Ok(())
}

/// Inserts one entry row into a group table, in the shape the item's own group rows have.
async fn insert_entry(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    item: Uuid,
    group: &GroupRow,
) -> Result<(), DbError> {
    let mut query = QueryBuilder::<Postgres>::new(format!(
        "insert into {table} (id, item_id, parent_entry_id, pos"
    ));
    for (column, _) in &group.values {
        query.push(", ").push(column);
    }
    query.push(") values (");
    query
        .push_bind(group.id)
        .push(", ")
        .push_bind(item)
        .push(", ")
        .push_bind(group.parent_entry_id)
        .push(", ")
        .push_bind(group.pos);
    for (column, value) in &group.values {
        query.push(", ");
        set_value(&mut query, column, value).map_err(|error| DbError::new(error.to_string()))?;
    }
    query.push(")").build().execute(&mut **tx).await?;
    Ok(())
}

/// One deleted item as its generated table records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListBinRow {
    /// Item identifier.
    pub item: Uuid,
    /// Current list-ref commit mirrored by the row.
    pub version: String,
    /// When it first entered the bin.
    pub deleted_at: OffsetDateTime,
    /// Its current recycle-bin stage, 1 or 2.
    pub stage: i16,
}

/// One list-bin item deleted at least [`crate::BIN_DAYS`] days ago.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueListItem {
    /// List containing the item.
    pub list: Uuid,
    /// Item identifier.
    pub item: Uuid,
    /// Current list-ref commit mirrored by the row.
    pub version: String,
    /// When the item was deleted.
    pub deleted_at: OffsetDateTime,
    /// Current recycle-bin stage, 1 or 2.
    pub stage: i16,
}

/// The PostgreSQL half of one authoritative list-bin commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListBinAction {
    /// Put a live row in stage 1.
    Delete,
    /// Make a deleted row live again.
    Restore,
    /// Move a stage-1 row into stage 2.
    SecondStage,
    /// Remove a stage-2 row and its cascading group rows.
    Purge,
}

/// A transactional list-item write was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum WriteRefused {
    /// The actor no longer has the needed permission.
    #[error(transparent)]
    Access(#[from] AccessError),
    /// The item version no longer matches the caller's base.
    #[error("the item changed")]
    Changed,
    /// A unique generated index refused a value; carries its constraint name when PostgreSQL did.
    #[error("a unique list value is already used")]
    Unique(Option<String>),
    /// A database value refusal that is safe to take back, optionally naming its field or group
    /// or carrying the PostgreSQL constraint that refused it.
    #[error("a list value was refused")]
    Invalid {
        /// The logical field or group, when it was known at the refusal site.
        column: Option<Uuid>,
        /// The generated PostgreSQL column, when PostgreSQL named it.
        physical: Option<String>,
        /// PostgreSQL's constraint name, when the database supplied one.
        constraint: Option<String>,
    },
    /// The generated structure changed while the item was being saved.
    #[error("the list structure is not ready for this write")]
    StructurePending,
    /// A generated item or repeating-group table was dropped outside ShareCraft.
    #[error("a generated list table is missing")]
    MissingTable,
    /// PostgreSQL failed after the write was allowed.
    #[error("the allowed list write failed: {0}")]
    Failed(DbError),
    /// COMMIT failed, so the outcome is not known.
    #[error("the list write commit outcome is unknown: {0}")]
    CommitOutcomeUnknown(DbError),
}

/// A physical column in an item or group table, as a migration reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    /// The list item-table number.
    pub table_no: i32,
    /// The generated field-column number.
    pub column_no: i32,
    /// The containing repeating group, if any.
    pub group: Option<Uuid>,
}

/// One independently applied physical-structure operation.
#[derive(Clone, Debug, PartialEq)]
pub enum StructureStep {
    /// Create the list's base item table.
    CreateItemTable {
        /// The number in the generated table name.
        table_no: i32,
    },
    /// Create and record a repeating group table.
    AddGroup {
        /// The list item-table number.
        table_no: i32,
        /// The mapping recorded with the new table.
        map: GroupMap,
    },
    /// Record a single group, which has no table of its own.
    RecordGroup {
        /// The mapping to record.
        map: GroupMap,
    },
    /// Add and record one logical field and its optional shown-text column.
    AddColumn {
        /// The list item-table number.
        table_no: i32,
        /// The containing repeating group's physical number, if any.
        group_no: Option<i32>,
        /// The mapping recorded with the new column.
        map: ColumnMap,
        /// Whether to add the paired shown-text column.
        shown: bool,
    },
    /// Add a field index.
    CreateIndex {
        /// The list item-table number.
        table_no: i32,
        /// The containing repeating group's physical number, if any.
        group_no: Option<i32>,
        /// The logical column identifier, used only for duplicate-value warnings.
        column: Uuid,
        /// The generated field-column number.
        column_no: i32,
        /// Whether the index enforces uniqueness.
        unique: bool,
        /// Whether to build it `CONCURRENTLY`, outside a transaction. See
        /// [`StructureStep::concurrent`].
        concurrently: bool,
    },
    /// Drop a generated field index whose use no longer requests it.
    DropIndex {
        /// The list item-table number.
        table_no: i32,
        /// The containing repeating group's physical number, if any.
        group_no: Option<i32>,
        /// The logical column whose mapping is updated.
        column: Uuid,
        /// The generated field-column number.
        column_no: i32,
        /// Whether the generated index being dropped is unique.
        unique: bool,
        /// Whether to drop it concurrently for an existing table.
        concurrently: bool,
    },
    /// Add one of a repeating group table's fixed relationship indexes.
    CreateGroupIndex {
        /// The list item-table number.
        table_no: i32,
        /// The generated repeating-group number.
        group_no: i32,
        /// Whether this is the `parent_entry_id` index rather than `item_id`.
        parent: bool,
        /// Whether to build it `CONCURRENTLY`, outside a transaction. See
        /// [`StructureStep::concurrent`].
        concurrently: bool,
    },
    /// Drop one logical field and forget its mapping.
    DropColumn {
        /// The list item-table number.
        table_no: i32,
        /// The containing repeating group's physical number, if any.
        group_no: Option<i32>,
        /// The mapping to remove.
        map: ColumnMap,
    },
    /// Drop or forget a group and remove its mapping.
    DropGroup {
        /// The list item-table number.
        table_no: i32,
        /// The mapping to remove.
        map: GroupMap,
    },
    /// Start copying a replaced column into its replacement.
    ///
    /// Adds the replacement's physical column and records the migration in one transaction. The
    /// column map is not touched: the list keeps being served from the old column until the
    /// migration switches.
    StartMigration {
        /// The list.
        list: Uuid,
        /// The column being replaced, mapped now.
        old: Uuid,
        /// The replacing column, not mapped yet.
        new: Uuid,
        /// How the old values become the new ones.
        rule: ConvertRule,
        /// Where the old values are.
        source: Location,
        /// The number of the new physical column.
        target_column_no: i32,
        /// The new physical column's PostgreSQL type.
        pg_type: String,
        /// Whether the new column has a paired shown-text column.
        shown: bool,
        /// The containing repeating group of the new column, if any.
        group: Option<Uuid>,
    },
    /// Start flagging the items that break a rule a column has newly been given.
    ///
    /// Records a `rule` migration in one transaction and does nothing else: the migration worker
    /// scans the column in batches, flags the items, and for `unique` builds the index last. A
    /// column that already has such a migration unfinished is left as it is.
    FlagRule {
        /// The list item-table number.
        table_no: i32,
        /// The column the rule is on, in the item table.
        column: Uuid,
        /// Its physical name, `c_<n>`.
        physical: String,
        /// The rule.
        rule: RuleKind,
    },
    /// Switch a rule off for a column: stop its scan, take its flags off the items in batches and
    /// forget that it was applied.
    ClearRule {
        /// The list item-table number.
        table_no: i32,
        /// The column the rule was on.
        column: Uuid,
        /// The rule.
        rule: RuleKind,
    },
    /// Start switching a group between single and repeating.
    ///
    /// Makes the group's new places (its table, or new item-table columns) and records the
    /// migration in one transaction. Nothing is mapped: the list keeps being served in the old
    /// shape until the migration switches (see `list_migrations::flips`).
    StartGroupFlip {
        /// The list.
        list: Uuid,
        /// The list item-table number.
        table_no: i32,
        /// The group.
        group: Uuid,
        /// What the flip does: its direction, the group table's number and the fields' numbers.
        spec: FlipSpec,
    },
}

impl StructureStep {
    /// A step that creates a list's base item table.
    #[must_use]
    pub fn create_item_table(table_no: i32) -> Self {
        Self::CreateItemTable { table_no }
    }

    /// A step that creates and records a repeating group table.
    #[must_use]
    pub fn add_group(table_no: i32, map: GroupMap) -> Self {
        Self::AddGroup { table_no, map }
    }

    /// A step that records a single group without making a table.
    #[must_use]
    pub fn record_group(map: GroupMap) -> Self {
        Self::RecordGroup { map }
    }

    /// A step that adds and records one field.
    #[must_use]
    pub fn add_column(table_no: i32, group_no: Option<i32>, map: ColumnMap, shown: bool) -> Self {
        Self::AddColumn {
            table_no,
            group_no,
            map,
            shown,
        }
    }

    /// The DDL statement for this step, or none for a metadata-only single group.
    #[must_use]
    pub fn sql(&self) -> Option<String> {
        match self {
            Self::CreateItemTable { table_no } => Some(format!(
                "create table {} (id uuid primary key, version text not null, \
                 type_version int not null, created_at timestamptz not null, \
                 created_by uuid not null, modified_at timestamptz not null, \
                 modified_by uuid not null, deleted_at timestamptz null, \
                 bin_stage smallint null, deleted_with uuid null, \
                 unconverted boolean not null default false)",
                item_table(*table_no)
            )),
            Self::AddGroup { table_no, map } => map.group_no.map(|group_no| {
                format!(
                    "create table {} (id uuid primary key, item_id uuid not null references \
                     {}(id) on delete cascade, parent_entry_id uuid null, pos int not null)",
                    group_table(*table_no, group_no),
                    item_table(*table_no)
                )
            }),
            Self::RecordGroup { .. } => None,
            Self::AddColumn {
                table_no,
                group_no,
                map,
                shown,
            } => {
                let table = physical_table(*table_no, *group_no);
                let mut sql = format!(
                    "alter table {table} add column {} {}",
                    column_name(map.column_no),
                    map.pg_type
                );
                if *shown {
                    sql.push_str(&format!(", add column {} text", shown_name(map.column_no)));
                }
                Some(sql)
            }
            Self::CreateIndex {
                table_no,
                group_no,
                column_no,
                unique,
                concurrently,
                ..
            } => {
                let table = physical_table(*table_no, *group_no);
                let index_name = format!(
                    "lt_{table_no}_c_{column_no}_{}",
                    if *unique { "ux" } else { "ix" }
                );
                let qualifier = if *unique { "unique " } else { "" };
                let how = if *concurrently { "concurrently " } else { "" };
                // The rows the unique index leaves out are the deleted ones and the flagged ones
                // (a flagged duplicate waits for its owner to correct it).
                let predicate = if *unique && group_no.is_none() {
                    " where deleted_at is null and not unconverted"
                } else {
                    ""
                };
                Some(format!(
                    "create {qualifier}index {how}{} on {table} ({}){predicate}",
                    index_name,
                    column_name(*column_no)
                ))
            }
            Self::DropIndex {
                table_no,
                column_no,
                unique,
                concurrently,
                ..
            } => Some(format!(
                "drop index {}if exists lt_{table_no}_c_{column_no}_{}",
                if *concurrently { "concurrently " } else { "" },
                if *unique { "ux" } else { "ix" }
            )),
            Self::CreateGroupIndex {
                table_no,
                group_no,
                parent,
                concurrently,
            } => {
                let suffix = if *parent { "parent" } else { "item" };
                let how = if *concurrently { "concurrently " } else { "" };
                Some(format!(
                    "create index {how}lt_{table_no}_g_{group_no}_{suffix}_ix on {} ({})",
                    group_table(*table_no, *group_no),
                    if *parent {
                        "parent_entry_id"
                    } else {
                        "item_id"
                    }
                ))
            }
            Self::DropColumn {
                table_no,
                group_no,
                map,
            } => {
                let table = physical_table(*table_no, *group_no);
                let mut sql = format!(
                    "alter table {table} drop column {}",
                    column_name(map.column_no)
                );
                if map.shown() {
                    sql.push_str(&format!(", drop column {}", shown_name(map.column_no)));
                }
                Some(sql)
            }
            Self::DropGroup { table_no, map } => map
                .group_no
                .map(|group_no| format!("drop table {}", group_table(*table_no, group_no))),
            Self::StartMigration {
                source,
                target_column_no,
                pg_type,
                shown,
                ..
            } => {
                let mut sql = format!(
                    "alter table {} add column {} {pg_type}",
                    item_table(source.table_no),
                    column_name(*target_column_no)
                );
                if *shown {
                    sql.push_str(&format!(
                        ", add column {} text",
                        shown_name(*target_column_no)
                    ));
                }
                Some(sql)
            }
            Self::FlagRule { .. } | Self::ClearRule { .. } | Self::StartGroupFlip { .. } => None,
        }
    }

    /// Whether the step builds an index `CONCURRENTLY`, so must run outside a transaction.
    ///
    /// A concurrent build waits for every older transaction in the whole database, other
    /// schemas included, so it is kept for tables that may already hold rows. An index on a
    /// table made by the same plan is built plainly, in its own short transaction: the new table
    /// is empty and only its own lock is waited for.
    #[must_use]
    pub fn concurrent(&self) -> bool {
        matches!(
            self,
            Self::CreateIndex {
                concurrently: true,
                ..
            } | Self::DropIndex {
                concurrently: true,
                ..
            } | Self::CreateGroupIndex {
                concurrently: true,
                ..
            }
        )
    }

    /// Whether the step only adds an index (or starts or clears a rule on the items already
    /// stored), so the list can store items without it.
    #[must_use]
    pub fn index(&self) -> bool {
        matches!(
            self,
            Self::CreateIndex { .. }
                | Self::DropIndex { .. }
                | Self::CreateGroupIndex { .. }
                | Self::FlagRule { .. }
                | Self::ClearRule { .. }
                | Self::StartGroupFlip { .. }
        )
    }

    fn index_name(&self) -> Option<String> {
        match self {
            Self::CreateIndex {
                table_no,
                column_no,
                unique,
                ..
            } => Some(format!(
                "lt_{table_no}_c_{column_no}_{}",
                if *unique { "ux" } else { "ix" }
            )),
            Self::DropIndex {
                table_no,
                column_no,
                unique,
                ..
            } => Some(format!(
                "lt_{table_no}_c_{column_no}_{}",
                if *unique { "ux" } else { "ix" }
            )),
            Self::CreateGroupIndex {
                table_no,
                group_no,
                parent,
                ..
            } => Some(format!(
                "lt_{table_no}_g_{group_no}_{}_ix",
                if *parent { "parent" } else { "item" }
            )),
            _ => None,
        }
    }

    fn duplicate_unique_column(&self) -> Option<Uuid> {
        match self {
            Self::CreateIndex {
                column,
                unique: true,
                ..
            } => Some(*column),
            _ => None,
        }
    }

    /// The logical columns and physical tables added and dropped by this step.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        match self {
            Self::CreateItemTable { .. } | Self::AddGroup { .. } => (0, 0, 1, 0),
            Self::AddColumn { .. } | Self::StartMigration { .. } => (1, 0, 0, 0),
            Self::DropColumn { .. } => (0, 1, 0, 0),
            Self::DropGroup { map, .. } if map.repeating => (0, 0, 0, 1),
            Self::RecordGroup { .. }
            | Self::CreateIndex { .. }
            | Self::DropIndex { .. }
            | Self::CreateGroupIndex { .. }
            | Self::DropGroup { .. }
            | Self::FlagRule { .. }
            | Self::ClearRule { .. }
            // The group's table and columns are not counted: nothing is refilled from Git for a
            // flip, the copy fills them.
            | Self::StartGroupFlip { .. } => (0, 0, 0, 0),
        }
    }
}

fn physical_table(table_no: i32, group_no: Option<i32>) -> String {
    group_no.map_or_else(
        || item_table(table_no),
        |group| group_table(table_no, group),
    )
}

fn item_table_index_sql(table_no: i32) -> [String; 2] {
    let table = item_table(table_no);
    [
        format!("create index lt_{table_no}_deleted_at_ix on {table} (deleted_at)"),
        format!(
            "create index lt_{table_no}_modified_ix on {table} \
             (modified_at desc, id desc) where deleted_at is null"
        ),
    ]
}

/// Whether adding columns to an existing item table requires authoritative values to be refilled.
#[must_use]
pub fn needs_column_refill(steps: &[StructureStep]) -> bool {
    !steps
        .iter()
        .any(|step| matches!(step, StructureStep::CreateItemTable { .. }))
        && steps
            .iter()
            .any(|step| matches!(step, StructureStep::AddColumn { .. }))
}

/// The result of applying a sequence of structure steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Every step completed and the list is ready.
    Done,
    /// A DDL lock could not be taken within two seconds; a later run must resume.
    Pending,
    /// A newer structure request arrived while these steps were being applied.
    Changed {
        /// The generation the same lock holder must plan next.
        generation: i64,
    },
}

fn number_after(value: &str, prefix: &str) -> Result<i32, DbError> {
    let number = value
        .strip_prefix(prefix)
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| DbError::new(format!("invalid generated name {value:?}")))?;
    Ok(number)
}

impl Db {
    /// Returns the mirrored version of one live item, when present.
    pub async fn item_version(&self, list: Uuid, item: Uuid) -> Result<Option<String>, DbError> {
        let list = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select version from {} where id = $1 and deleted_at is null",
            item_table(list.table_no)
        )))
        .bind(item)
        .fetch_optional(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Returns one item row's mirrored version, including a row in the list's bin.
    pub async fn any_item_version(
        &self,
        list: Uuid,
        item: Uuid,
    ) -> Result<Option<String>, DbError> {
        let list = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select version from {} where id = $1",
            item_table(list.table_no)
        )))
        .bind(item)
        .fetch_optional(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Lists one keyset page of a list's bin, newest deletion first.
    pub async fn list_bin_page(
        &self,
        list: Uuid,
        stage: i16,
        before: Option<(OffsetDateTime, Uuid)>,
        limit: i64,
    ) -> Result<Vec<ListBinRow>, DbError> {
        if !matches!(stage, 1 | 2) {
            return Err(DbError::new("unknown list bin stage"));
        }
        let list = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(list.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let query = format!(
            "select id, version, deleted_at, coalesce(bin_stage, 1::smallint) from {table} \
             where deleted_at is not null and coalesce(bin_stage, 1) = $1 \
             and ($2::timestamptz is null or (deleted_at, id) < ($2, $3)) \
             order by deleted_at desc, id desc limit $4"
        );
        let (deleted_at, item) = before.unzip();
        let rows: Vec<(Uuid, String, OffsetDateTime, i16)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(stage)
                .bind(deleted_at)
                .bind(item)
                .bind(limit)
                .fetch_all(self.pool())
                .await?;
        Ok(rows
            .into_iter()
            .map(|(item, version, deleted_at, stage)| ListBinRow {
                item,
                version,
                deleted_at,
                stage,
            })
            .collect())
    }

    /// Reads one item's current list-bin row, if it is deleted.
    pub async fn list_bin_item(
        &self,
        list: Uuid,
        item: Uuid,
    ) -> Result<Option<ListBinRow>, DbError> {
        let list = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(list.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let row: Option<(Uuid, String, OffsetDateTime, i16)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select id, version, deleted_at, coalesce(bin_stage, 1::smallint) from {table} \
                 where id = $1 and deleted_at is not null"
            )))
            .bind(item)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.map(|(item, version, deleted_at, stage)| ListBinRow {
            item,
            version,
            deleted_at,
            stage,
        }))
    }

    /// Finds list-bin rows deleted at least [`crate::BIN_DAYS`] days before `now`.
    pub async fn due_list_items(&self, now: OffsetDateTime) -> Result<Vec<DueListItem>, DbError> {
        let lists: Vec<(Uuid, i32)> = sqlx::query_as(
            "select id, table_no from lists \
             where not unavailable and not structure_pending order by id",
        )
        .fetch_all(self.pool())
        .await?;
        let cutoff = now - Duration::days(crate::BIN_DAYS);
        let mut due = Vec::new();
        for (list, table_no) in lists {
            let table = item_table(table_no);
            if !safe_table(&table) {
                return Err(DbError::new("unsafe generated item table identifier"));
            }
            let present: bool = sqlx::query_scalar("select to_regclass($1) is not null")
                .bind(&table)
                .fetch_one(self.pool())
                .await?;
            if !present {
                eprintln!(
                    "sharecraft-records: list {list} bin rows skipped because table {table} is missing"
                );
                continue;
            }
            let rows: Vec<(Uuid, String, OffsetDateTime, i16)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "select id, version, deleted_at, coalesce(bin_stage, 1::smallint) \
                     from {table} where deleted_at is not null and deleted_at <= $1 \
                     order by deleted_at, id"
                )))
                .bind(cutoff)
                .fetch_all(self.pool())
                .await?;
            due.extend(
                rows.into_iter()
                    .map(|(item, version, deleted_at, stage)| DueListItem {
                        list,
                        item,
                        version,
                        deleted_at,
                        stage,
                    }),
            );
        }
        Ok(due)
    }

    /// Re-judges and mirrors one authoritative list-bin commit in one transaction.
    ///
    /// `actor` is absent only for the timed server sweep. Manual operations recheck `needs`
    /// against the list. The row's version and stage are checked after locking the list.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_list_bin(
        &self,
        list: Uuid,
        item: Uuid,
        actor: Option<UserId>,
        needs: Perms,
        expected_version: &str,
        expected_deleted_at: Option<OffsetDateTime>,
        version: &str,
        at: OffsetDateTime,
        action: ListBinAction,
        event: Option<NewEvent>,
    ) -> Result<(), WriteRefused> {
        let mut tx = match actor {
            Some(actor) => {
                let (tx, links, _) = self
                    .lock_chain(actor, NodeId(list), false, None, None, false)
                    .await
                    .map_err(|error| match error {
                        AccessError::Db(error) => AccessError::Unjudged(error),
                        other => other,
                    })?;
                let link = links.last().ok_or(AccessError::NotFound)?;
                if link.node.kind != NodeKind::List || link.node.deleted {
                    return Err(AccessError::NotFound.into());
                }
                link.role
                    .as_ref()
                    .ok_or(AccessError::NotFound)?
                    .require(needs)?;
                tx
            }
            None => self.pool().begin().await.map_err(failed)?,
        };
        let metadata: Option<(i32, bool)> =
            sqlx::query_as("select table_no, unavailable from lists where id = $1 for update")
                .bind(list)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
        let (table_no, unavailable) = metadata.ok_or(AccessError::NotFound)?;
        if unavailable {
            return Err(WriteRefused::Failed(DbError::new("list unavailable")));
        }
        let table = item_table(table_no);
        if !safe_table(&table) {
            return Err(failed(DbError::new(
                "unsafe generated identifier in list bin row",
            )));
        }
        let current: Option<(String, Option<OffsetDateTime>, Option<i16>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select version, deleted_at, bin_stage from {table} where id = $1 for update"
            )))
            .bind(item)
            .fetch_optional(&mut *tx)
            .await
            .map_err(classify_error)?;
        let (current_version, deleted_at, stage) = current.ok_or(AccessError::NotFound)?;
        if current_version != expected_version {
            return Err(WriteRefused::Changed);
        }
        if expected_deleted_at.is_some_and(|expected| deleted_at != Some(expected)) {
            return Err(WriteRefused::Changed);
        }
        match action {
            ListBinAction::Delete => {
                if deleted_at.is_some() {
                    return Err(AccessError::NotFound.into());
                }
                let actor = actor.ok_or_else(|| failed(DbError::new("delete has no actor")))?;
                classify(
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "update {table} set version = $2, modified_at = $3, modified_by = $4, \
                         deleted_at = $3, bin_stage = 1, deleted_with = id where id = $1"
                    )))
                    .bind(item)
                    .bind(version)
                    .bind(at)
                    .bind(actor.0)
                    .execute(&mut *tx)
                    .await,
                )?;
            }
            ListBinAction::Restore => {
                if deleted_at.is_none() {
                    return Err(AccessError::NotFound.into());
                }
                let actor = actor.ok_or_else(|| failed(DbError::new("restore has no actor")))?;
                classify(
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "update {table} set version = $2, modified_at = $3, modified_by = $4, \
                         deleted_at = null, bin_stage = null, deleted_with = null where id = $1"
                    )))
                    .bind(item)
                    .bind(version)
                    .bind(at)
                    .bind(actor.0)
                    .execute(&mut *tx)
                    .await,
                )?;
            }
            ListBinAction::SecondStage => {
                if deleted_at.is_none() {
                    return Err(AccessError::NotFound.into());
                }
                if stage.unwrap_or(1) != 1 {
                    return Err(AccessError::WrongPlace.into());
                }
                match actor {
                    Some(actor) => classify(
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "update {table} set version = $2, modified_at = $3, \
                             modified_by = $4, bin_stage = 2 where id = $1"
                        )))
                        .bind(item)
                        .bind(version)
                        .bind(at)
                        .bind(actor.0)
                        .execute(&mut *tx)
                        .await,
                    )?,
                    None => classify(
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "update {table} set version = $2, modified_at = $3, \
                             bin_stage = 2 where id = $1"
                        )))
                        .bind(item)
                        .bind(version)
                        .bind(at)
                        .execute(&mut *tx)
                        .await,
                    )?,
                }
            }
            ListBinAction::Purge => {
                if deleted_at.is_none() {
                    return Err(AccessError::NotFound.into());
                }
                if actor.is_some() && stage.unwrap_or(1) != 2 {
                    return Err(AccessError::WrongPlace.into());
                }
                classify(
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "delete from {table} where id = $1"
                    )))
                    .bind(item)
                    .execute(&mut *tx)
                    .await,
                )?;
            }
        }
        if let Some(event) = event {
            record(&mut tx, event).await.map_err(failed)?;
        }
        classify(
            sqlx::query("update lists set synced_tip = $2 where id = $1")
                .bind(list)
                .bind(version)
                .execute(&mut *tx)
                .await,
        )?;
        tx.commit()
            .await
            .map_err(|error| WriteRefused::CommitOutcomeUnknown(error.into()))?;
        Ok(())
    }

    /// Marks a list unavailable until Task 11's repair succeeds.
    pub async fn mark_list_unavailable(&self, list: Uuid) -> Result<(), DbError> {
        sqlx::query("update lists set unavailable = true where id = $1")
            .bind(list)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Records a list-ref tip whose item rows are already mirrored.
    pub async fn mark_list_synced(&self, list: Uuid, tip: &str) -> Result<(), DbError> {
        sqlx::query("update lists set synced_tip = $2 where id = $1")
            .bind(list)
            .bind(tip)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Returns every mirrored item identifier and version, including rows in the list's bin.
    pub async fn list_item_versions(&self, list: Uuid) -> Result<HashMap<Uuid, String>, DbError> {
        let row = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(row.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let versions: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select id, version from {table}"
        )))
        .fetch_all(self.pool())
        .await?;
        Ok(versions.into_iter().collect())
    }

    /// Returns mirrored versions for the named item rows, including list-bin rows.
    pub async fn list_item_versions_for(
        &self,
        list: Uuid,
        items: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, DbError> {
        if items.is_empty() {
            return Ok(HashMap::new());
        }
        let row = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(row.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let versions: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select id, version from {table} where id = any($1)"
        )))
        .bind(items)
        .fetch_all(self.pool())
        .await?;
        Ok(versions.into_iter().collect())
    }

    /// Applies every authoritative row change for one list in one repair transaction.
    ///
    /// Rows being rewritten are deleted before any insert, so two unique values may trade
    /// owners. `keep` is supplied for a full comparison and deletes every other mirrored row;
    /// an incremental comparison instead supplies explicit `removed` identifiers. This path
    /// records no event and performs no quota accounting.
    pub async fn repair_list_items(
        &self,
        list: Uuid,
        items: &[ListItemRepair],
        removed: &[Uuid],
        keep: Option<&[Uuid]>,
        tip: &str,
        refill_generation: Option<i64>,
    ) -> Result<u64, DbError> {
        if items.iter().any(|repair| {
            repair
                .rows
                .item
                .iter()
                .chain(&repair.rows.dual)
                .any(|(column, _)| !safe_column(column))
                || repair
                    .rows
                    .groups
                    .iter()
                    .flat_map(|group| &group.values)
                    .any(|(column, _)| !safe_column(column))
        }) {
            return Err(DbError::new(
                "unsafe generated identifier in repaired list item rows",
            ));
        }
        let mut tx = self.pool().begin().await?;
        let table_no: i32 =
            sqlx::query_scalar("select table_no from lists where id = $1 for update")
                .bind(list)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated repaired-list table"));
        }
        let mappings: Vec<(Uuid, String)> = sqlx::query_as(
            "select group_id, physical from list_group_map \
             where list_id = $1 and physical is not null",
        )
        .bind(list)
        .fetch_all(&mut *tx)
        .await?;
        for (_, physical) in &mappings {
            if !safe_table(physical) {
                return Err(DbError::new("unsafe generated group table identifier"));
            }
        }
        let physicals: HashMap<Uuid, String> = mappings.into_iter().collect();

        let mut deleted = 0;
        if let Some(keep) = keep {
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "delete from {table} where not (id = any($1))"
            )))
            .bind(keep)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query(
                "delete from list_item_flags where list_id = $1 and not (item_id = any($2))",
            )
            .bind(list)
            .bind(keep)
            .execute(&mut *tx)
            .await?;
        } else if !removed.is_empty() {
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "delete from {table} where id = any($1)"
            )))
            .bind(removed)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query("delete from list_item_flags where list_id = $1 and item_id = any($2)")
                .bind(list)
                .bind(removed)
                .execute(&mut *tx)
                .await?;
        }
        let rewritten = items
            .iter()
            .map(|repair| repair.rows.id)
            .collect::<Vec<_>>();
        if !rewritten.is_empty() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "delete from {table} where id = any($1)"
            )))
            .bind(&rewritten)
            .execute(&mut *tx)
            .await?;
        }
        // The rows were made again, so their `unconverted` flags are made again from the
        // values: the flags a rewritten item had are replaced by the ones its values give now.
        sqlx::query(
            "delete from list_item_flags \
             where list_id = $1 and item_id = any($2) and reason = 'unconverted'",
        )
        .bind(list)
        .bind(&rewritten)
        .execute(&mut *tx)
        .await?;
        // A row with any flag (the required and unique ones stay) goes in marked, so a flagged
        // duplicate is outside the unique index while its row is made again.
        let mut flagged: std::collections::HashSet<Uuid> = sqlx::query_scalar(
            "select distinct item_id from list_item_flags \
             where list_id = $1 and item_id = any($2)",
        )
        .bind(list)
        .bind(&rewritten)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        flagged.extend(
            items
                .iter()
                .filter(|repair| !repair.rows.flags.is_empty())
                .map(|repair| repair.rows.id),
        );
        for repair in items {
            let marked = flagged.contains(&repair.rows.id);
            insert_repaired_item(&mut tx, &table, &physicals, repair, marked).await?;
        }
        if !rewritten.is_empty() {
            let flags: Vec<Flag> = items
                .iter()
                .flat_map(|repair| repair.rows.flags.iter().cloned())
                .collect();
            if !flags.is_empty() {
                sqlx::query("set local lock_timeout = '2s'")
                    .execute(&mut *tx)
                    .await?;
                Db::flag_items_on(&mut tx, list, &flags).await?;
            }
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update {table} set unconverted = exists \
                     (select 1 from list_item_flags \
                      where list_id = $1 and item_id = {table}.id) \
                 where id = any($2)"
            )))
            .bind(list)
            .bind(&rewritten)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "update lists set synced_tip = $2, unavailable = false, \
                 refill_generation = case when refill_generation = $3 \
                     then null else refill_generation end \
             where id = $1",
        )
        .bind(list)
        .bind(tip)
        .bind(refill_generation)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// Deletes mirrored rows whose identifiers are absent from the current non-purged Git items.
    pub async fn delete_list_items_except(
        &self,
        list: Uuid,
        keep: &[Uuid],
    ) -> Result<u64, DbError> {
        let row = self
            .list(list)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let table = item_table(row.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "delete from {table} where not (id = any($1))"
        )))
        .bind(keep)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected())
    }

    /// Records a completely repaired list tip and allows item operations again.
    pub async fn finish_list_repair(&self, list: Uuid, tip: &str) -> Result<(), DbError> {
        sqlx::query("update lists set synced_tip = $2, unavailable = false where id = $1")
            .bind(list)
            .bind(tip)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Reads one lookup target's shown item-column value as text.
    pub async fn lookup_shown(
        &self,
        list: Uuid,
        map: &ListMap,
        shown: Uuid,
        item: Uuid,
    ) -> Result<Option<String>, DbError> {
        if map.list != list {
            return Err(DbError::new("lookup map belongs to another list"));
        }
        let (table, physical) = match map.columns.get(&shown) {
            Some(column) if column.group.is_none() => (
                item_table(map.table_no),
                if column.shown() {
                    shown_name(column.column_no)
                } else {
                    column_name(column.column_no)
                },
            ),
            Some(_) => return Err(DbError::new("lookup shown column is not on the item")),
            // The column the lookup names was replaced: its replacement shows the text.
            None => {
                let source = self
                    .shown_source(list, shown)
                    .await?
                    .ok_or_else(|| DbError::new("lookup shown column is not on the item"))?;
                (source.table, source.text)
            }
        };
        let value: Option<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {physical}::text from {table} where id = $1 and deleted_at is null"
        )))
        .bind(item)
        .fetch_optional(self.pool())
        .await?;
        Ok(value.flatten())
    }

    /// Whether another item owns one of the supplied entry identifiers in a repeating group.
    pub async fn group_entry_ids_taken(
        &self,
        map: &ListMap,
        group: Uuid,
        item: Uuid,
        entry_ids: &[Uuid],
    ) -> Result<bool, DbError> {
        if entry_ids.is_empty() {
            return Ok(false);
        }
        let group_no = map
            .groups
            .get(&group)
            .filter(|mapping| mapping.repeating)
            .and_then(|mapping| mapping.group_no)
            .ok_or_else(|| DbError::new("missing physical group mapping"))?;
        let table = group_table(map.table_no, group_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated group table identifier"));
        }
        let taken: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select exists(select 1 from {table} where id = any($1) and item_id <> $2)"
        )))
        .bind(entry_ids)
        .bind(item)
        .fetch_one(self.pool())
        .await?;
        Ok(taken)
    }

    /// Re-judges and mirrors one authoritative item commit in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_item(
        &self,
        list: Uuid,
        actor: UserId,
        needs: Perms,
        base: Option<&str>,
        version: &str,
        rows: &RowSet,
        event: NewEvent,
    ) -> Result<(), WriteRefused> {
        let (mut tx, links, _) = self
            .lock_chain(actor, NodeId(list), false, None, None, false)
            .await
            .map_err(|error| match error {
                AccessError::Db(error) => AccessError::Unjudged(error),
                other => other,
            })?;
        let link = links.last().ok_or(AccessError::NotFound)?;
        if link.node.kind != NodeKind::List || link.node.deleted {
            return Err(AccessError::NotFound.into());
        }
        link.role
            .as_ref()
            .ok_or(AccessError::NotFound)?
            .require(needs)?;
        let metadata: Option<(i32, bool)> =
            sqlx::query_as("select table_no, unavailable from lists where id = $1 for update")
                .bind(list)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
        let (table_no, unavailable) = metadata.ok_or(AccessError::NotFound)?;
        if unavailable {
            return Err(WriteRefused::Failed(DbError::new("list unavailable")));
        }
        let table = item_table(table_no);
        if !safe_table(&table)
            || rows
                .item
                .iter()
                .chain(&rows.dual)
                .any(|(column, _)| !safe_column(column))
            || rows
                .groups
                .iter()
                .chain(rows.dual_groups.iter().flat_map(|dual| &dual.rows))
                .flat_map(|group| &group.values)
                .any(|(column, _)| !safe_column(column))
            || rows.dual_groups.iter().any(|dual| !safe_table(&dual.table))
        {
            return Err(failed(DbError::new(
                "unsafe generated identifier in list item rows",
            )));
        }
        let current: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select version from {table} where id = $1"
        )))
        .bind(rows.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(classify_error)?;
        if current.as_deref() != base {
            return Err(WriteRefused::Changed);
        }
        let type_version = i32::try_from(rows.type_version)
            .map_err(|error| WriteRefused::Failed(DbError::new(error)))?;
        let mut item_query = QueryBuilder::<Postgres>::new(format!(
            "insert into {table} (id, version, type_version, created_at, created_by, \
             modified_at, modified_by"
        ));
        for (column, _) in rows.item.iter().chain(&rows.dual) {
            item_query.push(", ").push(column);
        }
        item_query.push(") values (");
        item_query
            .push_bind(rows.id)
            .push(", ")
            .push_bind(version)
            .push(", ")
            .push_bind(type_version)
            .push(", ")
            .push_bind(&rows.created_at)
            .push("::timestamptz, ")
            .push_bind(rows.created_by)
            .push(", ")
            .push_bind(&rows.modified_at)
            .push("::timestamptz, ")
            .push_bind(rows.modified_by);
        for (column, value) in rows.item.iter().chain(&rows.dual) {
            item_query.push(", ");
            set_value(&mut item_query, column, value)?;
        }
        item_query.push(
            ") on conflict (id) do update set \
            version = excluded.version, type_version = excluded.type_version, \
            modified_at = excluded.modified_at, modified_by = excluded.modified_by",
        );
        for (column, _) in rows.item.iter().chain(&rows.dual) {
            item_query
                .push(", ")
                .push(column)
                .push(" = excluded.")
                .push(column);
        }
        classify(item_query.build().execute(&mut *tx).await)?;
        // The rows were made with the migrations the caller saw. If that set has changed (one
        // started, switched or ended since), the save is refused as `structure_pending` and taken
        // back. The switch touches no item rows: what keeps a copy correct against a save is the
        // dual write above, which puts the converted value into the new column in this same
        // statement.
        if let Some(planned) = &rows.planned {
            let now = unfinished_classes_on(&mut tx, list).await.map_err(failed)?;
            if &now != planned {
                return Err(WriteRefused::StructurePending);
            }
        }
        let mappings: Vec<(Uuid, String)> = sqlx::query_as(
            "select group_id, physical from list_group_map \
             where list_id = $1 and physical is not null",
        )
        .bind(list)
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        for (_, physical) in &mappings {
            if !safe_table(physical) {
                return Err(failed(DbError::new(
                    "unsafe generated group table identifier",
                )));
            }
            classify(
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "delete from {physical} where item_id = $1"
                )))
                .bind(rows.id)
                .execute(&mut *tx)
                .await,
            )?;
        }
        // The new group tables of flips that are copying: this save's entries replace the item's.
        for dual in &rows.dual_groups {
            classify(
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "delete from {} where item_id = $1",
                    dual.table
                )))
                .bind(rows.id)
                .execute(&mut *tx)
                .await,
            )?;
            for group in &dual.rows {
                insert_entry(&mut tx, &dual.table, rows.id, group)
                    .await
                    .map_err(failed)?;
            }
        }
        let physicals: HashMap<Uuid, String> = mappings.into_iter().collect();
        for group in &rows.groups {
            let physical = physicals
                .get(&group.group)
                .ok_or(WriteRefused::StructurePending)?;
            let mut group_query = QueryBuilder::<Postgres>::new(format!(
                "insert into {physical} (id, item_id, parent_entry_id, pos"
            ));
            for (column, _) in &group.values {
                group_query.push(", ").push(column);
            }
            group_query.push(") values (");
            group_query
                .push_bind(group.id)
                .push(", ")
                .push_bind(rows.id)
                .push(", ")
                .push_bind(group.parent_entry_id)
                .push(", ")
                .push_bind(group.pos);
            for (column, value) in &group.values {
                group_query.push(", ");
                set_value(&mut group_query, column, value)?;
            }
            group_query.push(")");
            match classify(group_query.build().execute(&mut *tx).await) {
                Err(WriteRefused::Unique(Some(constraint)))
                    if constraint == format!("{physical}_pkey") =>
                {
                    return Err(WriteRefused::Invalid {
                        column: Some(group.group),
                        physical: None,
                        constraint: None,
                    });
                }
                result => result?,
            }
        }
        if !rows.flag_scope.is_empty() || !rows.flags.is_empty() {
            // The save decides this item's flags for the columns in scope: the ones it still has
            // trouble with are (re)flagged, the others cleared.
            sqlx::query("set local lock_timeout = '2s'")
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            let still: Vec<Uuid> = rows.flags.iter().map(|flag| flag.column).collect();
            let cleared: Vec<Uuid> = rows
                .flag_scope
                .iter()
                .filter(|column| !still.contains(column))
                .copied()
                .collect();
            if !cleared.is_empty() {
                // Lowering the marker puts the row under a unique index: a value another item
                // has is refused here, as it is when the row is written.
                crate::list_migrations::clear_flags_raw(&mut tx, list, rows.id, &cleared)
                    .await
                    .map_err(classify_error)?;
            }
            Db::flag_items_on(&mut tx, list, &rows.flags)
                .await
                .map_err(failed)?;
        }
        record(&mut tx, event).await.map_err(failed)?;
        classify(
            sqlx::query("update lists set synced_tip = $2 where id = $1")
                .bind(list)
                .bind(version)
                .execute(&mut *tx)
                .await,
        )?;
        tx.commit()
            .await
            .map_err(|error| WriteRefused::CommitOutcomeUnknown(error.into()))?;
        Ok(())
    }

    pub(crate) async fn item_json_overlay(&self, map: &ListMap) -> Result<String, DbError> {
        let numeric = map
            .columns
            .values()
            .filter(|mapping| mapping.group.is_none() && mapping.pg_type.starts_with("numeric"))
            .collect::<Vec<_>>();
        let ids = numeric
            .iter()
            .map(|mapping| mapping.column)
            .collect::<Vec<_>>();
        let definitions: Vec<(Uuid, Value)> = if ids.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as("select id, kind from list_columns_def where id = any($1)")
                .bind(&ids)
                .fetch_all(self.pool())
                .await?
        };
        let mut scales = HashMap::new();
        for (column, kind) in definitions {
            let kind: ColumnKind = serde_json::from_value(kind).map_err(DbError::new)?;
            let scale = match kind {
                ColumnKind::Number { decimals, .. } => decimals,
                ColumnKind::Currency { decimals, .. } => Some(decimals),
                _ => continue,
            };
            scales.insert(column, scale);
        }
        if scales.len() != numeric.len() {
            return Err(DbError::new("numeric list column definition is missing"));
        }
        numeric_json_overlay(&numeric, &scales)
    }

    /// Returns one page of live item JSON reconstructed from generated item columns.
    pub async fn item_page(
        &self,
        list: Uuid,
        map: &ListMap,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<Value>, DbError> {
        if map.list != list {
            return Err(DbError::new("item page map belongs to another list"));
        }
        let table = item_table(map.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier"));
        }
        let numeric_json = self.item_json_overlay(map).await?;
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select to_jsonb(item_row) || {numeric_json} from {table} item_row where deleted_at is null \
             order by modified_at desc, id desc offset $1 limit $2",
        )))
        .bind(offset)
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|row| page_item(list, map, row))
            .collect()
    }

    /// Names the accounts referenced by one page of reconstructed list items.
    pub async fn list_item_account_names(
        &self,
        ids: &[UserId],
    ) -> Result<HashMap<UserId, String>, DbError> {
        let ids = ids.iter().map(|id| id.0).collect::<Vec<_>>();
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("select id, name from users where id = any($1)")
                .bind(&ids)
                .fetch_all(self.pool())
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name)| (UserId(id), name))
            .collect())
    }

    /// Counts live items in a list's generated item table.
    pub async fn item_count(&self, map: &ListMap) -> Result<u64, DbError> {
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(*) from {} where deleted_at is null",
            item_table(map.table_no)
        )))
        .fetch_one(self.pool())
        .await?;
        u64::try_from(count).map_err(DbError::new)
    }

    /// Reads one list's generated-table mappings and current physical index state.
    pub async fn list_map(&self, list: Uuid) -> Result<ListMap, DbError> {
        let row = sqlx::query(
            "select table_no, next_column, next_group, structure_pending \
             from lists where id = $1",
        )
        .bind(list)
        .fetch_optional(self.pool())
        .await?
        .ok_or_else(|| DbError::new(format!("unknown list {list}")))?;
        let table_no: i32 = row.get("table_no");
        let table = item_table(table_no);
        let item_exists: bool = sqlx::query_scalar("select to_regclass($1) is not null")
            .bind(&table)
            .fetch_one(self.pool())
            .await?;

        let group_rows = sqlx::query(
            "select group_id, parent_group, repeating, physical \
             from list_group_map where list_id = $1 order by group_id",
        )
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        let mut physical_tables = vec![table.clone()];
        physical_tables.extend(
            group_rows
                .iter()
                .filter_map(|row| row.get::<Option<String>, _>("physical")),
        );
        let indexed_rows: Vec<(String, String, bool)> = sqlx::query_as(
            "select table_class.relname, attribute.attname, bool_or(index_row.indisunique) \
             from pg_class table_class \
             join pg_namespace namespace on namespace.oid = table_class.relnamespace \
             join pg_index index_row on index_row.indrelid = table_class.oid \
             join pg_attribute attribute on attribute.attrelid = table_class.oid \
                 and attribute.attnum = any(index_row.indkey) \
             where namespace.nspname = current_schema() \
                 and table_class.relname = any($1) and index_row.indisvalid \
                 and index_row.indnkeyatts = 1 \
             group by table_class.relname, attribute.attname",
        )
        .bind(&physical_tables)
        .fetch_all(self.pool())
        .await?;
        let indexed = indexed_rows
            .into_iter()
            .map(|(table, column, unique)| ((table, column), unique))
            .collect::<HashMap<_, _>>();
        let mut groups = HashMap::new();
        for group_row in group_rows {
            let group: Uuid = group_row.get("group_id");
            let physical: Option<String> = group_row.get("physical");
            let group_no = physical
                .as_deref()
                .map(|value| number_after(value, &format!("{table}_g_")))
                .transpose()?;
            let (item_indexed, parent_indexed) = match group_no {
                Some(number) => {
                    let group_name = group_table(table_no, number);
                    (
                        indexed.contains_key(&(group_name.clone(), "item_id".into())),
                        indexed.contains_key(&(group_name, "parent_entry_id".into())),
                    )
                }
                None => (false, false),
            };
            groups.insert(
                group,
                GroupMap {
                    group,
                    parent_group: group_row.get("parent_group"),
                    repeating: group_row.get("repeating"),
                    group_no,
                    item_indexed,
                    parent_indexed,
                },
            );
        }

        let column_rows = sqlx::query(
            "select column_id, group_id, physical, pg_type \
             from list_column_map where list_id = $1 order by column_id",
        )
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        let mut columns = HashMap::new();
        for column_row in column_rows {
            let column: Uuid = column_row.get("column_id");
            let group: Option<Uuid> = column_row.get("group_id");
            let physical: String = column_row.get("physical");
            let column_no = number_after(&physical, "c_")?;
            let target = match group {
                Some(group) => {
                    let number = groups
                        .get(&group)
                        .and_then(|map| map.group_no)
                        .ok_or_else(|| DbError::new(format!("missing physical group {group}")))?;
                    group_table(table_no, number)
                }
                None => table.clone(),
            };
            let index = indexed.get(&(target, column_name(column_no)));
            columns.insert(
                column,
                ColumnMap {
                    column,
                    group,
                    column_no,
                    pg_type: column_row.get("pg_type"),
                    indexed: index.is_some(),
                    unique: index.copied().unwrap_or(false),
                },
            );
        }

        let rules = self.applied_rules(list).await?;
        let flips = self.finished_flips(list).await?;
        let moves = self.finished_moves(list).await?;
        let refill_pending: bool =
            sqlx::query_scalar("select refill_generation is not null from lists where id = $1")
                .bind(list)
                .fetch_one(self.pool())
                .await?;
        Ok(ListMap {
            list,
            table_no,
            next_column: row.get("next_column"),
            next_group: row.get("next_group"),
            structure_pending: row.get("structure_pending"),
            item_exists,
            columns,
            groups,
            rules,
            refill_pending,
            flips,
            moves,
        })
    }

    /// Returns the version changed before each physical-structure run.
    pub async fn list_structure_generation(&self, list: Uuid) -> Result<i64, DbError> {
        sqlx::query_scalar("select structure_generation from lists where id = $1")
            .bind(list)
            .fetch_optional(self.pool())
            .await?
            .ok_or_else(|| DbError::new(format!("unknown list {list}")))
    }

    /// Forgets mappings whose repeating-group table was dropped outside ShareCraft.
    ///
    /// The next structure plan allocates and rebuilds the group table and its field columns from
    /// the authoritative type definition. Returns how many group mappings were forgotten.
    pub async fn forget_missing_group_tables(&self, list: Uuid) -> Result<u64, DbError> {
        let result = sqlx::query(
            "with missing as ( \
                 select group_id from list_group_map \
                 where list_id = $1 and physical is not null and to_regclass(physical) is null \
             ), forgotten_columns as ( \
                 delete from list_column_map columns using missing \
                 where columns.list_id = $1 and columns.group_id = missing.group_id \
             ) \
             delete from list_group_map groups using missing \
             where groups.list_id = $1 and groups.group_id = missing.group_id",
        )
        .bind(list)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected())
    }

    /// Removes stale mappings and group tables when the generated item table was dropped.
    ///
    /// Dropping the item table with `CASCADE` removes group foreign keys but leaves the group
    /// tables and every logical mapping behind. Clearing that stale structure lets the next plan
    /// rebuild the complete table set with valid relationships. Returns whether a reset ran.
    pub async fn reset_structure_for_missing_item_table(
        &self,
        list: Uuid,
        table_no: i32,
    ) -> Result<bool, DbError> {
        let item = item_table(table_no);
        let missing: bool = sqlx::query_scalar("select to_regclass($1) is null")
            .bind(&item)
            .fetch_one(self.pool())
            .await?;
        if !missing {
            return Ok(false);
        }
        let mut transaction = self.pool().begin().await?;
        sqlx::query("select id from lists where id = $1 for update")
            .bind(list)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or_else(|| DbError::new("unknown list"))?;
        let missing: bool = sqlx::query_scalar("select to_regclass($1) is null")
            .bind(&item)
            .fetch_one(&mut *transaction)
            .await?;
        if !missing {
            transaction.rollback().await?;
            return Ok(false);
        }
        let groups: Vec<String> = sqlx::query_scalar(
            "select physical from list_group_map \
             where list_id = $1 and physical is not null",
        )
        .bind(list)
        .fetch_all(&mut *transaction)
        .await?;
        for group in groups {
            if !safe_table(&group) {
                return Err(DbError::new("unsafe generated group table identifier"));
            }
            sqlx::query(sqlx::AssertSqlSafe(format!("drop table if exists {group}")))
                .execute(&mut *transaction)
                .await?;
        }
        sqlx::query("delete from list_column_map where list_id = $1")
            .bind(list)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("delete from list_group_map where list_id = $1")
            .bind(list)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Returns lists whose content type is `type_id` or derives from it, in stable order.
    ///
    /// Purged lists are left out: their tables are only ever dropped, by the purge. Lists in the
    /// bin are included, so a restored list's tables match its type.
    pub async fn lists_affected_by_type(&self, type_id: Uuid) -> Result<Vec<Uuid>, DbError> {
        sqlx::query_scalar(
            "with recursive affected(id) as ( \
                 select $1::uuid union \
                 select child.id from content_types child join affected on child.parent = affected.id \
             ) \
             select lists.id from lists join affected on affected.id = lists.content_type \
             where not exists ( \
                 select 1 from nodes where nodes.id = lists.id and nodes.purged_at is not null \
             ) \
             order by lists.id",
        )
        .bind(type_id)
        .fetch_all(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Returns up to ten lists whose last physical-structure run stopped before completion,
    /// those tried longest ago (or never) first, and records that they are being tried now. Ten
    /// lists that keep failing therefore never hold back an eleventh.
    pub async fn pending_list_structures(&self) -> Result<Vec<Uuid>, DbError> {
        sqlx::query_scalar(
            "with chosen as ( \
                 select id from lists where structure_pending \
                 order by structure_tried_at nulls first, id \
                 limit $1 for update skip locked \
             ) \
             update lists set structure_tried_at = clock_timestamp() \
             from chosen where lists.id = chosen.id \
             returning lists.id",
        )
        .bind(PENDING_LIST_LIMIT)
        .fetch_all(self.pool())
        .await
        .map(|mut lists: Vec<Uuid>| {
            lists.sort_unstable();
            lists
        })
        .map_err(DbError::from)
    }

    /// Claims up to ten lists needing structure work, unavailable repair, or column refill.
    ///
    /// The shared `structure_tried_at` pacing prevents persistent failures of either kind from
    /// holding back later lists. The boolean says whether authoritative item repair is needed.
    pub async fn pending_list_work(&self) -> Result<Vec<(Uuid, bool)>, DbError> {
        sqlx::query_as(
            "with chosen as ( \
                 select id from lists \
                 where structure_pending or unavailable or refill_generation is not null \
                 order by structure_tried_at nulls first, id \
                 limit $1 for update skip locked \
             ) \
             update lists set structure_tried_at = clock_timestamp() \
             from chosen where lists.id = chosen.id \
             returning lists.id, \
                 (lists.unavailable or lists.refill_generation is not null) as repair",
        )
        .bind(PENDING_LIST_LIMIT)
        .fetch_all(self.pool())
        .await
        .map(|mut lists: Vec<(Uuid, bool)>| {
            lists.sort_unstable_by_key(|(list, _)| *list);
            lists
        })
        .map_err(DbError::from)
    }

    /// Whether a list's node has been purged from the bin.
    pub async fn list_purged(&self, list: Uuid) -> Result<bool, DbError> {
        sqlx::query_scalar(
            "select exists (select 1 from nodes where id = $1 and purged_at is not null)",
        )
        .bind(list)
        .fetch_one(self.pool())
        .await
        .map_err(DbError::from)
    }

    /// Retries the physical cleanup for a purged list selected by the pending sweep.
    /// Returns `None` when the node is not purged, or whether the cleanup finished.
    pub async fn retry_list_purge(&self, list: Uuid) -> Result<Option<bool>, DbError> {
        let mut transaction = self.pool().begin().await?;
        let purged: bool = sqlx::query_scalar(
            "select exists (select 1 from nodes where id = $1 and purged_at is not null)",
        )
        .bind(list)
        .fetch_one(&mut *transaction)
        .await?;
        if !purged {
            transaction.rollback().await?;
            return Ok(None);
        }
        let finished = purge_list_on(&mut transaction, list).await?;
        transaction.commit().await?;
        Ok(Some(finished))
    }

    /// Runs one list structure operation while holding its session advisory lock.
    ///
    /// Every acquired run advances the list's structure generation before and after the future.
    /// Returns `None` after marking the list pending when another structure operation already
    /// holds the lock. The dedicated connection is closed if the future is cancelled, which also
    /// releases PostgreSQL's session lock.
    ///
    /// The lock is keyed by the list's identifier, not its table number: advisory locks are
    /// shared by the whole database, while table numbers come from a per-schema sequence, so
    /// two schemas in one database (each test, or two installations) reuse the same numbers.
    pub async fn with_list_structure_lock<T, F, Fut>(
        &self,
        list: Uuid,
        run: F,
    ) -> Result<Option<T>, DbError>
    where
        F: FnOnce(i64) -> Fut,
        Fut: Future<Output = T>,
    {
        let mut connection = self.pool().acquire().await?.detach();
        let generation: i64 = sqlx::query_scalar(
            "update lists set structure_generation = structure_generation + 1 where id = $1 \
             returning structure_generation",
        )
        .bind(list)
        .fetch_one(&mut connection)
        .await?;
        let acquired: bool = sqlx::query_scalar(LIST_STRUCTURE_TRY_LOCK)
            .bind(list)
            .fetch_one(&mut connection)
            .await?;
        if !acquired {
            sqlx::query("update lists set structure_pending = true where id = $1")
                .bind(list)
                .execute(&mut connection)
                .await?;
            return Ok(None);
        }

        let result = run(generation).await;
        sqlx::query(
            "update lists set structure_generation = structure_generation + 1 where id = $1",
        )
        .bind(list)
        .execute(&mut connection)
        .await?;
        let unlocked: bool = sqlx::query_scalar(LIST_STRUCTURE_UNLOCK)
            .bind(list)
            .fetch_one(&mut connection)
            .await?;
        if !unlocked {
            return Err(DbError::new(format!(
                "list structure lock was not held for list {list}"
            )));
        }
        Ok(Some(result))
    }

    /// Applies one generation's structure steps in order.
    ///
    /// A two-second lock timeout leaves the list pending. A newer generation also leaves it
    /// pending and is returned so the same advisory-lock holder can plan another pass.
    pub async fn apply_steps(
        &self,
        list: Uuid,
        generation: i64,
        steps: &[StructureStep],
    ) -> Result<Applied, DbError> {
        if needs_column_refill(steps) {
            sqlx::query(
                "update lists set refill_generation = case \
                     when refill_generation is null or refill_generation < $2 then $2 \
                     else refill_generation end \
                 where id = $1",
            )
            .bind(list)
            .bind(generation)
            .execute(self.pool())
            .await?;
        }
        sqlx::query("update lists set structure_pending = true where id = $1")
            .bind(list)
            .execute(self.pool())
            .await?;
        for step in steps {
            let result = if step.concurrent() {
                self.apply_concurrent_step(step).await
            } else {
                self.apply_transactional_step(list, step).await
            };
            match result {
                Ok(()) => {}
                Err(sqlx::Error::Database(error))
                    if error.code().as_deref() == Some(LOCK_NOT_AVAILABLE) =>
                {
                    return Ok(Applied::Pending);
                }
                Err(sqlx::Error::Database(error))
                    if error.code().as_deref() == Some(QUERY_CANCELED) =>
                {
                    return Ok(Applied::Pending);
                }
                Err(sqlx::Error::Database(error))
                    if error.code().as_deref() == Some(UNIQUE_VIOLATION)
                        && step.duplicate_unique_column().is_some() =>
                {
                    self.flag_duplicates(list, step).await?;
                }
                Err(error) => return Err(DbError::from(error)),
            }
        }
        let next_generation = sqlx::query_scalar(
            "with cleared as ( \
                 update lists set structure_pending = false \
                 where id = $1 and structure_generation = $2 \
                 returning structure_generation \
             ) \
             select structure_generation from lists \
             where id = $1 and not exists (select 1 from cleared)",
        )
        .bind(list)
        .bind(generation)
        .fetch_optional(self.pool())
        .await?;
        Ok(next_generation.map_or(Applied::Done, |generation| Applied::Changed { generation }))
    }

    /// A unique index was refused because the column already has duplicates. In the item table
    /// that starts the `unique` rule: the migration worker flags every duplicate but the earliest
    /// created and then builds the index over the rest. In a repeating group's table nothing
    /// flags an entry yet (part D); the index waits for the values to differ.
    async fn flag_duplicates(&self, list: Uuid, step: &StructureStep) -> Result<(), DbError> {
        match step {
            StructureStep::CreateIndex {
                table_no,
                group_no: None,
                column,
                column_no,
                ..
            } => {
                self.start_rule(
                    list,
                    *table_no,
                    *column,
                    &column_name(*column_no),
                    RuleKind::Unique,
                )
                .await?;
            }
            StructureStep::CreateIndex {
                column,
                group_no: Some(_),
                ..
            } => {
                eprintln!(
                    "sharecraft-records: warning: unique index for list {list} column {column} \
                     in a repeating group was not created because existing values are duplicates"
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// Records a `rule` migration for an item-table column, counting its rows first (the count
    /// is made before any lock is taken). One already running for the column is left as it is.
    async fn start_rule(
        &self,
        list: Uuid,
        table_no: i32,
        column: Uuid,
        physical: &str,
        rule: RuleKind,
    ) -> Result<(), sqlx::Error> {
        let table = item_table(table_no);
        if !safe_table(&table) || !safe_column(physical) {
            return Err(sqlx::Error::Protocol(
                "unsafe generated identifier in a list rule".into(),
            ));
        }
        let total: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
                .fetch_one(self.pool())
                .await?;
        let place = json!({ "table": table, "physical": physical, "group_id": null });
        let migration = crate::NewMigration {
            id: Uuid::new_v4(),
            list,
            job: None,
            kind: "rule".to_owned(),
            old_id: column,
            new_id: column,
            rule: json!({ "rule_kind": rule.as_str() }),
            source: place.clone(),
            target: place,
            total,
        };
        let mut transaction = self.pool().begin().await?;
        Db::start_migration_on(&mut transaction, &migration)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        transaction.commit().await
    }

    /// Switches a rule off: see [`Db::clear_rule`]. A unique rule's index is dropped too.
    async fn stop_rule(
        &self,
        list: Uuid,
        table_no: i32,
        column: Uuid,
        rule: RuleKind,
    ) -> Result<(), sqlx::Error> {
        self.clear_rule(list, table_no, column, rule, CLEAR_BATCH)
            .await?;
        if rule != RuleKind::Unique {
            return Ok(());
        }
        let physical: Option<String> = sqlx::query_scalar(
            "select physical from list_column_map where list_id = $1 and column_id = $2",
        )
        .bind(list)
        .bind(column)
        .fetch_optional(self.pool())
        .await?;
        let Some(number) = physical.and_then(|physical| number_after(&physical, "c_").ok()) else {
            return Ok(());
        };
        let mut connection = self.pool().acquire().await?.detach();
        sqlx::query("set lock_timeout = '2s'")
            .execute(&mut connection)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop index concurrently if exists lt_{table_no}_c_{number}_ux"
        )))
        .execute(&mut connection)
        .await?;
        Ok(())
    }

    async fn apply_concurrent_step(&self, step: &StructureStep) -> Result<(), sqlx::Error> {
        let mut connection = self.pool().acquire().await?.detach();
        sqlx::query("set lock_timeout = '2s'")
            .execute(&mut connection)
            .await?;
        sqlx::query("set statement_timeout = '5min'")
            .execute(&mut connection)
            .await?;
        if let Some(index_name) = step.index_name() {
            drop_invalid_index(&mut connection, &index_name).await?;
        }
        let result = if let Some(sql) = step.sql() {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut connection)
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        let duplicate_unique = matches!(
            &result,
            Err(sqlx::Error::Database(error))
                if error.code().as_deref() == Some(UNIQUE_VIOLATION)
                    && step.duplicate_unique_column().is_some()
        );
        if duplicate_unique && let Some(index_name) = step.index_name() {
            drop_invalid_index(&mut connection, &index_name).await?;
        }
        result
    }

    async fn apply_transactional_step(
        &self,
        list: Uuid,
        step: &StructureStep,
    ) -> Result<(), sqlx::Error> {
        match step {
            StructureStep::FlagRule {
                table_no,
                column,
                physical,
                rule,
            } => {
                return self
                    .start_rule(list, *table_no, *column, physical, *rule)
                    .await;
            }
            StructureStep::ClearRule {
                table_no,
                column,
                rule,
            } => return self.stop_rule(list, *table_no, *column, *rule).await,
            StructureStep::StartGroupFlip {
                table_no,
                group,
                spec,
                ..
            } => return self.start_group_flip(list, *table_no, *group, spec).await,
            _ => {}
        }
        // Counted before the column is added: the ALTER's exclusive lock would block every reader
        // for the length of a full count. Rows saved meanwhile make `copied` pass `total` a little.
        let total = match step {
            StructureStep::StartMigration { source, .. } => Some(
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "select count(*) from {}",
                    item_table(source.table_no)
                )))
                .fetch_one(self.pool())
                .await?,
            ),
            _ => None,
        };
        let mut transaction = self.pool().begin().await?;
        if step.sql().is_some() {
            sqlx::query("set local lock_timeout = '2s'")
                .execute(&mut *transaction)
                .await?;
        }
        if let Some(sql) = step.sql() {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut *transaction)
                .await?;
        }
        if let StructureStep::CreateItemTable { table_no } = step {
            for sql in item_table_index_sql(*table_no) {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&mut *transaction)
                    .await?;
            }
        }
        if let Some(total) = total {
            record_migration(&mut transaction, list, step, total).await?;
        }
        apply_map(&mut transaction, list, step).await?;
        transaction.commit().await?;
        if let StructureStep::DropColumn { table_no, map, .. } = step {
            // No item stays flagged for a column that is gone, and no rule scan of it goes on.
            self.clear_column_flags(list, *table_no, map.column).await?;
        }
        Ok(())
    }
}

pub(crate) async fn drop_invalid_index(
    connection: &mut PgConnection,
    index_name: &str,
) -> Result<(), sqlx::Error> {
    let invalid: bool = sqlx::query_scalar(
        "select exists ( \
             select 1 from pg_class index_class \
             join pg_namespace namespace on namespace.oid = index_class.relnamespace \
             join pg_index index_row on index_row.indexrelid = index_class.oid \
             where namespace.nspname = current_schema() and index_class.relname = $1 \
                 and not index_row.indisvalid \
         )",
    )
    .bind(index_name)
    .fetch_one(&mut *connection)
    .await?;
    if invalid {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop index concurrently if exists {index_name}"
        )))
        .execute(connection)
        .await?;
    }
    Ok(())
}

async fn apply_map(
    transaction: &mut Transaction<'_, Postgres>,
    list: Uuid,
    step: &StructureStep,
) -> Result<(), sqlx::Error> {
    match step {
        StructureStep::AddGroup { table_no, map } => {
            insert_group(transaction, list, *table_no, map).await?;
        }
        StructureStep::RecordGroup { map } => {
            insert_group(transaction, list, 0, map).await?;
        }
        StructureStep::AddColumn { map, .. } => {
            sqlx::query(
                "insert into list_column_map \
                     (list_id, column_id, group_id, physical, pg_type) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(list)
            .bind(map.column)
            .bind(map.group)
            .bind(column_name(map.column_no))
            .bind(&map.pg_type)
            .execute(&mut **transaction)
            .await?;
            sqlx::query("update lists set next_column = greatest(next_column, $2) where id = $1")
                .bind(list)
                .bind(map.column_no + 1)
                .execute(&mut **transaction)
                .await?;
        }
        StructureStep::DropColumn { map, .. } => {
            sqlx::query("delete from list_column_map where list_id = $1 and column_id = $2")
                .bind(list)
                .bind(map.column)
                .execute(&mut **transaction)
                .await?;
        }
        StructureStep::DropGroup { map, .. } => {
            sqlx::query("delete from list_group_map where list_id = $1 and group_id = $2")
                .bind(list)
                .bind(map.group)
                .execute(&mut **transaction)
                .await?;
        }
        StructureStep::StartMigration {
            target_column_no, ..
        } => {
            // The new column is not mapped until the switch; only its number is spent.
            sqlx::query("update lists set next_column = greatest(next_column, $2) where id = $1")
                .bind(list)
                .bind(target_column_no + 1)
                .execute(&mut **transaction)
                .await?;
        }
        StructureStep::CreateItemTable { .. }
        | StructureStep::CreateIndex { .. }
        | StructureStep::DropIndex { .. }
        | StructureStep::CreateGroupIndex { .. }
        | StructureStep::FlagRule { .. }
        | StructureStep::ClearRule { .. }
        | StructureStep::StartGroupFlip { .. } => {}
    }
    Ok(())
}

/// Records a started migration with its row count `total`, in the transaction that added its
/// column.
async fn record_migration(
    transaction: &mut Transaction<'_, Postgres>,
    list: Uuid,
    step: &StructureStep,
    total: i64,
) -> Result<(), sqlx::Error> {
    let StructureStep::StartMigration {
        old,
        new,
        rule,
        source,
        target_column_no,
        group,
        ..
    } = step
    else {
        return Ok(());
    };
    let table = item_table(source.table_no);
    let rule =
        serde_json::to_value(rule).map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    let location = |column_no: i32, group: Option<Uuid>| {
        json!({
            "table": table,
            "physical": column_name(column_no),
            "group_id": group,
        })
    };
    let migration = crate::NewMigration {
        id: Uuid::new_v4(),
        list,
        job: None,
        kind: "column".to_owned(),
        old_id: *old,
        new_id: *new,
        rule,
        source: location(source.column_no, source.group),
        target: location(*target_column_no, *group),
        total,
    };
    // The column already has an unfinished migration: fail, so the transaction rolls back and no
    // orphan physical column is left behind. The structure run retries later.
    let started = Db::start_migration_on(transaction, &migration)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    if started {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "the column already has an unfinished migration".into(),
        ))
    }
}

async fn insert_group(
    transaction: &mut Transaction<'_, Postgres>,
    list: Uuid,
    table_no: i32,
    map: &GroupMap,
) -> Result<(), sqlx::Error> {
    let physical = map.group_no.map(|number| group_table(table_no, number));
    sqlx::query(
        "insert into list_group_map \
             (list_id, group_id, parent_group, repeating, physical) \
         values ($1, $2, $3, $4, $5)",
    )
    .bind(list)
    .bind(map.group)
    .bind(map.parent_group)
    .bind(map.repeating)
    .bind(physical)
    .execute(&mut **transaction)
    .await?;
    if let Some(number) = map.group_no {
        sqlx::query("update lists set next_group = greatest(next_group, $2) where id = $1")
            .bind(list)
            .bind(number + 1)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

fn failed(error: impl Into<DbError>) -> WriteRefused {
    WriteRefused::Failed(error.into())
}

fn classify(
    result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>,
) -> Result<(), WriteRefused> {
    match result {
        Ok(_) => Ok(()),
        Err(error) => Err(classify_error(error)),
    }
}

pub(crate) fn classify_error(error: sqlx::Error) -> WriteRefused {
    if let sqlx::Error::Database(database) = &error
        && let Some(refusal) = classified_refusal(
            database.code().as_deref(),
            database
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .and_then(sqlx::postgres::PgDatabaseError::column),
            database.constraint(),
        )
    {
        return refusal;
    }
    failed(error)
}

fn classified_refusal(
    code: Option<&str>,
    physical: Option<&str>,
    constraint: Option<&str>,
) -> Option<WriteRefused> {
    match code {
        Some(UNIQUE_VIOLATION) => Some(WriteRefused::Unique(constraint.map(str::to_owned))),
        Some(code) if code.starts_with("22") => Some(WriteRefused::Invalid {
            column: None,
            physical: physical.map(str::to_owned),
            constraint: constraint.map(str::to_owned),
        }),
        Some(UNDEFINED_COLUMN) => Some(WriteRefused::StructurePending),
        Some(UNDEFINED_TABLE) => Some(WriteRefused::MissingTable),
        _ => None,
    }
}

pub(crate) fn safe_column(value: &str) -> bool {
    let value = value.strip_suffix("_shown").unwrap_or(value);
    value.strip_prefix("c_").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub(crate) fn safe_table(value: &str) -> bool {
    let Some(value) = value.strip_prefix("lt_") else {
        return false;
    };
    let mut parts = value.split("_g_");
    let item = parts.next().unwrap_or_default();
    let group = parts.next();
    parts.next().is_none()
        && !item.is_empty()
        && item.bytes().all(|byte| byte.is_ascii_digit())
        && group.is_none_or(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn numeric_json_overlay(
    numeric: &[&ColumnMap],
    scales: &HashMap<Uuid, Option<u8>>,
) -> Result<String, DbError> {
    if numeric.is_empty() {
        return Ok("'{}'::jsonb".into());
    }
    let mut objects = Vec::new();
    for chunk in numeric.chunks(50) {
        let mut object = String::from("jsonb_build_object(");
        for (index, mapping) in chunk.iter().enumerate() {
            let physical = column_name(mapping.column_no);
            if !safe_column(&physical) {
                return Err(DbError::new("unsafe generated list column identifier"));
            }
            if index > 0 {
                object.push_str(", ");
            }
            object.push('\'');
            object.push_str(&physical);
            object.push_str("', ");
            let scale = scales
                .get(&mapping.column)
                .ok_or_else(|| DbError::new("numeric list column definition is missing"))?;
            if let Some(scale) = scale {
                object.push_str(&format!("round(item_row.{physical}, {scale})::text"));
            } else {
                object.push_str(&format!("item_row.{physical}::text"));
            }
        }
        object.push(')');
        objects.push(object);
    }
    Ok(objects.join(" || "))
}

fn set_value(
    query: &mut QueryBuilder<Postgres>,
    column: &str,
    value: &SqlValue,
) -> Result<(), WriteRefused> {
    if !safe_column(column) {
        return Err(failed(DbError::new(
            "unsafe generated list column identifier",
        )));
    }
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
    Ok(())
}

pub(crate) fn page_item(list: Uuid, map: &ListMap, row: Value) -> Result<Value, DbError> {
    let object = row
        .as_object()
        .ok_or_else(|| DbError::new("generated item row was not an object"))?;
    let mut values = Map::new();
    for mapping in map
        .columns
        .values()
        .filter(|mapping| mapping.group.is_none())
    {
        let physical = column_name(mapping.column_no);
        let mut value = object.get(&physical).cloned().unwrap_or(Value::Null);
        if mapping.pg_type.starts_with("numeric") && !value.is_null() {
            if !value.is_string() {
                return Err(DbError::new("generated numeric value was not text"));
            }
        } else if mapping.shown() && !value.is_null() {
            let shown = object
                .get(&shown_name(mapping.column_no))
                .cloned()
                .unwrap_or(Value::Null);
            value = shown_value(&mapping.pg_type, value, shown)?;
        }
        values.insert(mapping.column.to_string(), value);
    }
    Ok(json!({
        "schema": 1,
        "id": object.get("id").cloned().unwrap_or(Value::Null),
        "list": list,
        "type": { "version": object.get("type_version").cloned().unwrap_or(Value::Null) },
        "values": values,
        "groups": {},
        "created": {
            "at": object.get("created_at").cloned().unwrap_or(Value::Null),
            "by": { "id": object.get("created_by").cloned().unwrap_or(Value::Null), "name": "" }
        },
        "modified": {
            "at": object.get("modified_at").cloned().unwrap_or(Value::Null),
            "by": { "id": object.get("modified_by").cloned().unwrap_or(Value::Null), "name": "" }
        },
        "deleted": null
    }))
}

fn shown_value(pg_type: &str, ids: Value, shown: Value) -> Result<Value, DbError> {
    if pg_type == "uuid" {
        return Ok(json!({ "id": ids, "name": shown, "shown": shown }));
    }
    let ids = ids
        .as_array()
        .ok_or_else(|| DbError::new("generated UUID array was not an array"))?;
    let names = shown
        .as_str()
        .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .ok_or_else(|| DbError::new("generated shown-name array was not valid JSON"))?;
    if ids.len() != names.len() {
        return Err(DbError::new(
            "generated UUID and shown-name arrays had different lengths",
        ));
    }
    Ok(Value::Array(
        ids.iter()
            .zip(names)
            .map(|(id, name)| json!({ "id": id, "name": name, "shown": name }))
            .collect(),
    ))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use revisions::{Author, ColumnKind, ColumnRecord, Level, Stamp};
    use sqlx::Executor;
    use tokio::sync::oneshot;
    use uuid::Uuid;

    use crate::test_support::TestDb;
    use crate::{
        Applied, ColumnMap, GroupMap, ListMap, Location, StructureStep, group_table, item_table,
        pg_type,
    };

    use super::{
        classified_refusal, item_table_index_sql, needs_column_refill, numeric_json_overlay,
        page_item, safe_column, safe_table,
    };

    async fn list(test: &TestDb) -> (Uuid, i32) {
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
            "insert into lists (id, site, content_type) values ($1, $2, $3) \
             returning table_no",
        )
        .bind(list)
        .bind(site)
        .bind(type_id)
        .fetch_one(test.db.test_pool())
        .await
        .expect("insert list");
        (list, table_no)
    }

    fn column(column: Uuid, number: i32, pg_type: &str) -> ColumnMap {
        ColumnMap {
            column,
            group: None,
            column_no: number,
            pg_type: pg_type.into(),
            indexed: false,
            unique: false,
        }
    }

    async fn definition(test: &TestDb, column: Uuid, name: &str, kind: &ColumnKind) {
        sqlx::query(
            "insert into list_columns_def \
                 (id, name, description, grp, kind, created_at, created_by) \
             values ($1, $2, '', '', $3, '', '{}'::jsonb)",
        )
        .bind(column)
        .bind(name)
        .bind(serde_json::to_value(kind).expect("serialize kind"))
        .execute(test.db.test_pool())
        .await
        .expect("insert column definition");
    }

    #[test]
    fn names_are_generated_only() {
        let hostile = ColumnRecord {
            schema: 1,
            id: Uuid::new_v4(),
            level: Level::Org,
            name: "; drop table nodes; --".into(),
            description: String::new(),
            group: String::new(),
            kind: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            created: Stamp {
                at: "2026-12-03T12:00:00Z".into(),
                by: Author {
                    id: Uuid::new_v4().to_string(),
                    name: "Ann Tester".into(),
                },
            },
            changed: None,
            replaced_by: None,
        };
        let (data_type, shown) = pg_type(&hostile.kind);
        let step = StructureStep::add_column(17, None, column(hostile.id, 4, data_type), shown);
        let ddl = step.sql().expect("add column has DDL");
        let index_ddl = StructureStep::CreateIndex {
            table_no: 17,
            group_no: None,
            column: hostile.id,
            column_no: 4,
            unique: true,
            concurrently: true,
        }
        .sql()
        .expect("index has DDL");
        let fresh_index_ddl = StructureStep::CreateGroupIndex {
            table_no: 17,
            group_no: 3,
            parent: true,
            concurrently: false,
        }
        .sql()
        .expect("index has DDL");

        assert_eq!(item_table(17), "lt_17");
        assert_eq!(group_table(17, 3), "lt_17_g_3");
        assert!(!ddl.contains(&hostile.name));
        assert_eq!(ddl, "alter table lt_17 add column c_4 text");
        assert_eq!(
            index_ddl,
            "create unique index concurrently lt_17_c_4_ux on lt_17 (c_4) \
             where deleted_at is null and not unconverted"
        );
        assert_eq!(
            fresh_index_ddl,
            "create index lt_17_g_3_parent_ix on lt_17_g_3 (parent_entry_id)"
        );
    }

    #[test]
    fn existing_table_additions_request_a_column_refill() {
        let added = StructureStep::add_column(17, None, column(Uuid::new_v4(), 2, "text"), false);
        assert!(needs_column_refill(std::slice::from_ref(&added)));
        assert!(!needs_column_refill(&[
            StructureStep::create_item_table(17),
            added,
        ]));
        assert!(!needs_column_refill(&[StructureStep::CreateIndex {
            table_no: 17,
            group_no: None,
            column: Uuid::new_v4(),
            column_no: 2,
            unique: false,
            concurrently: true,
        }]));
    }

    #[test]
    fn item_tables_get_bin_and_newest_first_indexes() {
        assert_eq!(
            item_table_index_sql(17),
            [
                "create index lt_17_deleted_at_ix on lt_17 (deleted_at)".to_owned(),
                "create index lt_17_modified_ix on lt_17 (modified_at desc, id desc) where deleted_at is null".to_owned(),
            ]
        );
    }

    #[test]
    fn data_and_missing_structure_sqlstates_are_refusals() {
        assert!(matches!(
            classified_refusal(Some("22008"), Some("c_2"), Some("lt_7_c_2_check")),
            Some(super::WriteRefused::Invalid {
                column: None,
                physical: Some(ref physical),
                constraint: Some(ref constraint),
            }) if physical == "c_2" && constraint == "lt_7_c_2_check"
        ));
        assert!(matches!(
            classified_refusal(Some("42703"), None, None),
            Some(super::WriteRefused::StructurePending)
        ));
        assert!(matches!(
            classified_refusal(Some("42P01"), None, None),
            Some(super::WriteRefused::MissingTable)
        ));
    }

    #[test]
    fn generated_write_identifiers_are_checked() {
        assert!(safe_column("c_12"));
        assert!(safe_column("c_12_shown"));
        assert!(!safe_column("c_12; delete from nodes"));
        assert!(safe_table("lt_3"));
        assert!(safe_table("lt_3_g_4"));
        assert!(!safe_table("lt_3_g_4 where true"));
    }

    #[test]
    fn sixty_numeric_columns_use_two_argument_safe_json_objects() {
        let mappings = (0..60)
            .map(|number| column(Uuid::new_v4(), number, "numeric"))
            .collect::<Vec<_>>();
        let scales = mappings
            .iter()
            .map(|mapping| (mapping.column, Some(2)))
            .collect::<HashMap<_, _>>();
        let mappings = mappings.iter().collect::<Vec<_>>();

        let overlay = numeric_json_overlay(&mappings, &scales).expect("numeric overlay");
        let chunks = overlay.split(" || ").collect::<Vec<_>>();

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].matches("', ").count(), 50);
        assert_eq!(chunks[1].matches("', ").count(), 10);
    }

    #[test]
    fn page_values_keep_decimal_strings_and_shown_objects() {
        let number = Uuid::new_v4();
        let person = Uuid::new_v4();
        let people = Uuid::new_v4();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let map = ListMap {
            list: Uuid::new_v4(),
            table_no: 3,
            next_column: 4,
            next_group: 1,
            structure_pending: false,
            item_exists: true,
            columns: [
                (number, column(number, 1, "numeric")),
                (person, column(person, 2, "uuid")),
                (people, column(people, 3, "uuid[]")),
            ]
            .into_iter()
            .collect(),
            groups: HashMap::new(),
            rules: Vec::new(),
            refill_pending: false,
            flips: Vec::new(),
            moves: Vec::new(),
        };
        let item = page_item(
            map.list,
            &map,
            serde_json::json!({
                "id": Uuid::new_v4(), "type_version": 1,
                "created_at": "2026-12-04T12:00:00Z", "created_by": first,
                "modified_at": "2026-12-04T12:00:00Z", "modified_by": first,
                "c_1": "999999999999999.1234", "c_2": first, "c_2_shown": "Ann",
                "c_3": [first, second], "c_3_shown": "[\"Ann\",\"Bo\"]"
            }),
        )
        .expect("page item");

        assert_eq!(item["values"][number.to_string()], "999999999999999.1234");
        assert_eq!(item["values"][person.to_string()]["name"], "Ann");
        assert_eq!(item["values"][person.to_string()]["shown"], "Ann");
        assert_eq!(
            item["values"][people.to_string()][1]["id"],
            second.to_string()
        );
        assert_eq!(item["values"][people.to_string()][1]["name"], "Bo");
    }

    #[tokio::test]
    async fn request_during_structure_run_advances_generation_and_is_picked_up() {
        let test = TestDb::create().await;
        let (list, _) = list(&test).await;
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let first_db = test.db.clone();
        let first = tokio::spawn(async move {
            let pass_db = first_db.clone();
            first_db
                .with_list_structure_lock(list, move |generation| async move {
                    assert_eq!(generation, 1);
                    started_tx.send(()).expect("announce first run");
                    finish_rx.await.expect("finish first run");
                    assert_eq!(
                        pass_db
                            .apply_steps(list, generation, &[])
                            .await
                            .expect("finish stale generation"),
                        Applied::Changed { generation: 2 }
                    );
                    assert_eq!(
                        pass_db
                            .apply_steps(list, 2, &[])
                            .await
                            .expect("pick up newer generation"),
                        Applied::Done
                    );
                    true
                })
                .await
                .expect("first structure run")
        });
        started_rx.await.expect("first run acquired lock");

        let second = test
            .db
            .with_list_structure_lock(list, |_| async { false })
            .await
            .expect("second structure run");

        assert_eq!(second, None);
        assert!(
            test.db
                .list_map(list)
                .await
                .expect("pending map")
                .structure_pending
        );
        finish_tx.send(()).expect("release first run");
        assert_eq!(first.await.expect("join first run"), Some(true));
        assert!(
            !test
                .db
                .list_map(list)
                .await
                .expect("finished map")
                .structure_pending
        );
    }

    #[tokio::test]
    async fn due_list_items_skips_a_list_whose_table_is_missing() {
        let test = TestDb::create().await;
        let (present, present_table) = list(&test).await;
        let (_missing, _) = list(&test).await;
        let create = StructureStep::create_item_table(present_table)
            .sql()
            .expect("item table DDL");
        sqlx::query(sqlx::AssertSqlSafe(create))
            .execute(test.db.test_pool())
            .await
            .expect("create one item table");
        let item = Uuid::new_v4();
        let table = item_table(present_table);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {table} \
             (id, version, type_version, created_at, created_by, modified_at, modified_by, deleted_at) \
             values ($1, 'v1', 1, now(), $2, now(), $2, now() - interval '100 days')"
        )))
        .bind(item)
        .bind(Uuid::new_v4())
        .execute(test.db.test_pool())
        .await
        .expect("insert due item");

        let due = test
            .db
            .due_list_items(time::OffsetDateTime::now_utc())
            .await
            .expect("missing table is isolated");

        assert_eq!(due.len(), 1);
        assert_eq!(due[0].list, present);
        assert_eq!(due[0].item, item);
    }

    #[tokio::test]
    async fn create_item_table_step_creates_query_indexes() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;

        assert_eq!(
            test.db
                .apply_steps(list, 0, &[StructureStep::create_item_table(table_no)])
                .await
                .expect("apply item table"),
            Applied::Done
        );
        let indexes: Vec<String> = sqlx::query_scalar(
            "select indexname from pg_indexes where schemaname = current_schema() \
             and tablename = $1 order by indexname",
        )
        .bind(item_table(table_no))
        .fetch_all(test.db.test_pool())
        .await
        .expect("read item indexes");
        assert!(indexes.contains(&format!("lt_{table_no}_deleted_at_ix")));
        assert!(indexes.contains(&format!("lt_{table_no}_modified_ix")));
    }

    /// Two schemas in one database number their lists from 1 independently; holding one
    /// schema's list structure lock must not leave the other schema's list pending.
    #[tokio::test]
    async fn structure_lock_is_per_list_across_schemas_sharing_a_database() {
        let first_test = TestDb::create().await;
        let second_test = TestDb::create().await;
        let (first_list, first_table) = list(&first_test).await;
        let (second_list, second_table) = list(&second_test).await;
        assert_eq!(
            first_table, second_table,
            "each schema numbers its lists alike"
        );
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel::<()>();
        let first_db = first_test.db.clone();
        let first = tokio::spawn(async move {
            first_db
                .with_list_structure_lock(first_list, move |_| async move {
                    started_tx.send(()).expect("announce first run");
                    finish_rx.await.expect("finish first run");
                })
                .await
                .expect("first structure run")
        });
        started_rx.await.expect("first run acquired lock");

        let second = second_test
            .db
            .with_list_structure_lock(second_list, |_| async { true })
            .await
            .expect("second structure run");

        assert_eq!(second, Some(true));
        assert!(
            !second_test
                .db
                .list_map(second_list)
                .await
                .expect("second map")
                .structure_pending
        );
        finish_tx.send(()).expect("release first run");
        assert_eq!(first.await.expect("join first run"), Some(()));
    }

    /// Applies steps until they stop answering `Pending`. A concurrent index build waits for
    /// every older transaction in the database, so tests running alongside in the same
    /// database can make one attempt time out; that is the designed pending outcome.
    async fn apply_until_not_pending(
        test: &TestDb,
        list: Uuid,
        steps: &[StructureStep],
    ) -> Applied {
        for _ in 0..10 {
            let applied = test
                .db
                .apply_steps(list, 0, steps)
                .await
                .expect("apply steps");
            if applied != Applied::Pending {
                return applied;
            }
        }
        panic!("steps stayed pending after ten attempts");
    }

    #[tokio::test]
    async fn lock_timeout_leaves_list_pending() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        assert_eq!(
            test.db
                .apply_steps(list, 0, &[StructureStep::create_item_table(table_no)])
                .await
                .expect("create item table"),
            Applied::Done
        );
        let mut held = test
            .db
            .test_pool()
            .acquire()
            .await
            .expect("held connection");
        held.execute("begin").await.expect("begin held transaction");
        held.execute(sqlx::AssertSqlSafe(format!(
            "lock table {} in access share mode",
            item_table(table_no)
        )))
        .await
        .expect("hold table lock");

        let column_id = Uuid::new_v4();
        definition(
            &test,
            column_id,
            "Title",
            &ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        )
        .await;
        let step = StructureStep::add_column(table_no, None, column(column_id, 1, "text"), false);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_millis(2_500),
                test.db.apply_steps(list, 0, std::slice::from_ref(&step)),
            )
            .await
            .expect("lock timeout completes promptly")
            .expect("lock timeout becomes pending"),
            Applied::Pending
        );
        assert!(
            test.db
                .list_map(list)
                .await
                .expect("pending map")
                .structure_pending
        );

        held.execute("rollback").await.expect("release table lock");
        assert_eq!(
            test.db
                .apply_steps(list, 0, &[step])
                .await
                .expect("retry add column"),
            Applied::Done
        );
        assert!(
            !test
                .db
                .list_map(list)
                .await
                .expect("finished map")
                .structure_pending
        );
    }

    #[tokio::test]
    async fn purge_lock_timeout_leaves_list_for_pending_retry() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        assert_eq!(
            test.db
                .apply_steps(list, 0, &[StructureStep::create_item_table(table_no)])
                .await
                .expect("create item table"),
            Applied::Done
        );
        sqlx::query(
            "update nodes set deleted_at = now(), deleted_with = id, purged_at = now() where id = $1",
        )
            .bind(list)
            .execute(test.db.test_pool())
            .await
            .expect("mark list node purged");
        let mut held = test
            .db
            .test_pool()
            .acquire()
            .await
            .expect("held connection");
        held.execute("begin").await.expect("begin held transaction");
        held.execute(sqlx::AssertSqlSafe(format!(
            "lock table {} in access share mode",
            item_table(table_no)
        )))
        .await
        .expect("hold table lock");

        assert_eq!(
            tokio::time::timeout(Duration::from_millis(2_500), test.db.retry_list_purge(list),)
                .await
                .expect("purge lock timeout completes promptly")
                .expect("purge lock timeout becomes pending"),
            Some(false)
        );
        assert!(
            test.db
                .list_map(list)
                .await
                .expect("pending purge map")
                .structure_pending
        );

        held.execute("rollback").await.expect("release table lock");
        assert_eq!(
            test.db.retry_list_purge(list).await.expect("retry purge"),
            Some(true)
        );
        assert!(test.db.list(list).await.expect("read list row").is_none());
        let table_exists: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_class class \
             join pg_namespace namespace on namespace.oid = class.relnamespace \
             where namespace.nspname = current_schema() and class.relname = $1)",
        )
        .bind(item_table(table_no))
        .fetch_one(test.db.test_pool())
        .await
        .expect("inspect item table");
        assert!(!table_exists);
    }

    #[tokio::test]
    async fn concurrent_index_lock_timeout_leaves_list_pending() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        let column_id = Uuid::new_v4();
        definition(
            &test,
            column_id,
            "Title",
            &ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        )
        .await;
        let setup = [
            StructureStep::create_item_table(table_no),
            StructureStep::add_column(table_no, None, column(column_id, 1, "text"), false),
        ];
        assert_eq!(
            test.db
                .apply_steps(list, 0, &setup)
                .await
                .expect("create indexed column"),
            Applied::Done
        );
        let mut held = test
            .db
            .test_pool()
            .acquire()
            .await
            .expect("held connection");
        held.execute("begin").await.expect("begin held transaction");
        held.execute(sqlx::AssertSqlSafe(format!(
            "lock table {} in access exclusive mode",
            item_table(table_no)
        )))
        .await
        .expect("hold exclusive table lock");
        let step = StructureStep::CreateIndex {
            table_no,
            group_no: None,
            column: column_id,
            column_no: 1,
            unique: false,
            concurrently: true,
        };

        assert_eq!(
            tokio::time::timeout(
                Duration::from_millis(2_500),
                test.db.apply_steps(list, 0, std::slice::from_ref(&step)),
            )
            .await
            .expect("concurrent index lock timeout completes promptly")
            .expect("concurrent index lock timeout becomes pending"),
            Applied::Pending
        );
        held.execute("rollback").await.expect("release table lock");
        assert_eq!(
            apply_until_not_pending(&test, list, &[step]).await,
            Applied::Done
        );
    }

    #[tokio::test]
    async fn duplicate_unique_index_failure_does_not_stay_pending_or_multiply_indexes() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        let column_id = Uuid::new_v4();
        definition(
            &test,
            column_id,
            "Title",
            &ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        )
        .await;
        let setup = [
            StructureStep::create_item_table(table_no),
            StructureStep::add_column(table_no, None, column(column_id, 1, "text"), false),
        ];
        test.db
            .apply_steps(list, 0, &setup)
            .await
            .expect("create unique column");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {} \
                 (id, version, type_version, created_at, created_by, modified_at, modified_by, c_1) \
             values ($1, 'one', 1, now(), $3, now(), $3, 'duplicate'), \
                    ($2, 'two', 1, now(), $3, now(), $3, 'duplicate')",
            item_table(table_no)
        )))
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(test.db.test_pool())
        .await
        .expect("insert duplicate values");
        let step = StructureStep::CreateIndex {
            table_no,
            group_no: None,
            column: column_id,
            column_no: 1,
            unique: true,
            concurrently: true,
        };
        let index_count = || async {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from pg_class class \
                 join pg_namespace namespace on namespace.oid = class.relnamespace \
                 where namespace.nspname = current_schema() and class.relname = $1",
            )
            .bind(format!("lt_{table_no}_c_1_ux"))
            .fetch_one(test.db.test_pool())
            .await
            .expect("count fixed-name indexes");
            count
        };

        // The duplicates are not an error and leave no half-made index: the column gets a
        // `unique` rule migration, once however often the step is applied.
        for attempt in 1..=2 {
            assert_eq!(
                apply_until_not_pending(&test, list, std::slice::from_ref(&step)).await,
                Applied::Done,
                "attempt {attempt}"
            );
            assert!(
                !test
                    .db
                    .list_map(list)
                    .await
                    .expect("usable list map")
                    .structure_pending
            );
            assert_eq!(index_count().await, 0, "attempt {attempt}");
            let rules = test.db.active_migrations(list).await.expect("migrations");
            assert_eq!(rules.len(), 1, "attempt {attempt}");
            assert_eq!(rules[0].kind, "rule");
            assert_eq!(rules[0].rule_kind(), Some(crate::RuleKind::Unique));
            assert_eq!(rules[0].old_id, column_id);
            assert_eq!(rules[0].total, 2);
        }

        // The worker's part: the scan flags the duplicate that is not the earliest, and the
        // index is built over the rest.
        let migration = test
            .db
            .active_migrations(list)
            .await
            .expect("migrations")
            .remove(0);
        let batch = test
            .db
            .flag_rule_batch(&migration, crate::RuleKind::Unique, 10)
            .await
            .expect("scan");
        assert_eq!((batch.scanned, batch.flagged), (2, 1));
        let (flagged, marked): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select (select count(*) from list_item_flags where list_id = $1 \
                 and reason = 'unique'), \
                    (select count(*) from {} where unconverted)",
            item_table(table_no)
        )))
        .bind(list)
        .fetch_one(test.db.test_pool())
        .await
        .expect("count flags");
        assert_eq!((flagged, marked), (1, 1));
        let migration = test
            .db
            .migration(migration.id)
            .await
            .expect("migration")
            .expect("migration row");
        assert_eq!((migration.copied, migration.unconverted), (2, 1));
        let again = test
            .db
            .flag_rule_batch(&migration, crate::RuleKind::Unique, 10)
            .await
            .expect("empty scan");
        assert_eq!(again.scanned, 0);
        assert!(
            test.db
                .create_rule_index(&migration)
                .await
                .expect("index over the unflagged rows")
        );
        assert_eq!(index_count().await, 1);
    }

    #[tokio::test]
    async fn pending_structure_batch_is_capped_at_ten_lists() {
        let test = TestDb::create().await;
        for _ in 0..11 {
            let (list, _) = list(&test).await;
            sqlx::query("update lists set structure_pending = true where id = $1")
                .bind(list)
                .execute(test.db.test_pool())
                .await
                .expect("mark list pending");
        }

        let pending = test
            .db
            .pending_list_structures()
            .await
            .expect("read pending batch");

        assert_eq!(pending.len(), 10);
    }

    #[tokio::test]
    async fn pending_lists_that_keep_failing_do_not_starve_the_rest() {
        let test = TestDb::create().await;
        let mut all = Vec::new();
        for _ in 0..11 {
            let (list, _) = list(&test).await;
            sqlx::query("update lists set structure_pending = true where id = $1")
                .bind(list)
                .execute(test.db.test_pool())
                .await
                .expect("mark list pending");
            all.push(list);
        }

        let first = test
            .db
            .pending_list_structures()
            .await
            .expect("first batch");
        // Every list in the first batch stays pending, as if each retry failed again.
        let second = test
            .db
            .pending_list_structures()
            .await
            .expect("second batch");

        assert_eq!(first.len(), 10);
        let left_out: Vec<Uuid> = all
            .iter()
            .copied()
            .filter(|list| !first.contains(list))
            .collect();
        assert_eq!(left_out.len(), 1);
        assert!(
            left_out.first().is_some_and(|list| second.contains(list)),
            "the list left out of the first batch must come next"
        );
    }

    async fn purged_list_with_table(test: &TestDb) -> (Uuid, i32) {
        let (list, table_no) = list(test).await;
        assert_eq!(
            test.db
                .apply_steps(list, 0, &[StructureStep::create_item_table(table_no)])
                .await
                .expect("create item table"),
            Applied::Done
        );
        sqlx::query(
            "update nodes set deleted_at = now(), deleted_with = id, purged_at = now() \
             where id = $1",
        )
        .bind(list)
        .execute(test.db.test_pool())
        .await
        .expect("mark list node purged");
        (list, table_no)
    }

    #[tokio::test]
    async fn purge_restores_the_transaction_lock_timeout() {
        let test = TestDb::create().await;
        let (finished_list, _) = purged_list_with_table(&test).await;
        let (waiting_list, waiting_table) = purged_list_with_table(&test).await;
        let mut held = test
            .db
            .test_pool()
            .acquire()
            .await
            .expect("held connection");
        held.execute("begin").await.expect("begin held transaction");
        held.execute(sqlx::AssertSqlSafe(format!(
            "lock table {} in access share mode",
            item_table(waiting_table)
        )))
        .await
        .expect("hold table lock");

        let mut transaction = test.db.test_pool().begin().await.expect("begin purge");
        sqlx::query("set local lock_timeout = '7s'")
            .execute(&mut *transaction)
            .await
            .expect("set transaction timeout");
        let finished = super::purge_list_on(&mut transaction, finished_list)
            .await
            .expect("purge free list");
        let after_finished: String = sqlx::query_scalar("select current_setting('lock_timeout')")
            .fetch_one(&mut *transaction)
            .await
            .expect("read timeout after purge");
        let waited = super::purge_list_on(&mut transaction, waiting_list)
            .await
            .expect("purge locked list");
        let after_waited: String = sqlx::query_scalar("select current_setting('lock_timeout')")
            .fetch_one(&mut *transaction)
            .await
            .expect("read timeout after pending purge");
        transaction.commit().await.expect("commit purge");
        held.execute("rollback").await.expect("release table lock");

        assert!(finished);
        assert!(!waited);
        assert_eq!(after_finished, "7s");
        assert_eq!(after_waited, "7s");
    }

    #[tokio::test]
    async fn purge_waits_for_a_running_structure_run() {
        let test = TestDb::create().await;
        let (list, _) = purged_list_with_table(&test).await;
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel::<()>();
        let run_db = test.db.clone();
        let run = tokio::spawn(async move {
            run_db
                .with_list_structure_lock(list, move |generation| async move {
                    started_tx.send(generation).expect("announce run");
                    finish_rx.await.expect("finish run");
                })
                .await
                .expect("structure run")
        });
        let generation = started_rx.await.expect("run acquired lock");

        let purged = test
            .db
            .retry_list_purge(list)
            .await
            .expect("purge during run");

        assert_eq!(purged, Some(false));
        let map = test.db.list_map(list).await.expect("pending map");
        assert!(map.structure_pending);
        finish_tx.send(()).expect("release run");
        run.await.expect("join run");
        // The run finishing its own generation must not clear the purge's pending flag.
        let changed = test
            .db
            .apply_steps(list, generation, &[])
            .await
            .expect("finish stale generation");
        assert!(matches!(changed, Applied::Changed { .. }));
        assert!(
            test.db
                .list_map(list)
                .await
                .expect("still pending")
                .structure_pending
        );
        assert_eq!(
            test.db
                .retry_list_purge(list)
                .await
                .expect("purge after run"),
            Some(true)
        );
        assert!(test.db.list(list).await.expect("read list row").is_none());
    }

    #[tokio::test]
    async fn person_and_lookup_get_shown_columns() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        let person = ColumnKind::Person {
            multiple: true,
            groups: false,
        };
        let lookup = ColumnKind::Lookup {
            list: Uuid::new_v4(),
            shown: Uuid::new_v4(),
        };
        assert_eq!(pg_type(&person), ("uuid[]", true));
        assert_eq!(pg_type(&lookup), ("uuid", true));
        let person_id = Uuid::new_v4();
        let lookup_id = Uuid::new_v4();
        definition(&test, person_id, "People", &person).await;
        definition(&test, lookup_id, "Product", &lookup).await;
        let steps = [
            StructureStep::create_item_table(table_no),
            StructureStep::add_column(
                table_no,
                None,
                column(person_id, 1, pg_type(&person).0),
                pg_type(&person).1,
            ),
            StructureStep::add_column(
                table_no,
                None,
                column(lookup_id, 2, pg_type(&lookup).0),
                pg_type(&lookup).1,
            ),
        ];
        assert_eq!(
            test.db
                .apply_steps(list, 0, &steps)
                .await
                .expect("apply structure"),
            Applied::Done
        );
        let names: Vec<String> = sqlx::query_scalar(
            "select column_name from information_schema.columns \
             where table_schema = current_schema() and table_name = $1 \
             order by ordinal_position",
        )
        .bind(item_table(table_no))
        .fetch_all(test.db.test_pool())
        .await
        .expect("read physical columns");
        assert!(names.contains(&"c_1_shown".into()));
        assert!(names.contains(&"c_2_shown".into()));
    }

    #[tokio::test]
    async fn second_start_for_the_same_column_rolls_back_its_physical_column() {
        let test = TestDb::create().await;
        let (list, table_no) = list(&test).await;
        let old = Uuid::new_v4();
        definition(
            &test,
            old,
            "Amount",
            &ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        )
        .await;
        test.db
            .apply_steps(
                list,
                0,
                &[
                    StructureStep::create_item_table(table_no),
                    StructureStep::add_column(table_no, None, column(old, 1, "text"), false),
                ],
            )
            .await
            .expect("create the old column");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {} (id, version, type_version, created_at, created_by, modified_at, \
             modified_by, c_1) \
             values ($1, 'one', 1, now(), $2, now(), $2, '12')",
            item_table(table_no)
        )))
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(test.db.test_pool())
        .await
        .expect("insert a row");
        let start = |target_column_no: i32| StructureStep::StartMigration {
            list,
            old,
            new: Uuid::new_v4(),
            rule: table_core::convert::ConvertRule::Plain {
                from: ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
                to: ColumnKind::Text {
                    multiline: true,
                    max_length: 255,
                },
            },
            source: Location {
                table_no,
                column_no: 1,
                group: None,
            },
            target_column_no,
            pg_type: "text".into(),
            shown: false,
            group: None,
        };

        test.db
            .apply_steps(list, 0, &[start(2)])
            .await
            .expect("first start");
        let second = test.db.apply_steps(list, 0, &[start(3)]).await;

        assert!(second.is_err(), "{second:?}");
        let columns: Vec<String> = sqlx::query_scalar(
            "select column_name from information_schema.columns \
             where table_schema = current_schema() and table_name = $1",
        )
        .bind(item_table(table_no))
        .fetch_all(test.db.test_pool())
        .await
        .expect("read physical columns");
        assert!(columns.contains(&"c_2".to_owned()));
        assert!(!columns.contains(&"c_3".to_owned()), "{columns:?}");
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "select target ->> 'physical', total from list_migrations where list_id = $1",
        )
        .bind(list)
        .fetch_all(test.db.test_pool())
        .await
        .expect("read migrations");
        assert_eq!(rows, vec![("c_2".to_owned(), 1)]);
    }

    #[test]
    fn group_map_can_describe_generated_table() {
        let map = GroupMap {
            group: Uuid::new_v4(),
            parent_group: None,
            repeating: true,
            group_no: Some(3),
            item_indexed: false,
            parent_indexed: false,
        };
        let step = StructureStep::add_group(17, map);
        assert!(
            step.sql()
                .expect("group has DDL")
                .starts_with("create table lt_17_g_3")
        );
    }
}
