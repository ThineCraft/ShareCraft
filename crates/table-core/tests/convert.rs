#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::collections::BTreeMap;

use serde_json::{Value, json};
use table_core::convert::{ConvertRule, Converted, compose, convert, in_place, rule_for};
use table_core::{Choice, ColumnKind};
use uuid::Uuid;

fn text(max_length: u32) -> ColumnKind {
    ColumnKind::Text {
        multiline: false,
        max_length,
    }
}

fn number(decimals: Option<u8>, max: Option<&str>) -> ColumnKind {
    ColumnKind::Number {
        decimals,
        min: None,
        max: max.map(|bound| bound.parse().unwrap()),
    }
}

fn currency(decimals: u8) -> ColumnKind {
    ColumnKind::Currency {
        code: "GBP".to_owned(),
        decimals,
    }
}

fn choices(values: &[&str], multiple: bool) -> ColumnKind {
    ColumnKind::Choice {
        choices: values
            .iter()
            .map(|value| Choice {
                value: (*value).to_owned(),
                colour: None,
            })
            .collect(),
        multiple,
    }
}

fn person(multiple: bool) -> ColumnKind {
    ColumnKind::Person {
        multiple,
        groups: false,
    }
}

fn run(from: &ColumnKind, to: &ColumnKind, value: &Value) -> Converted {
    let rule = rule_for(from, to, &BTreeMap::new()).unwrap();
    convert(&rule, value)
}

fn value(text: &str) -> Converted {
    Converted::Value(Value::String(text.to_owned()))
}

#[test]
fn text_to_currency_rounds_and_strips() {
    let to = currency(2);
    assert_eq!(run(&text(50), &to, &json!("£1,234.565")), value("1234.57"));
    assert_eq!(run(&text(50), &to, &json!(" $ 12 ")), value("12.00"));
    assert_eq!(run(&text(50), &to, &json!("-€0.005")), value("-0.01"));
    assert_eq!(run(&text(50), &to, &json!("n/a")), Converted::Unconvertible);
    assert_eq!(run(&text(50), &to, &json!("")), Converted::Empty);
    assert_eq!(run(&text(50), &to, &Value::Null), Converted::Empty);
    assert_eq!(
        run(&text(50), &number(Some(0), None), &json!("9.5")),
        value("10")
    );
    assert_eq!(
        run(&text(50), &number(Some(0), None), &json!("999.5")),
        value("1000")
    );
}

#[test]
fn number_limits_flag() {
    let to = number(None, Some("100"));
    assert_eq!(run(&text(50), &to, &json!("101")), Converted::Unconvertible);
    assert_eq!(run(&text(50), &to, &json!("100")), value("100"));
    assert_eq!(
        run(&number(None, None), &to, &json!("101")),
        Converted::Unconvertible
    );
    assert_eq!(
        run(&number(None, None), &currency(2), &json!("1.005")),
        value("1.01")
    );
    assert_eq!(
        run(&currency(2), &number(Some(0), None), &json!("3.50")),
        value("4")
    );
}

#[test]
fn date_to_datetime_is_midnight_utc() {
    assert_eq!(
        run(
            &ColumnKind::Date { time: false },
            &ColumnKind::Date { time: true },
            &json!("2026-12-19")
        ),
        value("2026-12-19T00:00:00Z")
    );
    assert_eq!(
        run(
            &text(50),
            &ColumnKind::Date { time: false },
            &json!("2026-12-19")
        ),
        value("2026-12-19")
    );
    assert_eq!(
        run(
            &text(50),
            &ColumnKind::Date { time: false },
            &json!("19/12/2026")
        ),
        Converted::Unconvertible
    );
    assert_eq!(
        run(
            &text(50),
            &ColumnKind::Date { time: true },
            &json!("2026-12-19T10:00:00.9+01:00")
        ),
        value("2026-12-19T09:00:00Z")
    );
}

#[test]
fn datetime_to_date_is_utc_date() {
    assert_eq!(
        run(
            &ColumnKind::Date { time: true },
            &ColumnKind::Date { time: false },
            &json!("2026-12-19T23:30:00-02:00")
        ),
        value("2026-12-20")
    );
}

#[test]
fn yes_no_from_text() {
    let to = ColumnKind::YesNo { default: true };
    assert_eq!(
        run(&text(9), &to, &json!(" NO ")),
        Converted::Value(json!(false))
    );
    assert_eq!(
        run(&text(9), &to, &json!("1")),
        Converted::Value(json!(true))
    );
    assert_eq!(
        run(&text(9), &to, &json!("")),
        Converted::Value(json!(true))
    );
    assert_eq!(
        run(&text(9), &to, &json!("maybe")),
        Converted::Unconvertible
    );
}

#[test]
fn choice_rename_and_removal() {
    let from = choices(&["Red", "Green", "Blue"], false);
    let to = choices(&["Crimson", "Green"], false);
    let renames = BTreeMap::from([
        ("Red".to_owned(), Some("Crimson".to_owned())),
        ("Blue".to_owned(), None),
    ]);
    let rule = rule_for(&from, &to, &renames).unwrap();
    assert_eq!(convert(&rule, &json!("Red")), value("Crimson"));
    assert_eq!(convert(&rule, &json!("Green")), value("Green"));
    assert_eq!(convert(&rule, &json!("Blue")), Converted::Unconvertible);
    assert_eq!(convert(&rule, &Value::Null), Converted::Empty);
}

#[test]
fn several_choices_to_one() {
    let from = choices(&["A", "B"], true);
    let to = choices(&["A", "B"], false);
    assert_eq!(run(&from, &to, &json!(["A"])), value("A"));
    assert_eq!(run(&from, &to, &json!([])), Converted::Empty);
    assert_eq!(
        run(&from, &to, &json!(["A", "B"])),
        Converted::Unconvertible
    );
    assert_eq!(run(&to, &from, &json!("B")), Converted::Value(json!(["B"])));
    assert_eq!(
        run(&text(30), &from, &json!("a; B")),
        Converted::Value(json!(["A", "B"]))
    );
    assert_eq!(run(&text(30), &to, &json!("b")), value("B"));
    assert_eq!(run(&text(30), &to, &json!("c")), Converted::Unconvertible);
}

#[test]
fn people_one_and_several() {
    let ann = json!({"id": "u1", "name": "Ann"});
    assert_eq!(
        run(&person(false), &person(true), &ann),
        Converted::Value(json!([ann.clone()]))
    );
    assert_eq!(
        run(&person(true), &person(false), &json!([ann.clone()])),
        Converted::Value(ann.clone())
    );
    assert_eq!(
        run(
            &person(true),
            &person(false),
            &json!([ann.clone(), {"id": "u2", "name": "Bob"}])
        ),
        Converted::Unconvertible
    );
}

#[test]
fn everything_to_text() {
    let to = text(100);
    assert_eq!(run(&number(None, None), &to, &json!("1.50")), value("1.50"));
    assert_eq!(
        run(&ColumnKind::Date { time: false }, &to, &json!("2026-12-19")),
        value("2026-12-19")
    );
    assert_eq!(
        run(&ColumnKind::YesNo { default: false }, &to, &json!(true)),
        value("Yes")
    );
    assert_eq!(
        run(&ColumnKind::YesNo { default: false }, &to, &json!(false)),
        value("No")
    );
    assert_eq!(
        run(&choices(&["A", "B"], true), &to, &json!(["A", "B"])),
        value("A; B")
    );
    assert_eq!(
        run(
            &person(true),
            &to,
            &json!([{"id": "1", "name": "Ann"}, {"id": "2", "name": "Bob"}])
        ),
        value("Ann; Bob")
    );
    let lookup = ColumnKind::Lookup {
        list: Uuid::nil(),
        shown: Uuid::nil(),
    };
    assert_eq!(
        run(&lookup, &to, &json!({"id": "7", "shown": "Widget"})),
        value("Widget")
    );
}

#[test]
fn shorter_text_flags_long_values() {
    let rule = rule_for(&text(10), &text(5), &BTreeMap::new()).unwrap();
    assert_eq!(convert(&rule, &json!("12345")), value("12345"));
    assert_eq!(convert(&rule, &json!("123456")), Converted::Unconvertible);
    assert_eq!(
        run(&number(None, None), &text(3), &json!("1.50")),
        Converted::Unconvertible
    );
}

#[test]
fn lookup_target_change_has_no_rule() {
    let first = ColumnKind::Lookup {
        list: Uuid::from_u128(1),
        shown: Uuid::nil(),
    };
    let second = ColumnKind::Lookup {
        list: Uuid::from_u128(2),
        shown: Uuid::nil(),
    };
    let none = BTreeMap::new();
    assert!(rule_for(&first, &second, &none).is_err());
    assert!(rule_for(&first, &number(None, None), &none).is_err());
    assert!(rule_for(&text(5), &person(false), &none).is_err());
    assert!(rule_for(&first, &text(5), &none).is_ok());
}

#[test]
fn compose_text_currency_text() {
    let none = BTreeMap::new();
    let first = rule_for(&text(50), &currency(2), &none).unwrap();
    let then = rule_for(&currency(2), &text(50), &none).unwrap();
    let both = compose(&first, &then).unwrap();
    assert_eq!(convert(&both, &json!("£1,234.565")), value("1234.57"));
    assert_eq!(convert(&both, &json!("n/a")), Converted::Unconvertible);
    assert_eq!(convert(&both, &json!("")), Converted::Empty);
    assert!(compose(&first, &first).is_err());
    let written = serde_json::to_value(&both).unwrap();
    let read: ConvertRule = serde_json::from_value(written).unwrap();
    assert_eq!(read, both);
}

#[test]
fn rules_round_trip_through_json() {
    let renames = BTreeMap::from([("A".to_owned(), None)]);
    let rule = rule_for(
        &choices(&["A", "B"], false),
        &choices(&["B"], false),
        &renames,
    )
    .unwrap();
    let written = serde_json::to_value(&rule).unwrap();
    assert_eq!(written["rule"], "choices");
    assert_eq!(
        serde_json::from_value::<ConvertRule>(written).unwrap(),
        rule
    );
}

#[test]
fn in_place_allows_reorder_and_colour() {
    let abc = choices(&["A", "B", "C"], false);
    assert!(in_place(&abc, &choices(&["C", "A", "B"], false)));
    assert!(in_place(&abc, &choices(&["A", "B", "C", "D"], false)));
    assert!(!in_place(&abc, &choices(&["A", "B"], false)));
    assert!(!in_place(&abc, &choices(&["A", "B", "X"], false)));
    assert!(!in_place(&abc, &choices(&["A", "B", "C"], true)));
    let coloured = ColumnKind::Choice {
        choices: vec![
            Choice {
                value: "A".to_owned(),
                colour: Some("#ff0000".to_owned()),
            },
            Choice {
                value: "B".to_owned(),
                colour: None,
            },
            Choice {
                value: "C".to_owned(),
                colour: None,
            },
        ],
        multiple: false,
    };
    assert!(in_place(&abc, &coloured));
    assert!(in_place(&text(10), &text(20)));
    assert!(!in_place(&text(20), &text(10)));
    assert!(in_place(&number(None, None), &number(None, None)));
    assert!(!in_place(&number(None, None), &number(Some(2), None)));
    assert!(!in_place(&text(10), &number(None, None)));
}
