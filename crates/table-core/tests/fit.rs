#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use table_core::convert::ConvertRule;
use table_core::{
    Author, Chips, Choice, ColumnKind, ColumnRecord, Condition, Direction, Dropped, DroppedFilter,
    FieldUse, Filter, Kanban, Level, Replacement, ResolvedField, ResolvedGroup, ResolvedType,
    SortKey, Stamp, Unit, ViewColumn, ViewMode, ViewRecord, check_view, chips_default,
    default_view, fit_view, from_json, upgrade_view,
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

fn field(number: u128, kind: ColumnKind, read_only: bool, hidden: bool) -> ResolvedField {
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
            read_only,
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

fn date() -> ColumnKind {
    ColumnKind::Date { time: false }
}

fn single_choice() -> ColumnKind {
    ColumnKind::Choice {
        choices: vec![Choice {
            value: "New".into(),
            colour: None,
        }],
        multiple: false,
    }
}

/// A content type whose root id is `id(100)`, with the given root fields and nested groups.
fn resolved(fields: Vec<ResolvedField>, groups: Vec<ResolvedGroup>) -> ResolvedType {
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
            groups,
        },
    }
}

fn view() -> ViewRecord {
    ViewRecord {
        id: id(1),
        name: "Open".into(),
        parent: None,
        columns: Vec::new(),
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

fn chips_view(label: u128, colour: Option<u128>) -> ViewRecord {
    let mut stored = view();
    stored.mode = ViewMode::Chips;
    stored.chips = Some(Chips {
        label: id(label),
        colour: colour.map(id),
    });
    stored
}

#[test]
fn chips_colour_must_be_a_single_choice() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, single_choice(), false, false),
            field(3, single_choice(), false, true),
        ],
        Vec::new(),
    );

    let (fitted, dropped) = fit_view(&chips_view(1, Some(1)), &resolved);
    assert_eq!(dropped, 1);
    assert_eq!(fitted.chips.unwrap().colour, None);

    let (fitted, dropped) = fit_view(&chips_view(1, Some(3)), &resolved);
    assert_eq!(dropped, 1);
    assert_eq!(fitted.chips.unwrap().colour, None);

    let (fitted, dropped) = fit_view(&chips_view(1, Some(2)), &resolved);
    assert_eq!(dropped, 0);
    assert_eq!(fitted.chips.unwrap().colour, Some(id(2)));

    assert_eq!(
        check_view(&chips_view(1, Some(1)), &resolved),
        Err(Some(id(1)))
    );
    assert_eq!(check_view(&chips_view(1, Some(2)), &resolved), Ok(()));
}

#[test]
fn chips_on_a_lost_label_use_the_default() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, single_choice(), false, false),
            field(4, text(), false, true),
        ],
        Vec::new(),
    );

    let (fitted, dropped) = fit_view(&chips_view(9, Some(2)), &resolved);
    assert_eq!(dropped, 1);
    assert_eq!(
        fitted.chips,
        Some(Chips {
            label: id(1),
            colour: Some(id(2)),
        })
    );

    let (fitted, dropped) = fit_view(&chips_view(4, None), &resolved);
    assert_eq!(dropped, 1);
    assert_eq!(fitted.chips.unwrap().label, id(1));

    assert_eq!(
        check_view(&chips_view(9, None), &resolved),
        Err(Some(id(9)))
    );
}

#[test]
fn chips_default_takes_the_first_visible_text_field_and_first_single_choice() {
    let mixed = resolved(
        vec![
            field(1, ColumnKind::Date { time: false }, false, false),
            field(2, text(), false, true),
            field(3, text(), false, false),
            field(4, single_choice(), false, false),
        ],
        Vec::new(),
    );
    assert_eq!(
        chips_default(&mixed),
        Some(Chips {
            label: id(3),
            colour: Some(id(4)),
        })
    );

    let without_text = resolved(
        vec![
            field(1, ColumnKind::Date { time: false }, false, false),
            field(2, single_choice(), false, false),
        ],
        Vec::new(),
    );
    assert_eq!(
        chips_default(&without_text),
        Some(Chips {
            label: id(1),
            colour: Some(id(2)),
        })
    );

    let nothing_visible = resolved(vec![field(1, text(), false, true)], Vec::new());
    assert_eq!(chips_default(&nothing_visible), None);
}

#[test]
fn chips_without_settings_use_the_default_label() {
    let resolved = resolved(vec![field(1, text(), false, false)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Chips;

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.mode, ViewMode::Chips);
    assert_eq!(fitted.chips, None);
    assert_eq!(check_view(&stored, &resolved), Ok(()));
}

#[test]
fn chips_with_no_visible_field_fall_back_to_a_table() {
    let resolved = resolved(vec![field(1, text(), false, true)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Chips;

    let (fitted, _) = fit_view(&stored, &resolved);

    assert_eq!(fitted.mode, ViewMode::Table);
    assert_eq!(fitted.chips, None);
    assert_eq!(check_view(&stored, &resolved), Err(None));
}

#[test]
fn chips_view_keeps_its_mode_when_its_lanes_are_lost() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, single_choice(), false, false),
        ],
        Vec::new(),
    );
    let mut stored = chips_view(1, Some(2));
    stored.kanban = Some(Kanban {
        column: id(9),
        order: vec!["New".into()],
    });

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.mode, ViewMode::Chips);
    assert_eq!(fitted.kanban, None);
    assert_eq!(fitted.chips, stored.chips);

    let mut without_chips = stored.clone();
    without_chips.chips = None;
    let (fitted, dropped) = fit_view(&without_chips, &resolved);
    assert_eq!(dropped, 0);
    assert_eq!(fitted.mode, ViewMode::Chips);
    assert_eq!(fitted.kanban, None);

    let mut multiple_lanes = stored;
    multiple_lanes.kanban = Some(Kanban {
        column: id(3),
        order: Vec::new(),
    });
    let multiple = resolved_with_multiple_lanes();
    let (fitted, _) = fit_view(&multiple_lanes, &multiple);
    assert_eq!(fitted.mode, ViewMode::Chips);
    assert_eq!(fitted.kanban, None);
}

fn resolved_with_multiple_lanes() -> ResolvedType {
    resolved(
        vec![
            field(1, text(), false, false),
            field(2, single_choice(), false, false),
            field(
                3,
                ColumnKind::Choice {
                    choices: Vec::new(),
                    multiple: true,
                },
                false,
                false,
            ),
        ],
        Vec::new(),
    )
}

#[test]
fn a_sort_on_a_field_with_several_values_is_dropped() {
    let people = ColumnKind::Person {
        multiple: true,
        groups: false,
    };
    let mut resolved = resolved_with_multiple_lanes();
    resolved.root.fields.push(field(4, people, false, false));
    let key = |number| SortKey {
        column: id(number),
        descending: false,
    };
    let mut stored = view();
    stored.sort = vec![key(2), key(3), key(4)];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(fitted.sort, vec![key(2)]);
    assert_eq!(dropped, 2);
}

#[test]
fn chips_colour_must_not_be_a_multiple_choice_field() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(
                2,
                ColumnKind::Choice {
                    choices: Vec::new(),
                    multiple: true,
                },
                false,
                false,
            ),
        ],
        Vec::new(),
    );

    let (fitted, dropped) = fit_view(&chips_view(1, Some(2)), &resolved);
    assert_eq!(dropped, 1);
    assert_eq!(fitted.chips.unwrap().colour, None);
    assert_eq!(
        check_view(&chips_view(1, Some(2)), &resolved),
        Err(Some(id(2)))
    );
}

#[test]
fn stored_chips_on_a_type_with_no_visible_field_are_dropped() {
    let resolved = resolved(vec![field(1, text(), false, true)], Vec::new());
    let mut stored = chips_view(1, None);
    stored.mode = ViewMode::Table;

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 1);
    assert_eq!(fitted.mode, ViewMode::Table);
    assert_eq!(fitted.chips, None);
    assert_eq!(check_view(&stored, &resolved), Err(Some(id(1))));
}

#[test]
fn chips_label_inside_a_group_is_not_a_root_field() {
    let group = ResolvedGroup {
        id: id(50),
        name: "Details".into(),
        repeating: true,
        fields: vec![field(5, text(), false, false)],
        groups: Vec::new(),
    };
    let resolved = resolved(vec![field(1, text(), false, false)], vec![group]);

    let (fitted, dropped) = fit_view(&chips_view(5, None), &resolved);

    assert_eq!(dropped, 1);
    assert_eq!(fitted.chips.unwrap().label, id(1));
    assert_eq!(
        check_view(&chips_view(5, None), &resolved),
        Err(Some(id(5)))
    );
}

#[test]
fn fit_drops_what_the_type_lost() {
    let resolved = resolved(vec![field(1, text(), false, false)], Vec::new());
    let mut stored = view();
    stored.columns = vec![
        ViewColumn {
            column: id(1),
            width: None,
        },
        ViewColumn {
            column: id(2),
            width: None,
        },
    ];
    stored.filters = vec![
        Filter {
            column: id(1),
            condition: Condition::Contains { text: "a".into() },
        },
        Filter {
            column: id(2),
            condition: Condition::Contains { text: "b".into() },
        },
    ];
    stored.sort = vec![
        SortKey {
            column: id(1),
            descending: false,
        },
        SortKey {
            column: id(2),
            descending: true,
        },
    ];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 2);
    assert_eq!(
        fitted.columns,
        vec![ViewColumn {
            column: id(1),
            width: None
        }]
    );
    assert_eq!(fitted.filters.len(), 1);
    assert_eq!(fitted.filters[0].column, id(1));
    assert_eq!(fitted.sort.len(), 1);
    assert_eq!(fitted.sort[0].column, id(1));
}

#[test]
fn fit_drops_a_bad_date_bound() {
    let resolved = resolved(
        vec![
            field(3, date(), false, false),
            field(4, date(), false, false),
        ],
        Vec::new(),
    );
    let from = |column, day: &str| Filter {
        column: id(column),
        condition: Condition::Between {
            from: Some(day.into()),
            to: None,
        },
    };
    let mut stored = view();
    stored.filters = vec![from(3, "2026-02-30"), from(4, "2026-02-28")];
    assert_eq!(check_view(&stored, &resolved), Err(Some(id(3))));

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 1);
    assert_eq!(fitted.filters, vec![from(4, "2026-02-28")]);
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

#[test]
fn fit_drops_a_relative_count_outside_one_to_999() {
    let resolved = resolved(
        vec![
            field(3, date(), false, false),
            field(4, date(), false, false),
            field(5, date(), false, false),
        ],
        Vec::new(),
    );
    let counted = |column, count| Filter {
        column: id(column),
        condition: Condition::RelativeCount {
            direction: Direction::Next,
            count,
            unit: Unit::Week,
        },
    };
    let mut stored = view();
    stored.filters = vec![counted(3, 0), counted(4, 1000), counted(5, 999)];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 2);
    assert_eq!(fitted.filters, vec![counted(5, 999)]);
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

fn contains(column: u128, text: String) -> Filter {
    Filter {
        column: id(column),
        condition: Condition::Contains { text },
    }
}

/// Once fitted, a stored view that breaks a limit must be one that can be saved.
#[test]
fn fit_removes_repeated_columns() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, text(), false, false),
        ],
        Vec::new(),
    );
    let column = |number, width| ViewColumn {
        column: id(number),
        width,
    };
    let mut stored = view();
    stored.columns = vec![column(1, Some(100)), column(2, None), column(1, Some(200))];
    assert_eq!(check_view(&stored, &resolved), Err(None));

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.columns, vec![column(1, Some(100)), column(2, None)]);
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

#[test]
fn fit_drops_contains_text_over_the_limit() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, text(), false, false),
        ],
        Vec::new(),
    );
    let mut stored = view();
    // The limit counts characters, not bytes.
    stored.filters = vec![contains(1, "é".repeat(1000)), contains(2, "x".repeat(1001))];
    assert_eq!(check_view(&stored, &resolved), Err(None));

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 1);
    assert_eq!(fitted.filters, vec![contains(1, "é".repeat(1000))]);
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

/// What stands in a filter is bounded like what can be stored, so a long one is refused here and
/// not by the database.
#[test]
fn filters_over_the_length_limits_are_refused_and_dropped() {
    let number = ColumnKind::Number {
        decimals: None,
        min: None,
        max: None,
    };
    let currency = ColumnKind::Currency {
        code: "EUR".into(),
        decimals: 2,
    };
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, number, false, false),
            field(3, currency, false, false),
            field(5, single_choice(), false, false),
        ],
        Vec::new(),
    );
    let range = |column, min: Option<String>, max: Option<String>| Filter {
        column: id(column),
        condition: Condition::Range {
            min: min.map(|min| min.parse().unwrap()),
            max: max.map(|max| max.parse().unwrap()),
        },
    };
    let any_of = |value: String| Filter {
        column: id(5),
        condition: Condition::AnyOf {
            values: vec!["New".into(), value],
        },
    };
    let nines = |count: usize| "9".repeat(count);
    for good in [
        // A number field holds numbers of any length, such as a long code.
        range(2, Some(nines(18)), None),
        range(2, None, Some(format!("-{}.{}", nines(15), nines(10)))),
        range(3, Some(nines(15)), Some(format!("{}.5", nines(15)))),
        any_of("é".repeat(1000)),
    ] {
        let mut stored = view();
        stored.filters = vec![good];
        assert_eq!(check_view(&stored, &resolved), Ok(()), "{stored:?}");
        assert_eq!(fit_view(&stored, &resolved), (stored.clone(), 0));
    }
    for bad in [
        range(2, Some(nines(140_000)), None),
        range(2, None, Some(format!("{}1", "0".repeat(140_000)))),
        range(2, None, Some(format!("0.{}", nines(11)))),
        range(3, Some(nines(16)), None),
        any_of("x".repeat(1001)),
        any_of("a\0b".into()),
        contains(1, "a\0b".into()),
    ] {
        let mut stored = view();
        stored.filters = vec![bad];
        assert!(check_view(&stored, &resolved).is_err());
        let (fitted, dropped) = fit_view(&stored, &resolved);
        assert_eq!((fitted.filters.len(), dropped), (0, 1));
        assert_eq!(check_view(&fitted, &resolved), Ok(()));
    }
}

#[test]
fn lanes_over_the_length_limit_are_refused_and_left_out() {
    let resolved = resolved(vec![field(5, single_choice(), false, false)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Kanban;
    stored.kanban = Some(Kanban {
        column: id(5),
        order: vec!["x".repeat(1001), "a\0b".into(), "New".into()],
    });
    assert_eq!(check_view(&stored, &resolved), Err(None));

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.kanban.as_ref().unwrap().order, ["New"]);
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

#[test]
fn fit_shortens_a_lane_order() {
    let resolved = resolved(vec![field(5, single_choice(), false, false)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Kanban;
    // The first lane comes twice, so the 200 kept are the first 200 different ones.
    stored.kanban = Some(Kanban {
        column: id(5),
        order: std::iter::once(0)
            .chain(0..250)
            .map(|number: u32| number.to_string())
            .collect(),
    });
    assert_eq!(check_view(&stored, &resolved), Err(None));

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.mode, ViewMode::Kanban);
    assert_eq!(
        fitted.kanban.as_ref().unwrap().order,
        (0..200)
            .map(|number| number.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(check_view(&fitted, &resolved), Ok(()));
}

#[test]
fn group_filters_are_kept() {
    let group = ResolvedGroup {
        id: id(50),
        name: "Details".into(),
        repeating: true,
        fields: vec![field(4, text(), false, false)],
        groups: Vec::new(),
    };
    let resolved = resolved(Vec::new(), vec![group]);
    let mut stored = view();
    stored.filters = vec![Filter {
        column: id(4),
        condition: Condition::Contains { text: "a".into() },
    }];
    stored.sort = vec![SortKey {
        column: id(4),
        descending: false,
    }];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(fitted.filters.len(), 1);
    assert!(fitted.sort.is_empty());
    assert_eq!(dropped, 1);
}

/// A group that was single when the view was saved may be repeating now: the filter on its field
/// stays (the entries are filtered), and the sort key, which only item fields have, is dropped and
/// reported.
#[test]
fn upgrading_a_view_keeps_a_group_filter_and_drops_a_group_sort() {
    let group = ResolvedGroup {
        id: id(50),
        name: "Details".into(),
        repeating: true,
        fields: vec![field(4, text(), false, false)],
        groups: Vec::new(),
    };
    let resolved = resolved(Vec::new(), vec![group]);
    let mut stored = view();
    stored.filters = vec![Filter {
        column: id(4),
        condition: Condition::Contains { text: "a".into() },
    }];
    stored.sort = vec![SortKey {
        column: id(4),
        descending: false,
    }];

    let (upgraded, dropped) = upgrade_view(&stored, &resolved);

    assert_eq!(upgraded.filters, stored.filters);
    assert!(upgraded.sort.is_empty());
    assert_eq!(
        dropped,
        vec![DroppedFilter {
            column: id(4),
            kind: Dropped::Sort
        }]
    );
}

/// Hiding a field takes it out of the form, not out of the views that use it.
#[test]
fn a_filter_and_a_sort_on_a_hidden_field_are_kept() {
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, text(), false, true),
        ],
        Vec::new(),
    );
    let mut stored = view();
    stored.filters = vec![contains(2, "x".into())];
    stored.sort = vec![SortKey {
        column: id(2),
        descending: false,
    }];

    assert_eq!(fit_view(&stored, &resolved), (stored.clone(), 0));
    assert_eq!(check_view(&stored, &resolved), Ok(()));
}

#[test]
fn kanban_on_a_lost_field_falls_back_to_table() {
    let resolved = resolved(vec![field(5, single_choice(), false, false)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Kanban;
    stored.kanban = Some(Kanban {
        column: id(9),
        order: vec!["New".into()],
    });

    let (fitted, _) = fit_view(&stored, &resolved);

    assert_eq!(fitted.mode, ViewMode::Table);
    assert!(fitted.kanban.is_none());
}

#[test]
fn read_only_choice_may_be_lanes() {
    let resolved = resolved(vec![field(5, single_choice(), true, false)], Vec::new());
    let mut stored = view();
    stored.mode = ViewMode::Kanban;
    stored.kanban = Some(Kanban {
        column: id(5),
        order: vec!["New".into()],
    });

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 0);
    assert_eq!(fitted.mode, ViewMode::Kanban);
    assert_eq!(fitted.kanban, stored.kanban);
}

#[test]
fn default_view_leaves_out_hidden_and_group_fields() {
    let group = ResolvedGroup {
        id: id(50),
        name: "Details".into(),
        repeating: false,
        fields: vec![field(3, text(), false, false)],
        groups: Vec::new(),
    };
    let resolved = resolved(
        vec![
            field(1, text(), false, false),
            field(2, text(), false, true),
        ],
        vec![group],
    );

    let answer = default_view(&resolved);

    assert_eq!(answer.id, Uuid::nil());
    assert_eq!(answer.name, "All items");
    assert_eq!(answer.parent, None);
    assert_eq!(
        answer.columns,
        vec![ViewColumn {
            column: id(1),
            width: None
        }]
    );
    assert!(answer.filters.is_empty());
    assert!(answer.sort.is_empty());
    assert_eq!(answer.page_size, 50);
    assert_eq!(answer.mode, ViewMode::Table);
    assert!(answer.kanban.is_none());
    assert!(answer.pinned.is_empty());
}

#[test]
fn resolved_type_reads_the_route_answer() {
    let field = |number: u128, name: &str, level: Value, kind: Value| {
        json!({
            "column": {
                "schema": 1,
                "id": id(number),
                "level": level,
                "name": name,
                "description": "",
                "group": "General",
                "kind": kind,
                "created": {"at": "2026-12-01T00:00:00Z", "by": {"id": "ann", "name": "Ann"}},
                "changed": null
            },
            "uses": {
                "column": id(number),
                "required": false,
                "hidden": false,
                "default": null,
                "read_only": false,
                "indexed": false,
                "unique": false
            }
        })
    };
    let text = json!({"kind": "text", "multiline": false, "max_length": 255});
    let number = json!({"kind": "number", "decimals": 0, "min": "1", "max": null});
    let shape = json!({
        "id": id(100),
        "version": 2,
        "chain": [[id(100), 2], [id(99), 1]],
        "root": {
            "id": id(100),
            "name": "Order",
            "repeating": false,
            "fields": [field(1, "Title", json!("org"), text.clone())],
            "groups": [{
                "id": id(50),
                "name": "Lines",
                "repeating": true,
                "fields": [field(2, "Quantity", json!({"site": id(7)}), number)],
                "groups": [{
                    "id": id(51),
                    "name": "Delivery",
                    "repeating": false,
                    "fields": [field(3, "Address", json!({"site": id(7)}), text)],
                    "groups": []
                }]
            }]
        }
    });

    let decoded: ResolvedType = serde_json::from_value(shape.clone()).unwrap();

    let (title, group) = decoded.field(id(1)).unwrap();
    assert_eq!((title.column.name.as_str(), group.id), ("Title", id(100)));
    assert_eq!(title.column.level, Level::Org);
    let (address, group) = decoded.field(id(3)).unwrap();
    assert_eq!(
        (address.column.name.as_str(), group.id),
        ("Address", id(51))
    );
    assert_eq!(address.column.level, Level::Site(id(7)));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), shape);
    // The page reads the answer with the smaller reader.
    assert_eq!(from_json::<ResolvedType>(shape).unwrap(), decoded);
}

fn number() -> ColumnKind {
    ColumnKind::Number {
        decimals: None,
        min: None,
        max: None,
    }
}

fn replacing(old: u128, new: u128, from: ColumnKind, to: ColumnKind) -> Replacement {
    Replacement {
        old: id(old),
        new: id(new),
        rule: ConvertRule::Plain { from, to },
        version: 2,
    }
}

/// A view sorting on column 1 and asking for "contains 1" in it, as saved before 1 became a number
/// (column 2).
fn view_on_text_column() -> ViewRecord {
    let mut stored = view();
    stored.columns = vec![ViewColumn {
        column: id(1),
        width: Some(120),
    }];
    stored.filters = vec![Filter {
        column: id(1),
        condition: Condition::Contains { text: "1".into() },
    }];
    stored.sort = vec![SortKey {
        column: id(1),
        descending: true,
    }];
    stored
}

#[test]
fn upgrade_follows_a_replaced_column_and_drops_what_no_longer_fits() {
    let mut now = resolved(vec![field(2, number(), false, false)], Vec::new());
    now.replaced = vec![replacing(1, 2, text(), number())];

    let (upgraded, dropped) = upgrade_view(&view_on_text_column(), &now);

    assert_eq!(upgraded.columns[0].column, id(2));
    assert_eq!(upgraded.columns[0].width, Some(120));
    assert_eq!(upgraded.sort[0].column, id(2));
    assert!(upgraded.sort[0].descending);
    assert!(upgraded.filters.is_empty());
    assert_eq!(
        dropped,
        vec![DroppedFilter {
            column: id(2),
            kind: Dropped::Filter
        }]
    );
}

#[test]
fn upgrade_keeps_a_filter_that_fits_the_new_kind() {
    let mut now = resolved(vec![field(2, number(), false, false)], Vec::new());
    now.replaced = vec![replacing(1, 2, text(), number())];
    let mut stored = view_on_text_column();
    stored.filters = vec![Filter {
        column: id(1),
        condition: Condition::Range {
            min: None,
            max: None,
        },
    }];

    let (upgraded, dropped) = upgrade_view(&stored, &now);

    assert_eq!(upgraded.filters[0].column, id(2));
    assert!(dropped.is_empty());
}

#[test]
fn upgrade_follows_a_chain_and_leaves_a_column_the_type_still_has() {
    // 1 became 2, and 2 became 3; 4 was never replaced.
    let mut now = resolved(
        vec![
            field(3, text(), false, false),
            field(4, text(), false, false),
        ],
        Vec::new(),
    );
    now.replaced = vec![
        replacing(1, 2, text(), number()),
        replacing(2, 3, number(), text()),
    ];
    let mut stored = view_on_text_column();
    stored.columns.push(ViewColumn {
        column: id(4),
        width: None,
    });

    let (upgraded, dropped) = upgrade_view(&stored, &now);

    let shown: Vec<Uuid> = upgraded
        .columns
        .iter()
        .map(|column| column.column)
        .collect();
    assert_eq!(shown, vec![id(3), id(4)]);
    assert_eq!(upgraded.filters[0].column, id(3));
    assert!(dropped.is_empty());
}

#[test]
fn upgrade_waits_while_the_type_still_serves_the_old_column() {
    // During a copy the replacing column's place shows the old column: nothing moves.
    let mut serving = resolved(vec![field(1, text(), false, false)], Vec::new());
    serving.replaced = vec![replacing(1, 2, text(), number())];
    let stored = view_on_text_column();

    assert_eq!(upgrade_view(&stored, &serving), (stored, Vec::new()));
}
