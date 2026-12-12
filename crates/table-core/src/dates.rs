//! Calendar periods for relative date filters, counted from a day the caller has already found in
//! the viewer's time zone. Weeks start on Monday. Results that would fall outside the calendar
//! jiff can hold are clamped to its first or last day.

use jiff::{Span, civil::Date};

use crate::views::{Direction, RelativePeriod, Unit};

/// The first day and the day after the last of a named period, counted from `today`.
#[must_use]
pub fn period_bounds(period: RelativePeriod, today: Date) -> (Date, Date) {
    let tomorrow = today.tomorrow().unwrap_or(Date::MAX);
    let yesterday = today.yesterday().unwrap_or(Date::MIN);
    let this_week = monday_of(today).unwrap_or(Date::MIN);
    let next_week = shift(this_week, Span::new().try_days(7)).unwrap_or(Date::MAX);
    let last_week = shift(this_week, Span::new().try_days(-7)).unwrap_or(Date::MIN);
    let this_month = today.first_of_month();
    let next_month = shift(this_month, Span::new().try_months(1)).unwrap_or(Date::MAX);
    let last_month = shift(this_month, Span::new().try_months(-1)).unwrap_or(Date::MIN);
    let this_year = today.first_of_year();
    let next_year = shift(this_year, Span::new().try_years(1)).unwrap_or(Date::MAX);
    let last_year = shift(this_year, Span::new().try_years(-1)).unwrap_or(Date::MIN);

    match period {
        RelativePeriod::Today => (today, tomorrow),
        RelativePeriod::Yesterday => (yesterday, today),
        RelativePeriod::ThisWeek => (this_week, next_week),
        RelativePeriod::LastWeek => (last_week, this_week),
        RelativePeriod::ThisMonth => (this_month, next_month),
        RelativePeriod::LastMonth => (last_month, this_month),
        RelativePeriod::ThisYear => (this_year, next_year),
        RelativePeriod::LastYear => (last_year, this_year),
    }
}

/// The first day and the day after the last of a counted period.
///
/// `Last` starts at the start of the unit `count` back and ends with `today`. `Next` starts with
/// `today` and ends with the whole unit that `count` units ahead falls in: the Sunday of the week,
/// the last day of the month, or the last day of the year. A count too large for jiff's spans
/// clamps the bound to the calendar's first or last day.
#[must_use]
pub fn count_bounds(direction: Direction, count: u16, unit: Unit, today: Date) -> (Date, Date) {
    let count = i64::from(count);
    match direction {
        Direction::Last => {
            let start = match unit {
                Unit::Week => monday_of(today)
                    .and_then(|monday| shift(monday, Span::new().try_days(-7 * count))),
                Unit::Month => shift(today.first_of_month(), Span::new().try_months(-count)),
                Unit::Year => shift(today.first_of_year(), Span::new().try_years(-count)),
            };
            (
                start.unwrap_or(Date::MIN),
                today.tomorrow().unwrap_or(Date::MAX),
            )
        }
        Direction::Next => {
            let end = match unit {
                Unit::Week => shift(today, Span::new().try_days(7 * count))
                    .and_then(monday_of)
                    .and_then(|monday| shift(monday, Span::new().try_days(7))),
                Unit::Month => shift(today, Span::new().try_months(count))
                    .map(Date::first_of_month)
                    .and_then(|first| shift(first, Span::new().try_months(1))),
                Unit::Year => shift(today, Span::new().try_years(count))
                    .map(Date::first_of_year)
                    .and_then(|first| shift(first, Span::new().try_years(1))),
            };
            (today, end.unwrap_or(Date::MAX))
        }
    }
}

fn shift(date: Date, span: Result<Span, jiff::Error>) -> Option<Date> {
    date.checked_add(span.ok()?).ok()
}

fn monday_of(date: Date) -> Option<Date> {
    shift(
        date,
        Span::new().try_days(-i64::from(date.weekday().to_monday_zero_offset())),
    )
}
