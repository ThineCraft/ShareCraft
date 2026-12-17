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
    /// The change number, from one sequence for the whole server. It orders the changes of one
    /// node (and is a folder's version); it does not order changes of different nodes as
    /// readers see them: that is `xid`.
    pub seq: i64,
    /// The transaction that wrote the row, as the number readers' bookmarks are in.
    pub xid: i64,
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
    /// The current horizon: the oldest transaction still open (or the next to start). Every
    /// change of a transaction below it is recorded and visible, so it is the bookmark a full
    /// listing of a library starts from: list, then read changes from it. The horizon is the
    /// same for every library; `library` is kept for the call's meaning.
    pub async fn latest_change(&self, _library: NodeId) -> Result<i64, DbError> {
        let horizon: i64 =
            sqlx::query_scalar("select pg_snapshot_xmin(pg_current_snapshot())::text::bigint")
                .fetch_one(self.pool())
                .await?;
        Ok(horizon)
    }

    /// The changes of `library` since the bookmark `after` (a horizon: see [`Db::latest_change`]),
    /// and the bookmark to read from next. The newest row of each node among the transactions
    /// from `after` up to the horizon of this call, lowest transaction first, then by change
    /// number; a transaction still open at the call is not read, so nothing is passed over.
    ///
    /// `limit` pages by transaction: once `limit` rows are read, the rest of the last row's
    /// transaction is added to the page (so a page may be longer than `limit`) and the bookmark
    /// is that transaction plus one. A page of `limit` rows or more may therefore have more
    /// after it: read again from the returned bookmark. A shorter page reached the horizon, and
    /// the bookmark is the horizon.
    pub async fn changes_after(
        &self,
        library: NodeId,
        after: i64,
        limit: u32,
    ) -> Result<(Vec<ChangeRow>, i64), DbError> {
        // One snapshot for the horizon and the rows, so no row below the horizon is missed.
        let mut tx = self.pool().begin().await?;
        sqlx::query("set transaction isolation level repeatable read")
            .execute(&mut *tx)
            .await?;
        let horizon: i64 =
            sqlx::query_scalar("select pg_snapshot_xmin(pg_current_snapshot())::text::bigint")
                .fetch_one(&mut *tx)
                .await?;
        // A page holds at least one row, or a `limit` of 0 would skip everything.
        let limit = limit.max(1);
        let mut rows = read_changes(&mut tx, library, after, horizon, 0, i64::from(limit)).await?;
        let mut bookmark = horizon;
        if rows.len() >= usize::try_from(limit).unwrap_or(usize::MAX) {
            if let Some(last) = rows.last().map(|row| (row.xid, row.seq)) {
                let rest =
                    read_changes(&mut tx, library, last.0, last.0 + 1, last.1, i64::MAX).await?;
                rows.extend(rest);
                bookmark = last.0 + 1;
            }
        }
        tx.commit().await?;
        Ok((rows, bookmark))
    }
}

/// The newest rows of each node of `library` with a transaction in `from..to` (and, for the
/// rest of a transaction, a change number above `after_seq`), by transaction and change number.
async fn read_changes(
    tx: &mut sqlx::PgConnection,
    library: NodeId,
    from: i64,
    to: i64,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<ChangeRow>, DbError> {
    let rows = sqlx::query(
        "select c.seq, c.xid::text::bigint as xid, c.library_id, c.node_id, c.what, c.at \
         from node_changes c \
         where c.library_id = $1 \
           and c.xid >= $2::bigint::text::xid8 and c.xid < $3::bigint::text::xid8 \
           and c.seq > $4 \
           and not exists (select 1 from node_changes n \
                           where n.node_id = c.node_id and n.library_id = c.library_id \
                             and (n.xid > c.xid or (n.xid = c.xid and n.seq > c.seq))) \
         order by c.xid, c.seq limit $5",
    )
    .bind(library.0)
    .bind(from)
    .bind(to)
    .bind(after_seq)
    .bind(limit)
    .fetch_all(tx)
    .await?;
    {
        rows.iter()
            .map(|row| {
                let what: String = row.try_get("what")?;
                let what = ChangeKind::parse(&what)
                    .ok_or_else(|| DbError::new(format!("unknown change kind {what}")))?;
                Ok(ChangeRow {
                    seq: row.try_get("seq")?,
                    xid: row.try_get("xid")?,
                    library: NodeId(row.try_get("library_id")?),
                    node: NodeId(row.try_get("node_id")?),
                    what,
                    at: row.try_get("at")?,
                })
            })
            .collect()
    }
}

impl Db {
    /// The library's floor: the lowest bookmark (horizon) that can still be answered. A bookmark
    /// below it must start again. 0 if the sweeper never dropped a row a bookmark could need.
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
    /// each library's floor to one past the highest transaction of a row dropped that way.
    pub async fn sweep_changes(&self, now: OffsetDateTime) -> Result<u64, DbError> {
        let mut tx = self.pool().begin().await?;
        let superseded = sqlx::query(
            "delete from node_changes c where exists ( \
                 select 1 from node_changes n \
                 where n.node_id = c.node_id and n.library_id = c.library_id \
                   and (n.xid > c.xid or (n.xid = c.xid and n.seq > c.seq)))",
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
                 returning c.library_id, c.xid::text::bigint as xid), \
             raised as ( \
                 insert into change_floors (library_id, floor) \
                 select library_id, max(xid) + 1 from gone group by library_id \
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
