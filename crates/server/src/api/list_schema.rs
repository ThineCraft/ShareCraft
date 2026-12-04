//! HTTP routes for reusable columns and content types.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::NodeId;
use records::{NodeKind, Perms, User};
use revisions::{ColumnKind, FieldUse, GroupDef, Level, TypeChange};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, JsonBody, parse_id, to_completion};
use crate::AppState;
use crate::auth::Signed;
use crate::lists::schema::{self, ColumnEdit, NewColumn, NewType, TypeEdit};
use crate::lists::{ResolvedGroup, ResolvedType};
use crate::tree;

/// The optional site selecting site-level definitions; absent selects organisation definitions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LevelQuery {
    site: Option<String>,
}

/// `GET /api/columns?site=<id>`: organisation columns, plus that site's columns when selected.
pub(crate) async fn columns(
    State(state): State<AppState>,
    signed: Signed,
    Query(query): Query<LevelQuery>,
) -> Result<Json<Vec<revisions::ColumnRecord>>, ApiError> {
    let site = query.site.as_deref().map(parse_id).transpose()?;
    authorize_read(&state, &signed.session.user, site).await?;
    let rows = state
        .db()
        .columns(site)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    Ok(Json(rows.into_iter().map(|row| row.record).collect()))
}

/// The body of `POST /api/columns`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewColumnBody {
    id: Uuid,
    name: String,
    description: String,
    group: String,
    kind: ColumnKind,
}

/// `POST /api/columns?site=<id>`: creates an organisation or site column.
pub(crate) async fn create_column(
    State(state): State<AppState>,
    signed: Signed,
    Query(query): Query<LevelQuery>,
    JsonBody(body): JsonBody<NewColumnBody>,
) -> Result<Response, ApiError> {
    let level = level(query)?;
    let actor = signed.session.user;
    let record = to_completion(async move {
        schema::create_column(
            &state,
            &actor,
            level,
            NewColumn {
                id: body.id,
                name: body.name,
                description: body.description,
                group: body.group,
                kind: body.kind,
            },
        )
        .await
        .map_err(ApiError::from)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(record)).into_response())
}

/// The body of `PATCH /api/columns/{id}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ColumnEditBody {
    name: Option<String>,
    description: Option<String>,
    group: Option<String>,
    kind: Option<ColumnKind>,
}

/// `PATCH /api/columns/{id}`: changes the supported display settings of one column.
pub(crate) async fn change_column(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<ColumnEditBody>,
) -> Result<Json<revisions::ColumnRecord>, ApiError> {
    let id = parse_id(&id)?;
    let actor = signed.session.user;
    to_completion(async move {
        schema::change_column(
            &state,
            &actor,
            id,
            ColumnEdit {
                name: body.name,
                description: body.description,
                group: body.group,
                kind: body.kind,
            },
        )
        .await
        .map(Json)
        .map_err(ApiError::from)
    })
    .await
}

/// `GET /api/types?site=<id>`: organisation types, plus that site's types when selected.
pub(crate) async fn types(
    State(state): State<AppState>,
    signed: Signed,
    Query(query): Query<LevelQuery>,
) -> Result<Json<Vec<revisions::TypeRecord>>, ApiError> {
    let site = query.site.as_deref().map(parse_id).transpose()?;
    authorize_read(&state, &signed.session.user, site).await?;
    let rows = state
        .db()
        .types(site)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    Ok(Json(rows.into_iter().map(|row| row.record).collect()))
}

/// The body of `POST /api/types`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewTypeBody {
    id: Uuid,
    name: String,
    description: String,
    parent: Option<Uuid>,
    fields: Vec<FieldUse>,
    groups: Vec<GroupDef>,
    changes: Vec<TypeChange>,
}

/// `POST /api/types?site=<id>`: creates an organisation or site content type.
pub(crate) async fn create_type(
    State(state): State<AppState>,
    signed: Signed,
    Query(query): Query<LevelQuery>,
    JsonBody(body): JsonBody<NewTypeBody>,
) -> Result<Response, ApiError> {
    let level = level(query)?;
    let actor = signed.session.user;
    let record = to_completion(async move {
        schema::create_type(
            &state,
            &actor,
            level,
            NewType {
                id: body.id,
                name: body.name,
                description: body.description,
                parent: body.parent,
                fields: body.fields,
                groups: body.groups,
                changes: body.changes,
            },
        )
        .await
        .map_err(ApiError::from)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(record)).into_response())
}

/// `GET /api/types/{id}`: one content-type record and its fully resolved tree.
pub(crate) async fn show_type(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let record = state
        .db()
        .content_type(id)
        .await
        .map_err(|error| ApiError::unavailable(&error))?
        .ok_or(ApiError::NotFound)?
        .record;
    authorize_level_read(&state, &signed.session.user, &record.level).await?;
    let resolved = schema::resolved(&state, id).await.map_err(ApiError::from)?;
    Ok(Json(json!({
        "record": record,
        "resolved": resolved_out(&resolved),
    })))
}

/// A value that may be given as `null`: absent is `None`, null is `Some(None)`.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The body of `PUT /api/types/{id}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeEditBody {
    version: u32,
    name: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    parent: Option<Option<Uuid>>,
    fields: Option<Vec<FieldUse>>,
    groups: Option<Vec<GroupDef>>,
    changes: Option<Vec<TypeChange>>,
}

/// `PUT /api/types/{id}`: writes one complete new type version from the supplied edits.
pub(crate) async fn change_type(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<TypeEditBody>,
) -> Result<Json<revisions::TypeRecord>, ApiError> {
    let id = parse_id(&id)?;
    let actor = signed.session.user;
    to_completion(async move {
        schema::change_type(
            &state,
            &actor,
            id,
            TypeEdit {
                name: body.name,
                description: body.description,
                parent: body.parent,
                fields: body.fields,
                groups: body.groups,
                changes: body.changes,
            },
            body.version,
        )
        .await
        .map(Json)
        .map_err(ApiError::from)
    })
    .await
}

fn level(query: LevelQuery) -> Result<Level, ApiError> {
    query
        .site
        .as_deref()
        .map(parse_id)
        .transpose()
        .map(|site| site.map_or(Level::Org, Level::Site))
}

async fn authorize_read(
    state: &AppState,
    actor: &User,
    site: Option<Uuid>,
) -> Result<(), ApiError> {
    match site {
        None => Ok(()),
        Some(site) => authorize_level_read(state, actor, &Level::Site(site)).await,
    }
}

async fn authorize_level_read(
    state: &AppState,
    actor: &User,
    level: &Level,
) -> Result<(), ApiError> {
    let Level::Site(site) = level else {
        return Ok(());
    };
    let (node, access) = tree::visible(state.db(), actor, NodeId(*site)).await?;
    if node.kind != NodeKind::Site || node.deleted {
        return Err(ApiError::NotFound);
    }
    tree::require(&access, Perms::VIEW)?;
    Ok(())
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
