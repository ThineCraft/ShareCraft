//! The text a lookup column shows, kept in step with the item it looks up (D220).
//!
//! A lookup value is stored as the target item's id and, beside it, the text shown for that item
//! when the value was saved. When the target's shown column changes, a row in `shown_text_jobs`
//! says so, and a worker rewrites the shown text of every referencing row in batches. Git is never
//! rewritten: the items there keep the text they were saved with.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::list_tables::{safe_column, safe_table};
use crate::{Db, DbError, item_table};

const LOCK_TIMEOUT: &str = "set local lock_timeout = '2s'";

/// How far a shown column is followed through its replacements.
const REPLACEMENT_HOPS: usize = 16;

/// One queued refresh of the shown text that points at a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShownJob {
    /// The job's identifier; jobs run oldest first.
    pub id: i64,
    /// The list whose items are looked up.
    pub target_list: Uuid,
    /// The one item that changed, or every item when absent.
    pub target_item: Option<Uuid>,
}

/// One lookup column that points at a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupUse {
    /// The list that holds the lookup column.
    pub list: Uuid,
    /// The generated table that holds it (the item table, or a repeating group's table).
    pub table: String,
    /// The generated name of the lookup column's id column, `c_<n>`.
    pub column: String,
    /// The target column the lookup shows, as the lookup names it (it may since have been
    /// replaced).
    pub shown: Uuid,
}

/// The generated columns that hold the text a lookup shows, in the target list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownSource {
    /// The target's item table.
    pub table: String,
    /// The column read as text: a column's value, or the `_shown` text beside a person or lookup.
    pub text: String,
}

impl Db {
    /// Queues a refresh of the shown text pointing at `target_list` (at one item, or at all of
    /// them), when some lookup column points at that list. Returns whether one was queued.
    pub async fn queue_shown_job(
        &self,
        target_list: Uuid,
        target_item: Option<Uuid>,
    ) -> Result<bool, DbError> {
        let queued = sqlx::query(
            "insert into shown_text_jobs (target_list, target_item) \
             select $1, $2 where exists ( \
                 select 1 from list_columns_def \
                 where kind->>'kind' = 'lookup' and kind->>'list' = $1::text)",
        )
        .bind(target_list)
        .bind(target_item)
        .execute(self.pool())
        .await?;
        Ok(queued.rows_affected() > 0)
    }

    /// Queues a whole-list refresh for each list that lookup columns of `list` point at, unless
    /// one waits already: after a rebuild of `list` from Git, whose items hold the text they were
    /// saved with. Returns how many were queued.
    pub async fn queue_shown_jobs_for_lookups_in(&self, list: Uuid) -> Result<u64, DbError> {
        let queued = sqlx::query(
            "insert into shown_text_jobs (target_list) \
             select targets.target from ( \
                 select distinct (def.kind->>'list')::uuid as target \
                 from list_column_map map \
                 join list_columns_def def on def.id = map.column_id \
                 where map.list_id = $1 and def.kind->>'kind' = 'lookup') targets \
             where not exists ( \
                 select 1 from shown_text_jobs job \
                 where job.target_list = targets.target and job.target_item is null)",
        )
        .bind(list)
        .execute(self.pool())
        .await?;
        Ok(queued.rows_affected())
    }

    /// The target columns that lookups pointing at `target_list` show, as the lookups name them.
    pub async fn lookup_shown_ids(&self, target_list: Uuid) -> Result<Vec<Uuid>, DbError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "select distinct kind->>'shown' from list_columns_def \
             where kind->>'kind' = 'lookup' and kind->>'list' = $1::text",
        )
        .bind(target_list)
        .fetch_all(self.pool())
        .await?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    /// The oldest queued job, if any. It stays queued until [`Db::finish_shown_job`].
    pub async fn next_shown_job(&self) -> Result<Option<ShownJob>, DbError> {
        let row: Option<(i64, Uuid, Option<Uuid>)> = sqlx::query_as(
            "select id, target_list, target_item from shown_text_jobs order by id limit 1",
        )
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(|(id, target_list, target_item)| ShownJob {
            id,
            target_list,
            target_item,
        }))
    }

    /// Removes a finished job. Jobs queued meanwhile for the same target stay.
    pub async fn finish_shown_job(&self, id: i64) -> Result<(), DbError> {
        sqlx::query("delete from shown_text_jobs where id = $1")
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// How many jobs wait.
    pub async fn shown_jobs_waiting(&self) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar("select count(*) from shown_text_jobs")
            .fetch_one(self.pool())
            .await?)
    }

    /// Every lookup column, in any list, that points at `target_list`.
    pub async fn lookup_uses(&self, target_list: Uuid) -> Result<Vec<LookupUse>, DbError> {
        let rows: Vec<(Uuid, i32, String, Option<String>, String)> = sqlx::query_as(
            "select map.list_id, lists.table_no, map.physical, groups.physical, \
                    def.kind->>'shown' \
             from list_column_map map \
             join list_columns_def def on def.id = map.column_id \
             join lists on lists.id = map.list_id \
             left join list_group_map groups \
                 on groups.list_id = map.list_id and groups.group_id = map.group_id \
             where def.kind->>'kind' = 'lookup' and def.kind->>'list' = $1::text \
                 and (map.group_id is null or groups.physical is not null) \
             order by map.list_id, map.column_id",
        )
        .bind(target_list)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(list, table_no, column, group_table, shown)| {
                Some(LookupUse {
                    list,
                    table: group_table.unwrap_or_else(|| item_table(table_no)),
                    column,
                    shown: Uuid::parse_str(&shown).ok()?,
                })
            })
            .collect())
    }

    /// Where the text of `shown` is kept in `target_list` now. A column that was replaced (its
    /// migration switched, or the gallery replaced it) is followed to its replacement. `None` when
    /// the list has no such item-level column.
    pub async fn shown_source(
        &self,
        target_list: Uuid,
        shown: Uuid,
    ) -> Result<Option<ShownSource>, DbError> {
        let table_no: Option<i32> = sqlx::query_scalar("select table_no from lists where id = $1")
            .bind(target_list)
            .fetch_optional(self.pool())
            .await?;
        let Some(table_no) = table_no else {
            return Ok(None);
        };
        let mut column = shown;
        for _ in 0..REPLACEMENT_HOPS {
            let mapped: Option<(String, String, Option<Uuid>)> = sqlx::query_as(
                "select physical, pg_type, group_id from list_column_map \
                 where list_id = $1 and column_id = $2",
            )
            .bind(target_list)
            .bind(column)
            .fetch_optional(self.pool())
            .await?;
            if let Some((physical, pg_type, group)) = mapped {
                if group.is_some() || !safe_column(&physical) {
                    return Ok(None);
                }
                let paired = matches!(pg_type.as_str(), "uuid" | "uuid[]");
                return Ok(Some(ShownSource {
                    table: item_table(table_no),
                    text: if paired {
                        format!("{physical}_shown")
                    } else {
                        physical
                    },
                }));
            }
            let next: Option<Uuid> = sqlx::query_scalar(
                "select coalesce( \
                     (select new_id from list_migrations \
                      where list_id = $1 and old_id = $2 and kind = 'column' \
                      order by created_at desc limit 1), \
                     (select replaced_by from list_columns_def where id = $2))",
            )
            .bind(target_list)
            .bind(column)
            .fetch_one(self.pool())
            .await?;
            match next {
                Some(next) if next != column => column = next,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Rewrites the shown text of up to `limit` rows of one lookup column that differ from the
    /// target's text now, in one transaction, and returns how many it rewrote. A row is no longer
    /// found once it is rewritten, so calling again until it returns 0 does the whole column.
    ///
    /// `item` limits the refresh to the rows that look up that one item. A row whose target is
    /// missing keeps its text. The rows' versions are not touched: the text is derived.
    pub async fn refresh_shown_batch(
        &self,
        using: &LookupUse,
        source: &ShownSource,
        item: Option<Uuid>,
        limit: i64,
    ) -> Result<u64, DbError> {
        let (looking, looked) = (&using.table, &source.table);
        let (column, text) = (&using.column, &source.text);
        if !safe_table(looking) || !safe_table(looked) || !safe_column(column) || !safe_column(text)
        {
            return Err(DbError::new("unsafe generated lookup column"));
        }
        let mut tx = self.pool().begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "with batch as ( \
                 select l.id, t.id as target, t.text from {looking} l \
                 join (select id, {text}::text as text from {looked} \
                       where $2::uuid is null or id = $2) t on t.id = l.{column} \
                 where l.{column}_shown is distinct from t.text \
                 order by l.id limit $1) \
             update {looking} set {column}_shown = batch.text \
             from batch where {looking}.id = batch.id \
                 and {looking}.{column} = batch.target \
                 and {looking}.{column}_shown is distinct from batch.text"
        )))
        .bind(limit)
        .bind(item)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(changed)
    }
}

/// Queues a whole-list refresh of the lookups that show a column of `list` when that column is
/// the one `old` was replaced for: called in the switch's own transaction, so a switch and its
/// refresh are never separated by a crash.
pub(crate) async fn queue_after_switch(
    conn: &mut PgConnection,
    list: Uuid,
    old: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "with recursive earlier(id) as ( \
             select $2::uuid \
             union \
             select migration.old_id from list_migrations migration \
             join earlier on migration.new_id = earlier.id \
             where migration.list_id = $1 and migration.kind = 'column') \
         insert into shown_text_jobs (target_list) \
         select $1 where exists ( \
             select 1 from list_columns_def def \
             where def.kind->>'kind' = 'lookup' and def.kind->>'list' = $1::text \
                 and (def.kind->>'shown')::uuid in (select id from earlier))",
    )
    .bind(list)
    .bind(old)
    .execute(conn)
    .await?;
    Ok(())
}
