//! Switching a group between single and repeating: the database side.
//!
//! A single group's fields are columns of the item table; a repeating group's fields are columns
//! of a table of its own, one row per entry. The flip is a migration of `kind = 'group'` whose
//! `old_id` and `new_id` are both the group. Starting it makes the new places (the group table, or
//! the new item-table columns) without mapping them; the copy fills them in batches; the switch
//! maps them in one transaction; the drop removes the old places.
//!
//! * single to repeating: an item with any value in the group gets one entry, whose id is
//!   [`entry_id`] and whose position is zero;
//! * repeating to single: the first entry by position is kept; an item with more entries is
//!   flagged `unconverted` on the group, with the other entries as the old value.
//!
//! A save during the copy writes both places (see `RowSet::dual` and `RowSet::dual_groups`), and
//! the copy skips a row whose version changed since it was read, as a column copy does.
//!
//! Moving fields between the item level and a repeating group that stays repeating is the same
//! migration with `moved` set. Its `old_id` and `new_id` are still the group; `fields` are the
//! moved fields; `group_no` is the group's table, which exists and stays:
//!
//! * item level to the group: a field's value goes to the item's first entry (by position), or to
//!   a new entry with the id [`entry_id`] when the item has none and the value is not empty;
//! * the group to the item level: the first entry's value is kept; an item whose other entries
//!   hold a different, non-empty value is flagged `unconverted` on the field, with those values
//!   as the old value.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};
use uuid::Uuid;

use super::{
    ActiveMigration, BatchOutcome, Flag, FlagReason, LOCK_TIMEOUT, MIGRATION_COLUMNS,
    MigrationState, NewMigration, RowScope, flag_on, list_table, migration_from_row,
};
use crate::list_tables::{group_table, safe_column, safe_table};
use crate::{Db, DbError, item_table};

/// The id of the one entry a group gets when it becomes repeating: a name-based (version 5) UUID
/// of the item's id in the namespace of the group's id. Git reads and the copy both use it, so a
/// rebuild from Git gives the entry the id the copy gave it.
#[must_use]
pub fn entry_id(item: Uuid, group: Uuid) -> Uuid {
    let mut hash = Sha1::new();
    hash.update(group.as_bytes());
    hash.update(item.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0_u8; 16];
    for (slot, byte) in bytes.iter_mut().zip(digest.iter()) {
        *slot = *byte;
    }
    if let Some(byte) = bytes.get_mut(6) {
        *byte = (*byte & 0x0f) | 0x50;
    }
    if let Some(byte) = bytes.get_mut(8) {
        *byte = (*byte & 0x3f) | 0x80;
    }
    Uuid::from_bytes(bytes)
}

/// One field of a flipped group: where its values are and where they go.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipField {
    /// The column.
    pub column: Uuid,
    /// The number of its physical column now.
    pub from: i32,
    /// The number of its physical column after the flip.
    pub to: i32,
    /// The PostgreSQL type of both.
    pub pg_type: String,
    /// Whether the column has a shown-text column beside it.
    pub shown: bool,
}

/// What a group flip does, as the migration row keeps it in `rule`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipSpec {
    /// Whether the group becomes repeating (false: single).
    pub to_repeating: bool,
    /// The number of the group's table: made by a flip to repeating, dropped by one to single.
    pub group_no: i32,
    /// The group's fields.
    pub fields: Vec<FlipField>,
    /// When the flip started, as an RFC 3339 instant.
    pub started: String,
    /// Whether this moves fields of a group that stays repeating, rather than switching the
    /// group: `to_repeating` then says the fields go from the item level into the group.
    #[serde(default)]
    pub moved: bool,
}

/// A finished move of a field between the item level and a repeating group, as a rebuild from
/// Git needs to know of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldMove {
    /// The moved column.
    pub column: Uuid,
    /// The repeating group.
    pub group: Uuid,
    /// Whether the column went into the group (false: out to the item level).
    pub into_group: bool,
}

/// A finished flip, as a rebuild from Git needs to know of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupFlip {
    /// The group.
    pub group: Uuid,
    /// Whether it became repeating.
    pub to_repeating: bool,
    /// When the flip started: an item saved before then is in the old shape.
    pub started: String,
}

impl ActiveMigration {
    /// What a `group` migration does, `None` for any other kind of migration.
    #[must_use]
    pub fn flip(&self) -> Option<FlipSpec> {
        if self.kind != "group" {
            return None;
        }
        serde_json::from_value(self.rule.clone()).ok()
    }
}

fn unsafe_location() -> DbError {
    DbError::new("unsafe generated migration location")
}

fn safe_pg_type(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'(' | b')' | b',' | b'[' | b']')
        })
}

/// The tables of a flip: the item table and the group table.
fn tables(table_no: i32, spec: &FlipSpec) -> Result<(String, String), DbError> {
    let item = item_table(table_no);
    let group = group_table(table_no, spec.group_no);
    if !safe_table(&item) || !safe_table(&group) {
        return Err(unsafe_location());
    }
    for field in &spec.fields {
        if !safe_column(&format!("c_{}", field.from))
            || !safe_column(&format!("c_{}", field.to))
            || !safe_pg_type(&field.pg_type)
        {
            return Err(unsafe_location());
        }
    }
    Ok((item, group))
}

/// The columns (value, then shown text when there is one) of a field under `number`.
fn names(number: i32, shown: bool) -> Vec<String> {
    let mut names = vec![format!("c_{number}")];
    if shown {
        names.push(format!("c_{number}_shown"));
    }
    names
}

/// A JSON read of a column: decimals as text so no digit is lost.
fn json_of(column: &str) -> String {
    format!(
        "case when pg_typeof({column})::text like 'numeric%' \
         then to_jsonb({column}::text) else to_jsonb({column}) end"
    )
}

/// Whether `column` (of type `pg_type`) holds a value that is not empty: an empty text, an empty
/// array and null are empty.
fn non_empty(column: &str, pg_type: &str) -> String {
    if pg_type.ends_with("[]") {
        format!("coalesce(cardinality({column}), 0) > 0")
    } else if pg_type == "text" {
        format!("({column} is not null and {column} <> '')")
    } else {
        format!("{column} is not null")
    }
}

/// The id of an item's first entry in a group table (by position, then id), for a row `g` of the
/// same table.
fn first_entry(table: &str) -> String {
    format!("(select f.id from {table} f where f.item_id = g.item_id order by f.pos, f.id limit 1)")
}

/// The value of the first entry's column, for a row `g` of the same table.
fn first_value(table: &str, column_no: i32) -> String {
    format!(
        "(select f.c_{column_no} from {table} f where f.item_id = g.item_id \
         order by f.pos, f.id limit 1)"
    )
}

/// What a migration of a list must be tied to: its table is the list's own item table.
async fn tables_of(
    conn: &mut sqlx::PgConnection,
    migration: &ActiveMigration,
) -> Result<(FlipSpec, String, String), DbError> {
    let spec = migration
        .flip()
        .ok_or_else(|| DbError::new("the migration is not a group flip"))?;
    let table = list_table(conn, migration.list_id).await?;
    let table_no: i32 = table
        .strip_prefix("lt_")
        .and_then(|number| number.parse().ok())
        .ok_or_else(unsafe_location)?;
    let (item, group) = tables(table_no, &spec)?;
    Ok((spec, item, group))
}

impl Db {
    /// Starts a flip in one transaction: makes the new places (the group's table with its
    /// indexes, or the new item-table columns), spends their numbers and records the migration in
    /// state `copying`. Nothing is mapped yet: the list keeps being served in the old shape.
    ///
    /// # Errors
    /// The database error; a lock held for more than two seconds is [`DbError::is_transient`], and
    /// a group that already has an unfinished flip is a protocol error that rolls everything back.
    pub(crate) async fn start_group_flip(
        &self,
        list: Uuid,
        table_no: i32,
        group: Uuid,
        spec: &FlipSpec,
    ) -> Result<(), sqlx::Error> {
        let (item, group_table) =
            tables(table_no, spec).map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        // Counted before the DDL: its exclusive lock would block readers for a full count.
        let total: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {item}")))
                .fetch_one(self.pool())
                .await?;
        let mut tx = self.pool().begin().await?;
        sqlx::query("set local lock_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        if spec.moved {
            // The new columns go in the table the fields move to: the group's, or the item's.
            let target = if spec.to_repeating {
                &group_table
            } else {
                &item
            };
            let adds: Vec<String> = spec
                .fields
                .iter()
                .map(|field| {
                    let mut add = format!("add column c_{} {}", field.to, field.pg_type);
                    if field.shown {
                        add.push_str(&format!(", add column c_{}_shown text", field.to));
                    }
                    add
                })
                .collect();
            if !adds.is_empty() {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "alter table {target} {}",
                    adds.join(", ")
                )))
                .execute(&mut *tx)
                .await?;
            }
        } else if spec.to_repeating {
            let mut sql = format!(
                "create table {group_table} (id uuid primary key, item_id uuid not null \
                 references {item}(id) on delete cascade, parent_entry_id uuid null, \
                 pos int not null"
            );
            for field in &spec.fields {
                sql.push_str(&format!(", c_{} {}", field.to, field.pg_type));
                if field.shown {
                    sql.push_str(&format!(", c_{}_shown text", field.to));
                }
            }
            sql.push(')');
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut *tx)
                .await?;
            for (suffix, column) in [("item", "item_id"), ("parent", "parent_entry_id")] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "create index {group_table}_{suffix}_ix on {group_table} ({column})"
                )))
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query("update lists set next_group = greatest(next_group, $2) where id = $1")
                .bind(list)
                .bind(spec.group_no + 1)
                .execute(&mut *tx)
                .await?;
        } else if !spec.fields.is_empty() {
            let adds: Vec<String> = spec
                .fields
                .iter()
                .map(|field| {
                    let mut add = format!("add column c_{} {}", field.to, field.pg_type);
                    if field.shown {
                        add.push_str(&format!(", add column c_{}_shown text", field.to));
                    }
                    add
                })
                .collect();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "alter table {item} {}",
                adds.join(", ")
            )))
            .execute(&mut *tx)
            .await?;
        }
        let next_column = spec
            .fields
            .iter()
            .map(|field| field.to)
            .max()
            .map_or(0, |highest| highest + 1);
        sqlx::query("update lists set next_column = greatest(next_column, $2) where id = $1")
            .bind(list)
            .bind(next_column)
            .execute(&mut *tx)
            .await?;
        let started: String = sqlx::query_scalar(
            "select to_char(now() at time zone 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
        )
        .fetch_one(&mut *tx)
        .await?;
        let spec = FlipSpec {
            started,
            ..spec.clone()
        };
        let (from_table, to_table) = if spec.to_repeating {
            (item.clone(), group_table)
        } else {
            (group_table, item)
        };
        let migration = NewMigration {
            id: Uuid::new_v4(),
            list,
            job: None,
            kind: "group".to_owned(),
            old_id: group,
            new_id: group,
            rule: serde_json::to_value(&spec)
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?,
            source: json!({ "table": from_table, "group_id": group }),
            target: json!({ "table": to_table, "group_id": group }),
            total,
        };
        let recorded = Self::start_migration_on(&mut tx, &migration)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        if !recorded {
            return Err(sqlx::Error::Protocol(
                "the group already has an unfinished flip".into(),
            ));
        }
        tx.commit().await
    }

    /// Reads the next `limit` rows of the item table as `(id, version)`, in id order.
    ///
    /// # Errors
    /// The database error.
    pub async fn flip_rows(
        &self,
        migration: &ActiveMigration,
        scope: RowScope<'_>,
        limit: i64,
    ) -> Result<Vec<(Uuid, String)>, DbError> {
        let mut connection = self.pool().acquire().await?;
        let (_, item, _) = tables_of(&mut connection, migration).await?;
        let (filter, after, ids): (&str, Option<Uuid>, Vec<Uuid>) = match scope {
            RowScope::After(after) => (
                "($1::uuid is null or id > $1) and $3::uuid[] is null",
                after,
                Vec::new(),
            ),
            RowScope::Ids(ids) => ("$1::uuid is null and id = any($3)", None, ids.to_vec()),
        };
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select id, version from {item} where {filter} order by id limit $2"
        )))
        .bind(after)
        .bind(limit)
        .bind(matches!(scope, RowScope::Ids(_)).then_some(ids))
        .fetch_all(&mut *connection)
        .await?)
    }

    /// Writes one batch of a flip, in one transaction.
    ///
    /// A row is written only while its version is still the one it was read with: the item rows
    /// that match are locked, so a save waits for the batch and a save that came first has already
    /// written both places. A skipped row is reported in the outcome.
    ///
    /// Single to repeating: the matched items' entries in the group table are replaced by one
    /// entry for each item that has a value in the group. Repeating to single: the first entry's
    /// values are written into the new item columns (empty for an item without entries), and an
    /// item with more entries is flagged `unconverted` on the group; `describe` makes a value of a
    /// column into the JSON that goes into the old value (a column, its stored value and its shown
    /// text).
    ///
    /// The migration's `last_id` and `copied` advance when `advance`; rows written again after
    /// being skipped leave them as they are.
    ///
    /// # Errors
    /// The database error, or one saying the migration is no longer copying.
    pub async fn write_flip_rows(
        &self,
        migration: &ActiveMigration,
        rows: &[(Uuid, String)],
        advance: bool,
        describe: &(dyn Fn(Uuid, Option<Value>, Option<String>) -> Value + Sync),
    ) -> Result<BatchOutcome, DbError> {
        let mut outcome = BatchOutcome::default();
        let Some(last) = rows.iter().map(|row| row.0).max() else {
            return Ok(outcome);
        };
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let (spec, item, group_table) = tables_of(&mut tx, migration).await?;
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if state.as_deref() != Some(MigrationState::Copying.as_str()) {
            return Err(DbError::new("migration is not copying"));
        }
        let ids: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
        let versions: Vec<String> = rows.iter().map(|row| row.1.clone()).collect();
        let matched: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select t.id from {item} t \
             join unnest($1::uuid[], $2::text[]) as v(id, version) \
                 on t.id = v.id and t.version = v.version \
             order by t.id for update of t"
        )))
        .bind(&ids)
        .bind(&versions)
        .fetch_all(&mut *tx)
        .await?;
        outcome.written = u64::try_from(matched.len()).map_err(DbError::new)?;
        let locked: HashSet<Uuid> = matched.iter().copied().collect();
        outcome.skipped_ids = ids
            .iter()
            .filter(|id| !locked.contains(id))
            .copied()
            .collect();
        outcome.skipped = u64::try_from(outcome.skipped_ids.len()).map_err(DbError::new)?;
        if !matched.is_empty() {
            if spec.moved && spec.to_repeating {
                move_into_group(
                    &mut tx,
                    &spec,
                    migration.new_id,
                    (&item, &group_table),
                    &matched,
                )
                .await?;
            } else if spec.moved {
                outcome.unconverted = move_out_of_group(
                    &mut tx,
                    migration,
                    &spec,
                    (&item, &group_table),
                    &matched,
                    describe,
                )
                .await?;
            } else if spec.to_repeating {
                flip_to_repeating(
                    &mut tx,
                    &spec,
                    migration.new_id,
                    &item,
                    &group_table,
                    &matched,
                )
                .await?;
            } else {
                outcome.unconverted = flip_to_single(
                    &mut tx,
                    migration,
                    &spec,
                    (&item, &group_table),
                    &matched,
                    describe,
                )
                .await?;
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

    /// Switches a copied flip in: in one transaction (the list row locked) the group's map row
    /// becomes repeating with its table, or single without one, its fields' map rows move to the
    /// new places, the migration becomes `dropping` and the list's structure generation goes up.
    ///
    /// Returns false, changing nothing, when the migration is no longer `switching`.
    ///
    /// # Errors
    /// The database error; a lock held for more than two seconds is [`DbError::is_transient`].
    pub async fn switch_group_flip(&self, migration: &ActiveMigration) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("select 1 from lists where id = $1 for update")
            .bind(migration.list_id)
            .fetch_optional(&mut *tx)
            .await?;
        let (spec, _, group_table) = tables_of(&mut tx, migration).await?;
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if state.as_deref() != Some(MigrationState::Switching.as_str()) {
            return Ok(false);
        }
        // A move leaves the group as it is: only its fields change places.
        if !spec.moved {
            sqlx::query(
                "update list_group_map set repeating = $3, physical = $4 \
                 where list_id = $1 and group_id = $2",
            )
            .bind(migration.list_id)
            .bind(migration.old_id)
            .bind(spec.to_repeating)
            .bind(spec.to_repeating.then_some(group_table))
            .execute(&mut *tx)
            .await?;
        }
        for field in &spec.fields {
            sqlx::query(
                "update list_column_map set group_id = $3, physical = $4 \
                 where list_id = $1 and column_id = $2",
            )
            .bind(migration.list_id)
            .bind(field.column)
            .bind(spec.to_repeating.then_some(migration.old_id))
            .bind(format!("c_{}", field.to))
            .execute(&mut *tx)
            .await?;
        }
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
        tx.commit().await?;
        Ok(true)
    }

    /// Drops the old places of a switched flip: the item-table columns the group's fields had, or
    /// the group's table. A lock held for more than two seconds is [`DbError::is_transient`].
    ///
    /// # Errors
    /// The database error.
    pub async fn drop_group_flip_old(&self, migration: &ActiveMigration) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let (spec, item, group_table) = tables_of(&mut tx, migration).await?;
        if spec.moved {
            // The fields' old columns are in the table they moved out of.
            let old = if spec.to_repeating {
                &item
            } else {
                &group_table
            };
            drop_columns(&mut tx, old, &spec, true).await?;
        } else if spec.to_repeating {
            drop_columns(&mut tx, &item, &spec, true).await?;
        } else {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "drop table if exists {group_table}"
            )))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Drops the new places of a flip that did not switch: its table, or its new columns. Nothing
    /// to drop is not an error.
    ///
    /// # Errors
    /// The database error.
    pub async fn drop_group_flip_new(&self, migration: &ActiveMigration) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let (spec, item, group_table) = tables_of(&mut tx, migration).await?;
        drop_new_on(&mut tx, &spec, &item, &group_table).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Gives up a flip that has not switched: drops its new places and marks it failed with the
    /// error `abandoned`. Returns false, changing nothing, when it has switched or stopped.
    ///
    /// # Errors
    /// The database error.
    pub async fn abandon_group_flip(&self, migration: &ActiveMigration) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let (spec, item, group_table) = tables_of(&mut tx, migration).await?;
        let state: Option<String> =
            sqlx::query_scalar("select state from list_migrations where id = $1 for update")
                .bind(migration.id)
                .fetch_optional(&mut *tx)
                .await?;
        if !matches!(state.as_deref(), Some("copying" | "indexing" | "switching")) {
            return Ok(false);
        }
        drop_new_on(&mut tx, &spec, &item, &group_table).await?;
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

    /// Failed flips whose new places were never switched in and still exist: the group table they
    /// made, or their new item-table columns (what `drop_group_flip_new` could not drop when the
    /// flip failed). A flip that switched has its new places mapped and is not listed.
    ///
    /// # Errors
    /// The database error.
    pub async fn failed_flips_with_leftovers(&self) -> Result<Vec<ActiveMigration>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {MIGRATION_COLUMNS} from list_migrations m \
             where kind = 'group' and state = 'failed' and ( \
                 ((m.rule ->> 'to_repeating')::boolean \
                   and coalesce((m.rule ->> 'moved')::boolean, false) = false \
                   and exists (select 1 from information_schema.tables t \
                               where t.table_schema = current_schema() \
                                 and t.table_name = m.target ->> 'table') \
                   and not exists (select 1 from list_group_map g \
                                   where g.list_id = m.list_id \
                                     and g.physical = m.target ->> 'table')) \
                 or ((coalesce((m.rule ->> 'moved')::boolean, false) \
                      or not (m.rule ->> 'to_repeating')::boolean) \
                   and exists (select 1 from jsonb_array_elements(m.rule -> 'fields') f \
                               where exists (select 1 from information_schema.columns ic \
                                             where ic.table_schema = current_schema() \
                                               and ic.table_name = m.target ->> 'table' \
                                               and ic.column_name = 'c_' || (f ->> 'to')) \
                                 and not exists (select 1 from list_column_map c \
                                                 where c.list_id = m.list_id \
                                                   and c.column_id = (f ->> 'column')::uuid \
                                                   and c.physical = 'c_' || (f ->> 'to'))))) \
             limit 20"
        )))
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(migration_from_row).collect()
    }

    /// The list's finished flips, oldest first. A flip counts from its switch: the migration that
    /// is dropping its old places has switched already.
    ///
    /// # Errors
    /// The database error.
    pub async fn finished_flips(&self, list: Uuid) -> Result<Vec<GroupFlip>, DbError> {
        let rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "select old_id, rule from list_migrations \
             where list_id = $1 and kind = 'group' and state in ('dropping', 'done') \
               and retired_at is null \
               and coalesce((rule ->> 'moved')::boolean, false) = false \
             order by created_at, id",
        )
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(group, rule)| {
                let spec: FlipSpec = serde_json::from_value(rule).ok()?;
                Some(GroupFlip {
                    group,
                    to_repeating: spec.to_repeating,
                    started: spec.started,
                })
            })
            .collect())
    }

    /// The list's finished moves of fields between the item level and a repeating group, oldest
    /// first.
    ///
    /// # Errors
    /// The database error.
    pub async fn finished_moves(&self, list: Uuid) -> Result<Vec<FieldMove>, DbError> {
        let rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "select old_id, rule from list_migrations \
             where list_id = $1 and kind = 'group' and state in ('dropping', 'done') \
               and retired_at is null and coalesce((rule ->> 'moved')::boolean, false) \
             order by created_at, id",
        )
        .bind(list)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(group, rule)| {
                let spec: FlipSpec = serde_json::from_value(rule).ok()?;
                Some(spec.fields.into_iter().map(move |field| FieldMove {
                    column: field.column,
                    group,
                    into_group: spec.to_repeating,
                }))
            })
            .flatten()
            .collect())
    }

    /// The items of a repeating group's table whose entries after the first hold a value that
    /// differs from the first entry's and is not empty, in id order after `after`, with how many
    /// such entries each holds: the items that moving the field out of the group would flag.
    ///
    /// # Errors
    /// The database error.
    pub async fn items_with_differing_entries(
        &self,
        table_no: i32,
        group_no: i32,
        column_no: i32,
        pg_type: &str,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<(Uuid, i64)>, DbError> {
        let table = group_table(table_no, group_no);
        if !safe_table(&table) || !safe_column(&format!("c_{column_no}")) || !safe_pg_type(pg_type)
        {
            return Err(unsafe_location());
        }
        let column = format!("g.c_{column_no}");
        let filled = non_empty(&column, pg_type);
        let first = first_entry(&table);
        let first_value = first_value(&table, column_no);
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select g.item_id, count(*) from {table} g \
             where ($1::uuid is null or g.item_id > $1) and {filled} \
               and g.id <> {first} and {column} is distinct from {first_value} \
             group by g.item_id order by g.item_id limit $2",
        )))
        .bind(after)
        .bind(limit)
        .fetch_all(self.pool())
        .await?)
    }

    /// The items of a repeating group's table that hold more than one entry, in id order after
    /// `after`, with how many entries each holds: the items a change to a single group would flag.
    ///
    /// # Errors
    /// The database error.
    pub async fn items_with_extra_entries(
        &self,
        table_no: i32,
        group_no: i32,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<(Uuid, i64)>, DbError> {
        let table = group_table(table_no, group_no);
        if !safe_table(&table) {
            return Err(unsafe_location());
        }
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select item_id, count(*) from {table} where ($1::uuid is null or item_id > $1) \
             group by item_id having count(*) > 1 order by item_id limit $2"
        )))
        .bind(after)
        .bind(limit)
        .fetch_all(self.pool())
        .await?)
    }
}

async fn drop_columns(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    item: &str,
    spec: &FlipSpec,
    old: bool,
) -> Result<(), DbError> {
    let drops: Vec<String> = spec
        .fields
        .iter()
        .flat_map(|field| {
            names(if old { field.from } else { field.to }, field.shown)
                .into_iter()
                .map(|name| format!("drop column if exists {name}"))
        })
        .collect();
    if drops.is_empty() {
        return Ok(());
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "alter table {item} {}",
        drops.join(", ")
    )))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn drop_new_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    spec: &FlipSpec,
    item: &str,
    group_table: &str,
) -> Result<(), DbError> {
    if spec.moved {
        // The fields' new columns are in the table they move to.
        let new = if spec.to_repeating { group_table } else { item };
        drop_columns(tx, new, spec, false).await
    } else if spec.to_repeating {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop table if exists {group_table}"
        )))
        .execute(&mut **tx)
        .await?;
        Ok(())
    } else {
        drop_columns(tx, item, spec, false).await
    }
}

/// Replaces the entries of `matched` items by one entry for each that has a value in the group.
async fn flip_to_repeating(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    spec: &FlipSpec,
    group: Uuid,
    item: &str,
    group_table: &str,
    matched: &[Uuid],
) -> Result<(), DbError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "delete from {group_table} where item_id = any($1)"
    )))
    .bind(matched)
    .execute(&mut **tx)
    .await?;
    let entries: Vec<Uuid> = matched.iter().map(|id| entry_id(*id, group)).collect();
    let mut targets = String::new();
    let mut sources = String::new();
    let mut any = Vec::new();
    for field in &spec.fields {
        for (to, from) in names(field.to, field.shown)
            .into_iter()
            .zip(names(field.from, field.shown))
        {
            targets.push_str(&format!(", {to}"));
            sources.push_str(&format!(", t.{from}"));
        }
        any.push(format!("t.c_{} is not null", field.from));
    }
    if any.is_empty() {
        return Ok(());
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into {group_table} (id, item_id, parent_entry_id, pos{targets}) \
         select v.entry, t.id, null, 0{sources} from {item} t \
         join unnest($1::uuid[], $2::uuid[]) as v(id, entry) on t.id = v.id \
         where {}",
        any.join(" or ")
    )))
    .bind(matched)
    .bind(&entries)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// One entry beyond the first, as the group table holds it: its id and each field's value and
/// shown text.
type ExtraEntry = (Uuid, Vec<(Option<Value>, Option<String>)>);

/// Writes the first entry's values of `matched` items into the new item columns, and flags the
/// items that have more entries. Returns the number of items flagged.
async fn flip_to_single(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    migration: &ActiveMigration,
    spec: &FlipSpec,
    (item, group_table): (&str, &str),
    matched: &[Uuid],
    describe: &(dyn Fn(Uuid, Option<Value>, Option<String>) -> Value + Sync),
) -> Result<u64, DbError> {
    if !spec.fields.is_empty() {
        let mut clear = Vec::new();
        let mut copy = Vec::new();
        for field in &spec.fields {
            for (to, from) in names(field.to, field.shown)
                .into_iter()
                .zip(names(field.from, field.shown))
            {
                clear.push(format!("{to} = null"));
                copy.push(format!("{to} = e.{from}"));
            }
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {item} set {} where id = any($1)",
            clear.join(", ")
        )))
        .bind(matched)
        .execute(&mut **tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {item} t set {} \
             from (select distinct on (item_id) * from {group_table} \
                   where item_id = any($1) order by item_id, pos, id) e \
             where t.id = e.item_id",
            copy.join(", ")
        )))
        .bind(matched)
        .execute(&mut **tx)
        .await?;
    }
    let mut select = String::new();
    for field in &spec.fields {
        select.push_str(&format!(", {}", json_of(&format!("g.c_{}", field.from))));
        if field.shown {
            select.push_str(&format!(", g.c_{}_shown", field.from));
        } else {
            select.push_str(", null::text");
        }
    }
    let extras = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select g.item_id, g.id{select} from {group_table} g \
         where g.item_id = any($1) \
           and g.id <> (select f.id from {group_table} f where f.item_id = g.item_id \
                        order by f.pos, f.id limit 1) \
         order by g.item_id, g.pos, g.id"
    )))
    .bind(matched)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_item: Vec<(Uuid, Vec<ExtraEntry>)> = Vec::new();
    for row in &extras {
        use sqlx::Row;
        let item_id: Uuid = row.try_get(0)?;
        let entry: Uuid = row.try_get(1)?;
        let mut values = Vec::with_capacity(spec.fields.len());
        for index in 0..spec.fields.len() {
            let value: Option<Value> = row.try_get(2 + index * 2)?;
            let shown: Option<String> = row.try_get(3 + index * 2)?;
            values.push((value.filter(|value| !value.is_null()), shown));
        }
        match by_item.last_mut() {
            Some((last, entries)) if *last == item_id => entries.push((entry, values)),
            _ => by_item.push((item_id, vec![(entry, values)])),
        }
    }
    let mut flags = Vec::with_capacity(by_item.len());
    for (item_id, entries) in by_item {
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|(entry, values)| {
                let mut object = Map::new();
                for (field, (value, shown)) in spec.fields.iter().zip(values) {
                    object.insert(
                        field.column.to_string(),
                        describe(field.column, value, shown),
                    );
                }
                json!({ "id": entry, "values": object, "groups": {} })
            })
            .collect();
        flags.push(Flag {
            item: item_id,
            column: migration.new_id,
            reason: FlagReason::Unconverted,
            old_value: Some(Value::Array(entries)),
        });
    }
    flag_on(tx, migration.list_id, item, &flags).await?;
    u64::try_from(flags.len()).map_err(DbError::new)
}

/// Moves the fields' values of `matched` items from the item table into the group's table: each
/// goes to the item's first entry; an item with no entry and a value that is not empty gets one,
/// with the id [`entry_id`] gives.
async fn move_into_group(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    spec: &FlipSpec,
    group: Uuid,
    (item, group_table): (&str, &str),
    matched: &[Uuid],
) -> Result<(), DbError> {
    if spec.fields.is_empty() {
        return Ok(());
    }
    let mut sets = Vec::new();
    let mut targets = String::new();
    let mut sources = String::new();
    let mut any = Vec::new();
    for field in &spec.fields {
        for (to, from) in names(field.to, field.shown)
            .into_iter()
            .zip(names(field.from, field.shown))
        {
            sets.push(format!("{to} = t.{from}"));
            targets.push_str(&format!(", {to}"));
            sources.push_str(&format!(", t.{from}"));
        }
        any.push(non_empty(&format!("t.c_{}", field.from), &field.pg_type));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {group_table} g set {} from {item} t \
         where t.id = any($1) and g.id = \
             (select f.id from {group_table} f where f.item_id = t.id \
              order by f.pos, f.id limit 1)",
        sets.join(", ")
    )))
    .bind(matched)
    .execute(&mut **tx)
    .await?;
    let entries: Vec<Uuid> = matched.iter().map(|id| entry_id(*id, group)).collect();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into {group_table} (id, item_id, parent_entry_id, pos{targets}) \
         select v.entry, t.id, null, 0{sources} from {item} t \
         join unnest($1::uuid[], $2::uuid[]) as v(id, entry) on t.id = v.id \
         where not exists (select 1 from {group_table} e where e.item_id = t.id) \
           and ({})",
        any.join(" or ")
    )))
    .bind(matched)
    .bind(&entries)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Moves the fields' values of `matched` items from the group's table into the item table: the
/// first entry's values are kept (empty for an item without entries). An item whose other entries
/// hold a different value that is not empty is flagged `unconverted` on the field, with those
/// values as the old value. Returns the number of flags made.
async fn move_out_of_group(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    migration: &ActiveMigration,
    spec: &FlipSpec,
    (item, group_table): (&str, &str),
    matched: &[Uuid],
    describe: &(dyn Fn(Uuid, Option<Value>, Option<String>) -> Value + Sync),
) -> Result<u64, DbError> {
    if spec.fields.is_empty() {
        return Ok(0);
    }
    let mut clear = Vec::new();
    let mut copy = Vec::new();
    for field in &spec.fields {
        for (to, from) in names(field.to, field.shown)
            .into_iter()
            .zip(names(field.from, field.shown))
        {
            clear.push(format!("{to} = null"));
            copy.push(format!("{to} = e.{from}"));
        }
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {item} set {} where id = any($1)",
        clear.join(", ")
    )))
    .bind(matched)
    .execute(&mut **tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {item} t set {} \
         from (select distinct on (item_id) * from {group_table} \
               where item_id = any($1) order by item_id, pos, id) e \
         where t.id = e.item_id",
        copy.join(", ")
    )))
    .bind(matched)
    .execute(&mut **tx)
    .await?;
    let mut flags = Vec::new();
    for field in &spec.fields {
        use sqlx::Row;
        let column = format!("g.c_{}", field.from);
        let json = json_of(&column);
        let filled = non_empty(&column, &field.pg_type);
        let first = first_entry(group_table);
        let first_value = first_value(group_table, field.from);
        let shown = if field.shown {
            format!("g.c_{}_shown", field.from)
        } else {
            "null::text".to_owned()
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select g.item_id, {json}, {shown} from {group_table} g \
             where g.item_id = any($1) and g.id <> {first} and {filled} \
               and {column} is distinct from {first_value} \
             order by g.item_id, g.pos, g.id"
        )))
        .bind(matched)
        .fetch_all(&mut **tx)
        .await?;
        let mut by_item: Vec<(Uuid, Vec<Value>)> = Vec::new();
        for row in &rows {
            let item_id: Uuid = row.try_get(0)?;
            let value: Option<Value> = row.try_get(1)?;
            let shown: Option<String> = row.try_get(2)?;
            let value = describe(field.column, value.filter(|value| !value.is_null()), shown);
            match by_item.last_mut() {
                Some((last, values)) if *last == item_id => values.push(value),
                _ => by_item.push((item_id, vec![value])),
            }
        }
        for (item_id, values) in by_item {
            flags.push(Flag {
                item: item_id,
                column: field.column,
                reason: FlagReason::Unconverted,
                old_value: Some(Value::Array(values)),
            });
        }
    }
    flag_on(tx, migration.list_id, item, &flags).await?;
    u64::try_from(flags.len()).map_err(DbError::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Computed apart from this code (SHA-1 of the group's 16 bytes then the item's, with the
    /// version and variant bits of RFC 4122 version 5 set).
    #[test]
    fn entry_id_is_the_version_5_uuid_of_the_item_in_the_group() {
        let group = Uuid::from_u128(0x6ba7_b810_9dad_11d1_80b4_00c0_4fd4_30c8);
        let item = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001);
        let id = entry_id(item, group);
        assert_eq!(id.to_string(), "f3f9a9a6-022e-5461-978c-35495ce5a74a");
        assert_eq!(id.get_version_num(), 5);

        let group = Uuid::from_u128(0x1111_1111_2222_4333_8444_5555_5555_5555);
        let item = Uuid::from_u128(0xaaaa_aaaa_bbbb_4ccc_8ddd_eeee_eeee_eeee);
        assert_eq!(
            entry_id(item, group).to_string(),
            "8b8b5a35-5d42-569e-9278-086cddb4197c"
        );
    }
}
