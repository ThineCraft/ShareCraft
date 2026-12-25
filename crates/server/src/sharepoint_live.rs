//! Live rooms of read-and-write SharePoint libraries (design section 8). A GridCraft file there
//! co-authors in a live room as in an ordinary library: the room keeps its checkpoints in Git
//! (verification, disputes and recovery unchanged, and internal: History never lists them), and
//! each checkpoint also stages a coalesced write to the library's queue, the last one flushed when
//! the room empties ([`LiveStager`]).
//!
//! Git and the held bytes are kept in step here. Before a room opens, and when an editor loads its
//! base, [`align_base`] commits the held current bytes (the queued write's, else the item's) on
//! top of Git when they differ, so opening never needs SharePoint. A newer SharePoint version with
//! nothing queued for the file is committed on top the same way ([`adopt_outside`], from the
//! holder, and again before each checkpoint): the room's next checkpoint then meets `Stale` and its
//! outside-replacement recovery puts the room's state back on top of it, keeping SharePoint's
//! version as a covered version ([`LiveStager::keep_covered`]).
//!
//! Only bytes Git has never had are adopted. ShareCraft's own write coming back, and an older save
//! of the room left in the item when a stage did not happen, are bytes of the room's own history:
//! they are never taken for a newer version. Git's current bytes are staged again instead, so the
//! queue catches up with the room.
//!
//! One lock ([`AppState::live_aligns`]) is held across each check and commit, and across a
//! checkpoint's commit and its stage, so a check never sees a checkpoint in Git whose write is not
//! queued yet. Reads from SharePoint happen before it is taken.
//!
//! GitHub (D178) shares all of it: a GridCraft file of a read-and-write GitHub library opens in a
//! live room whose checkpoints stage to the GitHub queue the same way. An item's tag is then its
//! Git blob id (Git keeps no times), ShareCraft's own commit coming back is known by the bytes of
//! its last sent version, an outside version is committed under "GitHub" and kept as covered with
//! its blob id and commit, so the next commit names it. The cadence (at most one commit every
//! `github_room_commit_every` while the room is open, at once when it empties) is the sender's
//! (`github_queue`); [`LiveStager::flush`] tells it the room emptied.
//!
//! A read-and-write file share does too: its GridCraft files open in live rooms whose checkpoints
//! stage to the file-share queue, so the room's edits reach the share. An outside version on the
//! share is committed under "File share", and a room's state put back on top of it is staged on
//! no version the share has (`share_queue::COVER_BASE`), so the sender keeps whatever the share
//! has, in the holding folder and in History.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{DocId, NodeId, UserId};
use records::{NewEvent, NewVersion, SourceKind, SourceMode, VersionReason, WriteState};
use revisions::{Author, BlobRef, Checkpoint, Content, Outcome, RevisionId};
use serde_json::Map;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::content::external_error;
use crate::blobs::write_claimed;
use crate::checkpoint::WriteError;
use crate::external::materialise;
use crate::source_write::{QueuedTarget, StageError, StageRequest, Store, stage};
use crate::write_queue::{QueueEvent, QueueKind};

/// The author an outside SharePoint version is committed to Git under.
const SHAREPOINT_AUTHOR: &str = "sharepoint";

/// The author an outside GitHub version is committed to Git under.
const GITHUB_AUTHOR: &str = "github";

/// The author an outside file-share version is committed to Git under.
const SHARE_AUTHOR: &str = "share";

/// The store a queue of `kind` writes to, as a source kind.
fn source_kind(kind: QueueKind) -> SourceKind {
    match kind {
        QueueKind::SharePoint => SourceKind::SharePoint,
        QueueKind::FileShare => SourceKind::Share,
        QueueKind::GitHub => SourceKind::Github,
    }
}

/// Bytes to bring into Git, and the ShareCraft person who saved them (none: SharePoint's).
struct Held {
    blob: BlobRef,
    by: Option<UserId>,
    /// For the item's bytes, what SharePoint says of the item: `None` for a queued write's.
    item: Option<ItemMark>,
}

/// The item as SharePoint last described it: its tag, and the size and modification time the
/// echo check compares with ShareCraft's sent versions. For a GitHub item the tag is its Git blob
/// id and the time 0.
struct ItemMark {
    tag: String,
    size: u64,
    mtime_ns: i64,
    /// The store the item is in.
    kind: SourceKind,
}

/// The Git field naming the item tag a version taken from SharePoint had.
const TAG_FIELD: &str = "sharepoint_tag";

/// The Git field naming the item's modified time (nanoseconds) when that version was taken.
const MTIME_FIELD: &str = "sharepoint_mtime_ns";

/// The bytes the file holds now without asking SharePoint: its queued write's, else the item's
/// when they are in the content store. `None` when they are not held.
async fn held_current(state: &AppState, node: NodeId) -> Result<Option<Held>, String> {
    let db = state.db();
    if let Some(pending) = db.pending_write(node).await.map_err(|e| e.to_string())? {
        return Ok(Some(Held {
            blob: pending.blob,
            by: Some(pending.by),
            item: None,
        }));
    }
    let Some(item) = db.external_item(node).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let Some(sha256) = item.sha256 else {
        return Ok(None);
    };
    let blob = BlobRef {
        sha256,
        size: item.size,
    };
    Ok(state.blobs().hold_stored(blob).await.map(|_| Held {
        blob,
        by: None,
        item: Some(ItemMark {
            tag: item.tag.clone(),
            size: item.size,
            mtime_ns: item.mtime_ns,
            kind: item.kind,
        }),
    }))
}

/// The content-store blob of the bytes a connected library's file holds now, as
/// [`held_current`] finds them (its queued write, else the item), without asking the library.
/// `None` when they are not held.
pub(crate) async fn held_current_blob(
    state: &AppState,
    node: NodeId,
) -> Result<Option<BlobRef>, String> {
    Ok(held_current(state, node).await?.map(|held| held.blob))
}

/// Reads the file from SharePoint when nothing of it is held, before any lock is taken. A read
/// that fails is answered to the caller who needs it; the others go on without.
async fn fetch_unheld(
    state: &AppState,
    node: NodeId,
) -> Result<(), crate::external::ExternalError> {
    let unheld = matches!(held_current(state, node).await, Ok(None));
    if unheld {
        materialise(state, node).await?;
    }
    Ok(())
}

/// Git's current revision of `doc` and its bytes.
async fn git_current(
    state: &AppState,
    doc: DocId,
) -> Result<Option<(RevisionId, Option<BlobRef>)>, String> {
    let store = Arc::clone(state.checkpointer());
    let stored = tokio::task::spawn_blocking(move || store.load(doc))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(stored.map(|stored| {
        let blob = match stored.content {
            Content::Blob(blob) => Some(blob),
            Content::Inline(_) => None,
        };
        (stored.revision, blob)
    }))
}

/// Whether any revision of `doc` in Git holds `sha256`: bytes of the room's own history, such as
/// ShareCraft's own write coming back.
async fn known_to_git(state: &AppState, doc: DocId, sha256: [u8; 32]) -> Result<bool, String> {
    let store = Arc::clone(state.checkpointer());
    let history = tokio::task::spawn_blocking(move || store.history(doc))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(history
        .iter()
        .any(|info| info.blob.is_some_and(|blob| blob.sha256 == sha256)))
}

/// The ShareCraft person credited first on `doc`'s current Git revision.
async fn git_author(state: &AppState, doc: DocId) -> Result<Option<UserId>, String> {
    let Some((revision, _)) = git_current(state, doc).await? else {
        return Ok(None);
    };
    let store = Arc::clone(state.checkpointer());
    let info = tokio::task::spawn_blocking(move || store.describe(doc, &revision))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(info.and_then(|info| {
        info.authors
            .iter()
            .find_map(|author| Uuid::parse_str(&author.id).ok())
            .map(UserId)
    }))
}

/// What to do with held bytes that differ from Git's current ones.
enum Step {
    /// Already Git's current bytes.
    Done,
    /// Commit them on top.
    Commit,
    /// Bytes of the room's own history left in the item: Git's current bytes are queued again.
    Restage,
}

/// Compares `held` with Git; with `only_after_git`, a file Git has no revision of is left alone.
async fn step_for(
    state: &AppState,
    doc: DocId,
    held: &Held,
    only_after_git: bool,
) -> Result<Step, String> {
    match git_current(state, doc).await? {
        Some((_, Some(blob))) if blob.sha256 == held.blob.sha256 => Ok(Step::Done),
        None if only_after_git => Ok(Step::Done),
        None => Ok(Step::Commit),
        Some(_) => match &held.item {
            // A queued write the room's history holds is an older save of the room.
            None if known_to_git(state, doc, held.blob.sha256).await? => Ok(Step::Restage),
            None => Ok(Step::Commit),
            // An item SharePoint has not changed since: nothing new to take in.
            Some(mark) if unchanged_item(state, doc, mark, held.blob.sha256).await? => {
                Ok(Step::Restage)
            }
            Some(_) => Ok(Step::Commit),
        },
    }
}

/// Whether the item is as it was when the room's history last took it in, judged by what
/// SharePoint says of it, never by its bytes: ShareCraft's own last sent write (its size and
/// modification time, as the echo check compares), or the last version taken from SharePoint
/// (the tag recorded on the newest Git revision the room did not write). A new tag with nothing
/// queued is a change made in SharePoint, even back to bytes the room had before.
///
/// A GitHub item keeps no times: its own last sent version is known by its bytes (`sha256`, the
/// item's held bytes), which the landed commit made the item's.
async fn unchanged_item(
    state: &AppState,
    doc: DocId,
    mark: &ItemMark,
    sha256: [u8; 32],
) -> Result<bool, String> {
    let versions = state
        .db()
        .versions_of(NodeId(doc.0))
        .await
        .map_err(|e| e.to_string())?;
    let last_sent = versions
        .iter()
        .filter(|version| version.reason == VersionReason::Sent)
        .max_by_key(|version| version.recorded_at);
    if last_sent.is_some_and(|sent| {
        if mark.kind == SourceKind::Github {
            sent.sha256 == Some(sha256)
        } else {
            sent.size == mark.size && sent.modified_ns == Some(mark.mtime_ns)
        }
    }) {
        return Ok(true);
    }
    let store = Arc::clone(state.checkpointer());
    let history = tokio::task::spawn_blocking(move || store.history(doc))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    // A tag alone is not enough: a restore in SharePoint can give back an older version's tag
    // (Graph's tag follows the content), so the item's modified time must match as well.
    let taken = history
        .iter()
        .rev()
        .find(|info| !crate::live_store::written_by_room(info));
    Ok(taken.is_some_and(|info| match info.fields.get(TAG_FIELD) {
        Some(tag) => {
            tag.as_str() == Some(mark.tag.as_str())
                && info
                    .fields
                    .get(MTIME_FIELD)
                    .and_then(serde_json::Value::as_i64)
                    == Some(mark.mtime_ns)
        }
        // A GitHub file's revision mirrored while the library was read-only names no tag. Its
        // tag would be the Git blob id, which follows the bytes: the same bytes are the same
        // item. (An outside change on GitHub is taken in by the sync itself, see
        // [`adopt_outside_change_locked`].)
        None => {
            mark.kind == SourceKind::Github && info.blob.is_some_and(|blob| blob.sha256 == sha256)
        }
    }))
}

/// Commits `held` on top of Git's current revision of `doc`. The caller holds
/// [`AppState::live_aligns`].
async fn commit_on_top(state: &AppState, doc: DocId, held: &Held) -> Result<(), String> {
    let base = git_current(state, doc).await?.map(|(revision, _)| revision);
    let db = state.db();
    let name = db
        .document(doc)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("document {} has no record", doc.0))?
        .name;
    let author = match held.by {
        Some(user) => {
            let name = db
                .user(user)
                .await
                .map_err(|e| e.to_string())?
                .map(|user| user.name)
                .unwrap_or_default();
            Author {
                id: user.0.to_string(),
                name: crate::room::credited_name(&name),
            }
        }
        None if held
            .item
            .as_ref()
            .is_some_and(|mark| mark.kind == SourceKind::Github) =>
        {
            Author {
                id: GITHUB_AUTHOR.to_owned(),
                name: "GitHub".to_owned(),
            }
        }
        None if held
            .item
            .as_ref()
            .is_some_and(|mark| mark.kind == SourceKind::Share) =>
        {
            Author {
                id: SHARE_AUTHOR.to_owned(),
                name: "File share".to_owned(),
            }
        }
        None => Author {
            id: SHAREPOINT_AUTHOR.to_owned(),
            name: "SharePoint".to_owned(),
        },
    };
    let blob = held.blob;
    let store = Arc::clone(state.checkpointer());
    let commit_base = base.clone();
    // A version taken from SharePoint names the item's tag, so a later check can tell whether
    // SharePoint changed the item since (see `unchanged_item`).
    let mut fields = Map::new();
    if let Some(mark) = &held.item {
        fields.insert(
            TAG_FIELD.to_owned(),
            serde_json::Value::from(mark.tag.clone()),
        );
        fields.insert(
            MTIME_FIELD.to_owned(),
            serde_json::Value::from(mark.mtime_ns),
        );
    }
    let outcome = write_claimed(
        state.blobs(),
        Some(db),
        Arc::clone(&store),
        doc,
        blob,
        records::Origin::EditorSave,
        move |store| {
            store.write(&Checkpoint {
                doc,
                file_name: &name,
                blob,
                base: commit_base.as_ref(),
                authors: std::slice::from_ref(&author),
                fields: &fields,
            })
        },
    )
    .await;
    let revision = match outcome {
        Ok(Outcome::Written(revision)) => revision,
        Ok(Outcome::Unchanged(_)) => return Ok(()),
        Err(WriteError::Stale { .. }) => {
            return Err("Git moved on while the held bytes were stored".to_owned());
        }
        Err(WriteError::Failed(error)) => return Err(error),
    };
    if let Err(error) = crate::projection::record(&store, db, doc, base.as_ref(), &revision).await {
        eprintln!(
            "sharecraft-server: revision {revision} of document {} is saved but could not be \
             recorded in the database: {error}",
            doc.0
        );
    }
    Ok(())
}

/// Brings Git and the queue (of `kind`) in step for `held`, under the lock.
async fn bring_in_step(
    state: &AppState,
    doc: DocId,
    held: &Held,
    only_after_git: bool,
    kind: QueueKind,
) -> Result<(), String> {
    match step_for(state, doc, held, only_after_git).await? {
        Step::Done => Ok(()),
        Step::Commit => {
            commit_on_top(state, doc, held).await?;
            if held.item.is_some() {
                eprintln!(
                    "sharecraft-server: a newer {} version of document {} was taken into its \
                     live history",
                    kind.store_name(),
                    doc.0
                );
            }
            Ok(())
        }
        // A stage that fails is answered: the caller keeps it to try again (see
        // [`LiveStager::flush`]).
        Step::Restage => {
            LiveStager::new(state.clone(), kind)
                .stage_git(doc, None, false)
                .await
        }
    }
}

/// Before a live room of `doc` opens, and when an editor loads its base: when Git's current bytes
/// are not the held current bytes (the queued write's, else the item's), the held bytes are
/// committed on top, so the room opens on them without asking SharePoint. Bytes not held yet are
/// read first (`external::materialise`). Item bytes of the room's own history are not committed:
/// Git's current bytes are queued again instead.
///
/// A file of a read-and-write GitHub library (`kind`) added on GitHub since the switch has its
/// content held first, from its mirrored revision, as the switch holds every file's.
///
/// # Errors
/// What a read of the file answers when its bytes are not held and cannot be read (SharePoint
/// away: the usual offline answer), and `503 unavailable` when Git or the records fail.
pub(crate) async fn align_base(
    state: &AppState,
    doc: DocId,
    kind: QueueKind,
) -> Result<(), ApiError> {
    let node = NodeId(doc.0);
    if kind == QueueKind::GitHub
        && let Some(library) = state
            .db()
            .source_library_of(node)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
    {
        crate::github_switch::hold_contents(state, library).await?;
    }
    fetch_unheld(state, node)
        .await
        .map_err(|error| external_error(error, source_kind(kind)))?;
    let _aligned = state.live_aligns().lock().await;
    let Some(held) = held_current(state, node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok(());
    };
    bring_in_step(state, doc, &held, false, kind)
        .await
        .map_err(|e| ApiError::unavailable(&e))
}

/// The holder has just held SharePoint's current version of `doc`: with nothing queued for the
/// file, a version SharePoint changed to is committed on top of Git (for a file a live room has
/// stored in Git), and the room's next checkpoint meets it as an outside replacement. With a
/// write queued nothing is adopted: the queue covers SharePoint's version when it sends (design
/// section 7). ShareCraft's own write coming back is never adopted (see `unchanged_item`). A
/// failure is logged: the next room open or checkpoint looks again.
///
/// The GitHub sync calls it too (`kind` GitHub) when it takes an outside commit's version of a
/// file whose live room is open and has nothing queued (D180).
pub(crate) async fn adopt_outside(state: &AppState, doc: DocId, kind: QueueKind) {
    let _aligned = state.live_aligns().lock().await;
    if let Err(error) = adopt_locked(state, doc, kind).await {
        eprintln!(
            "sharecraft-server: a newer {} version of document {} was not taken into its live \
             history yet: {error}",
            kind.store_name(),
            doc.0
        );
    }
}

/// The GitHub sync has just taken an outside commit's version of `doc` (a file whose live room is
/// open and has nothing queued, D180): the item's held bytes are committed on top of Git when
/// they are not Git's current ones. The sync knows the change is GitHub's, so it is never taken
/// for bytes of the room's own history, also when GitHub went back to bytes the room had before.
/// A failure is logged: the room's next checkpoint looks again. The caller holds
/// [`AppState::live_aligns`], across its look at the queue too.
pub(crate) async fn adopt_outside_change_locked(state: &AppState, doc: DocId) {
    let adopted = async {
        let Some(held) = held_current(state, NodeId(doc.0)).await? else {
            return Ok(());
        };
        if held.item.is_none() {
            return Ok(());
        }
        match git_current(state, doc).await? {
            Some((_, Some(blob))) if blob.sha256 == held.blob.sha256 => Ok(()),
            None => Ok(()),
            Some(_) => commit_on_top(state, doc, &held).await,
        }
    };
    if let Err(error) = adopted.await {
        eprintln!(
            "sharecraft-server: a newer GitHub version of document {} was not taken into its live \
             history yet: {error}",
            doc.0
        );
    }
}

/// Before a room's last save is flushed, under the lock: a queued write older than the room's
/// history (a stage was missed) has Git's current bytes queued again; otherwise as
/// [`adopt_locked`].
async fn in_step_locked(state: &AppState, doc: DocId, kind: QueueKind) -> Result<(), String> {
    match held_current(state, NodeId(doc.0)).await? {
        Some(held) => bring_in_step(state, doc, &held, true, kind).await,
        None => Ok(()),
    }
}

/// [`adopt_outside`] under the lock, for the item's held bytes.
async fn adopt_locked(state: &AppState, doc: DocId, kind: QueueKind) -> Result<(), String> {
    let Some(held) = held_current(state, NodeId(doc.0)).await? else {
        return Ok(());
    };
    // A queued write: the queue covers SharePoint's version when it sends.
    if held.item.is_none() {
        return Ok(());
    }
    bring_in_step(state, doc, &held, true, kind).await
}

/// Whether a live room on `doc` is open, also one nobody is in any more that waits out its grace.
pub(crate) fn live_room_open(state: &AppState, doc: DocId) -> bool {
    state.rooms().live_link(doc).is_some()
}

/// Test hook: the files whose live stages fail, as the records failing would.
static STAGES_FAIL: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// While `fails`, every live stage of `node` fails as if the records refused it (tests only).
#[doc(hidden)]
pub fn fail_live_stages_for_tests(node: NodeId, fails: bool) {
    let mut set = STAGES_FAIL.lock().unwrap_or_else(PoisonError::into_inner);
    if fails {
        set.insert(node.0);
    } else {
        set.remove(&node.0);
    }
}

/// The write worker's turn over the files whose live room closed with checkpoints in Git that the
/// queue did not take (`live_unstaged`, noted by [`LiveStager::flush`]): once no room is open on
/// one, Git's current bytes are queued for its library, flushed as a room's last save is, and the
/// note is forgotten. One that still cannot be queued (the store's writes blocked, the records
/// failing) keeps its note for the next turn. A library no longer read and write has nothing to
/// queue to.
pub(crate) async fn retry_unstaged(state: &AppState) {
    let db = state.db();
    let nodes = match db.live_unstaged().await {
        Ok(nodes) => nodes,
        Err(e) => {
            eprintln!("sharecraft-server: cannot list the live checkpoints to queue: {e}");
            return;
        }
    };
    for node in nodes {
        let doc = DocId(node.0);
        // An open room queues its own, when it empties.
        if live_room_open(state, doc) {
            continue;
        }
        let kind = match db.source_library_of(node).await {
            Ok(Some(library)) => match db.source_of(library).await {
                Ok(Some((config, _))) if config.mode == SourceMode::ReadWrite => {
                    QueueKind::of(config.kind)
                }
                Ok(_) => None,
                Err(e) => {
                    eprintln!("sharecraft-server: cannot read a live file's library: {e}");
                    continue;
                }
            },
            Ok(None) => None,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a live file's library: {e}");
                continue;
            }
        };
        let queued = match kind {
            Some(kind) => {
                let _in_step = state.live_aligns().lock().await;
                in_step_locked(state, doc, kind).await
            }
            None => Ok(()),
        };
        match queued {
            Ok(()) => {
                if let Err(e) = db.clear_live_unstaged(node).await {
                    eprintln!("sharecraft-server: cannot forget a queued live checkpoint: {e}");
                }
                match db.flush_write(node, OffsetDateTime::now_utc()).await {
                    Ok(true) => state.writes().wake(),
                    Ok(false) => {}
                    Err(e) => eprintln!(
                        "sharecraft-server: a closed live room's last save waits the usual time: {e}"
                    ),
                }
            }
            Err(error) => eprintln!(
                "sharecraft-server: a closed live room's last checkpoint of document {} is not \
                 queued yet; it is tried again at the next turn: {error}",
                doc.0
            ),
        }
    }
}

/// Discard of `doc`'s queued save (design section 6), once the save is withdrawn: the file shows
/// SharePoint's bytes again, and they must stay. Under the lock that keeps Git and the queue in
/// step:
/// - refused while a live room on the file is open: its next checkpoint would queue the
///   discarded bytes again;
/// - for a file a live room has kept a history of, the item's held bytes are committed on top of
///   Git as SharePoint's, naming the item's tag and modified time. Git's current bytes are
///   otherwise the discarded ones, and with the item unchanged since [`align_base`] (any open or
///   live-base read) would take them for a missed stage and queue them again.
///
/// Nothing is done when the item's bytes are not held (SharePoint changed the file since: the
/// next open takes its version in as newer), or when a newer save is queued meanwhile.
///
/// # Errors
/// `409 sharepoint_room_open` while a live room on the file is open; `503` when Git or the
/// records fail.
pub(crate) async fn after_discard(state: &AppState, doc: DocId) -> Result<(), ApiError> {
    let unavailable = |e: String| ApiError::unavailable(&e);
    let _aligned = state.live_aligns().lock().await;
    if live_room_open(state, doc) {
        return Err(ApiError::SharePointFileOpen);
    }
    let Some((_, current)) = git_current(state, doc).await.map_err(unavailable)? else {
        return Ok(());
    };
    let Some(held) = held_current(state, NodeId(doc.0))
        .await
        .map_err(unavailable)?
    else {
        return Ok(());
    };
    if held.item.is_none() || current.map(|blob| blob.sha256) == Some(held.blob.sha256) {
        return Ok(());
    }
    commit_on_top(state, doc, &held).await.map_err(unavailable)
}

/// History's restore (design section 9): `blob`, the bytes of an older version of `doc` (a file of
/// the read-and-write SharePoint library `library`), restored by `by`, is queued as a new save,
/// flushed so it goes as soon as the library takes it. Answers the file's new revision.
///
/// Under the lock that keeps Git and the queue in step:
/// - refused while a live room on the file is open: the room's next checkpoint would go on top
///   of the restored bytes, and its stage would replace the restore in the queue;
/// - for a file a live room has kept a history of, the bytes are first committed on top of Git,
///   credited to `by`. Restored bytes are usually bytes of the room's own history, which
///   [`align_base`] would otherwise take for a missed stage and queue Git's current bytes over.
///   Committed first, a failed stage leaves Git ahead of the queue, which the next open, check
///   or emptying of a room queues again.
///
/// # Errors
/// `409 sharepoint_room_open` while a room on the file is open; `409 source_write_blocked`, `413` and
/// `503` as a save's stage is refused.
pub(crate) async fn restore_version(
    state: &AppState,
    doc: DocId,
    library: NodeId,
    blob: BlobRef,
    by: UserId,
) -> Result<String, ApiError> {
    let node = NodeId(doc.0);
    let unavailable = |e: String| ApiError::unavailable(&e);
    let _aligned = state.live_aligns().lock().await;
    // Any open room, live or not, holds the file's old bytes, and its next save would
    // conflict with the restored ones; restore waits until the room has closed. A file session
    // nobody is in any more (waiting out its grace) is ended now instead.
    if state.rooms().open_documents().contains(&doc) && !state.rooms().end_empty_file(doc).await {
        return Err(ApiError::SharePointFileOpen);
    }
    if let Some((_, current)) = git_current(state, doc).await.map_err(unavailable)?
        && current.map(|c| c.sha256) != Some(blob.sha256)
    {
        let held = Held {
            blob,
            by: Some(by),
            item: None,
        };
        commit_on_top(state, doc, &held)
            .await
            .map_err(unavailable)?;
    }
    let db = state.db();
    let pending = db
        .pending_write(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let item = db
        .external_item(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let path = match (&pending, &item) {
        (Some(pending), _) => pending.path.clone(),
        (None, Some(item)) => item.repository_path.clone(),
        (None, None) => return Err(ApiError::NotFound),
    };
    // The tag the restore is made on, as a live room's stage names it: none for an item
    // SharePoint changed that ShareCraft has not fetched, so the queue keeps that version first.
    let base_tag = item
        .as_ref()
        .filter(|item| pending.is_some() || item.sha256.is_some())
        .map(|item| item.tag.clone());
    stage(
        state,
        &StageRequest {
            library,
            node,
            path: &path,
            blob,
            base_tag: base_tag.as_deref(),
            seen_revision: None,
            by,
            flush: true,
            room: false,
        },
    )
    .await
    .map_err(|e| match e {
        StageError::Blocked => ApiError::SourceWriteBlocked,
        StageError::TooLarge => ApiError::TooLarge,
        StageError::LfsPath => ApiError::GithubLfsPath,
        StageError::Failed => ApiError::Unavailable,
    })
}

/// How a live room of a read-and-write SharePoint or GitHub file queues its saves: each
/// checkpoint (and major write) stages its bytes as a coalesced write, and the last is flushed
/// when the room empties. Held by the room's `LiveDb`.
#[derive(Clone)]
pub(crate) struct LiveStager {
    state: AppState,
    /// The queue the room's file saves to.
    kind: QueueKind,
}

impl LiveStager {
    pub(crate) fn new(state: AppState, kind: QueueKind) -> Self {
        Self { state, kind }
    }

    /// Takes the lock a checkpoint's commit and stage are made under, after taking a newer held
    /// SharePoint version into Git (see [`adopt_outside`]), so the commit meets it as stale. An
    /// item SharePoint changed and ShareCraft has not fetched yet is fetched first, before the
    /// lock, so a checkpoint never goes out on top of a version ShareCraft has not seen; when it
    /// cannot be read (away), the checkpoint goes on, and the queue keeps SharePoint's version
    /// when it sends (see [`Self::staged`]).
    ///
    /// # Errors
    /// Why a stage of `blob` would be refused (too large, library blocked or no longer read and
    /// write): the checkpoint is then not stored, and the room keeps its changes unsaved.
    pub(crate) async fn before_write(
        &self,
        doc: DocId,
        blob: Option<BlobRef>,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        if let Some(blob) = blob {
            self.check(doc, blob).await?;
        }
        let _ = fetch_unheld(&self.state, NodeId(doc.0)).await;
        let guard = self.state.live_aligns().lock().await;
        if let Err(error) = adopt_locked(&self.state, doc, self.kind).await {
            eprintln!(
                "sharecraft-server: a live checkpoint of document {} could not check for a newer \
                 {} version: {error}",
                doc.0,
                self.kind.store_name()
            );
        }
        Ok(guard)
    }

    /// What `source_write::stage` would refuse `blob` for, asked before anything is committed:
    /// a library no longer read and write of the room's kind, blocked writes, a file over the
    /// kind's limit (for GitHub 50 MiB, D177) and a GitHub file stored with Git LFS.
    async fn check(&self, doc: DocId, blob: BlobRef) -> Result<(), String> {
        let db = self.state.db();
        let node = NodeId(doc.0);
        let unavailable = |e: records::DbError| e.to_string();
        let Some(library) = db.source_library_of(node).await.map_err(unavailable)? else {
            return Err("the file is not in a connected library".to_owned());
        };
        match db.source_of(library).await.map_err(unavailable)? {
            Some((config, _))
                if QueueKind::of(config.kind) == Some(self.kind)
                    && config.mode == SourceMode::ReadWrite => {}
            _ => return Err("the library does not take changes".to_owned()),
        }
        if let Some((WriteState::Blocked, _)) =
            db.write_state(library).await.map_err(unavailable)?
        {
            return Err("the library's writes are blocked".to_owned());
        }
        let limit = crate::source_write::write_limit(
            &self.state,
            &Store::Queued(QueuedTarget {
                library,
                kind: self.kind,
            }),
        )
        .await
        .map_err(unavailable)?;
        if blob.size > limit {
            return Err(format!(
                "the file is too large for {}",
                self.kind.store_name()
            ));
        }
        if self.kind == QueueKind::GitHub
            && crate::github_queue::lfs_file(db, node)
                .await
                .map_err(unavailable)?
        {
            return Err(crate::github_queue::LFS_SENTENCE.to_owned());
        }
        Ok(())
    }

    /// After a checkpoint or major write, whatever its outcome: Git's current bytes of `doc`,
    /// saved by `by`, are staged for the store as a normal coalesced write; nothing when the file
    /// already holds those bytes. A write that stored nothing leaves bytes already queued or
    /// held, and a stale one the store's own: neither is staged again.
    pub(crate) async fn stage_git_current(&self, doc: DocId, by: Option<UserId>) {
        self.stage_git_current_covering(doc, by, false).await;
    }

    /// [`Self::stage_git_current`]; with `cover`, the stage keeps the store's current version
    /// when it is sent (see [`Self::keep_covered`]).
    pub(crate) async fn stage_git_current_covering(
        &self,
        doc: DocId,
        by: Option<UserId>,
        cover: bool,
    ) {
        if let Err(error) = self.stage_git(doc, by, cover).await {
            self.stage_failed(doc, &error);
        }
    }

    /// Stages Git's current bytes of `doc` (see [`Self::stage_git_current_covering`]), answering
    /// why it could not.
    async fn stage_git(&self, doc: DocId, by: Option<UserId>, cover: bool) -> Result<(), String> {
        match git_current(&self.state, doc).await? {
            Some((_, Some(blob))) => self.stage_now(doc, blob, by, cover).await,
            _ => Ok(()),
        }
    }

    /// A stage that failed is recorded as `sharepoint.write_failed` (`share.`, `github.`) on the
    /// file: the bytes stay in Git, and the next checkpoint, open or emptying of the room stages
    /// them again.
    fn stage_failed(&self, doc: DocId, error: &str) {
        eprintln!(
            "sharecraft-server: a live checkpoint of document {} was not queued for {}; it is \
             queued again at the next checkpoint or when the room empties: {error}",
            doc.0,
            self.kind.store_name()
        );
        self.state.events().emit(NewEvent {
            kind: match self.kind {
                QueueKind::SharePoint => "sharepoint.write_failed",
                QueueKind::FileShare => "share.write_failed",
                QueueKind::GitHub => "github.write_failed",
            },
            actor: None,
            subject: None,
            document: Some(doc),
            node: Some(NodeId(doc.0)),
            detail: serde_json::json!({ "reason": "not_queued" }),
        });
    }

    async fn stage_now(
        &self,
        doc: DocId,
        blob: BlobRef,
        by: Option<UserId>,
        cover: bool,
    ) -> Result<(), String> {
        let state = &self.state;
        let db = state.db();
        let node = NodeId(doc.0);
        if STAGES_FAIL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&node.0)
        {
            return Err("the stage failed (test)".to_owned());
        }
        let pending = db.pending_write(node).await.map_err(|e| e.to_string())?;
        let item = db.external_item(node).await.map_err(|e| e.to_string())?;
        let (library, path, current) = match (&pending, &item) {
            (Some(pending), _) => (
                pending.library,
                pending.path.clone(),
                Some(pending.blob.sha256),
            ),
            (None, Some(item)) => (item.library, item.repository_path.clone(), item.sha256),
            (None, None) => return Err("the file is not in a connected library".to_owned()),
        };
        if current == Some(blob.sha256) {
            return Ok(());
        }
        let by = match (by, &pending) {
            (Some(by), _) => by,
            (None, Some(pending)) => pending.by,
            (None, None) => git_author(state, doc)
                .await?
                .ok_or_else(|| "no one to credit with the save".to_owned())?,
        };
        // The tag the bytes were made on. An item SharePoint changed and ShareCraft has not
        // fetched yet (nothing queued, no bytes held) names none, so the queue keeps whatever
        // SharePoint has before writing over it (design section 7).
        let mut base_tag = item
            .as_ref()
            .filter(|item| pending.is_some() || item.sha256.is_some())
            .map(|item| item.tag.clone());
        // A file share's version the room went back on top of is kept by the sender, in the
        // holding folder and in History, as any version a write covers: the new save is based on
        // no version the share has.
        if cover && self.kind == QueueKind::FileShare && pending.is_none() && base_tag.is_some() {
            base_tag = Some(crate::share_queue::COVER_BASE.to_owned());
        }
        stage(
            state,
            &StageRequest {
                library,
                node,
                path: &path,
                blob,
                base_tag: base_tag.as_deref(),
                seen_revision: None,
                by,
                flush: false,
                room: true,
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
    }

    /// The room's state went back on top of SharePoint's newer version `covered` (outside-
    /// replacement recovery): SharePoint's version is kept as a covered version of the file, held
    /// like any other, and `sharepoint.covered` recorded, before the room's state is written over
    /// it (design sections 7 and 8).
    ///
    /// A GitHub version (D180) is labelled with the item's Git blob id and the commit the library
    /// last synced, so the commit that goes on top names it ("replaces the version from
    /// a1b2c3d"), and is kept once: the sync may have kept it already.
    ///
    /// A file share's version is left to the queue's sender, which keeps what a write covers in
    /// the share's holding folder and in History (`share.covered`): answers `true`, and the stage
    /// that follows must then be made with `cover` (see [`Self::stage_git_current_covering`]).
    pub(crate) async fn keep_covered(&self, doc: DocId, covered: BlobRef) -> bool {
        if self.kind == QueueKind::FileShare {
            return true;
        }
        self.keep_covered_here(doc, covered).await;
        false
    }

    async fn keep_covered_here(&self, doc: DocId, covered: BlobRef) {
        let state = &self.state;
        let node = NodeId(doc.0);
        let store = self.kind.store_name();
        let item = match state.db().external_item(node).await {
            Ok(Some(item)) => item,
            Ok(None) => return,
            Err(e) => {
                eprintln!("sharecraft-server: a covered {store} version could not be kept: {e}");
                return;
            }
        };
        let github = self.kind == QueueKind::GitHub;
        let commit = if github {
            match state.db().source_of(item.library).await {
                Ok(found) => found.and_then(|(_, status)| status.last_commit),
                Err(e) => {
                    eprintln!("sharecraft-server: a covered GitHub version could not be kept: {e}");
                    return;
                }
            }
        } else {
            None
        };
        if github {
            match state.db().versions_of(node).await {
                Ok(versions) => {
                    // Kept once since the file's last version sent: bytes covered before that
                    // (GitHub went back to them) are a new outside change, kept again.
                    if crate::github_queue::covered_since_sent(&versions).any(|v| {
                        v.label.as_deref() == Some(item.tag.as_str())
                            || v.sha256 == Some(covered.sha256)
                    }) {
                        return;
                    }
                }
                Err(e) => {
                    eprintln!("sharecraft-server: a covered GitHub version could not be kept: {e}");
                    return;
                }
            }
        }
        let version = NewVersion {
            library: item.library,
            node,
            graph_version: commit.as_deref(),
            label: github.then_some(item.tag.as_str()),
            size: covered.size,
            modified_ns: (!github).then_some(item.mtime_ns),
            modified_by: None,
            by_user: None,
            blob: Some(covered),
            reason: VersionReason::Covered,
            covered: true,
            now: OffsetDateTime::now_utc(),
        };
        if let Err(e) = state.db().record_version(&version).await {
            eprintln!("sharecraft-server: a covered {store} version could not be kept: {e}");
            return;
        }
        let detail = if github {
            serde_json::json!({ "path": item.repository_path, "commit": commit })
        } else {
            serde_json::json!({
                "library": item.library.0.to_string(),
                "size": covered.size,
            })
        };
        state.events().emit(NewEvent {
            kind: self.kind.event(QueueEvent::Covered),
            actor: None,
            subject: None,
            document: Some(doc),
            node: Some(if github { item.library } else { node }),
            detail,
        });
    }

    /// The room emptied: Git's current bytes are queued if a stage was missed, and the last save
    /// is not held back by the coalescing wait. A GitHub room's last save is committed at the
    /// sender's next turn, whatever the room cadence and the quiet time (D178).
    ///
    /// When Git's bytes cannot be queued now, the file is noted (`live_unstaged`) before the room
    /// goes: the write worker queues them once no room is open on it ([`retry_unstaged`]).
    pub(crate) async fn flush(&self, doc: DocId) {
        {
            // Item bytes of the room's own history (a stage was missed) have Git's current
            // bytes queued again; a newer SharePoint version is taken into Git as on any check.
            let _in_step = self.state.live_aligns().lock().await;
            if let Err(error) = in_step_locked(&self.state, doc, self.kind).await {
                self.stage_failed(doc, &error);
                if let Err(e) = self
                    .state
                    .db()
                    .note_live_unstaged(NodeId(doc.0), OffsetDateTime::now_utc())
                    .await
                {
                    eprintln!(
                        "sharecraft-server: a closed live room's last checkpoint of document {} \
                         is in Git only and could not be noted to queue later; it is queued when \
                         the file next opens: {e}",
                        doc.0
                    );
                }
            }
        }
        if self.kind == QueueKind::GitHub {
            crate::github_queue::room_left(NodeId(doc.0));
        }
        match self
            .state
            .db()
            .flush_write(NodeId(doc.0), OffsetDateTime::now_utc())
            .await
        {
            Ok(true) => self.state.writes().wake(),
            Ok(false) => {}
            Err(e) => eprintln!(
                "sharecraft-server: the last save of an emptied live room was not flushed; it is \
                 written after the usual wait: {e}"
            ),
        }
    }
}
