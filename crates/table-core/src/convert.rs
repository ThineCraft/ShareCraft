//! Rules for turning the values of one column kind into values of another, used when a column's
//! kind changes and the values of every item must follow.
//!
//! Everything here is pure. A rule is data (it can be stored with a type's replacement) and
//! [`convert`] applies it to one stored value, which has the JSON form of [`crate::check_plain`]:
//! numbers as decimal strings, dates as ISO text, people and lookups as objects with an `id` and a
//! `name` or `shown`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, Time};

use crate::fields::ColumnKind;
use crate::values::{DecimalParts, check_plain, missing};
use crate::views::MAX_FRACTION_DIGITS;

/// The separator between several values written as one text.
const JOIN: &str = "; ";

/// No rule turns values of one kind into values of the other.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("values of {from:?} cannot be converted to {to:?}")]
pub struct NoConversion {
    /// The kind the values have.
    pub from: ColumnKind,
    /// The kind they were to become.
    pub to: ColumnKind,
}

/// How the values of one column become the values of its replacement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum ConvertRule {
    /// A conversion decided by the two kinds alone.
    Plain {
        /// The kind the values have.
        from: ColumnKind,
        /// The kind they become.
        to: ColumnKind,
    },
    /// A conversion between choice columns, through renamed and removed choices.
    Choices {
        /// The kind the values have.
        from: ColumnKind,
        /// The kind they become.
        to: ColumnKind,
        /// The new name of each renamed choice, or `None` for a choice that was removed.
        renames: BTreeMap<String, Option<String>>,
    },
    /// Several rules one after the other, made by [`compose`].
    Chain {
        /// The rules in order; each one's target is the next one's source.
        rules: Vec<ConvertRule>,
    },
}

impl ConvertRule {
    /// The kind the rule reads.
    #[must_use]
    pub fn from_kind(&self) -> Option<&ColumnKind> {
        match self {
            Self::Plain { from, .. } | Self::Choices { from, .. } => Some(from),
            Self::Chain { rules } => rules.first().and_then(Self::from_kind),
        }
    }

    /// The kind the rule writes.
    #[must_use]
    pub fn to_kind(&self) -> Option<&ColumnKind> {
        match self {
            Self::Plain { to, .. } | Self::Choices { to, .. } => Some(to),
            Self::Chain { rules } => rules.last().and_then(Self::to_kind),
        }
    }
}

/// What a rule makes of one value.
#[derive(Clone, Debug, PartialEq)]
pub enum Converted {
    /// The value in the new kind, in its stored form.
    Value(Value),
    /// The value was empty and stays empty.
    Empty,
    /// The value does not fit the new kind; it is flagged and its old value kept.
    Unconvertible,
}

/// The rule for turning values of `from` into values of `to`. `renames` is only read between
/// choice kinds: the new name of each renamed choice, or `None` for one that was removed.
///
/// # Errors
/// Returns [`NoConversion`] when no rule exists for the pair.
pub fn rule_for(
    from: &ColumnKind,
    to: &ColumnKind,
    renames: &BTreeMap<String, Option<String>>,
) -> Result<ConvertRule, NoConversion> {
    use ColumnKind::{Choice, Currency, Date, Lookup, Number, Person, Text, YesNo};
    let plain = || ConvertRule::Plain {
        from: from.clone(),
        to: to.clone(),
    };
    match (from, to) {
        (_, Text { .. })
        | (Text { .. } | Number { .. } | Currency { .. }, Number { .. } | Currency { .. })
        | (Text { .. } | Date { .. }, Date { .. })
        | (Text { .. } | YesNo { .. }, YesNo { .. })
        | (Text { .. }, Choice { .. })
        | (Person { .. }, Person { .. }) => Ok(plain()),
        (Lookup { list: before, .. }, Lookup { list: after, .. }) if before == after => Ok(plain()),
        (Choice { .. }, Choice { .. }) => Ok(ConvertRule::Choices {
            from: from.clone(),
            to: to.clone(),
            renames: renames.clone(),
        }),
        _ => Err(NoConversion {
            from: from.clone(),
            to: to.clone(),
        }),
    }
}

/// The rule that does `first` and then `then`.
///
/// # Errors
/// Returns [`NoConversion`] when `first` does not end in the kind `then` starts from.
pub fn compose(first: &ConvertRule, then: &ConvertRule) -> Result<ConvertRule, NoConversion> {
    let middle_matches = first.to_kind() == then.from_kind();
    let (Some(_), Some(_), true) = (first.from_kind(), then.to_kind(), middle_matches) else {
        return Err(NoConversion {
            from: first
                .from_kind()
                .or_else(|| then.from_kind())
                .cloned()
                .unwrap_or(ColumnKind::YesNo { default: false }),
            to: then
                .to_kind()
                .or_else(|| first.to_kind())
                .cloned()
                .unwrap_or(ColumnKind::YesNo { default: false }),
        });
    };
    let mut rules = Vec::new();
    for rule in [first, then] {
        match rule {
            ConvertRule::Chain { rules: inner } => rules.extend(inner.iter().cloned()),
            other => rules.push(other.clone()),
        }
    }
    Ok(ConvertRule::Chain { rules })
}

/// Whether changing a column from `from` to `to` needs no replacement: nothing stored changes
/// meaning. That is an identical kind, longer text of the same shape, and choices that keep every
/// existing value (reordered, recoloured or added to).
#[must_use]
pub fn in_place(from: &ColumnKind, to: &ColumnKind) -> bool {
    match (from, to) {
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
                && old_choices
                    .iter()
                    .all(|old| new_choices.iter().any(|new| new.value == old.value))
        }
        _ => from == to,
    }
}

/// Applies `rule` to one stored value.
#[must_use]
pub fn convert(rule: &ConvertRule, value: &Value) -> Converted {
    match rule {
        ConvertRule::Plain { from, to } => convert_plain(from, to, value),
        ConvertRule::Choices { from, to, renames } => convert_choices(from, to, renames, value),
        ConvertRule::Chain { rules } => {
            let mut current = value.clone();
            let mut last = Converted::Empty;
            for step in rules {
                last = convert(step, &current);
                match &last {
                    Converted::Value(next) => current = next.clone(),
                    Converted::Empty => current = Value::Null,
                    Converted::Unconvertible => return Converted::Unconvertible,
                }
            }
            last
        }
    }
}

fn convert_plain(from: &ColumnKind, to: &ColumnKind, value: &Value) -> Converted {
    if missing(value) || value.as_str().is_some_and(|text| text.trim().is_empty()) {
        return match (from, to) {
            (ColumnKind::Text { .. }, ColumnKind::YesNo { default }) => {
                Converted::Value(Value::Bool(*default))
            }
            _ => Converted::Empty,
        };
    }
    match (from, to) {
        (_, ColumnKind::Text { .. }) => {
            let shown = shown_text(value);
            if shown.is_empty() {
                return Converted::Empty;
            }
            finish(check_plain(to, &Value::String(shown)).ok())
        }
        (
            ColumnKind::Text { .. } | ColumnKind::Number { .. } | ColumnKind::Currency { .. },
            ColumnKind::Number { .. } | ColumnKind::Currency { .. },
        ) => finish(amount(matches!(from, ColumnKind::Text { .. }), to, value)),
        (ColumnKind::Text { .. }, ColumnKind::Date { time }) => {
            finish(date_from_text(*time, value))
        }
        (ColumnKind::Date { time: before }, ColumnKind::Date { time: after }) => {
            finish(date_to_date(*before, *after, value))
        }
        (ColumnKind::Text { .. }, ColumnKind::YesNo { .. }) => finish(yes_no_from_text(value)),
        (ColumnKind::YesNo { .. }, ColumnKind::YesNo { .. }) => finish(check_plain(to, value).ok()),
        (ColumnKind::Text { .. }, ColumnKind::Choice { choices, multiple }) => {
            finish(choice_from_text(choices, *multiple, value))
        }
        (ColumnKind::Person { .. }, ColumnKind::Person { multiple, .. }) => {
            finish(reshape_people(*multiple, value))
        }
        (ColumnKind::Lookup { .. }, ColumnKind::Lookup { .. }) => Converted::Value(value.clone()),
        _ => Converted::Unconvertible,
    }
}

fn finish(value: Option<Value>) -> Converted {
    value.map_or(Converted::Unconvertible, Converted::Value)
}

/// A value as a person would read it: the text, `Yes` or `No`, a decimal, or the shown text of a
/// person or item; several values joined with `; `.
fn shown_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "Yes".to_owned(),
        Value::Bool(false) => "No".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items
            .iter()
            .map(shown_text)
            .filter(|shown| !shown.is_empty())
            .collect::<Vec<_>>()
            .join(JOIN),
        Value::Object(fields) => ["shown", "name", "id"]
            .iter()
            .find_map(|key| fields.get(*key).and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned(),
        Value::Null => String::new(),
    }
}

/// The text of an amount typed by a person: spaces and commas dropped, and one `£`, `$` or `€`
/// after the sign.
fn clean_amount(text: &str) -> String {
    let compact = text
        .chars()
        .filter(|character| !character.is_whitespace() && *character != ',')
        .collect::<String>();
    let (sign, unsigned) = match compact.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", compact.strip_prefix('+').unwrap_or(&compact)),
    };
    let digits = unsigned.strip_prefix(['£', '$', '€']).unwrap_or(unsigned);
    format!("{sign}{digits}")
}

fn amount(from_text: bool, to: &ColumnKind, value: &Value) -> Option<Value> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    let text = if from_text { clean_amount(&text) } else { text };
    let parts = DecimalParts::parse(&text)?;
    let (places, fixed) = match to {
        ColumnKind::Number {
            decimals: Some(places),
            ..
        }
        | ColumnKind::Currency {
            decimals: places, ..
        } => (usize::from(*places), true),
        _ => (MAX_FRACTION_DIGITS, false),
    };
    let rounded = round(&parts, places)?;
    check_plain(
        to,
        &Value::String(rounded.canonical(fixed.then_some(places))),
    )
    .ok()
}

/// Rounds half away from zero to `places` fraction digits.
fn round(parts: &DecimalParts, places: usize) -> Option<DecimalParts> {
    let text = parts.canonical(None);
    let (sign, unsigned) = text
        .strip_prefix('-')
        .map_or(("", text.as_str()), |rest| ("-", rest));
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let Some((kept, dropped)) = fraction.split_at_checked(places) else {
        return DecimalParts::parse(&text);
    };
    let mut digits = whole.bytes().chain(kept.bytes()).collect::<Vec<_>>();
    if dropped.bytes().next().is_some_and(|digit| digit >= b'5') {
        let mut carry = true;
        for digit in digits.iter_mut().rev() {
            if *digit == b'9' {
                *digit = b'0';
            } else {
                *digit = digit.saturating_add(1);
                carry = false;
                break;
            }
        }
        if carry {
            digits.insert(0, b'1');
        }
    }
    let digits = String::from_utf8(digits).ok()?;
    let (whole, fraction) = digits.split_at_checked(digits.len().checked_sub(places)?)?;
    let joined = if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    };
    DecimalParts::parse(&joined)
}

fn date_from_text(time: bool, value: &Value) -> Option<Value> {
    let text = value.as_str()?.trim();
    let plain = ColumnKind::Date { time: false };
    if !time {
        return check_plain(&plain, &Value::String(text.to_owned())).ok();
    }
    if let Ok(date) = check_plain(&plain, &Value::String(text.to_owned())) {
        return midnight(&date);
    }
    check_plain(
        &ColumnKind::Date { time: true },
        &Value::String(text.to_owned()),
    )
    .ok()
}

fn date_to_date(before: bool, after: bool, value: &Value) -> Option<Value> {
    match (before, after) {
        (false, true) => midnight(&check_plain(&ColumnKind::Date { time: false }, value).ok()?),
        (true, false) => {
            let instant = check_plain(&ColumnKind::Date { time: true }, value).ok()?;
            let day = instant.as_str()?.get(..10)?;
            check_plain(
                &ColumnKind::Date { time: false },
                &Value::String(day.to_owned()),
            )
            .ok()
        }
        _ => check_plain(&ColumnKind::Date { time: after }, value).ok(),
    }
}

/// A stored date at 00:00:00 UTC as a stored date and time.
fn midnight(date: &Value) -> Option<Value> {
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]").ok()?;
    let day = Date::parse(date.as_str()?, &format).ok()?;
    let instant = OffsetDateTime::new_utc(day, Time::MIDNIGHT);
    instant.format(&Rfc3339).ok().map(Value::String)
}

fn yes_no_from_text(value: &Value) -> Option<Value> {
    match value.as_str()?.trim().to_lowercase().as_str() {
        "yes" | "true" | "1" => Some(Value::Bool(true)),
        "no" | "false" | "0" => Some(Value::Bool(false)),
        _ => None,
    }
}

fn choice_from_text(
    choices: &[crate::fields::Choice],
    multiple: bool,
    value: &Value,
) -> Option<Value> {
    let text = value.as_str()?.trim();
    let find = |wanted: &str| {
        choices
            .iter()
            .find(|choice| choice.value.to_lowercase() == wanted.to_lowercase())
            .map(|choice| choice.value.clone())
    };
    let mut found = Vec::new();
    if let Some(whole) = find(text).filter(|_| !multiple) {
        found.push(whole);
    } else {
        for part in text
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            let choice = find(part)?;
            if !found.contains(&choice) {
                found.push(choice);
            }
        }
    }
    shape_strings(multiple, found)
}

/// Several strings as the stored value of a choice column: an array, or the one string.
fn shape_strings(multiple: bool, mut values: Vec<String>) -> Option<Value> {
    if multiple {
        return Some(Value::Array(
            values.into_iter().map(Value::String).collect(),
        ));
    }
    match (values.pop(), values.is_empty()) {
        (Some(only), true) => Some(Value::String(only)),
        _ => None,
    }
}

fn convert_choices(
    from: &ColumnKind,
    to: &ColumnKind,
    renames: &BTreeMap<String, Option<String>>,
    value: &Value,
) -> Converted {
    if missing(value) {
        return Converted::Empty;
    }
    let (ColumnKind::Choice { .. }, ColumnKind::Choice { multiple, .. }) = (from, to) else {
        return Converted::Unconvertible;
    };
    let selected = match value {
        Value::String(only) => vec![only.as_str()],
        Value::Array(items) => {
            let mut texts = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Converted::Unconvertible;
                };
                texts.push(text);
            }
            texts
        }
        _ => return Converted::Unconvertible,
    };
    let mut mapped: Vec<String> = Vec::new();
    for old in selected {
        let new = match renames.get(old) {
            Some(Some(renamed)) => renamed.clone(),
            Some(None) => return Converted::Unconvertible,
            None => old.to_owned(),
        };
        if !mapped.contains(&new) {
            mapped.push(new);
        }
    }
    if mapped.is_empty() {
        return Converted::Empty;
    }
    shape_strings(*multiple, mapped)
        .and_then(|shaped| check_plain(to, &shaped).ok())
        .map_or(Converted::Unconvertible, Converted::Value)
}

fn reshape_people(multiple: bool, value: &Value) -> Option<Value> {
    let mut people: Vec<Value> = Vec::new();
    let items = match value {
        Value::Array(items) => items.clone(),
        other @ Value::Object(_) => vec![other.clone()],
        _ => return None,
    };
    for item in items {
        let id = item.get("id");
        if !item.is_object() || id.is_none() {
            return None;
        }
        if !people.iter().any(|known| known.get("id") == id) {
            people.push(item);
        }
    }
    if multiple {
        return Some(Value::Array(people));
    }
    match (people.pop(), people.is_empty()) {
        (Some(only), true) => Some(only),
        _ => None,
    }
}
