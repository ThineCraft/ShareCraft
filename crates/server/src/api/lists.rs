//! HTTP routes for list nodes and their resolved content types.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::NodeId;
use records::{Access, NodeKind, Perms, User};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::nodes::node_id;
use super::{ApiError, JsonBody, to_completion};
use crate::AppState;
use crate::auth::Signed;
use crate::lists::schema::SchemaSnapshot;
use crate::lists::{ResolvedGroup, ResolvedType};
use crate::tree;

/// The body of `POST /api/sites/{id}/lists`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewList {
    name: String,
    #[serde(rename = "type")]
    content_type: Uuid,
    description: String,
}

/// `POST /api/sites/{id}/lists {name, type, description}`: creates a list directly in the
/// site, using an organisation content type or a type belonging to that site. The caller needs
/// `manage_site`. Answers `201` with the list.
pub(crate) async fn create(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<NewList>,
) -> Result<Response, ApiError> {
    let site = node_id(&id)?;
    let actor = signed.session.user;
    let list = NodeId(Uuid::new_v4());
    let state_for_create = state.clone();
    let actor_for_create = actor.clone();
    to_completion(async move {
        tree::create_list(
            &state_for_create,
            &actor_for_create,
            site,
            list,
            &body.name,
            body.content_type,
            &body.description,
        )
        .await
        .map_err(ApiError::from)
    })
    .await?;
    // The list is committed, so the answer is 201 even if describing it fails now.
    let out = match list_out(&state, &actor, list, None).await {
        Ok(out) => out,
        Err(error) => {
            eprintln!(
                "sharecraft-server: new list {} could not be described: {error:?}",
                list.0
            );
            created_fallback(&state, list).await
        }
    };
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

/// The smallest description of a just-created list, for when the full one cannot be read.
async fn created_fallback(state: &AppState, list: NodeId) -> Value {
    let node = state.db().node(list).await.ok().flatten();
    let pending = state
        .db()
        .list(list.0)
        .await
        .ok()
        .flatten()
        .is_none_or(|row| row.structure_pending);
    json!({
        "id": list.0,
        "name": node.as_ref().map(|node| node.name.clone()),
        "site": node.as_ref().map(|node| node.site.0),
        "structure_pending": pending,
    })
}

/// `GET /api/lists/{id}`: returns one visible live list with its current resolved content type
/// and the caller's item permissions; `404` otherwise.
pub(crate) async fn show(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let list = node_id(&id)?;
    list_out(&state, &signed.session.user, list, None)
        .await
        .map(Json)
}

/// `GET /api/sites/{id}/lists`: the live lists in the site that the caller can view, by name.
pub(crate) async fn in_site(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let site = node_id(&id)?;
    let actor = signed.session.user;
    let (site_node, access) = tree::visible(state.db(), &actor, site).await?;
    if site_node.kind != NodeKind::Site {
        return Err(ApiError::NotFound);
    }
    tree::require(&access, Perms::VIEW)?;
    let mut nodes = state
        .db()
        .live_children(site)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    nodes.retain(|node| node.kind == NodeKind::List);
    nodes.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.0.cmp(&right.id.0))
    });
    // The schema is read from Git once for the whole listing.
    let schema = SchemaSnapshot::read(&state).await.map_err(ApiError::from)?;
    let mut lists = Vec::with_capacity(nodes.len());
    for node in nodes {
        match list_out(&state, &actor, node.id, Some(&schema)).await {
            Ok(list) => lists.push(list),
            Err(ApiError::NotFound | ApiError::Forbidden) => {}
            // One list that cannot be described is shown as unavailable, not the whole listing.
            Err(error) => {
                eprintln!(
                    "sharecraft-server: list {} could not be described: {error:?}",
                    node.id.0
                );
                lists.push(json!({
                    "id": node.id.0,
                    "name": node.name,
                    "site": node.site.0,
                    "unavailable": true,
                }));
            }
        }
    }
    Ok(Json(lists))
}

async fn list_out(
    state: &AppState,
    actor: &User,
    id: NodeId,
    schema: Option<&SchemaSnapshot>,
) -> Result<Value, ApiError> {
    let (node, access) = tree::visible(state.db(), actor, id).await?;
    if node.kind != NodeKind::List {
        return Err(ApiError::NotFound);
    }
    let list = state
        .db()
        .list(id.0)
        .await
        .map_err(|error| ApiError::unavailable(&error))?
        .ok_or(ApiError::NotFound)?;
    let content_type = state
        .db()
        .content_type(list.content_type)
        .await
        .map_err(|error| ApiError::unavailable(&error))?
        .ok_or(ApiError::Unavailable)?;
    let resolved = match schema {
        Some(schema) => schema.resolve(list.content_type),
        None => crate::lists::schema::resolved(state, list.content_type).await,
    }
    .map_err(ApiError::from)?;
    Ok(json!({
        "id": node.id.0,
        "name": node.name,
        "site": node.site.0,
        "type": {
            "id": content_type.record.id,
            "version": content_type.record.version,
            "name": content_type.record.name,
        },
        "resolved": resolved_out(&resolved),
        "can": permissions_out(&access),
        "structure_pending": list.structure_pending,
    }))
}

fn permissions_out(access: &Access) -> Value {
    json!({
        "add": access.can_add(),
        "edit": access.can_edit(),
        "delete": access.can_delete(),
        "manage": access.can_manage_site(),
    })
}

fn resolved_out(resolved: &ResolvedType) -> Value {
    json!({
        "id": resolved.id,
        "version": resolved.version,
        "chain": resolved.chain,
        "root": group_out(&resolved.root),
    })
}

fn group_out(group: &ResolvedGroup) -> Value {
    json!({
        "id": group.id,
        "name": group.name,
        "repeating": group.repeating,
        "fields": group.fields.iter().map(|field| json!({
            "column": field.column,
            "uses": field.uses,
        })).collect::<Vec<_>>(),
        "groups": group.groups.iter().map(group_out).collect::<Vec<_>>(),
    })
}
