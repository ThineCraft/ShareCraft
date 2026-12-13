//! Comparing what the form holds with what the server does.

use serde_json::Value;
use table_core::{ColumnKind, FormField, FormGroup, FormModel, check_plain, missing};
use uuid::Uuid;

/// Whether two inputs of the save routes store the same. A missing value can be written in several
/// ways.
pub(super) fn same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Object(one), Value::Object(other)) => {
            one.len() == other.len()
                && one
                    .iter()
                    .all(|(key, value)| other.get(key).is_some_and(|other| same(value, other)))
        }
        (Value::Array(one), Value::Array(other)) if one.len() == other.len() => {
            one.iter().zip(other).all(|(one, other)| same(one, other))
        }
        _ => one == other || (missing(one) && missing(other)),
    }
}

/// The names of the fields and groups whose contents in `form` differ from those in the `stored`
/// item. Fields the person can't change are left out.
pub(super) fn not_stored(form: &FormModel, stored: &Value) -> Vec<String> {
    let mut names = Vec::new();
    compare(&form.fields, &form.groups, stored, &mut names);
    names
}

fn compare(fields: &[FormField], groups: &[FormGroup], stored: &Value, names: &mut Vec<String>) {
    for field in fields {
        let changeable = !field.uses.hidden && !field.uses.read_only;
        if changeable && !holds(member(stored, "values", field.column.id), field) {
            add(&field.column.name, names);
        }
    }
    for group in groups {
        let entries = member(stored, "groups", group.id)
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let other_entries = entries.len() != group.entries.len()
            || group.entries.iter().zip(entries).any(|(entry, stored)| {
                let id = entry.id.map(|id| id.to_string());
                id.is_some() && id.as_deref() != stored.get("id").and_then(Value::as_str)
            });
        if group.repeating && other_entries {
            add(&group.name, names);
            continue;
        }
        let entries = entries.iter().chain(std::iter::repeat(&Value::Null));
        for (entry, stored) in group.entries.iter().zip(entries) {
            compare(&entry.fields, &entry.groups, stored, names);
        }
    }
}

/// Adds a name once, since a field can differ in several entries.
fn add(name: &String, names: &mut Vec<String>) {
    if !names.contains(name) {
        names.push(name.clone());
    }
}

/// The part of a stored item or entry with this identifier; `null` when there is none.
fn member<'a>(stored: &'a Value, part: &str, id: Uuid) -> &'a Value {
    stored
        .get(part)
        .and_then(|part| part.get(id.to_string()))
        .unwrap_or(&Value::Null)
}

/// Whether `stored` is what the server makes of the field's value.
fn holds(stored: &Value, field: &FormField) -> bool {
    let kind = &field.column.kind;
    let is_made_of = |value: &Value| match kind {
        // The server writes the names anew.
        ColumnKind::Person { .. } | ColumnKind::Lookup { .. } => {
            identifiers(stored) == identifiers(value)
        }
        _ => check_plain(kind, value).is_ok_and(|made| made == *stored),
    };
    if missing(&field.value) {
        // The server leaves the field empty. Yes/No can't be, and gets its default.
        let is_default = match (kind, &field.uses.default) {
            (ColumnKind::YesNo { .. }, Some(default)) => stored == default,
            (ColumnKind::YesNo { default }, None) => stored == default,
            _ => false,
        };
        return missing(stored) || is_default;
    }
    is_made_of(&field.value)
}

/// The identifiers of one person or item, or of several.
fn identifiers(value: &Value) -> Vec<Option<Uuid>> {
    let id = |value: &Value| value.get("id")?.as_str()?.parse().ok();
    match value {
        Value::Array(values) => values.iter().map(id).collect(),
        value => vec![id(value)],
    }
}
