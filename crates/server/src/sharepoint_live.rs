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
//! existing outside-replacement recovery takes over. ShareCraft's own write coming back carries
//! the bytes Git already has, so it is never adopted.
//!
//! One lock ([`AppState::live_aligns`]) is held across each check and commit, and across a
//! checkpoint's commit and its stage, so a check never sees a checkpoint in Git whose write is not
//! queued yet.

use std::sync::Arc;

use collab_core::ids::{DocId, NodeId, UserId};
use records::SourceKind;
use revisions::{Author, BlobRef, Checkpoint, Content, Outcome, RevisionId};
use serde_json::Map;
use time::OffsetDateTime;

use crate::AppState;
use crate::api::ApiError;
use crate::api::content::external_error;
use crate::blobs::write_claimed;
use crate::checkpoint::WriteError;
use crate::external::materialise;
use crate::source_write::{StageRequest, stage};

/// The author an outside SharePoint version is committed to Git under.
const SHAREPOINT_AUTHOR: &str = "sharepoint";

/// The bytes the file holds now without asking SharePoint: its queued write's, else the item's
/// when they are in the content store. `None` when they are not held.
async fn held_current(state: &AppState, node: NodeId) -> Result<Option<Held>, String> {
    let db = state.db();
    if let Some(pending) = db.pending_write(node).await.map_err(|e| e.to_string())? {
        return Ok(Some(Held {
            blob: pending.blob,
            by: Some(pending.by),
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
    Ok(state
        .blobs()
        .hold_stored(blob)
        .await
        .map(|_| Held { blob, by: None }))
}

/// Bytes to bring into Git, and the ShareCraft person who saved them (none: SharePoint's).
struct Held {
    blob: BlobRef,
    by: Option<UserId>,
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

/// Commits `held` on top of Git's current revision of `doc` unless that already holds those
/// bytes; with `only_after_git` nothing is committed for a file Git has no revision of. Answers
/// whether a revision was written. The caller holds [`AppState::live_aligns`].
async fn commit_if_differs(
    state: &AppState,
    doc: DocId,
    held: &Held,
    only_after_git: bool,
) -> Result<bool, String> {
    let current = git_current(state, doc).await?;
    let base = match current {
        Some((_, Some(blob))) if blob.sha256 == held.blob.sha256 => return Ok(false),
        Some((revision, _)) => Some(revision),
        None if only_after_git => return Ok(false),
        None => None,
    };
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
        None => Author {
            id: SHAREPOINT_AUTHOR.to_owned(),
            name: "SharePoint".to_owned(),
        },
    };
    let blob = held.blob;
    let store = Arc::clone(state.checkpointer());
    let commit_base = base.clone();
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
                fields: &Map::new(),
            })
        },
    )
    .await;
    let revision = match outcome {
        Ok(Outcome::Written(revision)) => revision,
        Ok(Outcome::Unchanged(_)) => return Ok(false),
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
    Ok(true)
}

/// Before a live room of `doc` opens, and when an editor loads its base: when Git's current bytes
/// are not the held current bytes (the queued write's, else the item's), the held bytes are
/// committed on top, so the room opens on them without asking SharePoint. Bytes not held yet are
/// read first (`external::materialise`).
///
/// # Errors
/// What a read of the file answers when its bytes are not held and cannot be read (SharePoint
/// away: the usual offline answer), and `503 unavailable` when Git or the records fail.
pub(crate) async fn align_base(state: &AppState, doc: DocId) -> Result<(), ApiError> {
    let node = NodeId(doc.0);
    let _aligned = state.live_aligns().lock().await;
    let held = match held_current(state, node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    {
        Some(held) => held,
        None => match materialise(state, node).await {
            Ok(Some(ready)) => Held {
                blob: ready.blob,
                by: None,
            },
            Ok(None) => return Ok(()),
            Err(error) => return Err(external_error(error, SourceKind::SharePoint)),
        },
    };
    commit_if_differs(state, doc, &held, false)
        .await
        .map(|_| ())
        .map_err(|e| ApiError::unavailable(&e))
}

/// A newer SharePoint version of `doc`, `blob`, is held: with nothing queued for the file, it is
/// committed on top of Git (for a file a live room has stored in Git), and the room's next
/// checkpoint meets it as an outside replacement. With a write queued nothing is adopted: the
/// queue covers SharePoint's version when it sends (design section 7). ShareCraft's own write
/// coming back holds the bytes Git already has, so it is never adopted. A failure is logged: the
/// next room open or checkpoint looks again.
pub(crate) async fn adopt_outside(state: &AppState, doc: DocId, blob: BlobRef) {
    let _aligned = state.live_aligns().lock().await;
    if let Err(error) = adopt_locked(state, doc, Some(blob)).await {
        eprintln!(
            "sharecraft-server: a newer SharePoint version of document {} was not taken into \
             its live history yet: {error}",
            doc.0
        );
    }
}

/// [`adopt_outside`] under the lock; with `blob` `None`, the item's held bytes.
async fn adopt_locked(state: &AppState, doc: DocId, blob: Option<BlobRef>) -> Result<(), String> {
    let node = NodeId(doc.0);
    if state
        .db()
        .pending_write(node)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let blob = match blob {
        Some(blob) => blob,
        None => match held_current(state, node).await? {
            Some(held) => held.blob,
            // Changed in SharePoint and not fetched yet: fetched now, so a checkpoint never goes
            // out on top of a version ShareCraft has not seen. When it cannot be read (away), the
            // checkpoint goes on, and the queue keeps SharePoint's version when it sends.
            None => match materialise(state, node).await {
                Ok(Some(ready)) => ready.blob,
                Ok(None) | Err(_) => return Ok(()),
            },
        },
    };
    let written = commit_if_differs(state, doc, &Held { blob, by: None }, true).await?;
    if written {
        eprintln!("sharecraft-server: a newer SharePoint version was taken into a live history");
    }
    Ok(())
}

/// How a live room of a read-and-write SharePoint file queues its saves: each checkpoint (and
/// major write) stages its bytes as a coalesced write, and the last is flushed when the room
/// empties. Held by the room's `LiveDb`.
#[derive(Clone)]
pub(crate) struct LiveStager {
    state: AppState,
}

impl LiveStager {
    pub(crate) fn new(state: AppState) -> Self {
        Self { state }
    }

    /// Takes the lock a checkpoint's commit and stage are made under, after taking a newer held
    /// SharePoint version into Git (see [`adopt_outside`]), so the commit meets it as stale.
    pub(crate) async fn before_write(&self, doc: DocId) -> tokio::sync::MutexGuard<'_, ()> {
        let guard = self.state.live_aligns().lock().await;
        if let Err(error) = adopt_locked(&self.state, doc, None).await {
            eprintln!(
                "sharecraft-server: a live checkpoint of document {} could not check for a newer \
                 SharePoint version: {error}",
                doc.0
            );
        }
        guard
    }

    /// After a checkpoint or major write, whatever its outcome: Git's current bytes of `doc` are
    /// staged (see [`Self::staged`]). A write that stored nothing leaves bytes already queued or
    /// held, and a stale one SharePoint's own: neither is staged again.
    pub(crate) async fn stage_git_current(&self, doc: DocId, by: Option<UserId>) {
        match git_current(&self.state, doc).await {
            Ok(Some((_, Some(blob)))) => self.staged(doc, blob, by).await,
            Ok(_) => {}
            Err(error) => eprintln!(
                "sharecraft-server: a live checkpoint of document {} was not queued for \
                 SharePoint: {error}",
                doc.0
            ),
        }
    }

    /// `blob`, now Git's current bytes of `doc`, saved by `by`, is staged for SharePoint as a
    /// normal coalesced write; nothing when the file already holds those bytes. A failure is
    /// logged: the bytes stay in Git and the next checkpoint stages again.
    pub(crate) async fn staged(&self, doc: DocId, blob: BlobRef, by: Option<UserId>) {
        if let Err(error) = self.stage_now(doc, blob, by).await {
            eprintln!(
                "sharecraft-server: a live checkpoint of document {} was not queued for \
                 SharePoint: {error}",
                doc.0
            );
        }
    }

    async fn stage_now(&self, doc: DocId, blob: BlobRef, by: Option<UserId>) -> Result<(), String> {
        let state = &self.state;
        let db = state.db();
        let node = NodeId(doc.0);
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
            (None, None) => return Err("no one to credit with the save".to_owned()),
        };
        // The tag the bytes were made on. An item SharePoint changed and ShareCraft has not
        // fetched yet (nothing queued, no bytes held) names none, so the queue keeps whatever
        // SharePoint has before writing over it (design section 7).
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
                flush: false,
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
    }

    /// The room emptied: its last save is not held back by the coalescing wait.
    pub(crate) async fn flush(&self, doc: DocId) {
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
