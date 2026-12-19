//! Reading an item through the replacements of its content type.
//!
//! An item in Git keeps the values it was saved with. When a column has since been replaced by one
//! of another kind, the value is still stored under the old column's id. Reading the item through
//! the type's replacements gives it a value under the new column's id, made by the conversion rule;
//! the old value stays where it is.

use std::collections::HashMap;

use records::{FieldMove, GroupFlip, flip_entry_id};
use revisions::ItemRecord;
use serde_json::{Map, Value};
use table_core::convert::{ConvertRule, Converted, compose, convert};
use table_core::{Replacement, ResolvedGroup, ResolvedType};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// A value that did not convert: the new column is left empty and the old value is kept to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Unconverted {
    /// The new column that could not take the value.
    pub column: Uuid,
    /// The value as stored under the old column.
    pub old: Value,
}

/// Where a new column's value can come from: an older column and the rule from it, nearest first.
type Sources = Vec<(Uuid, ConvertRule)>;

/// [`upgrade_item`], and the same for the groups the list has switched between single and
/// repeating: `flips` are the list's finished switches (see [`records::ListMap::flips`]).
///
/// * A single group an item holds several entries of (it was repeating when the item was saved)
///   keeps its first entry; the others are reported as unconverted under the group's id, as one
///   array, the same old value the copy of the group's table flags.
/// * A repeating group an item holds one entry of, saved before the group became repeating, gives
///   that entry the lasting id the copy gave it, or no entry when it holds no value.
///
/// * A field that moved between the item level and a repeating group (`moves`, the list's switched
///   moves) is read where it is now: into the group, an item-level value goes to the item's first
///   entry, or to a new entry with the id the copy gives it; out of the group, the first entry's
///   value goes to the item level, and the values other entries hold that differ from it (and are
///   not empty) are reported as unconverted under the field, as one array, the same old value the
///   copy flags. An item already in the new shape (it holds the field's value where it belongs) is
///   left as it is.
pub fn upgrade_item_with(
    resolved: &ResolvedType,
    flips: &[GroupFlip],
    moves: &[FieldMove],
    item: &mut ItemRecord,
) -> Vec<Unconverted> {
    let mut failed = upgrade_item(resolved, item);
    failed.extend(upgrade_single_groups(resolved, item));
    upgrade_repeating_groups(resolved, flips, item);
    failed.extend(upgrade_moves(resolved, moves, item));
    failed
}

/// Whether [`upgrade_item_with`] would change the item in a group or a moved field: a cheap look,
/// so a save does not copy an item it has nothing to do to.
#[must_use]
pub fn needs_group_upgrade(
    resolved: &ResolvedType,
    flips: &[GroupFlip],
    moves: &[FieldMove],
    item: &ItemRecord,
) -> bool {
    let moved = moves.iter().any(|moved| {
        let key = moved.column.to_string();
        if moved.into_group {
            item.values
                .get(&key)
                .is_some_and(|value| !json_empty(value))
        } else {
            !item.values.contains_key(&key)
        }
    });
    moved
        || resolved.root.groups.iter().any(|group| {
            let entries = item
                .groups
                .get(&group.id.to_string())
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if group.repeating {
                entries == 1 && flipped_before(flips, group.id, item).is_some()
            } else {
                entries > 1
            }
        })
}

/// Whether a stored value is empty: null, an empty text or an empty list.
fn json_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// The value a group entry holds for a column.
fn entry_value(entry: &Value, column: &str) -> Value {
    entry
        .get("values")
        .and_then(Value::as_object)
        .and_then(|values| values.get(column))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Reads the fields that moved between the item level and a repeating group where they are now.
fn upgrade_moves(
    resolved: &ResolvedType,
    moves: &[FieldMove],
    item: &mut ItemRecord,
) -> Vec<Unconverted> {
    let mut failed = Vec::new();
    for moved in moves {
        let Some(group) = resolved
            .root
            .groups
            .iter()
            .find(|group| group.id == moved.group && group.repeating)
        else {
            continue;
        };
        let key = moved.column.to_string();
        let in_group = group
            .fields
            .iter()
            .any(|field| field.column.id == moved.column);
        if moved.into_group {
            if !in_group {
                continue;
            }
            let Some(value) = item
                .values
                .get(&key)
                .filter(|value| !json_empty(value))
                .cloned()
            else {
                continue;
            };
            let entries = item
                .groups
                .entry(group.id.to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            let Value::Array(entries) = entries else {
                continue;
            };
            if let Some(first) = entries.first_mut().and_then(Value::as_object_mut) {
                let values = first
                    .entry("values")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(values) = values
                    && values.get(&key).is_none_or(Value::is_null)
                {
                    values.insert(key, value);
                }
            } else if entries.is_empty() {
                entries.push(serde_json::json!({
                    "id": flip_entry_id(item.id, group.id),
                    "values": { key: value },
                    "groups": {},
                }));
            }
        } else {
            let at_item_level = resolved
                .root
                .fields
                .iter()
                .any(|field| field.column.id == moved.column);
            if !at_item_level || in_group || item.values.contains_key(&key) {
                continue;
            }
            let Some(Value::Array(entries)) = item.groups.get(&group.id.to_string()) else {
                continue;
            };
            let first = entries
                .first()
                .map_or(Value::Null, |entry| entry_value(entry, &key));
            let differing: Vec<Value> = entries
                .iter()
                .skip(1)
                .map(|entry| entry_value(entry, &key))
                .filter(|value| !json_empty(value) && *value != first)
                .collect();
            if !first.is_null() {
                item.values.insert(key, first);
            }
            if !differing.is_empty() {
                failed.push(Unconverted {
                    column: moved.column,
                    old: Value::Array(differing),
                });
            }
        }
    }
    failed
}

/// A single group at the item level keeps its first entry; the others are the old value.
fn upgrade_single_groups(resolved: &ResolvedType, item: &mut ItemRecord) -> Vec<Unconverted> {
    let mut failed = Vec::new();
    for group in resolved.root.groups.iter().filter(|group| !group.repeating) {
        let Some(Value::Array(entries)) = item.groups.get_mut(&group.id.to_string()) else {
            continue;
        };
        if entries.len() > 1 {
            failed.push(Unconverted {
                column: group.id,
                old: Value::Array(entries.split_off(1)),
            });
        }
    }
    failed
}

/// When the group's last flip to repeating started, when the item was saved before it.
fn flipped_before(flips: &[GroupFlip], group: Uuid, item: &ItemRecord) -> Option<()> {
    let latest = flips.iter().rev().find(|flip| flip.group == group)?;
    if !latest.to_repeating {
        return None;
    }
    let parse = |text: &str| OffsetDateTime::parse(text, &Rfc3339).ok();
    let saved = parse(&item.modified.as_ref().unwrap_or(&item.created).at)?;
    (saved < parse(&latest.started)?).then_some(())
}

/// A repeating group's one old entry, from the time the group was single.
fn upgrade_repeating_groups(resolved: &ResolvedType, flips: &[GroupFlip], item: &mut ItemRecord) {
    for group in resolved.root.groups.iter().filter(|group| group.repeating) {
        if flipped_before(flips, group.id, item).is_none() {
            continue;
        }
        let id = flip_entry_id(item.id, group.id);
        let Some(Value::Array(entries)) = item.groups.get_mut(&group.id.to_string()) else {
            continue;
        };
        let [entry] = entries.as_mut_slice() else {
            continue;
        };
        // Empty as the copy sees it: no value in any field of the group.
        let empty = entry
            .get("values")
            .and_then(Value::as_object)
            .is_none_or(|values| {
                group.fields.iter().all(|field| {
                    values
                        .get(&field.column.id.to_string())
                        .is_none_or(Value::is_null)
                })
            });
        if empty {
            entries.clear();
        } else if let Some(entry) = entry.as_object_mut() {
            entry.insert("id".into(), Value::String(id.to_string()));
        }
    }
}

/// Gives `item` a value under every column that replaces another, converted from the old column's
/// value, and returns the values that could not be converted.
///
/// A value already stored under the new column's id is never touched, even an empty one. A column
/// replaced twice (A to B to C) reads from B if the item has a value there, else from A through
/// both rules composed. A conversion to nothing leaves the new column absent.
pub fn upgrade_item(resolved: &ResolvedType, item: &mut ItemRecord) -> Vec<Unconverted> {
    let mut failed = Vec::new();
    if resolved.replaced.is_empty() {
        return failed;
    }
    let sources = sources_by_new_column(&resolved.replaced);
    upgrade_values(&resolved.root, &sources, &mut item.values, &mut failed);
    upgrade_groups(&resolved.root, &sources, &mut item.groups, &mut failed);
    failed
}

/// Upgrades the entries of the groups directly under `parent`. Only entries whose `values` and
/// `groups` are objects are looked into, and nothing is added or replaced where no value changes.
fn upgrade_groups(
    parent: &ResolvedGroup,
    sources: &HashMap<Uuid, Sources>,
    groups: &mut Map<String, Value>,
    failed: &mut Vec<Unconverted>,
) {
    for child in &parent.groups {
        let Some(Value::Array(entries)) = groups.get_mut(&child.id.to_string()) else {
            continue;
        };
        for entry in entries {
            let Some(entry) = entry.as_object_mut() else {
                continue;
            };
            if let Some(Value::Object(values)) = entry.get_mut("values") {
                upgrade_values(child, sources, values, failed);
            }
            if let Some(Value::Object(nested)) = entry.get_mut("groups") {
                upgrade_groups(child, sources, nested, failed);
            }
        }
    }
}

fn upgrade_values(
    group: &ResolvedGroup,
    sources: &HashMap<Uuid, Sources>,
    values: &mut Map<String, Value>,
    failed: &mut Vec<Unconverted>,
) {
    for field in &group.fields {
        let new = field.column.id;
        let Some(candidates) = sources.get(&new) else {
            continue;
        };
        if values.contains_key(&new.to_string()) {
            continue;
        }
        let Some((old, rule)) = candidates
            .iter()
            .find(|(old, _)| values.contains_key(&old.to_string()))
        else {
            continue;
        };
        let Some(stored) = values.get(&old.to_string()).cloned() else {
            continue;
        };
        match convert(rule, &stored) {
            Converted::Value(value) => {
                values.insert(new.to_string(), value);
            }
            Converted::Empty => {}
            Converted::Unconvertible => failed.push(Unconverted {
                column: new,
                old: stored,
            }),
        }
    }
}

/// For each new column, the older columns its values may be stored under and the rule from each,
/// the nearest first. A chain stops where two rules cannot be composed.
fn sources_by_new_column(replaced: &[Replacement]) -> HashMap<Uuid, Sources> {
    let mut latest: HashMap<Uuid, usize> = HashMap::new();
    for (index, replacement) in replaced.iter().enumerate() {
        latest.insert(replacement.new, index);
    }
    let mut sources = HashMap::new();
    for (&new, &index) in &latest {
        let Some(last) = replaced.get(index) else {
            continue;
        };
        let mut candidates = vec![(last.old, last.rule.clone())];
        let mut old = last.old;
        let mut rule = last.rule.clone();
        // Each step goes to a strictly earlier replacement, so the walk ends.
        let mut before = index;
        while let Some((earlier, step)) = replaced
            .iter()
            .enumerate()
            .take(before)
            .rev()
            .find(|(_, step)| step.new == old)
        {
            let Ok(composed) = compose(&step.rule, &rule) else {
                break;
            };
            candidates.push((step.old, composed.clone()));
            old = step.old;
            rule = composed;
            before = earlier;
        }
        sources.insert(new, candidates);
    }
    sources
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use revisions::{Author, ColumnKind, ColumnRecord, FieldUse, Level, Stamp, TypeRef};
    use serde_json::json;
    use table_core::{ResolvedField, ResolvedGroup};

    use super::*;

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    fn text() -> ColumnKind {
        ColumnKind::Text {
            multiline: false,
            max_length: 255,
        }
    }

    fn currency() -> ColumnKind {
        ColumnKind::Currency {
            code: "EUR".into(),
            decimals: 2,
        }
    }

    fn number() -> ColumnKind {
        ColumnKind::Number {
            decimals: Some(1),
            min: None,
            max: None,
        }
    }

    fn stamp() -> Stamp {
        Stamp {
            at: "2026-12-19T12:00:00Z".into(),
            by: Author {
                id: Uuid::nil().to_string(),
                name: "Ann".into(),
            },
        }
    }

    fn field(column: Uuid, kind: ColumnKind) -> ResolvedField {
        ResolvedField {
            column: ColumnRecord {
                schema: 1,
                id: column,
                level: Level::Org,
                name: format!("Column {column}"),
                description: String::new(),
                group: "General".into(),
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

    fn resolved(
        fields: Vec<ResolvedField>,
        groups: Vec<ResolvedGroup>,
        replaced: Vec<Replacement>,
    ) -> ResolvedType {
        ResolvedType {
            id: id(1),
            version: 3,
            chain: vec![(id(1), 3)],
            replaced,
            root: ResolvedGroup {
                id: id(1),
                name: "Item".into(),
                repeating: false,
                fields,
                groups,
            },
        }
    }

    fn replacing(old: Uuid, new: Uuid, from: ColumnKind, to: ColumnKind) -> Replacement {
        Replacement {
            old,
            new,
            rule: ConvertRule::Plain { from, to },
            version: 2,
        }
    }

    fn item(values: Value) -> ItemRecord {
        ItemRecord {
            schema: 1,
            id: id(100),
            list: id(101),
            content_type: TypeRef {
                id: id(1),
                version: 1,
            },
            values: values.as_object().unwrap().clone(),
            groups: Map::new(),
            created: stamp(),
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }

    #[test]
    fn upgrade_converts_old_values_and_reports_failures() {
        let (a, b, c) = (id(10), id(11), id(12));
        let type_ab = resolved(
            vec![field(b, currency())],
            Vec::new(),
            vec![replacing(a, b, text(), currency())],
        );

        let mut good = item(json!({ a.to_string(): "12.50" }));
        assert!(upgrade_item(&type_ab, &mut good).is_empty());
        assert_eq!(good.values[&b.to_string()], json!("12.50"));
        assert_eq!(good.values[&a.to_string()], json!("12.50"));

        let mut bad = item(json!({ a.to_string(): "n/a" }));
        let failed = upgrade_item(&type_ab, &mut bad);
        assert_eq!(
            failed,
            vec![Unconverted {
                column: b,
                old: json!("n/a")
            }]
        );
        assert!(!bad.values.contains_key(&b.to_string()));

        let mut empty = item(json!({ a.to_string(): null }));
        assert!(upgrade_item(&type_ab, &mut empty).is_empty());
        assert!(!empty.values.contains_key(&b.to_string()));

        // A to B to C: text to currency to number.
        let type_abc = resolved(
            vec![field(c, number())],
            Vec::new(),
            vec![
                replacing(a, b, text(), currency()),
                replacing(b, c, currency(), number()),
            ],
        );
        let mut from_a = item(json!({ a.to_string(): "12.54" }));
        assert!(upgrade_item(&type_abc, &mut from_a).is_empty());
        assert_eq!(from_a.values[&c.to_string()], json!("12.5"));
        let mut from_b = item(json!({ b.to_string(): "7.00" }));
        assert!(upgrade_item(&type_abc, &mut from_b).is_empty());
        assert_eq!(from_b.values[&c.to_string()], json!("7.0"));
        let mut chain_fails = item(json!({ a.to_string(): "n/a" }));
        assert_eq!(
            upgrade_item(&type_abc, &mut chain_fails),
            vec![Unconverted {
                column: c,
                old: json!("n/a")
            }]
        );
    }

    #[test]
    fn upgrade_keeps_a_value_already_under_new() {
        let (a, b) = (id(10), id(11));
        let type_ab = resolved(
            vec![field(b, currency())],
            Vec::new(),
            vec![replacing(a, b, text(), currency())],
        );
        let mut kept = item(json!({ a.to_string(): "1.00", b.to_string(): "9.99" }));
        assert!(upgrade_item(&type_ab, &mut kept).is_empty());
        assert_eq!(kept.values[&b.to_string()], json!("9.99"));
        let mut emptied = item(json!({ a.to_string(): "1.00", b.to_string(): null }));
        assert!(upgrade_item(&type_ab, &mut emptied).is_empty());
        assert_eq!(emptied.values[&b.to_string()], Value::Null);
    }

    #[test]
    fn upgrade_reaches_into_group_entries() {
        let (a, b, group) = (id(10), id(11), id(20));
        let lines = ResolvedGroup {
            id: group,
            name: "Lines".into(),
            repeating: true,
            fields: vec![field(b, currency())],
            groups: Vec::new(),
        };
        let type_ab = resolved(
            Vec::new(),
            vec![lines],
            vec![replacing(a, b, text(), currency())],
        );
        let mut record = item(json!({}));
        record.groups.insert(
            group.to_string(),
            json!([
                { "id": id(30).to_string(), "values": { a.to_string(): "2.50" }, "groups": {} },
                { "id": id(31).to_string(), "values": { a.to_string(): "x" }, "groups": {} }
            ]),
        );

        let failed = upgrade_item(&type_ab, &mut record);

        let entries = record.groups[&group.to_string()].as_array().unwrap();
        assert_eq!(entries[0]["values"][b.to_string()], json!("2.50"));
        assert!(entries[1]["values"].get(b.to_string()).is_none());
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].old, json!("x"));
    }
}
