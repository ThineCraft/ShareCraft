#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use table_core::{
    Author, ColumnKind, ColumnRecord, FieldUse, FormModel, Level, Place, ResolvedField,
    ResolvedGroup, ResolvedType, Stamp,
};
use uuid::Uuid;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn s(value: u128) -> String {
    id(value).to_string()
}

fn stamp() -> Stamp {
    Stamp {
        at: "2026-12-03T12:00:00Z".into(),
        by: Author {
            id: "author".into(),
            name: "Ann Tester".into(),
        },
    }
}

fn text() -> ColumnKind {
    ColumnKind::Text {
        multiline: false,
        max_length: 255,
    }
}

fn field_of(number: u128, kind: ColumnKind, edit: impl FnOnce(&mut FieldUse)) -> ResolvedField {
    let mut uses = FieldUse {
        column: id(number),
        required: false,
        hidden: false,
        default: None,
        read_only: false,
        indexed: false,
        unique: false,
    };
    edit(&mut uses);
    ResolvedField {
        column: ColumnRecord {
            schema: 1,
            id: id(number),
            level: Level::Org,
            name: format!("Field {number}"),
            description: String::new(),
            group: String::new(),
            kind,
            created: stamp(),
            changed: None,
            replaced_by: None,
        },
        uses,
    }
}

fn field(number: u128) -> ResolvedField {
    field_of(number, text(), |_| {})
}

fn group(
    number: u128,
    repeating: bool,
    fields: Vec<ResolvedField>,
    groups: Vec<ResolvedGroup>,
) -> ResolvedGroup {
    ResolvedGroup {
        id: id(number),
        name: format!("Group {number}"),
        repeating,
        fields,
        groups,
    }
}

fn resolved(fields: Vec<ResolvedField>, groups: Vec<ResolvedGroup>) -> ResolvedType {
    ResolvedType {
        id: id(1000),
        version: 7,
        chain: vec![(id(1000), 7)],
        replaced: Vec::new(),
        root: group(1000, false, fields, groups),
    }
}

/// Title; lines (product) with serial numbers under each line.
fn purchase_order() -> ResolvedType {
    resolved(
        vec![field(1)],
        vec![group(
            10,
            true,
            vec![field(2)],
            vec![group(11, true, vec![field(3)], Vec::new())],
        )],
    )
}

/// Title; one delivery address that the item always has exactly one of.
fn with_delivery() -> ResolvedType {
    resolved(
        vec![field(1)],
        vec![group(12, false, vec![field(4)], Vec::new())],
    )
}

/// Lines; each line has one delivery; each delivery holds packages.
fn lines_delivery_packages() -> ResolvedType {
    resolved(
        Vec::new(),
        vec![group(
            10,
            true,
            vec![field(2)],
            vec![group(
                12,
                false,
                vec![field(4)],
                vec![group(13, true, vec![field(5)], Vec::new())],
            )],
        )],
    )
}

fn item() -> Value {
    json!({
        "id": s(900),
        "values": { (s(1)): "PO-1042" },
        "groups": {
            (s(10)): [
                {
                    "id": s(101),
                    "values": { (s(2)): "Chair" },
                    "groups": { (s(11)): [ { "id": s(201), "values": { (s(3)): "A1" }, "groups": {} } ] }
                },
                { "id": s(102), "values": { (s(2)): "Desk" }, "groups": { (s(11)): [] } }
            ]
        }
    })
}

fn entry_keys(groups: &[table_core::FormGroup]) -> Vec<String> {
    let mut keys = Vec::new();
    for group in groups {
        for entry in &group.entries {
            keys.push(entry.key.clone());
            keys.extend(entry_keys(&entry.groups));
        }
    }
    keys
}

#[test]
fn form_makes_fields_and_nested_entries_ready_to_draw() {
    let model = FormModel::new(&purchase_order(), Some(&item()), Some("7".into()));

    assert_eq!(model.id, Some(id(900)));
    assert_eq!(model.version.as_deref(), Some("7"));
    assert_eq!(model.fields[0].value, "PO-1042");
    let line = &model.groups[0].entries[0];
    assert_eq!(line.key, s(101));
    assert_eq!(line.id, Some(id(101)));
    assert_eq!(line.fields[0].value, "Chair");
    assert_eq!(line.groups[0].entries[0].key, s(201));
}

#[test]
fn form_creates_the_one_entry_a_missing_non_repeating_group_needs() {
    let model = FormModel::new(&with_delivery(), None, None);

    assert_eq!(model.groups[0].entries.len(), 1);
    assert_eq!(model.groups[0].entries[0].id, None);
    assert_eq!(model.groups[0].entries[0].fields[0].value, Value::Null);
}

#[test]
fn form_is_stable_when_a_stored_item_omits_a_non_repeating_group() {
    let first = FormModel::new(&with_delivery(), Some(&item()), None);
    let second = FormModel::new(&with_delivery(), Some(&item()), None);

    assert_eq!(second, first);
    assert_eq!(first.groups[0].entries[0].id, None);
}

#[test]
fn non_repeating_groups_refuse_entry_edits() {
    let stored = json!({
        "values": {},
        "groups": { (s(12)): [{ "id": s(301), "values": { (s(4)): "Main Street" }, "groups": {} }] }
    });
    let model = FormModel::new(&with_delivery(), Some(&stored), None);

    let mut added = model.clone();
    assert!(added.add_entry(id(12), None).is_err());
    assert_eq!(added, model);

    let mut moved = model.clone();
    moved.move_entry(&s(301), 1);
    assert_eq!(moved, model);

    let mut removed = model.clone();
    removed.remove_entry(&s(301));
    assert_eq!(removed, model);
    assert_eq!(model.groups[0].entries.len(), 1);
}

#[test]
fn to_input_omits_the_id_of_a_new_non_repeating_entry() {
    let model = FormModel::new(&with_delivery(), Some(&item()), None);

    assert_eq!(
        model.to_input()["groups"][s(12)],
        json!([{ "values": { (s(4)): null }, "groups": {} }])
    );
}

#[test]
fn a_nested_entry_under_a_single_entry_without_an_id_needs_no_invented_parent_id() {
    let mut model = FormModel::new(&lines_delivery_packages(), None, None);
    model.add_entry(id(10), None).unwrap();
    let delivery = model.groups[0].entries[0].groups[0].entries[0].key.clone();

    let packages = model.add_entry(id(13), Some(&delivery)).unwrap();

    assert_eq!(model.groups[0].entries[0].groups[0].entries[0].id, None);
    assert_eq!(
        model.groups[0].entries[0].groups[0].entries[0].groups[0].entries[0].key,
        packages
    );
    assert_eq!(
        model.to_input()["groups"][s(10)][0]["groups"][s(12)][0]["groups"][s(13)],
        json!([{ "values": { (s(5)): null }, "groups": {} }])
    );
}

#[test]
fn add_under_second_lines_single_child_lands_in_second_line() {
    let mut model = FormModel::new(&lines_delivery_packages(), None, None);
    model.add_entry(id(10), None).unwrap();
    model.add_entry(id(10), None).unwrap();
    let second_delivery = model.groups[0].entries[1].groups[0].entries[0].key.clone();

    model.add_entry(id(13), Some(&second_delivery)).unwrap();

    let first = &model.groups[0].entries[0].groups[0].entries[0].groups[0];
    let second = &model.groups[0].entries[1].groups[0].entries[0].groups[0];
    assert_eq!(first.entries.len(), 0);
    assert_eq!(second.entries.len(), 1);
}

#[test]
fn move_under_nested_single_entries_targets_its_local_parent() {
    let mut model = FormModel::new(&lines_delivery_packages(), None, None);
    model.add_entry(id(10), None).unwrap();
    model.add_entry(id(10), None).unwrap();
    let second_delivery = model.groups[0].entries[1].groups[0].entries[0].key.clone();
    model.add_entry(id(13), Some(&second_delivery)).unwrap();
    model.add_entry(id(13), Some(&second_delivery)).unwrap();
    let keys: Vec<String> = model.groups[0].entries[1].groups[0].entries[0].groups[0]
        .entries
        .iter()
        .map(|entry| entry.key.clone())
        .collect();

    model.move_entry(&keys[1], 0);

    let moved: Vec<String> = model.groups[0].entries[1].groups[0].entries[0].groups[0]
        .entries
        .iter()
        .map(|entry| entry.key.clone())
        .collect();
    assert_eq!(moved, vec![keys[1].clone(), keys[0].clone()]);
    assert_eq!(
        model.groups[0].entries[0].groups[0].entries[0].groups[0]
            .entries
            .len(),
        0
    );
}

#[test]
fn remove_under_nested_single_entries_targets_its_local_parent() {
    let mut model = FormModel::new(&lines_delivery_packages(), None, None);
    model.add_entry(id(10), None).unwrap();
    model.add_entry(id(10), None).unwrap();
    let first_delivery = model.groups[0].entries[0].groups[0].entries[0].key.clone();
    let second_delivery = model.groups[0].entries[1].groups[0].entries[0].key.clone();
    model.add_entry(id(13), Some(&first_delivery)).unwrap();
    model.add_entry(id(13), Some(&second_delivery)).unwrap();
    let second_package = model.groups[0].entries[1].groups[0].entries[0].groups[0].entries[0]
        .key
        .clone();

    model.remove_entry(&second_package);

    assert_eq!(
        model.groups[0].entries[0].groups[0].entries[0].groups[0]
            .entries
            .len(),
        1
    );
    assert_eq!(
        model.groups[0].entries[1].groups[0].entries[0].groups[0]
            .entries
            .len(),
        0
    );
}

#[test]
fn add_entry_under_a_nested_entry_sets_its_parent() {
    let source = FormModel::new(&purchase_order(), Some(&item()), None);
    let mut changed = source.clone();

    let key = changed.add_entry(id(11), Some(&s(101))).unwrap();

    let serials = &changed.groups[0].entries[0].groups[0].entries;
    assert_eq!(serials.len(), 2);
    assert_eq!(serials[1].key, key);
    assert!(key.starts_with("new:"));
    assert_eq!(serials[1].id, None);
    assert_eq!(source.groups[0].entries[0].groups[0].entries.len(), 1);
}

#[test]
fn move_entry_keeps_ids() {
    let model = FormModel::new(&purchase_order(), Some(&item()), None);
    let mut moved = model.clone();

    moved.move_entry(&s(102), 0);

    let ids: Vec<Option<Uuid>> = moved.groups[0]
        .entries
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(ids, vec![Some(id(102)), Some(id(101))]);
    let before: Vec<Option<Uuid>> = model.groups[0]
        .entries
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(before, vec![Some(id(101)), Some(id(102))]);
}

#[test]
fn remove_entry_drops_its_children() {
    let model = FormModel::new(&purchase_order(), Some(&item()), None);
    let mut changed = model.clone();

    changed.remove_entry(&s(101));

    assert_eq!(entry_keys(&changed.groups), vec![s(102)]);
    assert_eq!(entry_keys(&model.groups), vec![s(101), s(201), s(102)]);
}

#[test]
fn to_input_matches_the_item_json_shape() {
    let model = FormModel::new(&purchase_order(), Some(&item()), None);

    assert_eq!(
        model.to_input(),
        json!({
            "values": { (s(1)): "PO-1042" },
            "groups": {
                (s(10)): [
                    {
                        "id": s(101),
                        "values": { (s(2)): "Chair" },
                        "groups": { (s(11)): [ { "id": s(201), "values": { (s(3)): "A1" }, "groups": {} } ] }
                    },
                    { "id": s(102), "values": { (s(2)): "Desk" }, "groups": { (s(11)): [] } }
                ]
            }
        })
    );
}

#[test]
fn form_operations_never_change_the_source_item() {
    let source = item();
    let model = FormModel::new(&purchase_order(), Some(&source), None);
    let snapshot = model.clone();

    let mut work = model.clone();
    work.add_entry(id(10), None).unwrap();
    work.move_entry(&s(102), 0);
    work.remove_entry(&s(201));
    let _ = work.to_input();

    assert_eq!(model, snapshot);
    assert_eq!(source, item());
}

#[test]
fn thousand_entries_are_counted_across_parents() {
    let serials = |start: u128, count: u128| -> Value {
        Value::Array(
            (0..count)
                .map(|number| json!({ "id": id(start + number).to_string(), "values": {}, "groups": {} }))
                .collect(),
        )
    };
    let stored = json!({
        "values": {},
        "groups": { (s(10)): [
            { "id": s(101), "values": {}, "groups": { (s(11)): serials(10_000, 600) } },
            { "id": s(102), "values": {}, "groups": { (s(11)): serials(20_000, 400) } }
        ] }
    });
    let mut full = FormModel::new(&purchase_order(), Some(&stored), None);
    let message = "This group may have at most 1,000 entries in one item.";

    assert_eq!(
        full.add_entry(id(11), Some(&s(101))),
        Err(message.to_owned())
    );
    assert_eq!(
        full.add_entry(id(11), Some(&s(102))),
        Err(message.to_owned())
    );

    let one_fewer = json!({
        "values": {},
        "groups": { (s(10)): [
            { "id": s(101), "values": {}, "groups": { (s(11)): serials(10_000, 599) } },
            { "id": s(102), "values": {}, "groups": { (s(11)): serials(20_000, 400) } }
        ] }
    });
    let mut room = FormModel::new(&purchase_order(), Some(&one_fewer), None);
    assert!(room.add_entry(id(11), Some(&s(102))).is_ok());
}

#[test]
fn required_and_empty_is_reported_first() {
    let mut title = field(1);
    title.uses.required = true;
    let mut product = field(2);
    product.uses.required = true;
    let definition = resolved(
        vec![title],
        vec![group(10, true, vec![product], Vec::new())],
    );
    let stored = json!({
        "values": {},
        "groups": { (s(10)): [{ "id": s(101), "values": { (s(2)): "" }, "groups": {} }] }
    });
    let mut model = FormModel::new(&definition, Some(&stored), None);

    let place = model.check();

    assert_eq!(
        place,
        Some(Place {
            entry: None,
            column: id(1),
        })
    );
    assert_eq!(
        model.fields[0].error.as_deref(),
        Some("This value is required.")
    );
    assert_eq!(
        model.groups[0].entries[0].fields[0].error.as_deref(),
        Some("This value is required.")
    );
}

#[test]
fn hidden_and_read_only_fields_are_never_wrong() {
    let definition = resolved(
        vec![
            field_of(1, text(), |uses| {
                uses.hidden = true;
                uses.required = true;
            }),
            field_of(2, text(), |uses| {
                uses.read_only = true;
                uses.required = true;
            }),
        ],
        Vec::new(),
    );
    let mut model = FormModel::new(&definition, None, None);

    assert_eq!(model.check(), None);
    assert!(model.fields.iter().all(|field| field.error.is_none()));
}

#[test]
fn new_entries_have_keys_but_no_id() {
    let plain_lines = resolved(
        Vec::new(),
        vec![group(10, true, vec![field(2)], Vec::new())],
    );
    let mut model = FormModel::new(&plain_lines, None, None);
    let keys = vec![
        model.add_entry(id(10), None).unwrap(),
        model.add_entry(id(10), None).unwrap(),
    ];

    assert_eq!(keys, vec!["new:1".to_owned(), "new:2".to_owned()]);
    assert!(
        model.groups[0]
            .entries
            .iter()
            .all(|entry| entry.id.is_none())
    );
    let input = model.to_input();
    assert!(
        input["groups"][s(10)]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry.get("id").is_none())
    );
}

#[test]
fn check_uses_the_plain_rules_and_replaces_old_errors() {
    let definition = resolved(
        vec![field_of(
            6,
            ColumnKind::Number {
                decimals: Some(2),
                min: None,
                max: None,
            },
            |_| {},
        )],
        Vec::new(),
    );
    let stored = json!({ "values": { (s(6)): "1.234" }, "groups": {} });
    let mut model = FormModel::new(&definition, Some(&stored), None);
    let place = Place {
        entry: None,
        column: id(6),
    };

    assert_eq!(model.check(), Some(place.clone()));
    assert_eq!(
        model.fields[0].error.as_deref(),
        Some("Use at most 2 decimal places.")
    );

    model.set(&place, json!("2.5"));

    assert_eq!(model.check(), None);
    assert_eq!(model.fields[0].error, None);
    assert_eq!(model.to_input()["values"][s(6)], json!("2.5"));
}

#[test]
fn set_with_an_entry_key_changes_only_that_entry() {
    let mut model = FormModel::new(&purchase_order(), Some(&item()), None);

    model.set(
        &Place {
            entry: Some(s(102)),
            column: id(2),
        },
        json!("Table"),
    );

    let lines = &model.groups[0].entries;
    assert_eq!(lines[0].fields[0].value, "Chair");
    assert_eq!(lines[1].fields[0].value, "Table");
}

#[test]
fn set_reaches_a_field_inside_a_nested_repeating_entry() {
    let mut model = FormModel::new(&purchase_order(), Some(&item()), None);

    model.set(
        &Place {
            entry: Some(s(201)),
            column: id(3),
        },
        json!("A2"),
    );

    assert_eq!(
        model.groups[0].entries[0].groups[0].entries[0].fields[0].value,
        "A2"
    );
}

#[test]
fn set_reaches_a_field_of_a_non_repeating_group_on_the_item() {
    let stored = json!({
        "values": {},
        "groups": { (s(12)): [{ "id": s(301), "values": { (s(4)): "Main Street" }, "groups": {} }] }
    });
    let mut model = FormModel::new(&with_delivery(), Some(&stored), None);

    model.set(
        &Place {
            entry: None,
            column: id(4),
        },
        json!("Side Street"),
    );

    assert_eq!(model.groups[0].entries[0].fields[0].value, "Side Street");
    assert_eq!(
        model.to_input()["groups"][s(12)],
        json!([{ "id": s(301), "values": { (s(4)): "Side Street" }, "groups": {} }])
    );
}

#[test]
fn set_reaches_a_field_of_a_non_repeating_group_inside_a_repeating_entry() {
    let mut model = FormModel::new(&lines_delivery_packages(), None, None);
    let line = model.add_entry(id(10), None).unwrap();

    model.set(
        &Place {
            entry: Some(line),
            column: id(4),
        },
        json!("Depot"),
    );

    assert_eq!(
        model.groups[0].entries[0].groups[0].entries[0].fields[0].value,
        "Depot"
    );
    assert_eq!(
        model.to_input()["groups"][s(10)][0]["groups"][s(12)][0]["values"][s(4)],
        json!("Depot")
    );
}

#[test]
fn places_name_every_field_of_a_column_once() {
    let mut form = FormModel::new(&lines_delivery_packages(), None, None);
    assert!(form.places(id(4)).is_empty());
    let first = form.add_entry(id(10), None).unwrap();
    let second = form.add_entry(id(10), None).unwrap();
    let places = form.places(id(4));
    // The delivery is reached through the line that holds it.
    assert_eq!(
        places,
        [first, second].map(|key| Place {
            entry: Some(key),
            column: id(4)
        })
    );
    for place in &places {
        assert_eq!(form.field_mut(place).unwrap().column.id, id(4));
    }
    assert!(form.places(id(99)).is_empty());
    let form = FormModel::new(&with_delivery(), None, None);
    assert_eq!(
        form.places(id(4)),
        [Place {
            entry: None,
            column: id(4)
        }]
    );
}

#[test]
fn moving_and_removing_say_whether_they_changed_anything() {
    let mut form = FormModel::new(&purchase_order(), Some(&item()), None);
    assert!(form.move_entry(&s(102), 0));
    assert!(!form.move_entry(&s(102), 0));
    assert!(form.move_entry(&s(102), 9));
    assert!(!form.move_entry(&s(102), 9));
    assert!(!form.move_entry("new:9", 0));
    assert!(form.remove_entry(&s(102)));
    assert!(!form.remove_entry(&s(102)));
}

#[test]
fn check_returns_a_place_inside_an_entry() {
    let stored = json!({
        "values": {},
        "groups": { (s(10)): [
            { "id": s(101), "values": { (s(2)): "Chair" }, "groups": {} },
            { "id": s(102), "values": { (s(2)): "" }, "groups": {} }
        ] }
    });
    let definition = resolved(
        Vec::new(),
        vec![group(10, true, vec![required(field(2))], Vec::new())],
    );
    let mut model = FormModel::new(&definition, Some(&stored), None);

    assert_eq!(
        model.check(),
        Some(Place {
            entry: Some(s(102)),
            column: id(2),
        })
    );
    assert_eq!(model.groups[0].entries[0].fields[0].error, None);
    assert_eq!(
        model.groups[0].entries[1].fields[0].error.as_deref(),
        Some("This value is required.")
    );
}

#[test]
fn hidden_and_read_only_values_are_kept_in_the_input() {
    let definition = resolved(
        vec![
            field_of(1, text(), |uses| uses.hidden = true),
            field_of(2, text(), |uses| uses.read_only = true),
        ],
        Vec::new(),
    );
    let stored = json!({
        "values": { (s(1)): "secret", (s(2)): "fixed" },
        "groups": {}
    });
    let model = FormModel::new(&definition, Some(&stored), None);

    assert_eq!(
        model.to_input()["values"],
        json!({ (s(1)): "secret", (s(2)): "fixed" })
    );
}

#[test]
fn a_new_item_takes_column_and_yes_no_defaults() {
    let definition = resolved(
        vec![
            field_of(1, text(), |uses| uses.default = Some(json!("Draft"))),
            field_of(2, ColumnKind::YesNo { default: true }, |_| {}),
            field_of(3, ColumnKind::YesNo { default: false }, |uses| {
                uses.default = Some(json!(true));
            }),
        ],
        Vec::new(),
    );

    let model = FormModel::new(&definition, None, None);

    assert_eq!(model.fields[0].value, "Draft");
    assert_eq!(model.fields[1].value, Value::Bool(true));
    assert_eq!(model.fields[2].value, Value::Bool(true));
}

#[test]
fn a_stored_null_stays_null_when_the_field_has_a_default() {
    let definition = resolved(
        vec![field_of(1, text(), |uses| {
            uses.default = Some(json!("Draft"))
        })],
        Vec::new(),
    );
    let stored = json!({ "values": { (s(1)): null }, "groups": {} });

    let model = FormModel::new(&definition, Some(&stored), None);

    assert_eq!(model.fields[0].value, Value::Null);
}

#[test]
fn a_form_goes_on_from_the_item_made_of_it() {
    let mut definition = lines_delivery_packages();
    definition.root.fields = vec![
        field_of(6, text(), |uses| uses.hidden = true),
        field_of(7, text(), |uses| uses.read_only = true),
    ];
    let mut sent = FormModel::new(&definition, None, None);
    let first = sent.add_entry(id(10), None).unwrap();
    let second = sent.add_entry(id(10), None).unwrap();
    let delivery = sent.groups[0].entries[0].groups[0].entries[0].key.clone();
    let package = sent.add_entry(id(13), Some(&delivery)).unwrap();
    let stored = |values: Value| {
        json!({ "id": s(900), "values": values, "groups": { (s(10)): [
            { "id": s(101), "values": {}, "groups": { (s(12)): [
                { "id": s(201), "values": {}, "groups": { (s(13)): [
                    { "id": s(301), "values": {}, "groups": {} }
                ] } }
            ] } },
            { "id": s(102), "values": {}, "groups": {} }
        ] } })
    };
    let item = stored(json!({ (s(6)): "unseen" }));

    let ids = sent.stored_ids(&item);
    // The second line's delivery is not in the item, so it has no identifier yet.
    assert_eq!(ids.len(), 4);
    for (key, number) in [
        (&first, 101),
        (&second, 102),
        (&delivery, 201),
        (&package, 301),
    ] {
        assert_eq!(ids[key], id(number));
    }

    let mut now = sent.clone();
    now.move_entry(&second, 0);
    let third = now.add_entry(id(10), None).unwrap();
    assert!(!now.go_on_from(&item, &ids));
    assert_eq!(now.id, Some(id(900)));
    let lines: Vec<_> = now.groups[0]
        .entries
        .iter()
        .map(|line| (line.key.clone(), line.id))
        .collect();
    assert_eq!(
        lines,
        [
            (second, Some(id(102))),
            (first, Some(id(101))),
            (third, None)
        ]
    );
    assert_eq!(now.fields[0].value, "unseen");
    // A change the person sees is told.
    assert!(now.go_on_from(&stored(json!({ (s(7)): "shown" })), &ids));
    assert_eq!(now.fields[1].value, "shown");

    // With an entry more or less, the positions say nothing.
    sent.remove_entry(&package);
    sent.add_entry(id(10), None).unwrap();
    assert!(sent.stored_ids(&item).is_empty());
}

#[test]
fn check_refuses_more_than_a_thousand_stored_entries() {
    let serials: Vec<Value> = (0..1_001_u128)
        .map(|number| json!({ "id": id(10_000 + number).to_string(), "values": {}, "groups": {} }))
        .collect();
    let stored = json!({ "values": {}, "groups": { (s(10)): serials } });
    let mut model = FormModel::new(&purchase_order(), Some(&stored), None);

    assert_eq!(
        model.check(),
        Some(Place {
            entry: Some(id(10_000 + 1_000).to_string()),
            column: id(10),
        })
    );
}

#[test]
fn check_accepts_exactly_a_thousand_stored_entries() {
    let serials: Vec<Value> = (0..1_000_u128)
        .map(|number| json!({ "id": id(10_000 + number).to_string(), "values": {}, "groups": {} }))
        .collect();
    let stored = json!({ "values": {}, "groups": { (s(10)): serials } });
    let mut model = FormModel::new(&purchase_order(), Some(&stored), None);

    assert_eq!(model.check(), None);
}

fn required(mut field: ResolvedField) -> ResolvedField {
    field.uses.required = true;
    field
}
