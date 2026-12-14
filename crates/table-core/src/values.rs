//! Value checks for the plain column kinds, and decimal text read and written the same way wherever
//! a column stores it.

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::{Number, Value};
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, UtcOffset};

use crate::fields::{ColumnKind, Decimal};
use crate::views::MAX_FRACTION_DIGITS;

/// A decimal number split into its sign, whole digits and fraction digits. Leading zeros of the
/// whole part and trailing zeros of the fraction are dropped, and zero is never negative.
pub struct DecimalParts {
    negative: bool,
    whole: String,
    fraction: String,
}

impl DecimalParts {
    /// Reads an optionally signed decimal such as `-12.50`, `+3` or `.5`; `None` for anything
    /// else, such as spaces, a comma or an exponent.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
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

    /// How many digits precede the decimal point, without leading zeros.
    #[must_use]
    pub fn whole_places(&self) -> usize {
        self.whole.len()
    }

    /// How many digits follow the decimal point, without trailing zeros.
    #[must_use]
    pub fn fraction_places(&self) -> usize {
        self.fraction.len()
    }

    /// The stored text: the fraction padded with zeros to `decimals` places when given.
    #[must_use]
    pub fn canonical(&self, decimals: Option<usize>) -> String {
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

    /// Orders two decimal numbers by value.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Ordering {
        match (self.negative, other.negative) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => {
                let magnitude = compare_magnitude(self, other);
                if self.negative {
                    magnitude.reverse()
                } else {
                    magnitude
                }
            }
        }
    }
}

/// Orders `value` against a stored bound. A bound that does not parse compares as equal.
#[must_use]
pub fn compare_decimal(value: &DecimalParts, bound: &Decimal) -> Ordering {
    DecimalParts::parse(bound.as_str()).map_or(Ordering::Equal, |bound| value.compare(&bound))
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

/// The most digits before the decimal point of an amount of money.
pub(crate) const MAX_WHOLE_DIGITS: usize = 15;
/// The sentence for a fraction that is too long in a number field without fixed decimals.
pub(crate) const TOO_LONG_FRACTION: &str = "Enter no more than 10 digits after the decimal point.";
/// The sentence for an amount of money with too many digits before the decimal point.
pub(crate) const TOO_LONG_WHOLE: &str = "Enter no more than 15 digits before the decimal point.";
/// The sentence for a text with U+0000, which the database can't hold.
pub(crate) const NUL_IN_TEXT: &str = "Text cannot contain a NUL character.";

/// Whether a value is absent for the purpose of a required field: null, empty text or no items.
#[must_use]
pub fn missing(value: &Value) -> bool {
    value.is_null()
        || value.as_str().is_some_and(str::is_empty)
        || value.as_array().is_some_and(Vec::is_empty)
}

/// Checks a value of a plain column kind and returns it in the form it is stored. A null value is
/// always accepted. Person and lookup kinds are checked by the page or server that knows their
/// people and items, so they are refused here.
///
/// # Errors
/// Returns the sentence to show the person when the value is not allowed.
pub fn check_plain(kind: &ColumnKind, value: &Value) -> Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    match kind {
        ColumnKind::Text {
            multiline,
            max_length,
        } => {
            let text = value.as_str().ok_or_else(|| "Enter text.".to_owned())?;
            if !multiline && text.contains(['\r', '\n']) {
                return Err("Enter one line of text.".to_owned());
            }
            if text.contains('\0') {
                return Err(NUL_IN_TEXT.to_owned());
            }
            let length = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
            if length > *max_length {
                return Err(format!("Use {max_length} characters or fewer."));
            }
            Ok(Value::String(text.to_owned()))
        }
        ColumnKind::Number { decimals, min, max } => {
            let text = decimal_text(value)?;
            let parts =
                DecimalParts::parse(&text).ok_or_else(|| "Enter a decimal number.".to_owned())?;
            if let Some(places) = decimals
                && parts.fraction_places() > usize::from(*places)
            {
                return Err(format!("Use at most {places} decimal places."));
            }
            if decimals.is_none() && parts.fraction_places() > MAX_FRACTION_DIGITS {
                return Err(TOO_LONG_FRACTION.to_owned());
            }
            if let Some(bound) = min
                && compare_decimal(&parts, bound) == Ordering::Less
            {
                return Err(format!("Enter {bound} or more."));
            }
            if let Some(bound) = max
                && compare_decimal(&parts, bound) == Ordering::Greater
            {
                return Err(format!("Enter {bound} or less."));
            }
            Ok(Value::String(parts.canonical(decimals.map(usize::from))))
        }
        ColumnKind::Currency { decimals, .. } => {
            let text = decimal_text(value)?;
            let parts =
                DecimalParts::parse(&text).ok_or_else(|| "Enter a decimal amount.".to_owned())?;
            if parts.fraction_places() > usize::from(*decimals) || *decimals > 4 {
                return Err(format!("Use at most {decimals} decimal places."));
            }
            if parts.whole_places() > MAX_WHOLE_DIGITS {
                return Err(TOO_LONG_WHOLE.to_owned());
            }
            Ok(Value::String(parts.canonical(Some(usize::from(*decimals)))))
        }
        ColumnKind::Date { time: false } => {
            let text = value
                .as_str()
                .ok_or_else(|| "Enter a date as YYYY-MM-DD.".to_owned())?;
            let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
                .map_err(|error| error.to_string())?;
            let date = Date::parse(text, &format)
                .map_err(|_| "Enter a real date as YYYY-MM-DD.".to_owned())?;
            if !(1..=9999).contains(&date.year()) {
                return Err("Enter a year from 0001 through 9999.".to_owned());
            }
            Ok(Value::String(text.to_owned()))
        }
        ColumnKind::Date { time: true } => {
            let text = value
                .as_str()
                .ok_or_else(|| "Enter a date and time with its time zone.".to_owned())?;
            let instant = OffsetDateTime::parse(text, &Rfc3339)
                .map_err(|_| "Enter a real date and time with its time zone.".to_owned())?;
            let instant = instant
                .checked_to_offset(UtcOffset::UTC)
                .ok_or_else(|| "Enter a year from 0001 through 9999.".to_owned())?
                .replace_nanosecond(0)
                .map_err(|error| error.to_string())?;
            if !(1..=9999).contains(&instant.year()) {
                return Err("Enter a year from 0001 through 9999.".to_owned());
            }
            instant
                .format(&Rfc3339)
                .map(Value::String)
                .map_err(|error| error.to_string())
        }
        ColumnKind::YesNo { .. } => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| "Choose yes or no.".to_owned()),
        ColumnKind::Choice { choices, multiple } => {
            let allowed = choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<HashSet<_>>();
            if *multiple {
                let selected = value
                    .as_array()
                    .ok_or_else(|| "Choose values from the list.".to_owned())?;
                let mut seen = HashSet::new();
                if selected.iter().any(|choice| {
                    choice.as_str().is_none_or(|choice| {
                        choice.contains('\0') || !allowed.contains(choice) || !seen.insert(choice)
                    })
                }) {
                    return Err("Choose values from the list.".to_owned());
                }
                Ok(Value::Array(selected.clone()))
            } else {
                let selected = value
                    .as_str()
                    .filter(|choice| !choice.contains('\0') && allowed.contains(*choice))
                    .ok_or_else(|| "Choose a value from the list.".to_owned())?;
                Ok(Value::String(selected.to_owned()))
            }
        }
        ColumnKind::Person { .. } | ColumnKind::Lookup { .. } => {
            Err("Choose a person or item from the form.".to_owned())
        }
    }
}

/// Reads text typed into a field of a plain kind. Spaces around the text are ignored except in
/// text fields, empty text is null, and then `check_plain` decides. Several choices, people and
/// lookups are chosen in the form, so they are refused here.
///
/// # Errors
/// Returns the sentence to show the person when the typed text is not allowed.
pub fn parse_typed(kind: &ColumnKind, text: &str) -> Result<Value, String> {
    match kind {
        ColumnKind::Choice { multiple: true, .. } => {
            Err("Choose one or more values from the list in the form.".to_owned())
        }
        ColumnKind::Person { .. } | ColumnKind::Lookup { .. } => {
            Err("Choose a person or item from the form.".to_owned())
        }
        ColumnKind::Text { .. } => typed_value(kind, text),
        _ => typed_value(kind, text.trim()),
    }
}

fn typed_value(kind: &ColumnKind, text: &str) -> Result<Value, String> {
    if text.is_empty() {
        return Ok(Value::Null);
    }
    check_plain(kind, &Value::String(text.to_owned()))
}

fn decimal_text(value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(plain_json_number(number)),
        _ => Err("Enter a decimal number.".to_owned()),
    }
}

/// Writes a JSON number as plain decimal text, without an exponent.
fn plain_json_number(number: &Number) -> String {
    let text = number.to_string();
    let Some((mantissa, exponent)) = text.split_once(['e', 'E']) else {
        return text;
    };
    let exponent = exponent.parse::<i32>().unwrap_or_default();
    let (sign, unsigned) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |unsigned| ("-", unsigned));
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = format!("{whole}{fraction}");
    let point = i32::try_from(whole.len())
        .unwrap_or(i32::MAX)
        .saturating_add(exponent);
    if point <= 0 {
        let zeros = usize::try_from(point.unsigned_abs()).unwrap_or(0);
        format!("{sign}0.{}{digits}", "0".repeat(zeros))
    } else if let Ok(point) = usize::try_from(point)
        && let Some((head, tail)) = digits.split_at_checked(point)
        && !tail.is_empty()
    {
        format!("{sign}{head}.{tail}")
    } else {
        let zeros = usize::try_from(point)
            .unwrap_or(0)
            .saturating_sub(digits.len());
        format!("{sign}{digits}{}", "0".repeat(zeros))
    }
}
