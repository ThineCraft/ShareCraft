//! Creating, changing, and resolving reusable columns and content types.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{AccessError, NewEvent, NodeKind, Perms, User, validate_node_name};
use revisions::{
    Author, CheckpointError, ColumnKind, ColumnRecord, FieldUse, GroupDef, Level, Replacement,
    RevisionId, SchemaChange, SchemaDefinitionKind, Stamp, TypeChange, TypeRecord,
};
use serde::Deserialize;
use serde_json::json;
use table_core::DecimalParts;
use table_core::convert::{ConvertRule, in_place, rule_for};
use uuid::Uuid;

use super::structure::{resolve_for_save, resolve_for_serving};
use super::structure_edit::{self, ListEdit};
use super::{ListError, ResolvedType, StructureError, resolve};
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
    /// A replacement kind or settings. A change that keeps every old value stays in place; any
    /// other makes a new column that replaces this one in every type that uses it.
    pub kind: Option<ColumnKind>,
    /// Between choice kinds, the new name of each renamed choice, or `null` for a removed one.
    pub choice_renames: BTreeMap<String, Option<String>>,
}

/// What a change to a shared column did.
#[derive(Clone, Debug)]
pub enum ColumnChange {
    /// The column was edited where it stands.
    InPlace(ColumnRecord),
    /// A new column replaced it in every type that used it.
    Replaced {
        /// The new column.
        column: ColumnRecord,
        /// The column that was replaced.
        replaced: Uuid,
        /// The jobs that convert the types' lists, one for each type that introduced the column.
        jobs: Vec<Uuid>,
    },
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
    /// Replacements this edit makes, added after the type's own earlier ones. The server works
    /// out each rule from the two columns' kinds and stamps it with the new type version.
    pub replaced: Option<Vec<NewReplacement>>,
    /// A list's column edits to make to the type's own form (its fields, or its changes when it
    /// is derived), with the columns and replacements they need. Replaces `fields`, `groups`,
    /// `changes` and `replaced`, which are then left out.
    pub structure: Option<StructureEdit>,
}

/// A list's column edits, to be turned into a type's own form while the type is locked.
#[derive(Clone, Debug)]
pub struct StructureEdit {
    /// The edits, already validated against the type's current structure.
    pub edits: Vec<ListEdit>,
}

/// A replacement asked for by an edit: which column the type now uses in place of which. The
/// conversion rule is never taken from the caller.
#[derive(Clone, Debug, Deserialize)]
pub struct NewReplacement {
    /// The column that leaves the type.
    pub old: Uuid,
    /// The column that takes its place.
    pub new: Uuid,
    /// Between choice kinds, the new name of each renamed choice, or `null` for a removed one.
    #[serde(default)]
    pub renames: BTreeMap<String, Option<String>>,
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
    let (columns, _) = read_schema(state).await?;
    if columns.contains_key(&new.id) {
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
        replaced_by: None,
    };
    validate_column(&record)?;
    let expected_tip = schema_tip(state).await?;
    let revision = write_columns(
        state,
        author.clone(),
        format!("Create column {}", record.name),
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await?;
    let applied = state
        .db()
        .apply_schema_change(
            std::slice::from_ref(&record),
            &[],
            actor.id,
            &record.level,
            NewEvent {
                kind: "column.created",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": record.id }),
            },
            &revision.to_string(),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            take_back_created_column(state, author, revision, record.id).await;
        } else {
            eprintln!(
                "sharecraft-server: column creation {} may or may not be in the database: \
                 {error}",
                record.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    Ok(record)
}

/// Changes a reusable column.
///
/// A kind change that keeps every old value (see `table_core::convert::in_place`) is made where
/// the column stands. Any other makes a new column with the old one's name, group and description
/// that replaces it, in one schema commit, in every type that uses it; one job for each type
/// that introduced the column converts that type's lists.
///
/// # Errors
/// Returns an access failure (the column's owner level, and the right to manage every type that
/// uses the column, are checked before anything is written), `NoConversion` when no rule links
/// the two kinds, or a structure, Git, or database failure.
pub async fn change_column(
    state: &AppState,
    actor: &User,
    id: Uuid,
    edit: ColumnEdit,
) -> Result<ColumnChange, ListError> {
    let turn = state.tree_lock().lock().await;
    let (columns, types) = read_schema(state).await?;
    let before = columns.get(&id).cloned().ok_or(AccessError::NotFound)?;
    authorize(state, actor, &before.level).await?;
    let replacing = edit
        .kind
        .as_ref()
        .is_some_and(|kind| !in_place(&before.kind, kind));
    if replacing {
        return replace_column(state, actor, turn, (columns, types), before, edit).await;
    }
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
        record.kind = kind;
    }
    let author = author_of(actor);
    record.changed = Some(stamp(&author));
    validate_column(&record)?;
    let expected_tip = schema_tip(state).await?;
    let revision = write_columns(
        state,
        author.clone(),
        format!("Change column {}", record.name),
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await?;
    let applied = state
        .db()
        .apply_schema_change(
            std::slice::from_ref(&record),
            &[],
            actor.id,
            &record.level,
            NewEvent {
                kind: "column.changed",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": record.id }),
            },
            &revision.to_string(),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            take_back_column(state, author, revision, before).await;
        } else {
            eprintln!(
                "sharecraft-server: column change {} may or may not be in the database: {error}",
                record.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    Ok(ColumnChange::InPlace(record))
}

/// Every type that uses a column, rewritten to use its replacement, and the new column.
pub(super) struct GalleryPlan {
    /// The column being replaced, marked as replaced.
    pub old: ColumnRecord,
    /// The column that takes its place.
    pub new: ColumnRecord,
    /// The rule that converts the old column's values.
    pub rule: ConvertRule,
    /// The types that hold the column in their own record, as they were.
    pub before: Vec<TypeRecord>,
    /// The same types, at their next version.
    pub updated: Vec<TypeRecord>,
    /// The types that bring the column in (it is not inherited): each holds a replacement, and
    /// its lists, with those of the types derived from it, are converted by one job.
    pub introducers: Vec<Uuid>,
}

type ColumnMap = HashMap<Uuid, ColumnRecord>;
type TypeMap = HashMap<Uuid, TypeRecord>;

/// Swaps the field of `old` for the field of `new` in these fields and groups, converting the
/// default; whether there was one.
fn swap_in_fields(
    fields: &mut [FieldUse],
    groups: &mut [GroupDef],
    (old, new): (Uuid, Uuid),
    rule: &ConvertRule,
) -> bool {
    let mut found = false;
    for field in fields.iter_mut().filter(|field| field.column == old) {
        *field = structure_edit::replacement_field(field, new, rule);
        found = true;
    }
    for group in groups.iter_mut() {
        found |= swap_in_fields(&mut group.fields, &mut group.groups, (old, new), rule);
    }
    found
}

/// Swaps the column in a derived type's own changes; whether it was named there.
fn swap_in_changes(changes: &mut [TypeChange], pair: (Uuid, Uuid), rule: &ConvertRule) -> bool {
    let mut found = false;
    for change in changes.iter_mut() {
        match change {
            TypeChange::AddField { field, .. } if field.column == pair.0 => {
                *field = structure_edit::replacement_field(field, pair.1, rule);
                found = true;
            }
            TypeChange::AddGroup { group, .. } => {
                found |= swap_in_fields(&mut group.fields, &mut group.groups, pair, rule);
            }
            TypeChange::ChangeUse { column, field } if *column == pair.0 => {
                *column = pair.1;
                *field = structure_edit::replacement_field(field, pair.1, rule);
                found = true;
            }
            TypeChange::Remove { id } if *id == pair.0 => {
                *id = pair.1;
                found = true;
            }
            _ => {}
        }
    }
    found
}

/// Plans the replacement of `old` by `new`, which holds the new kind, in every type that names it.
///
/// A type that names the column in its own record (its fields, or its changes) is rewritten to
/// name the new column, and its version goes up. One that also brings the column in (it is not
/// inherited) holds the replacement, built here with the rule between the two kinds.
fn plan_kind_change(
    columns: &ColumnMap,
    types: &TypeMap,
    old: &ColumnRecord,
    new: ColumnRecord,
    renames: &BTreeMap<String, Option<String>>,
    author: &Author,
) -> Result<GalleryPlan, ListError> {
    validate_column(&new)?;
    let rule = rule_for(&old.kind, &new.kind, renames).map_err(|_| ListError::NoConversion)?;
    let mut closed = old.clone();
    // D219: the old definition stays as it was; only the pointer to its replacement is added.
    closed.replaced_by = Some(new.id);
    let mut after_columns = columns.clone();
    after_columns.insert(new.id, new.clone());
    after_columns.insert(closed.id, closed.clone());
    let mut named: Vec<&TypeRecord> = types.values().collect();
    named.sort_by_cached_key(|record| (record.name.to_lowercase(), record.id));
    let mut after_types = types.clone();
    let (mut before, mut updated, mut introducers) = (Vec::new(), Vec::new(), Vec::new());
    for record in named {
        let mut next = record.clone();
        let pair = (old.id, new.id);
        let mut found = swap_in_fields(&mut next.fields, &mut next.groups, pair, &rule);
        found |= swap_in_changes(&mut next.changes, pair, &rule);
        if !found {
            continue;
        }
        let before_resolved = resolve(record.id, types, columns)?;
        let introduces = before_resolved.field(old.id).is_some()
            && match record.parent {
                None => true,
                Some(parent) => resolve(parent, types, columns)?.field(old.id).is_none(),
            };
        next.version = next.version.checked_add(1).ok_or(ListError::TypeChanged)?;
        next.changed = Some(stamp(author));
        if introduces {
            let requested = NewReplacement {
                old: old.id,
                new: new.id,
                renames: renames.clone(),
            };
            let replacement = checked_replacement(
                &requested,
                &after_columns,
                &before_resolved,
                &next.replaced,
                next.version,
            )?;
            next.replaced.push(replacement);
            introducers.push(next.id);
        }
        validate_type(&next)?;
        after_types.insert(next.id, next.clone());
        before.push(record.clone());
        updated.push(next);
    }
    for record in &updated {
        resolve_for_save(record.id, &after_types, &after_columns)?;
        for descendant in descendants_of(record.id, &after_types) {
            resolve(descendant, &after_types, &after_columns)?;
        }
    }
    Ok(GalleryPlan {
        old: closed,
        new,
        rule,
        before,
        updated,
        introducers,
    })
}

/// Reads the schema and plans a kind change of one gallery column; `None` when the new kind keeps
/// every old value (the change is made in place).
///
/// # Errors
/// Returns `NotFound` for an unknown column, `Forbidden` without the column's owner level,
/// `InvalidRequest` for a column replaced already, `NoConversion`, or a structure or Git failure.
pub(super) async fn plan_column_kind(
    state: &AppState,
    actor: &User,
    id: Uuid,
    kind: ColumnKind,
    renames: &BTreeMap<String, Option<String>>,
) -> Result<Option<GalleryPlan>, ListError> {
    let (columns, types) = read_schema(state).await?;
    let old = columns.get(&id).cloned().ok_or(AccessError::NotFound)?;
    authorize(state, actor, &old.level).await?;
    if in_place(&old.kind, &kind) {
        return Ok(None);
    }
    if old.replaced_by.is_some() {
        return Err(ListError::InvalidRequest);
    }
    let author = author_of(actor);
    let new = ColumnRecord {
        id: Uuid::new_v4(),
        kind,
        created: stamp(&author),
        changed: None,
        replaced_by: None,
        ..old.clone()
    };
    plan_kind_change(&columns, &types, &old, new, renames, &author).map(Some)
}

/// Makes the replacement of a column the edit changes the kind of. The tree turn is held until
/// the change is committed.
async fn replace_column(
    state: &AppState,
    actor: &User,
    turn: tokio::sync::MutexGuard<'_, ()>,
    (columns, types): (ColumnMap, TypeMap),
    before: ColumnRecord,
    edit: ColumnEdit,
) -> Result<ColumnChange, ListError> {
    let Some(kind) = edit.kind else {
        return Err(ListError::InvalidRequest);
    };
    if before.replaced_by.is_some() {
        return Err(ListError::InvalidRequest);
    }
    let author = author_of(actor);
    let new = ColumnRecord {
        id: Uuid::new_v4(),
        name: edit.name.unwrap_or_else(|| before.name.clone()),
        description: edit
            .description
            .unwrap_or_else(|| before.description.clone()),
        group: edit.group.unwrap_or_else(|| before.group.clone()),
        kind,
        created: stamp(&author),
        changed: None,
        replaced_by: None,
        level: before.level.clone(),
        schema: before.schema,
    };
    let plan = plan_kind_change(
        &columns,
        &types,
        &before,
        new,
        &edit.choice_renames,
        &author,
    )?;
    // The caller must manage every type that is rewritten, before anything is written.
    for record in &plan.updated {
        authorize(state, actor, &record.level).await?;
    }
    let expected_tip = schema_tip(state).await?;
    let mut written = vec![plan.old.clone(), plan.new.clone()];
    written.sort_by_key(|record| record.id);
    let revision = write_both(
        state,
        author.clone(),
        format!("Change the kind of column {}", plan.new.name),
        expected_tip,
        (written.clone(), plan.updated.clone()),
        (Vec::new(), Vec::new()),
    )
    .await?;
    // As in `change_type`: the jobs and their waiting list rows are made before the new type
    // versions are committed to the database, where structure runs read them. A job for a type
    // with no list is not made. One job for each type, because a job belongs to one type.
    let mut jobs = Vec::new();
    for id in &plan.introducers {
        if let Some(record) = plan.updated.iter().find(|record| record.id == *id)
            && let Some(job) = start_job(state, actor, record).await
        {
            jobs.push(job);
        }
    }
    let applied = state
        .db()
        .apply_schema_change(
            &written,
            &plan.updated,
            actor.id,
            &plan.old.level,
            NewEvent {
                kind: "column.replaced",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": plan.old.id, "replaced_by": plan.new.id }),
            },
            &revision.to_string(),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            for job in &jobs {
                if let Err(delete_error) = state.db().delete_job(*job).await {
                    eprintln!("sharecraft-server: job {job} could not be deleted: {delete_error}");
                }
            }
            take_back_replacement(state, author, revision, &plan).await;
        } else {
            eprintln!(
                "sharecraft-server: column replacement {} may or may not be in the database: \
                 {error}",
                plan.old.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    if !jobs.is_empty() {
        claim_first_turns(state).await;
    }
    drop(turn);
    for record in &plan.updated {
        if let Err(error) = super::tables::apply_to_lists(state, record.id).await {
            eprintln!(
                "sharecraft-server: the kind change of column {} committed, but one or more lists \
                 of type {} remain pending: {error}",
                plan.old.id, record.id
            );
        }
    }
    Ok(ColumnChange::Replaced {
        replaced: plan.old.id,
        column: plan.new,
        jobs,
    })
}

/// Puts the types and the old column back as they were, and removes the new column, after the
/// database refused a replacement. The types come back one version higher than the failed
/// write, as `take_back_type` does.
async fn take_back_replacement(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    plan: &GalleryPlan,
) {
    let mut restored = Vec::new();
    for (before, written) in plan.before.iter().zip(&plan.updated) {
        let Some(version) = written.version.checked_add(1) else {
            eprintln!("sharecraft-server: could not take back a content-type version overflow");
            mark_schema_out_of_step(state).await;
            return;
        };
        let mut record = before.clone();
        record.version = version;
        record.changed = Some(stamp(&author));
        restored.push(record);
    }
    let old = ColumnRecord {
        replaced_by: None,
        ..plan.old.clone()
    };
    let result = write_both(
        state,
        author,
        format!("Undo: Change the kind of column {}", plan.new.name),
        Some(expected_tip),
        (vec![old], restored.clone()),
        (vec![plan.new.id], Vec::new()),
    )
    .await;
    match result {
        Ok(revision) => {
            for record in &restored {
                mirror_restored_type(state, record, &revision).await;
            }
        }
        Err(error) => {
            eprintln!("sharecraft-server: could not take back a column replacement: {error}");
            mark_schema_out_of_step(state).await;
        }
    }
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
    let (columns, mut types) = read_schema(state).await?;
    if types.contains_key(&new.id) {
        return Err(ListError::Unavailable);
    }
    let author = author_of(actor);
    let mut record = TypeRecord {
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
        replaced: Vec::new(),
    };
    normalize_type_changes(&mut record, &[], &types, &columns)?;
    refuse_replaced_uses(&record, None, &columns)?;
    validate_type(&record)?;
    validate_parent_level(&record, &types)?;
    types.insert(record.id, record.clone());
    resolve_for_save(record.id, &types, &columns)?;
    let expected_tip = schema_tip(state).await?;
    let revision = write_types(
        state,
        author.clone(),
        format!("Create content type {}", record.name),
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await?;
    let applied = state
        .db()
        .apply_schema_change(
            &[],
            std::slice::from_ref(&record),
            actor.id,
            &record.level,
            NewEvent {
                kind: "content_type.created",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": record.id, "version": record.version }),
            },
            &revision.to_string(),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            take_back_created_type(state, author, revision, record.id).await;
        } else {
            eprintln!(
                "sharecraft-server: content-type creation {} may or may not be in the database: \
                 {error}",
                record.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    Ok(record)
}

/// Writes one new version after resolving the type and every type derived from it.
///
/// # Errors
/// Returns `TypeChanged` for a stale version, a structure error before Git, or an access, Git,
/// or database failure.
///
/// A change that has replacements, or turns `required` or `unique` on for a column the type
/// already had, converts the type's lists one after another: the job's identifier is returned
/// with the new record. Any other change has no job.
pub async fn change_type(
    state: &AppState,
    actor: &User,
    id: Uuid,
    edit: TypeEdit,
    expected_version: u32,
) -> Result<(TypeRecord, Option<Uuid>), ListError> {
    let mut edit = edit;
    let turn = state.tree_lock().lock().await;
    let (mut columns, mut types) = read_schema(state).await?;
    let before = types.get(&id).cloned().ok_or(AccessError::NotFound)?;
    authorize(state, actor, &before.level).await?;
    if before.version != expected_version {
        return Err(ListError::TypeChanged);
    }
    let before_resolved = resolve(before.id, &types, &columns)?;
    let author = author_of(actor);
    // A list's edits become the type's own form here, under the lock, from the structure the
    // version check just confirmed. The columns they make are written with the type.
    let mut new_columns = Vec::new();
    if let Some(structure) = edit.structure.take() {
        let planned = structure_edit::plan(
            &before_resolved,
            &columns,
            &before.level,
            &author,
            &structure.edits,
        )?;
        for column in &planned.columns {
            columns.insert(column.id, column.clone());
        }
        edit.replaced = Some(planned.replaced);
        if before.parent.is_some() {
            let mut changes = before.changes.clone();
            structure_edit::apply_derived(&mut changes, &before_resolved, planned.ops)?;
            edit.changes = Some(changes);
        } else {
            let (mut fields, mut groups) = (before.fields.clone(), before.groups.clone());
            structure_edit::apply_base(&mut fields, &mut groups, planned.ops);
            edit.fields = Some(fields);
            edit.groups = Some(groups);
        }
        new_columns = planned.columns;
    }
    let had_replacements = edit.replaced.as_ref().is_some_and(|new| !new.is_empty());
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
    normalize_type_changes(&mut record, &before.changes, &types, &columns)?;
    refuse_replaced_uses(&record, Some(&before), &columns)?;
    record.version = record
        .version
        .checked_add(1)
        .ok_or(ListError::TypeChanged)?;
    for requested in edit.replaced.into_iter().flatten() {
        let replacement = checked_replacement(
            &requested,
            &columns,
            &before_resolved,
            &record.replaced,
            record.version,
        )?;
        record.replaced.push(replacement);
    }
    record.changed = Some(stamp(&author));
    validate_type(&record)?;
    validate_parent_level(&record, &types)?;
    types.insert(record.id, record.clone());
    let changed_resolved = resolve_for_save(record.id, &types, &columns)?;
    if flip_unsupported(&before_resolved.root, &changed_resolved.root) {
        return Err(ListError::KindChange);
    }
    let mut flipped = repeating_flips(&before_resolved.root, &changed_resolved.root);
    // A field moves only between the item and a plain repeating group; the group is one the type
    // and the types derived from it have no groups inside of, like a group that is switched.
    let Some(moved) = moved_groups(&before_resolved.root, &changed_resolved.root) else {
        return Err(ListError::KindChange);
    };
    for group in moved {
        if !flipped.contains(&group) {
            flipped.push(group);
        }
    }
    // A group inherited from the parent type is switched in the parent type, not here.
    if !flipped.is_empty()
        && let Some(parent) = record.parent
    {
        let parent_resolved = resolve(parent, &types, &columns)?;
        if flipped
            .iter()
            .any(|group| parent_resolved.group(*group).is_some())
        {
            return Err(ListError::KindChange);
        }
    }
    for descendant in descendants_of(record.id, &types) {
        let resolved = resolve(descendant, &types, &columns)?;
        // A type that derives from this one has the group too: it must have no groups of its own
        // there, or its lists could not be switched.
        if flipped.iter().any(|group| {
            resolved
                .group(*group)
                .is_some_and(|found| !found.groups.is_empty())
        }) {
            return Err(ListError::KindChange);
        }
    }
    let expected_tip = schema_tip(state).await?;
    let revision = write_both(
        state,
        author.clone(),
        format!("Change content type {}", record.name),
        expected_tip,
        (new_columns.clone(), vec![record.clone()]),
        (Vec::new(), Vec::new()),
    )
    .await?;
    // Ordering matters: the job and its waiting list rows are made before the new type version
    // is committed to the database, where structure runs read it. A run that sees the new
    // version therefore always finds its list's turn in a job, and holds its conversions back;
    // no run can start an untagged conversion in a window between the commit and the job. If
    // the commit fails the job is deleted again.
    let job = if had_replacements || rule_turned_on(&before_resolved, &changed_resolved) {
        start_job(state, actor, &record).await
    } else {
        None
    };
    let applied = state
        .db()
        .apply_schema_change(
            &new_columns,
            std::slice::from_ref(&record),
            actor.id,
            &record.level,
            NewEvent {
                kind: "content_type.changed",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": record.id, "version": record.version }),
            },
            &revision.to_string(),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            if let Some(job) = job
                && let Err(delete_error) = state.db().delete_job(job).await
            {
                eprintln!("sharecraft-server: job {job} could not be deleted: {delete_error}");
            }
            let made = new_columns.iter().map(|column| column.id).collect();
            take_back_type(state, author, revision, before, record.version, made).await;
        } else {
            eprintln!(
                "sharecraft-server: content-type change {} may or may not be in the database: \
                 {error}",
                record.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    if job.is_some() {
        claim_first_turns(state).await;
    }
    // The change is committed; each list's structure run is serialised by its own advisory lock
    // and generation counter, so the tree need not wait for them.
    drop(turn);
    if let Err(error) = super::tables::apply_to_lists(state, record.id).await {
        eprintln!(
            "sharecraft-server: content-type change {} committed, but one or more lists remain \
             pending: {error}",
            record.id
        );
    }
    Ok((record, job))
}

/// What a list's save as a new type asks for.
pub(super) struct NewTypeForList {
    /// The new type's name.
    pub name: String,
    /// The version of the list's current type the edits were made against.
    pub expected_version: u32,
    /// The edits.
    pub edits: Vec<ListEdit>,
}

/// Makes a derived type from a list's column edits (parent: the list's current type, level: the
/// list's site) and moves the list to it.
///
/// Git is written in order: the schema (new columns and the type), then the list's `list.json`
/// naming the type. PostgreSQL follows in one transaction with the job, if there is one, so no
/// structure run can see the list on the new type without it. A failure takes back what was
/// written.
///
/// # Errors
/// Returns `TypeChanged` for a stale version or a list that changed type meanwhile,
/// `TypeNameTaken` for a name another type visible at the site has, `NoConversion` or a
/// structure error before Git, or an access, Git or database failure.
pub(super) async fn save_as_new_type(
    state: &AppState,
    actor: &User,
    list: &records::ListRow,
    new: NewTypeForList,
) -> Result<(TypeRecord, Option<Uuid>), ListError> {
    let site = list.site;
    let level = Level::Site(site);
    let list_turn = super::locks::one(list.id).await;
    let turn = state.tree_lock().lock().await;
    let current = state
        .db()
        .list(list.id)
        .await?
        .ok_or(AccessError::NotFound)?;
    if current.content_type != list.content_type {
        return Err(ListError::TypeChanged);
    }
    let (mut columns, mut types) = read_schema(state).await?;
    let before = types
        .get(&list.content_type)
        .cloned()
        .ok_or(AccessError::NotFound)?;
    if before.version != new.expected_version {
        return Err(ListError::TypeChanged);
    }
    let name = validate_node_name(&new.name)
        .map_err(|_| ListError::InvalidRequest)?
        .to_owned();
    let wanted = name.to_lowercase();
    if types.values().any(|other| {
        (other.level == Level::Org || other.level == level) && other.name.to_lowercase() == wanted
    }) {
        return Err(ListError::TypeNameTaken);
    }
    let before_resolved = resolve(before.id, &types, &columns)?;
    let author = author_of(actor);
    let planned = structure_edit::plan(&before_resolved, &columns, &level, &author, &new.edits)?;
    for column in &planned.columns {
        columns.insert(column.id, column.clone());
    }
    let mut record = TypeRecord {
        schema: 1,
        id: Uuid::new_v4(),
        level: level.clone(),
        name,
        description: String::new(),
        parent: Some(before.id),
        version: 1,
        fields: Vec::new(),
        groups: Vec::new(),
        changes: Vec::new(),
        created: stamp(&author),
        changed: None,
        replaced: Vec::new(),
    };
    structure_edit::apply_derived(&mut record.changes, &before_resolved, planned.ops)?;
    normalize_type_changes(&mut record, &[], &types, &columns)?;
    refuse_replaced_uses(&record, None, &columns)?;
    let had_replacements = !planned.replaced.is_empty();
    for requested in &planned.replaced {
        let replacement = checked_replacement(
            requested,
            &columns,
            &before_resolved,
            &record.replaced,
            record.version,
        )?;
        record.replaced.push(replacement);
    }
    validate_type(&record)?;
    validate_parent_level(&record, &types)?;
    types.insert(record.id, record.clone());
    let after_resolved = resolve_for_save(record.id, &types, &columns)?;
    // Every group of the new type but the ones its edits add is inherited from the list's current
    // type: a switch there is made in that type.
    if repeating_changed(&before_resolved.root, &after_resolved.root) {
        return Err(ListError::KindChange);
    }
    // The same for a field moved into or out of an inherited group.
    match moved_groups(&before_resolved.root, &after_resolved.root) {
        Some(moved)
            if moved
                .iter()
                .all(|group| before_resolved.group(*group).is_none()) => {}
        _ => return Err(ListError::KindChange),
    }

    let list_record = state
        .lists_cache()
        .list_record(Arc::clone(state.checkpointer()), list.id)
        .await?;
    let (list_tip, old_record) = (list_record.0, (*list_record.1).clone());
    let mut new_record = old_record.clone();
    new_record.content_type = record.id;

    let made_columns: Vec<Uuid> = planned.columns.iter().map(|column| column.id).collect();
    let expected_tip = schema_tip(state).await?;
    let revision = write_both(
        state,
        author.clone(),
        format!("Create content type {}", record.name),
        expected_tip,
        (planned.columns.clone(), vec![record.clone()]),
        (Vec::new(), Vec::new()),
    )
    .await?;
    let list_revision = match write_list_type(state, &author, list.id, list_tip, new_record).await {
        Ok(list_revision) => list_revision,
        Err(error) => {
            take_back_created_schema(state, author, revision, made_columns, record.id).await;
            return Err(error);
        }
    };
    let job = (had_replacements || rule_turned_on(&before_resolved, &after_resolved)).then(|| {
        records::SwitchJob {
            id: Uuid::new_v4(),
            type_version: i32::try_from(record.version).unwrap_or(i32::MAX),
            started_by: Some(actor.id.0),
        }
    });
    let switch = records::ListSwitch {
        list: list.id,
        content_type: record.id,
        job: job.clone(),
    };
    let applied = state
        .db()
        .apply_schema_change_for_list(
            &planned.columns,
            std::slice::from_ref(&record),
            actor.id,
            &record.level,
            NewEvent {
                kind: "content_type.created",
                actor: Some(actor.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": record.id, "version": record.version, "list": list.id }),
            },
            &revision.to_string(),
            Some(&switch),
        )
        .await;
    if let Err(error) = applied {
        if take_back_after_apply_failure(&error) {
            let restored =
                write_list_type(state, &author, list.id, Some(list_revision), old_record).await;
            match restored {
                Err(restore_error) => {
                    eprintln!(
                        "sharecraft-server: list {} could not be put back on its type: \
                         {restore_error}",
                        list.id
                    );
                    mark_schema_out_of_step(state).await;
                }
                Ok(restored_tip) => {
                    // The row never changed, so it is in step with the restoring commit.
                    if let Err(error) = state
                        .db()
                        .mark_list_synced(list.id, &restored_tip.to_string())
                        .await
                    {
                        eprintln!(
                            "sharecraft-server: list {} tip not recorded: {error}",
                            list.id
                        );
                    }
                    take_back_created_schema(state, author, revision, made_columns, record.id)
                        .await;
                }
            }
        } else {
            eprintln!(
                "sharecraft-server: list {} and its new content type {} may or may not be in the \
                 database: {error}",
                list.id, record.id
            );
            mark_schema_out_of_step(state).await;
        }
        return Err(error.into());
    }
    // The row and the list record agree now, so a restart need not repair the list.
    if let Err(error) = state
        .db()
        .mark_list_synced(list.id, &list_revision.to_string())
        .await
    {
        eprintln!(
            "sharecraft-server: list {} tip not recorded: {error}",
            list.id
        );
    }
    let job = job.map(|job| job.id);
    if job.is_some() {
        claim_first_turns(state).await;
    }
    state.lists_cache().invalidate_views(list.id).await;
    drop(turn);
    drop(list_turn);
    if let Err(error) = super::tables::apply_to_lists(state, record.id).await {
        eprintln!(
            "sharecraft-server: content type {} committed, but one or more lists remain \
             pending: {error}",
            record.id
        );
    }
    Ok((record, job))
}

/// Writes the list record with its content type, on the list's own ref.
async fn write_list_type(
    state: &AppState,
    author: &Author,
    list: Uuid,
    tip: Option<RevisionId>,
    record: revisions::ListRecord,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    let author = author.clone();
    tokio::task::spawn_blocking(move || {
        store.write_list(&revisions::ListChange {
            author: &author,
            message: "list: content type",
            list,
            expected_tip: tip.as_ref(),
            list_record: Some(&record),
            items: &[],
            remove: &[],
        })
    })
    .await
    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

/// Removes the columns and the type a failed save made.
async fn take_back_created_schema(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    columns: Vec<Uuid>,
    type_id: Uuid,
) {
    let result = write_both(
        state,
        author,
        "Undo: Create content type".into(),
        Some(expected_tip),
        (Vec::new(), Vec::new()),
        (columns, vec![type_id]),
    )
    .await;
    match result {
        // The database never held the schema change (it rolled back), so only the tip moves.
        Ok(revision) => {
            if let Err(error) = state
                .db()
                .set_schema_synced_tip_after_schema_change(&revision.to_string())
                .await
            {
                eprintln!(
                    "sharecraft-server: could not record the schema tip after a take-back: {error}"
                );
                mark_schema_out_of_step(state).await;
            }
        }
        Err(error) => {
            eprintln!("sharecraft-server: could not take back a content-type creation: {error}");
            mark_schema_out_of_step(state).await;
        }
    }
}

/// Makes the job that converts the lists of a changed type one after another, and gives the
/// first list its turn. A failure here leaves the lists to convert at once, as if there were no
/// job, and is logged.
async fn start_job(state: &AppState, actor: &User, record: &TypeRecord) -> Option<Uuid> {
    let db = state.db();
    let lists = match db.job_lists_for_type(record.id).await {
        Ok(lists) if !lists.is_empty() => lists,
        Ok(_) => return None,
        Err(error) => {
            eprintln!(
                "sharecraft-server: the lists of type {} could not be read for a job: {error}",
                record.id
            );
            return None;
        }
    };
    let version = i32::try_from(record.version).unwrap_or(i32::MAX);
    let job = match db
        .create_job(record.id, version, Some(actor.id.0), &lists)
        .await
    {
        Ok(job) => job,
        Err(error) => {
            eprintln!(
                "sharecraft-server: the job for type {} could not be made: {error}",
                record.id
            );
            return None;
        }
    };
    Some(job)
}

/// Gives each job with nothing running its first list. A job whose type version is not yet
/// committed is not claimed (see the query), so this is safe to run at any time.
async fn claim_first_turns(state: &AppState) {
    loop {
        match state.db().claim_next_job_list().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                eprintln!("sharecraft-server: a job list could not be claimed: {error}");
                break;
            }
        }
    }
}

/// Whether the change turns `required` or `unique` on for a field the type already had, which
/// asks the items it already holds to be checked.
pub(super) fn rule_turned_on(before: &ResolvedType, after: &ResolvedType) -> bool {
    fn walk(group: &super::ResolvedGroup, before: &ResolvedType) -> bool {
        group.fields.iter().any(|field| {
            before.field(field.column.id).is_some_and(|(old, _)| {
                (field.uses.required && !old.uses.required)
                    || (field.uses.unique && !old.uses.unique)
            })
        }) || group.groups.iter().any(|child| walk(child, before))
    }
    walk(&after.root, before) || repeating_changed(&before.root, &after.root)
}

/// The authoritative columns and content types read once, for resolving several types.
pub struct SchemaSnapshot {
    columns: HashMap<Uuid, ColumnRecord>,
    types: HashMap<Uuid, TypeRecord>,
    broken_columns: HashSet<Uuid>,
    broken_types: HashSet<Uuid>,
}

impl SchemaSnapshot {
    /// Reads the schema ref once.
    ///
    /// # Errors
    /// Returns the Git read failure.
    pub async fn read(state: &AppState) -> Result<Self, ListError> {
        Self::read_from(state.db(), Arc::clone(state.checkpointer())).await
    }

    /// One column definition, if the schema has it.
    #[must_use]
    pub fn column(&self, id: Uuid) -> Option<&ColumnRecord> {
        self.columns.get(&id)
    }

    pub(super) fn columns(&self) -> &HashMap<Uuid, ColumnRecord> {
        &self.columns
    }

    pub(super) async fn read_from(
        db: &records::Db,
        store: Arc<dyn crate::Checkpointer>,
    ) -> Result<Self, ListError> {
        let (columns, types, broken_columns, broken_types) =
            read_schema_for_serving(db, store).await?;
        Ok(Self {
            columns,
            types,
            broken_columns,
            broken_types,
        })
    }

    /// Resolves one content type from this snapshot.
    ///
    /// # Errors
    /// Returns the structure failure.
    pub fn resolve(&self, type_id: Uuid) -> Result<ResolvedType, ListError> {
        resolve_for_serving(
            type_id,
            &self.types,
            &self.columns,
            &self.broken_types,
            &self.broken_columns,
        )
        .map_err(serving_structure_error)
    }

    /// Whether a type that derives from `type_id` has groups of its own inside any of `groups`:
    /// such a group cannot be switched between single and repeating.
    ///
    /// # Errors
    /// Returns the structure failure of a descendant.
    pub(super) fn descendant_has_groups_in(
        &self,
        type_id: Uuid,
        groups: &[Uuid],
    ) -> Result<bool, ListError> {
        for descendant in descendants_of(type_id, &self.types) {
            let resolved = self.resolve(descendant)?;
            if groups.iter().any(|group| {
                resolved
                    .group(*group)
                    .is_some_and(|found| !found.groups.is_empty())
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Resolves one current content type from the authoritative schema ref.
///
/// # Errors
/// Returns a structure or Git failure.
pub async fn resolved(state: &AppState, type_id: Uuid) -> Result<ResolvedType, ListError> {
    state
        .lists_cache()
        .resolved(state.db(), Arc::clone(state.checkpointer()), type_id)
        .await
        .map(|resolved| (*resolved).clone())
}

/// Loads one list row and applies the serving-time broken-definition check shared by list routes.
///
/// # Errors
/// Returns `NotFound` for an unknown list, or the same schema errors as [`resolved`].
pub async fn guard_list(
    state: &AppState,
    list: Uuid,
) -> Result<(records::ListRow, ResolvedType), ListError> {
    guard_list_with_schema(state, list, None).await
}

/// Applies [`guard_list`] using an already-read schema snapshot when a caller is serving several
/// lists together.
///
/// # Errors
/// Returns `NotFound` for an unknown list, or the same schema errors as [`resolved`].
pub async fn guard_list_with_schema(
    state: &AppState,
    list: Uuid,
    schema: Option<&SchemaSnapshot>,
) -> Result<(records::ListRow, ResolvedType), ListError> {
    let row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    // Until a replacing column's copy has switched, the list is served with the old column.
    let resolved = match schema {
        Some(schema) => {
            let resolved = schema.resolve(row.content_type)?;
            if resolved.replaced.is_empty() && resolved.root.groups.is_empty() {
                resolved
            } else {
                let active = state.db().active_migrations(list).await?;
                let map = state.lists_cache().map(state.db(), list).await?;
                super::tables::serving_type(&resolved, &map, &active, schema.columns())
            }
        }
        None => state
            .lists_cache()
            .serving(
                state.db(),
                Arc::clone(state.checkpointer()),
                list,
                row.content_type,
            )
            .await
            .map(|serving| (*serving).clone())?,
    };
    Ok((row, resolved))
}

fn serving_structure_error(error: StructureError) -> ListError {
    match error {
        StructureError::BrokenDefinition(_) => ListError::TypeBroken,
        error => ListError::Structure(error),
    }
}

/// Reads one current content-type record from the authoritative schema ref.
///
/// # Errors
/// Returns `NotFound` when Git has no such type, or the Git read failure.
pub async fn type_record(state: &AppState, type_id: Uuid) -> Result<TypeRecord, ListError> {
    let (_, types) = read_schema(state).await?;
    types
        .get(&type_id)
        .cloned()
        .ok_or(AccessError::NotFound.into())
}

/// Checks that `actor` may edit the type: an administrator for an organisation type, `manage_site`
/// for a site type.
///
/// # Errors
/// Returns `NotFound` for an unknown type, `Forbidden` without the right, or a Git failure.
pub async fn authorize_type_edit(
    state: &AppState,
    actor: &User,
    type_id: Uuid,
) -> Result<TypeRecord, ListError> {
    let record = type_record(state, type_id).await?;
    authorize(state, actor, &record.level).await?;
    Ok(record)
}

pub(super) fn stamp(author: &Author) -> Stamp {
    Stamp {
        at: now_text(),
        by: author.clone(),
    }
}

pub(crate) async fn authorize(
    state: &AppState,
    actor: &User,
    level: &Level,
) -> Result<(), ListError> {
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

pub(super) fn validate_column(record: &ColumnRecord) -> Result<(), ListError> {
    record
        .validate()
        .map_err(|reason| invalid_schema_error(record.id, reason))?;
    if validate_node_name(&record.name) != Ok(record.name.as_str()) {
        return invalid_schema(record.id, format!("invalid column name {:?}", record.name));
    }
    match &record.kind {
        ColumnKind::Choice { choices, .. } => {
            let mut seen = HashSet::new();
            if choices.iter().any(|choice| {
                let value = choice.value.trim();
                value.is_empty() || value.contains('|') || !seen.insert(value)
            }) {
                return invalid_schema(
                    record.id,
                    format!("invalid choices for column {}", record.id),
                );
            }
        }
        ColumnKind::Number { decimals, min, max } => {
            if decimals.is_some_and(|decimals| decimals > 10) {
                return invalid_schema(
                    record.id,
                    format!("invalid decimals for column {}", record.id),
                );
            }
            if min.as_ref().zip(max.as_ref()).is_some_and(|(min, max)| {
                DecimalParts::parse(min.as_str())
                    .zip(DecimalParts::parse(max.as_str()))
                    .is_some_and(|(min, max)| min.compare(&max).is_gt())
            }) {
                return invalid_schema(
                    record.id,
                    format!("minimum exceeds maximum for column {}", record.id),
                );
            }
        }
        _ => {}
    }
    Ok(())
}

/// The columns a record's own fields and added fields and groups use.
fn own_columns(record: &TypeRecord) -> HashSet<Uuid> {
    let mut found = HashSet::new();
    found.extend(record.fields.iter().map(|field| field.column));
    for group in &record.groups {
        group_columns(group, &mut found);
    }
    for change in &record.changes {
        match change {
            TypeChange::AddField { field, .. } => {
                found.insert(field.column);
            }
            TypeChange::AddGroup { group, .. } => group_columns(group, &mut found),
            TypeChange::Remove { .. } | TypeChange::ChangeUse { .. } => {}
        }
    }
    found
}

/// Refuses a record that newly uses a column a kind change replaced. A use the type held before
/// stays: it is replaced when the type is converted, and still resolves meanwhile.
fn refuse_replaced_uses(
    record: &TypeRecord,
    before: Option<&TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<(), ListError> {
    let held = before.map(own_columns).unwrap_or_default();
    let mut newly: Vec<Uuid> = own_columns(record)
        .into_iter()
        .filter(|id| !held.contains(id))
        .collect();
    newly.sort_unstable();
    for id in newly {
        if columns
            .get(&id)
            .is_some_and(|column| column.replaced_by.is_some())
        {
            return invalid_schema(id, "the column was replaced by another".into());
        }
    }
    Ok(())
}

fn validate_type(record: &TypeRecord) -> Result<(), ListError> {
    for group in &record.groups {
        validate_group_names(group)?;
    }
    for change in &record.changes {
        if let TypeChange::AddGroup { group, .. } = change {
            validate_group_names(group)?;
        }
    }
    record
        .validate()
        .map_err(|reason| invalid_schema_error(record.id, reason))?;
    Ok(())
}

/// Normalises a type record about to be saved. `previous` holds the changes the stored record
/// already had (empty when creating).
fn normalize_type_changes(
    record: &mut TypeRecord,
    previous: &[TypeChange],
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<(), ListError> {
    let Some(parent) = record.parent else {
        return Ok(());
    };
    let inherited = resolve(parent, types, columns)?;
    let mut uses = HashMap::new();
    collect_field_uses(&inherited.root, None, &mut uses);
    drop_stale_change_uses(&mut record.changes, previous, &uses);
    collapse_remove_then_add(&mut record.changes, &uses);
    Ok(())
}

/// Drops a `ChangeUse` the stored record already held, unchanged, whose column the parent no
/// longer has and the record does not add itself. A new or altered one is left for
/// [`resolve_for_save`] to refuse.
fn drop_stale_change_uses(
    changes: &mut Vec<TypeChange>,
    previous: &[TypeChange],
    inherited: &HashMap<Uuid, InheritedUse>,
) {
    let mut added = HashSet::new();
    for change in changes.iter() {
        match change {
            TypeChange::AddField { field, .. } => {
                added.insert(field.column);
            }
            TypeChange::AddGroup { group, .. } => group_columns(group, &mut added),
            TypeChange::Remove { .. } | TypeChange::ChangeUse { .. } => {}
        }
    }
    changes.retain(|change| match change {
        TypeChange::ChangeUse { column, .. } => {
            inherited.contains_key(column) || added.contains(column) || !previous.contains(change)
        }
        _ => true,
    });
}

fn group_columns(group: &GroupDef, columns: &mut HashSet<Uuid>) {
    columns.extend(group.fields.iter().map(|field| field.column));
    for child in &group.groups {
        group_columns(child, columns);
    }
}

/// An inherited field's use and the group directly containing it (`None` for the item itself,
/// matching how an `AddField` names the item).
type InheritedUse = (FieldUse, Option<Uuid>);

fn collect_field_uses(
    group: &super::ResolvedGroup,
    container: Option<Uuid>,
    uses: &mut HashMap<Uuid, InheritedUse>,
) {
    uses.extend(
        group
            .fields
            .iter()
            .map(|field| (field.column.id, (field.uses.clone(), container))),
    );
    for child in &group.groups {
        collect_field_uses(child, Some(child.id), uses);
    }
}

/// Turns a `Remove` of an inherited field followed by an `AddField` of it into the same container
/// into one `ChangeUse`, or nothing when the use is unchanged. An `AddField` under a different
/// group is a move and is kept as written.
fn collapse_remove_then_add(
    changes: &mut Vec<TypeChange>,
    inherited: &HashMap<Uuid, InheritedUse>,
) {
    let mut removed = HashMap::new();
    let mut normalized = Vec::with_capacity(changes.len());
    for change in std::mem::take(changes) {
        match change {
            TypeChange::Remove { id } if inherited.contains_key(&id) => {
                removed.insert(id, normalized.len());
                normalized.push(Some(TypeChange::Remove { id }));
            }
            TypeChange::AddField { under, field } => {
                let same_container = inherited
                    .get(&field.column)
                    .is_some_and(|(_, container)| *container == under);
                if same_container
                    && let Some(index) = removed.remove(&field.column)
                    && let Some(removed_change) = normalized.get_mut(index)
                {
                    *removed_change = None;
                    if inherited.get(&field.column).map(|(uses, _)| uses) != Some(&field) {
                        normalized.push(Some(TypeChange::ChangeUse {
                            column: field.column,
                            field,
                        }));
                    }
                } else {
                    normalized.push(Some(TypeChange::AddField { under, field }));
                }
            }
            other => normalized.push(Some(other)),
        }
    }
    changes.extend(normalized.into_iter().flatten());
}

fn validate_group_names(group: &GroupDef) -> Result<(), ListError> {
    if validate_node_name(&group.name) != Ok(group.name.as_str()) {
        return invalid_schema(group.id, format!("invalid group name {:?}", group.name));
    }
    for child in &group.groups {
        validate_group_names(child)?;
    }
    Ok(())
}

/// Makes the stored replacement for a requested one, with the rule the two columns' kinds give.
///
/// `earlier` holds this type's own replacements so far (the edit's earlier ones included). The old
/// column must be in the type before the edit, or be the new column of an earlier replacement of
/// this edit; neither column may already take part as the same side of another replacement.
fn checked_replacement(
    requested: &NewReplacement,
    columns: &HashMap<Uuid, ColumnRecord>,
    before: &ResolvedType,
    earlier: &[Replacement],
    version: u32,
) -> Result<Replacement, ListError> {
    let (Some(old), Some(new)) = (columns.get(&requested.old), columns.get(&requested.new)) else {
        return invalid_schema(requested.old, "a replaced column is unknown".into());
    };
    if requested.old == requested.new {
        return invalid_schema(requested.old, "a column cannot replace itself".into());
    }
    let chain = || before.replaced.iter().chain(earlier);
    if chain().any(|replacement| replacement.old == requested.old) {
        return invalid_schema(requested.old, "the column is already replaced".into());
    }
    if chain().any(|replacement| replacement.new == requested.new) {
        return invalid_schema(requested.new, "the column already replaces another".into());
    }
    let in_type = table_core::field_in(&before.root, requested.old).is_some()
        || earlier
            .iter()
            .any(|replacement| replacement.new == requested.old);
    if !in_type {
        return invalid_schema(
            requested.old,
            "the column is not in the content type".into(),
        );
    }
    let rule = table_core::convert::rule_for(&old.kind, &new.kind, &requested.renames)
        .map_err(|_| ListError::NoConversion)?;
    Ok(Replacement {
        old: requested.old,
        new: requested.new,
        rule,
        version,
    })
}

fn invalid_schema<T>(field: Uuid, reason: String) -> Result<T, ListError> {
    Err(invalid_schema_error(field, reason))
}

fn invalid_schema_error(field: Uuid, reason: String) -> ListError {
    ListError::InvalidStructure { field, reason }
}

fn validate_parent_level(
    record: &TypeRecord,
    types: &HashMap<Uuid, TypeRecord>,
) -> Result<(), ListError> {
    let Some(parent_id) = record.parent else {
        return Ok(());
    };
    let Some(parent) = types.get(&parent_id) else {
        return Ok(());
    };
    let allowed = match (&record.level, &parent.level) {
        (Level::Org, Level::Org) | (Level::Site(_), Level::Org) => true,
        (Level::Site(site), Level::Site(parent_site)) => site == parent_site,
        (Level::Org, Level::Site(_)) => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(CheckpointError::InvalidSchemaChange(
            "a content type's parent is unavailable at its level".into(),
        )
        .into())
    }
}

/// The groups whose repeating flag differs between the two structures.
fn repeating_flips(before: &super::ResolvedGroup, after: &super::ResolvedGroup) -> Vec<Uuid> {
    let mut before_groups = HashMap::new();
    let mut after_groups = HashMap::new();
    collect_repeating(&before.groups, &mut before_groups);
    collect_repeating(&after.groups, &mut after_groups);
    before_groups
        .iter()
        .filter(|(id, repeating)| {
            after_groups
                .get(id)
                .is_some_and(|after_repeating| after_repeating != *repeating)
        })
        .map(|(id, _)| *id)
        .collect()
}

/// Where a field is stored: the group that holds it and the nearest repeating group around it
/// (the group itself when it repeats), `None` for the item table.
type FieldPlace = (Uuid, Option<Uuid>);

fn collect_places(
    group: &super::ResolvedGroup,
    place: Option<Uuid>,
    found: &mut HashMap<Uuid, FieldPlace>,
) {
    found.extend(
        group
            .fields
            .iter()
            .map(|field| (field.column.id, (group.id, place))),
    );
    for child in &group.groups {
        collect_places(
            child,
            if child.repeating {
                Some(child.id)
            } else {
                place
            },
            found,
        );
    }
}

/// The repeating groups whose fields the change moves between the item level and the group (their
/// tables are written), or `None` when it moves a field somewhere that is not built: only
/// between the item itself and a repeating group directly under it that has no groups of its own
/// (before the change, when it had one) can a field move. A move within the item table (into or
/// out of a single group) changes no physical place and is not counted.
fn moved_groups(before: &super::ResolvedGroup, after: &super::ResolvedGroup) -> Option<Vec<Uuid>> {
    let (mut was, mut now) = (HashMap::new(), HashMap::new());
    collect_places(before, None, &mut was);
    collect_places(after, None, &mut now);
    let plain = |root: &super::ResolvedGroup, group: Uuid| {
        root.groups
            .iter()
            .find(|top| top.id == group)
            .map(|top| top.repeating && top.groups.is_empty())
    };
    let mut touched = Vec::new();
    for (column, (was_in, was_place)) in &was {
        let Some((now_in, now_place)) = now.get(column) else {
            continue;
        };
        // Where a field stays in its group, the place changes only when the group is switched
        // between single and repeating: that is the switch, not a move.
        if was_place == now_place || was_in == now_in {
            continue;
        }
        // One side is the item itself, the other a repeating group directly under it that holds
        // the field itself.
        // (A derived type's root is not its parent's: each side is its own tree's item.)
        let (group, item_side, group_side, into) = match (was_place, now_place) {
            (None, Some(group)) => (*group, *was_in == before.id, *now_in, true),
            (Some(group), None) => (*group, *now_in == after.id, *was_in, false),
            _ => return None,
        };
        // A group the change adds holds nothing to move out of, and takes values in.
        let before_ok = plain(before, group).unwrap_or(into);
        if !item_side || group_side != group || plain(after, group) != Some(true) || !before_ok {
            return None;
        }
        if !touched.contains(&group) {
            touched.push(group);
        }
    }
    Some(touched)
}

/// Whether a group is made repeating or single.
pub(super) fn repeating_changed(
    before: &super::ResolvedGroup,
    after: &super::ResolvedGroup,
) -> bool {
    !repeating_flips(before, after).is_empty()
}

/// Whether a group is switched that cannot be: only a group directly under the item, with no
/// groups of its own (before or after), is moved between its table and the item table.
fn flip_unsupported(before: &super::ResolvedGroup, after: &super::ResolvedGroup) -> bool {
    repeating_flips(before, after).into_iter().any(|id| {
        let plain = |root: &super::ResolvedGroup| {
            root.groups
                .iter()
                .find(|group| group.id == id)
                .is_some_and(|group| group.groups.is_empty())
        };
        !(plain(before) && plain(after))
    })
}

fn collect_repeating(groups: &[super::ResolvedGroup], found: &mut HashMap<Uuid, bool>) {
    for group in groups {
        found.insert(group.id, group.repeating);
        collect_repeating(&group.groups, found);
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

async fn read_schema_for_serving(
    db: &records::Db,
    store: Arc<dyn crate::Checkpointer>,
) -> Result<
    (
        HashMap<Uuid, ColumnRecord>,
        HashMap<Uuid, TypeRecord>,
        HashSet<Uuid>,
        HashSet<Uuid>,
    ),
    ListError,
> {
    let snapshot = tokio::task::spawn_blocking(move || store.read_schema_for_reconcile())
        .await
        .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))??;
    let (broken_columns, broken_types) = db.schema_reconcile_failures().await?;
    let mut broken_columns = broken_columns.into_iter().collect::<HashSet<_>>();
    let mut broken_types = broken_types.into_iter().collect::<HashSet<_>>();
    for failure in snapshot.failures {
        let Some(id) = failure.id else {
            continue;
        };
        match failure.kind {
            SchemaDefinitionKind::Column => {
                broken_columns.insert(id);
            }
            SchemaDefinitionKind::Type => {
                broken_types.insert(id);
            }
        }
    }
    Ok((
        snapshot
            .columns
            .into_iter()
            .map(|record| (record.id, record))
            .collect(),
        snapshot
            .types
            .into_iter()
            .map(|record| (record.id, record))
            .collect(),
        broken_columns,
        broken_types,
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
    removed_columns: Vec<Uuid>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_schema(&SchemaChange {
            author: &author,
            message: &message,
            expected_tip: expected_tip.as_ref(),
            columns: &columns,
            types: &[],
            removed_columns: &removed_columns,
            removed_types: &[],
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
    removed_types: Vec<Uuid>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_schema(&SchemaChange {
            author: &author,
            message: &message,
            expected_tip: expected_tip.as_ref(),
            columns: &[],
            types: &types,
            removed_columns: &[],
            removed_types: &removed_types,
        })
    })
    .await
    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

/// Writes columns and types (the first pair) and removes columns and types (the second pair) in
/// one schema commit.
async fn write_both(
    state: &AppState,
    author: Author,
    message: String,
    expected_tip: Option<RevisionId>,
    written: (Vec<ColumnRecord>, Vec<TypeRecord>),
    removed: (Vec<Uuid>, Vec<Uuid>),
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_schema(&SchemaChange {
            author: &author,
            message: &message,
            expected_tip: expected_tip.as_ref(),
            columns: &written.0,
            types: &written.1,
            removed_columns: &removed.0,
            removed_types: &removed.1,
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
        Vec::new(),
    )
    .await;
    if let Err(error) = result {
        eprintln!("sharecraft-server: could not take back a column change: {error}");
        mark_schema_out_of_step(state).await;
    }
}

async fn take_back_created_column(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    id: Uuid,
) {
    let result = write_columns(
        state,
        author,
        "Undo: Create column".into(),
        Some(expected_tip),
        Vec::new(),
        vec![id],
    )
    .await;
    if let Err(error) = result {
        eprintln!("sharecraft-server: could not take back a column creation: {error}");
        mark_schema_out_of_step(state).await;
    }
}

async fn take_back_type(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    mut before: TypeRecord,
    written_version: u32,
    made_columns: Vec<Uuid>,
) {
    let Some(undo_version) = written_version.checked_add(1) else {
        eprintln!("sharecraft-server: could not take back a content-type version overflow");
        mark_schema_out_of_step(state).await;
        return;
    };
    before.version = undo_version;
    before.changed = Some(stamp(&author));
    let result = write_both(
        state,
        author,
        format!("Undo: Change content type {}", before.name),
        Some(expected_tip),
        (Vec::new(), vec![before.clone()]),
        (made_columns, Vec::new()),
    )
    .await;
    match result {
        Ok(revision) => mirror_restored_type(state, &before, &revision).await,
        Err(error) => {
            eprintln!("sharecraft-server: could not take back a content-type change: {error}");
            mark_schema_out_of_step(state).await;
        }
    }
}

async fn take_back_created_type(
    state: &AppState,
    author: Author,
    expected_tip: RevisionId,
    id: Uuid,
) {
    let result = write_types(
        state,
        author,
        "Undo: Create content type".into(),
        Some(expected_tip),
        Vec::new(),
        vec![id],
    )
    .await;
    if let Err(error) = result {
        eprintln!("sharecraft-server: could not take back a content-type creation: {error}");
        mark_schema_out_of_step(state).await;
    }
}

fn take_back_after_apply_failure(error: &AccessError) -> bool {
    !matches!(error, AccessError::CommitOutcomeUnknown(_))
}

async fn mirror_restored_type(state: &AppState, record: &TypeRecord, revision: &RevisionId) {
    let tip = revision.to_string();
    let result = async {
        state.db().upsert_type(record).await?;
        state
            .db()
            .set_schema_synced_tip_after_schema_change(&tip)
            .await
    }
    .await;
    if let Err(error) = result {
        eprintln!(
            "sharecraft-server: could not mirror taken-back content type {}: {error}",
            record.id
        );
        mark_schema_out_of_step(state).await;
    }
}

async fn mark_schema_out_of_step(state: &AppState) {
    if let Err(error) = state.db().mark_schema_out_of_step().await {
        eprintln!("sharecraft-server: could not mark the schema out of step: {error}");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::HashMap;

    use records::{AccessError, DbError};
    use revisions::{FieldUse, TypeChange};
    use uuid::Uuid;

    use super::{collapse_remove_then_add, take_back_after_apply_failure};

    fn field(column: Uuid, hidden: bool) -> FieldUse {
        FieldUse {
            column,
            required: false,
            hidden,
            default: None,
            read_only: false,
            indexed: false,
            unique: false,
        }
    }

    #[test]
    fn commit_outcome_unknown_does_not_take_back_git() {
        let error = AccessError::CommitOutcomeUnknown(DbError::new("commit outcome unknown"));

        assert!(!take_back_after_apply_failure(&error));
    }

    #[test]
    fn collapse_turns_remove_then_add_in_place_into_one_change() {
        let column = Uuid::new_v4();
        let inherited_use = field(column, false);
        let inherited = HashMap::from([(column, (inherited_use.clone(), None))]);
        let changed_use = field(column, true);
        let mut changed = vec![
            TypeChange::Remove { id: column },
            TypeChange::AddField {
                under: None,
                field: changed_use.clone(),
            },
        ];

        collapse_remove_then_add(&mut changed, &inherited);

        assert_eq!(
            changed,
            vec![TypeChange::ChangeUse {
                column,
                field: changed_use
            }]
        );

        let mut unchanged = vec![
            TypeChange::Remove { id: column },
            TypeChange::AddField {
                under: None,
                field: inherited_use,
            },
        ];

        collapse_remove_then_add(&mut unchanged, &inherited);

        assert!(unchanged.is_empty());
    }

    #[test]
    fn only_unchanged_stored_change_uses_of_absent_columns_are_dropped() {
        let kept = Uuid::new_v4();
        let dropped = Uuid::new_v4();
        let added = Uuid::new_v4();
        let inherited = HashMap::from([(kept, (field(kept, false), None))]);
        let stale = TypeChange::ChangeUse {
            column: dropped,
            field: field(dropped, true),
        };
        let on_kept = TypeChange::ChangeUse {
            column: kept,
            field: field(kept, true),
        };
        let own = vec![
            TypeChange::AddField {
                under: None,
                field: field(added, false),
            },
            TypeChange::ChangeUse {
                column: added,
                field: field(added, true),
            },
        ];
        let previous = [vec![stale.clone(), on_kept.clone()], own.clone()].concat();
        let mut changes = previous.clone();

        super::drop_stale_change_uses(&mut changes, &previous, &inherited);

        assert_eq!(changes, [vec![on_kept], own].concat());

        let altered = TypeChange::ChangeUse {
            column: dropped,
            field: field(dropped, false),
        };
        let mut changes = vec![altered.clone()];

        super::drop_stale_change_uses(&mut changes, &previous, &inherited);

        assert_eq!(changes, vec![altered]);
    }

    #[test]
    fn collapse_keeps_a_move_to_another_group() {
        let column = Uuid::new_v4();
        let from = Uuid::new_v4();
        let to = Uuid::new_v4();
        let inherited = HashMap::from([(column, (field(column, false), Some(from)))]);
        let moved = vec![
            TypeChange::Remove { id: column },
            TypeChange::AddField {
                under: Some(to),
                field: field(column, false),
            },
        ];
        let mut changes = moved.clone();

        collapse_remove_then_add(&mut changes, &inherited);

        assert_eq!(changes, moved);

        let to_item = vec![
            TypeChange::Remove { id: column },
            TypeChange::AddField {
                under: None,
                field: field(column, true),
            },
        ];
        let mut changes = to_item.clone();

        collapse_remove_then_add(&mut changes, &inherited);

        assert_eq!(changes, to_item);
    }
}
