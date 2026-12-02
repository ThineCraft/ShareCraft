//! The fence around a move between libraries (`move_across`): a copy, then a delete of the
//! original. What the copy read must be what the delete removes, or the difference is lost; and
//! what the copy made is taken back only as it was made, or an edit made to it is lost.
//!
//! **The origin.** Before anything is copied, a move is refused (`409 move_item_busy`) while a
//! file in what is moved is open in a room (a live room, a text room or a file session), has
//! live edits after its last saved checkpoint, or has a save waiting to be written to its
//! bucket or SharePoint queue. Then a mark is taken of every item in it ([`MoveFence`]): its
//! place and name, and of each file its stored revision, its live log's head and the tag its
//! store gave it. The marks are compared again just before the original is deleted (under the
//! origin library's source lock for a bucket or SharePoint library), and once more after the
//! tree's delete, in one transaction holding the rows a save locks (see
//! [`records::Db::fence_holds`]; for SharePoint the same transaction that withdraws the queue
//! and queues the deletes). The tree's delete refuses every later save of the deleted items, so
//! a save is either seen there or never made. Any difference refuses the move (`409
//! move_item_changed`): the delete is taken back and the copy removed.
//!
//! **The copy.** When the copy is made, its created state is recorded ([`Made`]): the same marks
//! plus each file's waiting save and SharePoint id. A take-back removes only the items still in
//! that state, with nothing changed below them (see `crate::source_write::undo_copy`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{DocId, NodeId};
use records::{FenceMark, NodeKind};
use time::OffsetDateTime;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;

/// What one item of a subtree was at a moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) node: NodeId,
    pub(crate) parent: Option<NodeId>,
    name: String,
    pub(crate) kind: NodeKind,
    /// A file's stored revision and when it was made.
    revision: Option<String>,
    revised_at: Option<OffsetDateTime>,
    /// The head of a file's live log, when it has kept entries.
    live_head: Option<u64>,
    /// The tag and the SharePoint id of its tracking row.
    tag: Option<String>,
    remote: Option<String>,
    /// The revision of a file's waiting save.
    pub(crate) pending: Option<String>,
}

/// The marks of a moved subtree, taken before it is copied (see the module).
pub(crate) struct MoveFence {
    origin: NodeId,
    marks: Vec<Mark>,
}

impl MoveFence {
    /// Marks `origin` and everything live inside it, before a copy.
    ///
    /// # Errors
    /// `409 move_item_busy` while a file in it is open, has unsaved live edits or a waiting
    /// save; `404` when `origin` is gone.
    pub(crate) async fn take(state: &AppState, origin: NodeId) -> Result<MoveFence, ApiError> {
        let marks = marks(state, origin, true).await?;
        Ok(MoveFence { origin, marks })
    }

    /// Whether the subtree is still as it was marked, read now, without locks.
    ///
    /// # Errors
    /// `409 move_item_changed` when anything differs, or a file was opened or has a save
    /// waiting since; `404` when the origin is gone.
    pub(crate) async fn check(&self, state: &AppState) -> Result<(), ApiError> {
        match marks(state, self.origin, true).await {
            Ok(now) if now == self.marks => Ok(()),
            Ok(_) | Err(ApiError::MoveItemBusy) => Err(ApiError::MoveItemChanged),
            Err(e) => Err(e),
        }
    }

    /// The marks as the records judge them (see [`records::Db::fence_holds`]).
    pub(crate) fn records(&self) -> Vec<FenceMark> {
        self.marks
            .iter()
            .map(|mark| FenceMark {
                node: mark.node,
                document: mark.kind == NodeKind::Document,
                revision: mark.revision.clone(),
                live_head: mark.live_head,
                tag: mark.tag.clone(),
            })
            .collect()
    }

    /// Whether the subtree, deleted from the tree a moment ago, is still as it was marked,
    /// judged under the rows a save locks (see [`records::Db::fence_holds`]); `tags` compares the
    /// tracking rows' tags too.
    ///
    /// # Errors
    /// `409 move_item_changed` when anything differs; the database error.
    pub(crate) async fn holds_after_delete(
        &self,
        state: &AppState,
        tags: bool,
    ) -> Result<(), ApiError> {
        match state.db().fence_holds(&self.records(), tags).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ApiError::MoveItemChanged),
            Err(e) => Err(ApiError::unavailable(&e)),
        }
    }
}

/// What a copy made, as it was when it was made (see the module).
pub(crate) struct Made {
    pub(crate) top: NodeId,
    marks: Vec<Mark>,
}

impl Made {
    /// Records `top`, just made, and everything in it as it is now.
    pub(crate) async fn record(state: &AppState, top: NodeId) -> Result<Made, ApiError> {
        Ok(Made {
            top,
            marks: marks(state, top, false).await?,
        })
    }

    /// How many items were made.
    pub(crate) fn count(&self) -> usize {
        self.marks.len()
    }

    /// Every item made still live, as it is now: its mark, whether it is still as it was made
    /// (and not open in a room), and the live items below it as they now are.
    pub(crate) async fn now(&self, state: &AppState) -> Result<Vec<(Mark, bool)>, ApiError> {
        let now = match marks(state, self.top, false).await {
            Ok(now) => now,
            Err(ApiError::NotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let made: HashMap<NodeId, &Mark> = self.marks.iter().map(|m| (m.node, m)).collect();
        let open: HashSet<DocId> = state.rooms().open_documents().into_iter().collect();
        Ok(now
            .into_iter()
            .map(|mark| {
                let same = made.get(&mark.node).is_some_and(|was| **was == mark)
                    && !open.contains(&DocId(mark.node.0));
                (mark, same)
            })
            .collect())
    }
}

/// The marks of `top` and of every live item inside it, in a fixed order (each folder before
/// what is in it). With `refuse_busy`, a file open in a room, with unsaved live edits or a
/// waiting save is `409 move_item_busy`.
async fn marks(state: &AppState, top: NodeId, refuse_busy: bool) -> Result<Vec<Mark>, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let first = db
        .node(top)
        .await
        .map_err(unavailable)?
        .filter(|node| !node.deleted)
        .ok_or(ApiError::NotFound)?;
    let open: HashSet<DocId> = state.rooms().open_documents().into_iter().collect();
    let mut nodes = vec![first];
    let mut at = 0;
    while let Some(node) = nodes.get(at) {
        let (id, kind) = (node.id, node.kind);
        at += 1;
        if kind == NodeKind::Folder {
            let mut children = db.live_children(id).await.map_err(unavailable)?;
            children.sort_by_key(|child| child.id.0);
            nodes.extend(children);
        }
    }
    let mut marks = Vec::with_capacity(nodes.len());
    for node in nodes {
        let mut mark = Mark {
            node: node.id,
            parent: node.parent,
            name: node.name,
            kind: node.kind,
            revision: None,
            revised_at: None,
            live_head: None,
            tag: None,
            remote: None,
            pending: None,
        };
        if node.kind == NodeKind::Document {
            let doc = DocId(node.id.0);
            mark.pending = db
                .pending_write(node.id)
                .await
                .map_err(unavailable)?
                .map(|pending| pending.revision);
            let live = db.live_behind(doc).await.map_err(unavailable)?;
            if refuse_busy
                && (open.contains(&doc)
                    || mark.pending.is_some()
                    || live.is_some_and(|live| live.behind))
            {
                return Err(ApiError::MoveItemBusy);
            }
            mark.live_head = live.map(|live| live.head.0);
            if let Some(document) = db.document(doc).await.map_err(unavailable)? {
                mark.revision = document.revision;
                mark.revised_at = document.revised_at;
            }
        }
        if let Some(item) = db.source_item_of(node.id).await.map_err(unavailable)? {
            mark.tag = item.blob_sha;
            mark.remote = item.remote_id;
        }
        marks.push(mark);
    }
    Ok(marks)
}

/// Where a test pauses a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Pause {
    /// Once its copy is made, before the original is deleted.
    AfterCopy,
    /// Inside the delete of a SharePoint original, once the lock is held and the marks were
    /// compared, before the queue is read.
    InDelete,
}

/// A pause of a move: the notice given when it is reached and the one that lets it go.
type Gate = (Arc<Notify>, Arc<Notify>);

/// Per origin and place, a move paused (tests only).
static GATES: LazyLock<Mutex<HashMap<(Uuid, Pause), Gate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn hold(origin: NodeId, pause: Pause) -> Gate {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((origin.0, pause), gate.clone());
    gate
}

async fn wait(origin: NodeId, pause: Pause) {
    let gate = GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(origin.0, pause));
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

/// Pauses the next move of `origin` between libraries once its copy is made, before the
/// original is deleted (tests only). Answers the notice given when it is reached and the one
/// that lets it go.
pub fn hold_next_move_for_tests(origin: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    hold(origin, Pause::AfterCopy)
}

/// Pauses the next move of the SharePoint item `origin` inside the delete of the original, once
/// the library's lock is held and the marks were compared, before the queue is read (tests
/// only).
pub fn hold_next_delete_for_tests(origin: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    hold(origin, Pause::InDelete)
}

/// Waits at `origin`'s after-copy gate, if a test set one.
pub(crate) async fn pause_for_tests(origin: NodeId) {
    wait(origin, Pause::AfterCopy).await;
}

/// Waits at `origin`'s in-delete gate, if a test set one.
pub(crate) async fn pause_in_delete_for_tests(origin: NodeId) {
    wait(origin, Pause::InDelete).await;
}
