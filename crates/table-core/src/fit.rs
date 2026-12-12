//! What a saved view keeps of a resolved content type, and which conditions fit which columns.

use jiff::{Timestamp, civil::Date, tz::TimeZone};
use uuid::Uuid;

use crate::fields::{ColumnKind, ResolvedType};
use crate::views::{Condition, Filter, MAX_RELATIVE_COUNT, ViewColumn, ViewMode, ViewRecord};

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
                Condition::Between { .. }
                    | Condition::Relative { .. }
                    | Condition::RelativeCount { .. }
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
///
/// A date is usable when it and the day after it both have a UTC midnight, the same two checks
/// the date-and-time column makes on each end of a range.
#[must_use]
pub fn bound_parses(text: &str) -> bool {
    match parse_bound(text) {
        Some(BoundValue::Timestamp(_)) => true,
        Some(BoundValue::Date(date)) => {
            date.to_zoned(TimeZone::UTC).is_ok()
                && date
                    .tomorrow()
                    .is_ok_and(|next| next.to_zoned(TimeZone::UTC).is_ok())
        }
        None => false,
    }
}

/// A date-range bound that parses: a calendar date written as it prints, or an RFC 3339 instant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoundValue {
    /// A calendar date, such as `2026-12-05`.
    Date(Date),
    /// An instant with its offset, such as `2026-12-05T10:30:00Z`.
    Timestamp(Timestamp),
}

/// Reads a date-range bound. A date must be written exactly as it prints, and an instant must be
/// RFC 3339 (jiff's bracketed zone annotations are accepted too).
#[must_use]
pub fn parse_bound(value: &str) -> Option<BoundValue> {
    if let Ok(date) = value.parse::<Date>()
        && date.to_string() == value
    {
        return Some(BoundValue::Date(date));
    }
    value.parse::<Timestamp>().map(BoundValue::Timestamp).ok()
}
/// Whether a filter's condition fits its column, its date bounds parse, and its count is from 1
/// to 999.
fn filter_fits(resolved: &ResolvedType, filter: &Filter) -> bool {
    let bounds_parse = match &filter.condition {
        Condition::Between { from, to } => [from, to]
            .into_iter()
            .flatten()
            .all(|bound| bound_parses(bound)),
        _ => true,
    };
    let count_in_range = match &filter.condition {
        Condition::RelativeCount { count, .. } => (1..=MAX_RELATIVE_COUNT).contains(count),
        _ => true,
    };
    bounds_parse
        && count_in_range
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
    use super::{bound_parses, condition_fits};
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

    #[test]
    fn bound_parses_accepts_only_dates_and_rfc3339() {
        assert!(bound_parses("2026-12-05"));
        assert!(bound_parses("2026-12-05T10:30:00Z"));
        assert!(bound_parses("2026-12-05T23:30:00+13:00"));
        // jiff accepts a bracketed annotation, which PostgreSQL would refuse if bound as given.
        assert!(bound_parses("2026-12-01T00:00:00Z[UTC]"));
        assert!(!bound_parses("tomorrow"));
        assert!(!bound_parses("2026-12-05T10:30:00"));
        assert!(!bound_parses(""));
        assert!(!bound_parses("2026-02-30"));
        // The last date has no next day, so it cannot end a date-and-time range.
        assert!(!bound_parses("9999-12-31"));
    }
}
