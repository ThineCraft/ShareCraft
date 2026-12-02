//! Records of file-share write-back (D153 to D169). Owned by the file-share track (Plan 1).

use collab_core::ids::NodeId;

use crate::{Db, DbError};

/// The longest reason kept for a library left read-only, in characters.
const MAX_REASON_CHARS: usize = 300;

/// Whether a share library is waiting to become read and write, and why one that wanted it is
/// read-only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModeState {
    pub settling: bool,
    pub reason: Option<String>,
}

impl Db {
    /// Marks `library` as connected and wanting read and write (D154): it stays read-only until
    /// its first listing has run the checks.
    ///
    /// # Errors
    /// A database failure.
    pub async fn ask_read_write(&self, library: NodeId) -> Result<(), DbError> {
        sqlx::query(
            "update library_sources set mode_settling = true, mode_reason = null \
             where library_id = $1",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Ends the wait of a settling `library`: `reason` is why it stays read-only (`None` when it
    /// becomes read and write, which the caller then switches). Answers whether it was
    /// settling, so only one caller settles it.
    ///
    /// # Errors
    /// A database failure.
    pub async fn settle_mode(
        &self,
        library: NodeId,
        reason: Option<&str>,
    ) -> Result<bool, DbError> {
        let reason = reason.map(|r| r.chars().take(MAX_REASON_CHARS).collect::<String>());
        let settled: Option<bool> = sqlx::query_scalar(
            "update library_sources set mode_settling = false, mode_reason = $2 \
             where library_id = $1 and mode_settling returning true",
        )
        .bind(library.0)
        .bind(reason)
        .fetch_optional(self.pool())
        .await?;
        Ok(settled.unwrap_or(false))
    }

    /// Makes the settling share library `library` read and write once its checks passed, in one
    /// transaction (F5): its items take their paths on the share as their names there, the mode
    /// becomes read and write (the generation moves on when it changes), and the wait ends.
    /// `None` when it was not settling (someone else settled it; nothing changes); otherwise
    /// whether the mode changed. On a failure nothing changes and it is still settling.
    ///
    /// # Errors
    /// A database failure.
    pub async fn settle_read_write(&self, library: NodeId) -> Result<Option<bool>, DbError> {
        let mut tx = self.pool().begin().await?;
        let row: Option<(bool, String)> = sqlx::query_as(
            "select mode_settling, mode from library_sources where library_id = $1 for update",
        )
        .bind(library.0)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((true, mode)) = row else {
            return Ok(None);
        };
        sqlx::query(
            "update source_items set remote_id = repository_path \
             where library_id = $1 and remote_id is null",
        )
        .bind(library.0)
        .execute(&mut *tx)
        .await?;
        let changed = mode != "read_write";
        sqlx::query(
            "update library_sources set mode_settling = false, mode_reason = null, \
                 mode = 'read_write', \
                 generation = generation + case when mode = 'read_write' then 0 else 1 end \
             where library_id = $1",
        )
        .bind(library.0)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(changed))
    }

    /// Stores why `library` is read-only (`None`: forgets it), as after a refused switch or a
    /// switch made by hand.
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_mode_reason(
        &self,
        library: NodeId,
        reason: Option<&str>,
    ) -> Result<(), DbError> {
        let reason = reason.map(|r| r.chars().take(MAX_REASON_CHARS).collect::<String>());
        sqlx::query("update library_sources set mode_reason = $2 where library_id = $1")
            .bind(library.0)
            .bind(reason)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Whether `library` is settling, and why it is read-only.
    ///
    /// # Errors
    /// A database failure.
    pub async fn mode_state(&self, library: NodeId) -> Result<ModeState, DbError> {
        let row: Option<(bool, Option<String>)> = sqlx::query_as(
            "select mode_settling, mode_reason from library_sources where library_id = $1",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        Ok(row
            .map(|(settling, reason)| ModeState { settling, reason })
            .unwrap_or_default())
    }

    /// Names every item of the share library `library` that has no name on the share yet by its
    /// path, as a library becoming read and write has them: the share and ShareCraft agree
    /// then, and nothing waits in its queue.
    ///
    /// # Errors
    /// A database failure.
    pub async fn adopt_share_paths(&self, library: NodeId) -> Result<u64, DbError> {
        let done = sqlx::query(
            "update source_items set remote_id = repository_path \
             where library_id = $1 and remote_id is null",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected())
    }

    /// After the folder `folder` of the share library `library` came back from the holding
    /// folder to `path` with everything in it: each live item below it that has no name on the
    /// share and nothing of its own queued (a file whose bytes ShareCraft never held, O6) takes
    /// its path there. Answers how many did.
    ///
    /// # Errors
    /// A database failure.
    pub async fn adopt_share_paths_below(
        &self,
        library: NodeId,
        folder: NodeId,
        path: &str,
    ) -> Result<u64, DbError> {
        let done = sqlx::query(
            "with recursive below(id, rel) as ( \
                 select n.id, n.name from nodes n \
                  where n.parent_id = $2 and n.deleted_at is null \
                 union all \
                 select n.id, below.rel || '/' || n.name from nodes n \
                   join below on n.parent_id = below.id \
                  where n.deleted_at is null) \
             update source_items i set remote_id = $3 || '/' || below.rel \
               from below \
              where i.node_id = below.id and i.library_id = $1 and i.remote_id is null \
                and not exists (select 1 from source_ops o where o.node_id = i.node_id) \
                and not exists (select 1 from source_writes w where w.node_id = i.node_id)",
        )
        .bind(library.0)
        .bind(folder.0)
        .bind(path)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected())
    }

    /// Forgets the names on the share of every item of the share library `library`, as a library
    /// becoming read-only has them: its listings find outside renames by content again.
    ///
    /// # Errors
    /// A database failure.
    pub async fn forget_share_paths(&self, library: NodeId) -> Result<u64, DbError> {
        let done = sqlx::query(
            "update source_items set remote_id = null \
             where library_id = $1 and remote_id is not null",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected())
    }

    /// After a folder of the share library `library` moved on the share from `from` to `to`:
    /// every item below it takes its new path on the share.
    ///
    /// # Errors
    /// A database failure.
    pub async fn rebase_share_paths(
        &self,
        library: NodeId,
        from: &str,
        to: &str,
    ) -> Result<u64, DbError> {
        let done = sqlx::query(
            "update source_items \
                set remote_id = $3 || substr(remote_id, char_length($2) + 1) \
              where library_id = $1 and left(remote_id, char_length($2) + 1) = $2 || '/'",
        )
        .bind(library.0)
        .bind(from)
        .bind(to)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected())
    }

    /// Records the covered version `v` of a file and where on the share it is kept (D158), in
    /// one transaction, and answers its revision: the holding folder's sweep spares it only once
    /// both are recorded (F4).
    ///
    /// # Errors
    /// A database failure; nothing is recorded then.
    pub async fn record_held_version(
        &self,
        v: &crate::NewVersion<'_>,
        held_path: &str,
    ) -> Result<String, DbError> {
        let mut tx = self.pool().begin().await?;
        let revision = crate::sharepoint_queue::insert_version(&mut tx, v).await?;
        sqlx::query("update source_versions set held_path = $2 where revision = $1")
            .bind(&revision)
            .bind(held_path)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(revision)
    }

    /// Records that the structure change at `seq` moved the item `node` of the share library
    /// `library` from `from` to `to` on the share, in one transaction (F3): the item takes its
    /// new path, every item below it follows, and the entry leaves the queue. Whether the entry
    /// was still there. On a failure nothing is recorded, and the next try adopts the move.
    ///
    /// # Errors
    /// A database failure.
    pub async fn finish_share_rename(
        &self,
        seq: i64,
        library: NodeId,
        node: NodeId,
        from: &str,
        to: &str,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("update source_items set remote_id = $2 where node_id = $1")
            .bind(node.0)
            .bind(to)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "update source_items \
                set remote_id = $3 || substr(remote_id, char_length($2) + 1) \
              where library_id = $1 and left(remote_id, char_length($2) + 1) = $2 || '/'",
        )
        .bind(library.0)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query("delete from source_ops where seq = $1")
            .bind(seq)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records where on the share a covered version of a file is kept (D158).
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_held_path(&self, revision: &str, held_path: &str) -> Result<(), DbError> {
        sqlx::query("update source_versions set held_path = $2 where revision = $1")
            .bind(revision)
            .bind(held_path)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The places in the holding folder of the share library `library` that something still
    /// names: a bin entry's held item, a kept version's covered copy. The daily sweep spares them.
    ///
    /// # Errors
    /// A database failure.
    pub async fn share_holding_named(&self, library: NodeId) -> Result<Vec<String>, DbError> {
        let named: Vec<String> = sqlx::query_scalar(
            "select root from source_held where library_id = $1 \
             union \
             select held_path from source_versions \
              where library_id = $1 and held_path is not null",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        Ok(named)
    }

    /// Whether `node` was purged from the bin.
    ///
    /// # Errors
    /// A database failure.
    pub async fn is_purged(&self, node: NodeId) -> Result<bool, DbError> {
        let purged: Option<bool> =
            sqlx::query_scalar("select purged_at is not null from nodes where id = $1")
                .bind(node.0)
                .fetch_optional(self.pool())
                .await?;
        Ok(purged.unwrap_or(false))
    }

    /// The share libraries waiting to become read and write.
    ///
    /// # Errors
    /// A database failure.
    pub async fn settling_share_libraries(&self) -> Result<Vec<NodeId>, DbError> {
        let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select library_id from library_sources where kind = 'share' and mode_settling \
             order by library_id",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows.into_iter().map(NodeId).collect())
    }
}
