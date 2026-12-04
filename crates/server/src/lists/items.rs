//! Authoritative Git saves and PostgreSQL reads for list items.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{AccessError, NewEvent, Perms, QuotaError, User, WriteRefused};
use revisions::{Author, ColumnKind, ItemRecord, ListChange, RevisionId, TypeRef};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::values::{ItemInput, check_item};
use super::{ListError, ResolvedGroup, ResolvedType, locks, schema, tables};
use crate::{AppState, tree};

const MAX_ITEM_BYTES: usize = 1024 * 1024;

/// The largest request body the item routes read (2 MiB): room for any item whose stored JSON
/// fits [`MAX_ITEM_BYTES`], so an item just over that limit is answered `413 too_large` by
/// the item check rather than cut off by the server's 16 KiB default.
pub const MAX_ITEM_BODY: usize = 2 * 1024 * 1024;

/// A successful item save and the list commit that versions it.
#[derive(Clone, Debug, Serialize)]
pub struct SavedItem {
    /// The authoritative item record.
    pub item: ItemRecord,
    /// The commit containing this save.
    pub version: String,
}

/// One PostgreSQL-backed page of live items.
#[derive(Clone, Debug, Serialize)]
pub struct ItemPage {
    /// Items newest first.
    pub items: Vec<Value>,
    /// Total live items before paging.
    pub total: u64,
}

/// Saves a new or existing item through Git and its generated PostgreSQL tables.
///
/// # Errors
/// Returns access, validation, conflict, quota, Git, or mirror errors described by [`ListError`].
pub async fn save_item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Option<Uuid>,
    input: ItemInput,
    base_version: Option<String>,
) -> Result<SavedItem, ListError> {
    let _guard = locks::one(list).await;
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    let needs = if item.is_some() {
        Perms::EDIT
    } else {
        Perms::ADD
    };
    tree::require(&access, needs)?;
    let list_row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    if list_row.unavailable || !tables::storable(state, list).await? {
        return Err(ListError::Unavailable);
    }
    let id = item.unwrap_or_else(Uuid::new_v4);
    let current_version = state.db().item_version(list, id).await?;
    if current_version != base_version {
        return changed(state, list, id).await;
    }
    let previous = read_git_item(state, list, id).await?;
    if item.is_some() && previous.is_none() {
        return Err(AccessError::NotFound.into());
    }
    let resolved = schema::resolved(state, list_row.content_type).await?;
    let people = state
        .db()
        .users()
        .await?
        .into_iter()
        .filter(|user| !user.disabled)
        .map(|user| (user.id.0, user.name))
        .collect::<HashMap<_, _>>();
    let targets = lookup_targets(state, actor, &resolved, &input, previous.as_ref()).await?;
    let checked = check_item(&resolved, &input, previous.as_ref(), &people, &targets)?;
    if item.is_some() && !checked.changed {
        return Ok(SavedItem {
            item: previous.ok_or(AccessError::NotFound)?,
            version: current_version.ok_or(AccessError::NotFound)?,
        });
    }
    let map = state.db().list_map(list).await?;
    let author = tree::author_of(actor);
    let at = tree::now_text();
    let (record, rows) = checked.finish(&resolved, &map, id, list, &author, &at, item.is_none())?;
    let bytes = item_bytes(&record)?;
    if bytes > MAX_ITEM_BYTES {
        return Err(ListError::TooLarge);
    }
    // D224 follows the document model: every Git-stored item version counts its full JSON size.
    let reservation = state
        .db()
        .reserve_bytes(NodeId(list_row.site), bytes as u64)
        .await
        .map_err(|error| match error {
            QuotaError::Exceeded => ListError::Access(AccessError::QuotaExceeded),
            QuotaError::Db(error) => ListError::Db(error),
        })?;
    let expected_tip = list_tip(state, list).await?;
    let message = if item.is_some() {
        format!("list: change {id}")
    } else {
        format!("list: add {id}")
    };
    let revision = match write_git(
        state,
        author.clone(),
        message,
        list,
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await
    {
        Ok(revision) => revision,
        Err(error) => {
            crate::blobs::release(state.db(), reservation).await;
            return Err(error);
        }
    };
    let event = NewEvent {
        kind: if item.is_some() {
            "list.item.changed"
        } else {
            "list.item.created"
        },
        actor: Some(actor.id),
        subject: None,
        document: None,
        node: Some(NodeId(list)),
        detail: json!({ "list": list, "item": id }),
    };
    match state
        .db()
        .write_item(
            list,
            actor.id,
            needs,
            base_version.as_deref(),
            &revision.to_string(),
            &rows,
            event,
        )
        .await
    {
        Ok(()) => {
            crate::blobs::commit(state.db(), reservation).await;
            Ok(SavedItem {
                item: record,
                version: revision.to_string(),
            })
        }
        Err(WriteRefused::Access(error)) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(error.into())
        }
        Err(WriteRefused::Changed) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            changed(state, list, id).await
        }
        Err(WriteRefused::Unique(constraint)) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::InvalidValue {
                column: unique_column(&map, constraint.as_deref()),
                reason: "That value is already used.".into(),
            })
        }
        Err(WriteRefused::Invalid { column, constraint }) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::InvalidValue {
                column: refused_column(&map, column, constraint.as_deref()),
                reason: "The database refused that value.".into(),
            })
        }
        Err(WriteRefused::StructurePending) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::StructurePending)
        }
        Err(WriteRefused::Failed(error) | WriteRefused::CommitOutcomeUnknown(error)) => {
            crate::blobs::commit(state.db(), reservation).await;
            if let Err(mark_error) = state.db().mark_list_unavailable(list).await {
                eprintln!(
                    "sharecraft-server: list {list} could not be marked unavailable: {mark_error}"
                );
            }
            repair_after_allowed_failure(state, list);
            eprintln!("sharecraft-server: list {list} mirror failed after Git commit: {error}");
            Err(ListError::Unavailable)
        }
    }
}

/// Reads one visible item from Git and its mirrored version.
pub async fn item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
) -> Result<(ItemRecord, String), ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    let version = state
        .db()
        .item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let item = read_current_item(state, list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    Ok((item, version))
}

/// Lookup target lists used by this list that the caller may currently view.
pub async fn readable_lists(
    state: &AppState,
    actor: &User,
    list: Uuid,
) -> Result<Vec<Uuid>, ListError> {
    let row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    let resolved = schema::resolved(state, row.content_type).await?;
    let mut candidates = HashSet::new();
    lookup_lists(&resolved.root, &mut candidates);
    let mut readable = Vec::new();
    for candidate in candidates {
        if tree::visible(state.db(), actor, NodeId(candidate))
            .await
            .is_ok_and(|(_, access)| access.perms.contains(Perms::VIEW))
        {
            readable.push(candidate);
        }
    }
    readable.sort_unstable();
    Ok(readable)
}

/// Reads a newest-first PostgreSQL page of visible list items.
pub async fn page(
    state: &AppState,
    actor: &User,
    list: Uuid,
    offset: u32,
    limit: u32,
) -> Result<ItemPage, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    let row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    if row.unavailable {
        return Err(ListError::Unavailable);
    }
    let map = state.db().list_map(list).await?;
    let items = state
        .db()
        .item_page(list, &map, i64::from(offset), i64::from(limit))
        .await?;
    let total = state.db().item_count(&map).await?;
    Ok(ItemPage { items, total })
}

async fn changed<T>(state: &AppState, list: Uuid, item: Uuid) -> Result<T, ListError> {
    let current = read_current_item(state, list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    Err(ListError::ItemChanged(Box::new(current)))
}

async fn read_current_item(
    state: &AppState,
    list: Uuid,
    item: Uuid,
) -> Result<Option<ItemRecord>, ListError> {
    let Some(mut record) = read_git_item(state, list, item).await? else {
        return Ok(None);
    };
    let row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    let resolved = schema::resolved(state, row.content_type).await?;
    record.content_type = TypeRef {
        id: resolved.id,
        version: resolved.version,
    };
    Ok(Some(record))
}

async fn read_git_item(
    state: &AppState,
    list: Uuid,
    item: Uuid,
) -> Result<Option<ItemRecord>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.read_item(list, item))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn list_tip(state: &AppState, list: Uuid) -> Result<Option<RevisionId>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.list_tip(list))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn write_git(
    state: &AppState,
    author: Author,
    message: String,
    list: Uuid,
    expected_tip: Option<RevisionId>,
    items: Vec<ItemRecord>,
    remove: Vec<Uuid>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_list(&ListChange {
            author: &author,
            message: &message,
            list,
            expected_tip: expected_tip.as_ref(),
            list_record: None,
            items: &items,
            remove: &remove,
        })
    })
    .await
    .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

async fn take_back(
    state: &AppState,
    list: Uuid,
    author: &Author,
    revision: &RevisionId,
    previous: Option<ItemRecord>,
    item: Uuid,
) {
    let (items, remove) = previous.map_or_else(
        || (Vec::new(), vec![item]),
        |record| (vec![record], Vec::new()),
    );
    match write_git(
        state,
        author.clone(),
        format!("list: take back {item}"),
        list,
        Some(revision.clone()),
        items,
        remove,
    )
    .await
    {
        Ok(tip) => {
            if let Err(error) = state.db().mark_list_synced(list, &tip.to_string()).await {
                eprintln!(
                    "sharecraft-server: list {list} take-back tip could not be recorded: {error}"
                );
                let _ = state.db().mark_list_unavailable(list).await;
                repair_after_allowed_failure(state, list);
            }
        }
        Err(error) => {
            eprintln!("sharecraft-server: could not take back list item {item}: {error}");
            let _ = state.db().mark_list_unavailable(list).await;
            repair_after_allowed_failure(state, list);
        }
    }
}

fn item_bytes(item: &ItemRecord) -> Result<usize, ListError> {
    let mut bytes = serde_json::to_vec_pretty(item)
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?;
    bytes.push(b'\n');
    Ok(bytes.len())
}

fn unique_column(map: &records::ListMap, constraint: Option<&str>) -> Uuid {
    constraint_column(map, constraint)
}

fn refused_column(map: &records::ListMap, column: Option<Uuid>, constraint: Option<&str>) -> Uuid {
    column.unwrap_or_else(|| constraint_column(map, constraint))
}

fn constraint_column(map: &records::ListMap, constraint: Option<&str>) -> Uuid {
    map.columns
        .values()
        .find(|column| {
            let table = column.group.map_or_else(
                || records::item_table(map.table_no),
                |group| {
                    map.groups
                        .get(&group)
                        .and_then(|group| group.group_no)
                        .map_or_else(String::new, |group| {
                            records::group_table(map.table_no, group)
                        })
                },
            );
            let prefix = format!("{table}_c_{}", column.column_no);
            constraint.is_some_and(|constraint| {
                constraint
                    .strip_prefix(&prefix)
                    .is_some_and(|suffix| suffix.starts_with('_'))
            })
        })
        .map_or_else(Uuid::nil, |column| column.column)
}

async fn lookup_targets(
    state: &AppState,
    actor: &User,
    resolved: &ResolvedType,
    input: &ItemInput,
    previous: Option<&ItemRecord>,
) -> Result<HashMap<Uuid, String>, ListError> {
    let mut wanted = Vec::new();
    collect_lookups(
        &resolved.root,
        &input.values,
        &input.groups,
        previous.map(|item| &item.values),
        previous.map(|item| &item.groups),
        &mut wanted,
    );
    let mut targets = HashMap::new();
    for (column, target_list, shown, target_item) in wanted {
        let (_, access) = tree::visible(state.db(), actor, NodeId(target_list))
            .await
            .map_err(|_| ListError::InvalidValue {
                column,
                reason: "Choose an item from a readable list.".into(),
            })?;
        tree::require(&access, Perms::VIEW).map_err(|_| ListError::InvalidValue {
            column,
            reason: "Choose an item from a readable list.".into(),
        })?;
        let map = state.db().list_map(target_list).await?;
        let text = state
            .db()
            .lookup_shown(target_list, &map, shown, target_item)
            .await?
            .ok_or(ListError::InvalidValue {
                column,
                reason: "Choose a readable item.".into(),
            })?;
        targets.insert(target_item, text);
    }
    Ok(targets)
}

fn collect_lookups(
    group: &ResolvedGroup,
    values: &serde_json::Map<String, Value>,
    groups: &serde_json::Map<String, Value>,
    previous_values: Option<&serde_json::Map<String, Value>>,
    previous_groups: Option<&serde_json::Map<String, Value>>,
    out: &mut Vec<(Uuid, Uuid, Uuid, Uuid)>,
) {
    for field in &group.fields {
        if let ColumnKind::Lookup { list, shown } = field.column.kind
            && !field.uses.read_only
            && let Some(item) = values
                .get(&field.column.id.to_string())
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
            && previous_values
                .and_then(|values| values.get(&field.column.id.to_string()))
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                != Some(item)
        {
            out.push((field.column.id, list, shown, item));
        }
    }
    for nested in &group.groups {
        if let Some(entries) = groups.get(&nested.id.to_string()).and_then(Value::as_array) {
            for entry in entries {
                let empty_values = serde_json::Map::new();
                let empty_groups = serde_json::Map::new();
                let values = entry
                    .get("values")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_values);
                let groups = entry
                    .get("groups")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_groups);
                let entry_id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok());
                let previous = previous_groups
                    .and_then(|groups| groups.get(&nested.id.to_string()))
                    .and_then(Value::as_array)
                    .and_then(|entries| {
                        if nested.repeating {
                            entries.iter().find(|entry| {
                                entry
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .and_then(|id| Uuid::parse_str(id).ok())
                                    == entry_id
                            })
                        } else {
                            entries.first().filter(|entry| {
                                entry_id.is_none()
                                    || entry
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .and_then(|id| Uuid::parse_str(id).ok())
                                        == entry_id
                            })
                        }
                    });
                collect_lookups(
                    nested,
                    values,
                    groups,
                    previous
                        .and_then(|entry| entry.get("values"))
                        .and_then(Value::as_object),
                    previous
                        .and_then(|entry| entry.get("groups"))
                        .and_then(Value::as_object),
                    out,
                );
            }
        }
    }
}

fn lookup_lists(group: &ResolvedGroup, out: &mut HashSet<Uuid>) {
    for field in &group.fields {
        if let ColumnKind::Lookup { list, .. } = field.column.kind {
            out.insert(list);
        }
    }
    for nested in &group.groups {
        lookup_lists(nested, out);
    }
}

/// Task 11 fills this hook with `lists::reconcile::repair_list` scheduling.
fn repair_after_allowed_failure(_state: &AppState, _list: Uuid) {}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::collections::HashMap;

    use records::{ColumnMap, GroupMap, ListMap};
    use revisions::{Author, ColumnKind, ColumnRecord, FieldUse, Level, Stamp};
    use serde_json::{Map, json};
    use uuid::Uuid;

    use super::{collect_lookups, refused_column};
    use crate::lists::{ResolvedField, ResolvedGroup};

    #[test]
    fn database_constraint_names_the_mapped_column() {
        let list = Uuid::new_v4();
        let item_column = Uuid::new_v4();
        let group = Uuid::new_v4();
        let group_column = Uuid::new_v4();
        let map = ListMap {
            list,
            table_no: 7,
            next_column: 4,
            next_group: 3,
            structure_pending: false,
            item_exists: true,
            columns: HashMap::from([
                (
                    item_column,
                    ColumnMap {
                        column: item_column,
                        group: None,
                        column_no: 2,
                        pg_type: "numeric".into(),
                        indexed: false,
                        unique: false,
                    },
                ),
                (
                    group_column,
                    ColumnMap {
                        column: group_column,
                        group: Some(group),
                        column_no: 3,
                        pg_type: "numeric".into(),
                        indexed: false,
                        unique: false,
                    },
                ),
            ]),
            groups: HashMap::from([(
                group,
                GroupMap {
                    group,
                    parent_group: None,
                    repeating: true,
                    group_no: Some(2),
                    item_indexed: true,
                    parent_indexed: false,
                },
            )]),
        };

        assert_eq!(
            refused_column(&map, None, Some("lt_7_c_2_check")),
            item_column
        );
        assert_eq!(
            refused_column(&map, None, Some("lt_7_g_2_c_3_check")),
            group_column
        );
        assert_eq!(
            refused_column(&map, Some(item_column), Some("lt_7_g_2_c_3_check")),
            item_column
        );
        assert_eq!(refused_column(&map, None, Some("lt_7_pkey")), Uuid::nil());
    }

    #[test]
    fn collect_lookups_treats_missing_values_or_groups_as_empty() {
        let lookup = Uuid::new_v4();
        let target_list = Uuid::new_v4();
        let shown = Uuid::new_v4();
        let target_item = Uuid::new_v4();
        let nested_id = Uuid::new_v4();
        let previous_entry = Uuid::new_v4();
        let replacement_entry = Uuid::new_v4();
        let stamp = Stamp {
            at: "2026-12-04T12:00:00Z".into(),
            by: Author {
                id: Uuid::new_v4().to_string(),
                name: "Ann".into(),
            },
        };
        let field = ResolvedField {
            column: ColumnRecord {
                schema: 1,
                id: lookup,
                level: Level::Org,
                name: "Lookup".into(),
                description: String::new(),
                group: String::new(),
                kind: ColumnKind::Lookup {
                    list: target_list,
                    shown,
                },
                created: stamp,
                changed: None,
            },
            uses: FieldUse {
                column: lookup,
                required: false,
                hidden: false,
                default: None,
                read_only: false,
                indexed: false,
                unique: false,
            },
        };
        let root = ResolvedGroup {
            id: Uuid::new_v4(),
            name: "Root".into(),
            repeating: false,
            fields: Vec::new(),
            groups: vec![ResolvedGroup {
                id: nested_id,
                name: "Nested".into(),
                repeating: false,
                fields: vec![field],
                groups: Vec::new(),
            }],
        };
        let groups = json!({
            (nested_id.to_string()): [
                {
                    "id": replacement_entry,
                    "values": { (lookup.to_string()): { "id": target_item } }
                }
            ]
        });
        let previous_groups = json!({
            (nested_id.to_string()): [{
                "id": previous_entry,
                "values": { (lookup.to_string()): { "id": target_item } },
                "groups": {}
            }]
        });
        let mut wanted = Vec::new();

        collect_lookups(
            &root,
            &Map::new(),
            groups.as_object().expect("groups object"),
            None,
            previous_groups.as_object(),
            &mut wanted,
        );

        assert_eq!(wanted, vec![(lookup, target_list, shown, target_item)]);
    }
}
