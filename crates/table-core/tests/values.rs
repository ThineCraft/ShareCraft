#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use table_core::{Choice, ColumnKind, check_plain, missing, parse_typed};

fn text(max_length: u32, multiline: bool) -> ColumnKind {
    ColumnKind::Text {
        multiline,
        max_length,
    }
}

fn number(decimals: Option<u8>) -> ColumnKind {
    ColumnKind::Number {
        decimals,
        min: None,
        max: None,
    }
}

fn bounded(min: &str, max: &str) -> ColumnKind {
    ColumnKind::Number {
        decimals: None,
        min: Some(min.parse().unwrap()),
        max: Some(max.parse().unwrap()),
    }
}

fn currency(decimals: u8) -> ColumnKind {
    ColumnKind::Currency {
        code: "USD".into(),
        decimals,
    }
}

fn date() -> ColumnKind {
    ColumnKind::Date { time: false }
}

fn date_time() -> ColumnKind {
    ColumnKind::Date { time: true }
}

fn yes_no() -> ColumnKind {
    ColumnKind::YesNo { default: false }
}

fn choice(multiple: bool) -> ColumnKind {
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
        multiple,
    }
}

fn refused(reason: &str) -> Result<Value, String> {
    Err(reason.to_owned())
}

#[test]
fn text_reasons() {
    assert_eq!(
        check_plain(&text(5, false), &json!("chair")),
        Ok(json!("chair"))
    );
    assert_eq!(
        check_plain(&text(5, false), &json!("chairs")),
        refused("Use 5 characters or fewer.")
    );
    assert_eq!(
        check_plain(&text(255, false), &json!("two\nlines")),
        refused("Enter one line of text.")
    );
    assert_eq!(
        check_plain(&text(255, true), &json!("two\nlines")),
        Ok(json!("two\nlines"))
    );
    assert_eq!(
        check_plain(&text(255, false), &json!("bad\0text")),
        refused("Text cannot contain a NUL character.")
    );
    assert_eq!(
        check_plain(&text(255, false), &json!(12)),
        refused("Enter text.")
    );
    assert_eq!(
        check_plain(&text(255, false), &Value::Null),
        Ok(Value::Null)
    );
}

#[test]
fn an_emoji_is_one_character() {
    assert_eq!(
        check_plain(&text(1, false), &json!("\u{1fa91}")),
        Ok(json!("\u{1fa91}"))
    );
}

/// 2^53 + 1 can't be told from 2^53 in a browser's numbers.
#[test]
fn numbers_past_a_browsers_precision_stay_exact() {
    let kind = bounded("9007199254740993", "9007199254740995");
    assert_eq!(
        parse_typed(&kind, "9007199254740993"),
        Ok(json!("9007199254740993"))
    );
    assert_eq!(
        parse_typed(&kind, "9007199254740992"),
        refused("Enter 9007199254740993 or more.")
    );
}

#[test]
fn number_reasons() {
    assert_eq!(
        check_plain(&number(Some(2)), &json!("-12.50")),
        Ok(json!("-12.50"))
    );
    assert_eq!(
        check_plain(&number(Some(2)), &json!("1.234")),
        refused("Use at most 2 decimal places.")
    );
    assert_eq!(
        check_plain(&number(None), &json!("0.12345678901")),
        refused("Enter no more than 10 digits after the decimal point.")
    );
    assert_eq!(check_plain(&number(None), &json!(12.5)), Ok(json!("12.5")));
    assert_eq!(
        check_plain(
            &number(None),
            &serde_json::from_str::<Value>("1e20").unwrap()
        ),
        Ok(json!("100000000000000000000"))
    );
    assert_eq!(
        check_plain(&bounded("-20", "20"), &json!("21")),
        refused("Enter 20 or less.")
    );
    assert_eq!(
        check_plain(&bounded("-20", "20"), &json!("-21")),
        refused("Enter -20 or more.")
    );
    assert_eq!(
        check_plain(&number(None), &json!("1e3")),
        refused("Enter a decimal number.")
    );
    assert_eq!(
        check_plain(&number(None), &json!(true)),
        refused("Enter a decimal number.")
    );
}

#[test]
fn currency_reasons() {
    assert_eq!(
        check_plain(&currency(4), &json!("999999999999999.1234")),
        Ok(json!("999999999999999.1234"))
    );
    assert_eq!(check_plain(&currency(2), &json!(".5")), Ok(json!("0.50")));
    assert_eq!(check_plain(&currency(2), &json!("-0")), Ok(json!("0.00")));
    assert_eq!(
        check_plain(&currency(2), &json!("12.345")),
        refused("Use at most 2 decimal places.")
    );
    assert_eq!(
        check_plain(&currency(4), &json!("1.23456")),
        refused("Use at most 4 decimal places.")
    );
    assert_eq!(
        check_plain(&currency(2), &json!("10000000000000000")),
        refused("Enter no more than 15 digits before the decimal point.")
    );
    assert_eq!(
        check_plain(&currency(2), &json!("abc")),
        refused("Enter a decimal amount.")
    );
    assert_eq!(
        check_plain(&currency(2), &json!(true)),
        refused("Enter a decimal number.")
    );
}

#[test]
fn date_reasons() {
    assert_eq!(
        check_plain(&date(), &json!("2026-02-28")),
        Ok(json!("2026-02-28"))
    );
    assert_eq!(
        check_plain(&date(), &json!("2026-02-30")),
        refused("Enter a real date as YYYY-MM-DD.")
    );
    assert_eq!(
        check_plain(&date(), &json!("0000-01-01")),
        refused("Enter a year from 0001 through 9999.")
    );
    assert_eq!(
        check_plain(&date(), &json!(20_260_228)),
        refused("Enter a date as YYYY-MM-DD.")
    );
    assert_eq!(
        check_plain(&date_time(), &json!("2026-01-15T03:30:00-04:00")),
        Ok(json!("2026-01-15T07:30:00Z"))
    );
    assert_eq!(
        check_plain(&date_time(), &json!("2026-01-15T07:30:00.999999999Z")),
        Ok(json!("2026-01-15T07:30:00Z"))
    );
    assert_eq!(
        check_plain(&date_time(), &json!("2026-01-15 07:30")),
        refused("Enter a real date and time with its time zone.")
    );
    assert_eq!(
        check_plain(&date_time(), &json!(5)),
        refused("Enter a date and time with its time zone.")
    );
    assert_eq!(
        check_plain(&date_time(), &json!("0000-01-01T00:00:00Z")),
        refused("Enter a year from 0001 through 9999.")
    );
    assert_eq!(
        check_plain(&date_time(), &json!("9999-12-31T23:59:59-14:00")),
        refused("Enter a year from 0001 through 9999.")
    );
}

#[test]
fn yes_no_and_choice_reasons() {
    assert_eq!(check_plain(&yes_no(), &json!(true)), Ok(json!(true)));
    assert_eq!(
        check_plain(&yes_no(), &json!("yes")),
        refused("Choose yes or no.")
    );
    assert_eq!(
        check_plain(&choice(false), &json!("Draft")),
        Ok(json!("Draft"))
    );
    assert_eq!(
        check_plain(&choice(false), &json!("Shipped")),
        refused("Choose a value from the list.")
    );
    assert_eq!(
        check_plain(&choice(true), &json!(["Draft", "Ordered"])),
        Ok(json!(["Draft", "Ordered"]))
    );
    assert_eq!(
        check_plain(&choice(true), &json!(["Draft", "Draft"])),
        refused("Choose values from the list.")
    );
    assert_eq!(
        check_plain(&choice(true), &json!("Draft")),
        refused("Choose values from the list.")
    );
    assert_eq!(
        check_plain(&choice(true), &json!(["Shipped"])),
        refused("Choose values from the list.")
    );
}

#[test]
fn missing_values() {
    assert!(missing(&Value::Null));
    assert!(missing(&json!("")));
    assert!(missing(&json!([])));
    assert!(!missing(&json!(false)));
    assert!(!missing(&json!("a")));
}

#[test]
fn typed_numbers() {
    assert_eq!(parse_typed(&number(None), " 12 "), Ok(json!("12")));
    assert_eq!(
        parse_typed(&number(None), "1,5"),
        refused("Enter a decimal number.")
    );
    assert_eq!(
        parse_typed(&number(None), "1e3"),
        refused("Enter a decimal number.")
    );
    assert_eq!(
        parse_typed(&number(None), "1 000"),
        refused("Enter a decimal number.")
    );
    assert_eq!(parse_typed(&number(None), "+5"), Ok(json!("5")));
    assert_eq!(parse_typed(&number(None), "-0"), Ok(json!("0")));
    assert_eq!(parse_typed(&number(None), ".5"), Ok(json!("0.5")));
    assert_eq!(
        parse_typed(&currency(2), "1,50"),
        refused("Enter a decimal amount.")
    );
}

/// Zeros before a number are dropped, as the page always has.
#[test]
fn typed_numbers_lose_leading_zeros() {
    assert_eq!(parse_typed(&number(None), "007"), Ok(json!("7")));
    assert_eq!(parse_typed(&number(None), "000"), Ok(json!("0")));
    assert_eq!(parse_typed(&number(None), "-007"), Ok(json!("-7")));
    assert_eq!(parse_typed(&number(None), "+007.5"), Ok(json!("7.5")));
    assert_eq!(parse_typed(&number(Some(2)), "+007.5"), Ok(json!("7.50")));
    assert_eq!(parse_typed(&currency(2), "001.20"), Ok(json!("1.20")));
    // They count neither as digits nor against a limit.
    assert_eq!(
        parse_typed(&bounded("1", "7"), "0000000000000000000007"),
        Ok(json!("7"))
    );
}

#[test]
fn typed_empty_is_null_and_text_keeps_its_spaces() {
    assert_eq!(parse_typed(&number(None), "   "), Ok(Value::Null));
    assert_eq!(parse_typed(&date(), ""), Ok(Value::Null));
    assert_eq!(parse_typed(&text(255, false), ""), Ok(Value::Null));
    assert_eq!(parse_typed(&text(255, false), " a "), Ok(json!(" a ")));
}

#[test]
fn typed_dates_and_choices_follow_the_plain_rules() {
    assert_eq!(
        parse_typed(&date(), " 2026-02-28 "),
        Ok(json!("2026-02-28"))
    );
    assert_eq!(
        parse_typed(&date(), "2026-02-30"),
        refused("Enter a real date as YYYY-MM-DD.")
    );
    assert_eq!(parse_typed(&choice(false), " Draft "), Ok(json!("Draft")));
    assert!(parse_typed(&choice(true), "Draft").is_err());
    assert!(
        parse_typed(
            &ColumnKind::Person {
                multiple: false,
                groups: false,
            },
            "Ann"
        )
        .is_err()
    );
    assert!(
        parse_typed(
            &ColumnKind::Lookup {
                list: uuid::Uuid::nil(),
                shown: uuid::Uuid::nil(),
            },
            "Chair"
        )
        .is_err()
    );
}
