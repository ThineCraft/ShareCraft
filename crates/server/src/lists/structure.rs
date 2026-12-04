//! Resolution and validation of content-type inheritance.

use std::collections::{HashMap, HashSet};

use revisions::{ColumnRecord, FieldUse, GroupDef, Level, TypeChange, TypeRecord};
use uuid::Uuid;

const MAX_FIELDS: usize = 200;
const MAX_GROUP_DEPTH: usize = 5;

/// A content type with every inherited change applied.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedType {
    /// The requested type's identifier.
    pub id: Uuid,
    /// The requested type's structure version.
    pub version: u32,
    /// The requested type followed by each ancestor, with their current versions.
    pub chain: Vec<(Uuid, u32)>,
    /// The item itself, containing its fields and nested groups.
    pub root: ResolvedGroup,
}

/// One item or named group in a resolved content-type tree.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedGroup {
    /// The type or group's lasting identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Whether an item may hold several entries of this group.
    pub repeating: bool,
    /// Fields directly in this group.
    pub fields: Vec<ResolvedField>,
    /// Groups directly in this group.
    pub groups: Vec<ResolvedGroup>,
}

/// A column definition and the settings for this use of it.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedField {
    /// The reusable column definition.
    pub column: ColumnRecord,
    /// Settings belonging to this use in the content type.
    pub uses: FieldUse,
}

/// A content type could not be resolved into a valid tree.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StructureError {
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
}

impl ResolvedType {
    /// Finds a resolved field and the group that directly contains it.
    #[must_use]
    pub fn field(&self, column: Uuid) -> Option<(&ResolvedField, &ResolvedGroup)> {
        field_in(&self.root, column)
    }

    /// Finds the item root or a nested group by identifier.
    #[must_use]
    pub fn group(&self, id: Uuid) -> Option<&ResolvedGroup> {
        group_in(&self.root, id)
    }
}

/// Resolves one content type, applying ancestor and derived changes in order.
///
/// # Errors
/// Returns [`StructureError`] when a referenced definition is absent, inheritance cycles, or the
/// resolved tree violates its level, uniqueness, field-count, or nesting-depth constraints.
pub fn resolve(
    type_id: Uuid,
    types: &HashMap<Uuid, TypeRecord>,
    columns: &HashMap<Uuid, ColumnRecord>,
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
        for change in &record.changes {
            apply(change, &mut root, columns)?;
        }
        root.id = record.id;
        root.name.clone_from(&record.name);
    }

    let requested = records
        .first()
        .ok_or(StructureError::UnknownType(type_id))?;
    validate(&root, &requested.level)?;
    Ok(ResolvedType {
        id: requested.id,
        version: requested.version,
        chain: records
            .iter()
            .map(|record| (record.id, record.version))
            .collect(),
        root,
    })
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
) -> Result<(), StructureError> {
    match change {
        TypeChange::AddField { under, field } => {
            let resolved = resolved_field(field, columns)?;
            containing_group_mut(root, *under)?.fields.push(resolved);
        }
        TypeChange::AddGroup { under, group } => {
            let resolved = resolved_group(group, columns)?;
            containing_group_mut(root, *under)?.groups.push(resolved);
        }
        TypeChange::Remove { id } => {
            remove(root, *id);
        }
        TypeChange::ChangeUse { column, field } => {
            if let Some(existing) = field_in_mut(root, *column) {
                *existing = resolved_field(field, columns)?;
            }
        }
    }
    Ok(())
}

fn containing_group_mut(
    root: &mut ResolvedGroup,
    id: Option<Uuid>,
) -> Result<&mut ResolvedGroup, StructureError> {
    match id {
        None => Ok(root),
        Some(id) => group_in_mut(root, id).ok_or(StructureError::UnknownGroup(id)),
    }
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

fn field_in(group: &ResolvedGroup, column: Uuid) -> Option<(&ResolvedField, &ResolvedGroup)> {
    if let Some(field) = group.fields.iter().find(|field| field.column.id == column) {
        return Some((field, group));
    }
    group
        .groups
        .iter()
        .find_map(|child| field_in(child, column))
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

fn group_in(group: &ResolvedGroup, id: Uuid) -> Option<&ResolvedGroup> {
    if group.id == id {
        return Some(group);
    }
    group.groups.iter().find_map(|child| group_in(child, id))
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
    if depth != 0 && !group_ids.insert(group.id) {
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
}
