//! Saved list views and filtered queries over generated list tables.

use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{
    AccessError, ItemQuery, NewEvent, Perms, QueryError, User, ViewWriteError, validate_node_name,
    validate_time_zone,
};
use revisions::{
    ColumnKind, Condition, Filter, ListChange, ListRecord, RevisionId, SortKey, ViewMode,
    ViewRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ListError, ResolvedType, locks, schema};
use crate::{AppState, tree};

const MAX_SHARED_VIEWS: usize = 50;
const DEFAULT_QUERY_LIMIT: i64 = 50;

/// Input accepted by `POST /api/lists/{id}/query`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryInput {
    /// Saved shared or caller-owned personal view.
    pub view: Option<Uuid>,
    /// Filters overriding the saved view's filters.
    pub filters: Option<Vec<Filter>>,
    /// Sort keys overriding the saved view's sort.
    pub sort: Option<Vec<SortKey>>,
    /// Matching, unpinned rows to skip.
    pub offset: Option<i64>,
    /// Matching, unpinned rows to return.
    pub limit: Option<i64>,
    /// IANA time zone used by relative date filters.
    pub tz: Option<String>,
}

/// Answer from a filtered list query.
#[derive(Clone, Debug, Serialize)]
pub struct QueryAnswer {
    /// Filtered, sorted, unpinned page.
    pub items: Vec<Value>,
    /// Matching, unpinned rows before paging.
    pub total: u64,
    /// Live pinned items in view order.
    pub pinned: Vec<Value>,
    /// Saved conditions and sort keys dropped because their columns no longer fit.
    pub dropped: usize,
}

/// One personal view and its optimistic version.
#[derive(Clone, Debug, Serialize)]
pub struct PersonalView {
    pub view: ViewRecord,
    pub version: i32,
}

/// All views visible to one caller.
#[derive(Clone, Debug, Serialize)]
pub struct ViewsAnswer {
    pub shared: Vec<ViewRecord>,
    pub personal: Vec<PersonalView>,
    pub default_view: Option<Uuid>,
    pub views_version: u32,
    pub can_manage: bool,
}

/// A saved shared view and the resulting shared-view version.
#[derive(Clone, Debug, Serialize)]
pub struct SharedViewAnswer {
    pub view: ViewRecord,
    pub views_version: u32,
}

/// A saved personal view and its resulting version.
#[derive(Clone, Debug, Serialize)]
pub struct PersonalViewAnswer {
    pub view: ViewRecord,
    pub version: i32,
}

fn invalid_view(column: Option<Uuid>) -> ListError {
    ListError::InvalidView { column }
}

fn condition_fits(kind: &ColumnKind, condition: &Condition) -> bool {
    matches!(
        (kind, condition),
        (ColumnKind::Text { .. }, Condition::Contains { .. })
            | (
                ColumnKind::Number { .. } | ColumnKind::Currency { .. },
                Condition::Range { .. }
            )
            | (
                ColumnKind::Date { .. },
                Condition::Between { .. } | Condition::Relative { .. }
            )
            | (ColumnKind::YesNo { .. }, Condition::Is { .. })
            | (ColumnKind::Choice { .. }, Condition::AnyOf { .. })
            | (
                ColumnKind::Person { .. } | ColumnKind::Lookup { .. },
                Condition::AnyOfIds { .. }
            )
    )
}

fn sortable(resolved: &ResolvedType, column: Uuid) -> bool {
    resolved.field(column).is_some_and(|(field, group)| {
        group.id == resolved.root.id
            && !matches!(
                field.column.kind,
                ColumnKind::Choice { multiple: true, .. }
                    | ColumnKind::Person { multiple: true, .. }
            )
    })
}

/// Whether a date range's given bounds can be queried; other conditions have no text bounds.
fn bounds_parse(condition: &Condition) -> bool {
    match condition {
        Condition::Between { from, to } => [from, to]
            .into_iter()
            .flatten()
            .all(|bound| records::check_between(bound)),
        _ => true,
    }
}

fn filter_fits(resolved: &ResolvedType, filter: &Filter) -> bool {
    bounds_parse(&filter.condition)
        && resolved
            .field(filter.column)
            .is_some_and(|(field, _)| condition_fits(&field.column.kind, &filter.condition))
}

fn kanban_fits(resolved: &ResolvedType, view: &ViewRecord) -> bool {
    view.kanban.as_ref().is_none_or(|kanban| {
        resolved.field(kanban.column).is_some_and(|(field, group)| {
            group.id == resolved.root.id
                && matches!(
                    field.column.kind,
                    ColumnKind::Choice {
                        multiple: false,
                        ..
                    }
                )
        })
    })
}

/// Drops saved settings that no longer apply to a resolved content type.
#[must_use]
pub fn fit_view(view: &ViewRecord, resolved: &ResolvedType) -> (ViewRecord, usize) {
    let mut fitted = view.clone();
    fitted
        .columns
        .retain(|column| resolved.field(column.column).is_some());
    let filters_before = fitted.filters.len();
    fitted
        .filters
        .retain(|filter| filter_fits(resolved, filter));
    let sort_before = fitted.sort.len();
    fitted.sort.retain(|key| sortable(resolved, key.column));
    if !kanban_fits(resolved, &fitted) {
        fitted.kanban = None;
        fitted.mode = ViewMode::Table;
    }
    let dropped = filters_before - fitted.filters.len() + sort_before - fitted.sort.len();
    (fitted, dropped)
}

fn check_view(view: &ViewRecord, resolved: &ResolvedType) -> Result<(), ListError> {
    view.check_shape().map_err(|_| invalid_view(None))?;
    for column in &view.columns {
        if resolved.field(column.column).is_none() {
            return Err(invalid_view(Some(column.column)));
        }
    }
    for filter in &view.filters {
        if !filter_fits(resolved, filter) {
            return Err(invalid_view(Some(filter.column)));
        }
    }
    for key in &view.sort {
        if !sortable(resolved, key.column) {
            return Err(invalid_view(Some(key.column)));
        }
    }
    if !kanban_fits(resolved, view) {
        return Err(invalid_view(
            view.kanban.as_ref().map(|kanban| kanban.column),
        ));
    }
    Ok(())
}

fn check_query_parts(
    filters: &[Filter],
    sort: &[SortKey],
    resolved: &ResolvedType,
) -> Result<(), ListError> {
    let shape = ViewRecord {
        id: Uuid::nil(),
        name: String::new(),
        parent: None,
        columns: Vec::new(),
        filters: filters.to_vec(),
        sort: sort.to_vec(),
        page_size: 25,
        mode: ViewMode::Table,
        kanban: None,
        pinned: Vec::new(),
    };
    shape.check_shape().map_err(|_| invalid_view(None))?;
    for filter in filters {
        if !filter_fits(resolved, filter) {
            return Err(invalid_view(Some(filter.column)));
        }
    }
    for key in sort {
        if !sortable(resolved, key.column) {
            return Err(invalid_view(Some(key.column)));
        }
    }
    Ok(())
}

async fn list_context(
    state: &AppState,
    actor: &User,
    list: Uuid,
    needed: Perms,
) -> Result<
    (
        records::Node,
        records::Access,
        records::ListRow,
        ResolvedType,
    ),
    ListError,
> {
    let (node, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    if node.kind != records::NodeKind::List {
        return Err(AccessError::NotFound.into());
    }
    tree::require(&access, needed)?;
    let (row, resolved) = schema::guard_list(state, list).await?;
    Ok((node, access, row, resolved))
}

async fn read_list_record(
    state: &AppState,
    list: Uuid,
) -> Result<(Option<RevisionId>, ListRecord), ListError> {
    let (tip, record) = state
        .lists_cache()
        .list_record(Arc::clone(state.checkpointer()), list)
        .await?;
    Ok((tip, (*record).clone()))
}

async fn write_list_record(
    state: &AppState,
    actor: &User,
    list: Uuid,
    tip: Option<RevisionId>,
    record: ListRecord,
) -> Result<(), ListError> {
    let store = Arc::clone(state.checkpointer());
    let author = tree::author_of(actor);
    tokio::task::spawn_blocking(move || {
        store.write_list(&ListChange {
            author: &author,
            message: "list: views",
            list,
            expected_tip: tip.as_ref(),
            list_record: Some(&record),
            items: &[],
            remove: &[],
        })
    })
    .await
    .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))??;
    state.lists_cache().invalidate_views(list).await;
    Ok(())
}

fn stale(record: &ListRecord) -> ListError {
    ListError::ViewsChanged {
        shared: record.views.clone(),
        default_view: record.default_view,
        views_version: record.views_version,
    }
}

async fn record_views_changed(
    state: &AppState,
    actor: &User,
    list: Uuid,
    count: usize,
) -> Result<(), ListError> {
    state
        .db()
        .append_event(&NewEvent {
            kind: "list.views.changed",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: Some(NodeId(list)),
            detail: json!({ "list": list, "views": count }),
        })
        .await?;
    Ok(())
}

/// Reads shared and caller-owned personal views.
pub async fn views(state: &AppState, actor: &User, list: Uuid) -> Result<ViewsAnswer, ListError> {
    let (_, access, _, _) = list_context(state, actor, list, Perms::VIEW).await?;
    let (_, record) = read_list_record(state, list).await?;
    let personal = state
        .db()
        .personal_views(list, actor.id)
        .await?
        .into_iter()
        .map(|(view, version)| PersonalView { view, version })
        .collect();
    Ok(ViewsAnswer {
        shared: record.views,
        personal,
        default_view: record.default_view,
        views_version: record.views_version,
        can_manage: access.can_manage_site(),
    })
}

/// Creates or replaces one shared view on the list ref.
pub async fn save_shared_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    id: Uuid,
    mut view: ViewRecord,
    version: u32,
) -> Result<SharedViewAnswer, ListError> {
    let _guard = locks::one(list).await;
    let (_, _, _, resolved) = list_context(state, actor, list, Perms::MANAGE_SITE).await?;
    let (tip, mut record) = read_list_record(state, list).await?;
    if record.views_version != version {
        return Err(stale(&record));
    }
    view.id = id;
    view.name = validate_node_name(&view.name)
        .map_err(|_| invalid_view(None))?
        .to_owned();
    check_view(&view, &resolved)?;
    if let Some(current) = record.views.iter_mut().find(|current| current.id == id) {
        *current = view.clone();
    } else {
        if record.views.len() >= MAX_SHARED_VIEWS {
            return Err(invalid_view(None));
        }
        record.views.push(view.clone());
    }
    record.views_version = record.views_version.saturating_add(1);
    let views_version = record.views_version;
    let count = record.views.len();
    write_list_record(state, actor, list, tip, record).await?;
    record_views_changed(state, actor, list, count).await?;
    Ok(SharedViewAnswer {
        view,
        views_version,
    })
}

/// Deletes one shared view and clears it as the default and as personal parents.
pub async fn delete_shared_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    id: Uuid,
    version: u32,
) -> Result<(), ListError> {
    let _guard = locks::one(list).await;
    list_context(state, actor, list, Perms::MANAGE_SITE).await?;
    let (tip, mut record) = read_list_record(state, list).await?;
    if record.views_version != version {
        return Err(stale(&record));
    }
    let before = record.views.len();
    record.views.retain(|view| view.id != id);
    if record.views.len() == before {
        return Err(AccessError::NotFound.into());
    }
    if record.default_view == Some(id) {
        record.default_view = None;
    }
    record.views_version = record.views_version.saturating_add(1);
    let count = record.views.len();
    write_list_record(state, actor, list, tip, record).await?;
    state.db().clear_personal_view_parent(list, id).await?;
    record_views_changed(state, actor, list, count).await
}

/// Sets or clears the list's default shared view.
pub async fn set_default_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    view: Option<Uuid>,
    version: u32,
) -> Result<u32, ListError> {
    let _guard = locks::one(list).await;
    list_context(state, actor, list, Perms::MANAGE_SITE).await?;
    let (tip, mut record) = read_list_record(state, list).await?;
    if record.views_version != version {
        return Err(stale(&record));
    }
    if view.is_some_and(|id| !record.views.iter().any(|saved| saved.id == id)) {
        return Err(invalid_view(None));
    }
    record.default_view = view;
    record.views_version = record.views_version.saturating_add(1);
    let views_version = record.views_version;
    let count = record.views.len();
    write_list_record(state, actor, list, tip, record).await?;
    record_views_changed(state, actor, list, count).await?;
    Ok(views_version)
}

fn personal_error(error: ViewWriteError) -> ListError {
    match error {
        ViewWriteError::NotFound => AccessError::NotFound.into(),
        ViewWriteError::Changed(version) => ListError::ViewChanged(version),
        ViewWriteError::NameTaken => ListError::ViewNameTaken,
        ViewWriteError::InvalidName | ViewWriteError::TooMany => invalid_view(None),
        ViewWriteError::Db(error) => ListError::Db(error),
    }
}

/// Creates a server-identified personal view, or updates the path view when `version` is present.
pub async fn save_personal_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    path_id: Uuid,
    mut view: ViewRecord,
    version: Option<i32>,
) -> Result<PersonalViewAnswer, ListError> {
    let (_, _, _, resolved) = list_context(state, actor, list, Perms::VIEW).await?;
    view.id = if version.is_some() {
        path_id
    } else {
        Uuid::new_v4()
    };
    view.name = validate_node_name(&view.name)
        .map_err(|_| invalid_view(None))?
        .to_owned();
    check_view(&view, &resolved)?;
    let version = state
        .db()
        .save_personal_view(list, actor.id, &view, version)
        .await
        .map_err(personal_error)?;
    Ok(PersonalViewAnswer { view, version })
}

/// Deletes one caller-owned personal view. Missing views are already absent and succeed.
pub async fn delete_personal_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    view: Uuid,
) -> Result<(), ListError> {
    list_context(state, actor, list, Perms::VIEW).await?;
    state
        .db()
        .delete_personal_view(list, actor.id, view)
        .await?;
    Ok(())
}

fn query_error(error: QueryError) -> ListError {
    match error {
        QueryError::NotSortable(column)
        | QueryError::DoesNotFit(column)
        | QueryError::UnknownColumn(column) => invalid_view(Some(column)),
        QueryError::Db(error) => ListError::Db(error),
    }
}

/// Resolves a saved or ad-hoc view and executes its filtered list query.
pub async fn run_query(
    state: &AppState,
    actor: &User,
    list: Uuid,
    q: QueryInput,
) -> Result<QueryAnswer, ListError> {
    let (node, _, row, resolved) = list_context(state, actor, list, Perms::VIEW).await?;
    // The mirror may be stale until its repair ends, as `GET /items` answers.
    if row.unavailable {
        return Err(ListError::Unavailable);
    }
    let offset = q.offset.unwrap_or(0);
    if offset < 0 {
        return Err(invalid_view(None));
    }
    let (_, record) = read_list_record(state, list).await?;
    let saved = match q.view {
        Some(id) => {
            let shared = record.views.iter().find(|view| view.id == id).cloned();
            let view = match shared {
                Some(view) => Some(view),
                None => state
                    .db()
                    .personal_views(list, actor.id)
                    .await?
                    .into_iter()
                    .find_map(|(view, _)| (view.id == id).then_some(view)),
            }
            .ok_or(AccessError::NotFound)?;
            Some(view)
        }
        None => None,
    };
    let (fitted, dropped) = saved.as_ref().map_or_else(
        || (None, 0),
        |view| {
            let (view, dropped) = fit_view(view, &resolved);
            (Some(view), dropped)
        },
    );
    let filters = q
        .filters
        .as_deref()
        .or_else(|| fitted.as_ref().map(|view| view.filters.as_slice()))
        .unwrap_or_default();
    let sort = q
        .sort
        .as_deref()
        .or_else(|| fitted.as_ref().map(|view| view.sort.as_slice()))
        .unwrap_or_default();
    check_query_parts(filters, sort, &resolved)?;
    let pinned = fitted
        .as_ref()
        .map(|view| view.pinned.as_slice())
        .unwrap_or_default();
    let limit = q.limit.unwrap_or_else(|| {
        fitted
            .as_ref()
            .map_or(DEFAULT_QUERY_LIMIT, |view| i64::from(view.page_size))
    });
    if !(1..=200).contains(&limit) {
        return Err(invalid_view(None));
    }
    let zone_name = if let Some(zone) = q.tz.as_deref() {
        validate_time_zone(zone)
            .map_err(|_| ListError::InvalidTimeZone)?
            .to_owned()
    } else {
        let settings = state.db().site_settings(node.site).await?;
        match settings {
            Some(settings) => settings.time_zone,
            None => state.db().regional_defaults().await?.time_zone,
        }
    };
    let zone = records::query_time_zone(&zone_name).ok_or(ListError::InvalidTimeZone)?;
    let map = state.lists_cache().map(state.db(), row.id).await?;
    let result = state
        .db()
        .query_items(
            &map,
            &ItemQuery {
                filters,
                sort,
                pinned,
                offset,
                limit,
                zone: &zone,
                now: records::query_now(),
            },
        )
        .await
        .map_err(query_error)?;
    Ok(QueryAnswer {
        items: result.items,
        total: result.total,
        pinned: result.pinned,
        dropped,
    })
}
