//! Decimal text read and written the same way wherever a column stores it.

use std::cmp::Ordering;

use crate::fields::Decimal;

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
