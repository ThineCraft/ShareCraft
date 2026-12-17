//! The interface DriveCraft syncs through, `/api/sync/v1` (design 5): the server's own
//! description, the exchange of a one-time code for a device key, who the key is, and the
//! libraries the person can open. Every route but `server` and `keys` asks for a
//! [`SyncCaller`], so a session cookie opens none of them.

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use collab_core::ids::NodeId;
use records::NodeKind;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, JsonBody};
use crate::AppState;
use crate::sync::{SyncCaller, sync_enabled};

/// How many libraries one page of `GET /libraries` holds at most.
const LIBRARY_PAGE: usize = 100;
/// How many children of a site are read at a time while looking for its libraries.
const CHILD_PAGE: u32 = 200;

/// The routes, to be nested under `/api/sync/v1`.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/server", get(server))
        .route("/keys", post(keys))
        .route("/me", get(me))
        .route("/libraries", get(libraries))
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
    Query(query): Query<LibraryQuery>,
) -> Result<Json<Value>, ApiError> {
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
                            .map_or_else(String::new, |role| role.name.clone()),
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
        (a.site_name.to_lowercase(), a.name.to_lowercase(), a.library.0).cmp(&(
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
