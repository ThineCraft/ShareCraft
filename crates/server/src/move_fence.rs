//! The fence around a move between libraries (`move_across`): a copy, then a delete of the
//! original. What the copy read must be what the delete removes, or the difference is lost.
//!
//! Before anything is copied, a move is refused (`409 move_item_busy`) while a file in what is
//! moved is open in a room (a live room, a text room or a file session: its next save would go
//! to the original after the copy was made), has live edits after its last saved checkpoint, or
//! has a save waiting to be written to its bucket or SharePoint queue. Then a mark is taken of
//! every item in it: its place and name, and of each file its stored revision, its live log's
//! head and the tag its store gave it. Immediately before the original is deleted the marks are
//! taken again, under the origin library's source lock for a bucket or SharePoint library (the
//! lock its listing takes, so no listing changes it meanwhile); for an ordinary item just before
//! the tree is asked, since ordinary saves take no lock to hold. Any difference, or a room
//! opened or a save staged since, refuses the delete (`409 move_item_changed`) and the copy is
//! taken back.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{DocId, NodeId};
use records::NodeKind;
use time::OffsetDateTime;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;

/// What one item of a moved subtree was when it was copied.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark {
    node: NodeId,
    parent: Option<NodeId>,
    name: String,
    kind: NodeKind,
    /// A file's stored revision and when it was made.
    revision: Option<String>,
    revised_at: Option<OffsetDateTime>,
    /// The head of a file's live log, if it was ever live.
    live_head: Option<u64>,
    /// The tag a bucket or SharePoint gave the item (its tracking row's).
    tag: Option<String>,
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
        let marks = marks(state, origin).await?;
        Ok(MoveFence { origin, marks })
    }

    /// Whether the subtree is still as it was marked.
    ///
    /// # Errors
    /// `409 move_item_changed` when anything differs, or a file was opened or has a save
    /// waiting since; `404` when the origin is gone.
    pub(crate) async fn check(&self, state: &AppState) -> Result<(), ApiError> {
        match marks(state, self.origin).await {
            Ok(now) if now == self.marks => Ok(()),
            Ok(_) | Err(ApiError::MoveItemBusy) => Err(ApiError::MoveItemChanged),
            Err(e) => Err(e),
        }
    }
}

/// The marks of `origin` and of every live item inside it, in a fixed order.
async fn marks(state: &AppState, origin: NodeId) -> Result<Vec<Mark>, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let top = db
        .node(origin)
        .await
        .map_err(unavailable)?
        .filter(|node| !node.deleted)
        .ok_or(ApiError::NotFound)?;
    let open: HashSet<DocId> = state.rooms().open_documents().into_iter().collect();
    let mut nodes = vec![top];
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
        };
        if node.kind == NodeKind::Document {
            let doc = DocId(node.id.0);
            if open.contains(&doc)
                || db
                    .pending_write(node.id)
                    .await
                    .map_err(unavailable)?
                    .is_some()
            {
                return Err(ApiError::MoveItemBusy);
            }
            if let Some(live) = db.live_behind(doc).await.map_err(unavailable)? {
                if live.behind {
                    return Err(ApiError::MoveItemBusy);
                }
                mark.live_head = Some(live.head.0);
            }
            if let Some(document) = db.document(doc).await.map_err(unavailable)? {
                mark.revision = document.revision;
                mark.revised_at = document.revised_at;
            }
        }
        mark.tag = db
            .source_item_of(node.id)
            .await
            .map_err(unavailable)?
            .and_then(|item| item.blob_sha);
        marks.push(mark);
    }
    Ok(marks)
}

/// A pause of a move: the notice given when it is reached and the one that lets it go.
type Gate = (Arc<Notify>, Arc<Notify>);

/// Per origin, a move paused once its copy is made, before the original is deleted (tests only).
static GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses the next move of `origin` between libraries once its copy is made, before the
/// original is deleted (tests only). Answers the notice given when it is reached and the one
/// that lets it go.
pub fn hold_next_move_for_tests(origin: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(origin.0, gate.clone());
    gate
}

/// Waits at `origin`'s gate, if a test set one.
pub(crate) async fn pause_for_tests(origin: NodeId) {
    let gate = GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&origin.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}
