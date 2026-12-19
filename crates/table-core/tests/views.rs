#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::json;
use table_core::{
    Author, Chips, ColumnKind, ColumnRecord, FieldUse, Level, ResolvedField, ResolvedGroup,
    ResolvedType, SortKey, Stamp, ViewColumn, ViewMode, ViewRecord, fields_fingerprint,
};
use uuid::Uuid;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn stamp() -> Stamp {
    Stamp {
        at: "2026-12-01T00:00:00Z".into(),
        by: Author {
            id: "ann".into(),
            name: "Ann".into(),
        },
    }
}

fn field(number: u128, kind: ColumnKind, hidden: bool) -> ResolvedField {
    ResolvedField {
        column: ColumnRecord {
            schema: 1,
            id: id(number),
            level: Level::Org,
            name: format!("Column {number}"),
            description: String::new(),
            group: "General".into(),
            kind,
            created: stamp(),
            changed: None,
            replaced_by: None,
        },
        uses: FieldUse {
            column: id(number),
            required: false,
            hidden,
            default: None,
            read_only: false,
            indexed: false,
            unique: false,
        },
    }
}

fn text() -> ColumnKind {
    ColumnKind::Text {
        multiline: false,
        max_length: 255,
    }
}

fn resolved(fields: Vec<ResolvedField>) -> ResolvedType {
    ResolvedType {
        id: id(100),
        version: 1,
        chain: vec![(id(100), 1)],
        replaced: Vec::new(),
        root: ResolvedGroup {
            id: id(100),
            name: "Item".into(),
            repeating: false,
            fields,
            groups: Vec::new(),
        },
    }
}

fn view() -> ViewRecord {
    ViewRecord {
        id: id(1),
        name: "Open orders".into(),
        parent: None,
        columns: vec![ViewColumn {
            column: id(3),
            width: Some(180),
        }],
        filters: Vec::new(),
        sort: Vec::new(),
        page_size: 50,
        mode: ViewMode::Table,
        kanban: None,
        pinned: Vec::new(),
        auto: false,
        base: None,
        chips: None,
    }
}

const OLD_VIEW: &str = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Open orders","parent":"00000000-0000-0000-0000-000000000002","columns":[{"column":"00000000-0000-0000-0000-000000000003","width":180}],"filters":[{"column":"00000000-0000-0000-0000-000000000004","condition":{"op":"contains","text":"urgent"}}],"sort":[{"column":"00000000-0000-0000-0000-000000000005","descending":true}],"page_size":50,"mode":"kanban","kanban":{"column":"00000000-0000-0000-0000-000000000006","order":["New","Done"]},"pinned":["00000000-0000-0000-0000-000000000007"]}"#;

#[test]
fn old_views_round_trip_byte_for_byte() {
    let stored: ViewRecord = serde_json::from_str(OLD_VIEW).unwrap();

    assert_eq!(serde_json::to_string(&stored).unwrap(), OLD_VIEW);
    assert!(!stored.auto);
    assert_eq!(stored.base, None);
    assert_eq!(stored.chips, None);
}

#[test]
fn new_settings_are_written_only_when_set() {
    let plain = view();
    let text = serde_json::to_value(&plain).unwrap();
    assert!(text.get("auto").is_none());
    assert!(text.get("base").is_none());
    assert!(text.get("chips").is_none());

    let mut copy = view();
    copy.auto = true;
    copy.base = Some("0123456789abcdef0123456789abcdef".into());
    copy.mode = ViewMode::Chips;
    copy.chips = Some(Chips {
        label: id(3),
        colour: None,
    });
    let written = serde_json::to_value(&copy).unwrap();
    assert_eq!(written["auto"], json!(true));
    assert_eq!(written["base"], json!("0123456789abcdef0123456789abcdef"));
    assert_eq!(written["mode"], json!("chips"));
    assert_eq!(written["chips"], json!({"label": id(3), "colour": null}));
    let decoded: ViewRecord = serde_json::from_value(written).unwrap();
    assert_eq!(decoded, copy);
}

#[test]
fn fingerprint_ignores_name_but_not_width() {
    let base = view();
    let mut renamed = view();
    renamed.name = "Shipped".into();
    renamed.id = id(9);
    renamed.parent = Some(id(8));
    renamed.auto = true;
    renamed.base = Some("0123456789abcdef0123456789abcdef".into());
    assert_eq!(renamed.fingerprint(), base.fingerprint());

    let mut wider = view();
    wider.columns[0].width = Some(181);
    assert_ne!(wider.fingerprint(), base.fingerprint());

    let mut filtered = view();
    filtered.sort = vec![SortKey {
        column: id(3),
        descending: false,
    }];
    assert_ne!(filtered.fingerprint(), base.fingerprint());
    assert_eq!(base.fingerprint().len(), 32);
}

#[test]
fn fingerprint_is_stable() {
    // The compact JSON of `view()` with its id, name, parent, auto and base left out, hashed with
    // SHA-256. A change to the format or to the field order changes this value.
    assert_eq!(view().fingerprint(), "f1d8faeaceee451eca1ca7c9f4035f84");
}

#[test]
fn fields_fingerprint_changes_when_a_visible_field_is_added() {
    let before = resolved(vec![field(1, text(), false)]);
    let added = resolved(vec![field(1, text(), false), field(2, text(), false)]);
    let hidden = resolved(vec![field(1, text(), false), field(2, text(), true)]);
    let reordered = resolved(vec![field(2, text(), false), field(1, text(), false)]);

    assert_ne!(fields_fingerprint(&added), fields_fingerprint(&before));
    assert_eq!(fields_fingerprint(&hidden), fields_fingerprint(&before));
    assert_ne!(fields_fingerprint(&reordered), fields_fingerprint(&added));
    assert_eq!(fields_fingerprint(&before).len(), 32);
}

#[test]
fn base_must_be_32_lowercase_hex_digits() {
    let mut good = view();
    good.base = Some("0123456789abcdef0123456789abcdef".into());
    assert!(good.check_shape().is_ok());

    for bad in [
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdef0",
        "0123456789abcdef0123456789abcdeg",
        "",
    ] {
        let mut view = view();
        view.base = Some(bad.into());
        assert!(view.check_shape().is_err(), "{bad} should be refused");
    }
}
