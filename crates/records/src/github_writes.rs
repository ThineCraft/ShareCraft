//! Records of GitHub write-back (D170 to D190). Owned by the GitHub track (Plan 2).
//!
//! **Commits.** Every commit ShareCraft makes on a library's branch is recorded in
//! `github_commits` (D184, D189), so the sync never takes one for an outside change, and a commit
//! that landed before a restart is found again instead of being made twice.
//!
//! **LFS.** A path the repository's `.gitattributes` sends to Git LFS is marked
//! (`source_items.lfs`), and the patterns are kept on the library, so a new path is judged
//! before it exists (D177).
//!
//! **The rule.** When a rule added after the switch refuses ShareCraft's commits, the sentence
//! naming it is kept on the library while it is away as protected (D181).

use collab_core::ids::{NodeId, UserId};
use revisions::BlobRef;
use time::OffsetDateTime;

use crate::{Db, DbError};

/// A commit ShareCraft made, to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewGithubCommit {
    pub library: NodeId,
    pub commit: String,
    pub parent: String,
    pub by: Option<UserId>,
    pub entries: u32,
    pub rebuilt: bool,
    pub made_at: OffsetDateTime,
}

/// A commit ShareCraft made, as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubCommit {
    pub commit: String,
    pub parent: String,
    pub by: Option<UserId>,
    pub entries: u32,
    pub rebuilt: bool,
    pub made_at: OffsetDateTime,
}

impl Db {
    /// Records a commit ShareCraft made; recording it again changes nothing.
    ///
    /// # Errors
    /// A database failure, or an id that is not a commit id.
    pub async fn record_github_commit(&self, c: &NewGithubCommit) -> Result<(), DbError> {
        sqlx::query(
            "insert into github_commits \
               (library_id, commit_id, parent_id, by_user, entries, rebuilt, made_at) \
             values ($1, $2, $3, $4, $5, $6, $7) on conflict do nothing",
        )
        .bind(c.library.0)
        .bind(&c.commit)
        .bind(&c.parent)
        .bind(c.by.map(|by| by.0))
        .bind(i32::try_from(c.entries.max(1)).unwrap_or(i32::MAX))
        .bind(c.rebuilt)
        .bind(c.made_at)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Whether `commit` is one ShareCraft made on `library`'s branch.
    ///
    /// # Errors
    /// A database failure.
    pub async fn is_our_commit(&self, library: NodeId, commit: &str) -> Result<bool, DbError> {
        let found: Option<i32> = sqlx::query_scalar(
            "select 1 from github_commits where library_id = $1 and commit_id = $2",
        )
        .bind(library.0)
        .bind(commit)
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_some())
    }

    /// Records what the commits ending in `commit` do (the sender's own record, as JSON), before
    /// the branch moves to it.
    ///
    /// # Errors
    /// A database failure.
    pub async fn record_github_landing(
        &self,
        library: NodeId,
        commit: &str,
        landing: &serde_json::Value,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update github_commits set landing = $3 where library_id = $1 and commit_id = $2",
        )
        .bind(library.0)
        .bind(commit)
        .bind(landing)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// What the commits ending in `commit` do, while their entries are not finished.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_landing(
        &self,
        library: NodeId,
        commit: &str,
    ) -> Result<Option<serde_json::Value>, DbError> {
        let landing: Option<Option<serde_json::Value>> = sqlx::query_scalar(
            "select landing from github_commits where library_id = $1 and commit_id = $2",
        )
        .bind(library.0)
        .bind(commit)
        .fetch_optional(self.pool())
        .await?;
        Ok(landing.flatten())
    }

    /// `library`'s commits' entries are finished: no landing waits.
    ///
    /// # Errors
    /// A database failure.
    pub async fn clear_github_landing(&self, library: NodeId) -> Result<(), DbError> {
        sqlx::query(
            "update github_commits set landing = null \
             where library_id = $1 and landing is not null",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The last commit ShareCraft made on `library`'s branch.
    ///
    /// # Errors
    /// A database failure.
    pub async fn last_github_commit(
        &self,
        library: NodeId,
    ) -> Result<Option<GithubCommit>, DbError> {
        type Row = (
            String,
            String,
            Option<uuid::Uuid>,
            i32,
            bool,
            OffsetDateTime,
        );
        let row: Option<Row> = sqlx::query_as(
            "select commit_id, parent_id, by_user, entries, rebuilt, made_at from github_commits \
             where library_id = $1 order by made_at desc, commit_id limit 1",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(
            |(commit, parent, by, entries, rebuilt, made_at)| GithubCommit {
                commit,
                parent,
                by: by.map(UserId),
                entries: u32::try_from(entries).unwrap_or(0),
                rebuilt,
                made_at,
            },
        ))
    }

    /// Marks exactly the items of `library` at `paths` (repository paths) as stored in Git LFS.
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_lfs_paths(&self, library: NodeId, paths: &[String]) -> Result<(), DbError> {
        sqlx::query(
            "update source_items set lfs = (repository_path = any($2)) \
             where library_id = $1 and lfs <> (repository_path = any($2))",
        )
        .bind(library.0)
        .bind(paths)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Whether the item `node` is marked as stored in Git LFS.
    ///
    /// # Errors
    /// A database failure.
    pub async fn is_lfs(&self, node: NodeId) -> Result<bool, DbError> {
        let lfs: Option<bool> =
            sqlx::query_scalar("select lfs from source_items where node_id = $1")
                .bind(node.0)
                .fetch_optional(self.pool())
                .await?;
        Ok(lfs.unwrap_or(false))
    }

    /// Whether the item of `library` at `path` (a repository path) is marked as stored in Git
    /// LFS.
    ///
    /// # Errors
    /// A database failure.
    pub async fn is_lfs_path(&self, library: NodeId, path: &str) -> Result<bool, DbError> {
        let lfs: Option<bool> = sqlx::query_scalar(
            "select lfs from source_items where library_id = $1 and repository_path = $2",
        )
        .bind(library.0)
        .bind(path)
        .fetch_optional(self.pool())
        .await?;
        Ok(lfs.unwrap_or(false))
    }

    /// How many items of `library` are marked as stored in Git LFS.
    ///
    /// # Errors
    /// A database failure.
    pub async fn lfs_count(&self, library: NodeId) -> Result<u64, DbError> {
        let count: i64 =
            sqlx::query_scalar("select count(*) from source_items where library_id = $1 and lfs")
                .bind(library.0)
                .fetch_one(self.pool())
                .await?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// The files of `library` that left the branch as executables (mode 100755).
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_executables(
        &self,
        library: NodeId,
    ) -> Result<std::collections::HashSet<NodeId>, DbError> {
        let nodes: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select node_id from source_items where library_id = $1 and github_executable",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        Ok(nodes.into_iter().map(NodeId).collect())
    }

    /// The files `left` left the branch; those of them in `executable` were executables.
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_github_executable(
        &self,
        left: &[NodeId],
        executable: &[NodeId],
    ) -> Result<(), DbError> {
        let left: Vec<uuid::Uuid> = left.iter().map(|n| n.0).collect();
        let executable: Vec<uuid::Uuid> = executable.iter().map(|n| n.0).collect();
        sqlx::query(
            "update source_items set github_executable = (node_id = any($2)) \
             where node_id = any($1)",
        )
        .bind(&left)
        .bind(&executable)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Keeps `library`'s LFS patterns, each `<folder>//<pattern>` (`//<pattern>` at the root).
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_lfs_patterns(
        &self,
        library: NodeId,
        patterns: &[String],
    ) -> Result<(), DbError> {
        sqlx::query("update library_sources set github_lfs_patterns = $2 where library_id = $1")
            .bind(library.0)
            .bind(patterns)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// `library`'s LFS patterns (see [`Db::set_lfs_patterns`]).
    ///
    /// # Errors
    /// A database failure.
    pub async fn lfs_patterns(&self, library: NodeId) -> Result<Vec<String>, DbError> {
        let patterns: Option<Vec<String>> = sqlx::query_scalar(
            "select github_lfs_patterns from library_sources where library_id = $1",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        Ok(patterns.unwrap_or_default())
    }

    /// Keeps (or clears, with `None`) the sentence naming the rule that refused `library`'s
    /// commits.
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_github_rule(
        &self,
        library: NodeId,
        rule: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query("update library_sources set github_rule = $2 where library_id = $1")
            .bind(library.0)
            .bind(rule)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The sentence naming the rule that refused `library`'s commits, if one did.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_rule(&self, library: NodeId) -> Result<Option<String>, DbError> {
        let rule: Option<Option<String>> =
            sqlx::query_scalar("select github_rule from library_sources where library_id = $1")
                .bind(library.0)
                .fetch_optional(self.pool())
                .await?;
        Ok(rule.flatten())
    }

    /// Every item of `library` takes its repository path as its name on the branch (the
    /// listing contract of a read-and-write queued library): the switch to read and write.
    ///
    /// # Errors
    /// A database failure.
    pub async fn name_items_by_path(&self, library: NodeId) -> Result<(), DbError> {
        sqlx::query(
            "update source_items set remote_id = repository_path \
             where library_id = $1 and remote_id is distinct from repository_path",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Records that the file `node` is on the branch with the Git blob `blob_sha` of `size`
    /// bytes, at its repository path.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_item_committed(
        &self,
        node: NodeId,
        blob_sha: Option<&str>,
        size: Option<u64>,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update source_items set remote_id = repository_path, \
               blob_sha = coalesce($2, blob_sha), size = coalesce($3, size) \
             where node_id = $1",
        )
        .bind(node.0)
        .bind(blob_sha)
        .bind(size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Records that the file `node` is the Git blob `blob_sha` of `size` bytes on the branch.
    ///
    /// # Errors
    /// A database failure.
    pub async fn set_github_blob(
        &self,
        node: NodeId,
        blob_sha: &str,
        size: u64,
    ) -> Result<(), DbError> {
        sqlx::query("update source_items set blob_sha = $2, size = $3 where node_id = $1")
            .bind(node.0)
            .bind(blob_sha)
            .bind(i64::try_from(size).unwrap_or(i64::MAX))
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Holds `blob` as the current content of the GitHub file `node` at `revision` (pinned in the
    /// external-content cache): while its library is read and write, the item's revision and
    /// content are ShareCraft's, as a SharePoint item's are.
    ///
    /// # Errors
    /// A database failure.
    pub async fn hold_github_content(
        &self,
        node: NodeId,
        revision: &str,
        blob: &BlobRef,
        now: OffsetDateTime,
    ) -> Result<(), DbError> {
        self.pin_cached(blob, now).await?;
        sqlx::query(
            "update source_items set revision = $2, content_sha256 = $3, read_at = $4, \
                 unavailable = null, missing_since = null \
             where node_id = $1",
        )
        .bind(node.0)
        .bind(revision)
        .bind(blob.hex())
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The files of `library` whose content is not held yet (see [Db::hold_github_content]).
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_files_not_held(&self, library: NodeId) -> Result<Vec<NodeId>, DbError> {
        let nodes: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select i.node_id from source_items i join nodes n on n.id = i.node_id \
             where i.library_id = $1 and n.kind = 'document' and n.deleted_at is null \
               and (i.revision is null or i.content_sha256 is null)",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        Ok(nodes.into_iter().map(NodeId).collect())
    }

    /// The files of library whose held content is not the mirrored revision documents has
    /// (changed while it was read and write), with that content; and every item's held content
    /// let go: the switch back to read-only.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_changed_while_writable(
        &self,
        library: NodeId,
    ) -> Result<Vec<(NodeId, String)>, DbError> {
        let rows: Vec<(uuid::Uuid, String)> = sqlx::query_as(
            "select i.node_id, i.content_sha256 from source_items i \
               join documents d on d.id = i.node_id \
             where i.library_id = $1 and i.content_sha256 is not null \
               and i.revision is distinct from d.revision",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.into_iter().map(|(n, s)| (NodeId(n), s)).collect())
    }

    /// The branch of `library` is at `commit`, made by ShareCraft: the sync takes it as mirrored
    /// (it asks GitHub afresh next time, with no entity tag). With `reread`, the commit carries
    /// what GitHub changed that the library's items do not have yet (changed while their own
    /// changes waited): the next sync reads the branch in full and applies it, as after a sync
    /// applied in part.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_sent(
        &self,
        library: NodeId,
        commit: &str,
        reread: bool,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update library_sources set last_commit = $2, \
               etag = case when $3 then 'sharecraft:applied-in-part' else null end \
             where library_id = $1",
        )
        .bind(library.0)
        .bind(commit)
        .bind(reread)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The branch of `library` is mirrored afresh at its next sync (the switch back to
    /// read-only): its last commit and entity tag are forgotten.
    ///
    /// # Errors
    /// A database failure.
    pub async fn github_remirror(&self, library: NodeId) -> Result<(), DbError> {
        sqlx::query(
            "update library_sources set last_commit = null, etag = null where library_id = $1",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Lets go of every held content of library's items: it is mirrored again.
    ///
    /// # Errors
    /// A database failure.
    pub async fn release_github_content(&self, library: NodeId) -> Result<(), DbError> {
        // A file whose content changed while it was read and write takes no blob id the branch
        // can have, so the next sync stores the branch's version as its new revision.
        sqlx::query(
            "update source_items i set blob_sha = '0000000000000000000000000000000000000000' \
             from documents d where d.id = i.node_id and i.library_id = $1 \
               and i.content_sha256 is not null and i.revision is distinct from d.revision",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        sqlx::query(
            "update source_items set revision = null, content_sha256 = null, read_at = null, \
             remote_id = null where library_id = $1",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}
