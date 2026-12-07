//! Validation and PostgreSQL row conversion for list item values.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use records::{GroupRow, ListMap, RowSet, SqlValue};
use revisions::{Author, ColumnKind, Decimal, ItemRecord, Stamp, TypeRef};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use super::{ListError, ResolvedField, ResolvedGroup, ResolvedType};

const MAX_GROUP_ENTRIES: usize = 1_000;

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
        let rows = rows_for_record(resolved, map, &self.item)?;
        Ok((self.item, rows))
    }
}

/// Converts an authoritative item into the generated rows used by ordinary saves.
///
/// Values for columns absent from the resolved type remain in Git and are intentionally not
/// represented in the returned rows.
pub(crate) fn rows_for_record(
    resolved: &ResolvedType,
    map: &ListMap,
    item: &ItemRecord,
) -> Result<RowSet, ListError> {
    let created_by = Uuid::parse_str(&item.created.by.id).map_err(|_| ListError::Unavailable)?;
    let latest = item.modified.as_ref().unwrap_or(&item.created);
    let modified_by = Uuid::parse_str(&latest.by.id).map_err(|_| ListError::Unavailable)?;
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
    Ok(RowSet {
        id: item.id,
        type_version: resolved.version,
        created_at: item.created.at.clone(),
        created_by,
        modified_at: latest.at.clone(),
        modified_by,
        item: item_values,
        groups: group_rows,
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

fn sql_value(kind: &ColumnKind, value: &Value) -> Result<(SqlValue, Option<SqlValue>), ListError> {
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
/// Defaults are filled, read-only and removed values are retained, person and lookup display
/// text is stamped from trusted maps, dates and times are normalized, and group entry identifiers
/// are made or checked. The save layer supplies create metadata and physical PostgreSQL mappings.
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
        let candidate = if field.uses.read_only {
            before.cloned().or_else(|| default_value(field))
        } else {
            supplied
                .filter(|value| !value.is_null())
                .cloned()
                .or_else(|| default_value(field))
        };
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

fn missing(value: &Value) -> bool {
    value.is_null()
        || value.as_str().is_some_and(str::is_empty)
        || value.as_array().is_some_and(Vec::is_empty)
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
        ColumnKind::Text {
            multiline,
            max_length,
        } => {
            let text = value
                .as_str()
                .ok_or_else(|| invalid_error(column, "Enter text."))?;
            if !multiline && text.contains(['\r', '\n']) {
                return invalid(column, "Enter one line of text.");
            }
            if text.contains('\0') {
                return invalid(column, "Text cannot contain a NUL character.");
            }
            let length = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
            if length > *max_length {
                return invalid(column, format!("Use {max_length} characters or fewer."));
            }
            Ok(Value::String(text.to_owned()))
        }
        ColumnKind::Number { decimals, min, max } => {
            let text = decimal_text(value, column)?;
            let parts = DecimalParts::parse(&text)
                .ok_or_else(|| invalid_error(column, "Enter a decimal number."))?;
            if decimals.is_some_and(|places| parts.fraction.len() > usize::from(places)) {
                return invalid(
                    column,
                    format!(
                        "Use at most {} decimal places.",
                        decimals.unwrap_or_default()
                    ),
                );
            }
            if decimals.is_none() && parts.fraction.len() > 10 {
                return invalid(
                    column,
                    "Enter no more than 10 digits after the decimal point.",
                );
            }
            if min
                .as_ref()
                .is_some_and(|bound| compare_decimal(&parts, bound) == Ordering::Less)
            {
                return invalid(
                    column,
                    format!(
                        "Enter {min_value} or more.",
                        min_value = min.as_ref().map_or("", Decimal::as_str)
                    ),
                );
            }
            if max
                .as_ref()
                .is_some_and(|bound| compare_decimal(&parts, bound) == Ordering::Greater)
            {
                return invalid(
                    column,
                    format!(
                        "Enter {max_value} or less.",
                        max_value = max.as_ref().map_or("", Decimal::as_str)
                    ),
                );
            }
            Ok(Value::String(parts.canonical(decimals.map(usize::from))))
        }
        ColumnKind::Currency { decimals, .. } => {
            let text = decimal_text(value, column)?;
            let parts = DecimalParts::parse(&text)
                .ok_or_else(|| invalid_error(column, "Enter a decimal amount."))?;
            if parts.fraction.len() > usize::from(*decimals) || *decimals > 4 {
                return invalid(column, format!("Use at most {decimals} decimal places."));
            }
            if parts.whole.len() > 15 {
                return invalid(
                    column,
                    "Enter no more than 15 digits before the decimal point.",
                );
            }
            Ok(Value::String(parts.canonical(Some(usize::from(*decimals)))))
        }
        ColumnKind::Date { time: false } => {
            let text = value
                .as_str()
                .ok_or_else(|| invalid_error(column, "Enter a date as YYYY-MM-DD."))?;
            let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
                .map_err(|error| invalid_error(column, error.to_string()))?;
            let date = Date::parse(text, &format)
                .map_err(|_| invalid_error(column, "Enter a real date as YYYY-MM-DD."))?;
            if !(1..=9999).contains(&date.year()) {
                return invalid(column, "Enter a year from 0001 through 9999.");
            }
            Ok(Value::String(text.to_owned()))
        }
        ColumnKind::Date { time: true } => {
            let text = value.as_str().ok_or_else(|| {
                invalid_error(column, "Enter a date and time with its time zone.")
            })?;
            let instant = OffsetDateTime::parse(text, &Rfc3339).map_err(|_| {
                invalid_error(column, "Enter a real date and time with its time zone.")
            })?;
            let instant = instant
                .checked_to_offset(UtcOffset::UTC)
                .ok_or_else(|| invalid_error(column, "Enter a year from 0001 through 9999."))?
                .replace_nanosecond(0)
                .map_err(|error| invalid_error(column, error.to_string()))?;
            if !(1..=9999).contains(&instant.year()) {
                return invalid(column, "Enter a year from 0001 through 9999.");
            }
            let normalized = instant
                .format(&Rfc3339)
                .map_err(|error| invalid_error(column, error.to_string()))?;
            Ok(Value::String(normalized))
        }
        ColumnKind::YesNo { .. } => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| invalid_error(column, "Choose yes or no.")),
        ColumnKind::Choice { choices, multiple } => {
            let allowed = choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<HashSet<_>>();
            if *multiple {
                let selected = value
                    .as_array()
                    .ok_or_else(|| invalid_error(column, "Choose values from the list."))?;
                let mut seen = HashSet::new();
                if selected.iter().any(|choice| {
                    choice.as_str().is_none_or(|choice| {
                        choice.contains('\0') || !allowed.contains(choice) || !seen.insert(choice)
                    })
                }) {
                    return invalid(column, "Choose values from the list.");
                }
                Ok(Value::Array(selected.clone()))
            } else {
                let selected = value
                    .as_str()
                    .filter(|choice| !choice.contains('\0') && allowed.contains(*choice))
                    .ok_or_else(|| invalid_error(column, "Choose a value from the list."))?;
                Ok(Value::String(selected.to_owned()))
            }
        }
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
    }
}

fn decimal_text(value: &Value, column: Uuid) -> Result<Cow<'_, str>, ListError> {
    match value {
        Value::String(text) => Ok(Cow::Borrowed(text)),
        Value::Number(number) => Ok(Cow::Owned(plain_json_number(number))),
        _ => Err(invalid_error(column, "Enter a decimal number.")),
    }
}

fn plain_json_number(number: &serde_json::Number) -> String {
    let text = number.to_string();
    let Some(marker) = text.find(['e', 'E']) else {
        return text;
    };
    let exponent = text[marker + 1..].parse::<i32>().unwrap_or_default();
    let mantissa = &text[..marker];
    let (sign, unsigned) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |unsigned| ("-", unsigned));
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = format!("{whole}{fraction}");
    let point = i32::try_from(whole.len()).unwrap_or(i32::MAX) + exponent;
    if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-point) as usize))
    } else if usize::try_from(point).is_ok_and(|point| point < digits.len()) {
        let point = usize::try_from(point).unwrap_or_default();
        format!("{sign}{}.{}", &digits[..point], &digits[point..])
    } else {
        let zeros = usize::try_from(point)
            .unwrap_or(digits.len())
            .saturating_sub(digits.len());
        format!("{sign}{digits}{}", "0".repeat(zeros))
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

struct DecimalParts {
    negative: bool,
    whole: String,
    fraction: String,
}

impl DecimalParts {
    fn parse(text: &str) -> Option<Self> {
        let (negative, unsigned) = if let Some(rest) = text.strip_prefix('-') {
            (true, rest)
        } else {
            (false, text.strip_prefix('+').unwrap_or(text))
        };
        let mut split = unsigned.split('.');
        let whole = split.next().unwrap_or_default();
        let fraction = split.next();
        if split.next().is_some()
            || (whole.is_empty() && fraction.is_none_or(str::is_empty))
            || !whole.bytes().all(|byte| byte.is_ascii_digit())
            || fraction.is_some_and(|part| !part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        let fraction = fraction.unwrap_or_default();
        let whole = whole.trim_start_matches('0');
        let fraction = fraction.trim_end_matches('0');
        let is_zero = whole.is_empty() && fraction.is_empty();
        Some(Self {
            negative: negative && !is_zero,
            whole: if whole.is_empty() { "0" } else { whole }.to_owned(),
            fraction: fraction.to_owned(),
        })
    }

    fn canonical(&self, decimals: Option<usize>) -> String {
        let mut fraction = self.fraction.clone();
        if let Some(decimals) = decimals {
            fraction.extend(std::iter::repeat_n(
                '0',
                decimals.saturating_sub(fraction.len()),
            ));
        }
        let unsigned = if fraction.is_empty() {
            self.whole.clone()
        } else {
            format!("{}.{fraction}", self.whole)
        };
        if self.negative {
            format!("-{unsigned}")
        } else {
            unsigned
        }
    }
}

fn compare_decimal(value: &DecimalParts, bound: &Decimal) -> Ordering {
    let Some(bound) = DecimalParts::parse(bound.as_str()) else {
        return Ordering::Equal;
    };
    match (value.negative, bound.negative) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => {
            let magnitude = compare_magnitude(value, &bound);
            if value.negative {
                magnitude.reverse()
            } else {
                magnitude
            }
        }
    }
}

fn compare_magnitude(left: &DecimalParts, right: &DecimalParts) -> Ordering {
    left.whole
        .len()
        .cmp(&right.whole.len())
        .then_with(|| left.whole.cmp(&right.whole))
        .then_with(|| {
            let width = left.fraction.len().max(right.fraction.len());
            left.fraction
                .bytes()
                .chain(std::iter::repeat(b'0'))
                .take(width)
                .cmp(
                    right
                        .fraction
                        .bytes()
                        .chain(std::iter::repeat(b'0'))
                        .take(width),
                )
        })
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
        };

        assert!(matches!(
            rows_for_record(&resolved, &map, &item),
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
