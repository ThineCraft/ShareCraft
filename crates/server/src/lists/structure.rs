//! Resolution and validation of content-type inheritance.

use std::collections::{HashMap, HashSet};

use revisions::{ColumnRecord, FieldUse, GroupDef, Level, Replacement, TypeChange, TypeRecord};
use table_core::convert::ConvertRule;
pub use table_core::{ResolvedField, ResolvedGroup, ResolvedType};
use table_core::{field_in, group_in};
use uuid::Uuid;

const MAX_FIELDS: usize = 200;
const MAX_GROUP_DEPTH: usize = 5;

/// A content type could not be resolved into a valid tree.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StructureError {
    /// A definition used by the requested type failed schema reconciliation.
    #[error("broken schema definition {0}")]
    BrokenDefinition(Uuid),
    /// A requested type or one of its ancestors is absent.
    #[error("unknown content type {0}")]
    UnknownType(Uuid),
    /// A field's column definition is absent.
    #[error("unknown column {0}")]
    UnknownColumn(Uuid),
    /// A change names a containing group that does not exist.
    #[error("unknown group {0}")]
    UnknownGroup(Uuid),
    /// The inheritance chain contains a cycle.
    #[error("content-type inheritance contains a cycle")]
    Cycle,
    /// A column is used more than once in the resolved tree.
    #[error("column {0} is used more than once")]
    DuplicateColumn(Uuid),
    /// A group identifier is used more than once in the resolved tree.
    #[error("group {0} is used more than once")]
    DuplicateGroup(Uuid),
    /// Groups are nested more than five levels deep.
    #[error("groups are nested more than five levels deep")]
    TooDeep,
    /// The resolved tree contains more than 200 fields.
    #[error("a content type contains more than 200 fields")]
    TooManyFields,
    /// A type uses a column that is unavailable at its level.
    #[error("column {0} is unavailable at the content type's level")]
    WrongLevel(Uuid),
    /// A replacement's new column is not in the content type.
    #[error("replacement column {0} is not in the content type")]
    ReplacementNotInType(Uuid),
    /// A replacement's old column is still in the content type.
    #[error("replaced column {0} is still in the content type")]
    ReplacedStillInType(Uuid),
    /// A replacement's rule is an empty chain.
    #[error("the replacement of column {0} has no conversion rule")]
    EmptyReplacement(Uuid),
}

/// Resolves one content type while isolating definitions that failed schema reconciliation.
///
/// Broken definitions outside the requested type's effective inheritance tree do not affect the
/// result. A broken requested type, ancestor, or effective column returns
/// [`StructureError::BrokenDefinition`].
pub fn resolve_for_serving(
    type_id: Uuid,
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
    broken_types: &HashSet<Uuid>,
    broken_columns: &HashSet<Uuid>,
) -> Result<ResolvedType, StructureError> {
    let resolved = match resolve(type_id, types, columns) {
        Err(StructureError::UnknownType(id)) if broken_types.contains(&id) => {
            return Err(StructureError::BrokenDefinition(id));
        }
        Err(StructureError::UnknownColumn(id)) if broken_columns.contains(&id) => {
            return Err(StructureError::BrokenDefinition(id));
        }
        result => result?,
    };
    if let Some((id, _)) = resolved
        .chain
        .iter()
        .find(|(id, _)| broken_types.contains(id))
    {
        return Err(StructureError::BrokenDefinition(*id));
    }
    if let Some(id) = broken_field(&resolved.root, broken_columns) {
        return Err(StructureError::BrokenDefinition(id));
    }
    Ok(resolved)
}

fn broken_field(group: &ResolvedGroup, broken_columns: &HashSet<Uuid>) -> Option<Uuid> {
    group
        .fields
        .iter()
        .map(|field| field.column.id)
        .find(|id| broken_columns.contains(id))
        .or_else(|| {
            group
                .groups
                .iter()
                .find_map(|group| broken_field(group, broken_columns))
        })
}

/// Resolves one content type, applying ancestor and derived changes in order.
///
/// An add change names the item only with `under: None`. `under: Some(id)` names a nested group;
/// when that group is absent or `id` is any type in the inheritance chain, the change is skipped.
///
/// # Errors
/// Returns [`StructureError`] when a referenced definition is absent, inheritance cycles, or the
/// resolved tree violates its level, uniqueness, field-count, or nesting-depth constraints.
pub fn resolve(
    type_id: Uuid,
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<ResolvedType, StructureError> {
    resolve_with(type_id, types, columns, false)
}

/// Resolves one content type that is about to be saved, as [`resolve`] does, but refuses a
/// `ChangeUse` in the saved type's own changes that names a field the type does not have at that
/// point.
///
/// Ancestors' changes stay tolerant: a change naming something its parent no longer has is
/// skipped, so a parent may drop a field a descendant customises.
///
/// # Errors
/// Returns [`StructureError::UnknownColumn`] for such a change, or any error of [`resolve`].
pub fn resolve_for_save(
    type_id: Uuid,
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<ResolvedType, StructureError> {
    resolve_with(type_id, types, columns, true)
}

fn resolve_with(
    type_id: Uuid,
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
    saving: bool,
) -> Result<ResolvedType, StructureError> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(type_id);
    while let Some(id) = next {
        if !seen.insert(id) {
            return Err(StructureError::Cycle);
        }
        let record = types.get(&id).ok_or(StructureError::UnknownType(id))?;
        records.push(record);
        next = record.parent;
    }

    let base = records.last().ok_or(StructureError::UnknownType(type_id))?;
    let type_ids: HashSet<_> = records.iter().map(|record| record.id).collect();
    let mut root = ResolvedGroup {
        id: base.id,
        name: base.name.clone(),
        repeating: false,
        fields: base
            .fields
            .iter()
            .map(|field| resolved_field(field, columns))
            .collect::<Result<_, _>>()?,
        groups: base
            .groups
            .iter()
            .map(|group| resolved_group(group, columns))
            .collect::<Result<_, _>>()?,
    };
    for record in records.iter().rev().skip(1) {
        let (inherited_columns, inherited_groups) = structure_ids(&root);
        let strict = saving && record.id == type_id;
        // Where each replaced field stood, so its replacement can take the place.
        let anchors: Vec<(Uuid, Uuid, usize)> = record
            .replaced
            .iter()
            .filter_map(|replacement| {
                let (group, index) = place_of(&root, replacement.old)?;
                Some((replacement.new, group, index))
            })
            .collect();
        for change in &record.changes {
            apply(
                change,
                &mut root,
                columns,
                &inherited_columns,
                &inherited_groups,
                &type_ids,
                strict,
            )?;
        }
        for (new, group, index) in anchors {
            move_to_place(&mut root, new, group, index);
        }
        root.id = record.id;
        root.name.clone_from(&record.name);
    }

    let requested = records
        .first()
        .ok_or(StructureError::UnknownType(type_id))?;
    validate(&root, &requested.level)?;
    let replaced: Vec<Replacement> = records
        .iter()
        .rev()
        .flat_map(|record| record.replaced.iter().cloned())
        .collect();
    if saving {
        validate_replacements(&replaced, requested.replaced.len(), &root)?;
    }
    Ok(ResolvedType {
        id: requested.id,
        version: requested.version,
        chain: records
            .iter()
            .map(|record| (record.id, record.version))
            .collect(),
        replaced,
        root,
    })
}

/// The group that holds the column's field, and the field's position in it.
fn place_of(root: &ResolvedGroup, column: Uuid) -> Option<(Uuid, usize)> {
    let (_, group) = field_in(root, column)?;
    let index = group
        .fields
        .iter()
        .position(|field| field.column.id == column)?;
    Some((group.id, index))
}

/// Moves a replacing field that was added at the end of the group it replaced a field in to the
/// replaced field's position.
fn move_to_place(root: &mut ResolvedGroup, new: Uuid, group: Uuid, index: usize) {
    let Some(group) = group_in_mut(root, group) else {
        return;
    };
    let Some(at) = group.fields.iter().position(|field| field.column.id == new) else {
        return;
    };
    if at > index {
        let field = group.fields.remove(at);
        group.fields.insert(index, field);
    }
}

fn resolved_field(
    field: &FieldUse,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<ResolvedField, StructureError> {
    let column = columns
        .get(&field.column)
        .ok_or(StructureError::UnknownColumn(field.column))?;
    Ok(ResolvedField {
        column: column.clone(),
        uses: field.clone(),
    })
}

fn resolved_group(
    group: &GroupDef,
    columns: &HashMap<Uuid, ColumnRecord>,
) -> Result<ResolvedGroup, StructureError> {
    Ok(ResolvedGroup {
        id: group.id,
        name: group.name.clone(),
        repeating: group.repeating,
        fields: group
            .fields
            .iter()
            .map(|field| resolved_field(field, columns))
            .collect::<Result<_, _>>()?,
        groups: group
            .groups
            .iter()
            .map(|child| resolved_group(child, columns))
            .collect::<Result<_, _>>()?,
    })
}

fn apply(
    change: &TypeChange,
    root: &mut ResolvedGroup,
    columns: &HashMap<Uuid, ColumnRecord>,
    inherited_columns: &HashSet<Uuid>,
    inherited_groups: &HashSet<Uuid>,
    type_ids: &HashSet<Uuid>,
    strict: bool,
) -> Result<(), StructureError> {
    match change {
        TypeChange::AddField { under, field } => {
            // An inherited field is not added again, unless this record removed it first: a
            // `Remove` followed by an `AddField` is a move.
            if inherited_columns.contains(&field.column) && field_in(root, field.column).is_some() {
                return Ok(());
            }
            let Some(container) = containing_group_mut(root, *under, type_ids) else {
                return Ok(());
            };
            container.fields.push(resolved_field(field, columns)?);
        }
        TypeChange::AddGroup { under, group } => {
            // Like `AddField`: a group collides only with inherited fields and groups the type
            // still holds, so a `Remove` earlier in this record frees them (a move).
            if group_collides_with(group, root, inherited_columns, inherited_groups) {
                return Ok(());
            }
            let Some(container) = containing_group_mut(root, *under, type_ids) else {
                return Ok(());
            };
            container.groups.push(resolved_group(group, columns)?);
        }
        TypeChange::Remove { id } => {
            remove(root, *id);
        }
        TypeChange::ChangeUse { column, field } => match field_in_mut(root, *column) {
            Some(existing) => *existing = resolved_field(field, columns)?,
            // A change naming a field the type does not have is refused only when saving the
            // type that holds it; at resolve time it is skipped (a parent may have dropped it).
            None if strict => return Err(StructureError::UnknownColumn(*column)),
            None => {}
        },
    }
    Ok(())
}

fn containing_group_mut<'a>(
    root: &'a mut ResolvedGroup,
    id: Option<Uuid>,
    type_ids: &HashSet<Uuid>,
) -> Option<&'a mut ResolvedGroup> {
    match id {
        None => Some(root),
        Some(id) if type_ids.contains(&id) => None,
        Some(id) => root
            .groups
            .iter_mut()
            .find_map(|child| group_in_mut(child, id)),
    }
}

fn structure_ids(root: &ResolvedGroup) -> (HashSet<Uuid>, HashSet<Uuid>) {
    let mut columns = HashSet::new();
    let mut groups = HashSet::new();
    collect_structure_ids(root, false, &mut columns, &mut groups);
    (columns, groups)
}

fn collect_structure_ids(
    group: &ResolvedGroup,
    include_group: bool,
    columns: &mut HashSet<Uuid>,
    groups: &mut HashSet<Uuid>,
) {
    if include_group {
        groups.insert(group.id);
    }
    columns.extend(group.fields.iter().map(|field| field.column.id));
    for child in &group.groups {
        collect_structure_ids(child, true, columns, groups);
    }
}

fn group_collides_with(
    group: &GroupDef,
    root: &ResolvedGroup,
    columns: &HashSet<Uuid>,
    groups: &HashSet<Uuid>,
) -> bool {
    (groups.contains(&group.id) && group_in(root, group.id).is_some())
        || group
            .fields
            .iter()
            .any(|field| columns.contains(&field.column) && field_in(root, field.column).is_some())
        || group
            .groups
            .iter()
            .any(|child| group_collides_with(child, root, columns, groups))
}

fn remove(group: &mut ResolvedGroup, id: Uuid) -> bool {
    if let Some(index) = group.fields.iter().position(|field| field.column.id == id) {
        group.fields.remove(index);
        return true;
    }
    if let Some(index) = group.groups.iter().position(|child| child.id == id) {
        group.groups.remove(index);
        return true;
    }
    group.groups.iter_mut().any(|child| remove(child, id))
}

fn field_in_mut(group: &mut ResolvedGroup, column: Uuid) -> Option<&mut ResolvedField> {
    if let Some(field) = group
        .fields
        .iter_mut()
        .find(|field| field.column.id == column)
    {
        return Some(field);
    }
    group
        .groups
        .iter_mut()
        .find_map(|child| field_in_mut(child, column))
}

fn group_in_mut(group: &mut ResolvedGroup, id: Uuid) -> Option<&mut ResolvedGroup> {
    if group.id == id {
        return Some(group);
    }
    group
        .groups
        .iter_mut()
        .find_map(|child| group_in_mut(child, id))
}

/// Refuses a replacement that does not fit the tree it was recorded in: the new column must be
/// in the type, the old one out of it, and a chain must hold at least one rule (an empty one would
/// blank the column).
///
/// `all` is the whole chain's replacements in order and `own` is how many of them, at the end, the
/// saved type itself holds. A new column that a later replacement replaced in turn (A to B, then B
/// to C) is accepted though only C is in the tree.
fn validate_replacements(
    all: &[Replacement],
    own: usize,
    root: &ResolvedGroup,
) -> Result<(), StructureError> {
    let first = all.len().saturating_sub(own);
    for (index, replacement) in all.iter().enumerate().skip(first) {
        if matches!(&replacement.rule, ConvertRule::Chain { rules } if rules.is_empty()) {
            return Err(StructureError::EmptyReplacement(replacement.new));
        }
        let replaced_later = all
            .iter()
            .skip(index + 1)
            .any(|later| later.old == replacement.new);
        if field_in(root, replacement.new).is_none() && !replaced_later {
            return Err(StructureError::ReplacementNotInType(replacement.new));
        }
        if field_in(root, replacement.old).is_some() {
            return Err(StructureError::ReplacedStillInType(replacement.old));
        }
    }
    Ok(())
}

fn validate(root: &ResolvedGroup, level: &Level) -> Result<(), StructureError> {
    let mut columns = HashSet::new();
    let mut groups = HashSet::new();
    let mut fields = 0_usize;
    validate_group(root, level, 0, &mut fields, &mut columns, &mut groups)?;
    if fields > MAX_FIELDS {
        return Err(StructureError::TooManyFields);
    }
    Ok(())
}

fn validate_group(
    group: &ResolvedGroup,
    level: &Level,
    depth: usize,
    field_count: &mut usize,
    column_ids: &mut HashSet<Uuid>,
    group_ids: &mut HashSet<Uuid>,
) -> Result<(), StructureError> {
    if depth > MAX_GROUP_DEPTH {
        return Err(StructureError::TooDeep);
    }
    if !group_ids.insert(group.id) {
        return Err(StructureError::DuplicateGroup(group.id));
    }
    for field in &group.fields {
        if !column_ids.insert(field.column.id) {
            return Err(StructureError::DuplicateColumn(field.column.id));
        }
        if !level_allows(level, &field.column.level) {
            return Err(StructureError::WrongLevel(field.column.id));
        }
        *field_count = field_count.saturating_add(1);
    }
    for child in &group.groups {
        validate_group(child, level, depth + 1, field_count, column_ids, group_ids)?;
    }
    Ok(())
}

fn level_allows(type_level: &Level, column_level: &Level) -> bool {
    match (type_level, column_level) {
        (Level::Org, Level::Org) | (Level::Site(_), Level::Org) => true,
        (Level::Site(type_site), Level::Site(column_site)) => type_site == column_site,
        (Level::Org, Level::Site(_)) => false,
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use std::collections::HashMap;

    use revisions::{
        Author, ColumnKind, ColumnRecord, FieldUse, GroupDef, Level, Stamp, TypeChange, TypeRecord,
    };
    use uuid::Uuid;

    use super::*;

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    fn stamp() -> Stamp {
        Stamp {
            at: "2026-12-03T12:00:00Z".into(),
            by: Author {
                id: "u1".into(),
                name: "Ann".into(),
            },
        }
    }

    fn field(column: Uuid) -> FieldUse {
        FieldUse {
            column,
            required: false,
            hidden: false,
            default: None,
            read_only: false,
            indexed: false,
            unique: false,
        }
    }

    fn column(id: Uuid, level: Level, name: &str) -> ColumnRecord {
        ColumnRecord {
            schema: 1,
            id,
            level,
            name: name.into(),
            description: String::new(),
            group: "General".into(),
            kind: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            created: stamp(),
            changed: None,
            replaced_by: None,
        }
    }

    fn base_type(
        id: Uuid,
        level: Level,
        fields: Vec<FieldUse>,
        groups: Vec<GroupDef>,
    ) -> TypeRecord {
        TypeRecord {
            schema: 1,
            id,
            level,
            name: format!("Type {id}"),
            description: String::new(),
            parent: None,
            version: 1,
            fields,
            groups,
            changes: Vec::new(),
            created: stamp(),
            changed: None,
            replaced: Vec::new(),
        }
    }

    fn derived_type(id: Uuid, level: Level, parent: Uuid, changes: Vec<TypeChange>) -> TypeRecord {
        TypeRecord {
            schema: 1,
            id,
            level,
            name: format!("Type {id}"),
            description: String::new(),
            parent: Some(parent),
            version: 2,
            fields: Vec::new(),
            groups: Vec::new(),
            changes,
            created: stamp(),
            changed: None,
            replaced: Vec::new(),
        }
    }

    fn group(id: Uuid, name: &str, fields: Vec<FieldUse>, groups: Vec<GroupDef>) -> GroupDef {
        GroupDef {
            id,
            name: name.into(),
            repeating: true,
            fields,
            groups,
        }
    }

    fn maps(
        types: impl IntoIterator<Item = TypeRecord>,
        columns: impl IntoIterator<Item = ColumnRecord>,
    ) -> (HashMap<Uuid, TypeRecord>, HashMap<Uuid, ColumnRecord>) {
        (
            types
                .into_iter()
                .map(|record| (record.id, record))
                .collect(),
            columns
                .into_iter()
                .map(|record| (record.id, record))
                .collect(),
        )
    }

    fn fields_and_columns(
        first: u128,
        count: usize,
        level: &Level,
    ) -> (Vec<FieldUse>, Vec<ColumnRecord>) {
        (0..count)
            .map(|offset| {
                let column_id = id(first + offset as u128);
                (
                    field(column_id),
                    column(column_id, level.clone(), &format!("Column {column_id}")),
                )
            })
            .unzip()
    }

    #[test]
    fn base_type_resolves_as_written() {
        let type_id = id(1);
        let title = id(2);
        let lines = id(3);
        let quantity = id(4);
        let record = base_type(
            type_id,
            Level::Org,
            vec![field(title)],
            vec![group(lines, "Lines", vec![field(quantity)], Vec::new())],
        );
        let (types, columns) = maps(
            [record.clone()],
            [
                column(title, Level::Org, "Title"),
                column(quantity, Level::Org, "Quantity"),
            ],
        );

        let resolved = resolve(type_id, &types, &columns).unwrap();

        assert_eq!(resolved.id, type_id);
        assert_eq!(resolved.version, 1);
        assert_eq!(resolved.chain, vec![(type_id, 1)]);
        assert_eq!(resolved.root.id, type_id);
        assert_eq!(resolved.root.name, record.name);
        assert!(!resolved.root.repeating);
        assert_eq!(resolved.root.fields[0].column.id, title);
        assert_eq!(resolved.root.groups[0].id, lines);
        assert_eq!(resolved.field(quantity).unwrap().1.id, lines);
        assert_eq!(resolved.group(lines).unwrap().name, "Lines");
    }

    #[test]
    fn derived_adds_and_removes() {
        let parent_id = id(10);
        let child_id = id(11);
        let title = id(12);
        let obsolete = id(13);
        let cost_centre = id(14);
        let details = id(15);
        let parent = base_type(
            parent_id,
            Level::Org,
            vec![field(title), field(obsolete)],
            Vec::new(),
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::Remove { id: obsolete },
                TypeChange::AddGroup {
                    under: None,
                    group: group(details, "Details", vec![field(cost_centre)], Vec::new()),
                },
            ],
        );
        let (types, columns) = maps(
            [parent, child],
            [
                column(title, Level::Org, "Title"),
                column(obsolete, Level::Org, "Obsolete"),
                column(cost_centre, Level::Org, "Cost centre"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.chain, vec![(child_id, 2), (parent_id, 1)]);
        assert!(resolved.field(obsolete).is_none());
        assert_eq!(resolved.field(cost_centre).unwrap().1.id, details);
    }

    #[test]
    fn parent_change_reaches_child() {
        let parent_id = id(20);
        let child_id = id(21);
        let approved_by = id(22);
        let cost_centre = id(23);
        let mut parent = base_type(parent_id, Level::Org, Vec::new(), Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddField {
                under: None,
                field: field(cost_centre),
            }],
        );
        parent.fields.push(field(approved_by));
        parent.version = 2;
        let (types, columns) = maps(
            [parent, child],
            [
                column(approved_by, Level::Org, "Approved by"),
                column(cost_centre, Level::Org, "Cost centre"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.field(approved_by).is_some());
        assert!(resolved.field(cost_centre).is_some());
        assert_eq!(resolved.chain, vec![(child_id, 2), (parent_id, 2)]);
    }

    #[test]
    fn child_change_use_wins() {
        let parent_id = id(30);
        let child_id = id(31);
        let title = id(32);
        let mut parent_use = field(title);
        parent_use.required = true;
        let mut child_use = field(title);
        child_use.hidden = true;
        let parent = base_type(parent_id, Level::Org, vec![parent_use], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::ChangeUse {
                column: title,
                field: child_use,
            }],
        );
        let (types, columns) = maps([parent, child], [column(title, Level::Org, "Title")]);

        let resolved = resolve(child_id, &types, &columns).unwrap();
        let uses = &resolved.field(title).unwrap().0.uses;

        assert!(!uses.required);
        assert!(uses.hidden);
    }

    #[test]
    fn saving_a_change_use_of_absent_column_is_refused() {
        let parent_id = id(33);
        let child_id = id(34);
        let title = id(35);
        let absent = id(36);
        let parent = base_type(parent_id, Level::Org, vec![field(title)], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::ChangeUse {
                column: absent,
                field: field(absent),
            }],
        );
        let (types, columns) = maps(
            [parent, child],
            [
                column(title, Level::Org, "Title"),
                column(absent, Level::Org, "Absent"),
            ],
        );

        assert_eq!(
            resolve_for_save(child_id, &types, &columns),
            Err(StructureError::UnknownColumn(absent))
        );
        assert!(resolve(child_id, &types, &columns).is_ok());
    }

    fn replacement(old: Uuid, new: Uuid) -> Replacement {
        Replacement {
            old,
            new,
            rule: ConvertRule::Plain {
                from: ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
                to: ColumnKind::Currency {
                    code: "EUR".into(),
                    decimals: 2,
                },
            },
            version: 2,
        }
    }

    #[test]
    fn replacement_needs_new_in_type_and_old_out() {
        let type_id = id(40);
        let old = id(41);
        let new = id(42);
        let columns = [
            column(old, Level::Org, "Old"),
            column(new, Level::Org, "New"),
        ];
        let saved = |fields: Vec<FieldUse>, replaced: Vec<Replacement>| {
            let mut record = base_type(type_id, Level::Org, fields, Vec::new());
            record.replaced = replaced;
            let (types, columns) = maps([record], columns.clone());
            resolve_for_save(type_id, &types, &columns)
        };

        let good = saved(vec![field(new)], vec![replacement(old, new)]);
        assert_eq!(good.unwrap().replaced, vec![replacement(old, new)]);
        assert_eq!(
            saved(Vec::new(), vec![replacement(old, new)]),
            Err(StructureError::ReplacementNotInType(new))
        );
        assert_eq!(
            saved(vec![field(old), field(new)], vec![replacement(old, new)]),
            Err(StructureError::ReplacedStillInType(old))
        );
        // A to B, then B to C: only C is in the type, and that is accepted.
        let third = id(49);
        let chained = |first: Replacement, second: Replacement| {
            let mut record = base_type(type_id, Level::Org, vec![field(third)], Vec::new());
            record.replaced = vec![first, second];
            let (types, columns) = maps(
                [record],
                [
                    column(old, Level::Org, "Old"),
                    column(new, Level::Org, "New"),
                    column(third, Level::Org, "Third"),
                ],
            );
            resolve_for_save(type_id, &types, &columns)
        };
        assert!(chained(replacement(old, new), replacement(new, third)).is_ok());
        // B is neither in the type nor replaced later.
        assert_eq!(
            chained(replacement(old, new), replacement(id(50), third)),
            Err(StructureError::ReplacementNotInType(new))
        );
        let mut empty = replacement(old, new);
        empty.rule = ConvertRule::Chain { rules: Vec::new() };
        assert_eq!(
            saved(vec![field(new)], vec![empty]),
            Err(StructureError::EmptyReplacement(new))
        );
    }

    #[test]
    fn derived_type_inherits_parent_replacements() {
        let parent_id = id(43);
        let child_id = id(44);
        let old = id(45);
        let new = id(46);
        let other_old = id(47);
        let other_new = id(48);
        let mut parent = base_type(parent_id, Level::Org, vec![field(new)], Vec::new());
        parent.replaced = vec![replacement(old, new)];
        let mut child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddField {
                under: None,
                field: field(other_new),
            }],
        );
        child.replaced = vec![replacement(other_old, other_new)];
        let (types, columns) = maps(
            [parent, child],
            [
                column(old, Level::Org, "Old"),
                column(new, Level::Org, "New"),
                column(other_old, Level::Org, "Other old"),
                column(other_new, Level::Org, "Other new"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(
            resolved.replaced,
            vec![replacement(old, new), replacement(other_old, other_new)]
        );
        assert_eq!(
            resolve(parent_id, &types, &columns).unwrap().replaced,
            vec![replacement(old, new)]
        );
        assert!(resolve_for_save(child_id, &types, &columns).is_ok());
    }

    #[test]
    fn saving_a_change_use_of_a_field_added_earlier_passes() {
        let parent_id = id(37);
        let child_id = id(38);
        let added = id(39);
        let parent = base_type(parent_id, Level::Org, Vec::new(), Vec::new());
        let mut hidden = field(added);
        hidden.hidden = true;
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::AddField {
                    under: None,
                    field: field(added),
                },
                TypeChange::ChangeUse {
                    column: added,
                    field: hidden,
                },
            ],
        );
        let (types, columns) = maps([parent, child], [column(added, Level::Org, "Added")]);

        let resolved = resolve_for_save(child_id, &types, &columns).unwrap();

        assert!(resolved.field(added).unwrap().0.uses.hidden);
    }

    #[test]
    fn remove_then_add_moves_an_inherited_field() {
        let parent_id = id(53);
        let child_id = id(54);
        let title = id(55);
        let details = id(56);
        let parent = base_type(
            parent_id,
            Level::Org,
            vec![field(title)],
            vec![group(details, "Details", Vec::new(), Vec::new())],
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::Remove { id: title },
                TypeChange::AddField {
                    under: Some(details),
                    field: field(title),
                },
            ],
        );
        let (types, columns) = maps([parent, child], [column(title, Level::Org, "Title")]);

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.field(title).unwrap().1.id, details);
        assert!(resolved.root.fields.is_empty());
    }

    #[test]
    fn remove_then_add_group_moves_an_inherited_field() {
        let parent_id = id(140);
        let child_id = id(141);
        let notes = id(142);
        let follow_up = id(143);
        let due = id(144);
        let owner = id(145);
        let parent = base_type(parent_id, Level::Org, vec![field(notes)], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::Remove { id: notes },
                TypeChange::AddGroup {
                    under: None,
                    group: group(
                        follow_up,
                        "Follow-up",
                        vec![field(notes), field(due), field(owner)],
                        Vec::new(),
                    ),
                },
            ],
        );
        let (types, columns) = maps(
            [parent, child],
            [
                column(notes, Level::Org, "Notes"),
                column(due, Level::Org, "Due"),
                column(owner, Level::Org, "Owner"),
            ],
        );

        let resolved = resolve_for_save(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.field(notes).unwrap().1.id, follow_up);
        assert_eq!(resolved.field(due).unwrap().1.id, follow_up);
        assert_eq!(resolved.field(owner).unwrap().1.id, follow_up);
        assert!(resolved.root.fields.is_empty());
    }

    #[test]
    fn group_holding_a_present_inherited_field_is_still_skipped() {
        let parent_id = id(146);
        let child_id = id(147);
        let notes = id(148);
        let follow_up = id(149);
        let parent = base_type(parent_id, Level::Org, vec![field(notes)], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddGroup {
                under: None,
                group: group(follow_up, "Follow-up", vec![field(notes)], Vec::new()),
            }],
        );
        let (types, columns) = maps([parent, child], [column(notes, Level::Org, "Notes")]);

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.field(notes).unwrap().1.id, child_id);
        assert!(resolved.group(follow_up).is_none());
    }

    #[test]
    fn inherited_field_is_not_added_twice() {
        let parent_id = id(57);
        let child_id = id(58);
        let title = id(59);
        let details = id(60);
        let parent = base_type(
            parent_id,
            Level::Org,
            vec![field(title)],
            vec![group(details, "Details", Vec::new(), Vec::new())],
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddField {
                under: Some(details),
                field: field(title),
            }],
        );
        let (types, columns) = maps([parent, child], [column(title, Level::Org, "Title")]);

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.field(title).unwrap().1.id, child_id);
    }

    #[test]
    fn parent_dropping_a_customised_field_leaves_the_child_resolvable() {
        let grandchild_id = id(43);
        let parent_id = id(44);
        let child_id = id(45);
        let kept = id(46);
        let dropped = id(47);
        let mut hidden = field(dropped);
        hidden.hidden = true;
        // The parent (being saved) drops `dropped`; its child customises it and its grandchild
        // is checked strictly only for its own save, never for its parent's.
        let parent = base_type(parent_id, Level::Org, vec![field(kept)], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::ChangeUse {
                column: dropped,
                field: hidden,
            }],
        );
        let grandchild = derived_type(grandchild_id, Level::Org, child_id, Vec::new());
        let (types, columns) = maps(
            [parent, child, grandchild],
            [
                column(kept, Level::Org, "Kept"),
                column(dropped, Level::Org, "Dropped"),
            ],
        );

        assert!(resolve_for_save(parent_id, &types, &columns).is_ok());
        let resolved = resolve(child_id, &types, &columns).unwrap();
        assert!(resolved.field(dropped).is_none());
        assert!(resolved.field(kept).is_some());
        assert!(resolve_for_save(grandchild_id, &types, &columns).is_ok());
    }

    #[test]
    fn child_removal_survives_parent_change() {
        let parent_id = id(40);
        let child_id = id(41);
        let approved_by = id(42);
        let mut parent = base_type(parent_id, Level::Org, Vec::new(), Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::Remove { id: approved_by }],
        );
        parent.fields.push(field(approved_by));
        parent.version = 2;
        let (types, columns) = maps(
            [parent, child],
            [column(approved_by, Level::Org, "Approved by")],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.field(approved_by).is_none());
    }

    #[test]
    fn change_on_missing_target_is_skipped() {
        let parent_id = id(50);
        let child_id = id(51);
        let missing = id(52);
        let parent = base_type(parent_id, Level::Org, Vec::new(), Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::Remove { id: missing },
                TypeChange::ChangeUse {
                    column: missing,
                    field: field(missing),
                },
            ],
        );
        let (types, columns) = maps([parent, child], [column(missing, Level::Org, "Missing")]);

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.root.fields.is_empty());
        assert!(resolved.root.groups.is_empty());
    }

    #[test]
    fn cycle_is_refused() {
        let first_id = id(60);
        let second_id = id(61);
        let first = derived_type(first_id, Level::Org, second_id, Vec::new());
        let second = derived_type(second_id, Level::Org, first_id, Vec::new());
        let (types, columns) = maps([first, second], []);

        assert_eq!(
            resolve(first_id, &types, &columns),
            Err(StructureError::Cycle)
        );
    }

    #[test]
    fn sixth_level_is_too_deep() {
        let type_id = id(70);
        let mut nested = group(id(71), "Level six", Vec::new(), Vec::new());
        for value in (72..=76).rev() {
            nested = group(id(value), "Level", Vec::new(), vec![nested]);
        }
        let record = base_type(type_id, Level::Org, Vec::new(), vec![nested]);
        let (types, columns) = maps([record], []);

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::TooDeep)
        );
    }

    #[test]
    fn org_type_cannot_use_site_column() {
        let type_id = id(80);
        let site_id = id(81);
        let site_column = id(82);
        let record = base_type(type_id, Level::Org, vec![field(site_column)], Vec::new());
        let (types, columns) = maps(
            [record],
            [column(site_column, Level::Site(site_id), "Site only")],
        );

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::WrongLevel(site_column))
        );
    }

    #[test]
    fn column_used_twice_is_refused() {
        let type_id = id(90);
        let duplicate = id(91);
        let details = id(92);
        let record = base_type(
            type_id,
            Level::Org,
            vec![field(duplicate)],
            vec![group(
                details,
                "Details",
                vec![field(duplicate)],
                Vec::new(),
            )],
        );
        let (types, columns) = maps([record], [column(duplicate, Level::Org, "Duplicate")]);

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::DuplicateColumn(duplicate))
        );
    }

    #[test]
    fn root_id_reused_as_group_is_refused() {
        let type_id = id(82);
        let root = base_type(
            type_id,
            Level::Org,
            Vec::new(),
            vec![group(type_id, "Duplicate root", Vec::new(), Vec::new())],
        );
        let (types, columns) = maps([root], []);

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::DuplicateGroup(type_id))
        );
    }

    #[test]
    fn base_type_with_201_fields_is_too_large() {
        let type_id = id(100);
        let (fields, columns) = fields_and_columns(1_000, 201, &Level::Org);
        let record = base_type(type_id, Level::Org, fields, Vec::new());
        let (types, columns) = maps([record], columns);

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::TooManyFields)
        );
    }

    #[test]
    fn inherited_201_fields_are_too_large() {
        let parent_id = id(101);
        let child_id = id(102);
        let (parent_fields, mut columns) = fields_and_columns(2_000, 199, &Level::Org);
        let (added_fields, added_columns) = fields_and_columns(2_199, 2, &Level::Org);
        columns.extend(added_columns);
        let parent = base_type(parent_id, Level::Org, parent_fields, Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            added_fields
                .into_iter()
                .map(|field| TypeChange::AddField { under: None, field })
                .collect(),
        );
        let (types, columns) = maps([parent, child], columns);

        assert_eq!(
            resolve(child_id, &types, &columns),
            Err(StructureError::TooManyFields)
        );
    }

    #[test]
    fn inherited_sixth_group_level_is_too_deep() {
        let parent_id = id(103);
        let child_id = id(104);
        let level_four = id(3_004);
        let mut nested = group(level_four, "Level four", Vec::new(), Vec::new());
        for value in (3_001..3_004).rev() {
            nested = group(id(value), "Level", Vec::new(), vec![nested]);
        }
        let parent = base_type(parent_id, Level::Org, Vec::new(), vec![nested]);
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddGroup {
                under: Some(level_four),
                group: group(
                    id(3_005),
                    "Level five",
                    Vec::new(),
                    vec![group(id(3_006), "Level six", Vec::new(), Vec::new())],
                ),
            }],
        );
        let (types, columns) = maps([parent, child], []);

        assert_eq!(
            resolve(child_id, &types, &columns),
            Err(StructureError::TooDeep)
        );
    }

    #[test]
    fn exactly_200_fields_passes() {
        let type_id = id(105);
        let (fields, columns) = fields_and_columns(4_000, 200, &Level::Org);
        let record = base_type(type_id, Level::Org, fields, Vec::new());
        let (types, columns) = maps([record], columns);

        let resolved = resolve(type_id, &types, &columns).unwrap();

        assert_eq!(resolved.root.fields.len(), 200);
    }

    #[test]
    fn exactly_five_group_levels_passes() {
        let type_id = id(106);
        let level_five = id(5_005);
        let mut nested = group(level_five, "Level five", Vec::new(), Vec::new());
        for value in (5_001..5_005).rev() {
            nested = group(id(value), "Level", Vec::new(), vec![nested]);
        }
        let record = base_type(type_id, Level::Org, Vec::new(), vec![nested]);
        let (types, columns) = maps([record], []);

        let resolved = resolve(type_id, &types, &columns).unwrap();

        assert!(resolved.group(level_five).is_some());
    }

    #[test]
    fn three_level_changes_apply_in_order_with_child_precedence() {
        let grandparent_id = id(107);
        let parent_id = id(108);
        let child_id = id(109);
        let kept = id(5_100);
        let removed = id(5_101);
        let mut parent_use = field(kept);
        parent_use.required = true;
        let mut child_use = field(kept);
        child_use.hidden = true;
        let grandparent = base_type(
            grandparent_id,
            Level::Org,
            vec![field(kept), field(removed)],
            Vec::new(),
        );
        let parent = derived_type(
            parent_id,
            Level::Org,
            grandparent_id,
            vec![
                TypeChange::ChangeUse {
                    column: kept,
                    field: parent_use,
                },
                TypeChange::Remove { id: removed },
            ],
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::ChangeUse {
                    column: kept,
                    field: child_use,
                },
                TypeChange::ChangeUse {
                    column: removed,
                    field: field(removed),
                },
            ],
        );
        let (types, columns) = maps(
            [grandparent, parent, child],
            [
                column(kept, Level::Org, "Kept"),
                column(removed, Level::Org, "Removed"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();
        let uses = &resolved.field(kept).unwrap().0.uses;

        assert_eq!(
            resolved.chain,
            vec![(child_id, 2), (parent_id, 2), (grandparent_id, 1)]
        );
        assert!(!uses.required);
        assert!(uses.hidden);
        assert!(resolved.field(removed).is_none());
    }

    #[test]
    fn site_type_can_use_org_column() {
        let site_id = id(110);
        let type_id = id(111);
        let org_column = id(5_200);
        let record = base_type(
            type_id,
            Level::Site(site_id),
            vec![field(org_column)],
            Vec::new(),
        );
        let (types, columns) = maps([record], [column(org_column, Level::Org, "Org")]);

        assert!(resolve(type_id, &types, &columns).is_ok());
    }

    #[test]
    fn site_type_can_use_its_sites_column() {
        let site_id = id(112);
        let type_id = id(113);
        let site_column = id(5_201);
        let record = base_type(
            type_id,
            Level::Site(site_id),
            vec![field(site_column)],
            Vec::new(),
        );
        let (types, columns) = maps(
            [record],
            [column(site_column, Level::Site(site_id), "Site")],
        );

        assert!(resolve(type_id, &types, &columns).is_ok());
    }

    #[test]
    fn site_type_cannot_use_another_sites_column() {
        let site_id = id(114);
        let other_site_id = id(115);
        let type_id = id(116);
        let site_column = id(5_202);
        let record = base_type(
            type_id,
            Level::Site(site_id),
            vec![field(site_column)],
            Vec::new(),
        );
        let (types, columns) = maps(
            [record],
            [column(
                site_column,
                Level::Site(other_site_id),
                "Other site",
            )],
        );

        assert_eq!(
            resolve(type_id, &types, &columns),
            Err(StructureError::WrongLevel(site_column))
        );
    }

    #[test]
    fn site_type_can_derive_from_org_type() {
        let site_id = id(117);
        let parent_id = id(118);
        let child_id = id(119);
        let org_column = id(5_203);
        let site_column = id(5_204);
        let parent = base_type(parent_id, Level::Org, vec![field(org_column)], Vec::new());
        let child = derived_type(
            child_id,
            Level::Site(site_id),
            parent_id,
            vec![TypeChange::AddField {
                under: None,
                field: field(site_column),
            }],
        );
        let (types, columns) = maps(
            [parent, child],
            [
                column(org_column, Level::Org, "Org"),
                column(site_column, Level::Site(site_id), "Site"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.field(org_column).is_some());
        assert!(resolved.field(site_column).is_some());
    }

    #[test]
    fn adds_under_vanished_group_are_skipped() {
        let grandparent_id = id(120);
        let parent_id = id(121);
        let child_id = id(122);
        let vanished_group = id(5_300);
        let direct_column = id(5_301);
        let (oversized_fields, mut columns) = fields_and_columns(5_400, 201, &Level::Org);
        columns.push(column(direct_column, Level::Org, "Direct"));
        let grandparent = base_type(
            grandparent_id,
            Level::Org,
            Vec::new(),
            vec![group(vanished_group, "Vanished", Vec::new(), Vec::new())],
        );
        let parent = derived_type(
            parent_id,
            Level::Org,
            grandparent_id,
            vec![TypeChange::Remove { id: vanished_group }],
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::AddField {
                    under: Some(vanished_group),
                    field: field(direct_column),
                },
                TypeChange::AddGroup {
                    under: Some(vanished_group),
                    group: group(id(5_302), "Skipped", oversized_fields, Vec::new()),
                },
            ],
        );
        let (types, columns) = maps([grandparent, parent, child], columns);

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.root.fields.is_empty());
        assert!(resolved.root.groups.is_empty());
    }

    #[test]
    fn type_ids_in_under_do_not_name_the_item() {
        let grandparent_id = id(123);
        let parent_id = id(124);
        let child_id = id(125);
        let first = id(5_700);
        let second = id(5_701);
        let third = id(5_702);
        let grandparent = base_type(grandparent_id, Level::Org, Vec::new(), Vec::new());
        let parent = derived_type(parent_id, Level::Org, grandparent_id, Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::AddField {
                    under: Some(grandparent_id),
                    field: field(first),
                },
                TypeChange::AddField {
                    under: Some(parent_id),
                    field: field(second),
                },
                TypeChange::AddField {
                    under: Some(child_id),
                    field: field(third),
                },
            ],
        );
        let (types, columns) = maps(
            [grandparent, parent, child],
            [
                column(first, Level::Org, "First"),
                column(second, Level::Org, "Second"),
                column(third, Level::Org, "Third"),
            ],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert!(resolved.root.fields.is_empty());
    }

    #[test]
    fn child_readding_parent_column_is_skipped() {
        let parent_id = id(126);
        let child_id = id(127);
        let inherited = id(5_800);
        let mut parent_use = field(inherited);
        parent_use.required = true;
        let mut child_use = field(inherited);
        child_use.hidden = true;
        let parent = base_type(parent_id, Level::Org, vec![parent_use], Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![TypeChange::AddField {
                under: None,
                field: child_use,
            }],
        );
        let (types, columns) = maps(
            [parent, child],
            [column(inherited, Level::Org, "Inherited")],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();
        let uses = &resolved.field(inherited).unwrap().0.uses;

        assert_eq!(resolved.root.fields.len(), 1);
        assert!(uses.required);
        assert!(!uses.hidden);
    }

    #[test]
    fn child_add_group_colliding_with_parent_is_skipped() {
        let parent_id = id(128);
        let child_id = id(129);
        let inherited_column = id(5_900);
        let inherited_group = id(5_901);
        let new_group = id(5_902);
        let parent = base_type(
            parent_id,
            Level::Org,
            vec![field(inherited_column)],
            vec![group(inherited_group, "Inherited", Vec::new(), Vec::new())],
        );
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::AddGroup {
                    under: None,
                    group: group(inherited_group, "Duplicate group", Vec::new(), Vec::new()),
                },
                TypeChange::AddGroup {
                    under: None,
                    group: group(
                        new_group,
                        "Duplicate column",
                        vec![field(inherited_column)],
                        Vec::new(),
                    ),
                },
            ],
        );
        let (types, columns) = maps(
            [parent, child],
            [column(inherited_column, Level::Org, "Inherited")],
        );

        let resolved = resolve(child_id, &types, &columns).unwrap();

        assert_eq!(resolved.root.groups.len(), 1);
        assert_eq!(resolved.root.groups[0].id, inherited_group);
    }

    #[test]
    fn duplicate_adds_in_one_child_are_refused() {
        let parent_id = id(130);
        let child_id = id(131);
        let duplicate = id(6_000);
        let parent = base_type(parent_id, Level::Org, Vec::new(), Vec::new());
        let child = derived_type(
            child_id,
            Level::Org,
            parent_id,
            vec![
                TypeChange::AddField {
                    under: None,
                    field: field(duplicate),
                },
                TypeChange::AddField {
                    under: None,
                    field: field(duplicate),
                },
            ],
        );
        let (types, columns) = maps(
            [parent, child],
            [column(duplicate, Level::Org, "Duplicate")],
        );

        assert_eq!(
            resolve(child_id, &types, &columns),
            Err(StructureError::DuplicateColumn(duplicate))
        );
    }
}
