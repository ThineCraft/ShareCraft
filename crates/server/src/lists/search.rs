//! People and lookup-target searches used by list forms and view filters.

use std::collections::HashSet;

use collab_core::ids::NodeId;
use records::{AccessError, ItemQuery, NodeKind, Perms, QueryError, User};
use revisions::{ColumnKind, Condition, Filter};
use serde::Serialize;
use uuid::Uuid;

use super::{ListError, schema};
use crate::{AppState, tree};

const SEARCH_LIMIT: i64 = 100;

/// One active account offered by a person field.
#[derive(Debug, Serialize)]
pub struct PersonMatch {
    id: Uuid,
    name: String,
}

/// Active accounts whose names contain the requested text.
#[derive(Debug, Serialize)]
pub struct PeopleAnswer {
    pub people: Vec<PersonMatch>,
}

/// One live item offered by a lookup field.
#[derive(Debug, Serialize)]
pub struct LookupMatch {
    id: Uuid,
    shown: String,
}

/// Live lookup targets whose shown text contains the requested text.
#[derive(Debug, Serialize)]
pub struct LookupAnswer {
    pub items: Vec<LookupMatch>,
}

async fn resolved_list(
    state: &AppState,
    actor: &User,
    list: Uuid,
) -> Result<(records::Access, bool, super::ResolvedType), ListError> {
    let (node, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    if node.kind != NodeKind::List {
        return Err(AccessError::NotFound.into());
    }
    let (row, resolved) = schema::guard_list(state, list).await?;
    Ok((access, row.unavailable, resolved))
}

/// Searches active accounts for one person field. Adding or editing items is sufficient; site
/// administration is deliberately not required. Someone who can only view the list searches
/// only the people already named in that column of its live items, for the view bar's filters.
pub async fn people(
    state: &AppState,
    actor: &User,
    list: Uuid,
    column: Uuid,
    text: &str,
) -> Result<PeopleAnswer, ListError> {
    let (access, unavailable, resolved) = resolved_list(state, actor, list).await?;
    let everyone = access.can_add() || access.can_edit();
    if !everyone {
        tree::require(&access, Perms::VIEW)?;
    }
    if !resolved
        .field(column)
        .is_some_and(|(field, _)| matches!(field.column.kind, ColumnKind::Person { .. }))
    {
        return Err(ListError::InvalidValue {
            column,
            reason: "Choose a person field.".into(),
        });
    }

    let named = if everyone {
        None
    } else {
        if unavailable {
            return Err(ListError::Unavailable);
        }
        Some(named_people(state, list, column).await?)
    };

    let needle = text.to_lowercase();
    let mut people = state
        .db()
        .users()
        .await?
        .into_iter()
        .filter(|person| {
            named
                .as_ref()
                .is_none_or(|named| named.contains(&person.id.0))
        })
        .filter(|person| !person.disabled && person.name.to_lowercase().contains(&needle))
        .map(|person| PersonMatch {
            id: person.id.0,
            name: person.name,
        })
        .collect::<Vec<_>>();
    people.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    people.truncate(usize::try_from(SEARCH_LIMIT).unwrap_or(100));
    Ok(PeopleAnswer { people })
}

/// The people named in one person column of the list's live items.
async fn named_people(
    state: &AppState,
    list: Uuid,
    column: Uuid,
) -> Result<HashSet<Uuid>, ListError> {
    let map = state.lists_cache().map(state.db(), list).await?;
    match state.db().column_person_ids(&map, column).await {
        Ok(ids) => Ok(ids.into_iter().collect()),
        Err(QueryError::Db(error)) => Err(ListError::Db(error)),
        Err(QueryError::UnknownColumn(_)) => Err(ListError::StructurePending),
        Err(QueryError::NotSortable(_) | QueryError::DoesNotFit(_)) => {
            Err(ListError::InvalidValue {
                column,
                reason: "Choose a person field.".into(),
            })
        }
    }
}

fn query_error(error: QueryError, column: Uuid) -> ListError {
    match error {
        QueryError::Db(error) => ListError::Db(error),
        QueryError::NotSortable(_) | QueryError::DoesNotFit(_) | QueryError::UnknownColumn(_) => {
            ListError::InvalidValue {
                column,
                reason: "Choose a lookup with a text shown column.".into(),
            }
        }
    }
}

/// Searches one lookup field's target list without joining it to the source list.
pub async fn lookup(
    state: &AppState,
    actor: &User,
    source: Uuid,
    column: Uuid,
    text: &str,
) -> Result<LookupAnswer, ListError> {
    let (source_access, _, resolved) = resolved_list(state, actor, source).await?;
    tree::require(&source_access, Perms::VIEW)?;
    let (target, shown) = resolved
        .field(column)
        .and_then(|(field, _)| match field.column.kind {
            ColumnKind::Lookup { list, shown } => Some((list, shown)),
            _ => None,
        })
        .ok_or_else(|| ListError::InvalidValue {
            column,
            reason: "Choose a lookup field.".into(),
        })?;

    let (node, target_access) = tree::visible(state.db(), actor, NodeId(target)).await?;
    if node.kind != NodeKind::List {
        return Err(AccessError::NotFound.into());
    }
    tree::require(&target_access, Perms::VIEW)?;
    let (target_row, target_type) = schema::guard_list(state, target).await?;
    if target_row.unavailable {
        return Err(ListError::Unavailable);
    }
    if !target_type
        .field(shown)
        .is_some_and(|(field, _)| matches!(field.column.kind, ColumnKind::Text { .. }))
    {
        return Err(ListError::InvalidValue {
            column,
            reason: "Choose a lookup with a text shown column.".into(),
        });
    }

    let filter = Filter {
        column: shown,
        condition: Condition::Contains {
            text: text.to_owned(),
        },
    };
    let zone = records::query_time_zone("UTC").ok_or(ListError::Unavailable)?;
    let map = state.lists_cache().map(state.db(), target).await?;
    let result = state
        .db()
        .query_items(
            &map,
            &ItemQuery {
                filters: &[filter],
                sort: &[],
                pinned: &[],
                offset: 0,
                limit: SEARCH_LIMIT,
                zone: &zone,
                now: records::query_now(),
                flagged: false,
            },
        )
        .await
        .map_err(|error| query_error(error, column))?;
    let key = shown.to_string();
    let items = result
        .items
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.parse().ok()?;
            let shown = item.get("values")?.get(&key)?.as_str()?.to_owned();
            Some(LookupMatch { id, shown })
        })
        .collect();
    Ok(LookupAnswer { items })
}
