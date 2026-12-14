//! The form that edits one list item: its fields and the entries of its groups, what is wrong with
//! them, and the item JSON that the save routes take.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::fields::{
    ColumnKind, ColumnRecord, FieldUse, ResolvedField, ResolvedGroup, ResolvedType, group_in,
};
use crate::values::{check_plain, missing};

/// The most entries one repeating group may hold in one item, counted across every parent.
pub const MAX_GROUP_ENTRIES: usize = 1_000;
/// The sentence for a required field without a value.
pub const REQUIRED: &str = "This value is required.";
const NOT_AVAILABLE: &str = "This group is not available below that entry.";
/// The sentence for a second entry in a group that doesn't repeat.
pub const SINGLE_ENTRY: &str = "This group holds only one entry.";
/// The sentence for a repeating group with more than [`MAX_GROUP_ENTRIES`].
pub const GROUP_FULL: &str = "This group may have at most 1,000 entries in one item.";

/// One item being edited. Entries read from the server are keyed by their identifier, and those
/// added here by `new:N`, also once they are saved. Changes are made through the methods below,
/// and `check` says which field is wrong.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FormModel {
    /// The item's identifier, or `None` for an item not yet saved.
    pub id: Option<Uuid>,
    /// The version the item was read at.
    pub version: Option<String>,
    /// Fields of the item itself, in type order.
    pub fields: Vec<FormField>,
    /// Groups of the item itself, in type order.
    pub groups: Vec<FormGroup>,
    /// The content type, which says what a new entry contains.
    #[serde(skip)]
    definitions: ResolvedType,
    /// The number the next `new:N` key takes.
    #[serde(skip)]
    next_key: u32,
}

/// One field of an item or of an entry, with its value and the sentence for what is wrong with it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FormField {
    /// The column definition.
    pub column: ColumnRecord,
    /// The settings of this use of the column.
    pub uses: FieldUse,
    /// The value as the form holds it.
    pub value: Value,
    /// What is wrong with the value, set by `check`.
    pub error: Option<String>,
}

/// A repeating or non-repeating group and its entries.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FormGroup {
    /// The group's identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Whether the item may hold several entries of this group.
    pub repeating: bool,
    /// Entries in display order.
    pub entries: Vec<FormEntry>,
}

/// One entry of a group, with its own fields and nested groups.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FormEntry {
    /// The entry's key, which stays the same as long as the form is open: the identifier it was
    /// read with, or `new:N`.
    pub key: String,
    /// The identifier the save routes take, or `None` for a new entry.
    pub id: Option<Uuid>,
    /// Fields of the entry.
    pub fields: Vec<FormField>,
    /// Groups nested under the entry.
    pub groups: Vec<FormGroup>,
}

/// Where a field sits: the entry it belongs to, or `None` for the item itself and any
/// non-repeating group it holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The key of the entry holding the field, or `None` for the item.
    pub entry: Option<String>,
    /// The column of the field.
    pub column: Uuid,
}

impl FormModel {
    /// Builds the form for `resolved`, filled from `item` when one is given. A field the item does
    /// not hold takes its default, and a non-repeating group the item does not hold gets its one
    /// empty entry.
    #[must_use]
    pub fn new(resolved: &ResolvedType, item: Option<&Value>, version: Option<String>) -> Self {
        let stored = item.and_then(Value::as_object);
        let id = item.and_then(id_of);
        let values = stored
            .and_then(|item| item.get("values"))
            .and_then(Value::as_object);
        let stored_groups = stored
            .and_then(|item| item.get("groups"))
            .and_then(Value::as_object);
        let mut next_key = 1;
        let fields = fields_from(&resolved.root.fields, values);
        let groups = groups_from(&resolved.root.groups, stored_groups, &mut next_key);
        Self {
            id,
            version,
            fields,
            groups,
            definitions: resolved.clone(),
            next_key,
        }
    }

    /// Sets the value of the field at `place`. A place that names no field changes nothing.
    pub fn set(&mut self, place: &Place, value: Value) {
        if let Some(field) = self.field_mut(place) {
            field.value = value;
        }
    }

    /// The field at `place`, or `None` when there is none.
    pub fn field_mut(&mut self, place: &Place) -> Option<&mut FormField> {
        match &place.entry {
            None => field_in_scope(&mut self.fields, &mut self.groups, place.column),
            Some(key) => entry_mut(&mut self.groups, key).and_then(|entry| {
                field_in_scope(&mut entry.fields, &mut entry.groups, place.column)
            }),
        }
    }

    /// Every place that has a field for `column`, in drawing order.
    #[must_use]
    pub fn places(&self, column: Uuid) -> Vec<Place> {
        let mut places = Vec::new();
        places_in(&self.fields, &self.groups, None, column, &mut places);
        places
    }

    /// Adds an empty entry to `group`, under the entry keyed `parent`, or at the top of the item
    /// when `parent` is `None`. Returns the new entry's key. Entries of the group are counted over
    /// the whole item, across every parent.
    ///
    /// A repeating group nested in a non-repeating group is added to by passing the key of that
    /// group's single entry as `parent`. This differs from `Place`, where `None` reaches into
    /// non-repeating groups, because `None` here means the top of the item only.
    ///
    /// # Errors
    /// Returns a sentence to show when the group is not under that entry, does not repeat, or
    /// already holds 1,000 entries in the item.
    pub fn add_entry(&mut self, group: Uuid, parent: Option<&str>) -> Result<String, String> {
        let definition =
            group_in(&self.definitions.root, group).ok_or_else(|| NOT_AVAILABLE.to_owned())?;
        let total = count_entries(&self.groups, group);
        let siblings = match parent {
            None => Some(&mut self.groups),
            Some(key) => entry_mut(&mut self.groups, key).map(|entry| &mut entry.groups),
        };
        let target = siblings
            .and_then(|groups| groups.iter_mut().find(|candidate| candidate.id == group))
            .ok_or_else(|| NOT_AVAILABLE.to_owned())?;
        if !target.repeating {
            return Err(SINGLE_ENTRY.to_owned());
        }
        if total >= MAX_GROUP_ENTRIES {
            return Err(GROUP_FULL.to_owned());
        }
        let entry = new_entry(definition, &mut self.next_key);
        let key = entry.key.clone();
        target.entries.push(entry);
        Ok(key)
    }

    /// Moves the entry keyed `key` to position `to` within its group, which is limited to the last
    /// position. Entries of a non-repeating group do not move. Returns whether the order changed.
    pub fn move_entry(&mut self, key: &str, to: usize) -> bool {
        let Some(group) = owner_mut(&mut self.groups, key).filter(|group| group.repeating) else {
            return false;
        };
        let Some(index) = group.entries.iter().position(|entry| entry.key == key) else {
            return false;
        };
        let entry = group.entries.remove(index);
        let to = to.min(group.entries.len());
        group.entries.insert(to, entry);
        to != index
    }

    /// Removes the entry keyed `key` with everything nested under it. Entries of a non-repeating
    /// group are not removed. Returns whether there was one to remove.
    pub fn remove_entry(&mut self, key: &str) -> bool {
        let Some(group) = owner_mut(&mut self.groups, key).filter(|group| group.repeating) else {
            return false;
        };
        group.entries.retain(|entry| entry.key != key);
        true
    }

    /// Checks every field against its column kind, the required rule and the group limits. It
    /// replaces each field's error, and returns the first place in drawing order that is wrong.
    /// Hidden and read-only fields are never wrong. A group limit has no field to show its
    /// sentence on, so it is reported only through the place.
    pub fn check(&mut self) -> Option<Place> {
        let mut first = None;
        let mut seen = HashMap::new();
        check_scope(
            &mut self.fields,
            &mut self.groups,
            None,
            &mut first,
            &mut seen,
        );
        first
    }

    /// The item JSON that the save routes take: `{values, groups}`, with the identifier left out of
    /// a new entry.
    #[must_use]
    pub fn to_input(&self) -> Value {
        json!({
            "values": values_of(&self.fields),
            "groups": groups_of(&self.groups),
        })
    }

    /// The identifiers, by entry key, that the new entries got when the server stored this form as
    /// `item`. It keeps their order, so they are found by position.
    #[must_use]
    pub fn stored_ids(&self, item: &Value) -> HashMap<String, Uuid> {
        let mut ids = HashMap::new();
        ids_in(&self.groups, item, &mut ids);
        ids
    }

    /// Goes on from the stored `item`: takes its identifier, gives new entries those in `ids`, and
    /// takes the values of hidden and read-only fields. Everything else stays, and so do the keys
    /// of the entries. Returns whether a value changed that the person sees.
    pub fn go_on_from(&mut self, item: &Value, ids: &HashMap<String, Uuid>) -> bool {
        self.id = id_of(item).or(self.id);
        follow(&mut self.fields, &mut self.groups, item, ids)
    }
}

fn id_of(stored: &Value) -> Option<Uuid> {
    Uuid::parse_str(stored.get("id")?.as_str()?).ok()
}

/// The entries of a group in a stored item or entry.
fn stored_entries(stored: &Value, group: Uuid) -> &[Value] {
    stored
        .get("groups")
        .and_then(|groups| groups.get(group.to_string()))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn ids_in(groups: &[FormGroup], stored: &Value, ids: &mut HashMap<String, Uuid>) {
    for group in groups {
        let entries = stored_entries(stored, group.id);
        // With another number of entries, the positions tell nothing.
        if entries.len() != group.entries.len() {
            continue;
        }
        for (entry, stored) in group.entries.iter().zip(entries) {
            if let (None, Some(id)) = (entry.id, id_of(stored)) {
                ids.insert(entry.key.clone(), id);
            }
            ids_in(&entry.groups, stored, ids);
        }
    }
}

fn follow(
    fields: &mut [FormField],
    groups: &mut [FormGroup],
    stored: &Value,
    ids: &HashMap<String, Uuid>,
) -> bool {
    let mut visible = false;
    let values = stored.get("values");
    for field in fields {
        let value = values.and_then(|values| values.get(field.column.id.to_string()));
        if let Some(value) = value.filter(|value| **value != field.value)
            && (field.uses.hidden || field.uses.read_only)
        {
            field.value = value.clone();
            visible |= !field.uses.hidden;
        }
    }
    for group in groups {
        let entries: HashMap<_, _> = stored_entries(stored, group.id)
            .iter()
            .filter_map(|entry| Some((id_of(entry)?, entry)))
            .collect();
        for entry in &mut group.entries {
            entry.id = entry.id.or_else(|| ids.get(&entry.key).copied());
            if let Some(stored) = entry.id.and_then(|id| entries.get(&id)) {
                visible |= follow(&mut entry.fields, &mut entry.groups, stored, ids);
            }
        }
    }
    visible
}

fn fields_from(
    definitions: &[ResolvedField],
    values: Option<&Map<String, Value>>,
) -> Vec<FormField> {
    definitions
        .iter()
        .map(|definition| {
            let key = definition.column.id.to_string();
            let value = values
                .and_then(|values| values.get(&key))
                .cloned()
                .or_else(|| {
                    definition
                        .uses
                        .default
                        .clone()
                        .filter(|value| !value.is_null())
                })
                .or(match &definition.column.kind {
                    ColumnKind::YesNo { default } => Some(Value::Bool(*default)),
                    _ => None,
                })
                .unwrap_or(Value::Null);
            FormField {
                column: definition.column.clone(),
                uses: definition.uses.clone(),
                value,
                error: None,
            }
        })
        .collect()
}

fn groups_from(
    definitions: &[ResolvedGroup],
    stored: Option<&Map<String, Value>>,
    next_key: &mut u32,
) -> Vec<FormGroup> {
    let mut groups = Vec::with_capacity(definitions.len());
    for definition in definitions {
        let stored_entries = stored
            .and_then(|groups| groups.get(&definition.id.to_string()))
            .and_then(Value::as_array)
            .filter(|entries| !entries.is_empty());
        let entries = match stored_entries {
            Some(entries) => entries
                .iter()
                .map(|entry| entry_from(definition, entry, next_key))
                .collect(),
            None if !definition.repeating => vec![new_entry(definition, next_key)],
            None => Vec::new(),
        };
        groups.push(FormGroup {
            id: definition.id,
            name: definition.name.clone(),
            repeating: definition.repeating,
            entries,
        });
    }
    groups
}

fn entry_from(definition: &ResolvedGroup, stored: &Value, next_key: &mut u32) -> FormEntry {
    let id = id_of(stored);
    let key = match id {
        Some(id) => id.to_string(),
        None => fresh_key(next_key),
    };
    let values = stored.get("values").and_then(Value::as_object);
    let groups = stored.get("groups").and_then(Value::as_object);
    FormEntry {
        key,
        id,
        fields: fields_from(&definition.fields, values),
        groups: groups_from(&definition.groups, groups, next_key),
    }
}

fn new_entry(definition: &ResolvedGroup, next_key: &mut u32) -> FormEntry {
    let key = fresh_key(next_key);
    FormEntry {
        key,
        id: None,
        fields: fields_from(&definition.fields, None),
        groups: groups_from(&definition.groups, None, next_key),
    }
}

fn fresh_key(next_key: &mut u32) -> String {
    let key = format!("new:{next_key}");
    *next_key = next_key.saturating_add(1);
    key
}

/// Finds the entry keyed `key` at any depth.
fn entry_mut<'a>(groups: &'a mut [FormGroup], key: &str) -> Option<&'a mut FormEntry> {
    for group in groups.iter_mut() {
        for entry in group.entries.iter_mut() {
            if entry.key == key {
                return Some(entry);
            }
            if let Some(found) = entry_mut(&mut entry.groups, key) {
                return Some(found);
            }
        }
    }
    None
}

/// Finds the group that directly holds the entry keyed `key`.
fn owner_mut<'a>(groups: &'a mut [FormGroup], key: &str) -> Option<&'a mut FormGroup> {
    for group in groups.iter_mut() {
        if group.entries.iter().any(|entry| entry.key == key) {
            return Some(group);
        }
        for entry in group.entries.iter_mut() {
            if let Some(found) = owner_mut(&mut entry.groups, key) {
                return Some(found);
            }
        }
    }
    None
}

/// Finds a field in a scope: the fields given, then the fields of non-repeating groups under them.
fn field_in_scope<'a>(
    fields: &'a mut [FormField],
    groups: &'a mut [FormGroup],
    column: Uuid,
) -> Option<&'a mut FormField> {
    if let Some(field) = fields.iter_mut().find(|field| field.column.id == column) {
        return Some(field);
    }
    for group in groups.iter_mut().filter(|group| !group.repeating) {
        for entry in group.entries.iter_mut() {
            if let Some(field) = field_in_scope(&mut entry.fields, &mut entry.groups, column) {
                return Some(field);
            }
        }
    }
    None
}

/// Collects the places of `column` in a scope. `scope` is the key of the entry it belongs to, or
/// `None` for the item.
fn places_in(
    fields: &[FormField],
    groups: &[FormGroup],
    scope: Option<&str>,
    column: Uuid,
    places: &mut Vec<Place>,
) {
    if fields.iter().any(|field| field.column.id == column) {
        places.push(Place {
            entry: scope.map(str::to_owned),
            column,
        });
    }
    for group in groups {
        for entry in &group.entries {
            let scope = if group.repeating {
                Some(entry.key.as_str())
            } else {
                scope
            };
            places_in(&entry.fields, &entry.groups, scope, column, places);
        }
    }
}

fn count_entries(groups: &[FormGroup], id: Uuid) -> usize {
    groups
        .iter()
        .map(|group| {
            let own = if group.id == id {
                group.entries.len()
            } else {
                0
            };
            own + group
                .entries
                .iter()
                .map(|entry| count_entries(&entry.groups, id))
                .sum::<usize>()
        })
        .sum()
}

/// Checks one scope in drawing order: its own fields, then each group's entries in turn.
/// `scope` is the key of the entry the fields belong to, or `None` for the item.
fn check_scope(
    fields: &mut [FormField],
    groups: &mut [FormGroup],
    scope: Option<&str>,
    first: &mut Option<Place>,
    seen: &mut HashMap<Uuid, usize>,
) {
    for field in fields.iter_mut() {
        field.error = field_problem(field);
        if field.error.is_some() && first.is_none() {
            *first = Some(Place {
                entry: scope.map(str::to_owned),
                column: field.column.id,
            });
        }
    }
    for group in groups.iter_mut() {
        for (index, entry) in group.entries.iter_mut().enumerate() {
            let over_limit = if group.repeating {
                let count = seen.entry(group.id).or_default();
                *count += 1;
                *count > MAX_GROUP_ENTRIES
            } else {
                index > 0
            };
            if over_limit && first.is_none() {
                *first = Some(Place {
                    entry: Some(entry.key.clone()),
                    column: group.id,
                });
            }
            let child_scope = if group.repeating {
                Some(entry.key.as_str())
            } else {
                scope
            };
            check_scope(
                &mut entry.fields,
                &mut entry.groups,
                child_scope,
                first,
                seen,
            );
        }
    }
}

fn field_problem(field: &FormField) -> Option<String> {
    if field.uses.hidden || field.uses.read_only {
        return None;
    }
    if field.uses.required && missing(&field.value) {
        return Some(REQUIRED.to_owned());
    }
    match &field.column.kind {
        ColumnKind::Person { .. } | ColumnKind::Lookup { .. } => None,
        kind => check_plain(kind, &field.value).err(),
    }
}

fn values_of(fields: &[FormField]) -> Map<String, Value> {
    fields
        .iter()
        .map(|field| (field.column.id.to_string(), field.value.clone()))
        .collect()
}

fn groups_of(groups: &[FormGroup]) -> Map<String, Value> {
    groups
        .iter()
        .map(|group| {
            (
                group.id.to_string(),
                Value::Array(group.entries.iter().map(entry_json).collect()),
            )
        })
        .collect()
}

fn entry_json(entry: &FormEntry) -> Value {
    let mut object = Map::new();
    if let Some(id) = entry.id {
        object.insert("id".to_owned(), Value::String(id.to_string()));
    }
    object.insert("values".to_owned(), Value::Object(values_of(&entry.fields)));
    object.insert("groups".to_owned(), Value::Object(groups_of(&entry.groups)));
    Value::Object(object)
}
