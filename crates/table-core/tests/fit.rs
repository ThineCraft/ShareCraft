#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::json;
use table_core::{
    Author, Chips, Choice, ColumnKind, ColumnRecord, Condition, Direction, FieldUse, Filter,
    Kanban, Level, ResolvedField, ResolvedGroup, ResolvedType, SortKey, Stamp, Unit, ViewColumn,
    ViewMode, ViewRecord, check_view, chips_default, default_view, fit_view,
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
    let resolved = resolved(vec![field(3, date(), false, false)], Vec::new());
    let mut stored = view();
    stored.filters = vec![
        Filter {
            column: id(3),
            condition: Condition::Between {
                from: Some("2026-02-30".into()),
                to: None,
            },
        },
        Filter {
            column: id(3),
            condition: Condition::Between {
                from: Some("2026-02-28".into()),
                to: None,
            },
        },
    ];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 1);
    assert_eq!(fitted.filters.len(), 1);
    assert_eq!(
        fitted.filters[0].condition,
        Condition::Between {
            from: Some("2026-02-28".into()),
            to: None,
        }
    );
}

#[test]
fn fit_drops_a_relative_count_outside_one_to_999() {
    let resolved = resolved(vec![field(3, date(), false, false)], Vec::new());
    let counted = |count| Condition::RelativeCount {
        direction: Direction::Next,
        count,
        unit: Unit::Week,
    };
    let mut stored = view();
    stored.filters = vec![
        Filter {
            column: id(3),
            condition: counted(0),
        },
        Filter {
            column: id(3),
            condition: counted(1000),
        },
        Filter {
            column: id(3),
            condition: counted(999),
        },
    ];

    let (fitted, dropped) = fit_view(&stored, &resolved);

    assert_eq!(dropped, 2);
    assert_eq!(fitted.filters.len(), 1);
    assert_eq!(fitted.filters[0].condition, counted(999));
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
    let shape = json!({
        "id": id(100),
        "version": 1,
        "chain": [[id(100), 1]],
        "root": {
            "id": id(100),
            "name": "Item",
            "repeating": false,
            "fields": [{
                "column": {
                    "schema": 1,
                    "id": id(1),
                    "level": "org",
                    "name": "Title",
                    "description": "",
                    "group": "General",
                    "kind": {"kind": "text", "multiline": false, "max_length": 255},
                    "created": {"at": "2026-12-01T00:00:00Z", "by": {"id": "ann", "name": "Ann"}},
                    "changed": null
                },
                "uses": {
                    "column": id(1),
                    "required": false,
                    "hidden": false,
                    "default": null,
                    "read_only": false,
                    "indexed": false,
                    "unique": false
                }
            }],
            "groups": []
        }
    });

    let decoded: ResolvedType = serde_json::from_value(shape.clone()).unwrap();

    assert_eq!(decoded.root.fields[0].column.name, "Title");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), shape);
}
