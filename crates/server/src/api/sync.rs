//! The interface DriveCraft syncs through, `/api/sync/v1` (design 5): the server's own
//! description, the exchange of a one-time code for a device key, who the key is, and the
//! libraries the person can open. Every route but `server`, `POST /keys` and `DELETE /keys/current`
//! asks for a [`SyncCaller`], so a session cookie opens none of them; `keys/current` takes the
//! device key alone (an `OwnKey`), so a computer can remove its own key even while desktop sync is
//! off, and it is not paced.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::header::RANGE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use collab_core::ids::{DocId, NodeId, UserId};
use records::{DeviceKey, NodeKind, is_loopback_redirect};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::content::query_of;
use super::nodes::rfc3339;
use super::sync_items;
use super::{ApiError, JsonBody, parse_id, to_completion};
use crate::AppState;
use crate::auth::Signed;
use crate::sync::{OwnKey, SyncCaller, sync_enabled, with_device};
use crate::sync_runs::around;

/// The longest device name, challenge or state a page may send, as the records layer keeps them.
const MAX_DEVICE_NAME: usize = 100;
const MAX_TEXT: usize = 512;

/// How many libraries one page of `GET /libraries` holds at most.
const LIBRARY_PAGE: usize = 100;
/// How many children of a site are read at a time while looking for its libraries.
const CHILD_PAGE: u32 = 200;

/// The routes, to be nested under `/api/sync/v1`.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/server", get(server))
        .route("/keys", post(keys))
        .route("/keys/current", delete(remove_this_key))
        .route("/me", get(me))
        .route("/libraries", get(libraries))
        .route("/libraries/{id}/changes", get(changes))
        .route(
            "/libraries/{library}/items/{id}",
            get(item).patch(item_change).delete(item_remove),
        )
        .route("/libraries/{library}/items/{id}/folders", post(item_folder))
        .route("/runs/{id}/end", post(run_end))
        .route("/libraries/{library}/permissions", post(permissions))
        .route(
            "/libraries/{library}/items/{id}/children",
            get(item_children),
        )
        .route("/libraries/{library}/items/{id}/child", get(item_child))
        .route("/libraries/{library}/items/{id}/content", get(item_content))
}

/// The query of `GET /libraries/{library}/items/{id}/children`.
#[derive(Deserialize)]
struct PageQuery {
    /// The `next` of the page before.
    page: Option<String>,
}

/// The query of `GET /libraries/{library}/items/{id}/child`.
#[derive(Deserialize)]
struct NameQuery {
    name: String,
}

/// `GET /libraries/{library}/items/{id}`: one item as the person sees it. `404` for anything
/// not open to them, as for an id that does not exist.
async fn item(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
) -> Result<Json<sync_items::SyncItem>, ApiError> {
    sync_items::item(
        &state,
        caller.user,
        NodeId(parse_id(&library)?),
        NodeId(parse_id(&id)?),
    )
    .await
    .map(Json)
}

/// The body of `POST /libraries/{library}/items/{id}/folders`.
#[derive(Deserialize)]
struct NewFolder {
    name: String,
}

/// `POST /libraries/{library}/items/{id}/folders {name}`: the folder of that name in the folder,
/// made if there is none (`201`), else as it is (`200`). `409 name_taken` for a file's name.
async fn item_folder(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    JsonBody(body): JsonBody<NewFolder>,
) -> Result<(StatusCode, Json<sync_items::SyncItem>), ApiError> {
    let (library, parent) = (NodeId(parse_id(&library)?), NodeId(parse_id(&id)?));
    let (status, made) = with_device(
        Some(caller.device),
        around(
            caller.run,
            sync_items::create_folder(&state, caller.user, library, parent, &body.name),
        ),
    )
    .await?;
    Ok((status, Json(made)))
}

/// `PATCH /libraries/{library}/items/{id} {parent?, name?, version}`: moves and renames; `409
/// stale_version` when the item changed since `version`.
async fn item_change(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    JsonBody(body): JsonBody<sync_items::ChangeBody>,
) -> Result<Json<sync_items::SyncItem>, ApiError> {
    let (library, node) = (NodeId(parse_id(&library)?), NodeId(parse_id(&id)?));
    with_device(
        Some(caller.device),
        around(
            caller.run,
            sync_items::change(&state, caller.user, library, node, body),
        ),
    )
    .await
    .map(Json)
}

/// The query of `DELETE /libraries/{library}/items/{id}`.
#[derive(Deserialize)]
struct VersionQuery {
    version: Option<String>,
}

/// `DELETE /libraries/{library}/items/{id}?version=`: to the recycle bin; `409 stale_version`
/// when the item changed since `version`. `204`.
async fn item_remove(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    query: Result<Query<VersionQuery>, QueryRejection>,
) -> Result<StatusCode, ApiError> {
    let query = query_of(query)?;
    let (library, node) = (NodeId(parse_id(&library)?), NodeId(parse_id(&id)?));
    with_device(
        Some(caller.device),
        around(
            caller.run,
            sync_items::remove(&state, caller.user, library, node, query.version.as_deref()),
        ),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /runs/{id}/end`: the sync run `id` of the caller is over (D261): its writes waiting for
/// a GitHub commit go together at the next turn. `204` always, also for a run the caller never
/// began (the id is the client's, so another person's run is never ended by it, and never
/// revealed).
async fn run_end(caller: SyncCaller, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    crate::sync_runs::end(caller.user, parse_id(&id)?);
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /libraries/{library}/permissions {ids}`: who has which roles on each of at most 20
/// items, as far as the person may see.
async fn permissions(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path(library): Path<String>,
    JsonBody(body): JsonBody<sync_items::PermissionsBody>,
) -> Result<Json<Value>, ApiError> {
    sync_items::permissions(&state, caller.user, NodeId(parse_id(&library)?), body)
        .await
        .map(Json)
}

/// `GET /libraries/{library}/items/{id}/children?page=`: one page of a folder's contents.
async fn item_children(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<sync_items::ItemPage>, ApiError> {
    let query = query_of(query)?;
    sync_items::children_of(
        &state,
        caller.user,
        NodeId(parse_id(&library)?),
        NodeId(parse_id(&id)?),
        query.page.as_deref(),
    )
    .await
    .map(Json)
}

/// `GET /libraries/{library}/items/{id}/child?name=`: the child of a folder with that name
/// (case ignored), or `404`.
async fn item_child(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    query: Result<Query<NameQuery>, QueryRejection>,
) -> Result<Json<sync_items::SyncItem>, ApiError> {
    let query = query_of(query)?;
    sync_items::child_named(
        &state,
        caller.user,
        NodeId(parse_id(&library)?),
        NodeId(parse_id(&id)?),
        &query.name,
    )
    .await
    .map(Json)
}

/// `GET /libraries/{library}/items/{id}/content`: the file's bytes (a byte range if asked), with
/// `X-Version` and `X-Sha256`. `404` for a folder or anything not open to the person.
async fn item_content(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path((library, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let node = NodeId(parse_id(&id)?);
    let name =
        sync_items::file_name(&state, caller.user, NodeId(parse_id(&library)?), node).await?;
    super::content::sync_download(&state, DocId(node.0), &name, headers.get(RANGE)).await
}

/// The query of `GET /libraries/{id}/changes`.
#[derive(Deserialize)]
struct ChangesQuery {
    /// A bookmark: read the changes since it.
    after: Option<String>,
    /// The `next` of the page before, while a full listing goes on.
    page: Option<String>,
}

/// `GET /libraries/{id}/changes?after=&page=`: what changed in a library (D252 to D254). See
/// [`sync_items::changes`]. `404` for a library that is not a document library the person can
/// open, `410 start_again` for a bookmark the library's change list no longer reaches back to.
async fn changes(
    State(state): State<AppState>,
    caller: SyncCaller,
    Path(id): Path<String>,
    query: Result<Query<ChangesQuery>, QueryRejection>,
) -> Result<Json<sync_items::ChangePage>, ApiError> {
    let query = query_of(query)?;
    let library = NodeId(parse_id(&id)?);
    sync_items::changes(
        &state,
        caller.user,
        library,
        query.after.as_deref(),
        query.page.as_deref(),
    )
    .await
    .map(Json)
}

/// `GET /server`: what this server is, which interface versions it offers, whether sync is on,
/// and where a person allows a PC. No key needed: it is how DriveCraft checks that an address
/// is a ShareCraft server at all.
async fn server(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "name": "ShareCraft",
        "versions": ["v1"],
        "sync": sync_enabled(state.db()).await?,
        "connect": "/connect-device",
    })))
}

/// The body of `POST /keys`. No `Debug`: it holds the verifier.
#[derive(Deserialize)]
struct Redeem {
    code: String,
    verifier: String,
}

/// `POST /keys`: spends the one-time code for the PC's key, shown here and never again.
/// `400 invalid_code` for a code that is unknown, used, over two minutes old, or asked for
/// with another verifier, or whose account is disabled.
async fn keys(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Redeem>,
) -> Result<Json<Value>, ApiError> {
    if !sync_enabled(state.db()).await? {
        return Err(ApiError::SyncOff);
    }
    match state
        .db()
        .redeem_device_code(&body.code, &body.verifier)
        .await
    {
        Ok(Some((made, key))) => Ok(Json(json!({ "key": key, "id": made.id }))),
        Ok(None) => Err(ApiError::InvalidCode),
        Err(e) => Err(ApiError::unavailable(&e)),
    }
}

/// The body of `POST /api/devices/codes`. No `Debug`: nothing here is worth logging.
#[derive(Deserialize)]
pub(super) struct NewCode {
    /// Where DriveCraft listens: a loopback address.
    redirect: String,
    /// The PKCE challenge of the verifier DriveCraft keeps.
    challenge: String,
    /// The PC's name.
    device: String,
    /// What DriveCraft asked to have handed back unchanged.
    #[serde(default)]
    state: String,
}

/// `text` as a query value: everything but letters, digits and `-._~` as `%XX`.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `redirect` with `code` and `state` added to its query (any fragment is dropped; DriveCraft's
/// own page never reads one).
fn redirect_with_code(redirect: &str, code: &str, state: &str) -> String {
    let base = redirect.split('#').next().unwrap_or(redirect);
    let joiner = if base.contains('?') { '&' } else { '?' };
    let mut location = format!("{base}{joiner}code={}", percent_encode(code));
    if !state.is_empty() {
        location.push_str("&state=");
        location.push_str(&percent_encode(state));
    }
    location
}

/// `POST /api/devices/codes`: the person at the Allow page said yes. Makes the one-time code for
/// their PC and answers `{location}`, the loopback address with the code and the state added,
/// which the page opens. `422 invalid_redirect` for any address but `http://127.0.0.1` or
/// `http://[::1]`; `403 sync_off` while sync is off. A session cookie only: a device key is no
/// session.
pub(super) async fn make_code(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(body): JsonBody<NewCode>,
) -> Result<Json<Value>, ApiError> {
    if !is_loopback_redirect(&body.redirect) || body.redirect.len() > MAX_TEXT {
        return Err(ApiError::InvalidRedirect);
    }
    let device = body.device.trim();
    if device.is_empty()
        || device.chars().count() > MAX_DEVICE_NAME
        || body.challenge.is_empty()
        || body.challenge.len() > MAX_TEXT
        || body.state.len() > MAX_TEXT
    {
        return Err(ApiError::BadRequest);
    }
    if !sync_enabled(state.db()).await? {
        return Err(ApiError::SyncOff);
    }
    let code = state
        .db()
        .add_device_code(
            signed.session.user.id,
            device,
            &body.challenge,
            &body.redirect,
        )
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(json!({
        "location": redirect_with_code(&body.redirect, &code, &body.state),
    })))
}

/// One PC, as the Computers page shows it. Never the key.
fn device_json(key: &DeviceKey) -> Value {
    json!({
        "id": key.id,
        "device": key.device,
        "created_at": rfc3339(Some(key.created_at)),
        "last_used_at": rfc3339(key.last_used_at),
    })
}

/// `GET /api/me/devices`: the signed-in person's PCs, oldest first.
pub(super) async fn my_devices(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    devices_json(&state, signed.session.user.id).await
}

/// `GET /api/users/{id}/devices`: the PCs of any person. Administrators only.
pub(super) async fn devices_of(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    devices_json(&state, UserId(parse_id(&id)?)).await
}

async fn devices_json(state: &AppState, user: UserId) -> Result<Json<Value>, ApiError> {
    let keys = state
        .db()
        .device_keys_of(user)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(Value::Array(keys.iter().map(device_json).collect())))
}

/// `DELETE /api/me/devices/{id}`: removes one of the signed-in person's PCs, so its key is
/// refused from now on. `404` if they have no such PC.
pub(super) async fn remove_my_device(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let user = signed.session.user.id;
    remove(state, user, user, parse_id(&id)?).await
}

/// `DELETE /api/users/{id}/devices/{key}`: removes a PC of any person. Administrators only;
/// the record names the administrator.
pub(super) async fn remove_device_of(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, key)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    remove(state, signed.session.user.id, user, parse_id(&key)?).await
}

async fn remove(
    state: AppState,
    actor: UserId,
    user: UserId,
    key: Uuid,
) -> Result<StatusCode, ApiError> {
    // On its own task: a key removed is removed even if the request is cancelled.
    let removed = to_completion(async move {
        state
            .db()
            .remove_device_key_by(actor, user, key)
            .await
            .map_err(|e| ApiError::unavailable(&e))
    })
    .await?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// `DELETE /keys/current`: a PC signing out removes its own key, the same way the Computers page
/// does (same query, same record). Every later call with the key is `401`. A computer can always
/// remove its own key: this route asks for [`OwnKey`], so it opens while desktop sync is off and
/// is not paced. A key removed by someone else between the check and the removal is `401`.
pub(crate) async fn remove_this_key(
    caller: OwnKey,
    State(state): State<AppState>,
) -> Result<StatusCode, ApiError> {
    match remove(state, caller.user, caller.user, caller.key).await {
        Err(ApiError::NotFound) => Err(ApiError::NotSignedIn),
        other => other,
    }
}

/// Refuses everyone but administrators.
fn require_admin(signed: &Signed) -> Result<(), ApiError> {
    if signed.session.user.is_admin {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// `GET /me`: the person the key signs in as: id, name, e-mail and the organisation groups they
/// belong to.
async fn me(State(state): State<AppState>, caller: SyncCaller) -> Result<Json<Value>, ApiError> {
    let db = state.db();
    let user = db
        .user(caller.user)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotSignedIn)?;
    let groups = db
        .named_groups_of(caller.user)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(json!({
        "id": user.id.0,
        "name": user.name,
        "email": user.email,
        "groups": groups
            .into_iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect::<Vec<_>>(),
    })))
}

/// The query of `GET /libraries`.
#[derive(Deserialize)]
struct LibraryQuery {
    /// The `next` of the page before.
    after: Option<Uuid>,
}

/// A library the person can open, before its facts are read.
struct Candidate {
    site: NodeId,
    site_name: String,
    library: NodeId,
    name: String,
    role: String,
}

/// `GET /libraries?after=`: every document library the person can open (D258), in order of site
/// name, then library name, a page at a time; `next` is the `after` of the following page, or
/// null at the end. Image, template and asset libraries are left out, and so are lists (D267).
/// A library the person may not open is never named.
async fn libraries(
    State(state): State<AppState>,
    caller: SyncCaller,
    query: Result<Query<LibraryQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let query = query_of(query)?;
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let mut found = Vec::new();
    for (site, _) in db.sites_for(caller.user).await.map_err(unavailable)? {
        let mut after = None;
        loop {
            let Some((children, next)) = db
                .children(caller.user, site.id, after.as_ref(), CHILD_PAGE)
                .await
                .map_err(unavailable)?
            else {
                break;
            };
            for child in children {
                // Access to the library itself: limited access (only somewhere below) is not
                // opening it.
                if child.node.kind == NodeKind::Library
                    && let Some(access) = child.role
                {
                    found.push(Candidate {
                        site: site.id,
                        site_name: site.name.clone(),
                        library: child.node.id,
                        name: child.node.name,
                        role: access
                            .roles
                            .first()
                            .map_or_else(String::new, |role| role.id.clone()),
                    });
                }
            }
            match next {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }
    }
    found.sort_by(|a, b| {
        (
            a.site_name.to_lowercase(),
            a.name.to_lowercase(),
            a.library.0,
        )
            .cmp(&(
                b.site_name.to_lowercase(),
                b.name.to_lowercase(),
                b.library.0,
            ))
    });
    // The page starts after the library `after` names; one that has gone starts at the top.
    let start = query
        .after
        .and_then(|id| found.iter().position(|c| c.library.0 == id))
        .map_or(0, |at| at + 1);
    let mut page = Vec::new();
    let mut more = false;
    for candidate in found.into_iter().skip(start) {
        let Some(facts) = db
            .sync_library_facts(candidate.library)
            .await
            .map_err(unavailable)?
        else {
            continue;
        };
        if page.len() == LIBRARY_PAGE {
            more = true;
            break;
        }
        page.push((candidate, facts));
    }
    let next = if more {
        page.last().map(|(candidate, _)| candidate.library.0)
    } else {
        None
    };
    let libraries: Vec<Value> = page
        .into_iter()
        .map(|(candidate, facts)| {
            json!({
                "id": candidate.library.0,
                "site": { "id": candidate.site.0, "name": candidate.site_name },
                "name": candidate.name,
                "kind": facts.kind,
                "read_only": facts.read_only,
                "on_demand": facts.on_demand,
                "size": facts.size,
                "files": facts.files,
                "role": candidate.role,
            })
        })
        .collect();
    Ok(Json(json!({ "libraries": libraries, "next": next })))
}
