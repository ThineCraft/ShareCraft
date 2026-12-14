#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use table_core::{
    ColumnKind, Condition, Decimal, Direction, Draft, RelativePeriod, Unit, condition,
};
use uuid::Uuid;

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn number() -> ColumnKind {
    ColumnKind::Number {
        decimals: None,
        min: None,
        max: None,
    }
}

fn date() -> ColumnKind {
    ColumnKind::Date { time: false }
}

fn range(min: &str, max: &str) -> Draft {
    Draft::Range {
        min: min.into(),
        max: max.into(),
    }
}

fn between(from: &str, to: &str) -> Draft {
    Draft::Between {
        from: from.into(),
        to: to.into(),
    }
}

#[test]
fn empty_range_is_no_condition() {
    assert_eq!(condition(&number(), &range("", "")), Ok(None));
}

#[test]
fn range_ends_are_inclusive_and_either_end_may_be_open() {
    assert_eq!(
        condition(&number(), &range("0", "0")),
        Ok(Some(Condition::Range {
            min: Some(decimal("0")),
            max: Some(decimal("0")),
        }))
    );
    assert_eq!(
        condition(&number(), &range("2", "")),
        Ok(Some(Condition::Range {
            min: Some(decimal("2")),
            max: None,
        }))
    );
    assert_eq!(
        condition(&number(), &range("", "-1")),
        Ok(Some(Condition::Range {
            min: None,
            max: Some(decimal("-1")),
        }))
    );
}

#[test]
fn range_stores_canonical_decimal_text() {
    assert_eq!(
        condition(&number(), &range("-0.0", " 1.50 ")),
        Ok(Some(Condition::Range {
            min: Some(decimal("0")),
            max: Some(decimal("1.5")),
        }))
    );
}

#[test]
fn range_refuses_first_above_second() {
    assert_eq!(
        condition(&number(), &range("5", "3")),
        Err("The first value must not be more than the second.".into())
    );
    assert_eq!(
        condition(&date(), &between("2026-12-05", "2026-12-03")),
        Err("The first value must not be more than the second.".into())
    );
}

#[test]
fn range_refuses_text_that_is_not_a_decimal() {
    assert_eq!(
        condition(&number(), &range("abc", "")),
        Err("Enter a decimal number.".into())
    );
    assert_eq!(
        condition(&number(), &range("1,5", "")),
        Err("Enter a decimal number.".into())
    );
}

/// The dialog names what the save would refuse.
#[test]
fn a_filter_over_the_length_limits_says_so() {
    let currency = ColumnKind::Currency {
        code: "EUR".into(),
        decimals: 2,
    };
    let text = ColumnKind::Text {
        multiline: false,
        max_length: 255,
    };
    for (kind, draft, expected) in [
        (
            number(),
            range("0.12345678901", ""),
            "Enter no more than 10 digits after the decimal point.",
        ),
        (
            number(),
            range("", &"9".repeat(1001)),
            "Use at most 1,000 characters.",
        ),
        (
            currency,
            range("1234567890123456", ""),
            "Enter no more than 15 digits before the decimal point.",
        ),
        (
            text,
            Draft::Contains {
                text: "a\0b".into(),
            },
            "Text cannot contain a NUL character.",
        ),
    ] {
        assert_eq!(condition(&kind, &draft), Err(expected.into()));
    }
}

#[test]
fn between_dates_with_either_end_open() {
    assert_eq!(condition(&date(), &between("", "")), Ok(None));
    assert_eq!(
        condition(&date(), &between("2026-12-01", "")),
        Ok(Some(Condition::Between {
            from: Some("2026-12-01".into()),
            to: None,
        }))
    );
    assert_eq!(
        condition(&date(), &between("", "2026-12-31")),
        Ok(Some(Condition::Between {
            from: None,
            to: Some("2026-12-31".into()),
        }))
    );
}

#[test]
fn counted_relative_count_must_be_one_to_999() {
    for count in ["0", "1000", "", "abc"] {
        assert_eq!(
            condition(
                &date(),
                &Draft::RelativeCount {
                    direction: Direction::Last,
                    count: count.into(),
                    unit: Unit::Week,
                },
            ),
            Err("Enter a number from 1 to 999.".into())
        );
    }
    assert_eq!(
        condition(
            &date(),
            &Draft::RelativeCount {
                direction: Direction::Next,
                count: "3".into(),
                unit: Unit::Month,
            },
        ),
        Ok(Some(Condition::RelativeCount {
            direction: Direction::Next,
            count: 3,
            unit: Unit::Month,
        }))
    );
}

#[test]
fn relative_period_is_always_a_condition() {
    assert_eq!(
        condition(
            &date(),
            &Draft::Relative {
                period: RelativePeriod::ThisYear,
            },
        ),
        Ok(Some(Condition::Relative {
            period: RelativePeriod::ThisYear,
        }))
    );
}

#[test]
fn ticked_values_are_capped_at_200() {
    let ids: Vec<Uuid> = (0..201).map(Uuid::from_u128).collect();
    let person = ColumnKind::Person {
        multiple: true,
        groups: false,
    };
    assert_eq!(
        condition(&person, &Draft::AnyOfIds { ids }),
        Err("Choose at most 200.".into())
    );
    assert_eq!(
        condition(&person, &Draft::AnyOfIds { ids: Vec::new() }),
        Ok(None)
    );
}

#[test]
fn contains_text_and_yes_no_and_choices() {
    let text = ColumnKind::Text {
        multiline: false,
        max_length: 255,
    };
    assert_eq!(
        condition(
            &text,
            &Draft::Contains {
                text: "urgent".into()
            }
        ),
        Ok(Some(Condition::Contains {
            text: "urgent".into()
        }))
    );
    assert_eq!(
        condition(&text, &Draft::Contains { text: "".into() }),
        Ok(None)
    );
    let yes_no = ColumnKind::YesNo { default: false };
    assert_eq!(condition(&yes_no, &Draft::Is { value: None }), Ok(None));
    assert_eq!(
        condition(&yes_no, &Draft::Is { value: Some(true) }),
        Ok(Some(Condition::Is { value: true }))
    );
    let choice = ColumnKind::Choice {
        choices: Vec::new(),
        multiple: true,
    };
    assert_eq!(
        condition(
            &choice,
            &Draft::AnyOf {
                values: vec!["New".into()]
            }
        ),
        Ok(Some(Condition::AnyOf {
            values: vec!["New".into()]
        }))
    );
}

#[test]
fn contains_text_is_limited_to_1000_characters() {
    let text = ColumnKind::Text {
        multiline: false,
        max_length: 255,
    };
    let longest = "é".repeat(1000);
    assert_eq!(
        condition(
            &text,
            &Draft::Contains {
                text: longest.clone()
            }
        ),
        Ok(Some(Condition::Contains { text: longest }))
    );
    let too_long = "é".repeat(1001);
    assert_eq!(
        condition(&text, &Draft::Contains { text: too_long }),
        Err("Use at most 1,000 characters.".to_owned())
    );
}

#[test]
fn a_draft_that_does_not_suit_the_column_is_refused() {
    let text = ColumnKind::Text {
        multiline: false,
        max_length: 255,
    };
    assert!(condition(&text, &range("1", "2")).is_err());
    assert!(condition(&number(), &Draft::Contains { text: "x".into() }).is_err());
    assert!(
        condition(
            &text,
            &Draft::Relative {
                period: RelativePeriod::Today
            }
        )
        .is_err()
    );
}
