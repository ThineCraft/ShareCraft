//! Structure changes in a read-and-write SharePoint library, as a request makes them (design
//! section 6): a new folder, a rename or move, a copy, a delete and a restore from ShareCraft's
//! bin are made in ShareCraft at once and queued for SharePoint; the queue worker
//! (`sharepoint_queue`) sends them in the order they were made. No request calls Graph to write.
//!
//! **Tracking rows.** A new folder gets its tracking row at once, with no SharePoint id; a new
//! file gets its row when its create is sent. A rename or move moves the rows of the item and of
//! everything inside it (and the paths of the changes waiting below it) at once. A deleted item's
//! rows go to the holding path (`.sharecraft-bin/<day>/<entry>/…`, where no listing looks) while
//! it is in the bin, keeping their SharePoint ids, so its queued delete can name the item and a
//! restore knows what SharePoint still has.
//!
//! **What is queued.** A structure change of an item SharePoint does not have yet is never
//! queued: its create reads the item's name and folder when it is sent. A delete is queued for
//! each item SharePoint has that is not deleted with a folder above it there; whatever was
//! queued for the items deleted is withdrawn, and the bytes of every file are kept as `binned`
//! versions, so a restore can make them again.

use std::collections::{HashMap, HashSet};

use collab_core::ids::{DocId, NodeId};
use records::{
    AccessError, BinStage, Db, Editor, NewOp, NewVersion, Node, NodeKind, OpKind, Perms, Queued,
    SourceItem, SourceKind, User, VersionReason,
};
use revisions::{BlobRef, Content};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::content::Created;
use crate::blobs::Held;
use crate::move_fence::Made;
use crate::source_write::{
    Place, Restored, Restructured, StageRequest, Store, checked_name, create_staged, folders_off,
    lock_source, numbered_name, stage, writable_place,
};
use crate::tree::{self, TreeOp};
use crate::write_queue::QueueKind;

/// How many names a restore tries: the plain one, then `(2)` to `(20)`.
const LAST_NUMBER: u32 = 20;

fn unavailable(e: records::DbError) -> ApiError {
    ApiError::unavailable(&e)
}

/// `base` and `name` joined as a library-relative path (no `/` at either end).
fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

/// The `n`th name tried for `name`: the name itself, then `name (2)` (a file's before its
/// extension) up to `(20)`.
pub(crate) fn nth_name(name: &str, folder: bool, n: u32) -> String {
    match n {
        0 | 1 => name.to_owned(),
        n if folder => format!("{name} ({n})"),
        n => numbered_name(name, n),
    }
}

/// The read-and-write SharePoint library `node` is in, for a change made there: `404` for
/// someone who cannot see it, a library itself `409 source_read_only`, anything not in a
/// read-and-write SharePoint library `409 source_action_unavailable`.
async fn library_of(state: &AppState, actor: &User, node: NodeId) -> Result<NodeId, ApiError> {
    match writable_place(state.db(), actor.id, node).await? {
        Place::External(Store::Queued(target)) if target.library == node => {
            Err(ApiError::SourceReadOnly)
        }
        Place::External(Store::Queued(target)) => Ok(target.library),
        _ => Err(ApiError::SharePointActionUnavailable),
    }
}

/// The queue kind of the queued library `library`.
async fn queue_kind_of(db: &Db, library: NodeId) -> Result<QueueKind, ApiError> {
    let (config, _) = db
        .source_of(library)
        .await
        .map_err(unavailable)?
        .ok_or(ApiError::SharePointActionUnavailable)?;
    QueueKind::of(config.kind).ok_or(ApiError::SharePointActionUnavailable)
}

/// A queued kind's own rules on where a change puts an item (`name` in `parent`), after
/// ShareCraft's: a file share and GitHub judge the library-relative path the item will have
/// (`write_queue::check_change`); SharePoint judges its names when the change is sent.
async fn check_change(
    state: &AppState,
    library: NodeId,
    parent: NodeId,
    name: &str,
    folder: bool,
) -> Result<(), ApiError> {
    let db = state.db();
    let kind = queue_kind_of(db, library).await?;
    if kind == QueueKind::SharePoint {
        return Ok(());
    }
    let path = match folder_paths(db, library, parent).await? {
        Some((repo, _)) => join(&repo, name),
        None => name.to_owned(),
    };
    crate::write_queue::check_change(state, kind, library, &path, name, folder).await
}

/// The library-relative repository path and shown path of the folder `folder` of `library`
/// (empty for the library itself, never with a closing `/`); `None` for a folder with no
/// tracking row.
async fn folder_paths(
    db: &Db,
    library: NodeId,
    folder: NodeId,
) -> Result<Option<(String, String)>, ApiError> {
    if folder == library {
        return Ok(Some((String::new(), String::new())));
    }
    Ok(db
        .source_item_of(folder)
        .await
        .map_err(unavailable)?
        .filter(|item| item.blob_sha.is_none())
        .map(|item| {
            (
                item.repository_path.trim_end_matches('/').to_owned(),
                item.path.trim_end_matches('/').to_owned(),
            )
        }))
}

/// Moves the tracking rows (and the waiting changes) of the item at `from` to `to`, with
/// everything below it for a folder. Logged, not answered: the next listing repairs a row.
async fn move_rows(db: &Db, library: NodeId, from: &str, to: &str, folder: bool) {
    let from = from.trim_end_matches('/');
    let to = to.trim_end_matches('/');
    if from == to {
        return;
    }
    if let Err(e) = db.move_source_items(library, from, to).await {
        eprintln!("sharecraft-server: the tracking of a SharePoint item could not be moved: {e}");
        return;
    }
    if folder
        && let Err(e) = db
            .move_source_items(library, &format!("{from}/"), &format!("{to}/"))
            .await
    {
        eprintln!(
            "sharecraft-server: the tracking inside a SharePoint folder could not be moved: {e}"
        );
    }
}

/// `node` and every live item inside it, each folder before what is in it.
async fn live_subtree(db: &Db, node: &Node) -> Result<Vec<Node>, ApiError> {
    let mut out = vec![node.clone()];
    let mut at = 0;
    while let Some(folder) = out.get(at) {
        at += 1;
        if folder.kind != NodeKind::Folder {
            continue;
        }
        let id = folder.id;
        let mut children = db.live_children(id).await.map_err(unavailable)?;
        children.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(children);
    }
    Ok(out)
}

/// Removes `made`, made for `actor` by a change that could not be queued: purged at once, as
/// the server (see [`tree::take_back_made`]; `actor` needed only `add` to make it).
async fn take_back(state: &AppState, actor: &User, made: NodeId) {
    match tree::take_back_made(state, actor, &[made]).await {
        Ok(removed) if removed.contains(&made) => {}
        Ok(_) => eprintln!("sharecraft-server: an item that could not be queued was not removed"),
        Err(e) => {
            eprintln!("sharecraft-server: an item that could not be queued was not removed: {e}");
        }
    }
}

/// Creates the folder `name` in `parent` of the read-and-write SharePoint library `library`
/// for `actor`: made in the tree and tracked at once (with no SharePoint id), its create
/// queued. Judged as [`tree::apply`] judges a create: `add` on `parent`, a library or folder,
/// folders on, a valid name free there ignoring case. Runs under the library's source lock
/// (`409 source_busy` after ten seconds), so no listing sees the folder untracked.
///
/// # Errors
/// `404`, `403`, `409 name_taken`, `422 invalid_name`, `409 folders_off`, `409 source_busy`;
/// `409 source_action_unavailable` for a folder of the library ShareCraft does not track.
pub(crate) async fn create_folder(
    state: &AppState,
    actor: &User,
    library: NodeId,
    parent: NodeId,
    name: &str,
) -> Result<Node, ApiError> {
    let db = state.db();
    let name = records::validate_node_name(name)?.to_owned();
    let (parent_node, access) = tree::visible(db, actor, parent).await?;
    if !matches!(parent_node.kind, NodeKind::Library | NodeKind::Folder) {
        return Err(AccessError::WrongPlace.into());
    }
    tree::require(&access, Perms::ADD)?;
    if folders_off(db, parent).await? {
        return Err(AccessError::FoldersOff.into());
    }
    let lock = lock_source(db, library).await?;
    let (repo, shown) = folder_paths(db, library, parent)
        .await?
        .ok_or(ApiError::SharePointActionUnavailable)?;
    if !db
        .name_free(parent, &name, None)
        .await
        .map_err(unavailable)?
    {
        return Err(AccessError::NameTaken.into());
    }
    check_change(state, library, parent, &name, true).await?;
    let node = tree::apply(
        state,
        actor,
        TreeOp::Create {
            parent: Some(parent),
            kind: NodeKind::Folder,
            name: name.clone(),
            id: NodeId(Uuid::new_v4()),
        },
    )
    .await?
    .node;
    let item = SourceItem {
        node: node.id,
        path: join(&shown, &node.name),
        repository_path: join(&repo, &node.name),
        blob_sha: None,
        size: 0,
        remote_id: None,
    };
    crate::sync_runs::tag_entry(library, node.id);
    let queued = match db.upsert_source_items(library, &[item]).await {
        Ok(()) => db
            .queue_op(&NewOp {
                library,
                node: node.id,
                kind: OpKind::Folder,
                name: Some(&node.name),
                parent: Some(parent),
                old_name: None,
                old_parent: None,
                base_tag: None,
                by: actor.id,
                now: OffsetDateTime::now_utc(),
            })
            .await
            .map(|_| ())
            .map_err(ApiError::from),
        Err(e) => Err(unavailable(e)),
    };
    drop(lock);
    if let Err(e) = queued {
        take_back(state, actor, node.id).await;
        return Err(e);
    }
    state.writes().wake();
    Ok(node)
}

/// Renames `node` to `name` and/or moves it into `parent`, inside its read-and-write SharePoint
/// library, for `actor`: in the tree at once (the rename, then the move; a refused move takes
/// the rename back), its tracking rows and the paths of the changes waiting below it moved with
/// it, and, for an item SharePoint has, one rename queued by its SharePoint id (a folder moves
/// whole in one call, whatever it holds). An item SharePoint does not have yet queues nothing:
/// its create reads its name and folder when it is sent.
///
/// Judged as [`tree::apply`] judges a rename and a move: `edit` on the node, `add` where it
/// goes, never into itself, the name (`422 invalid_name`, `422 wrong_extension`, the file
/// policies, `409 name_taken` ignoring case; a change of case only is a rename). A destination
/// outside the library: `409 source_action_unavailable`.
///
/// # Errors
/// As judged; `409 source_busy`.
pub(crate) async fn rename_or_move(
    state: &AppState,
    actor: &User,
    node: NodeId,
    name: Option<&str>,
    parent: Option<NodeId>,
) -> Result<Restructured, ApiError> {
    let db = state.db();
    let unchanged = Restructured {
        node,
        left_behind: 0,
    };
    let library = library_of(state, actor, node).await?;
    let (item, access) = tree::visible(db, actor, node).await?;
    if !matches!(item.kind, NodeKind::Folder | NodeKind::Document) {
        return Err(AccessError::WrongPlace.into());
    }
    tree::require(&access, Perms::EDIT)?;
    let current = item.parent.ok_or(ApiError::SourceActionUnavailable)?;
    let destination = parent.unwrap_or(current);
    if destination != current {
        match writable_place(db, actor.id, destination).await {
            Ok(Place::External(Store::Queued(target))) if target.library == library => {}
            Err(ApiError::NotFound) => return Err(ApiError::NotFound),
            _ => return Err(ApiError::SharePointActionUnavailable),
        }
        let (place, place_access) = tree::visible(db, actor, destination).await?;
        if !matches!(place.kind, NodeKind::Library | NodeKind::Folder) {
            return Err(AccessError::WrongPlace.into());
        }
        tree::require(&place_access, Perms::ADD)?;
        if db
            .is_at_or_below(destination, node)
            .await
            .map_err(unavailable)?
        {
            return Err(AccessError::IntoItself.into());
        }
    }
    let new_name = match name {
        Some(name) => checked_name(db, &item, name).await?,
        None => item.name.clone(),
    };
    if new_name == item.name && destination == current {
        return Ok(unchanged);
    }
    if new_name != item.name && item.kind == NodeKind::Document {
        tree::check_policies(db, node, &new_name, None).await?;
    }
    if !db
        .name_free(destination, &new_name, Some(node))
        .await
        .map_err(unavailable)?
    {
        return Err(AccessError::NameTaken.into());
    }
    check_change(
        state,
        library,
        destination,
        &new_name,
        item.kind == NodeKind::Folder,
    )
    .await?;
    let lock = lock_source(db, library).await?;
    renamed_in_tree(state, actor, &item, &new_name, destination).await?;
    let folder = item.kind == NodeKind::Folder;
    let tracked = db.source_item_of(node).await.map_err(unavailable)?;
    // Where its rows are now: its own, or the path a new file's waiting create names.
    let from = match &tracked {
        Some(row) => Some(row.repository_path.clone()),
        None => db
            .pending_write(node)
            .await
            .map_err(unavailable)?
            .map(|w| w.path),
    };
    if let (Some(from), Some((repo, _))) = (from, folder_paths(db, library, destination).await?) {
        move_rows(db, library, &from, &join(&repo, &new_name), folder).await;
    }
    let remote = tracked.as_ref().and_then(|row| row.remote_id.clone());
    crate::sync_runs::tag_entry(library, node);
    let queued = match remote {
        Some(_) => db
            .queue_op(&NewOp {
                library,
                node,
                kind: OpKind::Rename,
                name: Some(&new_name),
                parent: Some(destination),
                old_name: Some(&item.name),
                old_parent: Some(current),
                base_tag: None,
                by: actor.id,
                now: OffsetDateTime::now_utc(),
            })
            .await
            .map(|_| ()),
        None => Ok(()),
    };
    drop(lock);
    if let Err(e) = queued {
        // The tree changed and SharePoint will not hear of it: the next listing shows
        // SharePoint's names again.
        eprintln!("sharecraft-server: a SharePoint rename could not be queued: {e}");
        state.sources().wake(library);
        return Err(e.into());
    }
    state.writes().wake();
    if item.kind == NodeKind::Document && new_name != item.name {
        crate::api::nodes::after_rename(state, DocId(node.0)).await;
    }
    Ok(unchanged)
}

/// Puts `node` of `library` back under `name` in `parent` (each `None`: as it is now), in
/// ShareCraft only, as the discard of its queued rename or move does: its tracking rows and the
/// paths of the changes waiting below it follow, and nothing is queued. An item no longer live
/// is left. The name, taken meanwhile there by another item, becomes `name (2)` and on up to
/// `(20)`.
///
/// # Errors
/// As [`tree::apply`] judges the rename and the move for `actor`; `409 name_taken` when all
/// twenty names are taken.
pub(crate) async fn put_back(
    state: &AppState,
    actor: &User,
    library: NodeId,
    node: NodeId,
    name: Option<&str>,
    parent: Option<NodeId>,
) -> Result<(), ApiError> {
    let db = state.db();
    let Some((item, new_name, destination)) =
        put_back_plan(state, actor, node, name, parent).await?
    else {
        return Ok(());
    };
    let folder = item.kind == NodeKind::Folder;
    renamed_in_tree(state, actor, &item, &new_name, destination).await?;
    let from = match db.source_item_of(node).await.map_err(unavailable)? {
        Some(row) => Some(row.repository_path),
        None => db
            .pending_write(node)
            .await
            .map_err(unavailable)?
            .map(|w| w.path),
    };
    if let (Some(from), Some((repo, _))) = (from, folder_paths(db, library, destination).await?) {
        move_rows(db, library, &from, &join(&repo, &new_name), folder).await;
    }
    if item.kind == NodeKind::Document && new_name != item.name {
        crate::api::nodes::after_rename(state, DocId(node.0)).await;
    }
    Ok(())
}

/// Whether [`put_back`] can be done now, judged as it judges it, changing nothing.
///
/// # Errors
/// As [`put_back`] would answer.
pub(crate) async fn check_put_back(
    state: &AppState,
    actor: &User,
    node: NodeId,
    name: Option<&str>,
    parent: Option<NodeId>,
) -> Result<(), ApiError> {
    put_back_plan(state, actor, node, name, parent)
        .await
        .map(|_| ())
}

/// What [`put_back`] does to `node`: the item, the name it takes and the folder it goes to;
/// `None` when there is nothing to do (it is not live, or already there). Judged as
/// [`tree::apply`] judges the rename and the move: `edit` on the item, `add` on a folder it
/// moves into, a free name (`409 name_taken` when all twenty are taken).
async fn put_back_plan(
    state: &AppState,
    actor: &User,
    node: NodeId,
    name: Option<&str>,
    parent: Option<NodeId>,
) -> Result<Option<(Node, String, NodeId)>, ApiError> {
    let db = state.db();
    let Some(item) = db.node(node).await.map_err(unavailable)? else {
        return Ok(None);
    };
    let Some(current) = item.parent.filter(|_| !item.deleted) else {
        return Ok(None);
    };
    let destination = parent.unwrap_or(current);
    let wanted = name.unwrap_or(&item.name);
    if wanted == item.name && destination == current {
        return Ok(None);
    }
    let (_, access) = tree::visible(db, actor, node).await?;
    tree::require(&access, Perms::EDIT)?;
    if destination != current {
        let (place, place_access) = tree::visible(db, actor, destination).await?;
        if !matches!(place.kind, NodeKind::Library | NodeKind::Folder) {
            return Err(AccessError::WrongPlace.into());
        }
        tree::require(&place_access, Perms::ADD)?;
    }
    let folder = item.kind == NodeKind::Folder;
    for n in 1..=LAST_NUMBER {
        let tried = nth_name(wanted, folder, n);
        if tried == item.name && destination == current {
            return Ok(None);
        }
        if db
            .name_free(destination, &tried, Some(node))
            .await
            .map_err(unavailable)?
        {
            return Ok(Some((item, tried, destination)));
        }
    }
    Err(AccessError::NameTaken.into())
}

/// Whether [`take_back_folder`] can be done now: `delete` on the folder, when it is live.
///
/// # Errors
/// `404`, `403` as a delete is judged.
pub(crate) async fn check_take_back_folder(
    state: &AppState,
    actor: &User,
    folder: NodeId,
) -> Result<(), ApiError> {
    let db = state.db();
    let live = db
        .node(folder)
        .await
        .map_err(unavailable)?
        .is_some_and(|node| !node.deleted);
    if live {
        let (_, access) = tree::visible(db, actor, folder).await?;
        tree::require(&access, Perms::DELETE)?;
    }
    Ok(())
}

/// Removes the folder `folder`, made in ShareCraft and never in SharePoint, as the discard of
/// its queued create does: to ShareCraft's bin, and purged at once with its tracking row when
/// nothing is left in it (anything still inside stays in the bin with it, to be restored).
///
/// # Errors
/// As [`tree::apply`] judges a delete for `actor`.
pub(crate) async fn take_back_folder(
    state: &AppState,
    actor: &User,
    folder: NodeId,
) -> Result<(), ApiError> {
    let db = state.db();
    let live = db
        .node(folder)
        .await
        .map_err(unavailable)?
        .is_some_and(|node| !node.deleted);
    if !live {
        return Ok(());
    }
    let empty = db
        .live_children(folder)
        .await
        .map_err(unavailable)?
        .is_empty();
    crate::api::nodes::delete_one(state, actor, folder).await?;
    if empty {
        if let Err(e) = tree::purge_now(state, folder).await {
            eprintln!("sharecraft-server: a discarded SharePoint folder was not purged: {e}");
            return Ok(());
        }
        if let Err(e) = db.forget_purged_item(folder).await {
            eprintln!("sharecraft-server: the tracking of a discarded folder stays: {e}");
        }
    }
    Ok(())
}

/// The tree's half of a rename or move: the rename, then the move. A move refused after the
/// rename takes the rename back. The open files below a moved node are re-checked.
async fn renamed_in_tree(
    state: &AppState,
    actor: &User,
    item: &Node,
    name: &str,
    destination: NodeId,
) -> Result<(), ApiError> {
    let wrong_extension = |e: AccessError| match e {
        AccessError::WrongExtension => ApiError::WrongExtension,
        e => e.into(),
    };
    let renamed = name != item.name;
    if renamed {
        let op = TreeOp::Rename {
            id: item.id,
            name: name.to_owned(),
        };
        tree::apply(state, actor, op)
            .await
            .map_err(wrong_extension)?;
    }
    if Some(destination) != item.parent {
        let op = TreeOp::Move {
            id: item.id,
            parent: destination,
        };
        let moved = tree::apply(state, actor, op).await;
        crate::api::recheck_below(state, item.id).await;
        if let Err(e) = moved {
            if renamed {
                let back = TreeOp::Rename {
                    id: item.id,
                    name: item.name.clone(),
                };
                if let Err(undo) = tree::apply(state, actor, back).await {
                    eprintln!("sharecraft-server: a rename could not be taken back: {undo}");
                }
            }
            return Err(e.into());
        }
    }
    Ok(())
}

/// Gives `node` of `library` the name `to` in ShareCraft, the name SharePoint took for it when
/// its own was taken there (the queue worker numbered it): as the person who made the change
/// (`by`), else as the person who connected the library; its tracking rows and waiting changes
/// follow. Records `sharepoint.renamed_numbered {node, from, to}`. Logged, never answered.
pub(crate) async fn renamed_by_sharepoint(
    state: &AppState,
    library: NodeId,
    node: NodeId,
    by: collab_core::ids::UserId,
    to: &str,
) {
    let db = state.db();
    let Ok(Some(before)) = db.node(node).await else {
        return;
    };
    if before.name == to {
        return;
    }
    let mut actors = Vec::new();
    if let Ok(Some(user)) = db.user(by).await {
        actors.push(user);
    }
    if let Ok(Some((config, _))) = db.source_of(library).await
        && let Ok(Some(user)) = db.user(config.connected_by).await
    {
        actors.push(user);
    }
    let mut done = false;
    for actor in actors.iter().filter(|user| !user.disabled) {
        let op = TreeOp::Rename {
            id: node,
            name: to.to_owned(),
        };
        match tree::apply(state, actor, op).await {
            Ok(_) => {
                done = true;
                break;
            }
            Err(e) => eprintln!(
                "sharecraft-server: an item SharePoint numbered could not be renamed here: {e}"
            ),
        }
    }
    if !done {
        return;
    }
    let from = match db.source_item_of(node).await {
        Ok(Some(row)) => Some(row.repository_path),
        _ => db.pending_write(node).await.ok().flatten().map(|w| w.path),
    };
    if let Some(from) = from {
        let from = from.trim_end_matches('/').to_owned();
        let to_path = match from.rsplit_once('/') {
            Some((base, _)) => format!("{base}/{to}"),
            None => to.to_owned(),
        };
        move_rows(
            db,
            library,
            &from,
            &to_path,
            before.kind == NodeKind::Folder,
        )
        .await;
    }
    if before.kind == NodeKind::Document {
        crate::api::nodes::after_rename(state, DocId(node.0)).await;
    }
    state.events().emit(records::NewEvent {
        kind: "sharepoint.renamed_numbered",
        actor: None,
        subject: None,
        document: (before.kind == NodeKind::Document).then_some(DocId(node.0)),
        node: Some(library),
        detail: serde_json::json!({
            "node": node.0.to_string(),
            "from": before.name,
            "to": to,
        }),
    });
}

/// The bytes ShareCraft holds of the live file `node`: the change waiting to be sent, else the
/// content read; `None` when it holds none.
async fn held_bytes(db: &Db, node: NodeId) -> Result<Option<BlobRef>, ApiError> {
    if let Some(pending) = db.pending_write(node).await.map_err(unavailable)? {
        return Ok(Some(pending.blob));
    }
    Ok(db
        .external_item(node)
        .await
        .map_err(unavailable)?
        .and_then(|item| {
            item.sha256.map(|sha256| BlobRef {
                sha256,
                size: item.size,
            })
        }))
}

/// Deletes `node` inside its read-and-write SharePoint library, for `actor`: to ShareCraft's
/// bin at once, the bytes of every file in it kept as `binned` versions, its tracking rows
/// moved to the holding path. A delete is queued for the item (and for anything inside it that
/// SharePoint may hold elsewhere: an item whose move is still queued, or whose folder SharePoint
/// does not have); whatever was queued for the items deleted is withdrawn. Judged as
/// [`tree::apply`] judges a delete (`delete` on it). Runs under the library's source lock.
///
/// The withdrawals and the queued deletes are made in one transaction after the tree's delete;
/// if they cannot be made, the tree's delete is taken back (the item restored from the bin) and
/// the error answered, so an item is never gone from ShareCraft while SharePoint keeps it with
/// nothing queued to delete it there (a later listing would bring it back).
///
/// A move between libraries passes its `fence` (see [`crate::move_fence`]): judged once the
/// lock is held, before anything changes (`409 move_item_changed`).
///
/// # Errors
/// `404`, `403`, a library itself `409 source_read_only`, `409 source_busy`; what the queue
/// answers when the deletes could not be queued (nothing is deleted then).
pub(crate) async fn delete(
    state: &AppState,
    actor: &User,
    node: NodeId,
    fence: Option<&crate::move_fence::MoveFence>,
) -> Result<Restructured, ApiError> {
    let db = state.db();
    let library = library_of(state, actor, node).await?;
    let (item, access) = tree::visible(db, actor, node).await?;
    if !matches!(item.kind, NodeKind::Folder | NodeKind::Document) {
        return Err(AccessError::WrongPlace.into());
    }
    tree::require(&access, Perms::DELETE)?;
    let lock = lock_source(db, library).await?;
    if let Some(fence) = fence {
        fence.check(state).await?;
        crate::move_fence::pause_in_delete_for_tests(node).await;
    }
    let members = live_subtree(db, &item).await?;
    let rows: HashMap<NodeId, SourceItem> = db
        .source_items(library)
        .await
        .map_err(unavailable)?
        .into_iter()
        .map(|row| (row.node, row))
        .collect();
    let mut kept = Vec::new();
    for member in members.iter().filter(|m| m.kind == NodeKind::Document) {
        if let Some(blob) = held_bytes(db, member.id).await? {
            kept.push((member.id, blob));
        }
    }
    // What was queued for the items deleted goes; a delete is queued for each item SharePoint
    // holds that no delete above it takes with it. Both are planned before the tree's delete
    // and made, in one transaction, after it.
    let now = OffsetDateTime::now_utc();
    let inside: HashSet<NodeId> = members.iter().map(|m| m.id).collect();
    let queue = db.sharepoint_queue(library).await.map_err(unavailable)?;
    let moving: HashSet<NodeId> = queue
        .iter()
        .filter(|e| {
            matches!(
                e.what,
                Queued::Op {
                    kind: OpKind::Rename,
                    ..
                }
            )
        })
        .map(|e| e.node)
        .collect();
    let withdrawn: Vec<i64> = queue
        .iter()
        .filter(|e| inside.contains(&e.node))
        .map(|e| e.seq)
        .collect();
    let remote = |id: NodeId| rows.get(&id).and_then(|row| row.remote_id.as_ref());
    let mut deletes = Vec::new();
    for member in &members {
        let Some(_) = remote(member.id) else {
            continue;
        };
        let own = member.id == node
            || moving.contains(&member.id)
            || member.parent.is_none_or(|parent| remote(parent).is_none());
        if !own {
            continue;
        }
        let tag = rows.get(&member.id).and_then(|row| row.blob_sha.as_deref());
        deletes.push(NewOp {
            library,
            node: member.id,
            kind: OpKind::Delete,
            name: None,
            parent: None,
            old_name: None,
            old_parent: None,
            base_tag: tag,
            by: actor.id,
            now,
        });
    }
    for op in &deletes {
        crate::sync_runs::tag_entry(library, op.node);
    }
    crate::api::nodes::delete_one(state, actor, node).await?;
    // From here no save of the deleted items is staged; one made since the marks were taken is
    // seen by the fence, in the transaction that would withdraw it.
    let marks = fence.map(crate::move_fence::MoveFence::records);
    let replaced = match db
        .replace_queued(&withdrawn, &deletes, marks.as_deref())
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::MoveItemChanged),
        Err(e) => {
            eprintln!("sharecraft-server: a SharePoint delete could not be queued: {e}");
            Err(e.into())
        }
    };
    if let Err(e) = replaced {
        // Nothing was withdrawn or queued: the item comes back, as SharePoint still has it.
        if let Err(undo) = tree::apply(state, actor, TreeOp::Restore { id: node }).await {
            eprintln!(
                "sharecraft-server: a SharePoint item whose delete could not be queued stays in \
                 the bin: {undo}"
            );
            state.sources().wake(library);
        }
        crate::api::recheck_below(state, node).await;
        return Err(e);
    }
    for (member, blob) in &kept {
        let version = NewVersion {
            library,
            node: *member,
            graph_version: None,
            label: None,
            size: blob.size,
            modified_ns: None,
            modified_by: None,
            by_user: Some(actor.id),
            blob: Some(*blob),
            reason: VersionReason::Binned,
            covered: false,
            now,
        };
        if let Err(e) = db.record_version(&version).await {
            eprintln!("sharecraft-server: the bytes of a deleted file could not be kept: {e}");
        }
    }
    if let Some(row) = rows.get(&node) {
        let from = row.repository_path.trim_end_matches('/');
        let to = format!("{}{from}", crate::s3_write::holding_root(now.date(), node));
        move_rows(db, library, from, &to, item.kind == NodeKind::Folder).await;
    }
    drop(lock);
    state.writes().wake();
    Ok(Restructured {
        node,
        left_behind: 0,
    })
}

/// The bytes kept of the deleted file `node` (its newest `binned` version), if any.
async fn binned_bytes(state: &AppState, node: NodeId) -> Result<Option<BlobRef>, ApiError> {
    let versions = state.db().versions_of(node).await.map_err(unavailable)?;
    let newest = versions
        .iter()
        .filter(|v| v.reason == VersionReason::Binned)
        .max_by_key(|v| v.recorded_at);
    Ok(newest.and_then(|v| {
        v.sha256.map(|sha256| BlobRef {
            sha256,
            size: v.size,
        })
    }))
}

/// Restores the bin entry `entry` of a read-and-write SharePoint library for `actor` (D135):
/// it comes back in the tree where it was deleted from, under its name if no live item there
/// has it ignoring case, else `name (2)` and on up to `(20)`, with everything deleted with it.
///
/// What SharePoint still has (its delete was not sent yet) stays that item: the queued delete
/// is withdrawn, and a rename queued to put it where it now is. Everything else is made again
/// in SharePoint as new items: its SharePoint ids are forgotten, a create is queued for each
/// folder, and each file's kept bytes (its `binned` version) are queued as a new file.
///
/// Judged before anything changes: the entry and the person's rights as the bin judges them
/// (`delete` on it as if live in the first stage, `manage_site` in the second), the folder it
/// goes back to live (`409 parent_in_bin`), and `409 source_item_not_held` when a file to be
/// made again has no bytes kept.
///
/// # Errors
/// As judged; `409 name_taken` when all twenty names are taken; `409 source_busy`.
pub(crate) async fn restore(
    state: &AppState,
    actor: &User,
    entry: NodeId,
) -> Result<Restored, ApiError> {
    // A file share restores through its own track (D162); GitHub restores as SharePoint does.
    if let Place::External(Store::Queued(target)) =
        writable_place(state.db(), actor.id, entry).await?
        && target.kind == QueueKind::FileShare
    {
        return crate::share_queue::restore(state, actor, entry).await;
    }
    restore_with(state, actor, entry, false).await
}

/// [`restore`] for a caller that already holds the library's source lock (a discard undoing a
/// queued delete): the lock is not taken again.
pub(crate) async fn restore_held(
    state: &AppState,
    actor: &User,
    entry: NodeId,
) -> Result<Restored, ApiError> {
    restore_with(state, actor, entry, true).await
}

async fn restore_with(
    state: &AppState,
    actor: &User,
    entry: NodeId,
    lock_held: bool,
) -> Result<Restored, ApiError> {
    let db = state.db();
    let (library, share) = match writable_place(db, actor.id, entry).await? {
        Place::External(Store::Queued(target)) => {
            (target.library, target.kind == QueueKind::FileShare)
        }
        _ => return Err(ApiError::SharePointActionUnavailable),
    };
    let bin = db
        .bin_state(entry)
        .await
        .map_err(unavailable)?
        .ok_or(ApiError::NotFound)?;
    match bin.stage {
        BinStage::First => {
            let access = db
                .access_as_if_live(actor.id, entry)
                .await
                .map_err(unavailable)?
                .ok_or(ApiError::NotFound)?;
            tree::require(&access, Perms::DELETE)?;
        }
        BinStage::Second => {
            let manages = db
                .effective_access(actor.id, bin.site)
                .await
                .map_err(unavailable)?
                .is_some_and(|access| access.perms.contains(Perms::MANAGE_SITE));
            if !manages {
                return Err(ApiError::NotFound);
            }
        }
    }
    let node = db
        .node(entry)
        .await
        .map_err(unavailable)?
        .ok_or(ApiError::NotFound)?;
    let parent = node.parent.ok_or(ApiError::SourceActionUnavailable)?;
    let parent_live = db
        .node(parent)
        .await
        .map_err(unavailable)?
        .is_some_and(|found| !found.deleted);
    if !parent_live {
        return Err(ApiError::ParentInBin);
    }
    let lock = if lock_held {
        None
    } else {
        Some(lock_source(db, library).await?)
    };

    // Every node deleted with the entry, each folder before what is in it.
    let mut members = Vec::new();
    for id in db.binned_with(entry).await.map_err(unavailable)? {
        if let Some(found) = db.node(id).await.map_err(unavailable)? {
            members.push(found);
        }
    }
    let ids: HashSet<NodeId> = members.iter().map(|m| m.id).collect();
    let depth = |m: &Node| {
        let mut depth = 0usize;
        let mut at = m.parent;
        while let Some(up) = at.filter(|up| ids.contains(up)) {
            depth += 1;
            at = members.iter().find(|n| n.id == up).and_then(|n| n.parent);
        }
        depth
    };
    let mut ordered: Vec<(usize, Node)> = members.iter().map(|m| (depth(m), m.clone())).collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let rows: HashMap<NodeId, SourceItem> = db
        .source_items(library)
        .await
        .map_err(unavailable)?
        .into_iter()
        .map(|row| (row.node, row))
        .collect();
    // No delete is claimed for sending while the queued ones are read and withdrawn; one being
    // sent now is taken as sent (SharePoint will not have the item).
    let deciding = crate::sharepoint_queue::deciding().await;
    let deletes: HashMap<NodeId, i64> = db
        .sharepoint_queue(library)
        .await
        .map_err(unavailable)?
        .into_iter()
        .filter(|e| {
            ids.contains(&e.node)
                && !crate::sharepoint_queue::delete_in_flight(library, e.seq)
                && matches!(
                    e.what,
                    Queued::Op {
                        kind: OpKind::Delete,
                        ..
                    }
                )
        })
        .map(|e| (e.node, e.seq))
        .collect();
    // Whether SharePoint still holds each one: its own delete is still queued, or it is inside
    // a folder SharePoint still holds and had no delete of its own.
    let mut alive: HashMap<NodeId, bool> = HashMap::new();
    for (_, member) in &ordered {
        let remote = rows.get(&member.id).is_some_and(|r| r.remote_id.is_some());
        let inside_alive = member.id != entry
            && member
                .parent
                .is_some_and(|p| alive.get(&p).copied().unwrap_or(false));
        alive.insert(
            member.id,
            remote && (deletes.contains_key(&member.id) || inside_alive),
        );
    }
    // A file share keeps what was deleted there in its holding folder (D162): the items whose
    // copy waits there, and a file in one of them comes back from there with it even when
    // ShareCraft holds no bytes of it (O6).
    let mut on_share: HashSet<NodeId> = HashSet::new();
    if share {
        for (_, member) in &ordered {
            if db.held(member.id).await.map_err(unavailable)?.is_some() {
                on_share.insert(member.id);
            }
        }
    }
    let kept_on_share = |member: &Node| {
        let mut at = Some(member.id);
        while let Some(id) = at.filter(|id| ids.contains(id)) {
            if on_share.contains(&id) {
                return true;
            }
            at = members.iter().find(|n| n.id == id).and_then(|n| n.parent);
        }
        false
    };
    let mut bytes: HashMap<NodeId, BlobRef> = HashMap::new();
    for (_, member) in &ordered {
        if member.kind != NodeKind::Document {
            continue;
        }
        match binned_bytes(state, member.id).await? {
            Some(blob) => {
                bytes.insert(member.id, blob);
            }
            None if !alive.get(&member.id).copied().unwrap_or(false) && !kept_on_share(member) => {
                return Err(ApiError::SourceItemNotHeld);
            }
            None => {}
        }
    }

    // A free name where it goes back.
    let original = node.name.clone();
    let folder = node.kind == NodeKind::Folder;
    let taken: HashSet<String> = db
        .live_child_names(parent)
        .await
        .map_err(unavailable)?
        .into_iter()
        .collect();
    let name = (1..=LAST_NUMBER)
        .map(|n| nth_name(&original, folder, n))
        .find(|name| !taken.contains(&name.to_lowercase()))
        .ok_or(AccessError::NameTaken)?;
    let restored = tree::apply(state, actor, TreeOp::Restore { id: entry }).await?;
    if restored.node.name != name {
        let renamed = TreeOp::Rename {
            id: entry,
            name: name.clone(),
        };
        if let Err(e) = tree::apply(state, actor, renamed).await {
            eprintln!("sharecraft-server: a restored item could not take its new name: {e}");
        }
    }
    let withdrawn: Vec<i64> = deletes.values().copied().collect();
    if let Err(e) = db.drop_entries(&withdrawn).await {
        eprintln!("sharecraft-server: a withdrawn SharePoint delete stays queued: {e}");
    }
    drop(deciding);
    if let (Some(row), Some((repo, _))) =
        (rows.get(&entry), folder_paths(db, library, parent).await?)
    {
        move_rows(
            db,
            library,
            &row.repository_path,
            &join(&repo, &name),
            folder,
        )
        .await;
    }
    let gone: Vec<NodeId> = ordered
        .iter()
        .filter(|(_, m)| !alive.get(&m.id).copied().unwrap_or(false))
        .map(|(_, m)| m.id)
        .collect();
    if let Err(e) = db.clear_remote_ids(&gone).await {
        eprintln!("sharecraft-server: the old SharePoint ids of a restored item stay: {e}");
    }
    let now = OffsetDateTime::now_utc();
    for (_, member) in &ordered {
        let Some(current) = db.node(member.id).await.map_err(unavailable)? else {
            continue;
        };
        let is_alive = alive.get(&member.id).copied().unwrap_or(false);
        let op = |kind| NewOp {
            library,
            node: current.id,
            kind,
            name: Some(&current.name),
            parent: current.parent,
            old_name: None,
            old_parent: None,
            base_tag: None,
            by: actor.id,
            now,
        };
        crate::sync_runs::tag_entry(library, member.id);
        let queued = if is_alive && (member.id == entry || deletes.contains_key(&member.id)) {
            // SharePoint has it where it was: put it where it now is.
            db.queue_op(&op(OpKind::Rename)).await.map(|_| ())
        } else if !is_alive && current.kind == NodeKind::Folder {
            db.queue_op(&op(OpKind::Folder)).await.map(|_| ())
        } else if !is_alive
            && current.kind == NodeKind::Document
            && !bytes.contains_key(&current.id)
            && on_share.contains(&current.id)
        {
            // A file share's file with no bytes here goes back from the holding folder; one
            // inside a folder that does goes back with that folder.
            db.queue_op(&op(OpKind::Restore)).await.map(|_| ())
        } else {
            Ok(())
        };
        if let Err(e) = queued {
            eprintln!("sharecraft-server: a restored SharePoint item could not be queued: {e}");
        }
        if current.kind != NodeKind::Document {
            continue;
        }
        let Some(blob) = bytes.get(&current.id) else {
            continue;
        };
        if is_alive {
            // Sent again only when what was kept is not what SharePoint has.
            let same = db
                .external_item(current.id)
                .await
                .map_err(unavailable)?
                .is_some_and(|item| item.sha256 == Some(blob.sha256));
            if same {
                continue;
            }
        }
        // Where it is now: in its folder, under its name (a tracked file's own row decides).
        let folder_path = match current.parent {
            Some(up) => folder_paths(db, library, up).await?.map(|(repo, _)| repo),
            None => None,
        };
        let path = join(&folder_path.unwrap_or_default(), &current.name);
        let request = StageRequest {
            library,
            node: current.id,
            path: &path,
            blob: *blob,
            base_tag: None,
            seen_revision: None,
            by: actor.id,
            flush: true,
            room: false,
        };
        if stage(state, &request).await.is_err() {
            eprintln!("sharecraft-server: a restored SharePoint file could not be queued");
        }
    }
    drop(lock);
    state.writes().wake();
    Ok(Restored {
        node: entry,
        renamed: (name != original).then_some(original),
    })
}

/// One item a copy makes, each folder before what is in it.
struct CopyItem {
    /// The item of the plan it goes into; `None` for the top.
    within: Option<usize>,
    name: String,
    /// A file's editor and bytes; `None` for a folder.
    file: Option<(Editor, Held)>,
}

/// The bytes of the file `node` for a copy into a SharePoint library, held: a SharePoint file's
/// kept bytes (or, with the library not away, read from SharePoint), a bucket file's through
/// the external-content cache, an ordinary file's stored content (which the scanner must not
/// hold); a file share's as SharePoint's. `409 source_item_not_held` for a SharePoint file not
/// held while its library is away.
pub(crate) async fn copy_bytes(state: &AppState, node: NodeId) -> Result<Held, ApiError> {
    let db = state.db();
    let kind = match db.source_library_of(node).await.map_err(unavailable)? {
        Some(library) => match db.source_of(library).await.map_err(unavailable)? {
            Some((config, _)) => Some((library, config.kind)),
            None => None,
        },
        None => None,
    };
    match kind {
        Some((library, source @ (SourceKind::SharePoint | SourceKind::S3 | SourceKind::Share))) => {
            if source == SourceKind::SharePoint
                && held_bytes(db, node).await?.is_none()
                && db.away(library).await.map_err(unavailable)?.is_some()
            {
                return Err(ApiError::SourceItemNotHeld);
            }
            match crate::external::materialise(state, node).await {
                Ok(Some(ready)) => Ok(ready.held),
                Ok(None) => Err(ApiError::Unavailable),
                Err(e) => Err(crate::api::content::external_error(e, source)),
            }
        }
        _ => {
            let doc = DocId(node.0);
            let stored = crate::api::content::blocking(state, move |store| store.load(doc))
                .await?
                .ok_or(ApiError::SourceActionUnavailable)?;
            if let Content::Blob(blob) = &stored.content
                && let Some(scan) = db.availability(&blob.sha256).await.map_err(unavailable)?
            {
                return Err(ApiError::Held(scan));
            }
            match stored.content {
                Content::Blob(blob) => state
                    .blobs()
                    .hold_stored(blob)
                    .await
                    .ok_or(ApiError::Unavailable),
                Content::Inline(bytes) => state
                    .blobs()
                    .write_bytes(bytes)
                    .await
                    .map_err(|e| ApiError::unavailable(&e)),
            }
        }
    }
}

/// Copies `node` into `parent` of a read-and-write SharePoint library, for `actor`, named `name`
/// or as it is: from inside the library or from anywhere else, as new items with their bytes.
/// Every byte is found before anything is made (see [`copy_bytes`]); then each folder is made
/// as [`create_folder`] makes one, and each file queued as a new file with its bytes. Judged as
/// [`tree::apply`] judges a copy: `view` on it, `add` on `parent`, a library or folder, never
/// into itself, folders on for a folder; the name is valid and free there ignoring case (`409
/// name_taken`: a copy into SharePoint is never numbered). What the person may not view is left
/// out. Answers the new node. If making stops part way, everything already made is taken back
/// with what was queued for it ([`undo_copy`]) before the error is answered.
///
/// # Errors
/// As judged; `409 source_item_not_held`, `423 held`, `413
/// source_file_too_large {limit}` over the organisation's largest file.
pub(crate) async fn copy_into(
    state: &AppState,
    actor: &User,
    node: NodeId,
    parent: NodeId,
    name: Option<&str>,
) -> Result<NodeId, ApiError> {
    let db = state.db();
    let (item, access) = tree::visible(db, actor, node).await?;
    tree::require(&access, Perms::VIEW)?;
    if !matches!(item.kind, NodeKind::Folder | NodeKind::Document) {
        return Err(AccessError::WrongPlace.into());
    }
    let library = match writable_place(db, actor.id, parent).await? {
        Place::External(Store::Queued(target)) => target.library,
        _ => return Err(ApiError::SharePointActionUnavailable),
    };
    let (place, place_access) = tree::visible(db, actor, parent).await?;
    if !matches!(place.kind, NodeKind::Library | NodeKind::Folder) {
        return Err(AccessError::WrongPlace.into());
    }
    tree::require(&place_access, Perms::ADD)?;
    if db.is_at_or_below(parent, node).await.map_err(unavailable)? {
        return Err(AccessError::IntoItself.into());
    }
    if item.kind == NodeKind::Folder && folders_off(db, parent).await? {
        return Err(AccessError::FoldersOff.into());
    }
    let asked = name.map_or(item.name.as_str(), str::trim);
    let new_name = match checked_name(db, &item, asked).await {
        Err(ApiError::WrongExtension) => return Err(ApiError::InvalidName),
        checked => checked?,
    };
    if !db
        .name_free(parent, &new_name, None)
        .await
        .map_err(unavailable)?
    {
        return Err(AccessError::NameTaken.into());
    }
    check_change(
        state,
        library,
        parent,
        &new_name,
        item.kind == NodeKind::Folder,
    )
    .await?;
    let limit = state.config().max_file_bytes;
    // The plan: what is copied, and every byte of it, before anything is made.
    let mut sources = vec![(item.clone(), None::<usize>, new_name)];
    let mut at = 0;
    while let Some((folder, _, _)) = sources.get(at) {
        let (folder_id, kind) = (folder.id, folder.kind);
        at += 1;
        if kind != NodeKind::Folder {
            continue;
        }
        let mut children = db.live_children(folder_id).await.map_err(unavailable)?;
        children.sort_by(|a, b| a.name.cmp(&b.name));
        for child in children {
            let viewable = db
                .effective_access(actor.id, child.id)
                .await
                .map_err(unavailable)?
                .is_some_and(|a| a.perms.contains(Perms::VIEW));
            if viewable && matches!(child.kind, NodeKind::Folder | NodeKind::Document) {
                let name = child.name.clone();
                sources.push((child, Some(at - 1), name));
            }
        }
    }
    let count = u64::try_from(sources.len()).unwrap_or(u64::MAX);
    if count > crate::s3_write::MOVE_MAX_OBJECTS {
        return Err(ApiError::SourceTooManyObjects(count));
    }
    let mut plan = Vec::with_capacity(sources.len());
    for (source, within, name) in sources {
        let file = match source.kind {
            NodeKind::Document => {
                let Some(document) = db.document(DocId(source.id.0)).await.map_err(unavailable)?
                else {
                    continue;
                };
                let held = copy_bytes(state, source.id).await?;
                if held.blob().size > limit {
                    return Err(ApiError::SourceFileTooLarge(limit));
                }
                tree::check_policies(db, parent, &name, Some(held.blob().size)).await?;
                Some((document.editor, held))
            }
            _ => None,
        };
        plan.push(CopyItem { within, name, file });
    }
    // Made in order, each folder before what is in it.
    let mut made: Vec<Option<NodeId>> = Vec::with_capacity(plan.len());
    for item in plan {
        let into = match item.within {
            Some(at) => match made.get(at).copied().flatten() {
                Some(folder) => folder,
                None => {
                    made.push(None);
                    continue;
                }
            },
            None => parent,
        };
        let new = match item.file {
            None => create_folder(state, actor, library, into, &item.name)
                .await
                .map(|folder| Some(folder.id)),
            Some((editor, held)) => {
                match create_staged(state, actor, into, &item.name, editor, held, false).await {
                    Ok(Created::Done { doc, .. }) => Ok(Some(NodeId(doc.0))),
                    Ok(Created::Failed(_)) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        };
        match new {
            Ok(new) => made.push(new),
            Err(e) => {
                // Everything made is inside the top: what is still as it was made goes, as the
                // server (see `crate::source_write::undo_copy`); what is left is answered.
                let Some(top) = made.first().copied().flatten() else {
                    return Err(e);
                };
                let count = made.iter().flatten().count();
                let left = match Made::record(state, top).await {
                    Ok(made) => crate::source_write::undo_copy(state, actor, &made).await,
                    Err(read) => {
                        eprintln!(
                            "sharecraft-server: a SharePoint copy that stopped was not read to be taken back: {}",
                            read.code()
                        );
                        count.max(1)
                    }
                };
                if left == 0 {
                    return Err(e);
                }
                let (status, code) = e.status_and_code();
                return Err(ApiError::SourceCopyIncomplete {
                    made: u64::try_from(left).unwrap_or(u64::MAX),
                    status,
                    code,
                });
            }
        }
    }
    made.first().copied().flatten().ok_or(ApiError::Unavailable)
}
