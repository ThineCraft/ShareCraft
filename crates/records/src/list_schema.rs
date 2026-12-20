//! PostgreSQL's queryable mirror of list definitions and list metadata.

use collab_core::ids::{NodeId, UserId};
use revisions::{Author, ColumnRecord, Level, ListRecord, Stamp, TypeRecord};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::events::record;
use crate::{AccessError, Db, DbError, NewEvent, NodeKind, Perms};

/// A column definition reconstructed from its normalized PostgreSQL row.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnRow {
    /// The definition as Git holds it.
    pub record: ColumnRecord,
}

/// A content-type definition reconstructed from its PostgreSQL mirror.
#[derive(Clone, Debug, PartialEq)]
pub struct TypeRow {
    /// The definition as Git holds it.
    pub record: TypeRecord,
}

/// The stable PostgreSQL metadata allocated to one list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    /// The list's tree-node identifier.
    pub id: Uuid,
    /// The site containing the list.
    pub site: Uuid,
    /// The content type used by the list.
    pub content_type: Uuid,
    /// The database holding the list's physical tables.
    pub database: String,
    /// The never-reused number in the list's `lt_<n>` table name.
    pub table_no: i32,
    /// The next number available for a physical field column.
    pub next_column: i32,
    /// The next number available for a physical repeating-group table.
    pub next_group: i32,
    /// The list-ref tip last mirrored into item tables.
    pub synced_tip: Option<String>,
    /// Whether the list's physical structure still needs work.
    pub structure_pending: bool,
    /// Whether item operations are stopped until repair succeeds.
    pub unavailable: bool,
}

/// The cheap start-up facts used to decide whether one live list needs any further work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRepairState {
    /// The live list node identifier.
    pub id: Uuid,
    /// Mirrored metadata, absent when the list row has not been created yet.
    pub row: Option<ListRow>,
    /// Whether the item table and every recorded repeating-group table exist.
    pub tables_present: bool,
    /// The structure generation whose added columns still need a full item refill.
    pub refill_generation: Option<i64>,
}

/// A structure job made in the same transaction as the list's switch to a new type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchJob {
    /// The new job's identifier.
    pub id: Uuid,
    /// The version of the new type the job converts the list to.
    pub type_version: i32,
    /// Who started it.
    pub started_by: Option<Uuid>,
}

/// A list that moves to the content type the same change creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListSwitch {
    /// The list.
    pub list: Uuid,
    /// The type it now uses, one of the change's types.
    pub content_type: Uuid,
    /// The job that converts the list, made with the switch so no run can see the new type
    /// without it.
    pub job: Option<SwitchJob>,
}

fn level_site(level: &Level) -> Option<Uuid> {
    match level {
        Level::Org => None,
        Level::Site(site) => Some(*site),
    }
}

fn level(site: Option<Uuid>) -> Level {
    site.map_or(Level::Org, Level::Site)
}

fn json(value: &impl serde::Serialize) -> Result<Value, DbError> {
    serde_json::to_value(value).map_err(DbError::new)
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, sqlx::Error> {
    serde_json::from_value(value).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

fn column_from_row(row: &PgRow) -> Result<ColumnRow, sqlx::Error> {
    Ok(ColumnRow {
        record: ColumnRecord {
            schema: 1,
            id: row.try_get("id")?,
            level: level(row.try_get("level_site")?),
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            group: row.try_get("grp")?,
            kind: decode(row.try_get("kind")?)?,
            created: Stamp {
                at: row.try_get("created_at")?,
                by: decode::<Author>(row.try_get("created_by")?)?,
            },
            changed: row
                .try_get::<Option<Value>, _>("changed_at")?
                .map(decode)
                .transpose()?,
            replaced_by: row.try_get("replaced_by")?,
        },
    })
}

fn type_from_row(row: &PgRow) -> Result<TypeRow, sqlx::Error> {
    Ok(TypeRow {
        record: decode(row.try_get("record")?)?,
    })
}

fn list_from_row(row: &PgRow) -> Result<ListRow, sqlx::Error> {
    Ok(ListRow {
        id: row.try_get("id")?,
        site: row.try_get("site")?,
        content_type: row.try_get("content_type")?,
        database: row.try_get("database")?,
        table_no: row.try_get("table_no")?,
        next_column: row.try_get("next_column")?,
        next_group: row.try_get("next_group")?,
        synced_tip: row.try_get("synced_tip")?,
        structure_pending: row.try_get("structure_pending")?,
        unavailable: row.try_get("unavailable")?,
    })
}

const LIST_COLUMNS: &str = "id, site, content_type, database, table_no, next_column, next_group, \
                            synced_tip, structure_pending, unavailable";

async fn upsert_column_on(conn: &mut PgConnection, record: &ColumnRecord) -> Result<(), DbError> {
    sqlx::query(
        "insert into list_columns_def \
             (id, level_site, name, description, grp, kind, created_at, created_by, changed_at, \
              replaced_by) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         on conflict (id) do update set level_site = excluded.level_site, \
             name = excluded.name, description = excluded.description, grp = excluded.grp, \
             kind = excluded.kind, created_at = excluded.created_at, \
             created_by = excluded.created_by, changed_at = excluded.changed_at, \
             replaced_by = excluded.replaced_by",
    )
    .bind(record.id)
    .bind(level_site(&record.level))
    .bind(&record.name)
    .bind(&record.description)
    .bind(&record.group)
    .bind(json(&record.kind)?)
    .bind(&record.created.at)
    .bind(json(&record.created.by)?)
    .bind(record.changed.as_ref().map(json).transpose()?)
    .bind(record.replaced_by)
    .execute(conn)
    .await?;
    Ok(())
}

async fn upsert_type_on(conn: &mut PgConnection, record: &TypeRecord) -> Result<(), DbError> {
    let version = i32::try_from(record.version).map_err(DbError::new)?;
    sqlx::query(
        "insert into content_types \
             (id, level_site, name, description, parent, version, record, created_at, \
              created_by, changed_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         on conflict (id) do update set level_site = excluded.level_site, \
             name = excluded.name, description = excluded.description, \
             parent = excluded.parent, version = excluded.version, record = excluded.record, \
             created_at = excluded.created_at, created_by = excluded.created_by, \
             changed_at = excluded.changed_at",
    )
    .bind(record.id)
    .bind(level_site(&record.level))
    .bind(&record.name)
    .bind(&record.description)
    .bind(record.parent)
    .bind(version)
    .bind(json(record)?)
    .bind(&record.created.at)
    .bind(json(&record.created.by)?)
    .bind(record.changed.as_ref().map(json).transpose()?)
    .execute(conn)
    .await?;
    Ok(())
}

/// Inserts or refreshes one list row on an existing connection.
pub(crate) async fn upsert_list_on(
    conn: &mut PgConnection,
    record: &ListRecord,
) -> Result<(), DbError> {
    sqlx::query(
        "insert into lists (id, site, content_type, database, structure_pending) \
         values ($1, $2, $3, $4, true) \
         on conflict (id) do update set site = excluded.site, \
             content_type = excluded.content_type, database = excluded.database, \
             structure_pending = true",
    )
    .bind(record.id)
    .bind(record.site)
    .bind(record.content_type)
    .bind(&record.database)
    .execute(conn)
    .await?;
    Ok(())
}

impl Db {
    /// Adds or replaces a column definition in the PostgreSQL mirror.
    pub async fn upsert_column(&self, record: &ColumnRecord) -> Result<(), DbError> {
        upsert_column_on(&mut *self.pool().acquire().await?, record).await
    }

    /// Adds or replaces a content-type definition in the PostgreSQL mirror.
    pub async fn upsert_type(&self, record: &TypeRecord) -> Result<(), DbError> {
        upsert_type_on(&mut *self.pool().acquire().await?, record).await
    }

    /// Removes mirrored definitions absent from Git unless a live list still depends on them.
    ///
    /// The returned column and type identifiers are absent from Git but retained because at least
    /// one list uses them. Callers record those identifiers as broken schema definitions.
    pub async fn prune_schema_definitions(
        &self,
        current_columns: &[Uuid],
        current_types: &[Uuid],
    ) -> Result<(Vec<Uuid>, Vec<Uuid>), DbError> {
        let mut transaction = self.pool().begin().await?;
        let broken_types: Vec<Uuid> = sqlx::query_scalar(
            "with recursive used_types(id) as ( \
                 select content_type from lists union \
                 select definitions.parent from content_types definitions \
                 join used_types used on definitions.id = used.id \
                 where definitions.parent is not null \
             ) \
             select definitions.id from content_types definitions \
             join used_types used on used.id = definitions.id \
             where not (definitions.id = any($1::uuid[])) \
             order by definitions.id",
        )
        .bind(current_types)
        .fetch_all(&mut *transaction)
        .await?;
        let broken_columns: Vec<Uuid> = sqlx::query_scalar(
            "with recursive used_types(id) as ( \
                 select content_type from lists union \
                 select definitions.parent from content_types definitions \
                 join used_types used on definitions.id = used.id \
                 where definitions.parent is not null \
             ) \
             select definitions.id from list_columns_def definitions \
             where not (definitions.id = any($1::uuid[])) and ( \
                 exists (select 1 from list_column_map map \
                         where map.column_id = definitions.id) or \
                 exists (select 1 from used_types used \
                         join content_types types on types.id = used.id \
                         where types.record::text like \
                               '%' || definitions.id::text || '%') \
             ) \
             order by definitions.id",
        )
        .bind(current_columns)
        .fetch_all(&mut *transaction)
        .await?;
        sqlx::query(
            "delete from content_types definitions \
             where not (definitions.id = any($1::uuid[])) \
               and not (definitions.id = any($2::uuid[])) \
               and not exists ( \
                   select 1 from content_types child \
                   where child.parent = definitions.id \
                     and child.id = any($1::uuid[]) \
               )",
        )
        .bind(current_types)
        .bind(&broken_types)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "delete from list_columns_def definitions \
             where not (definitions.id = any($1::uuid[])) \
               and not (definitions.id = any($2::uuid[]))",
        )
        .bind(current_columns)
        .bind(&broken_columns)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok((broken_columns, broken_types))
    }

    /// Re-judges and mirrors one authoritative schema change with its event and synced Git tip
    /// in one transaction.
    ///
    /// Organisation changes require `actor` to remain an enabled administrator. Site changes
    /// require `actor` to retain `manage_site` on that live site. A database failure before this
    /// judgment is [`AccessError::Unjudged`]; a statement failure after it is
    /// [`AccessError::Db`]; an uncertain commit is [`AccessError::CommitOutcomeUnknown`].
    ///
    /// # Errors
    /// Returns an access refusal when the second judgment fails, or the classified database
    /// failure described above. No part of a transaction that rolls back is retained.
    pub async fn apply_schema_change(
        &self,
        columns: &[ColumnRecord],
        types: &[TypeRecord],
        actor: UserId,
        level: &Level,
        event: NewEvent,
        tip: &str,
    ) -> Result<(), AccessError> {
        self.apply_schema_change_for_list(columns, types, actor, level, event, tip, None)
            .await
    }

    /// [`Db::apply_schema_change`] that also moves one list to a type the change creates, and
    /// makes that list's structure job, in the same transaction.
    ///
    /// # Errors
    /// As [`Db::apply_schema_change`].
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_schema_change_for_list(
        &self,
        columns: &[ColumnRecord],
        types: &[TypeRecord],
        actor: UserId,
        level: &Level,
        event: NewEvent,
        tip: &str,
        switch: Option<&ListSwitch>,
    ) -> Result<(), AccessError> {
        let unjudged = |error: sqlx::Error| AccessError::Unjudged(error.into());
        let mut transaction = match level {
            Level::Org => {
                let mut transaction = self.pool().begin().await.map_err(unjudged)?;
                let admin: Option<bool> = sqlx::query_scalar(
                    "select is_admin and disabled_at is null from users where id = $1 for share",
                )
                .bind(actor.0)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(unjudged)?;
                if admin != Some(true) {
                    return Err(AccessError::Forbidden);
                }
                transaction
            }
            Level::Site(site) => {
                let (transaction, links, _) = self
                    .lock_chain(actor, NodeId(*site), false, None, None, false)
                    .await
                    .map_err(|error| match error {
                        AccessError::Db(error) => AccessError::Unjudged(error),
                        other => other,
                    })?;
                let link = links.last().ok_or(AccessError::NotFound)?;
                if link.node.kind != NodeKind::Site || link.node.deleted {
                    return Err(AccessError::NotFound);
                }
                link.role
                    .as_ref()
                    .ok_or(AccessError::NotFound)?
                    .require(Perms::MANAGE_SITE)?;
                transaction
            }
        };
        for column in columns {
            upsert_column_on(&mut transaction, column).await?;
        }
        for content_type in types {
            upsert_type_on(&mut transaction, content_type).await?;
        }
        if let Some(switch) = switch {
            sqlx::query("update lists set content_type = $2 where id = $1")
                .bind(switch.list)
                .bind(switch.content_type)
                .execute(&mut *transaction)
                .await?;
            if let Some(job) = &switch.job {
                sqlx::query(
                    "insert into structure_jobs (id, type_id, type_version, started_by) \
                     values ($1, $2, $3, $4)",
                )
                .bind(job.id)
                .bind(switch.content_type)
                .bind(job.type_version)
                .bind(job.started_by)
                .execute(&mut *transaction)
                .await?;
                sqlx::query(
                    "insert into structure_job_lists (job_id, list_id, position, state) \
                     values ($1, $2, 0, 'waiting')",
                )
                .bind(job.id)
                .bind(switch.list)
                .execute(&mut *transaction)
                .await?;
            }
        }
        let changed_types = types.iter().map(|record| record.id).collect::<Vec<_>>();
        let changed_columns = columns.iter().map(|record| record.id).collect::<Vec<_>>();
        sqlx::query(
            "with recursive affected_types(id) as ( \
                 select unnest($1::uuid[]) union \
                 select child.id from content_types child \
                 join affected_types parent on child.parent = parent.id \
             ), affected_lists(id) as ( \
                 select lists.id from lists \
                 join affected_types on affected_types.id = lists.content_type \
                 union \
                 select map.list_id from list_column_map map \
                 where map.column_id = any($2::uuid[]) \
             ) \
             update lists set structure_pending = true, \
                 structure_generation = structure_generation + 1 \
             from affected_lists \
             where lists.id = affected_lists.id and not exists ( \
                 select 1 from nodes where nodes.id = lists.id and nodes.purged_at is not null \
             )",
        )
        .bind(&changed_types)
        .bind(&changed_columns)
        .execute(&mut *transaction)
        .await?;
        record(&mut transaction, event).await?;
        sqlx::query(
            "insert into schema_sync (only_row, synced_tip) values (true, $1) \
             on conflict (only_row) do update set synced_tip = case \
                 when cardinality(schema_sync.broken_columns) = 0 \
                  and cardinality(schema_sync.broken_types) = 0 \
                 then excluded.synced_tip else null end \
             where schema_sync.synced_tip is not null",
        )
        .bind(tip)
        .execute(&mut *transaction)
        .await?;
        transaction
            .commit()
            .await
            .map_err(|error| AccessError::CommitOutcomeUnknown(error.into()))?;
        Ok(())
    }

    /// Returns organisation columns and, when `site` is present, that site's columns.
    pub async fn columns(&self, site: Option<Uuid>) -> Result<Vec<ColumnRow>, DbError> {
        let rows = sqlx::query(
            "select id, level_site, name, description, grp, kind, created_at, created_by, \
                    changed_at, replaced_by from list_columns_def \
             where level_site is null or level_site = $1 \
             order by lower(name), id",
        )
        .bind(site)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(column_from_row)
            .collect::<Result<_, _>>()
            .map_err(DbError::from)
    }

    /// Returns organisation content types and, when `site` is present, that site's types.
    pub async fn types(&self, site: Option<Uuid>) -> Result<Vec<TypeRow>, DbError> {
        let rows = sqlx::query(
            "select record from content_types \
             where level_site is null or level_site = $1 \
             order by lower(name), id",
        )
        .bind(site)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(type_from_row)
            .collect::<Result<_, _>>()
            .map_err(DbError::from)
    }

    /// Returns one column definition, if PostgreSQL holds it.
    pub async fn column(&self, id: Uuid) -> Result<Option<ColumnRow>, DbError> {
        let row = sqlx::query(
            "select id, level_site, name, description, grp, kind, created_at, created_by, \
                    changed_at, replaced_by from list_columns_def where id = $1",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(column_from_row)
            .transpose()
            .map_err(DbError::from)
    }

    /// Returns one content-type definition, if PostgreSQL holds it.
    pub async fn content_type(&self, id: Uuid) -> Result<Option<TypeRow>, DbError> {
        let row = sqlx::query("select record from content_types where id = $1")
            .bind(id)
            .fetch_optional(self.pool())
            .await?;
        row.as_ref()
            .map(type_from_row)
            .transpose()
            .map_err(DbError::from)
    }

    /// Returns the identifiers of every list directly using `type_id`.
    pub async fn lists_of_type(&self, type_id: Uuid) -> Result<Vec<Uuid>, DbError> {
        sqlx::query_scalar("select id from lists where content_type = $1 order by id")
            .bind(type_id)
            .fetch_all(self.pool())
            .await
            .map_err(DbError::from)
    }

    /// Returns the stable metadata for one list, if PostgreSQL holds it.
    pub async fn list(&self, id: Uuid) -> Result<Option<ListRow>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {LIST_COLUMNS} from lists where id = $1"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(list_from_row)
            .transpose()
            .map_err(DbError::from)
    }

    /// Inserts or refreshes a list's metadata, allocating a permanent table number on insert.
    pub async fn insert_list(&self, record: &ListRecord) -> Result<ListRow, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into lists (id, site, content_type, database) values ($1, $2, $3, $4) \
             on conflict (id) do update set site = excluded.site, \
                 content_type = excluded.content_type, database = excluded.database \
             returning {LIST_COLUMNS}"
        )))
        .bind(record.id)
        .bind(record.site)
        .bind(record.content_type)
        .bind(&record.database)
        .fetch_one(self.pool())
        .await?;
        list_from_row(&row).map_err(DbError::from)
    }

    /// Reads the cheap reconciliation state of every non-purged list in one query.
    pub async fn list_repair_states(&self) -> Result<Vec<ListRepairState>, DbError> {
        let rows = sqlx::query(
            "select nodes.id, lists.id as list_id, lists.site, lists.content_type, \
                    lists.database, lists.table_no, lists.next_column, lists.next_group, \
                    lists.synced_tip, lists.structure_pending, lists.unavailable, \
                    lists.refill_generation, \
                    (lists.id is not null \
                     and to_regclass('lt_' || lists.table_no::text) is not null \
                     and not exists ( \
                         select 1 from list_group_map groups \
                         where groups.list_id = lists.id and groups.physical is not null \
                           and to_regclass(groups.physical) is null \
                     )) as tables_present \
             from nodes left join lists on lists.id = nodes.id \
             where nodes.kind = 'list' and nodes.purged_at is null order by nodes.id",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(list_repair_state_from_row).collect()
    }

    /// Reads the cheap reconciliation state of one non-purged list.
    pub async fn list_repair_state(&self, id: Uuid) -> Result<Option<ListRepairState>, DbError> {
        let row = sqlx::query(
            "select nodes.id, lists.id as list_id, lists.site, lists.content_type, \
                    lists.database, lists.table_no, lists.next_column, lists.next_group, \
                    lists.synced_tip, lists.structure_pending, lists.unavailable, \
                    lists.refill_generation, \
                    (lists.id is not null \
                     and to_regclass('lt_' || lists.table_no::text) is not null \
                     and not exists ( \
                         select 1 from list_group_map groups \
                         where groups.list_id = lists.id and groups.physical is not null \
                           and to_regclass(groups.physical) is null \
                     )) as tables_present \
             from nodes left join lists on lists.id = nodes.id \
             where nodes.id = $1 and nodes.kind = 'list' and nodes.purged_at is null",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(list_repair_state_from_row).transpose()
    }

    /// Leaves a list queued for another physical-structure attempt.
    pub async fn mark_list_structure_pending(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query("update lists set structure_pending = true where id = $1")
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Returns the schema-ref tip last mirrored into PostgreSQL.
    pub async fn schema_synced_tip(&self) -> Result<Option<String>, DbError> {
        sqlx::query_scalar("select synced_tip from schema_sync where only_row")
            .fetch_optional(self.pool())
            .await
            .map(|value| value.flatten())
            .map_err(DbError::from)
    }

    /// Returns definition identifiers that failed at the last completed schema reconciliation.
    pub async fn schema_reconcile_failures(&self) -> Result<(Vec<Uuid>, Vec<Uuid>), DbError> {
        sqlx::query_as("select broken_columns, broken_types from schema_sync where only_row")
            .fetch_one(self.pool())
            .await
            .map_err(DbError::from)
    }

    /// Records a schema-change tip unless the mirror already needs full reconciliation.
    pub async fn set_schema_synced_tip_after_schema_change(
        &self,
        tip: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "insert into schema_sync (only_row, synced_tip) values (true, $1) \
             on conflict (only_row) do update set synced_tip = excluded.synced_tip \
             where schema_sync.synced_tip is not null",
        )
        .bind(tip)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Records the schema-ref tip after a full reconciliation from Git succeeds.
    pub async fn set_schema_synced_tip_after_reconcile(&self, tip: &str) -> Result<(), DbError> {
        self.set_schema_reconcile_result(tip, &[], &[]).await
    }

    /// Records a completed schema reconciliation and the definitions that could not be mirrored.
    pub async fn set_schema_reconcile_result(
        &self,
        tip: &str,
        broken_columns: &[Uuid],
        broken_types: &[Uuid],
    ) -> Result<(), DbError> {
        sqlx::query(
            "insert into schema_sync \
                 (only_row, synced_tip, broken_columns, broken_types) \
             values (true, $1, $2, $3) \
             on conflict (only_row) do update set \
                 synced_tip = excluded.synced_tip, \
                 broken_columns = excluded.broken_columns, \
                 broken_types = excluded.broken_types",
        )
        .bind(tip)
        .bind(broken_columns)
        .bind(broken_types)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Marks the PostgreSQL schema mirror for a full reconciliation from Git.
    pub async fn mark_schema_out_of_step(&self) -> Result<(), DbError> {
        sqlx::query(
            "insert into schema_sync \
                 (only_row, synced_tip, broken_columns, broken_types) \
             values (true, null, '{}', '{}') \
             on conflict (only_row) do update set \
                 synced_tip = null, broken_columns = '{}', broken_types = '{}'",
        )
        .execute(self.pool())
        .await?;
        Ok(())
    }
}

fn list_repair_state_from_row(row: &PgRow) -> Result<ListRepairState, DbError> {
    let id: Uuid = row.try_get("id")?;
    let list_id: Option<Uuid> = row.try_get("list_id")?;
    let mirrored = list_id
        .map(|list_id| {
            Ok::<ListRow, sqlx::Error>(ListRow {
                id: list_id,
                site: row.try_get("site")?,
                content_type: row.try_get("content_type")?,
                database: row.try_get("database")?,
                table_no: row.try_get("table_no")?,
                next_column: row.try_get("next_column")?,
                next_group: row.try_get("next_group")?,
                synced_tip: row.try_get("synced_tip")?,
                structure_pending: row.try_get("structure_pending")?,
                unavailable: row.try_get("unavailable")?,
            })
        })
        .transpose()?;
    Ok(ListRepairState {
        id,
        row: mirrored,
        tables_present: row.try_get("tables_present")?,
        refill_generation: row.try_get("refill_generation")?,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use collab_core::ids::{NodeId, UserId};
    use revisions::{
        Author, ColumnKind, ColumnRecord, FieldUse, Level, ListRecord, Stamp, TypeRecord,
    };
    use sqlx::Row;
    use uuid::Uuid;

    use crate::test_support::TestDb;
    use crate::{AccessError, NewEvent, NodeKind};

    fn stamp() -> Stamp {
        Stamp {
            at: "2026-12-03T12:00:00Z".into(),
            by: Author {
                id: Uuid::new_v4().to_string(),
                name: "Ann Tester".into(),
            },
        }
    }

    fn column(id: Uuid, level: Level, name: &str) -> ColumnRecord {
        ColumnRecord {
            schema: 1,
            id,
            level,
            name: name.into(),
            description: "Shown on purchase orders".into(),
            group: "Purchasing".into(),
            kind: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            created: stamp(),
            changed: None,
            replaced_by: None,
        }
    }

    fn content_type(id: Uuid, column: Uuid) -> TypeRecord {
        TypeRecord {
            schema: 1,
            id,
            level: Level::Org,
            name: "Purchase order".into(),
            description: "An order sent to a supplier".into(),
            parent: None,
            version: 1,
            fields: vec![FieldUse {
                column,
                required: true,
                hidden: false,
                default: None,
                read_only: false,
                indexed: true,
                unique: false,
            }],
            groups: Vec::new(),
            changes: Vec::new(),
            created: stamp(),
            changed: None,
            replaced: Vec::new(),
        }
    }

    async fn insert_site(test: &TestDb, site: Uuid, name: &str) {
        sqlx::query(
            "insert into nodes (id, kind, site_id, name, created_at) \
             values ($1, 'site', $1, $2, now())",
        )
        .bind(site)
        .bind(name)
        .execute(test.db.test_pool())
        .await
        .expect("insert site");
    }

    async fn insert_list_node(test: &TestDb, list: Uuid, site: Uuid, name: &str) {
        sqlx::query(
            "insert into nodes (id, kind, parent_id, site_id, name, created_at) \
             values ($1, 'list', $2, $2, $3, now())",
        )
        .bind(list)
        .bind(site)
        .bind(name)
        .execute(test.db.test_pool())
        .await
        .expect("insert list node");
    }

    #[tokio::test]
    async fn definitions_round_trip() {
        let test = TestDb::create().await;
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");
        let content_type = content_type(Uuid::new_v4(), column.id);

        test.db.upsert_column(&column).await.expect("upsert column");
        test.db
            .upsert_type(&content_type)
            .await
            .expect("upsert type");

        assert_eq!(
            test.db
                .column(column.id)
                .await
                .expect("read column")
                .expect("column exists")
                .record,
            column
        );
        assert_eq!(
            test.db
                .content_type(content_type.id)
                .await
                .expect("read type")
                .expect("content type exists")
                .record,
            content_type
        );
        assert_eq!(
            test.db.types(None).await.expect("list types")[0].record,
            content_type
        );
        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            None
        );
        test.db
            .set_schema_synced_tip_after_reconcile("schema-tip")
            .await
            .expect("write schema tip");
        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            Some("schema-tip".into())
        );
    }

    #[tokio::test]
    async fn mark_schema_out_of_step_clears_synced_tip() {
        let test = TestDb::create().await;
        test.db
            .set_schema_synced_tip_after_reconcile("schema-tip")
            .await
            .expect("write schema tip");

        test.db
            .mark_schema_out_of_step()
            .await
            .expect("mark schema out of step");

        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            None
        );
    }

    #[tokio::test]
    async fn reupsert_keeps_one_row() {
        let test = TestDb::create().await;
        let mut column = column(Uuid::new_v4(), Level::Org, "Supplier");
        let mut content_type = content_type(Uuid::new_v4(), column.id);
        test.db.upsert_column(&column).await.expect("upsert column");
        test.db
            .upsert_type(&content_type)
            .await
            .expect("upsert type");
        column.name = "Vendor".into();
        content_type.name = "Revised purchase order".into();
        content_type.version = 2;

        test.db
            .upsert_column(&column)
            .await
            .expect("re-upsert column");
        test.db
            .upsert_type(&content_type)
            .await
            .expect("re-upsert type");

        let columns: i64 =
            sqlx::query_scalar("select count(*) from list_columns_def where id = $1")
                .bind(column.id)
                .fetch_one(test.db.test_pool())
                .await
                .expect("count columns");
        let types: i64 = sqlx::query_scalar("select count(*) from content_types where id = $1")
            .bind(content_type.id)
            .fetch_one(test.db.test_pool())
            .await
            .expect("count types");
        assert_eq!(columns, 1);
        assert_eq!(types, 1);
        assert_eq!(
            test.db
                .column(column.id)
                .await
                .expect("read column")
                .expect("column exists")
                .record
                .name,
            "Vendor"
        );
        assert_eq!(
            test.db
                .content_type(content_type.id)
                .await
                .expect("read type")
                .expect("type exists")
                .record
                .name,
            "Revised purchase order"
        );
    }

    #[tokio::test]
    async fn schema_change_keeps_out_of_step_tip_null_until_reconcile() {
        let test = TestDb::create().await;
        let actor = UserId(Uuid::new_v4());
        sqlx::query(
            "insert into users (id, email, name, password_hash, is_admin) \
             values ($1, 'admin@example.test', 'Admin', 'unused', true)",
        )
        .bind(actor.0)
        .execute(test.db.test_pool())
        .await
        .expect("insert administrator");
        test.db
            .set_schema_synced_tip_after_reconcile("before-out-of-step")
            .await
            .expect("write schema tip");
        test.db
            .mark_schema_out_of_step()
            .await
            .expect("mark schema out of step");
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");

        test.db
            .apply_schema_change(
                std::slice::from_ref(&column),
                &[],
                actor,
                &Level::Org,
                NewEvent {
                    kind: "column.created",
                    actor: Some(actor),
                    subject: None,
                    document: None,
                    node: None,
                    detail: serde_json::json!({ "id": column.id }),
                },
                "schema-change-tip",
            )
            .await
            .expect("apply schema change");

        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            None
        );
        test.db
            .set_schema_synced_tip_after_schema_change("taken-back-tip")
            .await
            .expect("record taken-back schema tip");
        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            None
        );
        test.db
            .set_schema_synced_tip_after_reconcile("reconciled-tip")
            .await
            .expect("record reconciled schema tip");
        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            Some("reconciled-tip".into())
        );
    }

    #[tokio::test]
    async fn schema_change_is_atomic() {
        let test = TestDb::create().await;
        let actor = UserId(Uuid::new_v4());
        sqlx::query(
            "insert into users (id, email, name, password_hash, is_admin) \
             values ($1, 'admin@example.test', 'Admin', 'unused', true)",
        )
        .bind(actor.0)
        .execute(test.db.test_pool())
        .await
        .expect("insert administrator");
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");
        let mut broken_type = content_type(Uuid::new_v4(), column.id);
        broken_type.parent = Some(Uuid::new_v4());

        let result = test
            .db
            .apply_schema_change(
                std::slice::from_ref(&column),
                std::slice::from_ref(&broken_type),
                actor,
                &Level::Org,
                NewEvent {
                    kind: "content_type.created",
                    actor: Some(actor),
                    subject: None,
                    document: None,
                    node: None,
                    detail: serde_json::json!({ "id": broken_type.id }),
                },
                "schema-tip",
            )
            .await;

        assert!(matches!(result, Err(AccessError::Db(_))));
        assert_eq!(test.db.column(column.id).await.expect("read column"), None);
        assert_eq!(
            test.db.schema_synced_tip().await.expect("read schema tip"),
            None
        );
        let events: i64 =
            sqlx::query_scalar("select count(*) from events where kind = 'content_type.created'")
                .fetch_one(test.db.test_pool())
                .await
                .expect("count events");
        assert_eq!(events, 0);
    }

    #[tokio::test]
    async fn schema_mirror_marks_every_affected_list_pending_in_the_same_transaction() {
        let test = TestDb::create().await;
        let actor = UserId(Uuid::new_v4());
        sqlx::query(
            "insert into users (id, email, name, password_hash, is_admin) \
             values ($1, 'admin@example.test', 'Admin', 'unused', true)",
        )
        .bind(actor.0)
        .execute(test.db.test_pool())
        .await
        .expect("insert administrator");
        let site = Uuid::new_v4();
        insert_site(&test, site, "Team").await;
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");
        let mut record = content_type(Uuid::new_v4(), column.id);
        test.db.upsert_column(&column).await.expect("upsert column");
        test.db.upsert_type(&record).await.expect("upsert type");
        let lists = [Uuid::new_v4(), Uuid::new_v4()];
        for (number, list) in lists.into_iter().enumerate() {
            insert_list_node(&test, list, site, &format!("List {number}")).await;
            test.db
                .insert_list(&ListRecord {
                    schema: 1,
                    id: list,
                    site,
                    content_type: record.id,
                    database: "main".into(),
                    description: String::new(),
                    created: stamp(),
                    views: Vec::new(),
                    default_view: None,
                    views_version: 0,
                })
                .await
                .expect("insert list");
        }
        sqlx::query(
            "update lists set structure_pending = false, structure_generation = 7 \
             where id = any($1)",
        )
        .bind(lists)
        .execute(test.db.test_pool())
        .await
        .expect("settle lists");
        record.version = 2;

        test.db
            .apply_schema_change(
                &[],
                std::slice::from_ref(&record),
                actor,
                &Level::Org,
                NewEvent {
                    kind: "content_type.changed",
                    actor: Some(actor),
                    subject: None,
                    document: None,
                    node: None,
                    detail: serde_json::json!({ "id": record.id, "version": 2 }),
                },
                "changed-tip",
            )
            .await
            .expect("mirror type change only");

        let pending: Vec<(Uuid, bool, i64)> = sqlx::query_as(
            "select id, structure_pending, structure_generation from lists \
             where id = any($1) order by id",
        )
        .bind(lists)
        .fetch_all(test.db.test_pool())
        .await
        .expect("read affected lists");
        assert_eq!(pending.len(), 2);
        assert!(
            pending
                .iter()
                .all(|(_, pending, generation)| *pending && *generation == 8)
        );
    }

    #[tokio::test]
    async fn schema_change_rejudges_the_actor() {
        let test = TestDb::create().await;
        let actor = UserId(Uuid::new_v4());
        sqlx::query(
            "insert into users (id, email, name, password_hash, is_admin) \
             values ($1, 'member@example.test', 'Member', 'unused', false)",
        )
        .bind(actor.0)
        .execute(test.db.test_pool())
        .await
        .expect("insert member");
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");

        let result = test
            .db
            .apply_schema_change(
                std::slice::from_ref(&column),
                &[],
                actor,
                &Level::Org,
                NewEvent {
                    kind: "column.created",
                    actor: Some(actor),
                    subject: None,
                    document: None,
                    node: None,
                    detail: serde_json::json!({ "id": column.id }),
                },
                "schema-tip",
            )
            .await;

        assert_eq!(result, Err(AccessError::Forbidden));
        assert_eq!(test.db.column(column.id).await.expect("read column"), None);
    }

    #[tokio::test]
    async fn site_sees_org_and_own_columns_only() {
        let test = TestDb::create().await;
        let site_a = Uuid::new_v4();
        let site_b = Uuid::new_v4();
        insert_site(&test, site_a, "Alpha").await;
        insert_site(&test, site_b, "Beta").await;
        let org = column(Uuid::new_v4(), Level::Org, "Supplier");
        let own = column(Uuid::new_v4(), Level::Site(site_a), "Cost centre");
        let other = column(Uuid::new_v4(), Level::Site(site_b), "Region");
        for record in [&org, &own, &other] {
            test.db.upsert_column(record).await.expect("upsert column");
        }

        let visible = test.db.columns(Some(site_a)).await.expect("list columns");
        let ids: Vec<Uuid> = visible.into_iter().map(|row| row.record.id).collect();
        assert_eq!(ids, vec![own.id, org.id]);

        let organisation = test.db.columns(None).await.expect("list org columns");
        assert_eq!(organisation.len(), 1);
        assert_eq!(organisation[0].record.id, org.id);
    }

    #[tokio::test]
    async fn site_types_are_not_seen_by_other_sites() {
        let test = TestDb::create().await;
        let site_a = Uuid::new_v4();
        let site_b = Uuid::new_v4();
        insert_site(&test, site_a, "Alpha").await;
        insert_site(&test, site_b, "Beta").await;
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");
        test.db.upsert_column(&column).await.expect("upsert column");
        let mut organisation = content_type(Uuid::new_v4(), column.id);
        organisation.name = "Organisation record".into();
        let mut own = content_type(Uuid::new_v4(), column.id);
        own.level = Level::Site(site_a);
        own.name = "Alpha record".into();
        let mut other = content_type(Uuid::new_v4(), column.id);
        other.level = Level::Site(site_b);
        other.name = "Beta record".into();
        for record in [&organisation, &own, &other] {
            test.db.upsert_type(record).await.expect("upsert type");
        }

        let visible = test.db.types(Some(site_a)).await.expect("list site types");
        let ids = visible
            .into_iter()
            .map(|row| row.record.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![own.id, organisation.id]);

        let organisation_only = test.db.types(None).await.expect("list org types");
        assert_eq!(organisation_only.len(), 1);
        assert_eq!(organisation_only[0].record.id, organisation.id);
    }

    #[tokio::test]
    async fn table_numbers_never_repeat() {
        let test = TestDb::create().await;
        let site = Uuid::new_v4();
        insert_site(&test, site, "Alpha").await;
        let column = column(Uuid::new_v4(), Level::Org, "Supplier");
        let content_type = content_type(Uuid::new_v4(), column.id);
        test.db.upsert_column(&column).await.expect("upsert column");
        test.db
            .upsert_type(&content_type)
            .await
            .expect("upsert type");

        let mut rows = Vec::new();
        for name in ["Orders one", "Orders two"] {
            let id = Uuid::new_v4();
            insert_list_node(&test, id, site, name).await;
            rows.push(
                test.db
                    .insert_list(&ListRecord {
                        schema: 1,
                        id,
                        site,
                        content_type: content_type.id,
                        database: "main".into(),
                        description: String::new(),
                        created: stamp(),
                        views: Vec::new(),
                        default_view: None,
                        views_version: 0,
                    })
                    .await
                    .expect("insert list"),
            );
        }
        assert_ne!(rows[0].table_no, rows[1].table_no);
        assert_eq!(
            test.db.list(rows[1].id).await.expect("read list"),
            Some(rows[1].clone())
        );
        let mut of_type = test
            .db
            .lists_of_type(content_type.id)
            .await
            .expect("lists of type");
        of_type.sort_unstable();
        let mut expected = vec![rows[0].id, rows[1].id];
        expected.sort_unstable();
        assert_eq!(of_type, expected);

        let highest = rows
            .iter()
            .max_by_key(|row| row.table_no)
            .expect("a highest table number");
        sqlx::query("delete from lists where id = $1")
            .bind(highest.id)
            .execute(test.db.test_pool())
            .await
            .expect("delete list metadata");
        let third = Uuid::new_v4();
        insert_list_node(&test, third, site, "Orders three").await;
        let third = test
            .db
            .insert_list(&ListRecord {
                schema: 1,
                id: third,
                site,
                content_type: content_type.id,
                database: "main".into(),
                description: String::new(),
                created: stamp(),
                views: Vec::new(),
                default_view: None,
                views_version: 0,
            })
            .await
            .expect("insert third list");
        assert!(third.table_no > highest.table_no);
    }

    #[tokio::test]
    async fn node_kind_list_is_accepted() {
        let test = TestDb::create().await;
        let site = Uuid::new_v4();
        let list = Uuid::new_v4();
        insert_site(&test, site, "Alpha").await;
        insert_list_node(&test, list, site, "Orders").await;

        let stored: String = sqlx::query("select kind from nodes where id = $1")
            .bind(list)
            .fetch_one(test.db.test_pool())
            .await
            .expect("read list node")
            .get("kind");
        assert_eq!(stored, "list");
        let node = test
            .db
            .node(NodeId(list))
            .await
            .expect("read node")
            .expect("list node exists");
        assert_eq!(node.kind, NodeKind::List);
    }
}
