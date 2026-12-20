//! HTTP routes for list nodes and their resolved content types.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::{NodeId, UserId};
use records::{Access, NodeKind, Perms, User};
use revisions::ViewRecord;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::nodes::node_id;
use super::{ApiError, JsonBody, to_completion};
use crate::AppState;
use crate::auth::Signed;
use crate::lists::schema::SchemaSnapshot;
use crate::lists::values::ItemInput;
use crate::lists::views::SharedViewCheck;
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

/// The body of an item create. `type_version` is the version of the content type the page read: a
/// save that gives a value for a field the type lost since is answered `409 type_changed`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateItem {
    #[serde(default)]
    values: serde_json::Map<String, Value>,
    #[serde(default)]
    groups: serde_json::Map<String, Value>,
    type_version: Option<u32>,
}

/// The body of an item update, including its optimistic base version and, optionally, the
/// version of the content type the page read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateItem {
    values: serde_json::Map<String, Value>,
    groups: serde_json::Map<String, Value>,
    version: String,
    type_version: Option<u32>,
}

/// The body of a one-field item update, including its optimistic base version and, optionally,
/// the version of the content type the page read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchItem {
    values: serde_json::Map<String, Value>,
    version: String,
    type_version: Option<u32>,
}

/// Paging parameters for a list's live items.
#[derive(Deserialize)]
pub(crate) struct ItemPaging {
    #[serde(default)]
    offset: u32,
    #[serde(default = "default_item_limit")]
    limit: u32,
}

/// Optimistic base version supplied by an item delete.
#[derive(Deserialize)]
pub(crate) struct DeleteItemQuery {
    version: String,
}

/// The requested stage of a list's recycle bin.
#[derive(Deserialize)]
pub(crate) struct BinQuery {
    stage: u8,
    before: Option<String>,
    #[serde(default = "default_bin_limit")]
    limit: usize,
}

/// Paging parameters for one item's accepted saves.
#[derive(Deserialize)]
pub(crate) struct HistoryPaging {
    before: Option<String>,
    #[serde(default = "default_history_limit")]
    limit: usize,
}

/// The historical and current versions used to restore an item.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreItem {
    from: String,
    version: String,
}

/// Optimistic body for a shared-view save. With `base`, the fingerprint of the shared view the
/// caller last saw, only that view is compared and `views_version` is ignored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedViewInput {
    view: ViewRecord,
    base: Option<String>,
    views_version: u32,
}

/// Optimistic version supplied by a shared-view delete.
#[derive(Deserialize)]
pub(crate) struct SharedViewVersion {
    views_version: u32,
}

/// Body for changing the default shared view.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DefaultViewInput {
    view: Option<Uuid>,
    views_version: u32,
}

/// Body for a personal-view create or optimistic update.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersonalViewInput {
    view: ViewRecord,
    version: Option<i32>,
}

/// Query text and person column for a list's people picker.
#[derive(Deserialize)]
pub(crate) struct PeopleSearch {
    #[serde(default)]
    q: String,
    column: Uuid,
}

/// Query text for a lookup picker.
#[derive(Deserialize)]
pub(crate) struct LookupSearch {
    #[serde(default)]
    q: String,
}

fn default_item_limit() -> u32 {
    50
}

fn default_history_limit() -> usize {
    50
}

fn default_bin_limit() -> usize {
    50
}

/// `GET /api/lists/{id}/people?q=&column=`: searches active accounts for a person field.
pub(crate) async fn people(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    Query(input): Query<PeopleSearch>,
) -> Result<Json<crate::lists::search::PeopleAnswer>, ApiError> {
    crate::lists::search::people(&state, &signed.session.user, id, input.column, &input.q)
        .await
        .map(Json)
        .map_err(ApiError::from)
}

/// `GET /api/lists/{id}/lookup/{column}?q=`: searches one lookup field's target list.
pub(crate) async fn lookup(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, column)): Path<(Uuid, Uuid)>,
    Query(input): Query<LookupSearch>,
) -> Result<Json<crate::lists::search::LookupAnswer>, ApiError> {
    crate::lists::search::lookup(&state, &signed.session.user, id, column, &input.q)
        .await
        .map(Json)
        .map_err(ApiError::from)
}

/// `POST /api/lists/{id}/query`: executes a saved or ad-hoc filtered list view.
pub(crate) async fn query(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    JsonBody(input): JsonBody<crate::lists::views::QueryInput>,
) -> Result<Json<crate::lists::views::QueryAnswer>, ApiError> {
    let mut answer = crate::lists::views::run_query(&state, &signed.session.user, id, input)
        .await
        .map_err(ApiError::from)?;
    let names = item_saver_names(&state, answer.items.iter().chain(answer.pinned.iter())).await?;
    name_item_savers(
        answer.items.iter_mut().chain(answer.pinned.iter_mut()),
        &names,
    );
    Ok(Json(answer))
}

/// `GET /api/lists/{id}/views`: reads shared and caller-owned personal views.
pub(crate) async fn views(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
) -> Result<Json<crate::lists::views::ViewsAnswer>, ApiError> {
    crate::lists::views::views(&state, &signed.session.user, id)
        .await
        .map(Json)
        .map_err(ApiError::from)
}

/// `PUT /api/lists/{id}/views/shared/{view}`: creates or replaces one shared view.
pub(crate) async fn save_shared_view(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, view)): Path<(Uuid, Uuid)>,
    JsonBody(input): JsonBody<SharedViewInput>,
) -> Result<Json<crate::lists::views::SharedViewAnswer>, ApiError> {
    let check = match input.base {
        Some(base) => SharedViewCheck::Base(base),
        None => SharedViewCheck::Version(input.views_version),
    };
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::views::save_shared_view(&state, &actor, id, view, input.view, check)
            .await
            .map_err(ApiError::from)
    })
    .await
    .map(Json)
}

/// `DELETE /api/lists/{id}/views/shared/{view}`: removes one shared view.
pub(crate) async fn delete_shared_view(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, view)): Path<(Uuid, Uuid)>,
    Query(input): Query<SharedViewVersion>,
) -> Result<StatusCode, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::views::delete_shared_view(&state, &actor, id, view, input.views_version)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/lists/{id}/default-view`: sets or clears the default shared view.
pub(crate) async fn set_default_view(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    JsonBody(input): JsonBody<DefaultViewInput>,
) -> Result<Json<Value>, ApiError> {
    let actor = signed.session.user;
    let views_version = to_completion(async move {
        crate::lists::views::set_default_view(&state, &actor, id, input.view, input.views_version)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok(Json(json!({ "views_version": views_version })))
}

/// `PUT /api/lists/{id}/views/personal/{view}`: creates or updates a personal view.
pub(crate) async fn save_personal_view(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, view)): Path<(Uuid, Uuid)>,
    JsonBody(input): JsonBody<PersonalViewInput>,
) -> Result<Json<crate::lists::views::PersonalViewAnswer>, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::views::save_personal_view(&state, &actor, id, view, input.view, input.version)
            .await
            .map_err(ApiError::from)
    })
    .await
    .map(Json)
}

/// `DELETE /api/lists/{id}/views/personal/{view}`: removes a personal view.
pub(crate) async fn delete_personal_view(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, view)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    crate::lists::views::delete_personal_view(&state, &signed.session.user, id, view).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/lists/{id}/items`: creates one checked item.
pub(crate) async fn create_item(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    JsonBody(input): JsonBody<CreateItem>,
) -> Result<Response, ApiError> {
    let actor = signed.session.user;
    let saved = to_completion(async move {
        let item = ItemInput {
            values: input.values,
            groups: input.groups,
        };
        crate::lists::items::save_item(&state, &actor, id, None, item, None, input.type_version)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(saved)).into_response())
}

/// `PUT /api/lists/{id}/items/{item}`: replaces one item from its supplied version.
pub(crate) async fn update_item(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
    JsonBody(input): JsonBody<UpdateItem>,
) -> Result<Json<crate::lists::items::SavedItem>, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::save_item(
            &state,
            &actor,
            id,
            Some(item),
            ItemInput {
                values: input.values,
                groups: input.groups,
            },
            Some(input.version),
            input.type_version,
        )
        .await
        .map_err(ApiError::from)
    })
    .await
    .map(Json)
}

/// `PATCH /api/lists/{id}/items/{item}`: changes item-level values from its supplied version.
pub(crate) async fn patch_item(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
    JsonBody(input): JsonBody<PatchItem>,
) -> Result<Json<crate::lists::items::SavedItem>, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::patch_item(
            &state,
            &actor,
            id,
            item,
            input.values,
            input.version,
            input.type_version,
        )
        .await
        .map_err(ApiError::from)
    })
    .await
    .map(Json)
}

/// `DELETE /api/lists/{id}/items/{item}?version=...`: moves one live item to stage 1.
pub(crate) async fn delete_item(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
    Query(query): Query<DeleteItemQuery>,
) -> Result<StatusCode, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::delete_item(&state, &actor, id, item, query.version)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/lists/{id}/bin?stage=1|2&before=&limit=`: lists one page of the list's recycle bin.
pub(crate) async fn bin(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    Query(query): Query<BinQuery>,
) -> Result<Json<crate::lists::items::BinPage>, ApiError> {
    if !(1..=200).contains(&query.limit) {
        return Err(ApiError::InvalidRequest);
    }
    crate::lists::items::bin(
        &state,
        &signed.session.user,
        id,
        query.stage,
        query.before,
        query.limit,
    )
    .await
    .map(Json)
    .map_err(ApiError::from)
}

/// `POST /api/lists/{id}/bin/{item}/restore`: restores one deleted item.
pub(crate) async fn restore_from_bin(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
) -> Result<Json<crate::lists::items::SavedItem>, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::restore_from_bin(&state, &actor, id, item)
            .await
            .map_err(ApiError::from)
    })
    .await
    .map(Json)
}

/// `POST /api/lists/{id}/bin/{item}/second-stage`: moves one item to stage 2.
pub(crate) async fn second_stage(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::to_second_stage(&state, &actor, id, item)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/lists/{id}/bin/{item}/purge`: purges one stage-2 item.
pub(crate) async fn purge(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::purge(&state, &actor, id, item)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/lists/{id}/items/{item}`: reads one authoritative item and version.
pub(crate) async fn get_item(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    let (record, version) =
        crate::lists::items::item(&state, &signed.session.user, id, item).await?;
    let readable_lists =
        crate::lists::items::readable_lists(&state, &signed.session.user, id).await?;
    let flags = crate::lists::items::item_flags(&state, id, item).await?;
    Ok(Json(json!({
        "item": record,
        "version": version,
        "readable_lists": readable_lists,
        "flags": flags,
    })))
}

/// `GET /api/lists/{id}/items`: reads a newest-first PostgreSQL page.
pub(crate) async fn items(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    Query(paging): Query<ItemPaging>,
) -> Result<Json<crate::lists::items::ItemPage>, ApiError> {
    if !(1..=200).contains(&paging.limit) {
        return Err(ApiError::InvalidRequest);
    }
    let mut page = crate::lists::items::page(
        &state,
        &signed.session.user,
        id,
        paging.offset,
        paging.limit,
    )
    .await
    .map_err(ApiError::from)?;
    let names = item_saver_names(&state, page.items.iter()).await?;
    name_item_savers(page.items.iter_mut(), &names);
    Ok(Json(page))
}

async fn item_saver_names<'a>(
    state: &AppState,
    read: impl Iterator<Item = &'a Value>,
) -> Result<HashMap<UserId, String>, ApiError> {
    let ids = read
        .flat_map(|item| [stamp_user(item, "created"), stamp_user(item, "modified")])
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    state
        .db()
        .list_item_account_names(&ids)
        .await
        .map_err(|error| ApiError::unavailable(&error))
}

fn name_item_savers<'a>(
    write: impl Iterator<Item = &'a mut Value>,
    names: &HashMap<UserId, String>,
) {
    for item in write {
        name_stamp(item, "created", names);
        name_stamp(item, "modified", names);
    }
}

fn stamp_user(item: &Value, stamp: &str) -> Option<UserId> {
    item.get(stamp)?
        .get("by")?
        .get("id")?
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .map(UserId)
}

fn name_stamp(item: &mut Value, stamp: &str, names: &HashMap<UserId, String>) {
    let Some(id) = stamp_user(item, stamp) else {
        return;
    };
    let Some(name) = names.get(&id) else {
        return;
    };
    let Some(stamp) = item.get_mut(stamp).and_then(Value::as_object_mut) else {
        return;
    };
    stamp.insert("by".into(), super::admin::party(Some((id, name.clone()))));
}

/// `GET /api/lists/{id}/items/{item}/history`: reads accepted saves newest first.
pub(crate) async fn item_history(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
    Query(paging): Query<HistoryPaging>,
) -> Result<Json<crate::lists::items::HistoryPage>, ApiError> {
    if !(1..=100).contains(&paging.limit) {
        return Err(ApiError::InvalidRequest);
    }
    let before = paging
        .before
        .map(|version| version.parse())
        .transpose()
        .map_err(|_| ApiError::InvalidRequest)?;
    crate::lists::items::history(&state, &signed.session.user, id, item, before, paging.limit)
        .await
        .map(Json)
        .map_err(ApiError::from)
}

/// `GET /api/lists/{id}/items/{item}/versions/{version}`: reads an old save for display.
pub(crate) async fn item_version(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item, version)): Path<(Uuid, Uuid, String)>,
) -> Result<Json<Value>, ApiError> {
    let version = version.parse().map_err(|_| ApiError::InvalidRequest)?;
    let item =
        crate::lists::items::version(&state, &signed.session.user, id, item, version).await?;
    Ok(Json(json!({ "item": item })))
}

/// `POST /api/lists/{id}/items/{item}/restore`: saves one old version as a new version.
pub(crate) async fn restore_item(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, item)): Path<(Uuid, Uuid)>,
    JsonBody(input): JsonBody<RestoreItem>,
) -> Result<Json<crate::lists::items::RestoredItem>, ApiError> {
    let from = input.from.parse().map_err(|_| ApiError::InvalidRequest)?;
    let actor = signed.session.user;
    to_completion(async move {
        crate::lists::items::restore(&state, &actor, id, item, from, input.version)
            .await
            .map_err(ApiError::from)
    })
    .await
    .map(Json)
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
    let mut out = list_out(&state, &signed.session.user, list, None).await?;
    // How many items need correcting, and which columns are still being copied (a finished
    // migration is not listed).
    let flagged = state
        .db()
        .flagged_count(list.0)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    let migrations = migrations_out(&state, list.0).await?;
    if let Some(object) = out.as_object_mut() {
        object.insert("flagged".into(), json!(flagged));
        object.insert("migrations".into(), migrations);
    }
    Ok(Json(out))
}

/// The list's unfinished migrations as `{column, name, state, copied, total}`: the column being
/// filled (or ruled), its name, where the migration is and how far the copy has got.
async fn migrations_out(state: &AppState, list: Uuid) -> Result<Value, ApiError> {
    let active = state
        .db()
        .active_migrations(list)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    if active.is_empty() {
        return Ok(json!([]));
    }
    let schema = SchemaSnapshot::read(state).await.map_err(ApiError::from)?;
    Ok(Value::Array(
        active
            .iter()
            .map(|migration| {
                json!({
                    "column": migration.new_id,
                    "name": schema
                        .column(migration.new_id)
                        .map(|column| column.name.clone()),
                    "state": migration.state.as_str(),
                    "copied": migration.copied,
                    "total": migration.total,
                })
            })
            .collect(),
    ))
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

pub(super) async fn list_out(
    state: &AppState,
    actor: &User,
    id: NodeId,
    schema: Option<&SchemaSnapshot>,
) -> Result<Value, ApiError> {
    let (node, access) = tree::visible(state.db(), actor, id).await?;
    if node.kind != NodeKind::List {
        return Err(ApiError::NotFound);
    }
    let (list, resolved) = crate::lists::schema::guard_list_with_schema(state, id.0, schema)
        .await
        .map_err(ApiError::from)?;
    let content_type = state
        .db()
        .content_type(list.content_type)
        .await
        .map_err(|error| ApiError::unavailable(&error))?
        .ok_or(ApiError::Unavailable)?;
    Ok(json!({
        "id": node.id.0,
        "name": node.name,
        "site": node.site.0,
        "type": {
            "id": content_type.record.id,
            "version": content_type.record.version,
            "name": content_type.record.name,
        },
        "resolved": resolved,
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
