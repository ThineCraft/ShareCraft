//! The change list DriveCraft sync reads (design 5.3). Triggers in the database write a row to
//! `node_changes` for every change to an item of a document library, numbered from one
//! sequence; the functions here read them and sweep the old ones.
//!
//! Only the newest row per node (and library) matters to a reader, so the sweeper drops rows a
//! newer row supersedes at any time. Rows for deleted items, and for items that are purged, are
//! kept [`CHANGE_KEEP_DAYS`] days; when the sweeper drops one it raises the library's floor to
//! that row's number, and a bookmark below the floor can no longer be answered.

use collab_core::ids::NodeId;
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::{Db, DbError};

/// How many days the rows for deleted and purged items are kept.
pub const CHANGE_KEEP_DAYS: i64 = 30;

/// What happened to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    /// The item was made.
    Created,
    /// The item got another name.
    Renamed,
    /// The item got another parent, in this library or from another one.
    Moved,
    /// The item went to the recycle bin.
    Deleted,
    /// The item came back from the recycle bin.
    Restored,
    /// A file got a new current revision.
    Revised,
    /// The item's own access changed (it is the scope node of the change).
    Access,
}

impl ChangeKind {
    /// The text `node_changes.what` stores.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Created => "created",
            ChangeKind::Renamed => "renamed",
            ChangeKind::Moved => "moved",
            ChangeKind::Deleted => "deleted",
            ChangeKind::Restored => "restored",
            ChangeKind::Revised => "revised",
            ChangeKind::Access => "access",
        }
    }

    /// The kind stored as `text`, if it is one.
    #[must_use]
    pub fn parse(text: &str) -> Option<ChangeKind> {
        match text {
            "created" => Some(ChangeKind::Created),
            "renamed" => Some(ChangeKind::Renamed),
            "moved" => Some(ChangeKind::Moved),
            "deleted" => Some(ChangeKind::Deleted),
            "restored" => Some(ChangeKind::Restored),
            "revised" => Some(ChangeKind::Revised),
            "access" => Some(ChangeKind::Access),
            _ => None,
        }
    }
}

/// One row of the change list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRow {
    /// The change number, from one sequence for the whole server.
    pub seq: i64,
    /// The library the change is in.
    pub library: NodeId,
    /// The item it happened to.
    pub node: NodeId,
    /// What happened.
    pub what: ChangeKind,
    /// When.
    pub at: OffsetDateTime,
}

impl Db {
    /// The highest change number of `library`, or its floor if the sweeper has dropped every
    /// row above it; 0 for a library nothing was ever recorded for.
    pub async fn latest_change(&self, library: NodeId) -> Result<i64, DbError> {
        let latest: i64 = sqlx::query_scalar(
            "select greatest( \
                 coalesce((select max(seq) from node_changes where library_id = $1), 0), \
                 coalesce((select floor from change_floors where library_id = $1), 0))",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?;
        Ok(latest)
    }

    /// The changes of `library` after change number `after`: the newest row of each node, with
    /// the lowest numbers first, at most `limit` of them.
    pub async fn changes_after(
        &self,
        library: NodeId,
        after: i64,
        limit: u32,
    ) -> Result<Vec<ChangeRow>, DbError> {
        let rows = sqlx::query(
            "select c.seq, c.library_id, c.node_id, c.what, c.at from node_changes c \
             where c.library_id = $1 and c.seq > $2 \
               and not exists (select 1 from node_changes n \
                               where n.node_id = c.node_id and n.library_id = c.library_id \
                                 and n.seq > c.seq) \
             order by c.seq limit $3",
        )
        .bind(library.0)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let what: String = row.try_get("what")?;
                let what = ChangeKind::parse(&what)
                    .ok_or_else(|| DbError::new(format!("unknown change kind {what}")))?;
                Ok(ChangeRow {
                    seq: row.try_get("seq")?,
                    library: NodeId(row.try_get("library_id")?),
                    node: NodeId(row.try_get("node_id")?),
                    what,
                    at: row.try_get("at")?,
                })
            })
            .collect()
    }

    /// The library's floor: the highest change number the sweeper dropped that a bookmark could
    /// still need. A bookmark below it must start again. 0 if nothing was dropped.
    pub async fn change_floor(&self, library: NodeId) -> Result<i64, DbError> {
        let floor: Option<i64> =
            sqlx::query_scalar("select floor from change_floors where library_id = $1")
                .bind(library.0)
                .fetch_optional(self.pool())
                .await?;
        Ok(floor.unwrap_or(0))
    }

    /// Drops the rows no reader needs at `now`, and answers how many it dropped: first those a
    /// newer row of the same node and library supersedes; then the rows for deleted items, and
    /// for items that are purged, that are more than [`CHANGE_KEEP_DAYS`] days old, raising
    /// each library's floor to the highest number dropped that way.
    pub async fn sweep_changes(&self, now: OffsetDateTime) -> Result<u64, DbError> {
        let mut tx = self.pool().begin().await?;
        let superseded = sqlx::query(
            "delete from node_changes c where exists ( \
                 select 1 from node_changes n \
                 where n.node_id = c.node_id and n.library_id = c.library_id and n.seq > c.seq)",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let aged: i64 = sqlx::query_scalar(
            "with gone as ( \
                 delete from node_changes c \
                 where c.at < $1 \
                   and (c.what = 'deleted' \
                        or exists (select 1 from nodes n \
                                   where n.id = c.node_id and n.purged_at is not null)) \
                 returning c.library_id, c.seq), \
             raised as ( \
                 insert into change_floors (library_id, floor) \
                 select library_id, max(seq) from gone group by library_id \
                 on conflict (library_id) do update \
                     set floor = greatest(change_floors.floor, excluded.floor) \
                 returning 1) \
             select count(*) from gone",
        )
        .bind(now - Duration::days(CHANGE_KEEP_DAYS))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(superseded + u64::try_from(aged).unwrap_or(0))
    }
}
