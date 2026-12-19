//! Start-up and post-failure repair of PostgreSQL's list mirror from Git.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use records::{AccessError, ListItemRepair, ListRepairState};
use revisions::{
    CheckpointError, ListRecord, ListRepairScope, ListRepairSnapshot, RevisionId,
    SchemaDefinitionKind, SchemaSnapshot, TypeRecord,
};
use tokio::sync::Notify;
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
    /// Lists whose changed or current item files were read and compared.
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

#[derive(Clone)]
struct HistoryReadGate {
    reached: Arc<Notify>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

/// A one-use barrier that holds a repair inside its first blocking Git history read.
#[doc(hidden)]
pub struct HistoryReadPause(HistoryReadGate);

impl HistoryReadPause {
    /// Waits until the repair has entered its blocking history-read task.
    pub async fn reached(&self) {
        self.0.reached.notified().await;
    }

    /// Lets the held history read continue.
    pub fn release(&self) {
        let (released, wake) = &*self.0.release;
        *released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        wake.notify_all();
    }
}

impl Drop for HistoryReadPause {
    fn drop(&mut self) {
        self.release();
    }
}

fn history_read_gates() -> &'static Mutex<HashMap<Uuid, HistoryReadGate>> {
    static GATES: OnceLock<Mutex<HashMap<Uuid, HistoryReadGate>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

/// Pauses the next initial repair history read for `list`, for integration tests.
#[doc(hidden)]
pub fn pause_next_history_read_for_tests(list: Uuid) -> HistoryReadPause {
    let gate = HistoryReadGate {
        reached: Arc::new(Notify::new()),
        release: Arc::new((Mutex::new(false), Condvar::new())),
    };
    history_read_gates()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(list, gate.clone());
    HistoryReadPause(gate)
}

fn pause_history_read_for_tests(list: Uuid) {
    let gate = history_read_gates()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&list);
    let Some(gate) = gate else {
        return;
    };
    gate.reached.notify_one();
    let (released, wake) = &*gate.release;
    let mut released = released
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*released {
        released = wake
            .wait(released)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

struct RepairResult {
    compared: bool,
    rewritten: usize,
}

#[derive(Default)]
struct DefinitionResult {
    rewritten: usize,
    changed: bool,
    broken_columns: HashSet<Uuid>,
    broken_types: HashSet<Uuid>,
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
    let lists = state.db().list_repair_states().await?;
    let schema_synced = state.db().schema_synced_tip().await?;
    let list_ids = lists.iter().map(|state| state.id).collect::<Vec<_>>();
    let store = Arc::clone(state.checkpointer());
    let (schema_tip, list_tips) = tokio::task::spawn_blocking(move || {
        let schema_tip = store.schema_tip()?;
        let list_tips = list_ids
            .into_iter()
            .map(|list| Ok((list, store.list_tip(list)?)))
            .collect::<Result<HashMap<_, _>, CheckpointError>>()?;
        Ok::<_, CheckpointError>((schema_tip, list_tips))
    })
    .await
    .map_err(join_error)??;
    let definitions = reconcile_definitions(state, schema_tip.as_ref(), schema_synced).await?;
    let mut report = ListsReport {
        definitions: definitions.rewritten,
        lists: lists.len(),
        ..ListsReport::default()
    };
    for list_state in lists {
        let tip = list_tips.get(&list_state.id).cloned().flatten();
        if !needs_repair(&list_state, tip.as_ref(), definitions.changed) {
            continue;
        }
        let list = list_state.id;
        let refill_failure_stays_available = !definitions.changed
            && list_state.refill_generation.is_some()
            && list_state.tables_present
            && list_state
                .row
                .as_ref()
                .is_some_and(|row| !row.unavailable && !row.structure_pending);
        match repair_list_inner(
            state,
            list_state,
            tip,
            definitions.changed,
            &definitions.broken_types,
            &definitions.broken_columns,
        )
        .await
        {
            Ok(result) => {
                report.compared += usize::from(result.compared);
                report.rewritten = report.rewritten.saturating_add(result.rewritten);
            }
            Err(error) => {
                if !refill_failure_stays_available
                    && let Err(mark_error) = state.db().mark_list_unavailable(list).await
                {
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
    let list_state = state
        .db()
        .list_repair_state(list)
        .await?
        .ok_or(AccessError::NotFound)?;
    let store = Arc::clone(state.checkpointer());
    let tip = tokio::task::spawn_blocking(move || store.list_tip(list))
        .await
        .map_err(join_error)??;
    let (broken_types, broken_columns) = current_schema_failures(state).await?;
    repair_list_inner(
        state,
        list_state,
        tip,
        false,
        &broken_types,
        &broken_columns,
    )
    .await
    .map(|result| result.rewritten)
}

fn needs_repair(state: &ListRepairState, tip: Option<&RevisionId>, schema_changed: bool) -> bool {
    let Some(row) = &state.row else {
        return true;
    };
    let tip_matches = match (tip, row.synced_tip.as_deref()) {
        (Some(tip), Some(synced_tip)) => tip.to_string() == synced_tip,
        _ => false,
    };
    schema_changed
        || row.unavailable
        || row.structure_pending
        || state.refill_generation.is_some()
        || !state.tables_present
        || !tip_matches
}

async fn current_schema_failures(
    state: &AppState,
) -> Result<(HashSet<Uuid>, HashSet<Uuid>), ListError> {
    if state.db().schema_synced_tip().await?.is_some() {
        let (broken_columns, broken_types) = state.db().schema_reconcile_failures().await?;
        return Ok((
            broken_types.into_iter().collect(),
            broken_columns.into_iter().collect(),
        ));
    }
    let store = Arc::clone(state.checkpointer());
    let snapshot = tokio::task::spawn_blocking(move || store.read_schema_for_reconcile())
        .await
        .map_err(join_error)??;
    let mut failures = DefinitionResult::default();
    record_schema_read_failures(&mut failures, &snapshot);
    Ok((failures.broken_types, failures.broken_columns))
}

async fn reconcile_definitions(
    state: &AppState,
    tip: Option<&RevisionId>,
    synced: Option<String>,
) -> Result<DefinitionResult, ListError> {
    let tip_text = tip.as_ref().map(ToString::to_string).unwrap_or_default();
    let mut result = DefinitionResult {
        changed: synced.as_deref() != Some(tip_text.as_str()),
        ..DefinitionResult::default()
    };
    let store = Arc::clone(state.checkpointer());
    let snapshot = tokio::task::spawn_blocking(move || store.read_schema_for_reconcile())
        .await
        .map_err(join_error)??;
    let mut current_columns = snapshot
        .columns
        .iter()
        .map(|column| column.id)
        .collect::<HashSet<_>>();
    let mut current_types = snapshot
        .types
        .iter()
        .map(|content_type| content_type.id)
        .collect::<HashSet<_>>();
    record_schema_read_failures(&mut result, &snapshot);
    if result.changed {
        for column in snapshot.columns {
            match state.db().upsert_column(&column).await {
                Ok(()) => result.rewritten = result.rewritten.saturating_add(1),
                Err(error) => {
                    eprintln!(
                        "sharecraft-server: column {} not reconciled from Git: {error}",
                        column.id
                    );
                    result.broken_columns.insert(column.id);
                }
            }
        }
        for content_type in types_parent_first(snapshot.types) {
            match state.db().upsert_type(&content_type).await {
                Ok(()) => result.rewritten = result.rewritten.saturating_add(1),
                Err(error) => {
                    eprintln!(
                        "sharecraft-server: content type {} not reconciled from Git: {error}",
                        content_type.id
                    );
                    result.broken_types.insert(content_type.id);
                }
            }
        }
    } else {
        // At an unchanged tip, keep only the failures still in Git (a definition that would not
        // mirror). One already gone from Git is judged again below, so it is pruned once no list
        // uses it (say, after the list that kept it was purged).
        let (broken_columns, broken_types) = state.db().schema_reconcile_failures().await?;
        result.broken_columns.extend(
            broken_columns
                .into_iter()
                .filter(|id| current_columns.contains(id)),
        );
        result.broken_types.extend(
            broken_types
                .into_iter()
                .filter(|id| current_types.contains(id)),
        );
    }
    current_columns.extend(result.broken_columns.iter().copied());
    current_types.extend(result.broken_types.iter().copied());
    let mut current_columns = current_columns.into_iter().collect::<Vec<_>>();
    let mut current_types = current_types.into_iter().collect::<Vec<_>>();
    current_columns.sort_unstable();
    current_types.sort_unstable();
    let (missing_columns, missing_types) = state
        .db()
        .prune_schema_definitions(&current_columns, &current_types)
        .await?;
    result.broken_columns.extend(missing_columns);
    result.broken_types.extend(missing_types);
    let broken_columns = result.broken_columns.iter().copied().collect::<Vec<_>>();
    let broken_types = result.broken_types.iter().copied().collect::<Vec<_>>();
    state
        .db()
        .set_schema_reconcile_result(&tip_text, &broken_columns, &broken_types)
        .await?;
    Ok(result)
}

fn record_schema_read_failures(result: &mut DefinitionResult, snapshot: &SchemaSnapshot) {
    for failure in &snapshot.failures {
        eprintln!(
            "sharecraft-server: schema definition not reconciled: {}",
            failure.error
        );
        if let Some(id) = failure.id {
            match failure.kind {
                SchemaDefinitionKind::Column => {
                    result.broken_columns.insert(id);
                }
                SchemaDefinitionKind::Type => {
                    result.broken_types.insert(id);
                }
            }
        }
    }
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

async fn repair_list_inner(
    state: &AppState,
    list_state: ListRepairState,
    tip: Option<RevisionId>,
    schema_changed: bool,
    broken_types: &HashSet<Uuid>,
    broken_columns: &HashSet<Uuid>,
) -> Result<RepairResult, ListError> {
    let list = list_state.id;
    let mut refill_generation = list_state.refill_generation;
    let tip = tip.ok_or(AccessError::NotFound)?;
    let tip_text = tip.to_string();
    let original_row = list_state.row.clone();
    let row = list_state.row;
    let metadata_may_have_changed = row
        .as_ref()
        .is_none_or(|row| row.synced_tip.as_deref() != Some(tip_text.as_str()));
    let mut record = if metadata_may_have_changed {
        Some(read_list_record(state, list).await?)
    } else {
        None
    };
    let metadata_changed = record.as_ref().is_some_and(|record| {
        row.as_ref()
            .is_none_or(|row| !list_record_matches(row, record))
    });
    let (site, content_type) = repair_metadata(row.as_ref(), record.as_ref())?;
    // Resolve before any Git item read. A missing or corrupt type is a cheap database failure,
    // rather than a reason to walk an arbitrarily long list history on every retry.
    let mut resolved =
        resolved_for_repair(state, site, content_type, broken_types, broken_columns).await?;
    let structure_needed = schema_changed
        || original_row.is_none()
        || row.as_ref().is_some_and(|row| row.structure_pending)
        || !list_state.tables_present
        || metadata_changed;
    if !schema_changed
        && !structure_needed
        && row.as_ref().is_some_and(|row| !row.unavailable)
        && refill_generation.is_none()
        && list_state.tables_present
        && row.as_ref().and_then(|row| row.synced_tip.as_deref()) == Some(tip_text.as_str())
    {
        state.db().finish_list_repair(list, &tip_text).await?;
        tables::list_repair_succeeded(list);
        return Ok(RepairResult {
            compared: false,
            rewritten: 0,
        });
    }
    let synced_tip = row
        .as_ref()
        .and_then(|row| row.synced_tip.as_deref())
        .and_then(|tip| tip.parse::<RevisionId>().ok());
    let force_full = force_full_item_read(
        schema_changed,
        original_row.is_none(),
        list_state.tables_present,
        row.as_ref().is_some_and(|row| row.structure_pending),
        metadata_changed,
        refill_generation.is_some(),
    );
    let store = Arc::clone(state.checkpointer());
    let initial = tokio::task::spawn_blocking(move || {
        pause_history_read_for_tests(list);
        store.read_items_for_repair(list, synced_tip.as_ref(), force_full)
    })
    .await
    .map_err(join_error)??;

    let _guard = locks::one(list).await;
    let store = Arc::clone(state.checkpointer());
    let initial_tip = initial.tip.clone();
    let newer = tokio::task::spawn_blocking(move || {
        store.read_items_for_repair(list, Some(&initial_tip), false)
    })
    .await
    .map_err(join_error)??;
    let mut snapshot = merge_repair_snapshots(initial, newer);
    if snapshot.tip != tip {
        let current = read_list_record(state, list).await?;
        let metadata_moved = record.as_ref().map_or_else(
            || {
                row.as_ref()
                    .is_none_or(|row| !list_record_matches(row, &current))
            },
            |before| !list_record_metadata_matches(before, &current),
        );
        if metadata_moved {
            let store = Arc::clone(state.checkpointer());
            snapshot =
                tokio::task::spawn_blocking(move || store.read_items_for_repair(list, None, true))
                    .await
                    .map_err(join_error)??;
            resolved = resolved_for_repair(
                state,
                current.site,
                current.content_type,
                broken_types,
                broken_columns,
            )
            .await?;
        }
        record = Some(current);
    }
    let metadata_changed = record.as_ref().is_some_and(|record| {
        row.as_ref()
            .is_none_or(|row| !list_record_matches(row, record))
    });
    let row = match (metadata_changed, record.as_ref(), row) {
        (true, Some(record), _) => state.db().insert_list(record).await?,
        (_, _, Some(row)) => row,
        _ => return Err(AccessError::NotFound.into()),
    };
    let structure_needed = schema_changed
        || original_row.is_none()
        || row.structure_pending
        || !list_state.tables_present
        || metadata_changed;
    let (repaired_map, tables_created) = if structure_needed {
        let (finished, map, tables_created, applied_refill) =
            tables::apply_structure_for_repair(state, list).await?;
        if !finished {
            return Err(ListError::Unavailable);
        }
        if applied_refill > refill_generation {
            refill_generation = applied_refill;
        }
        (map, tables_created)
    } else {
        (None, false)
    };
    let tip_text = snapshot.tip.to_string();
    let item_ids = snapshot
        .items
        .iter()
        .map(|item| item.item.id)
        .collect::<Vec<_>>();
    let versions = if snapshot.scope == ListRepairScope::Full {
        state.db().list_item_versions(list).await?
    } else {
        state.db().list_item_versions_for(list, &item_ids).await?
    };
    let changed = snapshot
        .items
        .iter()
        .filter(|item| {
            item_needs_rewrite(
                versions.get(&item.item.id).map(String::as_str),
                &item.version.revision.to_string(),
                tables_created,
                refill_generation.is_some(),
            )
        })
        .collect::<Vec<_>>();
    let mut repairs = Vec::with_capacity(changed.len());
    if !changed.is_empty() {
        let map = match repaired_map {
            Some(map) => map,
            None => state.db().list_map(list).await?,
        };
        // A replaced column that is still being copied is stored from the column it replaces.
        let active = state.db().active_migrations(list).await?;
        let serving;
        let resolved = if resolved.replaced.is_empty() && resolved.root.groups.is_empty() {
            &resolved
        } else {
            let columns = state
                .db()
                .columns(Some(row.site))
                .await?
                .into_iter()
                .map(|column| (column.record.id, column.record))
                .collect::<HashMap<_, _>>();
            serving = tables::serving_type(&resolved, &map, &active, &columns);
            &serving
        };
        for item in changed {
            // A bin action records its time and actor in the item's `modified` stamp, the same
            // instant Task 10 mirrors into `modified_at`/`modified_by`, so the row is rebuilt
            // from the item file alone.
            let rows = rows_for_record(resolved, &map, &item.item, &active)?;
            repairs.push(ListItemRepair {
                version: item.version.revision.to_string(),
                rows,
                deleted_at: item.item.deleted.as_ref().map(|stamp| stamp.at.clone()),
                bin_stage: item.item.bin_stage.map(i16::from),
            });
        }
    }
    let keep = (snapshot.scope == ListRepairScope::Full).then_some(item_ids.as_slice());
    let removed = state
        .db()
        .repair_list_items(
            list,
            &repairs,
            &snapshot.removed,
            keep,
            &tip_text,
            refill_generation,
        )
        .await?;
    let rewritten = repairs
        .len()
        .saturating_add(usize::try_from(removed).unwrap_or(usize::MAX));
    tables::list_repair_succeeded(list);
    if rewritten > 0 {
        // Git holds the shown text the items were saved with (D220): lookups in the rebuilt rows
        // are brought up to date by the worker.
        if let Err(error) = state.db().queue_shown_jobs_for_lookups_in(list).await {
            eprintln!(
                "sharecraft-server: shown text of list {list} not queued after repair: {error}"
            );
        }
    }
    if refill_generation.is_some() {
        // The refill is done: rules that waited for it (required or unique on a column that was
        // added) can start now. Best effort; the next structure run plans them anyway.
        if let Err(error) = tables::apply_structure(state, list).await {
            eprintln!("sharecraft-server: list {list} was not planned after its refill: {error}");
        }
    }
    Ok(RepairResult {
        compared: true,
        rewritten,
    })
}

fn merge_repair_snapshots(
    before: ListRepairSnapshot,
    after: ListRepairSnapshot,
) -> ListRepairSnapshot {
    if after.scope == ListRepairScope::Full {
        return after;
    }
    let scope = before.scope;
    let mut items = before
        .items
        .into_iter()
        .map(|item| (item.item.id, item))
        .collect::<HashMap<_, _>>();
    let mut removed = before.removed.into_iter().collect::<HashSet<_>>();
    for item in after.items {
        removed.remove(&item.item.id);
        items.insert(item.item.id, item);
    }
    for item in after.removed {
        items.remove(&item);
        removed.insert(item);
    }
    let mut items = items.into_values().collect::<Vec<_>>();
    items.sort_by_key(|item| item.item.id);
    let mut removed = removed.into_iter().collect::<Vec<_>>();
    removed.sort_unstable();
    ListRepairSnapshot {
        scope,
        items,
        removed,
        tip: after.tip,
    }
}

fn force_full_item_read(
    schema_changed: bool,
    original_row_missing: bool,
    tables_present: bool,
    structure_pending: bool,
    metadata_changed: bool,
    refill_columns: bool,
) -> bool {
    schema_changed
        || original_row_missing
        || !tables_present
        || structure_pending
        || metadata_changed
        || refill_columns
}

fn item_needs_rewrite(
    existing: Option<&str>,
    revision: &str,
    tables_created: bool,
    refill_columns: bool,
) -> bool {
    tables_created || refill_columns || existing != Some(revision)
}

fn list_record_matches(row: &records::ListRow, record: &ListRecord) -> bool {
    row.id == record.id
        && row.site == record.site
        && row.content_type == record.content_type
        && row.database == record.database
}

fn list_record_metadata_matches(before: &ListRecord, after: &ListRecord) -> bool {
    before.id == after.id
        && before.site == after.site
        && before.content_type == after.content_type
        && before.database == after.database
}

fn repair_metadata(
    row: Option<&records::ListRow>,
    record: Option<&ListRecord>,
) -> Result<(Uuid, Uuid), ListError> {
    record
        .map(|record| (record.site, record.content_type))
        .or_else(|| row.map(|row| (row.site, row.content_type)))
        .ok_or_else(|| AccessError::NotFound.into())
}

async fn read_list_record(state: &AppState, list: Uuid) -> Result<ListRecord, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.read_list_record(list))
        .await
        .map_err(join_error)??
        .ok_or_else(|| AccessError::NotFound.into())
}

async fn resolved_for_repair(
    state: &AppState,
    site: Uuid,
    content_type: Uuid,
    broken_types: &HashSet<Uuid>,
    broken_columns: &HashSet<Uuid>,
) -> Result<super::ResolvedType, ListError> {
    let mut types = state
        .db()
        .types(Some(site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect::<HashMap<_, _>>();
    let mut columns = state
        .db()
        .columns(Some(site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect::<HashMap<_, _>>();
    types.retain(|id, _| !broken_types.contains(id));
    columns.retain(|id, _| !broken_columns.contains(id));
    resolve(content_type, &types, &columns).map_err(ListError::from)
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
            replaced: Vec::new(),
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

    #[test]
    fn unavailable_list_with_present_tables_keeps_incremental_read() {
        assert!(!force_full_item_read(
            false, false, true, false, false, false
        ));
    }

    #[test]
    fn a_created_table_rewrites_an_item_even_when_its_version_matches() {
        assert!(item_needs_rewrite(Some("same"), "same", true, false));
        assert!(!item_needs_rewrite(Some("same"), "same", false, false));
    }

    #[test]
    fn a_column_refill_reads_and_rewrites_matching_items() {
        assert!(force_full_item_read(false, false, true, false, false, true));
        assert!(item_needs_rewrite(Some("same"), "same", false, true));
    }
}
