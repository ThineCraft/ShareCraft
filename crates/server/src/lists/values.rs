//! Validation and PostgreSQL row conversion for list item values.

use std::collections::{HashMap, HashSet};

use records::{
    ActiveMigration, DualGroup, Flag, FlagReason, FlipSpec, GroupRow, ListMap, RowSet, SqlValue,
    flip_entry_id,
};
use revisions::{Author, ColumnKind, ItemRecord, Stamp, TypeRef};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use table_core::convert::{ConvertRule, Converted, convert};
use table_core::{MAX_GROUP_ENTRIES, check_plain, missing};
use uuid::Uuid;

use super::upgrade::{item_table_value, needs_group_upgrade, upgrade_item_with};
use super::{ListError, ResolvedField, ResolvedGroup, ResolvedType};

/// The complete item values sent by a create or update request.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemInput {
    /// Root values keyed by column identifier.
    #[serde(default)]
    pub values: Map<String, Value>,
    /// Root group entries keyed by group identifier.
    #[serde(default)]
    pub groups: Map<String, Value>,
}

/// An item whose logical values and group entries have been checked and normalized.
#[derive(Clone, Debug)]
pub struct CheckedItem {
    /// The checked record. A create receives its final identity and stamps in the save layer.
    pub item: ItemRecord,
    /// Whether an edit changed normalized values or groups.
    pub changed: bool,
}

impl CheckedItem {
    /// Supplies save metadata and converts logical values to generated PostgreSQL rows.
    ///
    /// # Errors
    /// Returns `StructurePending` when a checked field has no physical mapping.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        resolved: &ResolvedType,
        map: &ListMap,
        id: Uuid,
        list: Uuid,
        author: &Author,
        at: &str,
        creating: bool,
        active: &[ActiveMigration],
    ) -> Result<(ItemRecord, RowSet), ListError> {
        self.item.schema = 1;
        self.item.id = id;
        self.item.list = list;
        self.item.content_type = TypeRef {
            id: resolved.id,
            version: resolved.version,
        };
        let stamp = Stamp {
            at: at.to_owned(),
            by: author.clone(),
        };
        if creating {
            self.item.created = stamp.clone();
            self.item.modified = None;
        } else if self.changed {
            self.item.modified = Some(stamp.clone());
        }
        // A single group that is becoming repeating keeps, as its one entry's id, the id the copy
        // gives the entry, so Git and the new table agree on it.
        for migration in active
            .iter()
            .filter(|migration| migration.kind == "group" && migration.writes_both())
        {
            let Some(spec) = migration
                .flip()
                .filter(|spec| spec.to_repeating && !spec.moved)
            else {
                continue;
            };
            let Some(Value::Array(entries)) =
                self.item.groups.get_mut(&migration.old_id.to_string())
            else {
                continue;
            };
            // The copy gives an item one entry only when it has a value in the group's fields:
            // Git holds the same, an entry with the id the copy gives or none.
            let any = entries
                .first()
                .and_then(|entry| entry.get("values"))
                .and_then(Value::as_object)
                .is_some_and(|values| {
                    spec.fields.iter().any(|field| {
                        values
                            .get(&field.column.to_string())
                            .is_some_and(|value| !value.is_null())
                    })
                });
            if !any {
                entries.clear();
            } else if let Some(Value::Object(entry)) = entries.first_mut() {
                entry.insert(
                    "id".into(),
                    Value::String(flip_entry_id(id, migration.old_id).to_string()),
                );
            }
        }
        let rows = rows_for_record(resolved, map, &self.item, active)?;
        Ok((self.item, rows))
    }
}

/// Converts an authoritative item into the generated rows used by ordinary saves.
///
/// Values for columns absent from the resolved type remain in Git and are intentionally not
/// represented in the returned rows.
///
/// `active` is the list's unfinished migrations. Each one that is still copying also gets the
/// converted old value in `dual`, for the new physical column, and a value that does not convert
/// in `flags`. A value in Git that is still under a replaced column and does not convert flags
/// the new column too.
pub(crate) fn rows_for_record(
    resolved: &ResolvedType,
    map: &ListMap,
    item: &ItemRecord,
    active: &[ActiveMigration],
) -> Result<RowSet, ListError> {
    let created_by = Uuid::parse_str(&item.created.by.id).map_err(|_| ListError::Unavailable)?;
    let latest = item.modified.as_ref().unwrap_or(&item.created);
    let modified_by = Uuid::parse_str(&latest.by.id).map_err(|_| ListError::Unavailable)?;
    // Repair builds rows from what Git holds, which may still be under a replaced column.
    let upgraded = (!resolved.replaced.is_empty()
        || needs_group_upgrade(resolved, &map.flips, &map.moves, item))
    .then(|| {
        let mut copy = item.clone();
        let failed = upgrade_item_with(resolved, &map.flips, &map.moves, &mut copy);
        (copy, failed)
    });
    let (item, failed) = match &upgraded {
        Some((copy, failed)) => (copy, failed.as_slice()),
        None => (item, [].as_slice()),
    };
    let mut flags: Vec<Flag> = Vec::new();
    let mut flag_scope: Vec<Uuid> = Vec::new();
    for replacement in &resolved.replaced {
        if map.columns.contains_key(&replacement.new) && !flag_scope.contains(&replacement.new) {
            flag_scope.push(replacement.new);
        }
    }
    // A save decides the flags of the columns that must have a value or a value of their own: it
    // is refused if it gives no value for a required column, and a unique index refuses a value
    // another item has, so what is saved no longer breaks the rule.
    let mut ruled = Vec::new();
    ruled_columns(&resolved.root, &mut ruled);
    for column in ruled {
        if map
            .columns
            .get(&column)
            .is_some_and(|mapped| mapped.group.is_none())
            && !flag_scope.contains(&column)
        {
            flag_scope.push(column);
        }
    }
    for unconverted in failed {
        if !flags.iter().any(|flag| flag.column == unconverted.column) {
            flags.push(Flag {
                item: item.id,
                column: unconverted.column,
                reason: FlagReason::Unconverted,
                old_value: Some(unconverted.old.clone()),
            });
        }
    }
    // A single group that has been flipped, or is being: a save decides its flag.
    for group in resolved.root.groups.iter().filter(|group| !group.repeating) {
        if (map.flips.iter().any(|flip| flip.group == group.id)
            || active
                .iter()
                .any(|migration| migration.kind == "group" && migration.old_id == group.id))
            && !flag_scope.contains(&group.id)
        {
            flag_scope.push(group.id);
        }
    }
    let mut dual = Vec::new();
    let mut dual_groups = Vec::new();
    for migration in active
        .iter()
        .filter(|migration| migration.kind == "group" && migration.writes_both())
    {
        let Some(spec) = migration.flip() else {
            continue;
        };
        let write = FlipWrite {
            migration,
            spec: &spec,
            resolved,
            table_no: map.table_no,
            item,
        };
        if !spec.moved {
            flip_write(
                &write,
                &mut dual,
                &mut dual_groups,
                &mut flags,
                &mut flag_scope,
            )?;
        } else if !spec.to_repeating {
            move_out_write(&write, &mut dual, &mut flags, &mut flag_scope)?;
        }
    }
    // A field that has moved out of a repeating group: a save decides its flag.
    for moved in map.moves.iter().filter(|moved| !moved.into_group) {
        if map.columns.contains_key(&moved.column) && !flag_scope.contains(&moved.column) {
            flag_scope.push(moved.column);
        }
    }
    for migration in active.iter().filter(|migration| {
        migration.kind == "column"
            && migration.writes_both()
            && !map.columns.contains_key(&migration.new_id)
    }) {
        let Some((columns, unconverted)) = dual_value(migration, resolved, item)? else {
            continue;
        };
        dual.extend(columns);
        if !flag_scope.contains(&migration.new_id) {
            flag_scope.push(migration.new_id);
        }
        if let Some(old) = unconverted {
            flags.retain(|flag| flag.column != migration.new_id);
            flags.push(Flag {
                item: item.id,
                column: migration.new_id,
                reason: FlagReason::Unconverted,
                old_value: Some(old),
            });
        }
    }
    // A rule migration changes nothing a save writes, so it is not one of the migrations the
    // rows were made with.
    let mut planned: Vec<(Uuid, bool)> = active
        .iter()
        .filter(|migration| migration.kind != "rule")
        .map(|migration| (migration.id, migration.writes_both()))
        .collect();
    planned.sort_unstable();
    let mut item_values = Vec::new();
    add_fields(&resolved.root.fields, &item.values, map, &mut item_values)?;
    let mut group_rows = Vec::new();
    add_groups(
        &resolved.root.groups,
        &item.groups,
        map,
        None,
        &mut item_values,
        &mut group_rows,
    )?;
    // A field that is moving into a repeating group: the copy's value goes into the first entry.
    for migration in active
        .iter()
        .filter(|migration| migration.kind == "group" && migration.writes_both())
    {
        if let Some(spec) = migration
            .flip()
            .filter(|spec| spec.moved && spec.to_repeating)
        {
            move_in_write(migration.old_id, &spec, resolved, item, &mut group_rows)?;
        }
    }
    Ok(RowSet {
        id: item.id,
        type_version: resolved.version,
        created_at: item.created.at.clone(),
        created_by,
        modified_at: latest.at.clone(),
        modified_by,
        item: item_values,
        groups: group_rows,
        dual,
        dual_groups,
        flags,
        flag_scope,
        planned: Some(planned),
    })
}

/// What a save needs to write for a group flip that is copying.
struct FlipWrite<'a> {
    migration: &'a ActiveMigration,
    spec: &'a FlipSpec,
    resolved: &'a ResolvedType,
    table_no: i32,
    item: &'a ItemRecord,
}

/// What a save writes for a group flip that is copying, besides what it writes for the group as it
/// is mapped now.
///
/// Becoming repeating: the item's one entry (when it holds a value) goes into the new group
/// table, as the copy writes it. Becoming single: the first entry's values go into the new
/// item-table columns, and an item with more entries is flagged with the others as the old value.
/// The save decides the group's flag either way.
fn flip_write(
    write: &FlipWrite<'_>,
    dual: &mut Vec<(String, SqlValue)>,
    dual_groups: &mut Vec<DualGroup>,
    flags: &mut Vec<Flag>,
    flag_scope: &mut Vec<Uuid>,
) -> Result<(), ListError> {
    let FlipWrite {
        migration,
        spec,
        resolved,
        table_no,
        item,
    } = write;
    let group = migration.old_id;
    let Some(definition) = resolved.group(group) else {
        return Ok(());
    };
    if !flag_scope.contains(&group) {
        flag_scope.push(group);
    }
    let entries = item
        .groups
        .get(&group.to_string())
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let first = entries
        .first()
        .and_then(|entry| entry.get("values"))
        .and_then(Value::as_object);
    let mut columns = Vec::new();
    let mut any = false;
    for field in &spec.fields {
        let Some(known) = definition
            .fields
            .iter()
            .find(|known| known.column.id == field.column)
        else {
            continue;
        };
        let value = first
            .and_then(|values| values.get(&field.column.to_string()))
            .unwrap_or(&Value::Null);
        any |= !value.is_null();
        let (stored, shown) = sql_value(&known.column.kind, value)?;
        if let Some(shown) = shown {
            columns.push((format!("c_{}_shown", field.to), shown));
        }
        columns.push((format!("c_{}", field.to), stored));
    }
    if spec.to_repeating {
        let rows = match first {
            Some(_) if any => vec![GroupRow {
                group,
                id: flip_entry_id(item.id, group),
                parent_entry_id: None,
                pos: 0,
                values: columns,
            }],
            _ => Vec::new(),
        };
        dual_groups.push(DualGroup {
            table: records::group_table(*table_no, spec.group_no),
            rows,
        });
    } else {
        dual.extend(columns);
        if let Some(others) = entries.get(1..).filter(|others| !others.is_empty()) {
            flags.push(Flag {
                item: item.id,
                column: group,
                reason: FlagReason::Unconverted,
                old_value: Some(Value::Array(others.to_vec())),
            });
        }
    }
    Ok(())
}

/// Whether a stored value is empty: null, an empty text or an empty list.
pub(super) fn json_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// What a save writes for fields that are moving out of a repeating group and are copying: the
/// first entry's values go into the new item-table columns, and a value another entry holds that
/// differs from it (and is not empty) flags the field, with those values as the old value. The
/// save decides the field's flag either way.
fn move_out_write(
    write: &FlipWrite<'_>,
    dual: &mut Vec<(String, SqlValue)>,
    flags: &mut Vec<Flag>,
    flag_scope: &mut Vec<Uuid>,
) -> Result<(), ListError> {
    let FlipWrite {
        migration,
        spec,
        resolved,
        item,
        ..
    } = write;
    let entries = item
        .groups
        .get(&migration.old_id.to_string())
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let value_of = |entry: &Value, column: Uuid| {
        entry
            .get("values")
            .and_then(Value::as_object)
            .and_then(|values| values.get(&column.to_string()))
            .cloned()
            .unwrap_or(Value::Null)
    };
    for field in &spec.fields {
        let Some((known, _)) = resolved.field(field.column) else {
            continue;
        };
        let first = entries
            .first()
            .map_or(Value::Null, |entry| value_of(entry, field.column));
        let (stored, shown) = sql_value(&known.column.kind, &first)?;
        if let Some(shown) = shown {
            dual.push((format!("c_{}_shown", field.to), shown));
        }
        dual.push((format!("c_{}", field.to), stored));
        if !flag_scope.contains(&field.column) {
            flag_scope.push(field.column);
        }
        let differing: Vec<Value> = entries
            .iter()
            .skip(1)
            .map(|entry| value_of(entry, field.column))
            .filter(|value| !json_empty(value) && *value != first)
            .collect();
        if !differing.is_empty() {
            flags.push(Flag {
                item: item.id,
                column: field.column,
                reason: FlagReason::Unconverted,
                old_value: Some(Value::Array(differing)),
            });
        }
    }
    Ok(())
}

/// What a save writes for fields that are moving into a repeating group and are copying: the
/// item-level value goes into the new column of the item's first entry, or of a new entry (with
/// the id the copy gives it) when the item has none and a value is not empty.
fn move_in_write(
    group: Uuid,
    spec: &FlipSpec,
    resolved: &ResolvedType,
    item: &ItemRecord,
    group_rows: &mut Vec<GroupRow>,
) -> Result<(), ListError> {
    let mut columns = Vec::new();
    let mut any = false;
    for field in &spec.fields {
        let Some((known, _)) = resolved.field(field.column) else {
            continue;
        };
        // Held by the item, or by a single group (the same table).
        let value =
            item_table_value(resolved, item, &field.column.to_string()).unwrap_or(&Value::Null);
        any |= !json_empty(value);
        let (stored, shown) = sql_value(&known.column.kind, value)?;
        if let Some(shown) = shown {
            columns.push((format!("c_{}_shown", field.to), shown));
        }
        columns.push((format!("c_{}", field.to), stored));
    }
    let first = group_rows
        .iter_mut()
        .filter(|row| row.group == group && row.parent_entry_id.is_none())
        .min_by_key(|row| row.pos);
    match first {
        Some(row) => row.values.extend(columns),
        None if any => group_rows.push(GroupRow {
            group,
            id: flip_entry_id(item.id, group),
            parent_entry_id: None,
            pos: 0,
            values: columns,
        }),
        None => {}
    }
    Ok(())
}

/// The columns of the item level (and of single groups, which live in the item table) that are
/// required or unique.
fn ruled_columns(group: &ResolvedGroup, out: &mut Vec<Uuid>) {
    out.extend(
        group
            .fields
            .iter()
            .filter(|field| field.uses.required || field.uses.unique)
            .map(|field| field.column.id),
    );
    for child in group.groups.iter().filter(|child| !child.repeating) {
        ruled_columns(child, out);
    }
}

/// The columns a save writes for a copying migration, and the old value when it did not convert.
type DualWrite = (Vec<(String, SqlValue)>, Option<Value>);

/// What a save writes into the new column of a migration that is copying: the physical column,
/// the old value converted, and the old value when it does not convert. `None` for a migration
/// this build cannot copy.
fn dual_value(
    migration: &ActiveMigration,
    resolved: &ResolvedType,
    item: &ItemRecord,
) -> Result<Option<DualWrite>, ListError> {
    let rule: ConvertRule =
        serde_json::from_value(migration.rule.clone()).map_err(|_| ListError::Unavailable)?;
    if !super::migrate::copyable(&rule) {
        return Ok(None);
    }
    let Some(kind) = rule.to_kind() else {
        return Ok(None);
    };
    let physical = migration
        .target
        .get("physical")
        .and_then(Value::as_str)
        .ok_or(ListError::Unavailable)?
        .to_owned();
    let old = old_value(&resolved.root, &item.values, &item.groups, migration.old_id)
        .or_else(|| item.values.get(&migration.old_id.to_string()));
    let (value, unconverted) = match old {
        None => (sql_value(kind, &Value::Null)?, None),
        Some(old) => match convert(&rule, old) {
            Converted::Empty => (sql_value(kind, &Value::Null)?, None),
            Converted::Value(converted) => (sql_value(kind, &converted)?, None),
            Converted::Unconvertible => (sql_value(kind, &Value::Null)?, Some(old.clone())),
        },
    };
    let mut columns = Vec::with_capacity(2);
    if let Some(shown) = value.1 {
        columns.push((format!("{physical}_shown"), shown));
    }
    columns.push((physical, value.0));
    Ok(Some((columns, unconverted)))
}

/// The value stored under `column` at the item's level or in a single group's one entry.
fn old_value<'a>(
    group: &ResolvedGroup,
    values: &'a Map<String, Value>,
    groups: &'a Map<String, Value>,
    column: Uuid,
) -> Option<&'a Value> {
    if group.fields.iter().any(|field| field.column.id == column) {
        return values.get(&column.to_string());
    }
    group
        .groups
        .iter()
        .filter(|child| !child.repeating)
        .find_map(|child| {
            let entry = groups
                .get(&child.id.to_string())?
                .as_array()?
                .first()?
                .as_object()?;
            let inner_values = entry.get("values")?.as_object()?;
            let inner_groups = entry.get("groups")?.as_object()?;
            old_value(child, inner_values, inner_groups, column)
        })
}

fn add_fields(
    fields: &[ResolvedField],
    values: &Map<String, Value>,
    map: &ListMap,
    out: &mut Vec<(String, SqlValue)>,
) -> Result<(), ListError> {
    for field in fields {
        let mapping = map
            .columns
            .get(&field.column.id)
            .ok_or(ListError::StructurePending)?;
        let physical = format!("c_{}", mapping.column_no);
        let value = values
            .get(&field.column.id.to_string())
            .unwrap_or(&Value::Null);
        let (stored, shown) = sql_value(&field.column.kind, value)?;
        out.push((physical.clone(), stored));
        if let Some(shown) = shown {
            out.push((format!("{physical}_shown"), shown));
        }
    }
    Ok(())
}

fn add_groups(
    definitions: &[ResolvedGroup],
    groups: &Map<String, Value>,
    map: &ListMap,
    parent_entry: Option<Uuid>,
    parent_values: &mut Vec<(String, SqlValue)>,
    rows: &mut Vec<GroupRow>,
) -> Result<(), ListError> {
    for definition in definitions {
        let entries = groups
            .get(&definition.id.to_string())
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if definition.repeating {
            for (position, entry) in entries.iter().enumerate() {
                let id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .ok_or(ListError::Unavailable)?;
                let values = entry
                    .get("values")
                    .and_then(Value::as_object)
                    .ok_or(ListError::Unavailable)?;
                let nested = entry
                    .get("groups")
                    .and_then(Value::as_object)
                    .ok_or(ListError::Unavailable)?;
                let mut row_values = Vec::new();
                add_fields(&definition.fields, values, map, &mut row_values)?;
                add_groups(
                    &definition.groups,
                    nested,
                    map,
                    Some(id),
                    &mut row_values,
                    rows,
                )?;
                rows.push(GroupRow {
                    group: definition.id,
                    id,
                    parent_entry_id: parent_entry,
                    pos: i32::try_from(position).map_err(|_| ListError::Unavailable)?,
                    values: row_values,
                });
            }
        } else if let Some(entry) = entries.first() {
            let values = entry
                .get("values")
                .and_then(Value::as_object)
                .ok_or(ListError::Unavailable)?;
            let nested = entry
                .get("groups")
                .and_then(Value::as_object)
                .ok_or(ListError::Unavailable)?;
            add_fields(&definition.fields, values, map, parent_values)?;
            add_groups(
                &definition.groups,
                nested,
                map,
                parent_entry,
                parent_values,
                rows,
            )?;
        }
    }
    Ok(())
}

pub(super) fn sql_value(
    kind: &ColumnKind,
    value: &Value,
) -> Result<(SqlValue, Option<SqlValue>), ListError> {
    if value.is_null() {
        return Ok((SqlValue::Null, kind_shown(kind).then_some(SqlValue::Null)));
    }
    let result = match kind {
        ColumnKind::Text { .. } => (SqlValue::Text(string_value(value)?), None),
        ColumnKind::Number { .. } | ColumnKind::Currency { .. } => {
            (SqlValue::Decimal(string_value(value)?), None)
        }
        ColumnKind::Date { time: false } => (SqlValue::Date(string_value(value)?), None),
        ColumnKind::Date { time: true } => (SqlValue::DateTime(string_value(value)?), None),
        ColumnKind::YesNo { .. } => (
            SqlValue::Bool(value.as_bool().ok_or(ListError::Unavailable)?),
            None,
        ),
        ColumnKind::Choice {
            multiple: false, ..
        } => (SqlValue::Text(string_value(value)?), None),
        ColumnKind::Choice { multiple: true, .. } => (SqlValue::TextArray(strings(value)?), None),
        ColumnKind::Person {
            multiple: false, ..
        } => {
            let object = value.as_object().ok_or(ListError::Unavailable)?;
            (
                SqlValue::Uuid(uuid_member(object, "id")?),
                Some(SqlValue::Text(string_member(object, "name")?)),
            )
        }
        ColumnKind::Person { multiple: true, .. } => {
            let people = value.as_array().ok_or(ListError::Unavailable)?;
            let ids = people
                .iter()
                .map(|person| {
                    person
                        .as_object()
                        .ok_or(ListError::Unavailable)
                        .and_then(|person| uuid_member(person, "id"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let names = people
                .iter()
                .map(|person| {
                    person
                        .as_object()
                        .ok_or(ListError::Unavailable)
                        .and_then(|person| string_member(person, "name"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            (
                SqlValue::UuidArray(ids),
                Some(SqlValue::Text(
                    serde_json::to_string(&names).map_err(|_| ListError::Unavailable)?,
                )),
            )
        }
        ColumnKind::Lookup { .. } => {
            let object = value.as_object().ok_or(ListError::Unavailable)?;
            (
                SqlValue::Uuid(uuid_member(object, "id")?),
                Some(SqlValue::Text(string_member(object, "shown")?)),
            )
        }
    };
    Ok(result)
}

fn kind_shown(kind: &ColumnKind) -> bool {
    matches!(kind, ColumnKind::Person { .. } | ColumnKind::Lookup { .. })
}

fn string_value(value: &Value) -> Result<String, ListError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or(ListError::Unavailable)
}

fn strings(value: &Value) -> Result<Vec<String>, ListError> {
    value
        .as_array()
        .ok_or(ListError::Unavailable)?
        .iter()
        .map(string_value)
        .collect()
}

fn uuid_member(object: &Map<String, Value>, key: &str) -> Result<Uuid, ListError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ListError::Unavailable)
}

fn string_member(object: &Map<String, Value>, key: &str) -> Result<String, ListError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(ListError::Unavailable)
}

/// Checks a complete incoming item against its current resolved content type.
///
/// A value that is not sent gets its default, and one sent as null is stored empty, except for
/// Yes/No and hidden fields, which get their default then too. Read-only and removed values are
/// retained, person and lookup display text is stamped from trusted maps, dates and times are
/// normalized, and group entry identifiers are made or checked. The save layer supplies create
/// metadata and physical PostgreSQL mappings.
///
/// # Errors
/// Returns [`ListError::InvalidValue`] naming the field or group that refused the input.
pub fn check_item(
    resolved: &ResolvedType,
    incoming: &ItemInput,
    previous: Option<&ItemRecord>,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
) -> Result<CheckedItem, ListError> {
    let mut item = previous.cloned().unwrap_or_else(|| ItemRecord {
        schema: 1,
        id: Uuid::nil(),
        list: Uuid::nil(),
        content_type: TypeRef {
            id: resolved.id,
            version: resolved.version,
        },
        values: Map::new(),
        groups: Map::new(),
        created: Stamp {
            at: "1970-01-01T00:00:00Z".into(),
            by: Author {
                id: Uuid::nil().to_string(),
                name: String::new(),
            },
        },
        modified: None,
        deleted: None,
        bin_stage: None,
        purged: None,
    });
    let previous_values = previous.map(|record| &record.values);
    check_fields(
        &resolved.root.fields,
        &incoming.values,
        previous_values,
        &mut item.values,
        people,
        targets,
    )?;
    // A field now held in a repeating group keeps no value at the item level: an item that was
    // saved before the field moved there still has one, which is read into the first entry.
    strip_moved_values(&resolved.root, &mut item.values);
    let mut seen = HashSet::new();
    let mut group_counts = HashMap::new();
    let checked_groups = check_groups(
        &resolved.root.groups,
        &incoming.groups,
        previous.map(|record| &record.groups),
        people,
        targets,
        &mut seen,
        &mut group_counts,
    )?;
    for group in &resolved.root.groups {
        if let Some(entries) = checked_groups.get(&group.id.to_string()) {
            item.groups.insert(group.id.to_string(), entries.clone());
        }
    }
    item.content_type = TypeRef {
        id: resolved.id,
        version: resolved.version,
    };
    let changed =
        previous.is_none_or(|before| before.values != item.values || before.groups != item.groups);
    Ok(CheckedItem { item, changed })
}

/// Takes the item-level value out of every column that is a field of a repeating group.
/// (A column the item holds in its own place as well is left alone.)
fn strip_moved_values(root: &ResolvedGroup, values: &mut Map<String, Value>) {
    fn collect(group: &ResolvedGroup, inside: bool, own: &mut HashSet<Uuid>, held: &mut Vec<Uuid>) {
        let inside = inside || group.repeating;
        for field in &group.fields {
            if inside {
                held.push(field.column.id);
            } else {
                own.insert(field.column.id);
            }
        }
        for child in &group.groups {
            collect(child, inside, own, held);
        }
    }
    let (mut own, mut held) = (HashSet::new(), Vec::new());
    collect(root, false, &mut own, &mut held);
    for column in held {
        if !own.contains(&column) {
            values.remove(&column.to_string());
        }
    }
}

fn check_fields(
    fields: &[ResolvedField],
    incoming: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
    out: &mut Map<String, Value>,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
) -> Result<(), ListError> {
    for field in fields {
        let key = field.column.id.to_string();
        let before = previous.and_then(|values| values.get(&key));
        let supplied = incoming.get(&key);
        // Null is a field that the person left empty. Yes/No has no empty state, and nobody can
        // empty a hidden field, so there it is as if there was no value.
        let yes_no = matches!(field.column.kind, ColumnKind::YesNo { .. });
        let (value, can_be_empty) = if field.uses.read_only {
            (before, !field.uses.hidden)
        } else {
            (supplied, !field.uses.hidden && !yes_no)
        };
        let kept = value.filter(|value| can_be_empty || !value.is_null());
        let candidate = kept.cloned().or_else(|| default_value(field));
        let normalized = match candidate {
            Some(value) => check_field_value(field, &value, before, people, targets)?,
            None => Value::Null,
        };
        if field.uses.required && missing(&normalized) {
            return invalid(field.column.id, "A value is required.");
        }
        out.insert(key, normalized);
    }
    Ok(())
}

fn check_field_value(
    field: &ResolvedField,
    value: &Value,
    previous: Option<&Value>,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
) -> Result<Value, ListError> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    if matches!(field.column.kind, ColumnKind::Person { multiple: true, .. }) {
        return check_multiple_people(field.column.id, value, previous, people);
    }
    if let Some(previous) = previous
        && reference_ids(&field.column.kind, value).is_some_and(|ids| {
            reference_ids(&field.column.kind, previous).is_some_and(|before| before == ids)
        })
    {
        return Ok(refresh_reference(
            &field.column.kind,
            previous,
            people,
            targets,
        ));
    }
    check_value(field, value, people, targets)
}

fn check_multiple_people(
    column: Uuid,
    value: &Value,
    previous: Option<&Value>,
    people: &HashMap<Uuid, String>,
) -> Result<Value, ListError> {
    let selected = value
        .as_array()
        .ok_or_else(|| invalid_error(column, "Choose people."))?;
    let previous = previous.and_then(Value::as_array);
    let mut seen = HashSet::new();
    let mut checked = Vec::with_capacity(selected.len());
    for person in selected {
        let id = person_id(column, person)?;
        if !seen.insert(id) {
            return invalid(column, "Choose each person only once.");
        }
        if let Some(before) = previous.and_then(|people| {
            people
                .iter()
                .find(|before| person_id(column, before).ok() == Some(id))
        }) {
            let mut before = before.clone();
            if let Some(name) = people.get(&id)
                && let Some(object) = before.as_object_mut()
            {
                object.insert("name".into(), Value::String(name.clone()));
            }
            checked.push(before);
        } else {
            checked.push(checked_person(column, person, people)?);
        }
    }
    Ok(Value::Array(checked))
}

fn reference_ids(kind: &ColumnKind, value: &Value) -> Option<Vec<Uuid>> {
    let id = |value: &Value| {
        value
            .as_object()?
            .get("id")?
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
    };
    match kind {
        ColumnKind::Person {
            multiple: false, ..
        }
        | ColumnKind::Lookup { .. } => Some(vec![id(value)?]),
        ColumnKind::Person { multiple: true, .. } => {
            value.as_array()?.iter().map(id).collect::<Option<Vec<_>>>()
        }
        _ => None,
    }
}

fn refresh_reference(
    kind: &ColumnKind,
    previous: &Value,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
) -> Value {
    let refresh = |value: &Value, member: &str, names: &HashMap<Uuid, String>| {
        let mut value = value.clone();
        if let Some(object) = value.as_object_mut()
            && let Some(id) = object
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
            && let Some(name) = names.get(&id)
        {
            object.insert(member.into(), Value::String(name.clone()));
        }
        value
    };
    match kind {
        ColumnKind::Person {
            multiple: false, ..
        } => refresh(previous, "name", people),
        ColumnKind::Person { multiple: true, .. } => Value::Array(
            previous
                .as_array()
                .into_iter()
                .flatten()
                .map(|person| refresh(person, "name", people))
                .collect(),
        ),
        ColumnKind::Lookup { .. } => refresh(previous, "shown", targets),
        _ => previous.clone(),
    }
}

fn default_value(field: &ResolvedField) -> Option<Value> {
    field.uses.default.clone().or(match field.column.kind {
        ColumnKind::YesNo { default } => Some(Value::Bool(default)),
        _ => None,
    })
}

fn check_value(
    field: &ResolvedField,
    value: &Value,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
) -> Result<Value, ListError> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let column = field.column.id;
    match &field.column.kind {
        ColumnKind::Person { multiple, .. } => {
            if *multiple {
                let selected = value
                    .as_array()
                    .ok_or_else(|| invalid_error(column, "Choose people."))?;
                let checked = selected
                    .iter()
                    .map(|person| checked_person(column, person, people))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut seen = HashSet::new();
                if checked.iter().any(|person| {
                    person
                        .get("id")
                        .and_then(Value::as_str)
                        .is_none_or(|id| !seen.insert(id))
                }) {
                    return invalid(column, "Choose each person only once.");
                }
                Ok(Value::Array(checked))
            } else {
                checked_person(column, value, people)
            }
        }
        ColumnKind::Lookup { list, .. } => {
            let object = value
                .as_object()
                .ok_or_else(|| invalid_error(column, "Choose an item."))?;
            let item = object
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| invalid_error(column, "Choose an item."))?;
            let supplied_list = object
                .get("list")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            if supplied_list != Some(*list) {
                return invalid(column, "Choose an item from the lookup list.");
            }
            let shown = targets
                .get(&item)
                .ok_or_else(|| invalid_error(column, "Choose a readable item."))?;
            Ok(json!({ "id": item, "list": list, "shown": shown }))
        }
        kind => check_plain(kind, value).map_err(|reason| invalid_error(column, reason)),
    }
}

fn checked_person(
    column: Uuid,
    value: &Value,
    people: &HashMap<Uuid, String>,
) -> Result<Value, ListError> {
    let id = person_id(column, value)?;
    let name = people
        .get(&id)
        .ok_or_else(|| invalid_error(column, "Choose a known person."))?;
    Ok(json!({ "id": id, "name": name }))
}

fn person_id(column: Uuid, value: &Value) -> Result<Uuid, ListError> {
    value
        .as_object()
        .and_then(|object| object.get("id"))
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| invalid_error(column, "Choose a person."))
}

fn check_groups(
    definitions: &[ResolvedGroup],
    incoming: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
    seen: &mut HashSet<Uuid>,
    counts: &mut HashMap<Uuid, usize>,
) -> Result<Map<String, Value>, ListError> {
    let mut out = Map::new();
    for definition in definitions {
        let key = definition.id.to_string();
        let before_entries = previous
            .and_then(|groups| groups.get(&key))
            .and_then(Value::as_array);
        let supplied = incoming
            .get(&key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let entries = if !definition.repeating && supplied.is_empty() {
            vec![json!({ "id": null, "values": {}, "groups": {} })]
        } else {
            supplied
        };
        let limit = if definition.repeating {
            MAX_GROUP_ENTRIES
        } else {
            1
        };
        let total = if definition.repeating {
            let total = counts.entry(definition.id).or_default();
            *total = total.saturating_add(entries.len());
            *total
        } else {
            entries.len()
        };
        if total > limit {
            return invalid(
                definition.id,
                if definition.repeating {
                    "A repeating group may have at most 1,000 entries."
                } else {
                    "A single group may have only one entry."
                },
            );
        }
        let mut checked_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            checked_entries.push(check_entry(
                definition,
                &entry,
                before_entries,
                people,
                targets,
                seen,
                counts,
            )?);
        }
        out.insert(key, Value::Array(checked_entries));
    }
    Ok(out)
}

fn check_entry(
    definition: &ResolvedGroup,
    incoming: &Value,
    previous: Option<&Vec<Value>>,
    people: &HashMap<Uuid, String>,
    targets: &HashMap<Uuid, String>,
    seen: &mut HashSet<Uuid>,
    counts: &mut HashMap<Uuid, usize>,
) -> Result<Value, ListError> {
    let object = incoming
        .as_object()
        .ok_or_else(|| invalid_error(definition.id, "A group entry must be an object."))?;
    let previous_single_id = (!definition.repeating)
        .then(|| previous.and_then(|entries| entries.first()))
        .flatten()
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    let entry_id = match object.get("id") {
        None | Some(Value::Null) => previous_single_id.unwrap_or_else(Uuid::new_v4),
        Some(Value::String(id)) => Uuid::parse_str(id)
            .map_err(|_| invalid_error(definition.id, "A group entry id must be a UUID."))?,
        Some(_) => return invalid(definition.id, "A group entry id must be a UUID."),
    };
    if !seen.insert(entry_id) {
        return invalid(definition.id, "A group entry id is used more than once.");
    }
    let before = previous.and_then(|entries| {
        entries.iter().find(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(entry_id)
        })
    });
    let incoming_values = object
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let incoming_groups = object
        .get("groups")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let before_values = before
        .and_then(|entry| entry.get("values"))
        .and_then(Value::as_object);
    let before_groups = before
        .and_then(|entry| entry.get("groups"))
        .and_then(Value::as_object);
    let mut values = before_values.cloned().unwrap_or_default();
    check_fields(
        &definition.fields,
        &incoming_values,
        before_values,
        &mut values,
        people,
        targets,
    )?;
    let mut groups = before_groups.cloned().unwrap_or_default();
    let checked_groups = check_groups(
        &definition.groups,
        &incoming_groups,
        before_groups,
        people,
        targets,
        seen,
        counts,
    )?;
    for nested in &definition.groups {
        if let Some(entries) = checked_groups.get(&nested.id.to_string()) {
            groups.insert(nested.id.to_string(), entries.clone());
        }
    }
    Ok(json!({ "id": entry_id, "values": values, "groups": groups }))
}

fn invalid<T>(column: Uuid, reason: impl Into<String>) -> Result<T, ListError> {
    Err(invalid_error(column, reason))
}

fn invalid_error(column: Uuid, reason: impl Into<String>) -> ListError {
    ListError::InvalidValue {
        column,
        reason: reason.into(),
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
        Author, Choice, ColumnKind, ColumnRecord, Decimal, FieldUse, ItemRecord, Level, Stamp,
        TypeRef,
    };
    use serde_json::{Map, Value, json};
    use uuid::Uuid;

    use super::{ItemInput, check_item, rows_for_record};
    use crate::lists::{ListError, ResolvedField, ResolvedGroup, ResolvedType};
    use records::ListMap;

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    fn stamp() -> Stamp {
        Stamp {
            at: "2026-01-15T07:30:00Z".into(),
            by: Author {
                id: id(900).to_string(),
                name: "Ann Tester".into(),
            },
        }
    }

    fn field(value: u128, kind: ColumnKind) -> ResolvedField {
        let column = id(value);
        ResolvedField {
            column: ColumnRecord {
                schema: 1,
                id: column,
                level: Level::Org,
                name: format!("Field {value}"),
                description: String::new(),
                group: String::new(),
                kind,
                created: stamp(),
                changed: None,
                replaced_by: None,
            },
            uses: FieldUse {
                column,
                required: false,
                hidden: false,
                default: None,
                read_only: false,
                indexed: false,
                unique: false,
            },
        }
    }

    fn group(
        value: u128,
        repeating: bool,
        fields: Vec<ResolvedField>,
        groups: Vec<ResolvedGroup>,
    ) -> ResolvedGroup {
        ResolvedGroup {
            id: id(value),
            name: format!("Group {value}"),
            repeating,
            fields,
            groups,
        }
    }

    fn resolved(fields: Vec<ResolvedField>, groups: Vec<ResolvedGroup>) -> ResolvedType {
        ResolvedType {
            id: id(1),
            version: 7,
            chain: vec![(id(1), 7)],
            replaced: Vec::new(),
            root: group(1, false, fields, groups),
        }
    }

    fn input(values: Value, groups: Value) -> ItemInput {
        serde_json::from_value(json!({ "values": values, "groups": groups })).expect("item input")
    }

    fn checked(resolved: &ResolvedType, input: ItemInput) -> ItemRecord {
        check_item(resolved, &input, None, &HashMap::new(), &HashMap::new())
            .expect("valid item")
            .item
    }

    #[test]
    fn a_resolved_field_without_a_physical_map_is_structure_pending() {
        let resolved = resolved(
            vec![field(
                10,
                ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
            )],
            Vec::new(),
        );
        let item = checked(
            &resolved,
            input(json!({ (id(10).to_string()): "kept" }), json!({})),
        );
        let map = ListMap {
            list: item.list,
            table_no: 17,
            next_column: 1,
            next_group: 1,
            structure_pending: true,
            item_exists: true,
            columns: HashMap::new(),
            groups: HashMap::new(),
            rules: Vec::new(),
            refill_pending: false,
            flips: Vec::new(),
            moves: Vec::new(),
        };

        assert!(matches!(
            rows_for_record(&resolved, &map, &item, &[]),
            Err(ListError::StructurePending)
        ));
    }

    fn invalid(resolved: &ResolvedType, input: ItemInput, column: Uuid) {
        assert!(matches!(
            check_item(resolved, &input, None, &HashMap::new(), &HashMap::new()),
            Err(ListError::InvalidValue { column: found, .. }) if found == column
        ));
    }

    fn previous(values: Value, groups: Value) -> ItemRecord {
        ItemRecord {
            schema: 1,
            id: id(800),
            list: id(801),
            content_type: TypeRef {
                id: id(1),
                version: 6,
            },
            values: values.as_object().cloned().expect("values object"),
            groups: groups.as_object().cloned().expect("groups object"),
            created: stamp(),
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }

    #[test]
    fn good_text_value_is_kept() {
        let column = id(10);
        let resolved = resolved(
            vec![field(
                10,
                ColumnKind::Text {
                    multiline: false,
                    max_length: 5,
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): "chair" }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], "chair");
    }

    #[test]
    fn text_over_max_is_refused() {
        let column = id(10);
        let resolved = resolved(
            vec![field(
                10,
                ColumnKind::Text {
                    multiline: false,
                    max_length: 5,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "chairs" }), json!({})),
            column,
        );
    }

    #[test]
    fn nul_text_is_refused_before_git() {
        let text = id(10);
        let choice = id(11);
        let resolved = resolved(
            vec![
                field(
                    10,
                    ColumnKind::Text {
                        multiline: true,
                        max_length: 255,
                    },
                ),
                field(
                    11,
                    ColumnKind::Choice {
                        choices: vec![Choice {
                            value: "bad\0choice".into(),
                            colour: None,
                        }],
                        multiple: false,
                    },
                ),
            ],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (text.to_string()): "bad\0text" }), json!({})),
            text,
        );
        invalid(
            &resolved,
            input(
                json!({ (text.to_string()): "good", (choice.to_string()): "bad\0choice" }),
                json!({}),
            ),
            choice,
        );
    }

    #[test]
    fn good_number_decimal_string_is_kept() {
        let column = id(11);
        let resolved = resolved(
            vec![field(
                11,
                ColumnKind::Number {
                    decimals: Some(2),
                    min: Some("-20".parse::<Decimal>().expect("minimum")),
                    max: Some("20".parse::<Decimal>().expect("maximum")),
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): "-12.50" }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], "-12.50");
    }

    #[test]
    fn json_number_is_accepted() {
        let column = id(11);
        let resolved = resolved(
            vec![field(
                11,
                ColumnKind::Number {
                    decimals: None,
                    min: None,
                    max: None,
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): 12.5 }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], "12.5");
    }

    #[test]
    fn json_number_with_exponent_is_accepted() {
        let column = id(11);
        let resolved = resolved(
            vec![field(
                11,
                ColumnKind::Number {
                    decimals: None,
                    min: None,
                    max: None,
                },
            )],
            Vec::new(),
        );
        let value = serde_json::from_str::<Value>("1e20").expect("JSON number");

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): value }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], "100000000000000000000");
    }

    #[test]
    fn decimal_string_is_accepted() {
        let column = id(11);
        let resolved = resolved(
            vec![field(
                11,
                ColumnKind::Number {
                    decimals: Some(4),
                    min: None,
                    max: None,
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(
                json!({ (column.to_string()): "12345678901234.5678" }),
                json!({}),
            ),
        );

        assert_eq!(item.values[&column.to_string()], "12345678901234.5678");
    }

    #[test]
    fn minus_zero_is_stored_as_zero() {
        let number = id(11);
        let money = id(12);
        let resolved = resolved(
            vec![
                field(
                    11,
                    ColumnKind::Number {
                        decimals: None,
                        min: None,
                        max: None,
                    },
                ),
                field(
                    12,
                    ColumnKind::Currency {
                        code: "USD".into(),
                        decimals: 2,
                    },
                ),
            ],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(
                json!({ (number.to_string()): -0.0, (money.to_string()): "-0" }),
                json!({}),
            ),
        );

        assert_eq!(item.values[&number.to_string()], "0");
        assert_eq!(item.values[&money.to_string()], "0.00");
    }

    #[test]
    fn eleven_places_without_decimals_is_refused() {
        let column = id(11);
        let resolved = resolved(
            vec![field(
                11,
                ColumnKind::Number {
                    decimals: None,
                    min: None,
                    max: None,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "0.12345678901" }), json!({})),
            column,
        );
    }

    #[test]
    fn unbounded_number_fraction_limit_is_enforced() {
        let free = id(12);
        let resolved = resolved(
            vec![field(
                12,
                ColumnKind::Number {
                    decimals: None,
                    min: None,
                    max: None,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (free.to_string()): "0.12345678901" }), json!({})),
            free,
        );
    }

    #[test]
    fn decimal_strings_are_canonical_for_the_column() {
        let fixed = id(11);
        let free = id(12);
        let money = id(13);
        let resolved = resolved(
            vec![
                field(
                    11,
                    ColumnKind::Number {
                        decimals: Some(2),
                        min: None,
                        max: None,
                    },
                ),
                field(
                    12,
                    ColumnKind::Number {
                        decimals: None,
                        min: None,
                        max: None,
                    },
                ),
                field(
                    13,
                    ColumnKind::Currency {
                        code: "USD".into(),
                        decimals: 2,
                    },
                ),
            ],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(
                json!({
                    (fixed.to_string()): "+005.",
                    (free.to_string()): "0005.000",
                    (money.to_string()): ".5"
                }),
                json!({}),
            ),
        );

        assert_eq!(item.values[&fixed.to_string()], "5.00");
        assert_eq!(item.values[&free.to_string()], "5");
        assert_eq!(item.values[&money.to_string()], "0.50");
    }

    #[test]
    fn good_currency_decimal_string_is_kept() {
        let column = id(12);
        let resolved = resolved(
            vec![field(
                12,
                ColumnKind::Currency {
                    code: "USD".into(),
                    decimals: 4,
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(
                json!({ (column.to_string()): "999999999999999.1234" }),
                json!({}),
            ),
        );

        assert_eq!(item.values[&column.to_string()], "999999999999999.1234");
    }

    #[test]
    fn currency_with_five_decimals_is_refused() {
        let column = id(12);
        let resolved = resolved(
            vec![field(
                12,
                ColumnKind::Currency {
                    code: "USD".into(),
                    decimals: 4,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "1.23456" }), json!({})),
            column,
        );
    }

    #[test]
    fn ten_to_the_sixteenth_currency_is_refused() {
        let column = id(12);
        let resolved = resolved(
            vec![field(
                12,
                ColumnKind::Currency {
                    code: "USD".into(),
                    decimals: 2,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(
                json!({ (column.to_string()): "10000000000000000" }),
                json!({}),
            ),
            column,
        );
    }

    #[test]
    fn good_date_is_kept() {
        let column = id(13);
        let resolved = resolved(
            vec![field(13, ColumnKind::Date { time: false })],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): "2026-02-28" }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], "2026-02-28");
    }

    #[test]
    fn february_thirtieth_is_refused() {
        let column = id(13);
        let resolved = resolved(
            vec![field(13, ColumnKind::Date { time: false })],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "2026-02-30" }), json!({})),
            column,
        );
    }

    #[test]
    fn year_zero_is_refused() {
        let date = id(13);
        let date_time = id(14);
        let resolved = resolved(
            vec![
                field(13, ColumnKind::Date { time: false }),
                field(14, ColumnKind::Date { time: true }),
            ],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (date.to_string()): "0000-01-01" }), json!({})),
            date,
        );
        invalid(
            &resolved,
            input(
                json!({ (date.to_string()): "2026-01-01", (date_time.to_string()): "0000-01-01T00:00:00Z" }),
                json!({}),
            ),
            date_time,
        );
    }

    #[test]
    fn date_times_that_overflow_utc_are_refused() {
        let column = id(14);
        let resolved = resolved(vec![field(14, ColumnKind::Date { time: true })], Vec::new());

        for value in ["9999-12-31T23:59:59-14:00", "0001-01-01T00:00:00+14:00"] {
            invalid(
                &resolved,
                input(json!({ (column.to_string()): value }), json!({})),
                column,
            );
        }
    }

    #[test]
    fn date_time_is_normalized_to_utc_and_equal_instants_match() {
        let column = id(14);
        let resolved = resolved(vec![field(14, ColumnKind::Date { time: true })], Vec::new());
        let first = checked(
            &resolved,
            input(
                json!({ (column.to_string()): "2026-01-15T03:30:00-04:00" }),
                json!({}),
            ),
        );
        let second = check_item(
            &resolved,
            &input(
                json!({ (column.to_string()): "2026-01-15T07:30:00.000Z" }),
                json!({}),
            ),
            Some(&first),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("same instant");

        assert_eq!(first.values[&column.to_string()], "2026-01-15T07:30:00Z");
        assert_eq!(second.item.values, first.values);
        assert!(!second.changed);
    }

    #[test]
    fn bad_date_time_is_refused() {
        let column = id(14);
        let resolved = resolved(vec![field(14, ColumnKind::Date { time: true })], Vec::new());

        invalid(
            &resolved,
            input(
                json!({ (column.to_string()): "2026-01-15 07:30" }),
                json!({}),
            ),
            column,
        );
    }

    #[test]
    fn date_time_is_truncated_to_whole_seconds() {
        let column = id(14);
        let resolved = resolved(vec![field(14, ColumnKind::Date { time: true })], Vec::new());

        let item = checked(
            &resolved,
            input(
                json!({ (column.to_string()): "2026-01-15T07:30:00.999999999Z" }),
                json!({}),
            ),
        );

        assert_eq!(item.values[&column.to_string()], "2026-01-15T07:30:00Z");
    }

    #[test]
    fn good_yes_no_is_kept() {
        let column = id(15);
        let resolved = resolved(
            vec![field(15, ColumnKind::YesNo { default: false })],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(json!({ (column.to_string()): true }), json!({})),
        );

        assert_eq!(item.values[&column.to_string()], true);
    }

    #[test]
    fn non_boolean_yes_no_is_refused() {
        let column = id(15);
        let resolved = resolved(
            vec![field(15, ColumnKind::YesNo { default: false })],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "yes" }), json!({})),
            column,
        );
    }

    #[test]
    fn good_choice_is_kept() {
        let column = id(16);
        let resolved = resolved(
            vec![field(
                16,
                ColumnKind::Choice {
                    choices: vec![
                        Choice {
                            value: "Draft".into(),
                            colour: None,
                        },
                        Choice {
                            value: "Ordered".into(),
                            colour: None,
                        },
                    ],
                    multiple: true,
                },
            )],
            Vec::new(),
        );

        let item = checked(
            &resolved,
            input(
                json!({ (column.to_string()): ["Draft", "Ordered"] }),
                json!({}),
            ),
        );

        assert_eq!(
            item.values[&column.to_string()],
            json!(["Draft", "Ordered"])
        );
    }

    #[test]
    fn unknown_choice_is_refused() {
        let column = id(16);
        let resolved = resolved(
            vec![field(
                16,
                ColumnKind::Choice {
                    choices: vec![Choice {
                        value: "Draft".into(),
                        colour: None,
                    }],
                    multiple: false,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(json!({ (column.to_string()): "Ordered" }), json!({})),
            column,
        );
    }

    #[test]
    fn duplicate_multi_choice_is_refused() {
        let column = id(16);
        let resolved = resolved(
            vec![field(
                16,
                ColumnKind::Choice {
                    choices: vec![Choice {
                        value: "Draft".into(),
                        colour: None,
                    }],
                    multiple: true,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(
                json!({ (column.to_string()): ["Draft", "Draft"] }),
                json!({}),
            ),
            column,
        );
    }

    #[test]
    fn good_person_is_stamped_from_accounts() {
        let column = id(17);
        let person = id(300);
        let resolved = resolved(
            vec![field(
                17,
                ColumnKind::Person {
                    multiple: false,
                    groups: false,
                },
            )],
            Vec::new(),
        );
        let people = HashMap::from([(person, "Ann Tester".to_owned())]);

        let checked = check_item(
            &resolved,
            &input(
                json!({ (column.to_string()): { "id": person, "name": "Forged" } }),
                json!({}),
            ),
            None,
            &people,
            &HashMap::new(),
        )
        .expect("known person");

        assert_eq!(
            checked.item.values[&column.to_string()],
            json!({ "id": person, "name": "Ann Tester" })
        );
    }

    #[test]
    fn unknown_person_is_refused() {
        let column = id(17);
        let resolved = resolved(
            vec![field(
                17,
                ColumnKind::Person {
                    multiple: false,
                    groups: false,
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(
                json!({ (column.to_string()): { "id": id(300) } }),
                json!({}),
            ),
            column,
        );
    }

    #[test]
    fn duplicate_multi_person_is_refused() {
        let column = id(17);
        let person = id(701);
        let resolved = resolved(
            vec![field(
                17,
                ColumnKind::Person {
                    multiple: true,
                    groups: false,
                },
            )],
            Vec::new(),
        );
        let people = HashMap::from([(person, "Ann".to_owned())]);
        let input = input(
            json!({ (column.to_string()): [{ "id": person }, { "id": person }] }),
            json!({}),
        );

        assert!(matches!(
            check_item(&resolved, &input, None, &people, &HashMap::new()),
            Err(ListError::InvalidValue { column: found, .. }) if found == column
        ));
    }

    #[test]
    fn unchanged_person_and_lookup_keep_previous_stamps() {
        let person_column = id(17);
        let lookup_column = id(18);
        let person = id(701);
        let target_list = id(702);
        let target = id(703);
        let resolved = resolved(
            vec![
                field(
                    17,
                    ColumnKind::Person {
                        multiple: false,
                        groups: false,
                    },
                ),
                field(
                    18,
                    ColumnKind::Lookup {
                        list: target_list,
                        shown: id(704),
                    },
                ),
            ],
            Vec::new(),
        );
        let previous = previous(
            json!({
                (person_column.to_string()): { "id": person, "name": "Disabled person" },
                (lookup_column.to_string()): { "id": target, "list": target_list, "shown": "Old target" }
            }),
            json!({}),
        );
        let input = input(
            json!({
                (person_column.to_string()): { "id": person, "name": "Spoofed" },
                (lookup_column.to_string()): { "id": target, "list": target_list, "shown": "Spoofed" }
            }),
            json!({}),
        );

        let checked = check_item(
            &resolved,
            &input,
            Some(&previous),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("unchanged references");

        assert_eq!(
            checked.item.values[&person_column.to_string()]["name"],
            "Disabled person"
        );
        assert_eq!(
            checked.item.values[&lookup_column.to_string()]["shown"],
            "Old target"
        );
        assert!(!checked.changed);
    }

    #[test]
    fn changed_multi_person_keeps_a_previous_disabled_person() {
        let column = id(17);
        let disabled = id(701);
        let active = id(702);
        let resolved = resolved(
            vec![field(
                17,
                ColumnKind::Person {
                    multiple: true,
                    groups: false,
                },
            )],
            Vec::new(),
        );
        let previous = previous(
            json!({ (column.to_string()): [{ "id": disabled, "name": "Disabled" }] }),
            json!({}),
        );
        let input = input(
            json!({ (column.to_string()): [
                { "id": active, "name": "Forged" },
                { "id": disabled, "name": "Also forged" }
            ] }),
            json!({}),
        );
        let people = HashMap::from([(active, "Active".to_owned())]);

        let checked = check_item(&resolved, &input, Some(&previous), &people, &HashMap::new())
            .expect("known and kept people");

        assert_eq!(
            checked.item.values[&column.to_string()],
            json!([
                { "id": active, "name": "Active" },
                { "id": disabled, "name": "Disabled" }
            ])
        );
    }

    #[test]
    fn good_lookup_is_stamped_from_target_row() {
        let column = id(18);
        let target_list = id(400);
        let target = id(401);
        let resolved = resolved(
            vec![field(
                18,
                ColumnKind::Lookup {
                    list: target_list,
                    shown: id(402),
                },
            )],
            Vec::new(),
        );
        let targets = HashMap::from([(target, "Chair".to_owned())]);

        let checked = check_item(
            &resolved,
            &input(
                json!({ (column.to_string()): { "id": target, "list": target_list, "shown": "Forged" } }),
                json!({}),
            ),
            None,
            &HashMap::new(),
            &targets,
        )
        .expect("readable target");

        assert_eq!(
            checked.item.values[&column.to_string()],
            json!({ "id": target, "list": target_list, "shown": "Chair" })
        );
    }

    #[test]
    fn unknown_lookup_is_refused() {
        let column = id(18);
        let target_list = id(400);
        let resolved = resolved(
            vec![field(
                18,
                ColumnKind::Lookup {
                    list: target_list,
                    shown: id(402),
                },
            )],
            Vec::new(),
        );

        invalid(
            &resolved,
            input(
                json!({ (column.to_string()): { "id": id(401), "list": target_list } }),
                json!({}),
            ),
            column,
        );
    }

    #[test]
    fn required_missing_is_refused() {
        let column = id(20);
        let mut required = field(
            20,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        );
        required.uses.required = true;
        let resolved = resolved(vec![required], Vec::new());

        invalid(&resolved, input(json!({}), json!({})), column);
    }

    #[test]
    fn defaults_fill_missing_values() {
        let text_column = id(21);
        let bool_column = id(22);
        let mut text = field(
            21,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        );
        text.uses.default = Some(json!("New"));
        let resolved = resolved(
            vec![text, field(22, ColumnKind::YesNo { default: true })],
            Vec::new(),
        );

        let item = checked(&resolved, input(json!({}), json!({})));

        assert_eq!(item.values[&text_column.to_string()], "New");
        assert_eq!(item.values[&bool_column.to_string()], true);
    }

    #[test]
    fn an_emptied_field_stays_empty_though_it_has_a_default() {
        let (text_column, bool_column, locked_column) = (id(21), id(22), id(23));
        let text_kind = ColumnKind::Text {
            multiline: false,
            max_length: 255,
        };
        let mut text = field(21, text_kind.clone());
        text.uses.default = Some(json!("New"));
        let mut locked = field(23, text_kind);
        locked.uses.default = Some(json!("Fixed"));
        locked.uses.read_only = true;
        let fields = vec![text, field(22, ColumnKind::YesNo { default: true }), locked];
        let lines = id(30);
        let resolved = resolved(fields.clone(), vec![group(30, true, fields, Vec::new())]);
        let emptied = json!({
            (text_column.to_string()): null,
            (bool_column.to_string()): null,
            (locked_column.to_string()): null
        });
        let expected = json!({
            (text_column.to_string()): null,
            (bool_column.to_string()): true,
            (locked_column.to_string()): "Fixed"
        });
        let sent = || {
            input(
                emptied.clone(),
                json!({ (lines.to_string()): [{ "id": id(500), "values": emptied, "groups": {} }] }),
            )
        };
        let holds = |item: &ItemRecord| {
            assert_eq!(Value::Object(item.values.clone()), expected);
            assert_eq!(item.groups[&lines.to_string()][0]["values"], expected);
        };

        holds(&checked(&resolved, sent()));

        // The same on an item that held values, where nothing sent means the default as before.
        let full = checked(
            &resolved,
            input(
                json!({}),
                json!({ (lines.to_string()): [{ "id": id(500), "values": {}, "groups": {} }] }),
            ),
        );
        assert_eq!(full.values[&text_column.to_string()], "New");
        let people = HashMap::new();
        let saved = check_item(&resolved, &sent(), Some(&full), &people, &people).unwrap();
        assert!(saved.changed);
        holds(&saved.item);
    }

    #[test]
    fn an_emptied_required_field_is_refused_though_it_has_a_default() {
        let column = id(20);
        let mut required = field(
            20,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        );
        required.uses.required = true;
        required.uses.default = Some(json!("New"));
        let resolved = resolved(vec![required], Vec::new());

        let item = checked(&resolved, input(json!({}), json!({})));
        assert_eq!(item.values[&column.to_string()], "New");
        invalid(
            &resolved,
            input(json!({ (column.to_string()): null }), json!({})),
            column,
        );
    }

    /// The kinds one after the other, each way its settings change how a value is read. A new kind
    /// doesn't compile until it has its place here.
    fn kind_after(kind: Option<&ColumnKind>) -> Option<ColumnKind> {
        let choice = |multiple| ColumnKind::Choice {
            choices: vec![Choice {
                value: "New".into(),
                colour: None,
            }],
            multiple,
        };
        let person = |multiple| ColumnKind::Person {
            multiple,
            groups: false,
        };
        Some(match kind {
            None => ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            Some(ColumnKind::Text { .. }) => ColumnKind::Number {
                decimals: Some(2),
                min: None,
                max: None,
            },
            Some(ColumnKind::Number { .. }) => ColumnKind::Currency {
                code: "EUR".into(),
                decimals: 2,
            },
            Some(ColumnKind::Currency { .. }) => ColumnKind::Date { time: false },
            Some(ColumnKind::Date { time: false }) => ColumnKind::Date { time: true },
            Some(ColumnKind::Date { time: true }) => ColumnKind::YesNo { default: true },
            Some(ColumnKind::YesNo { .. }) => choice(false),
            Some(ColumnKind::Choice {
                multiple: false, ..
            }) => choice(true),
            Some(ColumnKind::Choice { multiple: true, .. }) => person(false),
            Some(ColumnKind::Person {
                multiple: false, ..
            }) => person(true),
            Some(ColumnKind::Person { multiple: true, .. }) => ColumnKind::Lookup {
                list: id(700),
                shown: id(701),
            },
            Some(ColumnKind::Lookup { .. }) => return None,
        })
    }

    #[test]
    fn a_field_of_any_kind_can_be_empty() {
        let (column, lines) = (id(21).to_string(), id(30).to_string());
        let people = HashMap::new();
        let mut refused = Vec::new();
        let mut next = kind_after(None);
        while let Some(kind) = next {
            for read_only in [false, true] {
                let mut only = field(21, kind.clone());
                only.uses.read_only = read_only;
                let resolved = resolved(
                    vec![only.clone()],
                    vec![group(30, true, vec![only], Vec::new())],
                );
                let values = json!({ (column.as_str()): null });
                let groups = json!({ (lines.as_str()): [
                    { "id": id(500), "values": values, "groups": {} }
                ] });
                let before = previous(values.clone(), groups.clone());
                for stored in [None, Some(&before)] {
                    let case = format!("{kind:?}, read-only {read_only}, {}", stored.is_some());
                    let sent = input(values.clone(), groups.clone());
                    let Ok(saved) = check_item(&resolved, &sent, stored, &people, &people) else {
                        refused.push(case);
                        continue;
                    };
                    // Yes/No has no empty state. A read-only field keeps what it holds.
                    let yes_no = matches!(kind, ColumnKind::YesNo { .. });
                    let expected = if yes_no && !(read_only && stored.is_some()) {
                        json!(true)
                    } else {
                        Value::Null
                    };
                    let entry = &saved.item.groups[&lines][0]["values"];
                    assert_eq!(saved.item.values[&column], expected, "{case}");
                    assert_eq!(entry[&column], expected, "{case}");
                }
            }
            next = kind_after(Some(&kind));
        }
        assert!(refused.is_empty(), "{refused:#?}");
    }

    /// Nobody can empty a hidden field, so a null in one is not a person's choice.
    #[test]
    fn a_null_in_a_hidden_field_gets_the_default() {
        let text = ColumnKind::Text {
            multiline: false,
            max_length: 255,
        };
        let mut hidden = field(21, text.clone());
        hidden.uses.hidden = true;
        hidden.uses.required = true;
        hidden.uses.default = Some(json!("New"));
        let mut locked = field(22, text.clone());
        locked.uses = hidden.uses.clone();
        locked.uses.column = id(22);
        locked.uses.read_only = true;
        let fields = vec![hidden, locked];
        let lines = id(30);
        let of = |fields: &[ResolvedField]| {
            resolved(
                fields.to_vec(),
                vec![group(30, true, fields.to_vec(), Vec::new())],
            )
        };
        let empty = json!({ (id(21).to_string()): null, (id(22).to_string()): null });
        let filled = json!({ (id(21).to_string()): "New", (id(22).to_string()): "New" });
        let sent = || {
            input(
                empty.clone(),
                json!({ (lines.to_string()): [{ "id": id(500), "values": empty, "groups": {} }] }),
            )
        };
        // Saved before the fields were hidden, required and had a default.
        let before = checked(&of(&[field(21, text.clone()), field(22, text)]), sent());
        assert_eq!(Value::Object(before.values.clone()), empty);

        let people = HashMap::new();
        for previous in [None, Some(&before)] {
            let saved = check_item(&of(&fields), &sent(), previous, &people, &people)
                .unwrap()
                .item;
            assert_eq!(Value::Object(saved.values), filled);
            assert_eq!(saved.groups[&lines.to_string()][0]["values"], filled);
        }
    }

    #[test]
    fn read_only_keeps_previous() {
        let column = id(23);
        let mut read_only = field(
            23,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        );
        read_only.uses.read_only = true;
        let resolved = resolved(vec![read_only], Vec::new());
        let previous = previous(json!({ (column.to_string()): "Original" }), json!({}));

        let checked = check_item(
            &resolved,
            &input(json!({ (column.to_string()): "Changed" }), json!({})),
            Some(&previous),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("read-only value");

        assert_eq!(checked.item.values[&column.to_string()], "Original");
        assert!(!checked.changed);
    }

    #[test]
    fn read_only_lookup_with_default_keeps_previous() {
        let column = id(23);
        let target_list = id(230);
        let previous_target = id(231);
        let mut read_only = field(
            23,
            ColumnKind::Lookup {
                list: target_list,
                shown: id(232),
            },
        );
        read_only.uses.read_only = true;
        read_only.uses.default = Some(json!({
            "id": id(233), "list": target_list, "shown": "Default"
        }));
        let resolved = resolved(vec![read_only], Vec::new());
        let old = json!({
            "id": previous_target, "list": target_list, "shown": "Previous"
        });
        let previous = previous(json!({ (column.to_string()): old }), json!({}));

        let checked = check_item(
            &resolved,
            &input(json!({}), json!({})),
            Some(&previous),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("read-only lookup value");

        assert_eq!(checked.item.values[&column.to_string()], old);
        assert!(!checked.changed);
    }

    #[test]
    fn item_keeps_values_of_removed_columns() {
        let live = id(24);
        let removed = id(25);
        let resolved = resolved(
            vec![field(
                24,
                ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
            )],
            Vec::new(),
        );
        let previous = previous(
            json!({ (live.to_string()): "Before", (removed.to_string()): "Keep me" }),
            json!({}),
        );

        let checked = check_item(
            &resolved,
            &input(json!({ (live.to_string()): "After" }), json!({})),
            Some(&previous),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("removed value is carried");

        assert_eq!(checked.item.values[&live.to_string()], "After");
        assert_eq!(checked.item.values[&removed.to_string()], "Keep me");
    }

    #[test]
    fn new_entries_get_ids_and_duplicates_are_refused() {
        let group_id = id(30);
        let column = id(31);
        let resolved = resolved(
            Vec::new(),
            vec![group(
                30,
                true,
                vec![field(
                    31,
                    ColumnKind::Text {
                        multiline: false,
                        max_length: 255,
                    },
                )],
                Vec::new(),
            )],
        );
        let made = checked(
            &resolved,
            input(
                json!({}),
                json!({ (group_id.to_string()): [{ "values": { (column.to_string()): "A" }, "groups": {} }] }),
            ),
        );
        let made_id = made.groups[&group_id.to_string()][0]["id"]
            .as_str()
            .expect("server id");
        assert!(Uuid::parse_str(made_id).is_ok());

        let duplicate = id(500);
        invalid(
            &resolved,
            input(
                json!({}),
                json!({ (group_id.to_string()): [
                    { "id": duplicate, "values": { (column.to_string()): "A" }, "groups": {} },
                    { "id": duplicate, "values": { (column.to_string()): "B" }, "groups": {} }
                ] }),
            ),
            group_id,
        );
    }

    #[test]
    fn single_entry_with_null_id_gets_an_id() {
        let group_id = id(32);
        let resolved = resolved(Vec::new(), vec![group(32, false, Vec::new(), Vec::new())]);

        let item = checked(
            &resolved,
            input(
                json!({}),
                json!({ (group_id.to_string()): [{ "id": null, "values": {}, "groups": {} }] }),
            ),
        );

        let made_id = item.groups[&group_id.to_string()][0]["id"]
            .as_str()
            .expect("server id");
        assert!(Uuid::parse_str(made_id).is_ok());
    }

    #[test]
    fn single_entry_reuses_previous_id_when_id_is_missing() {
        let group_id = id(32);
        let read_only_column = id(33);
        let removed_column = id(34);
        let entry_id = id(501);
        let mut read_only = field(
            33,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        );
        read_only.uses.read_only = true;
        let resolved = resolved(
            Vec::new(),
            vec![group(32, false, vec![read_only], Vec::new())],
        );
        let previous = previous(
            json!({}),
            json!({ (group_id.to_string()): [{
                "id": entry_id,
                "values": {
                    (read_only_column.to_string()): "Keep",
                    (removed_column.to_string()): "Also keep"
                },
                "groups": {}
            }] }),
        );
        let input = input(
            json!({}),
            json!({ (group_id.to_string()): [{ "values": {}, "groups": {} }] }),
        );

        let checked = check_item(
            &resolved,
            &input,
            Some(&previous),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("single entry");

        let entry = &checked.item.groups[&group_id.to_string()][0];
        assert_eq!(entry["id"], entry_id.to_string());
        assert_eq!(entry["values"][read_only_column.to_string()], "Keep");
        assert_eq!(entry["values"][removed_column.to_string()], "Also keep");
        assert!(!checked.changed);
    }

    #[test]
    fn thousand_and_first_entry_is_refused() {
        let group_id = id(33);
        let resolved = resolved(Vec::new(), vec![group(33, true, Vec::new(), Vec::new())]);
        let entries = (0..=1000)
            .map(|_| json!({ "values": {}, "groups": {} }))
            .collect::<Vec<_>>();
        let mut groups = Map::new();
        groups.insert(group_id.to_string(), Value::Array(entries));

        invalid(&resolved, input(json!({}), Value::Object(groups)), group_id);
    }

    #[test]
    fn thousand_entries_across_parents_is_the_limit() {
        let parents = id(35);
        let children = id(36);
        let resolved = resolved(
            Vec::new(),
            vec![group(
                35,
                true,
                Vec::new(),
                vec![group(36, true, Vec::new(), Vec::new())],
            )],
        );
        let entries = |count| {
            (0..count)
                .map(|_| json!({ "values": {}, "groups": {} }))
                .collect::<Vec<_>>()
        };
        let input = input(
            json!({}),
            json!({ (parents.to_string()): [
                { "values": {}, "groups": { (children.to_string()): entries(500) } },
                { "values": {}, "groups": { (children.to_string()): entries(501) } }
            ] }),
        );

        invalid(&resolved, input, children);
    }
}
