//! The items of the sync interface and the change list that carries them (design 5.3, D252 to
//! D254): what DriveCraft polls to learn what changed in a library.
//!
//! The rule everything here follows (D254): an item the caller has no access to, at or below, is
//! never named. Whatever happened to it (a move out of sight, a lost permission, a rename), it is
//! answered as the bare `{id, removed: true, no_access: true}`. An item that is deleted, purged
//! or now in another library is the bare `{id, removed: true}`. A folder the caller may not open
//! but has access below is an ordinary folder item (as ShareCraft's own listings show it), so
//! the parents of what they can open are always delivered; its contents are named only if open
//! to them.

use std::collections::HashMap;

use axum::http::StatusCode;
use base64::Engine as _;
use collab_core::ids::{DocId, NodeId, UserId};
use records::{
    ChangeKind, ChangePos, ChangeRow, Cursor, Listed, NodeKind, PrincipalView, SyncNodeFacts, User,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::nodes::rfc3339;
use super::{ApiError, parse_id, to_completion};
use crate::AppState;
use crate::file_room::{SaveReply, check_upload};
use crate::room::Link;

/// How many rows one page of the change list reads, and how many items one page of a full
/// listing holds.
pub(crate) const PAGE: u32 = 500;
/// The most frames a page token may hold: the deepest folder nesting a listing follows.
const MAX_DEPTH: usize = 256;

/// One item of a library: a file or a folder as it is now, or a bare id that has gone.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum SyncItem {
    /// A file or folder the caller can open.
    Present(Box<Present>),
    /// Something removed, or no longer open to the caller: nothing but its id.
    Gone(Gone),
}

/// A file or folder the caller can open.
#[derive(Serialize)]
pub(crate) struct Present {
    id: NodeId,
    /// The parent node; the library's own id for an item at the top, and for the library itself.
    parent: NodeId,
    name: String,
    /// `file` or `folder`.
    kind: &'static str,
    size: u64,
    /// RFC 3339.
    modified: String,
    /// A file's current revision; a folder's newest change number.
    version: String,
    /// The content checksum (lower-case hex), as a download's `X-Sha256`; absent for a connected
    /// file the content store has not read yet, a file never saved, a version saved before the
    /// content store existed, and a folder.
    sha256: Option<String>,
    /// The item does not inherit its permissions.
    own_permissions: bool,
    removed: bool,
    no_access: bool,
    /// Permissions changed here: list this folder again (D254).
    relist: bool,
    /// The file is in a live editing session, or someone holds its editing seat.
    live: bool,
    /// Why the content cannot be read now: the reason the library page shows (D259).
    unavailable: Option<String>,
}

/// An item that is gone: `{id, removed: true}`, with `no_access: true` when it is gone from the
/// caller's view and not necessarily from the library.
#[derive(Serialize)]
pub(crate) struct Gone {
    id: NodeId,
    removed: bool,
    #[serde(skip_serializing_if = "is_false")]
    no_access: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn gone(id: NodeId, no_access: bool) -> SyncItem {
    SyncItem::Gone(Gone {
        id,
        removed: true,
        no_access,
    })
}

/// The answer to `GET /libraries/{id}/changes`: exactly one of `next` and `bookmark` is set.
#[derive(Serialize)]
pub(crate) struct ChangePage {
    items: Vec<SyncItem>,
    /// The `page` of the request that continues a full listing.
    next: Option<String>,
    /// The `after` of the next read: the library is up to date as of it.
    bookmark: Option<String>,
}

/// What a bookmark holds: the horizon (see [`records::Db::changes_after`]) to read from, and,
/// when a page ended inside a transaction, where in it; `since` is where the run of pages began.
#[derive(Serialize, Deserialize)]
struct Bookmark {
    at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<i64>,
}

impl Bookmark {
    /// The bookmark that is exactly the horizon `at`.
    fn at(at: i64) -> Bookmark {
        Bookmark {
            at,
            seq: None,
            since: None,
        }
    }

    fn pos(&self) -> ChangePos {
        ChangePos {
            at: self.at,
            seq: self.seq,
            since: self.since.unwrap_or(self.at).min(self.at),
        }
    }
}

impl From<ChangePos> for Bookmark {
    fn from(pos: ChangePos) -> Bookmark {
        Bookmark {
            at: pos.at,
            seq: pos.seq,
            since: (pos.seq.is_some()).then_some(pos.since),
        }
    }
}

/// Where a full listing stands: the horizon it started at, and the folders it is inside.
#[derive(Serialize, Deserialize)]
struct PageToken {
    at: i64,
    cursor: Vec<Frame>,
}

/// A folder being listed, and the child after which its listing goes on.
#[derive(Serialize, Deserialize)]
struct Frame {
    f: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<Cursor>,
}

/// An opaque token for `value`: base64url of its JSON.
fn encode<T: Serialize>(value: &T) -> Result<String, ApiError> {
    let json = serde_json::to_vec(value).map_err(|e| ApiError::unavailable(&e))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json))
}

/// The value a token of [`encode`] holds; `422 invalid_request` for anything else.
fn decode<T: for<'de> Deserialize<'de>>(token: &str) -> Result<T, ApiError> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| ApiError::InvalidRequest)?;
    serde_json::from_slice(&bytes).map_err(|_| ApiError::InvalidRequest)
}

/// Whether `doc` is being edited now: it has an open live session, or someone holds the editing
/// seat of its file session (the test an upload makes for `being_edited`).
async fn is_live(state: &AppState, doc: NodeId) -> bool {
    match state.rooms().link(DocId(doc.0)) {
        Some(Link::Live(_)) => true,
        Some(Link::File(link)) => matches!(
            check_upload(&link, None).await,
            Ok(Some(SaveReply::BeingEdited))
        ),
        Some(Link::Text(_)) | None => false,
    }
}

/// `node` as `user` sees it now, for the change `row` if the item is read for one.
///
/// Gone when it is deleted or purged, or is now in another library than the row's. A bare
/// `no_access` id when `user` may not open it now (no access, or none that includes viewing).
/// Otherwise its current name, parent, kind, size, version and flags; `relist` for an `Access`
/// change on a folder.
// The routes for one item (Task 5) read it this way; the change list reads many with `make`.
#[allow(dead_code)]
pub(crate) async fn item_for(
    state: &AppState,
    user: UserId,
    node: NodeId,
    row: Option<&ChangeRow>,
) -> Result<SyncItem, ApiError> {
    let facts = state
        .db()
        .sync_node_facts(&[node])
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    make(
        state,
        user,
        row.map(|row| row.library),
        node,
        facts.get(&node),
        row,
        None,
    )
    .await
}

/// How far `user` reaches a node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// They may open it.
    Open,
    /// A folder they may not open but have access below (as ShareCraft's own listings show it).
    Limited,
    /// Neither.
    Nothing,
}

/// [`item_for`] with the node's facts read already, and, if the caller knows it, how far `user`
/// reaches the node (`reach`).
async fn make(
    state: &AppState,
    user: UserId,
    library: Option<NodeId>,
    node: NodeId,
    facts: Option<&SyncNodeFacts>,
    row: Option<&ChangeRow>,
    reach: Option<Reach>,
) -> Result<SyncItem, ApiError> {
    let Some(facts) = facts else {
        return Ok(gone(node, false));
    };
    if facts.deleted || library.is_some_and(|library| facts.library != Some(library)) {
        return Ok(gone(node, false));
    }
    // A library is an item only as the root of its own listing, for a change of its access.
    let is_root = facts.kind == NodeKind::Library && library.is_none_or(|library| library == node);
    if !matches!(facts.kind, NodeKind::Document | NodeKind::Folder) && !is_root {
        return Ok(gone(node, false));
    }
    let reach = match reach {
        Some(reach) => reach,
        None => {
            let db = state.db();
            let unavailable = |e: records::DbError| ApiError::unavailable(&e);
            if db
                .effective_access(user, node)
                .await
                .map_err(unavailable)?
                .is_some_and(|access| access.can_view())
            {
                Reach::Open
            } else if facts.kind == NodeKind::Folder
                && db.path(user, node).await.map_err(unavailable)?.is_some()
            {
                Reach::Limited
            } else {
                Reach::Nothing
            }
        }
    };
    if reach == Reach::Nothing {
        return Ok(gone(node, true));
    }
    let file = facts.kind == NodeKind::Document;
    let relist = !file && row.is_some_and(|row| row.access || row.what == ChangeKind::Access);
    let changed = row.map_or(facts.seq, |row| Some(row.seq));
    // A file of a connected library: what its source (or its queued write) holds is its size,
    // version and checksum, as a download will carry them (D258 to D260).
    let external = facts.external.as_ref().filter(|_| file);
    let size = match external {
        Some(external) => u64::try_from(external.size).unwrap_or(0),
        None if file => u64::try_from(facts.size.unwrap_or(0)).unwrap_or(0),
        None => 0,
    };
    let modified_at = match external {
        Some(external) => external.modified_at.or(facts.modified_at),
        None => facts.modified_at,
    };
    Ok(SyncItem::Present(Box::new(Present {
        id: node,
        // The library itself, as the root of its listing, is its own parent (the doc comment of
        // `Present::parent`); the site above it is never named.
        parent: if is_root {
            node
        } else {
            facts.parent.unwrap_or(node)
        },
        name: facts.name.clone(),
        kind: if file { "file" } else { "folder" },
        size,
        // A file's modified time is the one its uploader sent, else the time of its revision.
        modified: rfc3339(Some(if file {
            modified_at.unwrap_or(facts.created_at)
        } else {
            row.map_or(facts.created_at, |row| row.at)
        }))
        .unwrap_or_default(),
        version: if file {
            external
                .and_then(|external| external.revision.clone())
                .or_else(|| facts.revision.clone())
                .unwrap_or_default()
        } else {
            changed.unwrap_or(0).to_string()
        },
        // A file of a connected library: absent until the content store has it, the first
        // download fills it (D260). Any other file: its current revision's stored content.
        sha256: match external {
            Some(external) => external.sha256.clone(),
            None if file => facts.sha256.clone(),
            None => None,
        },
        own_permissions: facts.unique_scope,
        removed: false,
        no_access: false,
        relist,
        live: file && is_live(state, node).await,
        unavailable: external.and_then(|external| external.unavailable.clone()),
    })))
}

/// How far the caller reaches a child that `children` listed for them: open to them, or (a
/// folder with no access of its own to them) on the way to something that is. `None` for what
/// they may not open, which no answer names.
fn listed_reach(child: &Listed) -> Option<Reach> {
    if child.role.as_ref().is_some_and(|access| access.can_view()) {
        Some(Reach::Open)
    } else if child.node.kind == NodeKind::Folder {
        Some(Reach::Limited)
    } else {
        None
    }
}

/// One item of a library as `user` sees it, for the routes that read a single item: `404` for
/// anything that is not an item of `library` open to them (removed, in another library, or
/// closed to them), exactly as for an id nobody ever made, so the two cannot be told apart
/// (D254). A folder they reach only through something below it is a folder item.
async fn open_item(
    state: &AppState,
    user: UserId,
    library: NodeId,
    node: NodeId,
) -> Result<Present, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    if !db.is_sync_library(library).await.map_err(unavailable)? {
        return Err(ApiError::NotFound);
    }
    let facts = db.sync_node_facts(&[node]).await.map_err(unavailable)?;
    match make(
        state,
        user,
        Some(library),
        node,
        facts.get(&node),
        None,
        None,
    )
    .await?
    {
        SyncItem::Present(present) => Ok(*present),
        SyncItem::Gone(_) => Err(ApiError::NotFound),
    }
}

/// `GET /libraries/{library}/items/{id}`: the item, as `user` sees it now.
pub(crate) async fn item(
    state: &AppState,
    user: UserId,
    library: NodeId,
    node: NodeId,
) -> Result<SyncItem, ApiError> {
    open_item(state, user, library, node)
        .await
        .map(|present| SyncItem::Present(Box::new(present)))
}

/// The answer to `GET /libraries/{library}/items/{id}/children`.
#[derive(Serialize)]
pub(crate) struct ItemPage {
    items: Vec<SyncItem>,
    /// The `page` of the request that continues the listing; none on the last page.
    next: Option<String>,
}

/// `GET /libraries/{library}/items/{id}/children?page=`: one page of the children of a folder
/// (or the library) that `user` may see, as `Db::children` shows them: what is open to them, and
/// folders with something open to them below. `404` for a folder they cannot reach at all.
pub(crate) async fn children_of(
    state: &AppState,
    user: UserId,
    library: NodeId,
    folder: NodeId,
    page: Option<&str>,
) -> Result<ItemPage, ApiError> {
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let parent = open_item(state, user, library, folder).await?;
    if parent.kind != "folder" && folder != library {
        return Err(ApiError::NotFound);
    }
    let after = match page {
        Some(page) => Some(decode::<Cursor>(page)?),
        None => None,
    };
    let db = state.db();
    let Some((children, next)) = db
        .children(user, folder, after.as_ref(), PAGE)
        .await
        .map_err(unavailable)?
    else {
        return Err(ApiError::NotFound);
    };
    let ids: Vec<NodeId> = children.iter().map(|child| child.node.id).collect();
    let facts = db.sync_node_facts(&ids).await.map_err(unavailable)?;
    let mut items = Vec::with_capacity(children.len());
    for child in &children {
        if let Some(reach) = listed_reach(child)
            && matches!(child.node.kind, NodeKind::Document | NodeKind::Folder)
        {
            items.push(
                make(
                    state,
                    user,
                    Some(library),
                    child.node.id,
                    facts.get(&child.node.id),
                    None,
                    Some(reach),
                )
                .await?,
            );
        }
    }
    Ok(ItemPage {
        items,
        next: next.as_ref().map(encode).transpose()?,
    })
}

/// `GET /libraries/{library}/items/{id}/child?name=`: the child of the folder named `name`
/// (case ignored, as sibling names are unique), if `user` may see it; `404` otherwise.
pub(crate) async fn child_named(
    state: &AppState,
    user: UserId,
    library: NodeId,
    folder: NodeId,
    name: &str,
) -> Result<SyncItem, ApiError> {
    let parent = open_item(state, user, library, folder).await?;
    if parent.kind != "folder" && folder != library {
        return Err(ApiError::NotFound);
    }
    let child = state
        .db()
        .live_child_named(folder, name)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    item(state, user, library, child.id).await
}

/// The account of `user`, for the checks and events of a write.
async fn actor_of(state: &AppState, user: UserId) -> Result<User, ApiError> {
    state
        .db()
        .user(user)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotSignedIn)
}

/// Succeeds if `folder` is a folder `user` may open in `library`, or the library itself; `404`
/// for what they may not open, `wrong_place` for a file.
async fn open_folder(
    state: &AppState,
    user: UserId,
    library: NodeId,
    folder: NodeId,
) -> Result<(), ApiError> {
    let found = open_item(state, user, library, folder).await?;
    if found.kind != "folder" && folder != library {
        return Err(ApiError::WrongPlace);
    }
    Ok(())
}

/// The folder named `name` in `parent`, as the item `user` sees, if there is one that is open to
/// them. Anything else with the name (a file, or something they may not open) is not answered
/// here: the caller goes on to make the folder, which checks the permission first and then says
/// `name_taken` as the browser does, so the name of a hidden item is not told to someone who may
/// not add anything.
async fn existing_folder(
    state: &AppState,
    user: UserId,
    library: NodeId,
    parent: NodeId,
    name: &str,
) -> Result<Option<SyncItem>, ApiError> {
    let Some(found) = state
        .db()
        .live_child_named(parent, name)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok(None);
    };
    match open_item(state, user, library, found.id).await {
        Ok(present) if present.kind == "folder" => Ok(Some(SyncItem::Present(Box::new(present)))),
        Ok(_) | Err(ApiError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `POST /libraries/{library}/items/{parent}/folders {name}`: the folder named `name` in
/// `parent`, made if there is none (`201`), as it is if there is one (`200`); `409 name_taken`
/// when a file has the name. Made as `POST /api/nodes/{id}/children` makes a folder: the same
/// checks (`add` on the parent, the library's connection to a source) and errors.
pub(crate) async fn create_folder(
    state: &AppState,
    user: UserId,
    library: NodeId,
    parent: NodeId,
    name: &str,
) -> Result<(StatusCode, SyncItem), ApiError> {
    open_folder(state, user, library, parent).await?;
    let name = name.trim();
    if !name.is_empty()
        && let Some(found) = existing_folder(state, user, library, parent, name).await?
    {
        return Ok((StatusCode::OK, found));
    }
    let actor = actor_of(state, user).await?;
    match super::nodes::create_node(state, actor, parent, NodeKind::Folder, name.to_owned()).await {
        Ok(node) => Ok((
            StatusCode::CREATED,
            item(state, user, library, node.id).await?,
        )),
        // Made by someone else meanwhile: the one that won is the answer.
        Err(ApiError::NameTaken) => existing_folder(state, user, library, parent, name)
            .await?
            .map(|found| (StatusCode::OK, found))
            .ok_or(ApiError::NameTaken),
        Err(e) => Err(e),
    }
}

/// The body of `PATCH /libraries/{library}/items/{id}`.
#[derive(Deserialize)]
pub(crate) struct ChangeBody {
    /// The library or folder to move the item into.
    parent: Option<String>,
    /// The item's new name.
    name: Option<String>,
    /// The `version` of the item the change was decided from.
    version: String,
}

/// Succeeds if `version` is the version `present` has now: otherwise `409 stale_version`.
fn judge_version(present: &Present, version: &str) -> Result<(), ApiError> {
    if present.version != version {
        return Err(ApiError::StaleVersion);
    }
    Ok(())
}

/// `PATCH /libraries/{library}/items/{id} {parent?, name?, version}`: renames the item, moves it
/// into `parent` (a folder or the library, open to `user`), or both, as `PATCH /api/nodes/{id}`
/// does (the same checks and errors), unless the item changed since `version` (`409
/// stale_version`, nothing done). The item as it is then.
pub(crate) async fn change(
    state: &AppState,
    user: UserId,
    library: NodeId,
    node: NodeId,
    body: ChangeBody,
) -> Result<SyncItem, ApiError> {
    let present = open_item(state, user, library, node).await?;
    if node == library {
        return Err(ApiError::Forbidden);
    }
    judge_version(&present, &body.version)?;
    let parent = match &body.parent {
        Some(parent) => {
            let parent = NodeId(parse_id(parent)?);
            open_folder(state, user, library, parent).await?;
            Some(parent)
        }
        None => None,
    };
    let actor = actor_of(state, user).await?;
    super::nodes::change_node(state.clone(), actor, node, body.name, parent).await?;
    item(state, user, library, node).await
}

/// `DELETE /libraries/{library}/items/{id}?version=`: the item (with everything in a folder) to
/// the recycle bin, as `DELETE /api/nodes/{id}` does (the same checks and errors), unless it
/// changed since `version` (`409 stale_version`, nothing done).
pub(crate) async fn remove(
    state: &AppState,
    user: UserId,
    library: NodeId,
    node: NodeId,
    version: Option<&str>,
) -> Result<(), ApiError> {
    let present = open_item(state, user, library, node).await?;
    if node == library {
        return Err(ApiError::Forbidden);
    }
    judge_version(&present, version.ok_or(ApiError::InvalidRequest)?)?;
    let actor = actor_of(state, user).await?;
    let state = state.clone();
    to_completion(async move { super::nodes::delete_checked(&state, &actor, node).await }).await
}

/// How many items one `POST /permissions` may ask about.
const MAX_PERMISSIONS: usize = 20;

/// The body of `POST /libraries/{library}/permissions`.
#[derive(Deserialize)]
pub(crate) struct PermissionsBody {
    ids: Vec<String>,
}

/// `POST /libraries/{library}/permissions {ids}`: for each of at most [`MAX_PERMISSIONS`] items,
/// who has which roles there, as far as `user` may see: a person who manages access to the item
/// sees every assignment on the scope it takes its access from; anyone else only their own. An
/// item `user` may not open, or that is not there, answers `{id, error: "not_found"}`, the same
/// for both (D254).
pub(crate) async fn permissions(
    state: &AppState,
    user: UserId,
    library: NodeId,
    body: PermissionsBody,
) -> Result<Value, ApiError> {
    if body.ids.len() > MAX_PERMISSIONS {
        return Err(ApiError::InvalidRequest);
    }
    let mut results = Vec::with_capacity(body.ids.len());
    for text in &body.ids {
        let node = match parse_id(text) {
            Ok(id) => NodeId(id),
            Err(_) => {
                results.push(json!({ "id": text, "error": "not_found" }));
                continue;
            }
        };
        match open_item(state, user, library, node).await {
            Ok(_) => results.push(json!({
                "id": text,
                "permissions": permissions_on(state, user, node).await?,
            })),
            Err(ApiError::NotFound) => {
                results.push(json!({ "id": text, "error": "not_found" }));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(json!({ "results": results }))
}

/// The assignments `user` may see on `node`: all of them on the scope it takes its access from
/// if they manage access to it, otherwise their own.
async fn permissions_on(
    state: &AppState,
    user: UserId,
    node: NodeId,
) -> Result<Vec<Value>, ApiError> {
    let db = state.db();
    let held = db
        .effective_access(user, node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let Some(held) = held else {
        // A folder they reach only through something below it: nothing is theirs there.
        return Ok(Vec::new());
    };
    if !held.can_manage_access() {
        let me = actor_of(state, user).await?;
        return Ok(vec![json!({
            "kind": "user",
            "id": me.id.0.to_string(),
            "name": me.name,
            "email": me.email,
            "roles": held.roles.iter().map(|role| role.id.clone()).collect::<Vec<_>>(),
        })]);
    }
    let access = db.access(user, node).await?;
    let emails: HashMap<UserId, String> = access
        .grants
        .iter()
        .map(|grant| (grant.user.id, grant.user.email.clone()))
        .collect();
    Ok(access
        .assignments
        .iter()
        .map(|view| {
            let (kind, id, name, email) = match &view.principal {
                PrincipalView::User(person) => (
                    "user",
                    person.id.0.to_string(),
                    Some(person.name.clone()),
                    emails.get(&person.id).cloned(),
                ),
                PrincipalView::Group { id, name, .. } => {
                    ("group", id.0.to_string(), Some(name.clone()), None)
                }
                PrincipalView::HiddenGroup(id) => ("group", id.0.to_string(), None, None),
                PrincipalView::Link { link, .. } => ("link", link.to_string(), None, None),
            };
            json!({
                "kind": kind,
                "id": id,
                "name": name,
                "email": email,
                "roles": [view.role.id.clone()],
            })
        })
        .collect())
}

/// The name of the file `node` of `library`, if `user` may open it: `404` for a folder, and for
/// everything [`item`] answers `404`. For the routes that send its bytes.
pub(crate) async fn file_name(
    state: &AppState,
    user: UserId,
    library: NodeId,
    node: NodeId,
) -> Result<String, ApiError> {
    let present = open_item(state, user, library, node).await?;
    if present.kind == "file" {
        Ok(present.name)
    } else {
        Err(ApiError::NotFound)
    }
}

/// `GET /libraries/{library}/changes`, for `user`.
///
/// With `page` the full listing goes on from that token. Without `after` a listing starts: the
/// horizon is read first, the library is walked as `user` (folders before their contents, at
/// most [`PAGE`] items a page), and every page answers `next` except the last, which answers
/// `bookmark` = that horizon, so nothing changed while it ran is missed.
///
/// With `after` (a bookmark), the changes since it: `410 start_again` below the library's floor;
/// otherwise every changed item once, newest state, and always `bookmark` (never `next`): the
/// client reads again from it until `items` is empty. A page holds at most [`PAGE`] items, even
/// when one transaction changed more; the bookmark then points into that transaction.
pub(crate) async fn changes(
    state: &AppState,
    user: UserId,
    library: NodeId,
    after: Option<&str>,
    page: Option<&str>,
) -> Result<ChangePage, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    // A live document library the caller can open itself; limited access (only somewhere below)
    // is not opening it. Anything else is not there, for them.
    if !db.is_sync_library(library).await.map_err(unavailable)?
        || !db
            .effective_access(user, library)
            .await
            .map_err(unavailable)?
            .is_some_and(|access| access.can_view())
    {
        return Err(ApiError::NotFound);
    }
    if let Some(page) = page {
        let token: PageToken = decode(page)?;
        if token.cursor.is_empty() || token.cursor.len() > MAX_DEPTH {
            return Err(ApiError::InvalidRequest);
        }
        return list_page(state, user, library, token.at, token.cursor).await;
    }
    let Some(after) = after else {
        let at = db.latest_change(library).await.map_err(unavailable)?;
        let top = vec![Frame {
            f: library,
            a: None,
        }];
        return list_page(state, user, library, at, top).await;
    };
    let from = decode::<Bookmark>(after)?.pos();
    if from.at < db.change_floor(library).await.map_err(unavailable)? {
        return Err(ApiError::StartAgain);
    }
    let (rows, bookmark) = db
        .changes_after(library, from, PAGE)
        .await
        .map_err(unavailable)?;
    let nodes: Vec<NodeId> = rows.iter().map(|row| row.node).collect();
    let facts = db.sync_node_facts(&nodes).await.map_err(unavailable)?;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(
            make(
                state,
                user,
                Some(library),
                row.node,
                facts.get(&row.node),
                Some(row),
                None,
            )
            .await?,
        );
    }
    Ok(ChangePage {
        items,
        next: None,
        bookmark: Some(encode(&Bookmark::from(bookmark))?),
    })
}

/// The next page of the full listing of `library` from `stack` (the folders being listed, the
/// innermost last), started at the horizon `at`.
async fn list_page(
    state: &AppState,
    user: UserId,
    library: NodeId,
    at: i64,
    mut stack: Vec<Frame>,
) -> Result<ChangePage, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let mut items = Vec::new();
    while items.len() < PAGE as usize {
        let Some(top) = stack.last() else { break };
        let (folder, mut last) = (top.f, top.a.clone());
        let room = u32::try_from((PAGE as usize).saturating_sub(items.len())).unwrap_or(1);
        let listed = db
            .children(user, folder, last.as_ref(), room)
            .await
            .map_err(unavailable)?;
        // A folder that has gone, or that the caller can no longer reach, ends its frame.
        let Some((children, next)) = listed else {
            stack.pop();
            continue;
        };
        let ids: Vec<NodeId> = children.iter().map(|child| child.node.id).collect();
        let facts = db.sync_node_facts(&ids).await.map_err(unavailable)?;
        let mut inside = None;
        for child in &children {
            let node = &child.node;
            last = Some(Cursor::by_name(
                i16::from(node.kind == NodeKind::Document),
                node.name.clone(),
                node.id,
            ));
            // What `children` shows is open to the caller, or (a folder with no access of its
            // own to the caller) on the way to something that is: limited access. Both are
            // items, so every item's parent has been delivered before it.
            if let Some(reach) = listed_reach(child)
                && matches!(node.kind, NodeKind::Document | NodeKind::Folder)
            {
                items.push(
                    make(
                        state,
                        user,
                        Some(library),
                        node.id,
                        facts.get(&node.id),
                        None,
                        Some(reach),
                    )
                    .await?,
                );
            }
            if node.kind == NodeKind::Folder {
                // The folder is listed before its contents: go in now, and come back for the
                // rest of this page afterwards.
                inside = Some(node.id);
                break;
            }
        }
        if let Some(frame) = stack.last_mut() {
            frame.a = last;
        }
        match inside {
            Some(folder) if stack.len() < MAX_DEPTH => stack.push(Frame { f: folder, a: None }),
            Some(_) => return Err(ApiError::Unavailable),
            None if next.is_none() => {
                stack.pop();
            }
            None => {}
        }
    }
    if stack.is_empty() {
        Ok(ChangePage {
            items,
            next: None,
            bookmark: Some(encode(&Bookmark::at(at))?),
        })
    } else {
        Ok(ChangePage {
            items,
            next: Some(encode(&PageToken { at, cursor: stack })?),
            bookmark: None,
        })
    }
}
