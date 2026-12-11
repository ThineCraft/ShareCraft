//! Filtered, sorted list views executed against generated list tables.

use std::collections::{HashMap, HashSet};

use jiff::{Span, Timestamp, civil::Date, tz::TimeZone};
use revisions::{ColumnKind, Condition, Filter, RelativePeriod, SortKey};
use serde_json::Value;
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::list_tables::{page_item, safe_column, safe_table};
use crate::{ColumnMap, Db, DbError, ListMap, group_table, item_table};

/// The variable parts of one list-view query.
pub struct ItemQuery<'a> {
    /// Typed column filters.
    pub filters: &'a [Filter],
    /// Item-level sort keys in priority order.
    pub sort: &'a [SortKey],
    /// Items shown separately above the page.
    pub pinned: &'a [Uuid],
    /// Number of matching, unpinned rows to skip.
    pub offset: i64,
    /// Maximum number of matching, unpinned rows to return.
    pub limit: i64,
    /// The viewer's time zone for relative dates.
    pub zone: &'a TimeZone,
    /// The instant from which relative dates are measured.
    pub now: Timestamp,
}

/// One filtered page, its total, and the view's live pinned rows.
pub struct QueryResult {
    /// Filtered, sorted, unpinned rows in [`Db::item_page`] shape.
    pub items: Vec<Value>,
    /// Number of filtered, unpinned rows before paging.
    pub total: u64,
    /// Live pinned rows in the requested pin order.
    pub pinned: Vec<Value>,
}

/// Why a list view could not be queried.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// The column is a repeating-group or multi-value column.
    #[error("column {0} cannot be sorted")]
    NotSortable(Uuid),
    /// The condition cannot be applied to this column's stored type.
    #[error("the filter does not fit column {0}")]
    DoesNotFit(Uuid),
    /// The column has no current physical mapping.
    #[error("unknown column {0}")]
    UnknownColumn(Uuid),
    /// PostgreSQL or stored mapping data failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Returns the half-open calendar-date bounds for a relative period in `zone`.
#[must_use]
pub fn relative_bounds(period: RelativePeriod, zone: &TimeZone, now: Timestamp) -> (Date, Date) {
    let today = now.to_zoned(zone.clone()).date();
    let tomorrow = today.tomorrow().unwrap_or(Date::MAX);
    let yesterday = today.yesterday().unwrap_or(Date::MIN);
    let this_week = today
        .checked_add(Span::new().days(-i64::from(today.weekday().to_monday_zero_offset())))
        .unwrap_or(Date::MIN);
    let next_week = this_week
        .checked_add(Span::new().days(7))
        .unwrap_or(Date::MAX);
    let last_week = this_week
        .checked_add(Span::new().days(-7))
        .unwrap_or(Date::MIN);
    let this_month = today.first_of_month();
    let next_month = this_month
        .checked_add(Span::new().months(1))
        .unwrap_or(Date::MAX);
    let last_month = this_month
        .checked_add(Span::new().months(-1))
        .unwrap_or(Date::MIN);
    let this_year = today.first_of_year();
    let next_year = this_year
        .checked_add(Span::new().years(1))
        .unwrap_or(Date::MAX);
    let last_year = this_year
        .checked_add(Span::new().years(-1))
        .unwrap_or(Date::MIN);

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

/// Looks up a checked query time zone without requiring callers to depend on `jiff` directly.
#[must_use]
pub fn query_time_zone(name: &str) -> Option<TimeZone> {
    TimeZone::get(name).ok()
}

/// The current instant used for relative list-view filters.
#[must_use]
pub fn query_now() -> Timestamp {
    Timestamp::now()
}

fn escape_like(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn condition_fits(kind: &ColumnKind, condition: &Condition) -> bool {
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

fn generated_column(mapping: &ColumnMap, shown: bool) -> Result<String, QueryError> {
    let suffix = if shown { "_shown" } else { "" };
    let column = format!("c_{}{suffix}", mapping.column_no);
    if !safe_column(&column) {
        return Err(DbError::new("unsafe generated list column identifier").into());
    }
    Ok(column)
}

fn push_column(query: &mut QueryBuilder<Postgres>, alias: &str, column: &str) {
    query.push(alias).push('.').push(column);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BetweenValue {
    Date(Date),
    Timestamp(Timestamp),
}

fn parse_between_value(value: &str) -> Option<BetweenValue> {
    if let Ok(date) = value.parse::<Date>()
        && date.to_string() == value
    {
        return Some(BetweenValue::Date(date));
    }
    value.parse::<Timestamp>().map(BetweenValue::Timestamp).ok()
}

#[derive(Clone, Copy)]
enum BetweenColumn {
    Date,
    DateTime,
}

fn normalize_between_bound(
    value: &str,
    upper: bool,
    column: BetweenColumn,
    zone: &TimeZone,
) -> Option<(&'static str, String)> {
    match (column, parse_between_value(value)?) {
        (BetweenColumn::Date, BetweenValue::Date(date)) => {
            Some((if upper { " <= " } else { " >= " }, date.to_string()))
        }
        (BetweenColumn::Date, BetweenValue::Timestamp(timestamp)) => Some((
            if upper { " <= " } else { " >= " },
            timestamp.to_zoned(zone.clone()).date().to_string(),
        )),
        (BetweenColumn::DateTime, BetweenValue::Date(date)) => {
            let date = if upper { date.tomorrow().ok()? } else { date };
            let timestamp = date.to_zoned(zone.clone()).ok()?.timestamp().to_string();
            Some((if upper { " < " } else { " >= " }, timestamp))
        }
        (BetweenColumn::DateTime, BetweenValue::Timestamp(timestamp)) => {
            // Bound as plain RFC 3339: PostgreSQL refuses jiff's bracketed zone annotations.
            Some((if upper { " <= " } else { " >= " }, timestamp.to_string()))
        }
    }
}

/// Whether `value` can bound a date-range filter: a calendar date or an RFC 3339 instant, usable
/// as either end on a date or a date-and-time column.
#[must_use]
pub fn check_between(value: &str) -> bool {
    [BetweenColumn::Date, BetweenColumn::DateTime]
        .into_iter()
        .all(|column| {
            [false, true].into_iter().all(|upper| {
                normalize_between_bound(value, upper, column, &TimeZone::UTC).is_some()
            })
        })
}

fn push_condition(
    query: &mut QueryBuilder<Postgres>,
    alias: &str,
    mapping: &ColumnMap,
    filter: &Filter,
    item_query: &ItemQuery<'_>,
) -> Result<(), QueryError> {
    let column = generated_column(mapping, false)?;
    match (&*mapping.pg_type, &filter.condition) {
        ("text", Condition::Contains { text }) => {
            push_column(query, alias, &column);
            query
                .push(" ilike '%' || ")
                .push_bind(escape_like(text))
                .push(" || '%' escape '\\'");
        }
        (kind, Condition::Range { min, max }) if kind.starts_with("numeric") => {
            if min.is_none() && max.is_none() {
                query.push("true");
            } else {
                if let Some(minimum) = min {
                    push_column(query, alias, &column);
                    query
                        .push(" >= ")
                        .push_bind(minimum.as_str().to_owned())
                        .push("::numeric");
                }
                if min.is_some() && max.is_some() {
                    query.push(" and ");
                }
                if let Some(maximum) = max {
                    push_column(query, alias, &column);
                    query
                        .push(" <= ")
                        .push_bind(maximum.as_str().to_owned())
                        .push("::numeric");
                }
            }
        }
        ("date", Condition::Between { .. }) => {
            push_between(
                query,
                alias,
                &column,
                filter,
                BetweenColumn::Date,
                item_query.zone,
            )?;
        }
        ("timestamptz", Condition::Between { .. }) => {
            push_between(
                query,
                alias,
                &column,
                filter,
                BetweenColumn::DateTime,
                item_query.zone,
            )?;
        }
        ("date", Condition::Relative { period }) => {
            let (start, end) = relative_bounds(*period, item_query.zone, item_query.now);
            push_column(query, alias, &column);
            query
                .push(" >= ")
                .push_bind(start.to_string())
                .push("::date and ");
            push_column(query, alias, &column);
            query.push(" < ").push_bind(end.to_string()).push("::date");
        }
        ("timestamptz", Condition::Relative { period }) => {
            let (start, end) = relative_bounds(*period, item_query.zone, item_query.now);
            let start = start
                .to_zoned(item_query.zone.clone())
                .map_err(DbError::new)?
                .timestamp()
                .to_string();
            let end = end
                .to_zoned(item_query.zone.clone())
                .map_err(DbError::new)?
                .timestamp()
                .to_string();
            push_column(query, alias, &column);
            query
                .push(" >= ")
                .push_bind(start)
                .push("::timestamptz and ");
            push_column(query, alias, &column);
            query.push(" < ").push_bind(end).push("::timestamptz");
        }
        ("boolean", Condition::Is { value }) => {
            push_column(query, alias, &column);
            query.push(" = ").push_bind(*value);
        }
        ("text", Condition::AnyOf { values }) => {
            push_column(query, alias, &column);
            query.push(" = any(").push_bind(values.clone()).push(')');
        }
        ("text[]", Condition::AnyOf { values }) => {
            push_column(query, alias, &column);
            query.push(" && ").push_bind(values.clone());
        }
        ("uuid", Condition::AnyOfIds { ids }) => {
            push_column(query, alias, &column);
            query.push(" = any(").push_bind(ids.clone()).push(')');
        }
        ("uuid[]", Condition::AnyOfIds { ids }) => {
            push_column(query, alias, &column);
            query.push(" && ").push_bind(ids.clone());
        }
        _ => return Err(QueryError::DoesNotFit(filter.column)),
    }
    Ok(())
}

fn push_between(
    query: &mut QueryBuilder<Postgres>,
    alias: &str,
    column: &str,
    filter: &Filter,
    kind: BetweenColumn,
    zone: &TimeZone,
) -> Result<(), QueryError> {
    let Condition::Between { from, to } = &filter.condition else {
        return Err(QueryError::DoesNotFit(filter.column));
    };
    if from.is_none() && to.is_none() {
        query.push("true");
        return Ok(());
    }
    if let Some(from) = from {
        let (operator, value) = normalize_between_bound(from, false, kind, zone)
            .ok_or(QueryError::DoesNotFit(filter.column))?;
        push_column(query, alias, column);
        query.push(operator).push_bind(value).push(match kind {
            BetweenColumn::Date => "::date",
            BetweenColumn::DateTime => "::timestamptz",
        });
    }
    if from.is_some() && to.is_some() {
        query.push(" and ");
    }
    if let Some(to) = to {
        let (operator, value) = normalize_between_bound(to, true, kind, zone)
            .ok_or(QueryError::DoesNotFit(filter.column))?;
        push_column(query, alias, column);
        query.push(operator).push_bind(value).push(match kind {
            BetweenColumn::Date => "::date",
            BetweenColumn::DateTime => "::timestamptz",
        });
    }
    Ok(())
}

type MappedFilter<'a> = (&'a Filter, &'a ColumnMap);

struct MappedFilters<'a> {
    item: Vec<MappedFilter<'a>>,
    groups: Vec<(Uuid, Vec<MappedFilter<'a>>)>,
}

fn mapped_filters<'a>(
    map: &'a ListMap,
    filters: &'a [Filter],
    kinds: &HashMap<Uuid, ColumnKind>,
) -> Result<MappedFilters<'a>, QueryError> {
    let mut item = Vec::new();
    let mut groups: Vec<(Uuid, Vec<MappedFilter<'a>>)> = Vec::new();
    for filter in filters {
        let mapping = map
            .columns
            .get(&filter.column)
            .ok_or(QueryError::UnknownColumn(filter.column))?;
        let kind = kinds
            .get(&filter.column)
            .ok_or(QueryError::UnknownColumn(filter.column))?;
        if !condition_fits(kind, &filter.condition) {
            return Err(QueryError::DoesNotFit(filter.column));
        }
        if let Some(group) = mapping.group {
            if !map
                .groups
                .get(&group)
                .is_some_and(|mapping| mapping.group_no.is_some())
            {
                return Err(QueryError::UnknownColumn(filter.column));
            }
            if let Some((_, filters)) = groups.iter_mut().find(|(id, _)| *id == group) {
                filters.push((filter, mapping));
            } else {
                groups.push((group, vec![(filter, mapping)]));
            }
        } else {
            item.push((filter, mapping));
        }
    }
    Ok(MappedFilters { item, groups })
}

fn push_where(
    query: &mut QueryBuilder<Postgres>,
    map: &ListMap,
    item_query: &ItemQuery<'_>,
    kinds: &HashMap<Uuid, ColumnKind>,
) -> Result<(), QueryError> {
    let filters = mapped_filters(map, item_query.filters, kinds)?;
    query.push(" where item_row.deleted_at is null");
    if !item_query.pinned.is_empty() {
        query
            .push(" and item_row.id <> all(")
            .push_bind(item_query.pinned.to_vec())
            .push(')');
    }
    for (filter, mapping) in filters.item {
        query.push(" and (");
        push_condition(query, "item_row", mapping, filter, item_query)?;
        query.push(')');
    }
    for (group, filters) in filters.groups {
        let group_no = map
            .groups
            .get(&group)
            .and_then(|mapping| mapping.group_no)
            .ok_or_else(|| QueryError::Db(DbError::new("generated group mapping is missing")))?;
        let table = group_table(map.table_no, group_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated group table identifier").into());
        }
        query
            .push(" and exists (select 1 from ")
            .push(table)
            .push(" group_row where group_row.item_id = item_row.id");
        for (filter, mapping) in filters {
            query.push(" and (");
            push_condition(query, "group_row", mapping, filter, item_query)?;
            query.push(')');
        }
        query.push(')');
    }
    Ok(())
}

fn push_order(
    query: &mut QueryBuilder<Postgres>,
    map: &ListMap,
    sort: &[SortKey],
) -> Result<(), QueryError> {
    query.push(" order by ");
    for key in sort {
        let mapping = map
            .columns
            .get(&key.column)
            .ok_or(QueryError::UnknownColumn(key.column))?;
        if mapping.group.is_some() || matches!(mapping.pg_type.as_str(), "text[]" | "uuid[]") {
            return Err(QueryError::NotSortable(key.column));
        }
        let shown = mapping.pg_type == "uuid";
        let column = generated_column(mapping, shown)?;
        push_column(query, "item_row", &column);
        if key.descending {
            query.push(" desc nulls last, ");
        } else {
            query.push(" asc nulls last, ");
        }
    }
    query.push("item_row.modified_at desc, item_row.id desc");
    Ok(())
}

fn query_item(list: Uuid, map: &ListMap, row: Value) -> Result<Value, QueryError> {
    let version = row
        .get("version")
        .cloned()
        .ok_or_else(|| DbError::new("generated item row had no version"))?;
    let mut item = page_item(list, map, row)?;
    item.as_object_mut()
        .ok_or_else(|| DbError::new("query item was not an object"))?
        .insert("version".to_owned(), version);
    Ok(item)
}

impl Db {
    /// Executes one view as filtered count, pinned rows, and one stable page.
    pub async fn query_items(
        &self,
        map: &ListMap,
        item_query: &ItemQuery<'_>,
    ) -> Result<QueryResult, QueryError> {
        let table = item_table(map.table_no);
        if !safe_table(&table) {
            return Err(DbError::new("unsafe generated item table identifier").into());
        }
        let filter_ids = item_query
            .filters
            .iter()
            .map(|filter| filter.column)
            .collect::<HashSet<_>>();
        let filter_ids = filter_ids.into_iter().collect::<Vec<_>>();
        let kind_rows: Vec<(Uuid, Value)> = if filter_ids.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as("select id, kind from list_columns_def where id = any($1)")
                .bind(&filter_ids)
                .fetch_all(self.pool())
                .await
                .map_err(DbError::from)?
        };
        let mut kinds = HashMap::new();
        for (column, kind) in kind_rows {
            kinds.insert(column, serde_json::from_value(kind).map_err(DbError::new)?);
        }
        let numeric_json = self.item_json_overlay(map).await?;

        let mut query = QueryBuilder::<Postgres>::new(format!(
            "with filtered_rows as materialized (select item_row.* from {table} item_row"
        ));
        push_where(&mut query, map, item_query, &kinds)?;
        query.push(format!(
            "), paged_rows as (select to_jsonb(item_row) || {numeric_json} as body, \
             row_number() over ("
        ));
        push_order(&mut query, map, item_query.sort)?;
        query.push(") as position from filtered_rows item_row");
        push_order(&mut query, map, item_query.sort)?;
        query
            .push(" offset ")
            .push_bind(item_query.offset)
            .push(" limit ")
            .push_bind(item_query.limit)
            .push(format!(
                "), pinned_rows as (select to_jsonb(item_row) || {numeric_json} as body, \
                 array_position("
            ))
            .push_bind(item_query.pinned.to_vec())
            .push(format!(
                ", item_row.id) as position from {table} item_row \
                 where item_row.deleted_at is null and item_row.id = any("
            ))
            .push_bind(item_query.pinned.to_vec())
            .push(
                ")) select \
                 coalesce((select jsonb_agg(body order by position) from paged_rows), \
                          '[]'::jsonb), \
                 (select count(*) from filtered_rows), \
                 coalesce((select jsonb_agg(body order by position) from pinned_rows), \
                          '[]'::jsonb)",
            );
        let (items, total, pinned): (Value, i64, Value) = query
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(DbError::from)?;
        let items = serde_json::from_value::<Vec<Value>>(items)
            .map_err(DbError::new)?
            .into_iter()
            .map(|row| query_item(map.list, map, row))
            .collect::<Result<Vec<_>, _>>()?;
        let pinned = serde_json::from_value::<Vec<Value>>(pinned)
            .map_err(DbError::new)?
            .into_iter()
            .map(|row| query_item(map.list, map, row))
            .collect::<Result<Vec<_>, _>>()?;
        let total = u64::try_from(total).map_err(DbError::new)?;

        Ok(QueryResult {
            items,
            total,
            pinned,
        })
    }

    /// Lists the distinct person identifiers stored in one person column of live items.
    ///
    /// A column in a repeating group whose table is not built yet holds no values.
    ///
    /// # Errors
    /// Returns `UnknownColumn` when the column has no mapping, `DoesNotFit` when it does not
    /// store person identifiers, or a database error.
    pub async fn column_person_ids(
        &self,
        map: &ListMap,
        column: Uuid,
    ) -> Result<Vec<Uuid>, QueryError> {
        let Some(sql) = person_ids_sql(map, column)? else {
            return Ok(Vec::new());
        };
        let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.pool())
            .await
            .map_err(DbError::from)?;
        Ok(ids)
    }
}

/// Builds the statement behind [`Db::column_person_ids`], or `None` when the column's group
/// table does not exist yet.
fn person_ids_sql(map: &ListMap, column: Uuid) -> Result<Option<String>, QueryError> {
    let mapping = map
        .columns
        .get(&column)
        .ok_or(QueryError::UnknownColumn(column))?;
    let physical = generated_column(mapping, false)?;
    let items = item_table(map.table_no);
    if !safe_table(&items) {
        return Err(DbError::new("unsafe generated item table identifier").into());
    }
    let (from, alias) = match mapping.group {
        None => (format!("{items} item_row"), "item_row"),
        Some(group) => {
            let Some(group_no) = map.groups.get(&group).and_then(|group| group.group_no) else {
                return Ok(None);
            };
            let table = group_table(map.table_no, group_no);
            if !safe_table(&table) {
                return Err(DbError::new("unsafe generated group table identifier").into());
            }
            (
                format!(
                    "{table} group_row join {items} item_row on item_row.id = group_row.item_id"
                ),
                "group_row",
            )
        }
    };
    let values = match mapping.pg_type.as_str() {
        "uuid" => format!("array[{alias}.{physical}]"),
        "uuid[]" => format!("{alias}.{physical}"),
        _ => return Err(QueryError::DoesNotFit(column)),
    };
    Ok(Some(format!(
        "select distinct person from {from} cross join lateral unnest({values}) as person \
         where item_row.deleted_at is null and person is not null"
    )))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use jiff::{Timestamp, civil::date, tz::TimeZone};
    use revisions::{ColumnKind, Condition, RelativePeriod};

    use super::{
        BetweenColumn, BetweenValue, condition_fits, escape_like, normalize_between_bound,
        parse_between_value, relative_bounds,
    };

    fn timestamp(value: &str) -> Timestamp {
        value.parse().expect("valid timestamp")
    }

    #[test]
    fn relative_bounds_edges() {
        let utc = TimeZone::UTC;
        assert_eq!(
            relative_bounds(
                RelativePeriod::LastMonth,
                &utc,
                timestamp("2027-01-15T12:00:00Z"),
            ),
            (date(2026, 12, 1), date(2027, 1, 1))
        );
        assert_eq!(
            relative_bounds(
                RelativePeriod::ThisWeek,
                &utc,
                timestamp("2026-12-06T12:00:00Z"),
            ),
            (date(2026, 11, 30), date(2026, 12, 7))
        );

        let sydney = TimeZone::get("Australia/Sydney").expect("Sydney time zone");
        assert_eq!(
            relative_bounds(
                RelativePeriod::Today,
                &sydney,
                timestamp("2026-10-04T12:00:00Z"),
            ),
            (date(2026, 10, 4), date(2026, 10, 5))
        );
        assert_eq!(
            relative_bounds(
                RelativePeriod::ThisYear,
                &utc,
                timestamp("2028-02-29T12:00:00Z"),
            ),
            (date(2028, 1, 1), date(2029, 1, 1))
        );
    }

    fn person_map() -> (crate::ListMap, [uuid::Uuid; 4]) {
        use std::collections::HashMap;

        use crate::{ColumnMap, GroupMap, ListMap};
        let [single, multiple, grouped, unbuilt] = std::array::from_fn(|_| uuid::Uuid::new_v4());
        let [built_group, unbuilt_group] = std::array::from_fn(|_| uuid::Uuid::new_v4());
        let column = |column, group, column_no, pg_type: &str| ColumnMap {
            column,
            group,
            column_no,
            pg_type: pg_type.into(),
            indexed: false,
            unique: false,
        };
        let group = |group, group_no| GroupMap {
            group,
            parent_group: None,
            repeating: true,
            group_no,
            item_indexed: true,
            parent_indexed: false,
        };
        let map = ListMap {
            list: uuid::Uuid::new_v4(),
            table_no: 7,
            next_column: 6,
            next_group: 3,
            structure_pending: false,
            item_exists: true,
            columns: HashMap::from([
                (single, column(single, None, 2, "uuid")),
                (multiple, column(multiple, None, 3, "uuid[]")),
                (grouped, column(grouped, Some(built_group), 4, "uuid")),
                (unbuilt, column(unbuilt, Some(unbuilt_group), 5, "uuid")),
            ]),
            groups: HashMap::from([
                (built_group, group(built_group, Some(2))),
                (unbuilt_group, group(unbuilt_group, None)),
            ]),
        };
        (map, [single, multiple, grouped, unbuilt])
    }

    #[test]
    fn person_ids_read_live_items_and_their_group_rows() {
        let (map, [single, multiple, grouped, unbuilt]) = person_map();

        assert_eq!(
            super::person_ids_sql(&map, single)
                .expect("single")
                .as_deref(),
            Some(
                "select distinct person from lt_7 item_row cross join lateral \
                 unnest(array[item_row.c_2]) as person \
                 where item_row.deleted_at is null and person is not null"
            )
        );
        assert_eq!(
            super::person_ids_sql(&map, multiple)
                .expect("multiple")
                .as_deref(),
            Some(
                "select distinct person from lt_7 item_row cross join lateral \
                 unnest(item_row.c_3) as person \
                 where item_row.deleted_at is null and person is not null"
            )
        );
        assert_eq!(
            super::person_ids_sql(&map, grouped)
                .expect("grouped")
                .as_deref(),
            Some(
                "select distinct person from lt_7_g_2 group_row join lt_7 item_row \
                 on item_row.id = group_row.item_id cross join lateral \
                 unnest(array[group_row.c_4]) as person \
                 where item_row.deleted_at is null and person is not null"
            )
        );
        assert_eq!(super::person_ids_sql(&map, unbuilt).expect("unbuilt"), None);
        assert!(matches!(
            super::person_ids_sql(&map, uuid::Uuid::new_v4()),
            Err(super::QueryError::UnknownColumn(_))
        ));
    }

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(escape_like(r"50%_off\today"), r"50\%\_off\\today");
    }

    #[test]
    fn between_value_parsing_accepts_only_dates_and_rfc3339() {
        assert_eq!(
            parse_between_value("2026-12-05"),
            Some(BetweenValue::Date(date(2026, 12, 5)))
        );
        assert_eq!(
            parse_between_value("2026-12-05T10:30:00Z"),
            Some(BetweenValue::Timestamp(timestamp("2026-12-05T10:30:00Z")))
        );
        assert_eq!(
            parse_between_value("2026-12-05T23:30:00+13:00"),
            Some(BetweenValue::Timestamp(timestamp("2026-12-05T10:30:00Z")))
        );
        assert_eq!(parse_between_value("2026-12-05T10:30:00"), None);
        assert_eq!(parse_between_value("tomorrow"), None);
    }

    #[test]
    fn between_bounds_use_the_viewer_zone_and_half_open_date_time_days() {
        let auckland = TimeZone::get("Pacific/Auckland").expect("Auckland time zone");
        assert_eq!(
            normalize_between_bound("2026-12-05", true, BetweenColumn::DateTime, &auckland),
            Some((" < ", "2026-12-05T11:00:00Z".into()))
        );
        assert_eq!(
            normalize_between_bound("2026-12-05T11:30:00Z", true, BetweenColumn::Date, &auckland),
            Some((" <= ", "2026-12-06".into()))
        );
        assert_eq!(
            normalize_between_bound(
                "2026-12-05T23:30:00+13:00",
                true,
                BetweenColumn::DateTime,
                &auckland
            ),
            Some((" <= ", "2026-12-05T10:30:00Z".into()))
        );
    }

    #[test]
    fn between_bounds_are_checked_and_bound_without_annotations() {
        assert!(super::check_between("2026-12-05"));
        assert!(super::check_between("2026-12-05T23:30:00+13:00"));
        assert!(!super::check_between("tomorrow"));
        assert!(!super::check_between("2026-12-05T10:30:00"));
        assert!(!super::check_between(""));
        // jiff accepts a bracketed annotation, which PostgreSQL would refuse if bound as given.
        assert!(super::check_between("2026-12-01T00:00:00Z[UTC]"));
        assert_eq!(
            normalize_between_bound(
                "2026-12-01T00:00:00Z[UTC]",
                false,
                BetweenColumn::DateTime,
                &TimeZone::UTC
            ),
            Some((" >= ", "2026-12-01T00:00:00Z".into()))
        );
    }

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
