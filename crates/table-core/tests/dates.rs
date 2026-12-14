#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use jiff::civil::{Date, date};
use table_core::{Direction, RelativePeriod, Unit, count_bounds, period_bounds};

#[test]
fn period_edges() {
    assert_eq!(
        period_bounds(RelativePeriod::LastMonth, date(2027, 1, 15)),
        (date(2026, 12, 1), date(2027, 1, 1))
    );
    assert_eq!(
        period_bounds(RelativePeriod::ThisWeek, date(2026, 12, 6)),
        (date(2026, 11, 30), date(2026, 12, 7))
    );
    assert_eq!(
        period_bounds(RelativePeriod::Today, date(2026, 10, 4)),
        (date(2026, 10, 4), date(2026, 10, 5))
    );
    assert_eq!(
        period_bounds(RelativePeriod::ThisYear, date(2028, 2, 29)),
        (date(2028, 1, 1), date(2029, 1, 1))
    );
}

#[test]
fn period_bounds_clamp_at_the_ends_of_the_calendar() {
    assert_eq!(
        period_bounds(RelativePeriod::Yesterday, Date::MIN),
        (Date::MIN, Date::MIN)
    );
    assert_eq!(
        period_bounds(RelativePeriod::Today, Date::MAX),
        (Date::MAX, Date::MAX)
    );
}

#[test]
fn counted_last_bounds() {
    let today = date(2026, 12, 11);
    assert_eq!(
        count_bounds(Direction::Last, 1, Unit::Month, today),
        (date(2026, 11, 1), date(2026, 12, 12))
    );
    assert_eq!(
        count_bounds(Direction::Last, 3, Unit::Month, today),
        (date(2026, 9, 1), date(2026, 12, 12))
    );
    assert_eq!(
        count_bounds(Direction::Last, 2, Unit::Week, today),
        (date(2026, 11, 23), date(2026, 12, 12))
    );
    assert_eq!(
        count_bounds(Direction::Last, 1, Unit::Month, date(2028, 3, 31)),
        (date(2028, 2, 1), date(2028, 4, 1))
    );
    assert_eq!(
        count_bounds(Direction::Last, 1, Unit::Week, date(2027, 1, 4)),
        (date(2026, 12, 28), date(2027, 1, 5))
    );
    // 999 years back from year 5 is year -994, which jiff holds.
    assert_eq!(
        count_bounds(Direction::Last, 999, Unit::Year, date(5, 1, 1)).0,
        date(-994, 1, 1)
    );
}

#[test]
fn counted_next_bounds_end_on_the_whole_unit() {
    assert_eq!(
        count_bounds(Direction::Next, 1, Unit::Month, date(2027, 1, 31)),
        (date(2027, 1, 31), date(2027, 3, 1))
    );
    assert_eq!(
        count_bounds(Direction::Next, 1, Unit::Year, date(2028, 2, 29)),
        (date(2028, 2, 29), date(2030, 1, 1))
    );
}

#[test]
fn counted_bounds_survive_the_largest_count() {
    let today = date(2026, 12, 11);
    let after = date(2026, 12, 12);

    let (start, end) = count_bounds(Direction::Last, u16::MAX, Unit::Week, today);
    assert_eq!(start, date(770, 12, 7));
    assert_eq!(end, after);
    let (start, end) = count_bounds(Direction::Last, u16::MAX, Unit::Month, today);
    assert_eq!(start, date(-3435, 9, 1));
    assert_eq!(end, after);
    assert_eq!(
        count_bounds(Direction::Last, u16::MAX, Unit::Year, today),
        (Date::MIN, after)
    );

    let (start, end) = count_bounds(Direction::Next, u16::MAX, Unit::Week, today);
    assert_eq!(start, today);
    assert_eq!(end, date(3282, 12, 14));
    let (start, end) = count_bounds(Direction::Next, u16::MAX, Unit::Month, today);
    assert_eq!(start, today);
    assert_eq!(end, date(7488, 4, 1));
    assert_eq!(
        count_bounds(Direction::Next, u16::MAX, Unit::Year, today),
        (today, Date::MAX)
    );
}

#[test]
fn counted_next_bounds() {
    let today = date(2026, 12, 11);
    assert_eq!(
        count_bounds(Direction::Next, 2, Unit::Week, today),
        (date(2026, 12, 11), date(2026, 12, 28))
    );
    assert_eq!(
        count_bounds(Direction::Next, 1, Unit::Year, today),
        (date(2026, 12, 11), date(2028, 1, 1))
    );
}

#[test]
fn counted_bounds_clamp_instead_of_failing() {
    assert_eq!(
        count_bounds(Direction::Next, 999, Unit::Week, Date::MAX),
        (Date::MAX, Date::MAX)
    );
    assert_eq!(
        count_bounds(Direction::Last, 999, Unit::Week, Date::MIN).0,
        Date::MIN
    );
}
