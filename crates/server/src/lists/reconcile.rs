//! Start-up and post-failure repair of PostgreSQL's list mirror from Git.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use records::{AccessError, NodeKind};
use revisions::{CheckpointError, ListRecord, RevisionId, TypeRecord};
use uuid::Uuid;

use super::values::rows_for_record;
use super::{ListError, locks, resolve, tables};
use crate::AppState;

/// Counts and per-list failures from one start-up list reconciliation.
#[derive(Debug, Default)]
pub struct ListsReport {
    /// Column and content-type definitions upserted from Git.
    pub definitions: usize,
    /// Non-purged list nodes considered.
    pub lists: usize,
    /// Lists whose item files were read and compared in full.
    pub compared: usize,
    /// Item rows inserted, updated, or removed.
    pub rewritten: usize,
    /// Lists left unavailable, with the reason each repair failed.
    pub failed: Vec<(Uuid, String)>,
}

impl fmt::Display for ListsReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} definition(s), {} list(s), {} compared, {} row(s) rewritten, {} failed",
            self.definitions,
            self.lists,
            self.compared,
            self.rewritten,
            self.failed.len()
        )
    }
}

struct RepairResult {
    compared: bool,
    rewritten: usize,
}

/// Reconciles schema definitions and every non-purged list node from authoritative Git.
///
/// A list failure marks only that list unavailable and is returned in [`ListsReport::failed`];
/// other lists continue. Quota is intentionally untouched because this rebuild only restores
/// PostgreSQL's queryable copy.
///
/// # Errors
/// Returns a Git or database failure that prevents definitions or the list-node inventory from
/// being read. Per-list failures are reported rather than returned.
pub async fn reconcile(state: &AppState) -> Result<ListsReport, ListError> {
    let mut report = ListsReport {
        definitions: reconcile_definitions(state).await?,
        ..ListsReport::default()
    };
    let lists = state
        .db()
        .node_rows()
        .await?
        .into_iter()
        .filter(|row| row.kind == NodeKind::List && row.purged_at.is_none())
        .map(|row| row.id.0)
        .collect::<Vec<_>>();
    report.lists = lists.len();
    for list in lists {
        match repair_list_inner(state, list).await {
            Ok(result) => {
                report.compared += usize::from(result.compared);
                report.rewritten = report.rewritten.saturating_add(result.rewritten);
            }
            Err(error) => {
                if let Err(mark_error) = state.db().mark_list_unavailable(list).await {
                    eprintln!(
                        "sharecraft-server: list {list} could not be marked unavailable: \
                         {mark_error}"
                    );
                }
                report.failed.push((list, error.to_string()));
            }
        }
    }
    Ok(report)
}

/// Repairs one list's metadata, generated structure, and item rows from Git.
///
/// The same per-list lock as an item save serializes repair. On success the authoritative list
/// tip is recorded, `unavailable` is cleared, and the number of rewritten rows is returned.
///
/// # Errors
/// Returns a missing/corrupt Git record, broken type, pending structure, or database failure.
pub async fn repair_list(state: &AppState, list: Uuid) -> Result<usize, ListError> {
    repair_list_inner(state, list)
        .await
        .map(|result| result.rewritten)
}

async fn reconcile_definitions(state: &AppState) -> Result<usize, ListError> {
    let store = Arc::clone(state.checkpointer());
    let tip = tokio::task::spawn_blocking(move || store.schema_tip())
        .await
        .map_err(join_error)??;
    let tip_text = tip.as_ref().map(ToString::to_string).unwrap_or_default();
    let synced = state.db().schema_synced_tip().await?;
    let mut rewritten = 0;
    if synced.as_deref() != Some(tip_text.as_str()) {
        let store = Arc::clone(state.checkpointer());
        let (columns, types) = tokio::task::spawn_blocking(move || store.read_schema())
            .await
            .map_err(join_error)??;
        rewritten = columns.len().saturating_add(types.len());
        for column in columns {
            state.db().upsert_column(&column).await?;
        }
        for content_type in types_parent_first(types) {
            state.db().upsert_type(&content_type).await?;
        }
    }
    state
        .db()
        .set_schema_synced_tip_after_reconcile(&tip_text)
        .await?;
    Ok(rewritten)
}

fn types_parent_first(mut remaining: Vec<TypeRecord>) -> Vec<TypeRecord> {
    remaining.sort_by_key(|record| record.id);
    let all = remaining
        .iter()
        .map(|record| record.id)
        .collect::<HashSet<_>>();
    let mut written = HashSet::new();
    let mut ordered = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let before = remaining.len();
        let mut deferred = Vec::new();
        for record in remaining {
            let ready = record
                .parent
                .is_none_or(|parent| written.contains(&parent) || !all.contains(&parent));
            if ready {
                written.insert(record.id);
                ordered.push(record);
            } else {
                deferred.push(record);
            }
        }
        if deferred.len() == before {
            ordered.append(&mut deferred);
            break;
        }
        remaining = deferred;
    }
    ordered
}

async fn repair_list_inner(state: &AppState, list: Uuid) -> Result<RepairResult, ListError> {
    let _guard = locks::one(list).await;
    let (record, tip) = read_list(state, list).await?;
    state.db().insert_list(&record).await?;
    let before = state.db().list_map(list).await?;
    if !tables::apply_structure(state, list).await? {
        return Err(ListError::Unavailable);
    }
    let map = state.db().list_map(list).await?;
    let row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    let structure_changed = before != map;
    let tip_text = tip.to_string();
    if !structure_changed && row.synced_tip.as_deref() == Some(tip_text.as_str()) {
        state.db().finish_list_repair(list, &tip_text).await?;
        return Ok(RepairResult {
            compared: false,
            rewritten: 0,
        });
    }

    let types = state
        .db()
        .types(Some(row.site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect();
    let columns = state
        .db()
        .columns(Some(row.site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect();
    let resolved = resolve(row.content_type, &types, &columns)?;
    let store = Arc::clone(state.checkpointer());
    let items = tokio::task::spawn_blocking(move || store.read_items_with_versions(list))
        .await
        .map_err(join_error)??;
    let versions = state.db().list_item_versions(list).await?;
    let keep = items
        .iter()
        .filter(|(item, _)| item.purged.is_none())
        .map(|(item, _)| item.id)
        .collect::<Vec<_>>();
    let removed = state.db().delete_list_items_except(list, &keep).await?;
    let mut rewritten = usize::try_from(removed).unwrap_or(usize::MAX);
    for (item, version) in items.into_iter().filter(|(item, _)| item.purged.is_none()) {
        let version_text = version.to_string();
        if versions.get(&item.id) == Some(&version_text) {
            continue;
        }
        let rows = rows_for_record(&resolved, &map, &item)?;
        let deleted_at = item.deleted.as_ref().map(|stamp| stamp.at.as_str());
        let bin_stage = item.bin_stage.map(i16::from);
        state
            .db()
            .repair_list_item(list, &version_text, &rows, deleted_at, bin_stage)
            .await?;
        rewritten = rewritten.saturating_add(1);
    }
    state.db().finish_list_repair(list, &tip_text).await?;
    Ok(RepairResult {
        compared: true,
        rewritten,
    })
}

async fn read_list(state: &AppState, list: Uuid) -> Result<(ListRecord, RevisionId), ListError> {
    let store = Arc::clone(state.checkpointer());
    let (record, tip) = tokio::task::spawn_blocking(move || {
        Ok::<_, CheckpointError>((store.read_list_record(list)?, store.list_tip(list)?))
    })
    .await
    .map_err(join_error)?
    .map_err(ListError::from)?;
    Ok((
        record.ok_or(AccessError::NotFound)?,
        tip.ok_or(AccessError::NotFound)?,
    ))
}

fn join_error(error: tokio::task::JoinError) -> ListError {
    CheckpointError::Git(revisions::GitError::new(error)).into()
}

#[cfg(test)]
mod tests {
    use revisions::{Author, Level, Stamp};

    use super::*;

    fn content_type(id: u128, parent: Option<u128>) -> TypeRecord {
        TypeRecord {
            schema: 1,
            id: Uuid::from_u128(id),
            level: Level::Org,
            name: id.to_string(),
            description: String::new(),
            parent: parent.map(Uuid::from_u128),
            version: 1,
            fields: Vec::new(),
            groups: Vec::new(),
            changes: Vec::new(),
            created: Stamp {
                at: "2026-12-04T12:00:00Z".into(),
                by: Author {
                    id: Uuid::nil().to_string(),
                    name: "ShareCraft".into(),
                },
            },
            changed: None,
        }
    }

    #[test]
    fn definitions_are_ordered_parent_first() {
        let ordered = types_parent_first(vec![
            content_type(3, Some(2)),
            content_type(2, Some(1)),
            content_type(1, None),
        ]);
        assert_eq!(
            ordered
                .into_iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            vec![Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)]
        );
    }
}
