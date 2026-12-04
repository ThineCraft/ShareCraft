//! Creating, changing, and resolving reusable columns and content types.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{AccessError, NewEvent, NodeKind, Perms, User};
use revisions::{
    Author, CheckpointError, ColumnKind, ColumnRecord, FieldUse, GroupDef, Level, RevisionId,
    SchemaChange, Stamp, TypeChange, TypeRecord,
};
use serde_json::json;
use uuid::Uuid;

use super::{ListError, ResolvedType, resolve};
use crate::AppState;
use crate::tree::{self, author_of, now_text};

/// The fields supplied when a reusable column is created.
#[derive(Clone, Debug)]
pub struct NewColumn {
    /// The column's lasting identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Explanatory text.
    pub description: String,
    /// Gallery group used to find the column.
    pub group: String,
    /// Value kind and its settings.
    pub kind: ColumnKind,
}

/// The fields of a reusable column that may be changed in this plan.
#[derive(Clone, Debug, Default)]
pub struct ColumnEdit {
    /// A replacement display name.
    pub name: Option<String>,
    /// Replacement explanatory text.
    pub description: Option<String>,
    /// A replacement gallery group.
    pub group: Option<String>,
    /// Replacement settings. The value kind itself cannot change yet.
    pub kind: Option<ColumnKind>,
}

/// The fields supplied when a content type is created.
#[derive(Clone, Debug)]
pub struct NewType {
    /// The type's lasting identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Explanatory text.
    pub description: String,
    /// The inherited type, for a derived type.
    pub parent: Option<Uuid>,
    /// Fields of a base type.
    pub fields: Vec<FieldUse>,
    /// Groups of a base type.
    pub groups: Vec<GroupDef>,
    /// Differences of a derived type.
    pub changes: Vec<TypeChange>,
}

/// The fields of a content type that may be replaced by one new version.
#[derive(Clone, Debug, Default)]
pub struct TypeEdit {
    /// A replacement display name.
    pub name: Option<String>,
    /// Replacement explanatory text.
    pub description: Option<String>,
    /// A replacement parent; `Some(None)` makes the type a base type.
    pub parent: Option<Option<Uuid>>,
    /// Replacement base fields.
    pub fields: Option<Vec<FieldUse>>,
    /// Replacement base groups.
    pub groups: Option<Vec<GroupDef>>,
    /// Replacement derived changes.
    pub changes: Option<Vec<TypeChange>>,
}

/// Creates a reusable column, writing Git before its PostgreSQL mirror and event.
///
/// # Errors
/// Returns an access, Git, or database failure without answering a partial success.
pub async fn create_column(
    state: &AppState,
    actor: &User,
    level: Level,
    new: NewColumn,
) -> Result<ColumnRecord, ListError> {
    let _turn = state.tree_lock().lock().await;
    authorize(state, actor, &level).await?;
    if state.db().column(new.id).await?.is_some() {
        return Err(ListError::Unavailable);
    }
    let author = author_of(actor);
    let record = ColumnRecord {
        schema: 1,
        id: new.id,
        level,
        name: new.name,
        description: new.description,
        group: new.group,
        kind: new.kind,
        created: stamp(&author),
        changed: None,
    };
    let expected_tip = schema_tip(state).await?;
    let revision = write_columns(
        state,
        author,
        format!("Create column {}", record.name),
        expected_tip,
        vec![record.clone()],
    )
    .await?;
    authorize(state, actor, &record.level).await?;
    state.db().upsert_column(&record).await?;
    state
        .db()
        .append_event(&NewEvent {
            kind: "column.created",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: None,
            detail: json!({ "id": record.id }),
        })
        .await?;
    state
        .db()
        .set_schema_synced_tip(&revision.to_string())
        .await?;
    Ok(record)
}

/// Changes a reusable column. Kind conversions and narrowing settings are deferred.
///
/// # Errors
/// Returns an access, kind-change, Git, or database failure.
pub async fn change_column(
    state: &AppState,
    actor: &User,
    id: Uuid,
    edit: ColumnEdit,
) -> Result<ColumnRecord, ListError> {
    let _turn = state.tree_lock().lock().await;
    let before = state
        .db()
        .column(id)
        .await?
        .ok_or(AccessError::NotFound)?
        .record;
    authorize(state, actor, &before.level).await?;
    let mut record = before.clone();
    if let Some(name) = edit.name {
        record.name = name;
    }
    if let Some(description) = edit.description {
        record.description = description;
    }
    if let Some(group) = edit.group {
        record.group = group;
    }
    if let Some(kind) = edit.kind {
        if !allowed_kind_edit(&record.kind, &kind) {
            return Err(ListError::KindChange);
        }
        record.kind = kind;
    }
    let author = author_of(actor);
    record.changed = Some(stamp(&author));
    let expected_tip = schema_tip(state).await?;
    let revision = write_columns(
        state,
        author.clone(),
        format!("Change column {}", record.name),
        expected_tip,
        vec![record.clone()],
    )
    .await?;
    if let Err(refused) = authorize(state, actor, &record.level).await {
        take_back_column(state, author, revision, before).await;
        return Err(refused);
    }
    state.db().upsert_column(&record).await?;
    state
        .db()
        .append_event(&NewEvent {
            kind: "column.changed",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: None,
            detail: json!({ "id": record.id }),
        })
        .await?;
    state
        .db()
        .set_schema_synced_tip(&revision.to_string())
        .await?;
    Ok(record)
}

/// Creates a content type after resolving it with every current definition.
///
/// # Errors
/// Returns a structure error before Git, or an access, Git, or database failure.
pub async fn create_type(
    state: &AppState,
    actor: &User,
    level: Level,
    new: NewType,
) -> Result<TypeRecord, ListError> {
    let _turn = state.tree_lock().lock().await;
    authorize(state, actor, &level).await?;
    if state.db().content_type(new.id).await?.is_some() {
        return Err(ListError::Unavailable);
    }
    let author = author_of(actor);
    let record = TypeRecord {
        schema: 1,
        id: new.id,
        level,
        name: new.name,
        description: new.description,
        parent: new.parent,
        version: 1,
        fields: new.fields,
        groups: new.groups,
        changes: new.changes,
        created: stamp(&author),
        changed: None,
    };
    let (columns, mut types) = read_schema(state).await?;
    types.insert(record.id, record.clone());
    resolve(record.id, &types, &columns)?;
    let expected_tip = schema_tip(state).await?;
    let revision = write_types(
        state,
        author,
        format!("Create content type {}", record.name),
        expected_tip,
        vec![record.clone()],
    )
    .await?;
    authorize(state, actor, &record.level).await?;
    state.db().upsert_type(&record).await?;
    state
        .db()
        .append_event(&NewEvent {
            kind: "content_type.created",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: None,
            detail: json!({ "id": record.id, "version": record.version }),
        })
        .await?;
    state
        .db()
        .set_schema_synced_tip(&revision.to_string())
        .await?;
    Ok(record)
}

/// Writes one new version after resolving the type and every type derived from it.
///
/// # Errors
/// Returns `TypeChanged` for a stale version, a structure error before Git, or an access, Git,
/// or database failure.
pub async fn change_type(
    state: &AppState,
    actor: &User,
    id: Uuid,
    edit: TypeEdit,
    expected_version: u32,
) -> Result<TypeRecord, ListError> {
    let _turn = state.tree_lock().lock().await;
    let before = state
        .db()
        .content_type(id)
        .await?
        .ok_or(AccessError::NotFound)?
        .record;
    authorize(state, actor, &before.level).await?;
    if before.version != expected_version {
        return Err(ListError::TypeChanged);
    }
    let mut record = before.clone();
    if let Some(name) = edit.name {
        record.name = name;
    }
    if let Some(description) = edit.description {
        record.description = description;
    }
    if let Some(parent) = edit.parent {
        record.parent = parent;
    }
    if let Some(fields) = edit.fields {
        record.fields = fields;
    }
    if let Some(groups) = edit.groups {
        record.groups = groups;
    }
    if let Some(changes) = edit.changes {
        record.changes = changes;
    }
    record.version = record
        .version
        .checked_add(1)
        .ok_or(ListError::TypeChanged)?;
    let author = author_of(actor);
    record.changed = Some(stamp(&author));
    let (columns, mut types) = read_schema(state).await?;
    types.insert(record.id, record.clone());
    resolve(record.id, &types, &columns)?;
    for descendant in descendants_of(record.id, &types) {
        resolve(descendant, &types, &columns)?;
    }
    let expected_tip = schema_tip(state).await?;
    let revision = write_types(
        state,
        author.clone(),
        format!("Change content type {}", record.name),
        expected_tip,
        vec![record.clone()],
    )
    .await?;
    if let Err(refused) = authorize(state, actor, &record.level).await {
        take_back_type(state, author, revision, before, record.version).await;
        return Err(refused);
    }
    state.db().upsert_type(&record).await?;
    state
        .db()
        .append_event(&NewEvent {
            kind: "content_type.changed",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: None,
            detail: json!({ "id": record.id, "version": record.version }),
        })
        .await?;
    state
        .db()
        .set_schema_synced_tip(&revision.to_string())
        .await?;
    // Task 7 calls the list-structure update after a type change.
    Ok(record)
}

/// Resolves one current content type from the authoritative schema ref.
///
/// # Errors
/// Returns a structure or Git failure.
pub async fn resolved(state: &AppState, type_id: Uuid) -> Result<ResolvedType, ListError> {
    let (columns, types) = read_schema(state).await?;
    resolve(type_id, &types, &columns).map_err(ListError::from)
}

fn stamp(author: &Author) -> Stamp {
    Stamp {
        at: now_text(),
        by: author.clone(),
    }
}

async fn authorize(state: &AppState, actor: &User, level: &Level) -> Result<(), ListError> {
    match level {
        Level::Org => {
            let current = state.db().user(actor.id).await?;
            if current.is_some_and(|user| user.is_admin && !user.disabled) {
                Ok(())
            } else {
                Err(AccessError::Forbidden.into())
            }
        }
        Level::Site(site) => {
            let (node, access) = tree::visible(state.db(), actor, NodeId(*site)).await?;
            if node.kind != NodeKind::Site || node.deleted {
                return Err(AccessError::NotFound.into());
            }
            tree::require(&access, Perms::MANAGE_SITE)?;
            Ok(())
        }
    }
}

fn allowed_kind_edit(before: &ColumnKind, after: &ColumnKind) -> bool {
    match (before, after) {
        (
            ColumnKind::Text {
                multiline: old_multiline,
                max_length: old_max,
            },
            ColumnKind::Text {
                multiline: new_multiline,
                max_length: new_max,
            },
        ) => old_multiline == new_multiline && new_max >= old_max,
        (
            ColumnKind::Choice {
                choices: old_choices,
                multiple: old_multiple,
            },
            ColumnKind::Choice {
                choices: new_choices,
                multiple: new_multiple,
            },
        ) => {
            old_multiple == new_multiple
                && new_choices.len() >= old_choices.len()
                && old_choices
                    .iter()
                    .zip(new_choices)
                    .all(|(old, new)| old.value == new.value)
        }
        _ => before == after,
    }
}

fn descendants_of(id: Uuid, types: &HashMap<Uuid, TypeRecord>) -> Vec<Uuid> {
    types
        .keys()
        .copied()
        .filter(|candidate| *candidate != id && descends_from(*candidate, id, types))
        .collect()
}

fn descends_from(candidate: Uuid, ancestor: Uuid, types: &HashMap<Uuid, TypeRecord>) -> bool {
    let mut seen = HashSet::new();
    let mut next = types.get(&candidate).and_then(|record| record.parent);
    while let Some(parent) = next {
        if parent == ancestor {
            return true;
        }
        if !seen.insert(parent) {
            return false;
        }
        next = types.get(&parent).and_then(|record| record.parent);
    }
    false
}

async fn read_schema(
    state: &AppState,
) -> Result<(HashMap<Uuid, ColumnRecord>, HashMap<Uuid, TypeRecord>), ListError> {
    let store = Arc::clone(state.checkpointer());
    let (columns, types) = tokio::task::spawn_blocking(move || store.read_schema())
        .await
        .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))??;
    Ok((
        columns
            .into_iter()
            .map(|record| (record.id, record))
            .collect(),
        types
            .into_iter()
            .map(|record| (record.id, record))
            .collect(),
    ))
}

async fn schema_tip(state: &AppState) -> Result<Option<RevisionId>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.schema_tip())
        .await
        .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn write_columns(
    state: &AppState,
    author: Author,
    message: String,
    expected_tip: Option<RevisionId>,
    columns: Vec<ColumnRecord>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_schema(&SchemaChange {
            author: &author,
            message: &message,
            expected_tip: expected_tip.as_ref(),
            columns: &columns,
            types: &[],
        })
    })
    .await
    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

async fn write_types(
    state: &AppState,
    author: Author,
    message: String,
    expected_tip: Option<RevisionId>,
    types: Vec<TypeRecord>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_schema(&SchemaChange {
            author: &author,
            message: &message,
            expected_tip: expected_tip.as_ref(),
            columns: &[],
            types: &types,
        })
    })
    .await
    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

async fn take_back_column(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    before: ColumnRecord,
) {
    let result = write_columns(
        state,
        author,
        format!("Undo: Change column {}", before.name),
        Some(expected_tip),
        vec![before],
    )
    .await;
    if let Err(error) = result {
        eprintln!("sharecraft-server: could not take back a column change: {error}");
    }
}

async fn take_back_type(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    mut before: TypeRecord,
    written_version: u32,
) {
    let Some(undo_version) = written_version.checked_add(1) else {
        eprintln!("sharecraft-server: could not take back a content-type version overflow");
        return;
    };
    before.version = undo_version;
    before.changed = Some(stamp(&author));
    let result = write_types(
        state,
        author,
        format!("Undo: Change content type {}", before.name),
        Some(expected_tip),
        vec![before],
    )
    .await;
    if let Err(error) = result {
        eprintln!("sharecraft-server: could not take back a content-type change: {error}");
    }
}
