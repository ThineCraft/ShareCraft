//! Saved list views and filtered queries over generated list tables.

use std::collections::HashMap;
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{
    AccessError, ItemQuery, NewEvent, Perms, QueryError, User, ViewWriteError, validate_node_name,
    validate_time_zone,
};
use revisions::{Filter, ListChange, ListRecord, RevisionId, SortKey, ViewMode, ViewRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use table_core::{Dropped, fit_view, upgrade_view};
use uuid::Uuid;

use super::{ListError, ResolvedType, locks, schema};
use crate::{AppState, tree};

/// Largest request body for saving a view or querying a list. 200 filters of 200 ticked
/// identifiers each take about 1.6 MB.
pub(crate) const MAX_VIEW_BODY: usize = 2 * 1024 * 1024;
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
    /// Pinned items overriding the saved view's, at most fifty.
    pub pinned: Option<Vec<Uuid>>,
    /// Matching, unpinned rows to skip.
    pub offset: Option<i64>,
    /// Matching, unpinned rows to return.
    pub limit: Option<i64>,
    /// IANA time zone used by relative date filters.
    pub tz: Option<String>,
    /// Only the items that carry a flag (a value that did not convert, or a rule they break).
    /// A condition of the page asking, never stored in a view.
    pub flagged: Option<bool>,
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
    /// Saved conditions, sort keys and chip settings dropped because their columns no longer fit.
    pub dropped: usize,
}

/// One personal view and its optimistic version.
#[derive(Clone, Debug, Serialize)]
pub struct PersonalView {
    pub view: ViewRecord,
    pub version: i32,
}

/// A condition or sort key a stored view lost when it was brought up to a column that replaced
/// its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ViewDropped {
    /// The view that lost it.
    pub view: Uuid,
    /// The replacing column it was moved to.
    pub column: Uuid,
    /// Whether it was a filter or a sort key.
    pub kind: Dropped,
}

/// All views visible to one caller.
#[derive(Clone, Debug, Serialize)]
pub struct ViewsAnswer {
    pub shared: Vec<ViewRecord>,
    pub personal: Vec<PersonalView>,
    pub default_view: Option<Uuid>,
    pub views_version: u32,
    pub can_manage: bool,
    /// What the views lost on their way to the columns that replaced theirs. The stored views are
    /// not rewritten until someone saves them.
    pub dropped: Vec<ViewDropped>,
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

fn check_view(view: &ViewRecord, resolved: &ResolvedType) -> Result<(), ListError> {
    table_core::check_view(view, resolved).map_err(invalid_view)
}

fn check_query_parts(
    filters: &[Filter],
    sort: &[SortKey],
    pinned: &[Uuid],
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
        pinned: pinned.to_vec(),
        auto: false,
        base: None,
        chips: None,
    };
    check_view(&shape, resolved)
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

fn view_ids(record: &ListRecord) -> Vec<Uuid> {
    record.views.iter().map(|view| view.id).collect()
}

/// The identifiers of the list's shared views. Personal views are saved often, so this does not
/// copy the record, which can be megabytes.
async fn shared_view_ids(state: &AppState, list: Uuid) -> Result<Vec<Uuid>, ListError> {
    let (_, record) = state
        .lists_cache()
        .list_record(Arc::clone(state.checkpointer()), list)
        .await?;
    Ok(view_ids(&record))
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

/// The view as an ordinary one: not a copy, and not linked to a shared view.
fn unlinked(view: ViewRecord) -> ViewRecord {
    ViewRecord {
        auto: false,
        base: None,
        parent: None,
        ..view
    }
}

/// Whether the view is an automatic copy of a shared view the list no longer has. `shared` holds
/// the identifiers of those it has.
fn is_orphaned_copy(view: &ViewRecord, shared: &[Uuid]) -> bool {
    view.auto && view.parent.is_some_and(|parent| !shared.contains(&parent))
}

/// A stored view as people see it after columns of its list were replaced: its columns are the
/// replacing ones, and what no longer fits them is dropped and noted in `dropped`.
fn upgraded(
    view: ViewRecord,
    resolved: &ResolvedType,
    dropped: &mut Vec<ViewDropped>,
) -> ViewRecord {
    let (view, lost) = upgrade_view(&view, resolved);
    dropped.extend(lost.into_iter().map(|lost| ViewDropped {
        view: view.id,
        column: lost.column,
        kind: lost.kind,
    }));
    view
}

/// A stored personal view as people see it. Deleting a shared view frees the copies of it in a
/// second step; a copy that step never reached reads as the ordinary view it should have become,
/// and is stored as one when it is next saved.
fn without_dead_link(view: ViewRecord, shared: &[Uuid]) -> ViewRecord {
    if is_orphaned_copy(&view, shared) {
        unlinked(view)
    } else {
        view
    }
}

/// Reads shared and caller-owned personal views.
pub async fn views(state: &AppState, actor: &User, list: Uuid) -> Result<ViewsAnswer, ListError> {
    let (_, access, _, resolved) = list_context(state, actor, list, Perms::VIEW).await?;
    // Read before the shared views: the shared view of any copy found here existed by now, so if
    // the record read next lacks it, it has been deleted.
    let personal = state.db().personal_views(list, actor.id).await?;
    let (_, record) = read_list_record(state, list).await?;
    let shared = view_ids(&record);
    let mut dropped = Vec::new();
    // A copy remembers the fingerprint of the shared view it was taken from. The shared view is
    // read upgraded, so a copy of the stored one is a copy of the upgraded one: a switch alone
    // must not look like a change to the shared view.
    let parents: HashMap<Uuid, (String, String)> = record
        .views
        .iter()
        .map(|view| {
            (
                view.id,
                (
                    view.fingerprint(),
                    upgrade_view(view, &resolved).0.fingerprint(),
                ),
            )
        })
        .collect();
    let personal = personal
        .into_iter()
        .map(|(view, version)| {
            let mut view = upgraded(without_dead_link(view, &shared), &resolved, &mut dropped);
            if let (Some(parent), Some(base)) = (view.parent, view.base.as_mut())
                && let Some((stored, now)) = parents.get(&parent)
                && base == stored
            {
                base.clone_from(now);
            }
            PersonalView { view, version }
        })
        .collect();
    let shared_views = record
        .views
        .into_iter()
        .map(|view| upgraded(view, &resolved, &mut dropped))
        .collect();
    Ok(ViewsAnswer {
        shared: shared_views,
        personal,
        default_view: record.default_view,
        views_version: record.views_version,
        can_manage: access.can_manage_site(),
        dropped,
    })
}

/// What a shared-view save must find unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharedViewCheck {
    /// All the list's shared views, by their common version.
    Version(u32),
    /// Only the view being replaced, which must exist, by its fingerprint.
    Base(String),
}

impl SharedViewCheck {
    /// The view the page holds may be the stored one or the stored one as upgraded to columns that
    /// replaced its own (see [`upgrade_view`]), so its fingerprint may be either.
    fn pass(
        &self,
        record: &ListRecord,
        id: Uuid,
        resolved: &ResolvedType,
    ) -> Result<(), ListError> {
        match self {
            Self::Version(version) if record.views_version == *version => Ok(()),
            Self::Version(_) => Err(stale(record)),
            Self::Base(base) => {
                let unchanged = record.views.iter().any(|shared| {
                    shared.id == id
                        && (shared.fingerprint() == *base
                            || upgrade_view(shared, resolved).0.fingerprint() == *base)
                });
                if unchanged {
                    Ok(())
                } else {
                    Err(ListError::SharedViewChanged {
                        shared: record.views.clone(),
                        default_view: record.default_view,
                        views_version: record.views_version,
                    })
                }
            }
        }
    }
}

/// Creates or replaces one shared view on the list ref, if what `check` names is unchanged. The
/// view is stored without the marks of an automatic copy.
///
/// Publishing over a base what is stored already succeeds without a write, however old the base:
/// the caller may be repeating a publish that was stored but answered with a failure.
pub async fn save_shared_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    id: Uuid,
    view: ViewRecord,
    check: SharedViewCheck,
) -> Result<SharedViewAnswer, ListError> {
    let _guard = locks::one(list).await;
    let (_, _, _, resolved) = list_context(state, actor, list, Perms::MANAGE_SITE).await?;
    let (tip, mut record) = read_list_record(state, list).await?;
    if matches!(check, SharedViewCheck::Base(_))
        && let Some(stored) = record.views.iter().find(|stored| {
            stored.id == id
                && stored.name == view.name.trim()
                && stored.fingerprint() == view.fingerprint()
        })
    {
        return Ok(SharedViewAnswer {
            view: stored.clone(),
            views_version: record.views_version,
        });
    }
    check.pass(&record, id, &resolved)?;
    let mut view = unlinked(view);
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

/// Deletes one shared view and clears it as the default and as personal parents. People's
/// automatic copies of it become ordinary personal views.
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
        ViewWriteError::CopyExists { view, version } => ListError::CopyExists { view, version },
        ViewWriteError::InvalidName | ViewWriteError::TooMany => invalid_view(None),
        ViewWriteError::Db(error) => ListError::Db(error),
    }
}

/// Creates a server-identified personal view, or updates the path view when `version` is present.
/// The answer holds the view as stored.
///
/// A create with `auto` set makes the caller's one automatic copy of its `parent`, or of All
/// items without one. If that shared view no longer exists, it makes an ordinary view instead.
pub async fn save_personal_view(
    state: &AppState,
    actor: &User,
    list: Uuid,
    path_id: Uuid,
    mut view: ViewRecord,
    version: Option<i32>,
) -> Result<PersonalViewAnswer, ListError> {
    // A new copy must not link to a shared view that is being deleted.
    let _guard = if view.auto && version.is_none() {
        Some(locks::one(list).await)
    } else {
        None
    };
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
    let shared = shared_view_ids(state, list).await?;
    let db = state.db();
    let (view, version) = match version {
        Some(version) => {
            db.update_personal_view(list, actor.id, &view, version, &shared)
                .await
        }
        None if is_orphaned_copy(&view, &shared) => {
            db.save_detached_copy(list, actor.id, &view).await
        }
        None => db.create_personal_view(list, actor.id, &view).await,
    }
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
            // The view may still name columns that replaced others: follow them first.
            let (view, lost) = upgrade_view(view, &resolved);
            let (view, dropped) = fit_view(&view, &resolved);
            (Some(view), dropped + lost.len())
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
    let pinned = q
        .pinned
        .as_deref()
        .or_else(|| fitted.as_ref().map(|view| view.pinned.as_slice()))
        .unwrap_or_default();
    check_query_parts(filters, sort, pinned, &resolved)?;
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
                flagged: q.flagged.unwrap_or(false),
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
