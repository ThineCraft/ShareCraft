//! Stored settings for shared and personal list views.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::fields::{Decimal, ResolvedType};
use crate::json::tagged_enum;
use crate::values::DecimalParts;

/// The most columns a view may sort by.
pub const MAX_SORT_KEYS: usize = 5;
pub(crate) const MAX_TICKED_VALUES: usize = 200;
/// The most items a view may pin.
pub const MAX_PINNED_ITEMS: usize = 50;
/// The narrowest fixed column width, in pixels.
pub const MIN_COLUMN_WIDTH: u16 = 60;
/// The widest fixed column width, in pixels.
pub const MAX_COLUMN_WIDTH: u16 = 800;
const PAGE_SIZES: [u16; 4] = [25, 50, 100, 200];
/// The longest text in a view's settings, in characters: what a contains filter looks for, an end
/// of a number range, a ticked choice, and a lane. Choices have no limit of their own.
pub(crate) const MAX_TEXT_CHARS: usize = 1000;
/// The most digits after the decimal point in an end of a number range, as in a number field.
pub(crate) const MAX_FRACTION_DIGITS: usize = 10;
/// The most lanes a kanban order may list: as many as a choice field may have choices.
pub(crate) const MAX_LANES: usize = 200;
/// The largest count a relative-count date filter may hold.
pub const MAX_RELATIVE_COUNT: u16 = 999;

/// One saved presentation of a list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewRecord {
    /// The view's lasting identifier.
    pub id: Uuid,
    /// Its display name.
    pub name: String,
    /// The shared view from which this personal view was copied, if any.
    pub parent: Option<Uuid>,
    /// Visible columns in display order.
    pub columns: Vec<ViewColumn>,
    /// Structured column filters.
    pub filters: Vec<Filter>,
    /// Sort keys in priority order.
    pub sort: Vec<SortKey>,
    /// Rows shown on one table page.
    pub page_size: u16,
    /// Table, kanban or chips presentation.
    pub mode: ViewMode,
    /// Kanban settings, when configured.
    pub kanban: Option<Kanban>,
    /// Items displayed above the filtered, paged rows.
    pub pinned: Vec<Uuid>,
    /// Whether this personal view is the person's own automatic copy of a shared view or of All
    /// items, made when they first change it. It is not updated from the original unless the
    /// person asks.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto: bool,
    /// The fingerprint of the shared view or field list this copy was taken from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Chip settings, used by the chips presentation. `None` means the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chips: Option<Chips>,
}

/// Which field labels each chip and which single-choice field tints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chips {
    /// The visible root field whose value is the chip's label.
    pub label: Uuid,
    /// The visible single-choice root field whose choice colour tints the chip, if any.
    pub colour: Option<Uuid>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One visible column and its optional fixed width.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewColumn {
    /// The column definition identifier.
    pub column: Uuid,
    /// Width in pixels; `None` means automatic sizing.
    pub width: Option<u16>,
}

/// One column's filter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// The filtered column definition identifier.
    pub column: Uuid,
    /// The structured condition for the column's kind.
    pub condition: Condition,
}

tagged_enum! {
    "op", ConditionFields;
    /// A typed filter condition.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Condition {
        /// Case-insensitive text containment.
        Contains {
            /// Text to find literally.
            text: String,
        },
        /// An inclusive number or currency range with either end open.
        Range {
            /// Inclusive lower bound.
            min: Option<Decimal>,
            /// Inclusive upper bound.
            max: Option<Decimal>,
        },
        /// A date or date-time range with either end open.
        Between {
            /// Inclusive lower bound as a date or RFC 3339 value.
            from: Option<String>,
            /// Inclusive upper bound as a date or RFC 3339 value.
            to: Option<String>,
        },
        /// A date period relative to the viewer's time zone.
        Relative {
            /// The relative period.
            period: RelativePeriod,
        },
        /// The last or next whole number of weeks, months or years, counted from the viewer's
        /// today.
        RelativeCount {
            /// Whether the period looks back or ahead.
            direction: Direction,
            /// How many units, from 1 to 999.
            count: u16,
            /// The unit counted.
            unit: Unit,
        },
        /// A yes/no value.
        Is {
            /// The required value.
            value: bool,
        },
        /// Any of the selected choice values.
        AnyOf {
            /// Selected stored choice values.
            values: Vec<String>,
        },
        /// Any of the selected person or lookup identifiers.
        AnyOfIds {
            /// Selected identifiers.
            ids: Vec<Uuid>,
        },
    }
}

/// A date range relative to the viewer's current date.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelativePeriod {
    /// The current day.
    Today,
    /// The preceding day.
    Yesterday,
    /// Monday through the next Monday containing the current day.
    ThisWeek,
    /// The preceding Monday-through-Monday week.
    LastWeek,
    /// The current calendar month.
    ThisMonth,
    /// The preceding calendar month.
    LastMonth,
    /// The current calendar year.
    ThisYear,
    /// The preceding calendar year.
    LastYear,
}

/// Whether a counted date period looks back from today or ahead of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Back from today, ending with today.
    Last,
    /// Ahead of today, starting with today.
    Next,
}

/// The unit a counted date period is measured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// Whole Monday-to-Sunday weeks.
    Week,
    /// Whole calendar months.
    Month,
    /// Whole calendar years.
    Year,
}

/// One item-level sort key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortKey {
    /// The sorted column definition identifier.
    pub column: Uuid,
    /// Whether values sort in descending order.
    pub descending: bool,
}

/// How a view presents its items.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    /// Rows and columns.
    Table,
    /// Cards grouped into lanes.
    Kanban,
    /// Cards shown as chips.
    Chips,
}

/// Kanban lane settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kanban {
    /// The single-choice column grouping the cards.
    pub column: Uuid,
    /// Choice values placed first, in lane order.
    pub order: Vec<String>,
}

/// A view exceeds a stored-shape limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid view shape")]
pub struct ViewShapeError;

impl ViewRecord {
    /// Checks limits that are independent of a list's current column definitions.
    pub fn check_shape(&self) -> Result<(), ViewShapeError> {
        let filter_columns = self
            .filters
            .iter()
            .map(|filter| filter.column)
            .collect::<HashSet<_>>();
        let filters_are_unique = filter_columns.len() == self.filters.len();
        let ticked_values_fit = self.filters.iter().all(|filter| match &filter.condition {
            Condition::AnyOf { values } => values.len() <= MAX_TICKED_VALUES,
            Condition::AnyOfIds { ids } => ids.len() <= MAX_TICKED_VALUES,
            _ => true,
        });
        let counts_fit = self.filters.iter().all(|filter| match &filter.condition {
            Condition::RelativeCount { count, .. } => (1..=MAX_RELATIVE_COUNT).contains(count),
            _ => true,
        });
        let widths_fit = self.columns.iter().all(|column| {
            column
                .width
                .is_none_or(|width| (MIN_COLUMN_WIDTH..=MAX_COLUMN_WIDTH).contains(&width))
        });
        let columns_are_unique = all_different(self.columns.iter().map(|column| column.column));
        let texts_fit = self
            .filters
            .iter()
            .all(|filter| texts_fit(&filter.condition));
        let lanes_fit = self.kanban.as_ref().is_none_or(|kanban| {
            kanban.order.len() <= MAX_LANES
                && all_different(kanban.order.iter())
                && kanban.order.iter().all(|lane| text_fits(lane))
        });
        let base_fits = self.base.as_deref().is_none_or(is_fingerprint);
        let valid = self.sort.len() <= MAX_SORT_KEYS
            && filters_are_unique
            && ticked_values_fit
            && counts_fit
            && self.pinned.len() <= MAX_PINNED_ITEMS
            && PAGE_SIZES.contains(&self.page_size)
            && widths_fit
            && columns_are_unique
            && texts_fit
            && lanes_fit
            && base_fits;
        valid.then_some(()).ok_or(ViewShapeError)
    }

    /// The fingerprint of the view's settings: the first 32 lowercase hexadecimal digits of the
    /// SHA-256 of its compact JSON. The id, name, parent, `auto` and `base` are left out, so
    /// renaming a shared view or copying it does not change it.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let settings = Self {
            id: Uuid::nil(),
            name: String::new(),
            parent: None,
            auto: false,
            base: None,
            ..self.clone()
        };
        digest_json(&settings)
    }
}

/// What part of a view was dropped when it was brought up to a changed content type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dropped {
    /// A condition that does not suit the new column's kind.
    Filter,
    /// A sort key on a column that cannot be sorted.
    Sort,
}

/// A condition or sort key that a view lost because the column that replaced its column no longer
/// takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DroppedFilter {
    /// The replacing column the condition or sort key was moved to.
    pub column: Uuid,
    /// Which part was dropped.
    pub kind: Dropped,
}

/// The column in `resolved` that a stored column identifier stands for: itself when the type has
/// it, else what replaced it, and what replaced that. A column the type does not have and nothing
/// replaced stays as it is.
fn follow_replacements(resolved: &ResolvedType, column: Uuid) -> Uuid {
    let mut current = column;
    // Each step goes to the latest replacement of the column, and a chain is no longer than the
    // list of replacements; the bound only guards a record that loops.
    for _ in 0..=resolved.replaced.len() {
        if resolved.field(current).is_some() {
            return current;
        }
        match resolved
            .replaced
            .iter()
            .rev()
            .find(|replacement| replacement.old == current)
        {
            Some(replacement) => current = replacement.new,
            None => return current,
        }
    }
    current
}

/// Brings a stored view up to a content type whose columns were replaced since it was saved.
///
/// Each column id the view holds (shown columns, filters, sort keys, the kanban column and the
/// chip label and colour) is mapped to the column that replaced it, when the type no longer has
/// the old one. A filter or sort key that was moved and does not suit the new column's kind (a
/// "contains" on a column that became a number) is dropped and reported. Anything the type has
/// lost without a replacement is left for [`fit_view`](crate::fit_view).
///
/// The stored view is not changed; the caller writes this one back only when the view is next
/// saved.
///
/// A filter or sort key on a field of a repeating group is dropped and reported too (a group that
/// was single when the view was made may have become repeating: its fields are then in a table of
/// their own, which a view does not filter or sort on).
#[must_use]
pub fn upgrade_view(
    view: &ViewRecord,
    resolved: &ResolvedType,
) -> (ViewRecord, Vec<DroppedFilter>) {
    let mut dropped = Vec::new();
    let mut upgraded = if resolved.replaced.is_empty() {
        view.clone()
    } else {
        follow_replaced(view, resolved, &mut dropped)
    };
    let in_repeating = |column: Uuid| {
        resolved
            .field(column)
            .is_some_and(|(_, group)| group.repeating)
    };
    upgraded.filters.retain(|filter| {
        let keep = !in_repeating(filter.column);
        if !keep {
            dropped.push(DroppedFilter {
                column: filter.column,
                kind: Dropped::Filter,
            });
        }
        keep
    });
    upgraded.sort.retain(|key| {
        let keep = !in_repeating(key.column);
        if !keep {
            dropped.push(DroppedFilter {
                column: key.column,
                kind: Dropped::Sort,
            });
        }
        keep
    });
    (upgraded, dropped)
}

/// [`upgrade_view`]'s part for columns the type has replaced.
fn follow_replaced(
    view: &ViewRecord,
    resolved: &ResolvedType,
    dropped: &mut Vec<DroppedFilter>,
) -> ViewRecord {
    let mut upgraded = view.clone();
    let mut shown = HashSet::new();
    upgraded.columns = view
        .columns
        .iter()
        .filter_map(|column| {
            let id = follow_replacements(resolved, column.column);
            shown.insert(id).then_some(ViewColumn {
                column: id,
                width: column.width,
            })
        })
        .collect();
    upgraded.filters = Vec::with_capacity(view.filters.len());
    for filter in &view.filters {
        let column = follow_replacements(resolved, filter.column);
        let moved = Filter {
            column,
            condition: filter.condition.clone(),
        };
        if column != filter.column && !crate::fit::filter_fits(resolved, &moved) {
            dropped.push(DroppedFilter {
                column,
                kind: Dropped::Filter,
            });
        } else if upgraded.filters.iter().all(|kept| kept.column != column) {
            upgraded.filters.push(moved);
        }
    }
    upgraded.sort = Vec::with_capacity(view.sort.len());
    for key in &view.sort {
        let column = follow_replacements(resolved, key.column);
        if column != key.column && !crate::fit::sortable(resolved, column) {
            dropped.push(DroppedFilter {
                column,
                kind: Dropped::Sort,
            });
        } else if upgraded.sort.iter().all(|kept| kept.column != column) {
            upgraded.sort.push(SortKey {
                column,
                descending: key.descending,
            });
        }
    }
    if let Some(kanban) = &mut upgraded.kanban {
        kanban.column = follow_replacements(resolved, kanban.column);
    }
    if let Some(chips) = &mut upgraded.chips {
        chips.label = follow_replacements(resolved, chips.label);
        chips.colour = chips
            .colour
            .map(|colour| follow_replacements(resolved, colour));
    }
    upgraded
}
fn all_different<T: Eq + std::hash::Hash>(mut values: impl Iterator<Item = T>) -> bool {
    let mut seen = HashSet::new();
    values.all(|value| seen.insert(value))
}

/// Whether `text` is within the limit and the database can take it, which no text with U+0000 is.
pub(crate) fn text_fits(text: &str) -> bool {
    text.chars().count() <= MAX_TEXT_CHARS && !text.contains('\0')
}

/// Whether the texts and numbers in a condition are within the limits. Date ends have their own
/// rule, and the other conditions hold none.
pub(crate) fn texts_fit(condition: &Condition) -> bool {
    match condition {
        Condition::Contains { text } => text_fits(text),
        Condition::Range { min, max } => [min, max].into_iter().flatten().all(decimal_fits),
        Condition::AnyOf { values } => values.iter().all(|value| text_fits(value)),
        _ => true,
    }
}

/// Whether an end of a number range is within the limits.
fn decimal_fits(end: &Decimal) -> bool {
    text_fits(end.as_str())
        && DecimalParts::parse(end.as_str())
            .is_some_and(|parts| parts.fraction_places() <= MAX_FRACTION_DIGITS)
}

/// Whether `text` has the shape of a fingerprint: 32 lowercase hexadecimal digits.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The first 16 bytes of the SHA-256 of `value`'s compact JSON, as 32 lowercase hexadecimal
/// digits. Only for types that always serialize, such as a [`ViewRecord`] or a list of
/// identifiers.
pub(crate) fn digest_json(value: &impl Serialize) -> String {
    // Writing JSON to a string fails only for a map whose keys are not text, or when a type's own
    // `Serialize` refuses. The types hashed here hold no map and derive theirs from text, numbers,
    // booleans and identifiers, so the empty text, whose digest would look valid, never stands in.
    let text = serde_json::to_string(value).unwrap_or_default();
    Sha256::digest(text.as_bytes())
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;
    use uuid::Uuid;

    use crate::{
        Condition, Decimal, Direction, Filter, Kanban, RelativePeriod, SortKey, Unit, ViewColumn,
        ViewMode, ViewRecord,
    };

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    fn view() -> ViewRecord {
        ViewRecord {
            id: id(1),
            name: "Open orders".into(),
            parent: Some(id(2)),
            columns: vec![ViewColumn {
                column: id(3),
                width: Some(180),
            }],
            filters: vec![Filter {
                column: id(4),
                condition: Condition::Contains {
                    text: "urgent".into(),
                },
            }],
            sort: vec![SortKey {
                column: id(5),
                descending: true,
            }],
            page_size: 50,
            mode: ViewMode::Kanban,
            kanban: Some(Kanban {
                column: id(6),
                order: vec!["New".into(), "Done".into()],
            }),
            pinned: vec![id(7)],
            auto: false,
            base: None,
            chips: None,
        }
    }

    #[test]
    fn view_round_trips() {
        let expected = view();
        let encoded = serde_json::to_vec(&expected).unwrap();
        let decoded: ViewRecord = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded, expected);
    }

    #[test]
    fn condition_json_shapes() {
        let cases = [
            (
                Condition::Contains {
                    text: "urgent".into(),
                },
                json!({"op": "contains", "text": "urgent"}),
            ),
            (
                Condition::Range {
                    min: Some(Decimal::from_str("0").unwrap()),
                    max: Some(Decimal::from_str("0").unwrap()),
                },
                json!({"op": "range", "min": "0", "max": "0"}),
            ),
            (
                Condition::Between {
                    from: Some("2026-12-01".into()),
                    to: None,
                },
                json!({"op": "between", "from": "2026-12-01", "to": null}),
            ),
            (
                Condition::Relative {
                    period: RelativePeriod::LastMonth,
                },
                json!({"op": "relative", "period": "last_month"}),
            ),
            (
                Condition::RelativeCount {
                    direction: Direction::Last,
                    count: 3,
                    unit: Unit::Month,
                },
                json!({"op": "relative_count", "direction": "last", "count": 3, "unit": "month"}),
            ),
            (
                Condition::Is { value: true },
                json!({"op": "is", "value": true}),
            ),
            (
                Condition::AnyOf {
                    values: vec!["New".into(), "Done".into()],
                },
                json!({"op": "any_of", "values": ["New", "Done"]}),
            ),
            (
                Condition::AnyOfIds {
                    ids: vec![id(8), id(9)],
                },
                json!({"op": "any_of_ids", "ids": [id(8), id(9)]}),
            ),
        ];

        for (condition, expected) in cases {
            assert_eq!(serde_json::to_value(condition).unwrap(), expected);
        }
    }

    #[test]
    fn check_shape_refuses_over_limits() {
        let base = view();
        assert!(view().check_shape().is_ok());

        let mut five_sorts = base.clone();
        five_sorts.sort = (0..5)
            .map(|number| SortKey {
                column: id(100 + number),
                descending: false,
            })
            .collect();
        assert!(five_sorts.check_shape().is_ok());

        let mut six_sorts = base.clone();
        six_sorts.sort = (0..6)
            .map(|number| SortKey {
                column: id(100 + number),
                descending: false,
            })
            .collect();
        assert!(six_sorts.check_shape().is_err());

        let mut duplicate_filter = base.clone();
        duplicate_filter.filters.push(Filter {
            column: duplicate_filter.filters[0].column,
            condition: Condition::Is { value: true },
        });
        assert!(duplicate_filter.check_shape().is_err());

        let mut too_many_ticked = base.clone();
        too_many_ticked.filters = vec![Filter {
            column: id(10),
            condition: Condition::AnyOf {
                values: (0..201).map(|number| number.to_string()).collect(),
            },
        }];
        assert!(too_many_ticked.check_shape().is_err());

        let mut max_ticked = base.clone();
        max_ticked.filters = vec![Filter {
            column: id(10),
            condition: Condition::AnyOf {
                values: (0..200).map(|number| number.to_string()).collect(),
            },
        }];
        assert!(max_ticked.check_shape().is_ok());

        let mut max_ticked_ids = base.clone();
        max_ticked_ids.filters = vec![Filter {
            column: id(10),
            condition: Condition::AnyOfIds {
                ids: (0..200).map(|number| id(1_000 + number)).collect(),
            },
        }];
        assert!(max_ticked_ids.check_shape().is_ok());

        let mut too_many_ticked_ids = base.clone();
        too_many_ticked_ids.filters = vec![Filter {
            column: id(10),
            condition: Condition::AnyOfIds {
                ids: (0..201).map(|number| id(1_000 + number)).collect(),
            },
        }];
        assert!(too_many_ticked_ids.check_shape().is_err());

        let mut max_pins = base.clone();
        max_pins.pinned = (0..50).map(|number| id(200 + number)).collect();
        assert!(max_pins.check_shape().is_ok());

        let mut too_many_pins = base.clone();
        too_many_pins.pinned = (0..51).map(|number| id(200 + number)).collect();
        assert!(too_many_pins.check_shape().is_err());

        let mut max_page_size = base.clone();
        max_page_size.page_size = 200;
        assert!(max_page_size.check_shape().is_ok());

        let mut bad_page_size = base.clone();
        bad_page_size.page_size = 30;
        assert!(bad_page_size.check_shape().is_err());

        let mut minimum_width = base.clone();
        minimum_width.columns[0].width = Some(60);
        assert!(minimum_width.check_shape().is_ok());

        let mut too_narrow = base.clone();
        too_narrow.columns[0].width = Some(59);
        assert!(too_narrow.check_shape().is_err());

        let mut maximum_width = base.clone();
        maximum_width.columns[0].width = Some(800);
        assert!(maximum_width.check_shape().is_ok());

        let counted = |count: u16| {
            let mut view = base.clone();
            view.filters = vec![Filter {
                column: id(10),
                condition: Condition::RelativeCount {
                    direction: Direction::Next,
                    count,
                    unit: Unit::Week,
                },
            }];
            view
        };
        assert!(counted(1).check_shape().is_ok());
        assert!(counted(999).check_shape().is_ok());
        assert!(counted(0).check_shape().is_err());
        assert!(counted(1000).check_shape().is_err());

        let mut repeated_column = base.clone();
        repeated_column.columns.push(ViewColumn {
            column: repeated_column.columns[0].column,
            width: None,
        });
        assert!(repeated_column.check_shape().is_err());

        let containing = |length: usize| {
            let mut view = base.clone();
            view.filters = vec![Filter {
                column: id(10),
                condition: Condition::Contains {
                    text: "é".repeat(length),
                },
            }];
            view
        };
        assert!(containing(1000).check_shape().is_ok());
        assert!(containing(1001).check_shape().is_err());

        let lanes = |order: Vec<String>| {
            let mut view = base.clone();
            view.kanban = Some(Kanban {
                column: id(6),
                order,
            });
            view
        };
        let numbered = |count: u32| (0..count).map(|number| number.to_string()).collect();
        assert!(lanes(numbered(200)).check_shape().is_ok());
        assert!(lanes(numbered(201)).check_shape().is_err());
        assert!(
            lanes(vec!["New".into(), "New".into()])
                .check_shape()
                .is_err()
        );

        let mut too_wide = base;
        too_wide.columns[0].width = Some(900);
        assert!(too_wide.check_shape().is_err());
    }
}
