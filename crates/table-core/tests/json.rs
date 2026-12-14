//! Reading JSON gives what serde's own readers give.

#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use serde::Deserialize;
use std::fmt::Debug;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use table_core::{ColumnKind, Condition, Direction, Unit, from_json, read_tagged};

/// The same enums with serde's own reader for a tag, to compare with.
#[allow(dead_code, reason = "the fields are compared through Debug")]
mod derived {
    use serde::Deserialize;
    use table_core::{Choice, Decimal, Direction, RelativePeriod, Unit};
    use uuid::Uuid;

    #[derive(Debug, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum Condition {
        Contains {
            text: String,
        },
        Range {
            min: Option<Decimal>,
            max: Option<Decimal>,
        },
        Between {
            from: Option<String>,
            to: Option<String>,
        },
        Relative {
            period: RelativePeriod,
        },
        RelativeCount {
            direction: Direction,
            count: u16,
            unit: Unit,
        },
        Is {
            value: bool,
        },
        AnyOf {
            values: Vec<String>,
        },
        AnyOfIds {
            ids: Vec<Uuid>,
        },
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum ColumnKind {
        Text {
            multiline: bool,
            max_length: u32,
        },
        Number {
            decimals: Option<u8>,
            min: Option<Decimal>,
            max: Option<Decimal>,
        },
        Currency {
            code: String,
            decimals: u8,
        },
        Date {
            time: bool,
        },
        YesNo {
            default: bool,
        },
        Choice {
            choices: Vec<Choice>,
            multiple: bool,
        },
        Person {
            multiple: bool,
            groups: bool,
        },
        Lookup {
            list: Uuid,
            shown: Uuid,
        },
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Shape {
    Round,
    Square(u8),
    Wide { width: f64 },
}

#[derive(Debug, PartialEq, Deserialize)]
struct Parts {
    name: String,
    note: Option<String>,
    #[serde(default)]
    counts: Vec<u16>,
    shapes: Vec<Shape>,
    any: Value,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Stop {},
    Go { far: u8, back: Option<bool> },
}

#[test]
fn reads_what_serde_json_reads() {
    let full = json!({
        "name": "one", "note": "two", "counts": [1, 2], "unknown": {"a": [1]},
        "shapes": ["round", {"square": 3}, {"wide": {"width": 2}}],
        "any": {"deep": [null, true, 1.5, "x", {"y": -1}]},
    });
    let bare = json!({ "name": "one", "note": null, "shapes": [], "any": null });
    for value in [full, bare] {
        let expected: Parts = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(from_json::<Parts>(value).unwrap(), expected);
    }
}

#[test]
fn refuses_what_does_not_fit() {
    for value in [
        json!(null),
        json!([]),
        json!({ "name": "one", "shapes": [] }),
        json!({ "name": 1, "shapes": [], "any": 1 }),
        json!({ "name": "one", "counts": [70000], "shapes": [], "any": 1 }),
        json!({ "name": "one", "counts": {}, "shapes": [], "any": 1 }),
        json!({ "name": "one", "shapes": ["oval"], "any": 1 }),
        json!({ "name": "one", "shapes": [{"round": null, "square": 1}], "any": 1 }),
    ] {
        assert!(from_json::<Parts>(value.clone()).is_err(), "{value}");
    }
}

#[test]
fn a_tag_names_the_variant() {
    let read = |value: Value| read_tagged::<Step, _>(value, "do").ok();
    assert_eq!(read(json!({ "do": "stop" })), Some(Step::Stop {}));
    assert_eq!(
        read(json!({ "far": 2, "do": "go", "new": [1] })),
        Some(Step::Go { far: 2, back: None })
    );
    for value in [
        json!({ "far": 2 }),
        json!({ "do": "turn" }),
        json!({ "do": 1 }),
        json!({ "do": "go" }),
        json!("stop"),
    ] {
        assert_eq!(read(value.clone()), None, "{value}");
    }
}

#[test]
fn tagged_types_keep_their_stored_form() {
    let text = r#"{"op":"relative_count","direction":"last","count":3,"unit":"week"}"#;
    let condition: Condition = serde_json::from_str(text).unwrap();
    assert_eq!(
        condition,
        Condition::RelativeCount {
            direction: Direction::Last,
            count: 3,
            unit: Unit::Week
        }
    );
    assert_eq!(serde_json::to_string(&condition).unwrap(), text);

    let text = r#"{"kind":"text","multiline":true,"max_length":40}"#;
    let kind: ColumnKind = serde_json::from_str(text).unwrap();
    assert_eq!(serde_json::to_string(&kind).unwrap(), text);
}

/// Reads `fields` as `T` and as `Derived` in several orders, each with and without a field that
/// neither knows, and expects both to give the same value, or both to refuse. Returns whether the
/// value was read.
fn same_as_derived<T, Derived>(fields: &[(&str, &str)]) -> bool
where
    T: Debug + DeserializeOwned,
    Derived: Debug + DeserializeOwned,
{
    let mut results = Vec::new();
    for unknown in [false, true] {
        let mut fields: Vec<_> = fields.to_vec();
        if unknown {
            fields.insert(1, ("unknown", r#"{"deep":[1,{"a":null}]}"#));
        }
        for turned in 0..fields.len() * 2 {
            let mut order = fields.clone();
            order.rotate_left(turned % fields.len());
            if turned >= fields.len() {
                order.reverse();
            }
            let written: Vec<_> = order
                .iter()
                .map(|(name, value)| format!("{name:?}:{value}"))
                .collect();
            let text = format!("{{{}}}", written.join(","));
            let debug = |read: Option<Derived>| read.map(|read| format!("{read:?}"));
            let expected = debug(serde_json::from_str(&text).ok());
            let from_text = serde_json::from_str::<T>(&text).ok();
            let from_value = from_json::<T>(serde_json::from_str(&text).unwrap()).ok();
            for read in [from_text, from_value] {
                assert_eq!(read.map(|read| format!("{read:?}")), expected, "{text}");
            }
            results.push(expected.is_some());
        }
    }
    let read = results[0];
    assert!(results.iter().all(|result| *result == read), "{fields:?}");
    read
}

/// Compares the readers for a variant written with each of its `optional` fields present, null and
/// missing, and refused without any one of the `required` ones.
fn compare<T, Derived>(tag: (&str, &str), required: &[(&str, &str)], optional: &[(&str, &str)])
where
    T: Debug + DeserializeOwned,
    Derived: Debug + DeserializeOwned,
{
    let mut forms = vec![vec![tag]];
    forms[0].extend(required);
    for (name, value) in optional {
        forms = forms
            .into_iter()
            .flat_map(|form| {
                let with = |value| [form.clone(), vec![(*name, value)]].concat();
                [with(value), with("null"), form.clone()]
            })
            .collect();
    }
    for form in &forms {
        assert!(same_as_derived::<T, Derived>(form), "{form:?}");
    }
    for left_out in 0..=required.len() {
        let mut form = forms[0].clone();
        form.remove(left_out);
        assert!(!same_as_derived::<T, Derived>(&form), "{form:?}");
    }
}

#[test]
fn every_condition_reads_as_serde_reads_it() {
    let check = |op, required: &[_], optional: &[_]| {
        compare::<Condition, derived::Condition>(("op", op), required, optional);
    };
    check(r#""contains""#, &[("text", r#""Acme \"é\"""#)], &[]);
    check(
        r#""range""#,
        &[],
        &[("min", r#""-1.50""#), ("max", r#""20""#)],
    );
    check(
        r#""between""#,
        &[],
        &[
            ("from", r#""2026-12-01""#),
            ("to", r#""2026-12-11T10:00:00Z""#),
        ],
    );
    check(r#""relative""#, &[("period", r#""last_year""#)], &[]);
    check(
        r#""relative_count""#,
        &[
            ("direction", r#""next""#),
            ("count", "12"),
            ("unit", r#""month""#),
        ],
        &[],
    );
    check(r#""is""#, &[("value", "true")], &[]);
    check(r#""any_of""#, &[("values", r#"["Open","Closed"]"#)], &[]);
    check(
        r#""any_of_ids""#,
        &[("ids", r#"["00000000-0000-0000-0000-00000000000b"]"#)],
        &[],
    );
}

#[test]
fn every_column_kind_reads_as_serde_reads_it() {
    let check = |kind, required: &[_], optional: &[_]| {
        compare::<ColumnKind, derived::ColumnKind>(("kind", kind), required, optional);
    };
    check(
        r#""text""#,
        &[("multiline", "true"), ("max_length", "70000")],
        &[],
    );
    check(
        r#""number""#,
        &[],
        &[
            ("decimals", "2"),
            ("min", r#""-1.5""#),
            ("max", r#""1000""#),
        ],
    );
    check(
        r#""currency""#,
        &[("code", r#""EUR""#), ("decimals", "2")],
        &[],
    );
    check(r#""date""#, &[("time", "false")], &[]);
    check(r#""yes_no""#, &[("default", "true")], &[]);
    check(
        r#""choice""#,
        &[
            (
                "choices",
                r##"[{"value":"Open","colour":"#00ff00"},{"value":"Closed","colour":null}]"##,
            ),
            ("multiple", "false"),
        ],
        &[],
    );
    check(
        r#""person""#,
        &[("multiple", "true"), ("groups", "false")],
        &[],
    );
    check(
        r#""lookup""#,
        &[
            ("list", r#""00000000-0000-0000-0000-00000000000b""#),
            ("shown", r#""00000000-0000-0000-0000-00000000000c""#),
        ],
        &[],
    );
}

#[test]
fn reads_differently_only_where_the_module_says() {
    let twice = r#"{"op":"is","value":true,"value":false}"#;
    assert_eq!(
        serde_json::from_str::<Condition>(twice).unwrap(),
        Condition::Is { value: false }
    );
    assert!(serde_json::from_str::<derived::Condition>(twice).is_err());

    let list = r#"["is",true]"#;
    assert!(serde_json::from_str::<Condition>(list).is_err());
    assert!(serde_json::from_str::<derived::Condition>(list).is_ok());

    let list = json!(["one", null, [], [], 1]);
    assert!(from_json::<Parts>(list.clone()).is_err());
    assert!(serde_json::from_value::<Parts>(list).is_ok());
}
