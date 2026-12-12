//! What a saved view keeps of a resolved content type, and which conditions fit which columns.

use jiff::{Timestamp, civil::Date, tz::TimeZone};
use uuid::Uuid;

use crate::fields::{ColumnKind, ResolvedType};
use crate::views::{Condition, Filter, ViewColumn, ViewMode, ViewRecord};

/// Whether a condition's shape suits a column's kind.
#[must_use]
pub fn condition_fits(kind: &ColumnKind, condition: &Condition) -> bool {
    matches!(
        (kind, condition),
        (ColumnKind::Text { .. }, Condition::Contains { .. })
            | (
                ColumnKind::Number { .. } | ColumnKind::Currency { .. },
                Condition::Range { .. }
            )
            | (
                ColumnKind::Date { .. },
                Condition::Between { .. } | Condition::Relative { .. }
            )
            | (ColumnKind::YesNo { .. }, Condition::Is { .. })
            | (ColumnKind::Choice { .. }, Condition::AnyOf { .. })
            | (
                ColumnKind::Person { .. } | ColumnKind::Lookup { .. },
                Condition::AnyOfIds { .. }
            )
    )
}

/// Whether a column can be sorted: a field of the item itself, and not a multi-value one.
#[must_use]
pub fn sortable(resolved: &ResolvedType, column: Uuid) -> bool {
    resolved.field(column).is_some_and(|(field, group)| {
        group.id == resolved.root.id
            && !matches!(
                field.column.kind,
                ColumnKind::Choice { multiple: true, .. }
                    | ColumnKind::Person { multiple: true, .. }
            )
    })
}

/// Whether `text` can bound a date-range filter: a calendar date or an RFC 3339 instant, usable
/// as either end on a date or a date-and-time column.
#[must_use]
pub fn bound_parses(text: &str) -> bool {
    [BoundColumn::Date, BoundColumn::DateTime]
        .into_iter()
        .all(|column| {
            [false, true]
                .into_iter()
                .all(|upper| bound_fits(text, upper, column).is_some())
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BoundValue {
    Date(Date),
    Timestamp(Timestamp),
}

fn parse_bound(value: &str) -> Option<BoundValue> {
    if let Ok(date) = value.parse::<Date>()
        && date.to_string() == value
    {
        return Some(BoundValue::Date(date));
    }
    value.parse::<Timestamp>().map(BoundValue::Timestamp).ok()
}

#[derive(Clone, Copy)]
enum BoundColumn {
    Date,
    DateTime,
}

/// Whether `value` can be bound at one end of a range on `column`, judged in UTC.
fn bound_fits(value: &str, upper: bool, column: BoundColumn) -> Option<()> {
    match (column, parse_bound(value)?) {
        (BoundColumn::Date, _) | (BoundColumn::DateTime, BoundValue::Timestamp(_)) => Some(()),
        (BoundColumn::DateTime, BoundValue::Date(date)) => {
            let date = if upper { date.tomorrow().ok()? } else { date };
            date.to_zoned(TimeZone::UTC).ok().map(|_| ())
        }
    }
}

/// Whether a filter's condition fits its column, and its date bounds parse.
fn filter_fits(resolved: &ResolvedType, filter: &Filter) -> bool {
    let bounds_parse = match &filter.condition {
        Condition::Between { from, to } => [from, to]
            .into_iter()
            .flatten()
            .all(|bound| bound_parses(bound)),
        _ => true,
    };
    bounds_parse
        && resolved
            .field(filter.column)
            .is_some_and(|(field, _)| condition_fits(&field.column.kind, &filter.condition))
}

/// Whether a kanban view's column is still a single-choice field of the item itself.
fn kanban_fits(resolved: &ResolvedType, view: &ViewRecord) -> bool {
    view.kanban.as_ref().is_none_or(|kanban| {
        resolved.field(kanban.column).is_some_and(|(field, group)| {
            group.id == resolved.root.id
                && matches!(
                    field.column.kind,
                    ColumnKind::Choice {
                        multiple: false,
                        ..
                    }
                )
        })
    })
}

/// Drops saved settings that no longer apply to a resolved content type.
///
/// Returns the fitted view and how many filters and sort keys were dropped.
#[must_use]
pub fn fit_view(view: &ViewRecord, resolved: &ResolvedType) -> (ViewRecord, usize) {
    let mut fitted = view.clone();
    fitted
        .columns
        .retain(|column| resolved.field(column.column).is_some());
    let filters_before = fitted.filters.len();
    fitted
        .filters
        .retain(|filter| filter_fits(resolved, filter));
    let sort_before = fitted.sort.len();
    fitted.sort.retain(|key| sortable(resolved, key.column));
    if !kanban_fits(resolved, &fitted) {
        fitted.kanban = None;
        fitted.mode = ViewMode::Table;
    }
    let dropped = filters_before - fitted.filters.len() + sort_before - fitted.sort.len();
    (fitted, dropped)
}

/// Checks a view against a resolved content type without changing it.
///
/// # Errors
/// Returns `Err(None)` when the view's own shape is over a limit, and `Err(Some(column))` naming
/// the first column that the content type does not allow the view to use.
pub fn check_view(view: &ViewRecord, resolved: &ResolvedType) -> Result<(), Option<Uuid>> {
    view.check_shape().map_err(|_| None)?;
    for column in &view.columns {
        if resolved.field(column.column).is_none() {
            return Err(Some(column.column));
        }
    }
    for filter in &view.filters {
        if !filter_fits(resolved, filter) {
            return Err(Some(filter.column));
        }
    }
    for key in &view.sort {
        if !sortable(resolved, key.column) {
            return Err(Some(key.column));
        }
    }
    if !kanban_fits(resolved, view) {
        return Err(view.kanban.as_ref().map(|kanban| kanban.column));
    }
    Ok(())
}

/// The view shown before anyone saves one: every visible field of the item, in type order, 50
/// rows a page.
#[must_use]
pub fn default_view(resolved: &ResolvedType) -> ViewRecord {
    ViewRecord {
        id: Uuid::nil(),
        name: "All items".into(),
        parent: None,
        columns: resolved
            .root
            .fields
            .iter()
            .filter(|field| !field.uses.hidden)
            .map(|field| ViewColumn {
                column: field.column.id,
                width: None,
            })
            .collect(),
        filters: Vec::new(),
        sort: Vec::new(),
        page_size: 50,
        mode: ViewMode::Table,
        kanban: None,
        pinned: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::condition_fits;
    use crate::{ColumnKind, Condition};

    #[test]
    fn condition_must_fit_the_column_kind() {
        let text = ColumnKind::Text {
            multiline: false,
            max_length: 255,
        };
        let choice = ColumnKind::Choice {
            choices: Vec::new(),
            multiple: false,
        };
        let contains = Condition::Contains { text: "x".into() };
        let any_of = Condition::AnyOf {
            values: vec!["x".into()],
        };

        assert!(condition_fits(&text, &contains));
        assert!(!condition_fits(&text, &any_of));
        assert!(condition_fits(&choice, &any_of));
        assert!(!condition_fits(&choice, &contains));
    }
}
