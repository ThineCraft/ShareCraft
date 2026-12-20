#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::too_many_arguments,
    clippy::unwrap_used
)]

use std::collections::HashSet;
use std::str::FromStr;

use jiff::{Timestamp, tz::TimeZone};
use records::test_support::TestDb;
use records::{ColumnMap, GroupMap, ItemQuery, ListMap, QueryError, StructureStep};
use revisions::{ColumnKind, Condition, Decimal, Filter, RelativePeriod, SortKey};
use serde_json::Value;
use sqlx::AssertSqlSafe;
use table_core::{Direction, Unit};
use uuid::Uuid;

const NOW: &str = "2026-12-05T12:00:00Z";

struct World {
    test: TestDb,
    map: ListMap,
    title: Uuid,
    supplier: Uuid,
    order_date: Uuid,
    amount: Uuid,
    ordered_at: Uuid,
    lookup: Uuid,
    tags: Uuid,
    product: Uuid,
    quantity: Uuid,
    chair: Uuid,
}

#[derive(Default)]
struct Item {
    title: String,
    supplier: Option<String>,
    order_date: Option<String>,
    amount: Option<String>,
    ordered_at: Option<String>,
    lookup: Option<(Uuid, String)>,
    tags: Option<Vec<String>>,
    lines: Vec<Line>,
    modified_at: Option<String>,
}

struct Line {
    product: Uuid,
    shown: String,
    quantity: String,
}

impl Item {
    fn named(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }
}

impl World {
    async fn new() -> Self {
        let test = TestDb::create().await;
        let site = Uuid::new_v4();
        let list = Uuid::new_v4();
        let content_type = Uuid::new_v4();
        sqlx::query(
            "insert into nodes (id, kind, site_id, parent_id, name, created_at) \
             values ($1, 'site', $1, null, 'Team', now()), \
                    ($2, 'list', $1, $1, 'Orders', now())",
        )
        .bind(site)
        .bind(list)
        .execute(test.db.test_pool())
        .await
        .unwrap();
        sqlx::query(
            "insert into content_types \
                 (id, level_site, name, description, version, record, created_at, created_by) \
             values ($1, null, 'Purchase order', '', 1, '{}'::jsonb, '', '{}'::jsonb)",
        )
        .bind(content_type)
        .execute(test.db.test_pool())
        .await
        .unwrap();
        let table_no: i32 = sqlx::query_scalar(
            "insert into lists (id, site, content_type) values ($1, $2, $3) returning table_no",
        )
        .bind(list)
        .bind(site)
        .bind(content_type)
        .fetch_one(test.db.test_pool())
        .await
        .unwrap();

        let title = Uuid::new_v4();
        let supplier = Uuid::new_v4();
        let order_date = Uuid::new_v4();
        let amount = Uuid::new_v4();
        let ordered_at = Uuid::new_v4();
        let lookup = Uuid::new_v4();
        let tags = Uuid::new_v4();
        let product = Uuid::new_v4();
        let quantity = Uuid::new_v4();
        let lines = Uuid::new_v4();
        let chair = Uuid::new_v4();
        let kinds = [
            (
                title,
                "Title",
                ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
            ),
            (
                supplier,
                "Supplier",
                ColumnKind::Text {
                    multiline: false,
                    max_length: 255,
                },
            ),
            (order_date, "Order date", ColumnKind::Date { time: false }),
            (
                amount,
                "Amount",
                ColumnKind::Currency {
                    code: "USD".into(),
                    decimals: 2,
                },
            ),
            (ordered_at, "Ordered at", ColumnKind::Date { time: true }),
            (
                lookup,
                "Buyer",
                ColumnKind::Lookup {
                    list: Uuid::new_v4(),
                    shown: Uuid::new_v4(),
                },
            ),
            (
                tags,
                "Tags",
                ColumnKind::Choice {
                    choices: Vec::new(),
                    multiple: true,
                },
            ),
            (
                product,
                "Product",
                ColumnKind::Lookup {
                    list: Uuid::new_v4(),
                    shown: Uuid::new_v4(),
                },
            ),
            (
                quantity,
                "Quantity",
                ColumnKind::Number {
                    decimals: Some(0),
                    min: Some(Decimal::from_str("0").unwrap()),
                    max: None,
                },
            ),
        ];
        for (column, name, kind) in &kinds {
            sqlx::query(
                "insert into list_columns_def \
                     (id, name, description, grp, kind, created_at, created_by) \
                 values ($1, $2, '', '', $3, '', '{}'::jsonb)",
            )
            .bind(column)
            .bind(name)
            .bind(serde_json::to_value(kind).unwrap())
            .execute(test.db.test_pool())
            .await
            .unwrap();
        }

        let group = GroupMap {
            group: lines,
            parent_group: None,
            repeating: true,
            group_no: Some(1),
            item_indexed: false,
            parent_indexed: false,
        };
        let mappings = [
            mapping(title, None, 1, "text"),
            mapping(supplier, None, 2, "text"),
            mapping(order_date, None, 3, "date"),
            mapping(amount, None, 4, "numeric(19,4)"),
            mapping(ordered_at, None, 5, "timestamptz"),
            mapping(lookup, None, 6, "uuid"),
            mapping(tags, None, 7, "text[]"),
            mapping(product, Some(lines), 8, "uuid"),
            mapping(quantity, Some(lines), 9, "numeric"),
        ];
        let mut steps = vec![
            StructureStep::create_item_table(table_no),
            StructureStep::add_group(table_no, group),
        ];
        for map in mappings {
            let group_no = map.group.map(|_| 1);
            let shown = map.pg_type == "uuid";
            steps.push(StructureStep::add_column(table_no, group_no, map, shown));
        }
        test.db.apply_steps(list, 0, &steps).await.unwrap();
        let map = test.db.list_map(list).await.unwrap();

        Self {
            test,
            map,
            title,
            supplier,
            order_date,
            amount,
            ordered_at,
            lookup,
            tags,
            product,
            quantity,
            chair,
        }
    }

    async fn insert(&self, item: Item) -> Uuid {
        let id = Uuid::new_v4();
        let actor = Uuid::new_v4();
        let modified_at = item.modified_at.as_deref().unwrap_or(NOW);
        let (lookup, lookup_shown) = item
            .lookup
            .map_or((None, None), |(id, shown)| (Some(id), Some(shown)));
        let table = records::item_table(self.map.table_no);
        sqlx::query(AssertSqlSafe(format!(
            "insert into {table} \
                 (id, version, type_version, created_at, created_by, modified_at, modified_by, \
                  c_1, c_2, c_3, c_4, c_5, c_6, c_6_shown, c_7) \
             values ($1, 'v1', 1, $2::timestamptz, $3, $2::timestamptz, $3, \
                     $4, $5, $6::date, $7::numeric, $8::timestamptz, $9, $10, $11)"
        )))
        .bind(id)
        .bind(modified_at)
        .bind(actor)
        .bind(item.title)
        .bind(item.supplier)
        .bind(item.order_date)
        .bind(item.amount)
        .bind(item.ordered_at)
        .bind(lookup)
        .bind(lookup_shown)
        .bind(item.tags)
        .execute(self.test.db.test_pool())
        .await
        .unwrap();

        let group = records::group_table(self.map.table_no, 1);
        for (position, line) in item.lines.into_iter().enumerate() {
            sqlx::query(AssertSqlSafe(format!(
                "insert into {group} \
                     (id, item_id, parent_entry_id, pos, c_8, c_8_shown, c_9) \
                 values ($1, $2, null, $3, $4, $5, $6::numeric)"
            )))
            .bind(Uuid::new_v4())
            .bind(id)
            .bind(i32::try_from(position).unwrap())
            .bind(line.product)
            .bind(line.shown)
            .bind(line.quantity)
            .execute(self.test.db.test_pool())
            .await
            .unwrap();
        }
        id
    }

    async fn query(
        &self,
        filters: &[Filter],
        sort: &[SortKey],
        pinned: &[Uuid],
        offset: i64,
        limit: i64,
        zone: &TimeZone,
        now: Timestamp,
    ) -> Result<records::QueryResult, QueryError> {
        self.test
            .db
            .query_items(
                &self.map,
                &ItemQuery {
                    filters,
                    sort,
                    pinned,
                    offset,
                    limit,
                    zone,
                    now,
                    flagged: false,
                },
            )
            .await
    }
}

fn mapping(column: Uuid, group: Option<Uuid>, column_no: i32, pg_type: &str) -> ColumnMap {
    ColumnMap {
        column,
        group,
        column_no,
        pg_type: pg_type.into(),
        indexed: false,
        unique: false,
    }
}

fn now() -> Timestamp {
    NOW.parse().unwrap()
}

fn ids(items: &[Value]) -> Vec<Uuid> {
    items
        .iter()
        .map(|item| Uuid::parse_str(item["id"].as_str().unwrap()).unwrap())
        .collect()
}

fn line(product: Uuid, shown: &str, quantity: &str) -> Line {
    Line {
        product,
        shown: shown.into(),
        quantity: quantity.into(),
    }
}

#[tokio::test]
async fn one_line_matches_both_conditions() {
    let w = World::new().await;
    let good = w
        .insert(Item {
            lines: vec![line(w.chair, "Chair", "9")],
            ..Item::named("Good")
        })
        .await;
    w.insert(Item {
        lines: vec![
            line(w.chair, "Chair", "1"),
            line(Uuid::new_v4(), "Table", "9"),
        ],
        ..Item::named("Split")
    })
    .await;
    let filters = [
        Filter {
            column: w.product,
            condition: Condition::AnyOfIds { ids: vec![w.chair] },
        },
        Filter {
            column: w.quantity,
            condition: Condition::Range {
                min: Some(Decimal::from_str("8").unwrap()),
                max: None,
            },
        },
    ];

    let result = w
        .query(&filters, &[], &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![good]);
}

#[tokio::test]
async fn text_contains_escapes_wildcards() {
    let w = World::new().await;
    let literal = w.insert(Item::named("50% off")).await;
    w.insert(Item::named("500 off")).await;
    let filters = [Filter {
        column: w.title,
        condition: Condition::Contains { text: "50%".into() },
    }];

    let result = w
        .query(&filters, &[], &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![literal]);
}

#[tokio::test]
async fn hostile_filter_text_is_data() {
    let w = World::new().await;
    let hostile = "'; drop table lists; -- 🫠";
    let matching = w.insert(Item::named(hostile)).await;
    let filters = [Filter {
        column: w.title,
        condition: Condition::Contains {
            text: hostile.into(),
        },
    }];

    let result = w
        .query(&filters, &[], &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![matching]);
}

#[tokio::test]
async fn range_can_be_exactly_zero() {
    let w = World::new().await;
    let zero = w
        .insert(Item {
            amount: Some("0".into()),
            ..Item::named("Zero")
        })
        .await;
    w.insert(Item {
        amount: Some("1".into()),
        ..Item::named("One")
    })
    .await;
    let filters = [Filter {
        column: w.amount,
        condition: Condition::Range {
            min: Some(Decimal::from_str("0").unwrap()),
            max: Some(Decimal::from_str("0").unwrap()),
        },
    }];

    let result = w
        .query(&filters, &[], &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![zero]);
}

#[tokio::test]
async fn open_ended_ranges() {
    let w = World::new().await;
    let negative = w
        .insert(Item {
            amount: Some("-2".into()),
            ..Item::named("Negative")
        })
        .await;
    w.insert(Item {
        amount: Some("0".into()),
        ..Item::named("Zero")
    })
    .await;
    let positive = w
        .insert(Item {
            amount: Some("5".into()),
            ..Item::named("Positive")
        })
        .await;

    let above = [Filter {
        column: w.amount,
        condition: Condition::Range {
            min: Some(Decimal::from_str("1").unwrap()),
            max: None,
        },
    }];
    let below = [Filter {
        column: w.amount,
        condition: Condition::Range {
            min: None,
            max: Some(Decimal::from_str("-1").unwrap()),
        },
    }];
    assert_eq!(
        ids(&w
            .query(&above, &[], &[], 0, 25, &TimeZone::UTC, now())
            .await
            .unwrap()
            .items),
        vec![positive]
    );
    assert_eq!(
        ids(&w
            .query(&below, &[], &[], 0, 25, &TimeZone::UTC, now())
            .await
            .unwrap()
            .items),
        vec![negative]
    );
}

#[tokio::test]
async fn relative_dates_use_the_time_zone() {
    let w = World::new().await;
    let order = w
        .insert(Item {
            ordered_at: Some("2026-12-05T10:00:00Z".into()),
            ..Item::named("Order")
        })
        .await;
    let today = [Filter {
        column: w.ordered_at,
        condition: Condition::Relative {
            period: RelativePeriod::Today,
        },
    }];
    let yesterday = [Filter {
        column: w.ordered_at,
        condition: Condition::Relative {
            period: RelativePeriod::Yesterday,
        },
    }];
    let auckland = TimeZone::get("Pacific/Auckland").unwrap();

    assert_eq!(
        ids(&w
            .query(&today, &[], &[], 0, 25, &TimeZone::UTC, now())
            .await
            .unwrap()
            .items),
        vec![order]
    );
    assert_eq!(
        ids(&w
            .query(&yesterday, &[], &[], 0, 25, &auckland, now())
            .await
            .unwrap()
            .items),
        vec![order]
    );
}

fn last_month(column: Uuid) -> [Filter; 1] {
    [Filter {
        column,
        condition: Condition::RelativeCount {
            direction: Direction::Last,
            count: 1,
            unit: Unit::Month,
        },
    }]
}

#[tokio::test]
async fn counted_relative_dates_use_the_time_zone() {
    // At NOW, Auckland's day is 2026-12-06 and Los Angeles's is 2026-12-05, so Last 1 Month runs
    // from 2026-11-01 through that day. Each row is (date, instant, inside the range).
    let cases = [
        (
            "Pacific/Auckland",
            [
                ("2026-11-01", "2026-11-01T00:00:00+13:00", true),
                ("2026-12-06", "2026-12-06T23:59:59+13:00", true),
                ("2026-10-31", "2026-10-31T23:59:59+13:00", false),
                ("2026-12-07", "2026-12-07T00:00:00+13:00", false),
            ],
        ),
        (
            "America/Los_Angeles",
            [
                ("2026-11-01", "2026-11-01T00:00:00-07:00", true),
                ("2026-12-05", "2026-12-05T23:59:59-08:00", true),
                ("2026-10-31", "2026-10-31T23:59:59-07:00", false),
                ("2026-12-06", "2026-12-06T00:00:00-08:00", false),
            ],
        ),
    ];
    for (zone_name, rows) in cases {
        let w = World::new().await;
        let zone = TimeZone::get(zone_name).unwrap();
        let mut expected = Vec::new();
        for (date, instant, inside) in rows {
            let id = w
                .insert(Item {
                    order_date: Some(date.into()),
                    ordered_at: Some(instant.into()),
                    ..Item::named(date)
                })
                .await;
            if inside {
                expected.push(id);
            }
        }
        expected.sort();
        for column in [w.order_date, w.ordered_at] {
            let filters = last_month(column);
            let mut found = ids(&w
                .query(&filters, &[], &[], 0, 25, &zone, now())
                .await
                .unwrap()
                .items);
            found.sort();
            assert_eq!(found, expected, "{zone_name}");
        }
    }
}

#[tokio::test]
async fn between_dates_on_a_date_time_column_use_the_zone_and_include_the_last_day() {
    let w = World::new().await;
    let on_to_day = w
        .insert(Item {
            ordered_at: Some("2026-12-05T23:30:00+13:00".into()),
            ..Item::named("On the to day")
        })
        .await;
    w.insert(Item {
        ordered_at: Some("2026-12-06T00:00:00+13:00".into()),
        ..Item::named("At the exclusive boundary")
    })
    .await;
    w.insert(Item {
        ordered_at: Some("2026-12-06T00:30:00+13:00".into()),
        ..Item::named("After the to day")
    })
    .await;
    let filters = [Filter {
        column: w.ordered_at,
        condition: Condition::Between {
            from: Some("2026-12-05".into()),
            to: Some("2026-12-05".into()),
        },
    }];
    let auckland = TimeZone::get("Pacific/Auckland").unwrap();

    let result = w
        .query(&filters, &[], &[], 0, 25, &auckland, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![on_to_day]);
}

#[tokio::test]
async fn malformed_between_is_does_not_fit() {
    let w = World::new().await;
    let malformed_from = [Filter {
        column: w.ordered_at,
        condition: Condition::Between {
            from: Some("tomorrow".into()),
            to: None,
        },
    }];

    assert!(matches!(
        w.query(
            &malformed_from,
            &[],
            &[],
            0,
            25,
            &TimeZone::UTC,
            now()
        )
            .await,
        Err(QueryError::DoesNotFit(column)) if column == w.ordered_at
    ));

    let malformed_to = [Filter {
        column: w.order_date,
        condition: Condition::Between {
            from: None,
            to: Some("tomorrow".into()),
        },
    }];
    assert!(matches!(
        w.query(
            &malformed_to,
            &[],
            &[],
            0,
            25,
            &TimeZone::UTC,
            now()
        )
        .await,
        Err(QueryError::DoesNotFit(column)) if column == w.order_date
    ));
}

#[tokio::test]
async fn multi_column_sort_with_nulls_last() {
    let w = World::new().await;
    let a_early = w
        .insert(Item {
            supplier: Some("A".into()),
            order_date: Some("2026-12-01".into()),
            ..Item::named("A early")
        })
        .await;
    let a_late = w
        .insert(Item {
            supplier: Some("A".into()),
            order_date: Some("2026-12-02".into()),
            ..Item::named("A late")
        })
        .await;
    let b = w
        .insert(Item {
            supplier: Some("B".into()),
            order_date: Some("2026-11-01".into()),
            ..Item::named("B")
        })
        .await;
    let empty = w.insert(Item::named("Empty")).await;
    let sort = [
        SortKey {
            column: w.supplier,
            descending: false,
        },
        SortKey {
            column: w.order_date,
            descending: false,
        },
    ];

    let result = w
        .query(&[], &sort, &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![a_early, a_late, b, empty]);

    let descending = [
        SortKey {
            column: w.supplier,
            descending: true,
        },
        SortKey {
            column: w.order_date,
            descending: true,
        },
    ];
    let result = w
        .query(&[], &descending, &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![b, a_late, a_early, empty]);
}

#[tokio::test]
async fn lookup_sorts_by_shown_text() {
    let w = World::new().await;
    let zulu = w
        .insert(Item {
            lookup: Some((Uuid::from_u128(1), "Zulu".into())),
            ..Item::named("Zulu")
        })
        .await;
    let alpha = w
        .insert(Item {
            lookup: Some((Uuid::from_u128(u128::MAX), "Alpha".into())),
            ..Item::named("Alpha")
        })
        .await;
    let sort = [SortKey {
        column: w.lookup,
        descending: false,
    }];

    let result = w
        .query(&[], &sort, &[], 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.items), vec![alpha, zulu]);
}

#[tokio::test]
async fn sort_on_group_or_multi_value_is_refused() {
    let w = World::new().await;
    let group = [SortKey {
        column: w.product,
        descending: false,
    }];
    let multiple = [SortKey {
        column: w.tags,
        descending: false,
    }];

    assert!(matches!(
        w.query(&[], &group, &[], 0, 25, &TimeZone::UTC, now())
            .await,
        Err(QueryError::NotSortable(column)) if column == w.product
    ));
    assert!(matches!(
        w.query(&[], &multiple, &[], 0, 25, &TimeZone::UTC, now())
            .await,
        Err(QueryError::NotSortable(column)) if column == w.tags
    ));
}

#[tokio::test]
async fn pinned_items_come_first_and_leave_the_page() {
    let w = World::new().await;
    let pinned_outside = w.insert(Item::named("Other")).await;
    let pinned_matching = w.insert(Item::named("Match pin")).await;
    let regular = w.insert(Item::named("Match row")).await;
    let filters = [Filter {
        column: w.title,
        condition: Condition::Contains {
            text: "match".into(),
        },
    }];
    let pinned = [pinned_outside, pinned_matching];

    let result = w
        .query(&filters, &[], &pinned, 0, 25, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(ids(&result.pinned), pinned);
    assert_eq!(ids(&result.items), vec![regular]);
    assert_eq!(result.total, 1);
}

#[tokio::test]
async fn total_counts_the_filter() {
    let w = World::new().await;
    for (title, supplier) in [("One", "Acme"), ("Two", "Acme"), ("Three", "Other")] {
        w.insert(Item {
            supplier: Some(supplier.into()),
            ..Item::named(title)
        })
        .await;
    }
    let filters = [Filter {
        column: w.supplier,
        condition: Condition::Contains {
            text: "acme".into(),
        },
    }];

    let result = w
        .query(&filters, &[], &[], 0, 1, &TimeZone::UTC, now())
        .await
        .unwrap();
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.total, 2);
}

#[tokio::test]
async fn paging_with_ties_is_stable() {
    let w = World::new().await;
    for number in 0..120 {
        w.insert(Item {
            supplier: (number < 20).then(|| "A".into()),
            modified_at: Some("2026-12-05T12:00:00Z".into()),
            ..Item::named(format!("Order {number}"))
        })
        .await;
    }
    let sort = [SortKey {
        column: w.supplier,
        descending: false,
    }];
    let mut all = Vec::new();
    for offset in (0..125).step_by(25) {
        let page = w
            .query(&[], &sort, &[], offset, 25, &TimeZone::UTC, now())
            .await
            .unwrap();
        assert_eq!(page.total, 120);
        all.extend(ids(&page.items));
    }

    assert_eq!(all.len(), 120);
    assert_eq!(all.iter().copied().collect::<HashSet<_>>().len(), 120);
}

/// The order is exactly: the sorted column (empty last), then newest change, then the larger id,
/// and a page boundary falls in the middle of a run of equal values. Pages of 7 cut the runs.
#[tokio::test]
async fn ties_are_ordered_by_modified_then_id_across_page_boundaries() {
    let w = World::new().await;
    let mut expected: Vec<(Option<&str>, &str, Uuid)> = Vec::new();
    for number in 0..40 {
        let supplier = match number % 3 {
            0 => Some("A"),
            1 => Some("B"),
            _ => None,
        };
        // Two change times, so that both the time and the id break ties.
        let modified = if number % 2 == 0 {
            "2026-12-05T12:00:00Z"
        } else {
            "2026-12-06T12:00:00Z"
        };
        let id = w
            .insert(Item {
                supplier: supplier.map(Into::into),
                modified_at: Some(modified.into()),
                ..Item::named(format!("Order {number}"))
            })
            .await;
        expected.push((supplier, modified, id));
    }
    // Empty last; then the newest change first; then the larger id first.
    expected.sort_by(|a, b| {
        (a.0.is_none(), a.0)
            .cmp(&(b.0.is_none(), b.0))
            .then_with(|| b.1.cmp(a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    let expected: Vec<Uuid> = expected.into_iter().map(|item| item.2).collect();
    let sort = [SortKey {
        column: w.supplier,
        descending: false,
    }];
    let mut all = Vec::new();
    for offset in (0..42).step_by(7) {
        let page = w
            .query(&[], &sort, &[], offset, 7, &TimeZone::UTC, now())
            .await
            .unwrap();
        assert_eq!(page.total, 40);
        all.extend(ids(&page.items));
    }
    assert_eq!(all, expected);
}

#[tokio::test]
async fn flagged_items_are_found_through_the_flags_not_by_scanning_the_table() {
    let w = World::new().await;
    let pool = w.test.db.test_pool();
    let table = records::item_table(w.map.table_no);
    let list = w.map.list;
    sqlx::query(AssertSqlSafe(format!(
        "insert into {table} \
             (id, version, type_version, created_at, created_by, modified_at, modified_by, c_1) \
         select gen_random_uuid(), 'v1', 1, now(), gen_random_uuid(), now(), gen_random_uuid(), 'x' \
         from generate_series(1, 5000)"
    )))
    .execute(pool)
    .await
    .unwrap();
    let some: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select id from {table} order by id limit 3"
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    for item in &some {
        sqlx::query(
            "insert into list_item_flags (list_id, item_id, column_id, reason, old_value) \
             values ($1, $2, $3, 'unconverted', '\"old\"'::jsonb)",
        )
        .bind(list)
        .bind(item)
        .bind(w.title)
        .execute(pool)
        .await
        .unwrap();
    }
    // One of the three is in the bin: it is neither found nor counted.
    sqlx::query(AssertSqlSafe(format!(
        "update {table} set deleted_at = now() where id = $1"
    )))
    .bind(some[0])
    .execute(pool)
    .await
    .unwrap();

    let zone = TimeZone::UTC;
    let found = w
        .test
        .db
        .query_items(
            &w.map,
            &ItemQuery {
                filters: &[],
                sort: &[],
                pinned: &[],
                offset: 0,
                limit: 50,
                zone: &zone,
                now: now(),
                flagged: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(found.total, 2);
    let mut expected = some[1..].to_vec();
    expected.sort();
    let mut got = ids(&found.items);
    got.sort();
    assert_eq!(got, expected);
    assert_eq!(w.test.db.flagged_count(list).await.unwrap(), 2);

    // The condition goes through the flags' primary key and the item table's: no scan of the items.
    sqlx::query(AssertSqlSafe(format!("analyze {table}")))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("analyze list_item_flags")
        .execute(pool)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "explain select item_row.id from {table} item_row \
         where item_row.deleted_at is null and {}'{list}')",
        records::FLAGGED_ROWS_SQL
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    let plan = plan.join("\n");
    assert!(!plan.contains(&format!("Seq Scan on {table}")), "{plan}");
}

/// A million rows made in the database (no Git): how long a page and a count take. Run with
/// `cargo test -p records --test list_query million_rows -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "a million rows; run by hand"]
async fn million_rows_page_and_count_times() {
    let w = World::new().await;
    let pool = w.test.db.test_pool();
    let table = records::item_table(w.map.table_no);
    sqlx::query(AssertSqlSafe(format!(
        "insert into {table} \
             (id, version, type_version, created_at, created_by, modified_at, modified_by, \
              c_1, c_2, c_4) \
         select gen_random_uuid(), 'v1', 1, now(), gen_random_uuid(), \
                now() - (g || ' seconds')::interval, gen_random_uuid(), \
                'Order ' || g, 'Supplier ' || (g % 500), (g::bigint * 7919 % 100000)::numeric / 100 \
         from generate_series(1, 1000000) g"
    )))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "create index lt_{}_c_4_ix on {table} (c_4)",
        w.map.table_no
    )))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("vacuum analyze {table}")))
        .execute(pool)
        .await
        .unwrap();

    let by_amount = [SortKey {
        column: w.amount,
        descending: false,
    }];
    let by_title = [SortKey {
        column: w.title,
        descending: false,
    }];
    let few = [Filter {
        column: w.amount,
        condition: Condition::Range {
            min: Some(Decimal::from_str("0").unwrap()),
            max: Some(Decimal::from_str("1").unwrap()),
        },
    }];
    let mut report = |what: &str, took: std::time::Duration| {
        println!("million: {what}: {:.0} ms", took.as_secs_f64() * 1000.0);
    };
    for (what, filters, sort, offset) in [
        (
            "page 0, sorted by the indexed Amount",
            &[][..],
            &by_amount[..],
            0,
        ),
        (
            "page 19, sorted by the indexed Amount",
            &[][..],
            &by_amount[..],
            950,
        ),
        (
            "page 0, sorted by Title (no index)",
            &[][..],
            &by_title[..],
            0,
        ),
        (
            "page 19, sorted by Title (no index)",
            &[][..],
            &by_title[..],
            950,
        ),
        ("page 0, no sort", &[][..], &[][..], 0),
        (
            "page 0, Amount from 0 to 1, sorted by Amount",
            &few[..],
            &by_amount[..],
            0,
        ),
    ] {
        let started = std::time::Instant::now();
        let page = w
            .query(filters, sort, &[], offset, 50, &TimeZone::UTC, now())
            .await
            .unwrap();
        report(what, started.elapsed());
        println!("million:   total {} items {}", page.total, page.items.len());
    }
}
