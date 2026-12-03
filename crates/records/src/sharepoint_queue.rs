//! The changes ShareCraft has accepted for a read-and-write SharePoint library and not yet
//! sent, the library's "away" state, the versions of its files that ShareCraft keeps, and what
//! it holds.
//!
//! **One order.** A content change is a row of `source_writes` with a `seq`; a structure change
//! (a new folder, a rename or move, a delete) is a row of `source_ops`. Both take their
//! `seq` from one sequence, `source_queue_seq`, so the worker sends them in the order they
//! were made. Each stage of a file takes a new `seq` (see [`Db::stage_write`]): the latest bytes
//! go after every structure change made before them. S3 rows have no `seq` and are never part
//! of this queue.
//!
//! **Away.** A library that cannot be written to for now is `away` (`write_state`), with the
//! reason, since when, and when the library was last probed. Nothing in the queue expires.
//!
//! **Keeping.** A version row with bytes, and the current bytes of every file, of a
//! read-and-write library are *kept*: the view `source_kept` names them, and the cache
//! neither evicts nor counts them. Every held blob is also pinned in `source_cache`; a switch
//! to read-only or a disconnect makes them ordinary cache again at once.

use std::collections::HashSet;

use collab_core::ids::{NodeId, UserId};
use revisions::{BlobRef, parse_hex};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::blobs::{pin_row, upsert_blob};
use crate::graph_sources::refused;
use crate::source_writes::{COLUMNS, PendingWrite, column, cut, decode, write_from_row};
use crate::sources::{SourceItem, SourceKind, new_external_revision};
use crate::{AccessError, Db, DbError};

/// Why a SharePoint library cannot be written to for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwayReason {
    /// SharePoint could not be reached.
    Unreachable,
    /// SharePoint asked ShareCraft to slow down.
    Throttled,
    /// The connection's sign-in no longer works.
    SignIn,
    /// The app may no longer write to the site.
    Forbidden,
    /// The library requires files to be checked out before they are changed.
    CheckOut,
    /// The library requires approval of changes.
    Approval,
    /// The library keeps minor versions.
    MinorVersions,
    /// The library has columns that must be filled in.
    RequiredColumns,
    /// The store is full (a file share's disk or quota).
    Full,
    /// The store's place is gone: a file share's connected folder, a GitHub branch or
    /// repository.
    Gone,
    /// A rule of the store refuses ShareCraft's changes (a protected GitHub branch).
    Protected,
}

impl AwayReason {
    /// The word for the reason, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AwayReason::Unreachable => "unreachable",
            AwayReason::Throttled => "throttled",
            AwayReason::SignIn => "sign_in",
            AwayReason::Forbidden => "forbidden",
            AwayReason::CheckOut => "check_out",
            AwayReason::Approval => "approval",
            AwayReason::MinorVersions => "minor_versions",
            AwayReason::RequiredColumns => "required_columns",
            AwayReason::Full => "full",
            AwayReason::Gone => "gone",
            AwayReason::Protected => "protected",
        }
    }

    /// The reason named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<AwayReason> {
        match word {
            "unreachable" => Some(AwayReason::Unreachable),
            "throttled" => Some(AwayReason::Throttled),
            "sign_in" => Some(AwayReason::SignIn),
            "forbidden" => Some(AwayReason::Forbidden),
            "check_out" => Some(AwayReason::CheckOut),
            "approval" => Some(AwayReason::Approval),
            "minor_versions" => Some(AwayReason::MinorVersions),
            "required_columns" => Some(AwayReason::RequiredColumns),
            "full" => Some(AwayReason::Full),
            "gone" => Some(AwayReason::Gone),
            "protected" => Some(AwayReason::Protected),
            _ => None,
        }
    }
}

/// A library that is away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Away {
    /// When the library first went away in this spell.
    pub since: OffsetDateTime,
    /// The latest reason.
    pub reason: AwayReason,
    /// When it was last probed since it went away.
    pub checked_at: Option<OffsetDateTime>,
    /// The store's own "not before" time (GitHub's retry time), if it gave one.
    pub until: Option<OffsetDateTime>,
}

/// What a structure change does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    /// Makes a folder.
    Folder,
    /// Renames or moves an item.
    Rename,
    /// Deletes an item.
    Delete,
    /// Restores an item from the bin (a file share sends it; SharePoint never queues it).
    Restore,
    /// Purges a binned item for good (a file share sends it; SharePoint never queues it).
    Purge,
}

impl OpKind {
    /// The word for the kind, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            OpKind::Folder => "folder",
            OpKind::Rename => "rename",
            OpKind::Delete => "delete",
            OpKind::Restore => "restore",
            OpKind::Purge => "purge",
        }
    }

    /// The kind named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<OpKind> {
        match word {
            "folder" => Some(OpKind::Folder),
            "rename" => Some(OpKind::Rename),
            "delete" => Some(OpKind::Delete),
            "restore" => Some(OpKind::Restore),
            "purge" => Some(OpKind::Purge),
            _ => None,
        }
    }
}

/// A structure change to queue; see [`Db::queue_op`].
#[derive(Clone, Copy, Debug)]
pub struct NewOp<'a> {
    pub library: NodeId,
    pub node: NodeId,
    pub kind: OpKind,
    /// The new name (a folder's, or what a rename gives).
    pub name: Option<&'a str>,
    /// The new parent (a folder's, or what a move gives).
    pub parent: Option<NodeId>,
    /// A rename's or move's name before.
    pub old_name: Option<&'a str>,
    /// A rename's or move's parent before.
    pub old_parent: Option<NodeId>,
    /// The tag of the item the change was based on, if it has been sent before.
    pub base_tag: Option<&'a str>,
    pub by: UserId,
    pub now: OffsetDateTime,
}

/// Where a queued structure change stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryState {
    Ready,
    /// SharePoint cannot take it now; its reason is the entry's `error`.
    Waiting,
    /// The last attempt failed; a person retries or discards it.
    Failed,
}

impl EntryState {
    /// The word for the state, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EntryState::Ready => "ready",
            EntryState::Waiting => "waiting",
            EntryState::Failed => "failed",
        }
    }

    /// The state named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<EntryState> {
        match word {
            "ready" => Some(EntryState::Ready),
            "waiting" => Some(EntryState::Waiting),
            "failed" => Some(EntryState::Failed),
            _ => None,
        }
    }
}

/// What a queue entry is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Queued {
    /// A content change: a row of `source_writes`.
    Content(PendingWrite),
    /// A structure change: a row of `source_ops`.
    Op {
        kind: OpKind,
        name: Option<String>,
        parent: Option<NodeId>,
        old_name: Option<String>,
        old_parent: Option<NodeId>,
        base_tag: Option<String>,
        state: EntryState,
        error: Option<String>,
        attempts: u32,
        next_try_at: Option<OffsetDateTime>,
    },
}

/// One entry of a library's queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub seq: i64,
    pub library: NodeId,
    pub node: NodeId,
    pub by: UserId,
    /// When the change was made (a content change: when its latest bytes were staged).
    pub made_at: OffsetDateTime,
    pub what: Queued,
}

/// The nodes a library's queue is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueuedNodes {
    /// Every node with an entry, of either kind.
    pub nodes: HashSet<NodeId>,
    /// The folders whose create is still queued: nothing below them can be sent yet.
    pub new_folders: HashSet<NodeId>,
    /// The SharePoint ids of the items whose delete is queued.
    pub deleted_remote_ids: HashSet<String>,
}

/// Why a version is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionReason {
    /// Listed by SharePoint.
    Listed,
    /// Fetched when someone opened it.
    Opened,
    /// Held because a change in SharePoint covered a queued one.
    Covered,
    /// Bytes ShareCraft sent.
    Sent,
    /// Bytes a change in SharePoint replaced.
    Replaced,
    /// Bytes of a file deleted in ShareCraft.
    Binned,
}

impl VersionReason {
    /// The word for the reason, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            VersionReason::Listed => "listed",
            VersionReason::Opened => "opened",
            VersionReason::Covered => "covered",
            VersionReason::Sent => "sent",
            VersionReason::Replaced => "replaced",
            VersionReason::Binned => "binned",
        }
    }

    /// The reason named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<VersionReason> {
        match word {
            "listed" => Some(VersionReason::Listed),
            "opened" => Some(VersionReason::Opened),
            "covered" => Some(VersionReason::Covered),
            "sent" => Some(VersionReason::Sent),
            "replaced" => Some(VersionReason::Replaced),
            "binned" => Some(VersionReason::Binned),
            _ => None,
        }
    }
}

/// A version of a file in a queued library that ShareCraft knows of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceVersion {
    pub id: Uuid,
    pub library: NodeId,
    pub node: NodeId,
    /// ShareCraft's own 40-hex name for it, for `?revision=`.
    pub revision: String,
    /// The store's id for it, if it has one (SharePoint's version id, a GitHub commit).
    pub graph_version: Option<String>,
    pub label: Option<String>,
    pub size: u64,
    pub modified_ns: Option<i64>,
    pub modified_by: Option<String>,
    pub by_user: Option<UserId>,
    /// The content's hash when ShareCraft holds its bytes.
    pub sha256: Option<[u8; 32]>,
    pub reason: VersionReason,
    pub covered: bool,
    pub recorded_at: OffsetDateTime,
}

/// The name this record had while only SharePoint had versions.
pub type SharePointVersion = SourceVersion;

/// A version to record; see [`Db::record_version`].
#[derive(Clone, Copy, Debug)]
pub struct NewVersion<'a> {
    pub library: NodeId,
    pub node: NodeId,
    pub graph_version: Option<&'a str>,
    pub label: Option<&'a str>,
    pub size: u64,
    pub modified_ns: Option<i64>,
    pub modified_by: Option<&'a str>,
    pub by_user: Option<UserId>,
    /// The bytes, already stored by the caller; they are pinned here.
    pub blob: Option<BlobRef>,
    pub reason: VersionReason,
    pub covered: bool,
    pub now: OffsetDateTime,
}

/// What a library holds of its files, in counts and bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Holding {
    /// The live files that can be held.
    pub files: u64,
    pub files_held: u64,
    /// The size of those files.
    pub bytes: u64,
    pub bytes_held: u64,
    /// The bytes of held versions that are not also a file's current bytes.
    pub version_bytes: u64,
}

/// The kinds of library whose changes wait in this queue when read and write.
const QUEUED_KINDS: [&str; 3] = ["sharepoint", "share", "github"];

const OP_COLUMNS: &str = "seq, library_id, node_id, kind, name, parent_id, old_name, \
    old_parent_id, base_tag, by_user, state, error, attempts, next_try_at, made_at";

const VERSION_COLUMNS: &str = "id, library_id, node_id, revision, graph_version, label, size, \
    modified_ns, modified_by, by_user, sha256, reason, covered, recorded_at";

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn entry_from_op_row(row: &PgRow) -> Result<QueueEntry, sqlx::Error> {
    let kind: String = row.try_get("kind")?;
    let state: String = row.try_get("state")?;
    let attempts: i32 = row.try_get("attempts")?;
    Ok(QueueEntry {
        seq: row.try_get("seq")?,
        library: NodeId(row.try_get("library_id")?),
        node: NodeId(row.try_get("node_id")?),
        by: UserId(row.try_get("by_user")?),
        made_at: row.try_get("made_at")?,
        what: Queued::Op {
            kind: OpKind::parse(&kind).ok_or_else(|| decode("operation", &kind))?,
            name: row.try_get("name")?,
            parent: row.try_get::<Option<Uuid>, _>("parent_id")?.map(NodeId),
            old_name: row.try_get("old_name")?,
            old_parent: row.try_get::<Option<Uuid>, _>("old_parent_id")?.map(NodeId),
            base_tag: row.try_get("base_tag")?,
            state: EntryState::parse(&state).ok_or_else(|| decode("entry state", &state))?,
            error: row.try_get("error")?,
            attempts: u32::try_from(attempts).unwrap_or(0),
            next_try_at: row.try_get("next_try_at")?,
        },
    })
}

fn version_from_row(row: &PgRow) -> Result<SourceVersion, sqlx::Error> {
    let size: i64 = row.try_get("size")?;
    let sha256: Option<String> = row.try_get("sha256")?;
    let reason: String = row.try_get("reason")?;
    Ok(SourceVersion {
        id: row.try_get("id")?,
        library: NodeId(row.try_get("library_id")?),
        node: NodeId(row.try_get("node_id")?),
        revision: row.try_get("revision")?,
        graph_version: row.try_get("graph_version")?,
        label: row.try_get("label")?,
        size: u64::try_from(size).map_err(|e| sqlx::Error::Decode(e.into()))?,
        modified_ns: row.try_get("modified_ns")?,
        modified_by: row.try_get("modified_by")?,
        by_user: row.try_get::<Option<Uuid>, _>("by_user")?.map(UserId),
        sha256: sha256
            .as_deref()
            .map(|hex| parse_hex(hex).ok_or_else(|| decode("content hash", hex)))
            .transpose()?,
        reason: VersionReason::parse(&reason).ok_or_else(|| decode("version reason", &reason))?,
        covered: row.try_get("covered")?,
        recorded_at: row.try_get("recorded_at")?,
    })
}

/// Records `v` on `conn` and answers its revision. A version with a SharePoint version id that
/// is already recorded for the node is updated and keeps its revision, its reason and any
/// bytes it already holds. The bytes, if given, are pinned in the cache.
pub(crate) async fn insert_version(
    conn: &mut PgConnection,
    v: &NewVersion<'_>,
) -> Result<String, sqlx::Error> {
    if let Some(blob) = &v.blob {
        upsert_blob(conn, blob).await?;
        pin_row(conn, blob, v.now).await?;
    }
    sqlx::query_scalar(
        "insert into source_versions \
             (id, library_id, node_id, revision, graph_version, label, size, modified_ns, \
              modified_by, by_user, sha256, reason, covered, recorded_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         on conflict (node_id, graph_version) do update set \
             label = excluded.label, size = excluded.size, \
             modified_ns = excluded.modified_ns, modified_by = excluded.modified_by, \
             sha256 = coalesce(excluded.sha256, source_versions.sha256), \
             covered = source_versions.covered or excluded.covered \
         returning revision",
    )
    .bind(Uuid::new_v4())
    .bind(v.library.0)
    .bind(v.node.0)
    .bind(new_external_revision())
    .bind(v.graph_version)
    .bind(v.label)
    .bind(column(v.size))
    .bind(v.modified_ns)
    .bind(v.modified_by)
    .bind(v.by_user.map(|u| u.0))
    .bind(v.blob.map(|b| b.hex()))
    .bind(v.reason.as_str())
    .bind(v.covered)
    .bind(v.now)
    .fetch_one(&mut *conn)
    .await
}

/// Pins in the cache the bytes of the versions named by `revisions`, as recorded just now.
async fn pin_recorded(conn: &mut PgConnection, revisions: &[String]) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into source_cache (sha256, size, last_used_at) \
         select b.sha256, b.size, now() from source_versions v \
         join blobs b on b.sha256 = v.sha256 \
         where v.revision = any($1) \
         on conflict (sha256) do nothing",
    )
    .bind(revisions)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// ShareCraft's own write echoed back (design section 7, "Echo"): when SharePoint now shows the
/// item of `node` as `new_tag`, a file of `size` bytes last modified at `mtime_ns`, and that is
/// the size and modified time of a `sent` version whose bytes the item holds now, the change is
/// ShareCraft's own write (SharePoint answered it with another tag than it lists, as when it
/// rewrites an Office file): the item takes `new_tag` and keeps its content and revision, so
/// nothing is fetched again and nothing is kept as `replaced`. Whether it was such an echo. The
/// caller's transaction carries it.
pub(crate) async fn retag_own_echo(
    conn: &mut PgConnection,
    node: NodeId,
    new_tag: &str,
    size: u64,
    mtime_ns: i64,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "update source_items i set blob_sha = $2 \
         where i.node_id = $1 and i.blob_sha is distinct from $2 \
           and i.content_sha256 is not null \
           and exists (select 1 from source_versions v \
                       where v.node_id = i.node_id and v.reason = 'sent' \
                         and v.sha256 = i.content_sha256 and v.size = $3 \
                         and v.modified_ns = $4)",
    )
    .bind(node.0)
    .bind(new_tag)
    .bind(column(size))
    .bind(mtime_ns)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Before the item of `node` moves off `old_tag`: when its library is read and write and the
/// item holds bytes for that tag, records them as a `replaced` version (the old size, and the
/// old modification time as `modified_ns`), pinned in the cache. The caller's transaction
/// carries the item's change too. The item's row is locked.
pub(crate) async fn record_replaced(
    conn: &mut PgConnection,
    node: NodeId,
    old_tag: &str,
) -> Result<(), sqlx::Error> {
    let revision = new_external_revision();
    let inserted = sqlx::query(
        "with old as ( \
             select i.library_id, i.node_id, i.size, i.modified_at, i.content_sha256 \
             from source_items i join library_sources s on s.library_id = i.library_id \
             where i.node_id = $1 and i.blob_sha = $2 and i.content_sha256 is not null \
               and s.kind = 'sharepoint' and s.mode = 'read_write' \
             for update of i) \
         insert into source_versions \
             (id, library_id, node_id, revision, size, modified_ns, sha256, reason, covered, \
              recorded_at) \
         select $3, o.library_id, o.node_id, $4, o.size, \
                (extract(epoch from o.modified_at) * 1000000)::bigint * 1000, \
                (select b.sha256 from blobs b where b.sha256 = o.content_sha256), \
                'replaced', false, now() \
         from old o",
    )
    .bind(node.0)
    .bind(old_tag)
    .bind(Uuid::new_v4())
    .bind(&revision)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted > 0 {
        pin_recorded(conn, &[revision]).await?;
    }
    Ok(())
}

/// Before the sync writes `items` into `library`: when it is a read-and-write SharePoint
/// library, the bytes it holds for each item that is about to change (another tag, or another
/// node or identity at the same path) are recorded as `replaced` versions, pinned in the cache.
pub(crate) async fn record_replaced_by_items(
    conn: &mut PgConnection,
    library: NodeId,
    items: &[SourceItem],
) -> Result<(), sqlx::Error> {
    if items.is_empty() {
        return Ok(());
    }
    let open: bool = sqlx::query_scalar(
        "select exists (select 1 from library_sources \
                        where library_id = $1 and kind = 'sharepoint' and mode = 'read_write')",
    )
    .bind(library.0)
    .fetch_one(&mut *conn)
    .await?;
    if !open {
        return Ok(());
    }
    let ids: Vec<Uuid> = items.iter().map(|_| Uuid::new_v4()).collect();
    let revisions: Vec<String> = items.iter().map(|_| new_external_revision()).collect();
    let paths: Vec<&str> = items.iter().map(|i| i.repository_path.as_str()).collect();
    let tags: Vec<Option<&str>> = items.iter().map(|i| i.blob_sha.as_deref()).collect();
    let nodes: Vec<Uuid> = items.iter().map(|i| i.node.0).collect();
    let remotes: Vec<Option<&str>> = items.iter().map(|i| i.remote_id.as_deref()).collect();
    let inserted = sqlx::query(
        "insert into source_versions \
             (id, library_id, node_id, revision, size, modified_ns, sha256, reason, covered, \
              recorded_at) \
         select distinct on (i.node_id) t.id, i.library_id, i.node_id, t.revision, i.size, \
                (extract(epoch from i.modified_at) * 1000000)::bigint * 1000, \
                (select b.sha256 from blobs b where b.sha256 = i.content_sha256), \
                'replaced', false, now() \
         from unnest($2::uuid[], $3::text[], $4::text[], $5::text[], $6::uuid[], $7::text[]) \
              with ordinality as t(id, revision, path, tag, node, remote, ord) \
         join source_items i on i.library_id = $1 and i.repository_path = t.path \
         where i.content_sha256 is not null \
           and not (i.blob_sha is not distinct from t.tag \
                    and (coalesce(i.remote_id, t.remote) is null \
                         or (i.node_id = t.node and i.remote_id is not distinct from t.remote))) \
         order by i.node_id, t.ord",
    )
    .bind(library.0)
    .bind(&ids)
    .bind(&revisions)
    .bind(&paths)
    .bind(&tags)
    .bind(&nodes)
    .bind(&remotes)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted > 0 {
        pin_recorded(conn, &revisions).await?;
    }
    Ok(())
}

impl Db {
    /// Queues the structure change `op` after everything already queued for its library, and
    /// answers its place in the queue. `LibraryReadOnly` unless the library is a SharePoint
    /// library connected read and write; its connection row is locked `FOR SHARE` and judged
    /// in the same transaction as the insert, so a switch to read-only cannot slip between
    /// (the switch counts the queue under the same lock). `NotFound` for a node or user that
    /// does not exist, `InvalidSetting` for a name the table refuses.
    pub async fn queue_op(&self, op: &NewOp<'_>) -> Result<i64, AccessError> {
        let mut tx = self.pool().begin().await?;
        require_writable_with(&mut tx, op.library).await?;
        let seq = insert_op_with(&mut tx, op).await?;
        tx.commit().await?;
        Ok(seq)
    }

    /// Withdraws the entries at `seqs` (as [`Db::drop_entries`] does) and queues each of `ops`
    /// after everything already queued (as [`Db::queue_op`] does), in one transaction: either
    /// every entry is withdrawn and every op queued, or nothing changes. `LibraryReadOnly`
    /// unless every op's library is a queued library (SharePoint, file share, GitHub) connected
    /// read and write.
    ///
    /// With a `fence` (a move between libraries), the items are first judged as
    /// [`Db::fence_holds`] judges them, with their tracking rows' tags, in the same transaction
    /// and under the same row locks a save takes, before anything is withdrawn: `Ok(false)`, and
    /// nothing changed, when anything differs or a save is waiting.
    pub async fn replace_queued(
        &self,
        seqs: &[i64],
        ops: &[NewOp<'_>],
        fence: Option<&[FenceMark]>,
    ) -> Result<bool, AccessError> {
        let mut tx = self.pool().begin().await?;
        let mut libraries: Vec<NodeId> = ops.iter().map(|op| op.library).collect();
        libraries.sort_by_key(|library| library.0);
        libraries.dedup();
        for library in libraries {
            require_writable_with(&mut tx, library).await?;
        }
        if let Some(fence) = fence
            && !fence_holds_with(&mut tx, fence, true).await?
        {
            return Ok(false);
        }
        drop_entries_with(&mut tx, seqs).await?;
        for op in ops {
            insert_op_with(&mut tx, op).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Whether the items `marks` names are still as marked, judged in one transaction with the
    /// rows a save locks locked `FOR UPDATE` (documents, live logs, tracking rows), so a save
    /// still being made is waited for and seen: each file's stored revision and live log head as
    /// marked, no save of any file waiting, and with `tags` each tracking row's tag as marked.
    /// Meant to be asked after the items were deleted from the tree, which from then on refuses
    /// every new save of them (a stage locks the node's row `FOR SHARE` and refuses a deleted
    /// one).
    pub async fn fence_holds(&self, marks: &[FenceMark], tags: bool) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let holds = fence_holds_with(&mut tx, marks, tags).await?;
        tx.commit().await?;
        Ok(holds)
    }
}

/// What one item of something moved between libraries was when it was copied (see
/// [`Db::fence_holds`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceMark {
    pub node: NodeId,
    /// Whether it is a file.
    pub document: bool,
    /// A file's stored revision.
    pub revision: Option<String>,
    /// The head of a file's live log, when it has kept entries.
    pub live_head: Option<u64>,
    /// The tag of its tracking row.
    pub tag: Option<String>,
}

/// [`Db::fence_holds`] inside the caller's transaction.
async fn fence_holds_with(
    conn: &mut PgConnection,
    marks: &[FenceMark],
    tags: bool,
) -> Result<bool, DbError> {
    let all: Vec<Uuid> = marks.iter().map(|m| m.node.0).collect();
    let docs: Vec<Uuid> = marks
        .iter()
        .filter(|m| m.document)
        .map(|m| m.node.0)
        .collect();
    let revisions: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "select id, revision from documents where id = any($1) order by id for update",
    )
    .bind(&docs)
    .fetch_all(&mut *conn)
    .await?;
    let heads: Vec<(Uuid, i64)> = sqlx::query_as(
        "select document_id, head from live_logs where document_id = any($1) \
         and format is not null order by document_id for update",
    )
    .bind(&docs)
    .fetch_all(&mut *conn)
    .await?;
    let items: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "select node_id, blob_sha from source_items where node_id = any($1) \
         order by node_id for update",
    )
    .bind(&all)
    .fetch_all(&mut *conn)
    .await?;
    let saving: bool =
        sqlx::query_scalar("select exists (select 1 from source_writes where node_id = any($1))")
            .bind(&docs)
            .fetch_one(&mut *conn)
            .await?;
    if saving {
        return Ok(false);
    }
    let revisions: std::collections::HashMap<Uuid, Option<String>> =
        revisions.into_iter().collect();
    let heads: std::collections::HashMap<Uuid, u64> = heads
        .into_iter()
        .map(|(doc, head)| (doc, u64::try_from(head).unwrap_or(0)))
        .collect();
    let items: std::collections::HashMap<Uuid, Option<String>> = items.into_iter().collect();
    Ok(marks.iter().all(|mark| {
        let id = mark.node.0;
        let file = !mark.document
            || (revisions.get(&id).cloned().flatten() == mark.revision
                && heads.get(&id).copied() == mark.live_head);
        let tagged = !tags || items.get(&id).cloned().flatten() == mark.tag;
        file && tagged
    }))
}

/// `LibraryReadOnly` unless `library` is a SharePoint library connected read and write; its
/// connection row is locked `FOR SHARE` for the rest of the transaction, so a switch to
/// read-only cannot slip between (the switch counts the queue under the same lock).
async fn require_writable_with(
    conn: &mut PgConnection,
    library: NodeId,
) -> Result<(), AccessError> {
    let source: Option<(String, String)> =
        sqlx::query_as("select mode, kind from library_sources where library_id = $1 for share")
            .bind(library.0)
            .fetch_optional(&mut *conn)
            .await?;
    let queued = source
        .as_ref()
        .is_some_and(|(mode, kind)| mode == "read_write" && QUEUED_KINDS.contains(&kind.as_str()));
    if !queued {
        return Err(AccessError::LibraryReadOnly);
    }
    Ok(())
}

/// Inserts the structure change `op` after everything already queued; answers its `seq`.
async fn insert_op_with(conn: &mut PgConnection, op: &NewOp<'_>) -> Result<i64, AccessError> {
    sqlx::query_scalar(
        "insert into source_ops \
             (library_id, node_id, kind, name, parent_id, old_name, old_parent_id, \
              base_tag, by_user, made_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) returning seq",
    )
    .bind(op.library.0)
    .bind(op.node.0)
    .bind(op.kind.as_str())
    .bind(op.name)
    .bind(op.parent.map(|p| p.0))
    .bind(op.old_name)
    .bind(op.old_parent.map(|p| p.0))
    .bind(op.base_tag)
    .bind(op.by.0)
    .bind(op.now)
    .fetch_one(&mut *conn)
    .await
    .map_err(refused)
}

/// Removes the entries at `seqs`, of either kind, as [`Db::drop_entries`] does, inside the
/// caller's transaction; answers how many there were.
async fn drop_entries_with(conn: &mut PgConnection, seqs: &[i64]) -> Result<u64, DbError> {
    // The tracking rows first, then the pending rows: the order [`Db::stage_write`] takes.
    let nodes: Vec<Uuid> = sqlx::query_scalar(
        "select node_id from source_writes where seq = any($1) order by node_id",
    )
    .bind(seqs)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("select 1 from source_items where node_id = any($1) order by node_id for update")
        .bind(&nodes)
        .fetch_all(&mut *conn)
        .await?;
    let writes: Vec<Uuid> =
        sqlx::query_scalar("delete from source_writes where seq = any($1) returning node_id")
            .bind(seqs)
            .fetch_all(&mut *conn)
            .await?;
    for node in &writes {
        sqlx::query("update source_items set revision = $2 where node_id = $1")
            .bind(node)
            .bind(new_external_revision())
            .execute(&mut *conn)
            .await?;
    }
    let ops = sqlx::query("delete from source_ops where seq = any($1)")
        .bind(seqs)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(ops + u64::try_from(writes.len()).unwrap_or(0))
}

impl Db {
    /// Every entry of `library`'s queue, content and structure changes, in the order they were
    /// made.
    pub async fn sharepoint_queue(&self, library: NodeId) -> Result<Vec<QueueEntry>, DbError> {
        self.write_queue(library).await
    }

    /// Every entry of `library`'s queue, content and structure changes, in the order they were
    /// made, whatever store the library is connected to.
    pub async fn write_queue(&self, library: NodeId) -> Result<Vec<QueueEntry>, DbError> {
        let writes = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from source_writes where library_id = $1 and seq is not null"
        )))
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        let ops = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {OP_COLUMNS} from source_ops where library_id = $1"
        )))
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        let mut entries = Vec::with_capacity(writes.len() + ops.len());
        for row in &writes {
            let write = write_from_row(row)?;
            entries.push(QueueEntry {
                seq: write.seq.unwrap_or(i64::MAX),
                library: write.library,
                node: write.node,
                by: write.by,
                made_at: write.staged_at,
                what: Queued::Content(write),
            });
        }
        for row in &ops {
            entries.push(entry_from_op_row(row)?);
        }
        entries.sort_by_key(|entry| entry.seq);
        Ok(entries)
    }

    /// Puts `entry` back in its library's queue exactly as it was read (its place, state, error
    /// and attempts), after a discard withdrew it and could not undo it. A content change takes
    /// its file's revision back too. Whether it went back: a newer save of the same file queued
    /// since keeps its own place, and this one is not put back.
    pub async fn requeue(&self, entry: &QueueEntry) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let done = match &entry.what {
            Queued::Content(w) => {
                let done = sqlx::query(
                    "insert into source_writes \
                         (node_id, library_id, path, sha256, size, revision, base_tag, by_user, \
                          state, error, attempts, next_try_at, flush, first_staged_at, staged_at, \
                          seq, waiting, room) \
                     values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                             $16, $17, $18) \
                     on conflict do nothing",
                )
                .bind(w.node.0)
                .bind(w.library.0)
                .bind(&w.path)
                .bind(w.blob.hex())
                .bind(column(w.blob.size))
                .bind(&w.revision)
                .bind(w.base_tag.as_deref())
                .bind(w.by.0)
                .bind(w.state.as_str())
                .bind(w.error.as_deref())
                .bind(i32::try_from(w.attempts).unwrap_or(i32::MAX))
                .bind(w.next_try_at)
                .bind(w.flush)
                .bind(w.first_staged_at)
                .bind(w.staged_at)
                .bind(entry.seq)
                .bind(w.waiting.as_deref())
                .bind(w.room)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0;
                if done {
                    sqlx::query("update source_items set revision = $2 where node_id = $1")
                        .bind(w.node.0)
                        .bind(&w.revision)
                        .execute(&mut *tx)
                        .await?;
                }
                done
            }
            Queued::Op {
                kind,
                name,
                parent,
                old_name,
                old_parent,
                base_tag,
                state,
                error,
                attempts,
                next_try_at,
            } => {
                sqlx::query(
                    "insert into source_ops \
                         (seq, library_id, node_id, kind, name, parent_id, old_name, \
                          old_parent_id, base_tag, by_user, state, error, attempts, next_try_at, \
                          made_at) \
                     values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
                     on conflict do nothing",
                )
                .bind(entry.seq)
                .bind(entry.library.0)
                .bind(entry.node.0)
                .bind(kind.as_str())
                .bind(name.as_deref())
                .bind(parent.map(|p| p.0))
                .bind(old_name.as_deref())
                .bind(old_parent.map(|p| p.0))
                .bind(base_tag.as_deref())
                .bind(entry.by.0)
                .bind(state.as_str())
                .bind(error.as_deref())
                .bind(i32::try_from(*attempts).unwrap_or(i32::MAX))
                .bind(*next_try_at)
                .bind(entry.made_at)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0
            }
        };
        tx.commit().await?;
        Ok(done)
    }

    /// Whether an entry (of either kind) is still queued at `seq`.
    pub async fn entry_queued(&self, seq: i64) -> Result<bool, DbError> {
        let queued: bool = sqlx::query_scalar(
            "select exists (select 1 from source_writes where seq = $1) \
                 or exists (select 1 from source_ops where seq = $1)",
        )
        .bind(seq)
        .fetch_one(self.pool())
        .await?;
        Ok(queued)
    }

    /// Removes the structure change at `seq`: it was sent. Whether there was one. (A content
    /// entry is finished by [`Db::finish_write`].)
    pub async fn finish_op(&self, seq: i64) -> Result<bool, DbError> {
        let done = sqlx::query("delete from source_ops where seq = $1")
            .bind(seq)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records that sending the entry at `seq` (of either kind) failed with `why` (cut to 300
    /// characters): it is failed, counts the attempt, and stays until a person retries or
    /// discards it.
    pub async fn fail_entry(&self, seq: i64, why: &str) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "update source_ops set state = 'failed', error = $2, attempts = attempts + 1, \
                 next_try_at = null \
             where seq = $1",
        )
        .bind(seq)
        .bind(cut(why))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update source_writes set state = 'failed', error = $2, attempts = attempts + 1, \
                 next_try_at = null, waiting = null \
             where seq = $1",
        )
        .bind(seq)
        .bind(cut(why))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records that the entry at `seq` (of either kind) cannot be sent now, for `why` (cut to
    /// 300 characters), and is tried again at `next_try_at`. It is not an attempt and not an
    /// error: a content entry keeps its reason in `waiting`, a structure change in `error`.
    pub async fn wait_entry(
        &self,
        seq: i64,
        why: &str,
        next_try_at: OffsetDateTime,
    ) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "update source_ops set state = 'waiting', error = $2, next_try_at = $3 \
             where seq = $1",
        )
        .bind(seq)
        .bind(cut(why))
        .bind(next_try_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update source_writes set state = 'waiting', waiting = $2, next_try_at = $3 \
             where seq = $1",
        )
        .bind(seq)
        .bind(cut(why))
        .bind(next_try_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Notes why the content entry at `seq` has not gone out yet (`why`, cut to 300
    /// characters), leaving it as it is otherwise: still due, no attempt counted. A library's
    /// strict setting met by a write notes it, so the entry is written again, not taken as sent,
    /// when the library is back.
    ///
    /// `waiting` so carries two meanings: why a checked-out entry waits, and this guard. A newer
    /// save (restamp) or a person's Retry clears it; that is safe, because the draft then no longer
    /// matches the queued bytes by hash, so it is never adopted as is (it is ShareCraft's own
    /// write after the first staging, so it is sent again, and its strictness checked again).
    pub async fn note_waiting(&self, seq: i64, why: &str) -> Result<(), DbError> {
        sqlx::query("update source_writes set waiting = $2 where seq = $1")
            .bind(seq)
            .bind(cut(why))
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The structure changes of `node` still queued, in order: each one's state and its reason
    /// (why it waits, or why it failed).
    pub async fn queued_ops_of(
        &self,
        node: NodeId,
    ) -> Result<Vec<(EntryState, Option<String>)>, DbError> {
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("select state, error from source_ops where node_id = $1 order by seq")
                .bind(node.0)
                .fetch_all(self.pool())
                .await?;
        rows.into_iter()
            .map(|(state, error)| {
                let state = EntryState::parse(&state)
                    .ok_or_else(|| DbError::new(format!("unknown entry state {state:?}")))?;
                Ok((state, error))
            })
            .collect()
    }

    /// Makes the entries of `node` in `library` due at `now`, as a person's Retry does: a
    /// content entry is scanning again and flushed, a structure change ready, each with its
    /// attempts counted from 0 again; each keeps its last error until it is sent. Whether there
    /// was an entry.
    pub async fn retry_entries(
        &self,
        library: NodeId,
        node: NodeId,
        now: OffsetDateTime,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let ops = sqlx::query(
            "update source_ops set state = 'ready', next_try_at = $3, attempts = 0 \
             where library_id = $1 and node_id = $2",
        )
        .bind(library.0)
        .bind(node.0)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let writes = sqlx::query(
            "update source_writes set state = 'scanning', next_try_at = $3, flush = true, \
                 waiting = null, attempts = 0 \
             where library_id = $1 and node_id = $2 and seq is not null",
        )
        .bind(library.0)
        .bind(node.0)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(ops + writes > 0)
    }

    /// Removes the entries at `seqs`, of either kind, in one transaction, and answers how many
    /// there were. A tracked file whose content entry goes gets a fresh revision (the staged
    /// bytes are withdrawn; its content is SharePoint's again), as [`Db::drop_write`] does.
    pub async fn drop_entries(&self, seqs: &[i64]) -> Result<u64, DbError> {
        let mut tx = self.pool().begin().await?;
        let dropped = drop_entries_with(&mut tx, seqs).await?;
        tx.commit().await?;
        Ok(dropped)
    }

    /// How many entries of `library`'s queue are waiting to be sent (any that is not failed,
    /// as [`Db::pending_counts`] counts what is being saved), and how many have failed.
    pub async fn queue_counts(&self, library: NodeId) -> Result<(u64, u64), DbError> {
        let (waiting, failed): (i64, i64) = sqlx::query_as(
            "select count(*) filter (where state <> 'failed'), \
                    count(*) filter (where state = 'failed') \
             from (select state from source_writes where library_id = $1 and seq is not null \
                   union all \
                   select state from source_ops where library_id = $1) q",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?;
        Ok((count(waiting), count(failed)))
    }

    /// The nodes `library`'s queue is about: every node with an entry, the folders whose
    /// create is still queued, and the SharePoint ids of the items whose delete is queued.
    pub async fn sharepoint_queued_nodes(&self, library: NodeId) -> Result<QueuedNodes, DbError> {
        self.queued_nodes(library).await
    }

    /// The nodes `library`'s queue is about, whatever store it is connected to: every node with
    /// an entry, the folders whose create is still queued, and the store's names (`remote_id`)
    /// of the items whose delete is queued.
    pub async fn queued_nodes(&self, library: NodeId) -> Result<QueuedNodes, DbError> {
        let nodes: Vec<Uuid> = sqlx::query_scalar(
            "select node_id from source_writes where library_id = $1 and seq is not null \
             union select node_id from source_ops where library_id = $1",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        let new_folders: Vec<Uuid> = sqlx::query_scalar(
            "select node_id from source_ops where library_id = $1 and kind = 'folder'",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        let deleted: Vec<String> = sqlx::query_scalar(
            "select i.remote_id from source_ops o \
             join source_items i on i.node_id = o.node_id and i.library_id = o.library_id \
             where o.library_id = $1 and o.kind = 'delete' and i.remote_id is not null",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        Ok(QueuedNodes {
            nodes: nodes.into_iter().map(NodeId).collect(),
            new_folders: new_folders.into_iter().map(NodeId).collect(),
            deleted_remote_ids: deleted.into_iter().collect(),
        })
    }

    /// Records that the folder create at `seq` was sent and SharePoint knows the folder of
    /// `node` as `remote_id`, in one transaction: the folder's tracking row takes the id and the
    /// entry leaves the queue. Whether the entry was still there.
    pub async fn finish_folder_op(
        &self,
        seq: i64,
        node: NodeId,
        remote_id: &str,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("update source_items set remote_id = $2 where node_id = $1")
            .bind(node.0)
            .bind(remote_id)
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query("delete from source_ops where seq = $1")
            .bind(seq)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Forgets the tracking row of `node` once it is purged and no structure change of it is
    /// queued any more: a purge keeps the row of an item whose delete is still queued, so the
    /// delete can name the item in SharePoint (see `after_purge`). Whether a row went.
    pub async fn forget_purged_item(&self, node: NodeId) -> Result<bool, DbError> {
        let done = sqlx::query(
            "delete from source_items i where i.node_id = $1 \
               and exists (select 1 from nodes n where n.id = i.node_id \
                           and n.purged_at is not null) \
               and not exists (select 1 from source_ops o where o.node_id = i.node_id)",
        )
        .bind(node.0)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Holds the structure change at `seq` back until `until`, as it is (still ready, so the
    /// structure changes after it keep waiting for it), with no attempt counted.
    pub async fn defer_op(&self, seq: i64, until: OffsetDateTime) -> Result<(), DbError> {
        sqlx::query("update source_ops set next_try_at = $2 where seq = $1")
            .bind(seq)
            .bind(until)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The nodes deleted with the recycle bin entry `entry` (the entry itself among them), not
    /// purged.
    pub async fn binned_with(&self, entry: NodeId) -> Result<Vec<NodeId>, DbError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select id from nodes where deleted_with = $1 and purged_at is null order by id",
        )
        .bind(entry.0)
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().map(NodeId).collect())
    }

    /// Forgets the SharePoint ids of `nodes`: SharePoint no longer has those items (their
    /// delete was sent), and they are made again as new items.
    pub async fn clear_remote_ids(&self, nodes: &[NodeId]) -> Result<(), DbError> {
        let ids: Vec<Uuid> = nodes.iter().map(|n| n.0).collect();
        sqlx::query("update source_items set remote_id = null where node_id = any($1)")
            .bind(&ids)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Records that SharePoint knows the item of `node` as `remote_id`, once a create was sent.
    pub async fn set_remote_id(&self, node: NodeId, remote_id: &str) -> Result<(), DbError> {
        sqlx::query("update source_items set remote_id = $2 where node_id = $1")
            .bind(node.0)
            .bind(remote_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Takes `library` away for `reason`. Whether it went away just now: from `ok` it does,
    /// starting a spell at `now`; one that is away already keeps its start and takes the new
    /// reason (`false`). A library that is not a queued library (SharePoint, file share,
    /// GitHub) open for writing, or whose writes are blocked, changes nothing (`false`).
    pub async fn set_away(
        &self,
        library: NodeId,
        reason: AwayReason,
        now: OffsetDateTime,
    ) -> Result<bool, DbError> {
        self.set_away_until(library, reason, now, None).await
    }

    /// Takes `library` away for `reason`, as [`Db::set_away`] does, and records `until`, the
    /// store's own "not before" time (GitHub's retry time), or clears it when `None`.
    pub async fn set_away_until(
        &self,
        library: NodeId,
        reason: AwayReason,
        now: OffsetDateTime,
        until: Option<OffsetDateTime>,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let state: Option<String> = sqlx::query_scalar(
            "select write_state from library_sources \
             where library_id = $1 and kind = any($2) and mode = 'read_write' for update",
        )
        .bind(library.0)
        .bind(&QUEUED_KINDS[..])
        .fetch_optional(&mut *tx)
        .await?;
        let newly = match state.as_deref() {
            Some("ok") => {
                sqlx::query(
                    "update library_sources set write_state = 'away', away_since = $3, \
                         away_reason = $2, away_checked_at = null, away_until = $4 \
                     where library_id = $1",
                )
                .bind(library.0)
                .bind(reason.as_str())
                .bind(now)
                .bind(until)
                .execute(&mut *tx)
                .await?;
                true
            }
            Some("away") => {
                sqlx::query(
                    "update library_sources set away_reason = $2, away_until = $3 \
                     where library_id = $1",
                )
                .bind(library.0)
                .bind(reason.as_str())
                .bind(until)
                .execute(&mut *tx)
                .await?;
                false
            }
            _ => false,
        };
        tx.commit().await?;
        Ok(newly)
    }

    /// Brings `library` back: it can be written to again. Whether it was away.
    pub async fn clear_away(&self, library: NodeId) -> Result<bool, DbError> {
        let done = sqlx::query(
            "update library_sources set write_state = 'ok', away_since = null, \
                 away_reason = null, away_checked_at = null, away_until = null \
             where library_id = $1 and write_state = 'away'",
        )
        .bind(library.0)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether `library` is away, since when and why.
    pub async fn away(&self, library: NodeId) -> Result<Option<Away>, DbError> {
        /// Since, reason, last checked, and the store's own retry time.
        type AwayRow = (
            Option<OffsetDateTime>,
            Option<String>,
            Option<OffsetDateTime>,
            Option<OffsetDateTime>,
        );
        let row: Option<AwayRow> = sqlx::query_as(
            "select away_since, away_reason, away_checked_at, away_until from library_sources \
                 where library_id = $1 and write_state = 'away'",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        row.map(|(since, reason, checked_at, until)| {
            let reason = reason.ok_or_else(|| DbError::new("an away library has no reason"))?;
            Ok(Away {
                since: since.ok_or_else(|| DbError::new("an away library has no start"))?,
                reason: AwayReason::parse(&reason)
                    .ok_or_else(|| DbError::new(format!("unknown away reason {reason:?}")))?,
                checked_at,
                until,
            })
        })
        .transpose()
    }

    /// Records that `library`, which is away, was probed at `at`.
    pub async fn note_away_checked(
        &self,
        library: NodeId,
        at: OffsetDateTime,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update library_sources set away_checked_at = $2 \
             where library_id = $1 and write_state = 'away'",
        )
        .bind(library.0)
        .bind(at)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Records the version `v` and answers its revision. Bytes, if given, are pinned in the
    /// cache (their `blobs` row is created if absent). A version that has SharePoint's own id
    /// and is recorded already is updated in place and keeps its revision.
    pub async fn record_version(&self, v: &NewVersion<'_>) -> Result<String, DbError> {
        let mut tx = self.pool().begin().await?;
        let revision = insert_version(&mut tx, v).await?;
        tx.commit().await?;
        Ok(revision)
    }

    /// Makes `listed` (what SharePoint lists for `node` now) the node's listed versions, in
    /// one transaction: a version recorded as listed, holding no bytes, that SharePoint no
    /// longer lists is forgotten; each listed one is recorded as [`Db::record_version`] does.
    /// Versions ShareCraft made itself, and any that hold bytes, stay.
    pub async fn replace_listed_versions(
        &self,
        node: NodeId,
        listed: &[NewVersion<'_>],
    ) -> Result<(), DbError> {
        let ids: Vec<&str> = listed.iter().filter_map(|v| v.graph_version).collect();
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "delete from source_versions \
             where node_id = $1 and reason = 'listed' and sha256 is null \
               and (graph_version is null or graph_version <> all($2))",
        )
        .bind(node.0)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        for version in listed {
            insert_version(&mut tx, version).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The versions of `node`, newest first (by SharePoint's modification time, then by when
    /// they were recorded).
    pub async fn versions_of(&self, node: NodeId) -> Result<Vec<SourceVersion>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {VERSION_COLUMNS} from source_versions where node_id = $1 \
             order by modified_ns desc nulls last, recorded_at desc, id"
        )))
        .bind(node.0)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(version_from_row)
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// The version of `node` with `revision`.
    pub async fn version_by_revision(
        &self,
        node: NodeId,
        revision: &str,
    ) -> Result<Option<SourceVersion>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {VERSION_COLUMNS} from source_versions \
             where node_id = $1 and revision = $2"
        )))
        .bind(node.0)
        .bind(revision)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(version_from_row).transpose()?)
    }

    /// Records that the version `id` now has its bytes, `blob`, which the caller stored; they
    /// are pinned in the cache (their `blobs` row is created if absent), in one transaction. A
    /// version recorded as listed becomes `opened`: someone opened it, and it is kept.
    pub async fn hold_version(
        &self,
        id: Uuid,
        blob: &BlobRef,
        now: OffsetDateTime,
    ) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        upsert_blob(&mut tx, blob).await?;
        pin_row(&mut tx, blob, now).await?;
        sqlx::query(
            "update source_versions set sha256 = $2, \
                 reason = case when reason = 'listed' then 'opened' else reason end \
             where id = $1",
        )
        .bind(id)
        .bind(blob.hex())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Forgets every version of `nodes`; answers how many. Their bytes stay pinned in the
    /// cache, as ordinary cache once nothing keeps them.
    pub async fn drop_versions(&self, nodes: &[NodeId]) -> Result<u64, DbError> {
        let ids: Vec<Uuid> = nodes.iter().map(|n| n.0).collect();
        let done = sqlx::query("delete from source_versions where node_id = any($1)")
            .bind(&ids)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected())
    }

    /// Whether `entry` is in ShareCraft's bin and belongs to a library of a queued kind
    /// (SharePoint, file share, GitHub) that is connected read and write: it is restored by
    /// queueing it as new items in the store, not by the store's own recycle bin.
    pub async fn sharepoint_binned(&self, entry: NodeId) -> Result<bool, DbError> {
        let binned: bool = sqlx::query_scalar(
            "with recursive up as ( \
                 select id, parent_id from nodes where id = $1 \
                 union all \
                 select n.id, n.parent_id from nodes n join up on n.id = up.parent_id) \
             select exists (select 1 from nodes where id = $1 and deleted_at is not null) \
                and exists (select 1 from up join library_sources s on s.library_id = up.id \
                            where s.kind = any($2) and s.mode = 'read_write')",
        )
        .bind(entry.0)
        .bind(&QUEUED_KINDS[..])
        .fetch_one(self.pool())
        .await?;
        Ok(binned)
    }

    /// What `library` holds of its files, and of their versions.
    pub async fn holding(&self, library: NodeId) -> Result<Holding, DbError> {
        let (files, held, bytes, bytes_held): (i64, i64, i64, i64) = sqlx::query_as(
            "select count(*), count(*) filter (where i.content_sha256 is not null), \
                    coalesce(sum(i.size), 0)::bigint, \
                    coalesce(sum(i.size) filter (where i.content_sha256 is not null), 0)::bigint \
             from source_items i join nodes n on n.id = i.node_id \
             where i.library_id = $1 and i.blob_sha is not null and n.deleted_at is null \
               and (i.content_sha256 is not null or i.unavailable is null)",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?;
        let version_bytes: i64 = sqlx::query_scalar(
            "select coalesce(sum(b.size), 0)::bigint \
             from (select distinct v.sha256 from source_versions v \
                   where v.library_id = $1 and v.sha256 is not null \
                     and not exists (select 1 from source_items i \
                                     where i.library_id = $1 and i.content_sha256 = v.sha256)) d \
             join blobs b on b.sha256 = d.sha256",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?;
        Ok(Holding {
            files: count(files),
            files_held: count(held),
            bytes: count(bytes),
            bytes_held: count(bytes_held),
            version_bytes: count(version_bytes),
        })
    }

    /// At most `limit` live files of `library` whose bytes are not held and could be: not
    /// refused, missing or too large, and with no change of ShareCraft's waiting for them.
    pub async fn unheld_files(&self, library: NodeId, limit: i64) -> Result<Vec<NodeId>, DbError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select i.node_id from source_items i join nodes n on n.id = i.node_id \
             where i.library_id = $1 and i.blob_sha is not null and n.deleted_at is null \
               and i.content_sha256 is null and i.unavailable is null \
               and not exists (select 1 from source_writes w where w.node_id = i.node_id) \
             order by i.node_id limit $2",
        )
        .bind(library.0)
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().map(NodeId).collect())
    }

    /// The live SharePoint libraries connected read and write, by id.
    pub async fn read_write_sharepoint_libraries(&self) -> Result<Vec<NodeId>, DbError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select s.library_id from library_sources s join nodes n on n.id = s.library_id \
             where s.kind = 'sharepoint' and s.mode = 'read_write' and n.deleted_at is null \
             order by s.library_id",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().map(NodeId).collect())
    }

    /// The live libraries connected read and write whose changes wait in the queue
    /// (SharePoint, file share, GitHub), by id, each with its kind.
    pub async fn read_write_queued_libraries(&self) -> Result<Vec<(NodeId, SourceKind)>, DbError> {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "select s.library_id, s.kind from library_sources s \
             join nodes n on n.id = s.library_id \
             where s.kind = any($1) and s.mode = 'read_write' and n.deleted_at is null \
             order by s.library_id",
        )
        .bind(&QUEUED_KINDS[..])
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|(id, kind)| {
                let kind = SourceKind::parse(&kind)
                    .ok_or_else(|| DbError::new(format!("unknown source kind {kind:?}")))?;
                Ok((NodeId(id), kind))
            })
            .collect()
    }

    /// The live libraries connected read and write that hold every file on this server
    /// (SharePoint, file share), by id.
    pub async fn read_write_held_libraries(&self) -> Result<Vec<NodeId>, DbError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select s.library_id from library_sources s join nodes n on n.id = s.library_id \
             where s.kind in ('sharepoint', 'share') and s.mode = 'read_write' \
               and n.deleted_at is null \
             order by s.library_id",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().map(NodeId).collect())
    }
}
