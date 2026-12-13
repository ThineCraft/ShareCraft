//! What a filter dialog holds for one column, turned into the condition a view stores.

use std::cmp::Ordering;

use jiff::civil::Date;
use serde::Deserialize;
use uuid::Uuid;

use crate::fields::{ColumnKind, Decimal};
use crate::fit::{BoundValue, bound_parses, parse_bound};
use crate::values::{
    DecimalParts, MAX_WHOLE_DIGITS, NUL_IN_TEXT, TOO_LONG_FRACTION, TOO_LONG_WHOLE, compare_decimal,
};
use crate::views::{
    Condition, Direction, MAX_FRACTION_DIGITS, MAX_RELATIVE_COUNT, MAX_TEXT_CHARS,
    MAX_TICKED_VALUES, RelativePeriod, Unit,
};

/// What a filter dialog holds for one column. Text is kept as typed.
///
/// As JSON it is an object whose `kind` names the variant, read with
/// [`read_tagged`](crate::read_tagged).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Draft {
    /// Text to find, for a text column.
    Contains {
        /// The text as typed.
        text: String,
    },
    /// A number or currency range; either end may be empty.
    Range {
        /// The lower bound as typed, or empty.
        min: String,
        /// The upper bound as typed, or empty.
        max: String,
    },
    /// A date range from date boxes; either end may be empty.
    Between {
        /// The first day as typed, or empty.
        from: String,
        /// The last day as typed, or empty.
        to: String,
    },
    /// A named period for a date column.
    Relative {
        /// The period chosen.
        period: RelativePeriod,
    },
    /// The last or next count of units, for a date column.
    RelativeCount {
        /// Whether the period looks back or ahead.
        direction: Direction,
        /// The count as typed.
        count: String,
        /// The unit chosen.
        unit: Unit,
    },
    /// A yes or no answer; `None` when nothing is chosen.
    Is {
        /// The required value, if any.
        value: Option<bool>,
    },
    /// Ticked choice values.
    AnyOf {
        /// The ticked values.
        values: Vec<String>,
    },
    /// Ticked person or lookup identifiers.
    AnyOfIds {
        /// The ticked identifiers.
        ids: Vec<Uuid>,
    },
}

const NOT_A_DECIMAL: &str = "Enter a decimal number.";
const NOT_A_DATE: &str = "Enter a date, such as 2026-12-05.";
const FIRST_AFTER_SECOND: &str = "The first value must not be more than the second.";
const COUNT_OUT_OF_RANGE: &str = "Enter a number from 1 to 999.";
const TOO_MANY_TICKED: &str = "Choose at most 200.";
const TOO_LONG_TEXT: &str = "Use at most 1,000 characters.";
const DOES_NOT_SUIT: &str = "This filter does not suit this column.";

/// The condition a filter dialog's draft stands for, `None` when it is empty.
///
/// # Errors
/// Returns a plain sentence to show beside the dialog when the draft is not valid for the column's
/// kind, or when a value is not a number, a date or a count in range.
pub fn condition(kind: &ColumnKind, draft: &Draft) -> Result<Option<Condition>, String> {
    match (kind, draft) {
        (ColumnKind::Text { .. }, Draft::Contains { text }) => {
            if text.chars().count() > MAX_TEXT_CHARS {
                return Err(TOO_LONG_TEXT.into());
            }
            if text.contains('\0') {
                return Err(NUL_IN_TEXT.into());
            }
            Ok((!text.is_empty()).then(|| Condition::Contains { text: text.clone() }))
        }
        (ColumnKind::Number { .. } | ColumnKind::Currency { .. }, Draft::Range { min, max }) => {
            decimal_range(kind, min, max)
        }
        (ColumnKind::Date { .. }, Draft::Between { from, to }) => date_range(from, to),
        (ColumnKind::Date { .. }, Draft::Relative { period }) => {
            Ok(Some(Condition::Relative { period: *period }))
        }
        (
            ColumnKind::Date { .. },
            Draft::RelativeCount {
                direction,
                count,
                unit,
            },
        ) => Ok(Some(Condition::RelativeCount {
            direction: *direction,
            count: count_value(count)?,
            unit: *unit,
        })),
        (ColumnKind::YesNo { .. }, Draft::Is { value }) => {
            Ok(value.map(|value| Condition::Is { value }))
        }
        (ColumnKind::Choice { .. }, Draft::AnyOf { values }) => {
            ticked(values.len())?;
            Ok((!values.is_empty()).then(|| Condition::AnyOf {
                values: values.clone(),
            }))
        }
        (ColumnKind::Person { .. } | ColumnKind::Lookup { .. }, Draft::AnyOfIds { ids }) => {
            ticked(ids.len())?;
            Ok((!ids.is_empty()).then(|| Condition::AnyOfIds { ids: ids.clone() }))
        }
        _ => Err(DOES_NOT_SUIT.into()),
    }
}

fn ticked(count: usize) -> Result<(), String> {
    if count > MAX_TICKED_VALUES {
        Err(TOO_MANY_TICKED.into())
    } else {
        Ok(())
    }
}

fn count_value(text: &str) -> Result<u16, String> {
    text.trim()
        .parse::<u16>()
        .ok()
        .filter(|count| (1..=MAX_RELATIVE_COUNT).contains(count))
        .ok_or_else(|| COUNT_OUT_OF_RANGE.into())
}

/// One decimal end of a range, stored as canonical text; `None` when the end is empty.
fn decimal_end(kind: &ColumnKind, text: &str) -> Result<Option<Decimal>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let parts = DecimalParts::parse(text).ok_or_else(|| NOT_A_DECIMAL.to_owned())?;
    if parts.fraction_places() > MAX_FRACTION_DIGITS {
        return Err(TOO_LONG_FRACTION.into());
    }
    if matches!(kind, ColumnKind::Currency { .. }) && parts.whole_places() > MAX_WHOLE_DIGITS {
        return Err(TOO_LONG_WHOLE.into());
    }
    let text = parts.canonical(None);
    if text.len() > MAX_TEXT_CHARS {
        return Err(TOO_LONG_TEXT.into());
    }
    text.parse::<Decimal>()
        .map(Some)
        .map_err(|_| NOT_A_DECIMAL.into())
}

fn decimal_range(kind: &ColumnKind, min: &str, max: &str) -> Result<Option<Condition>, String> {
    let min = decimal_end(kind, min)?;
    let max = decimal_end(kind, max)?;
    if let (Some(low), Some(high)) = (&min, &max)
        && DecimalParts::parse(low.as_str())
            .is_some_and(|low| compare_decimal(&low, high) == Ordering::Greater)
    {
        return Err(FIRST_AFTER_SECOND.into());
    }
    Ok((min.is_some() || max.is_some()).then_some(Condition::Range { min, max }))
}

/// One date end of a range from a date box; `None` when the end is empty.
fn date_end(text: &str) -> Result<Option<Date>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    match parse_bound(text) {
        Some(BoundValue::Date(date)) if bound_parses(text) => Ok(Some(date)),
        _ => Err(NOT_A_DATE.into()),
    }
}

fn date_range(from: &str, to: &str) -> Result<Option<Condition>, String> {
    let first = date_end(from)?;
    let last = date_end(to)?;
    if let (Some(first), Some(last)) = (first, last)
        && first > last
    {
        return Err(FIRST_AFTER_SECOND.into());
    }
    Ok(
        (first.is_some() || last.is_some()).then(|| Condition::Between {
            from: (first.is_some()).then(|| from.to_owned()),
            to: (last.is_some()).then(|| to.to_owned()),
        }),
    )
}
