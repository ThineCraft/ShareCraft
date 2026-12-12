//! Reading JSON gives what serde's own readers give.

#![allow(clippy::unwrap_used)]

use serde::Deserialize;
use serde_json::{Value, json};
use table_core::{ColumnKind, Condition, Direction, Unit, from_json, read_tagged};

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
