//! HTTP routes for reusable columns and content types.

use std::collections::BTreeMap;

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
use crate::lists::schema::{self, ColumnChange, ColumnEdit, NewColumn, NewType, TypeEdit};
use crate::lists::structure_edit;
use crate::tree;

/// The optional site selecting site-level definitions; absent selects organisation definitions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LevelQuery {
    site: Option<String>,
}

/// The query of `GET /api/columns`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ColumnsQuery {
    site: Option<String>,
    /// `1` also lists the columns a kind change replaced.
    replaced: Option<String>,
}

/// `GET /api/columns?site=<id>`: organisation columns, plus that site's columns when selected.
/// A column that a kind change replaced is left out unless `replaced=1`.
pub(crate) async fn columns(
    State(state): State<AppState>,
    signed: Signed,
    Query(query): Query<ColumnsQuery>,
) -> Result<Json<Vec<revisions::ColumnRecord>>, ApiError> {
    let site = query.site.as_deref().map(parse_id).transpose()?;
    let with_replaced = query.replaced.as_deref() == Some("1");
    authorize_read(&state, &signed.session.user, site).await?;
    let rows = state
        .db()
        .columns(site)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    Ok(Json(
        rows.into_iter()
            .map(|row| row.record)
            .filter(|record| with_replaced || record.replaced_by.is_none())
            .collect(),
    ))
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
    /// Between choice kinds, the new name of each renamed choice, or `null` for a removed one.
    #[serde(default)]
    choice_renames: BTreeMap<String, Option<String>>,
}

/// `PATCH /api/columns/{id}`: changes one column.
///
/// A change that keeps every old value answers the changed column. A kind change that does not
/// makes a new column that replaces this one in every type that uses it, and answers
/// `{column, replaced, job, jobs}`: the new column, the id of the old one, the first job that
/// converts the types' lists (or `null`) and all of the jobs.
pub(crate) async fn change_column(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<ColumnEditBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let actor = signed.session.user;
    to_completion(async move {
        let changed = schema::change_column(
            &state,
            &actor,
            id,
            ColumnEdit {
                name: body.name,
                description: body.description,
                group: body.group,
                kind: body.kind,
                choice_renames: body.choice_renames,
            },
        )
        .await
        .map_err(ApiError::from)?;
        let answer = match changed {
            ColumnChange::InPlace(record) => serde_json::to_value(&record),
            ColumnChange::Replaced {
                column,
                replaced,
                jobs,
            } => serde_json::to_value(&column).map(|column| {
                json!({
                    "column": column,
                    "replaced": replaced,
                    "job": jobs.first(),
                    "jobs": jobs,
                })
            }),
        };
        answer.map(Json).map_err(|_| ApiError::InvalidRequest)
    })
    .await
}

/// The body of `POST /api/columns/{id}/check`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ColumnCheckBody {
    kind: ColumnKind,
    #[serde(default)]
    choice_renames: BTreeMap<String, Option<String>>,
}

/// `POST /api/columns/{id}/check`: what changing the column's kind would do, without doing it:
/// `{types, lists, items, unconvertible, counted, sample}`. Needs the column's owner level.
pub(crate) async fn check_column(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<ColumnCheckBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let actor = signed.session.user;
    to_completion(async move {
        structure_edit::check_column(&state, &actor, id, body.kind, body.choice_renames)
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
    let record = schema::type_record(&state, id)
        .await
        .map_err(ApiError::from)?;
    authorize_level_read(&state, &signed.session.user, &record.level).await?;
    let resolved = schema::resolved(&state, id).await.map_err(ApiError::from)?;
    Ok(Json(json!({
        "record": record,
        "resolved": resolved,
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
    /// New replacements: only `old`, `new` and `renames` are read; the server makes the rule.
    replaced: Option<Vec<schema::NewReplacement>>,
}

/// `PUT /api/types/{id}`: writes one complete new type version from the supplied edits.
pub(crate) async fn change_type(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<TypeEditBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let actor = signed.session.user;
    to_completion(async move {
        let (record, job) = schema::change_type(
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
                replaced: body.replaced,
                structure: None,
            },
            body.version,
        )
        .await
        .map_err(ApiError::from)?;
        // The record as it is stored, with the job that converts the type's lists when there is one.
        let mut answer = serde_json::to_value(&record).map_err(|_| ApiError::InvalidRequest)?;
        if let (Some(job), Some(object)) = (job, answer.as_object_mut()) {
            object.insert("job".to_owned(), json!(job));
        }
        Ok(Json(answer))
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

pub(super) async fn authorize_level_read(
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
