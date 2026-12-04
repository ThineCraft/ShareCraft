//! Bringing each list's generated PostgreSQL tables in line with its resolved content type.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use records::{Applied, ColumnMap, GroupMap, ListMap, NewEvent, StructureStep, pg_type};
use serde_json::json;
use uuid::Uuid;

use super::{ListError, ResolvedField, ResolvedGroup, ResolvedType};
use crate::AppState;

const STRUCTURE_PASSES_PER_RUN: usize = 5;
const REPAIR_RETRY_BASE: Duration = Duration::from_secs(60);
const REPAIR_RETRY_CAP: Duration = Duration::from_secs(60 * 60);

struct RepairRetryFailure {
    attempts: u32,
    retry_at: Instant,
}

#[derive(Default)]
struct RepairRetryBackoff {
    failures: HashMap<Uuid, RepairRetryFailure>,
}

impl RepairRetryBackoff {
    fn ready(&self, list: Uuid, now: Instant) -> bool {
        self.failures
            .get(&list)
            .is_none_or(|failure| now >= failure.retry_at)
    }

    fn failed(&mut self, list: Uuid, now: Instant) {
        let attempts = self
            .failures
            .get(&list)
            .map_or(1, |failure| failure.attempts.saturating_add(1));
        self.failures.insert(
            list,
            RepairRetryFailure {
                attempts,
                retry_at: now + repair_retry_delay(attempts),
            },
        );
    }

    fn succeeded(&mut self, list: Uuid) {
        self.failures.remove(&list);
    }
}

fn repair_retry_delay(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(6);
    REPAIR_RETRY_BASE
        .checked_mul(1_u32 << exponent)
        .unwrap_or(REPAIR_RETRY_CAP)
        .min(REPAIR_RETRY_CAP)
}

fn repair_retry_backoff() -> &'static Mutex<RepairRetryBackoff> {
    static BACKOFF: OnceLock<Mutex<RepairRetryBackoff>> = OnceLock::new();
    BACKOFF.get_or_init(|| Mutex::new(RepairRetryBackoff::default()))
}

fn repair_retry_ready(list: Uuid, now: Instant) -> bool {
    repair_retry_backoff()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ready(list, now)
}

fn record_repair_failure(list: Uuid, now: Instant) {
    let mut backoff = repair_retry_backoff()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    backoff.failed(list, now);
}

/// Resets sweep retry pacing after any successful repair path.
pub(super) fn list_repair_succeeded(list: Uuid) {
    repair_retry_backoff()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .succeeded(list);
}

struct StructurePasses {
    generation: i64,
    remaining: usize,
}

impl StructurePasses {
    fn new(generation: i64) -> Self {
        Self {
            generation,
            remaining: STRUCTURE_PASSES_PER_RUN,
        }
    }

    fn next_generation(&mut self) -> Option<i64> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        Some(self.generation)
    }

    fn applied(&mut self, applied: Applied) -> Option<bool> {
        match applied {
            Applied::Done => Some(true),
            Applied::Pending => Some(false),
            Applied::Changed { generation } => {
                self.generation = generation;
                None
            }
        }
    }
}

struct DesiredField<'a> {
    field: &'a ResolvedField,
    group: Option<Uuid>,
}

struct PlannedGroups {
    steps: Vec<StructureStep>,
    /// Relationship indexes, applied only after every table, column and mapping step.
    indexes: Vec<StructureStep>,
    maps: HashMap<Uuid, GroupMap>,
    desired: HashSet<Uuid>,
    /// Group tables this plan creates, whose indexes need not be built concurrently.
    created: HashSet<i32>,
    next_group: i32,
}

impl PlannedGroups {
    fn new(next_group: i32) -> Self {
        Self {
            steps: Vec::new(),
            indexes: Vec::new(),
            maps: HashMap::new(),
            desired: HashSet::new(),
            created: HashSet::new(),
            next_group,
        }
    }

    /// Whether an index on the item table (`None`) or a group table may hold rows already, so
    /// must be built concurrently. A table this plan creates is empty until the list is storable.
    fn concurrently(&self, map: &ListMap, group_no: Option<i32>) -> bool {
        match group_no {
            None => map.item_exists,
            Some(group_no) => !self.created.contains(&group_no),
        }
    }

    fn visit(
        &mut self,
        group: &ResolvedGroup,
        parent: Option<Uuid>,
        map: &ListMap,
    ) -> Result<(), ListError> {
        self.desired.insert(group.id);
        let physical_parent = parent;
        let group_map = if let Some(existing) = map.groups.get(&group.id) {
            if existing.repeating != group.repeating {
                return Err(ListError::KindChange);
            }
            existing.clone()
        } else {
            let group_no = group.repeating.then(|| {
                let number = self.next_group;
                self.next_group += 1;
                number
            });
            let new_map = GroupMap {
                group: group.id,
                parent_group: physical_parent,
                repeating: group.repeating,
                group_no,
                item_indexed: false,
                parent_indexed: false,
            };
            if let Some(group_no) = group_no {
                self.created.insert(group_no);
                self.steps
                    .push(StructureStep::add_group(map.table_no, new_map.clone()));
            } else {
                self.steps
                    .push(StructureStep::record_group(new_map.clone()));
            }
            new_map
        };
        if let Some(group_no) = group_map.group_no {
            let concurrently = self.concurrently(map, Some(group_no));
            if !group_map.item_indexed {
                self.indexes.push(StructureStep::CreateGroupIndex {
                    table_no: map.table_no,
                    group_no,
                    parent: false,
                    concurrently,
                });
            }
            if !group_map.parent_indexed {
                self.indexes.push(StructureStep::CreateGroupIndex {
                    table_no: map.table_no,
                    group_no,
                    parent: true,
                    concurrently,
                });
            }
        }
        let child_parent = if group.repeating {
            Some(group.id)
        } else {
            parent
        };
        self.maps.insert(group.id, group_map);
        for child in &group.groups {
            self.visit(child, child_parent, map)?;
        }
        Ok(())
    }
}

fn desired_fields<'a>(
    group: &'a ResolvedGroup,
    parent: Option<Uuid>,
    fields: &mut Vec<DesiredField<'a>>,
) {
    fields.extend(group.fields.iter().map(|field| DesiredField {
        field,
        group: parent,
    }));
    for child in &group.groups {
        let child_parent = if child.repeating {
            Some(child.id)
        } else {
            parent
        };
        desired_fields(child, child_parent, fields);
    }
}

fn group_number(group: Option<Uuid>, groups: &HashMap<Uuid, GroupMap>) -> Option<i32> {
    group
        .and_then(|id| groups.get(&id))
        .and_then(|map| map.group_no)
}

fn index_steps(
    table_no: i32,
    group_no: Option<i32>,
    map: &ColumnMap,
    field: &ResolvedField,
    concurrently: bool,
) -> Vec<StructureStep> {
    let wanted = field.uses.unique || field.uses.indexed;
    let wanted_unique = field.uses.unique;
    let changed = map.indexed && (!wanted || map.unique != wanted_unique);
    let mut steps = Vec::with_capacity(3);
    if changed {
        for unique in [false, true] {
            steps.push(StructureStep::DropIndex {
                table_no,
                group_no,
                column: map.column,
                column_no: map.column_no,
                unique,
                concurrently,
            });
        }
    }
    if wanted && (!map.indexed || map.unique != wanted_unique) {
        steps.push(StructureStep::CreateIndex {
            table_no,
            group_no,
            column: map.column,
            column_no: map.column_no,
            unique: wanted_unique,
            concurrently,
        });
    }
    steps
}

/// Plans the generated DDL and mapping changes needed to match a resolved content type.
///
/// Every table, column and mapping step comes before any index step. An index on a table that
/// may already hold rows is built concurrently, which waits for older transactions anywhere in
/// the database, so it may time out and leave the list pending; ordering the indexes last means
/// such a timeout never holds back the tables and mapping rows that let the list store items.
/// An index on a table this plan creates is built plainly instead: the table is still empty, and
/// a plain build waits only for that table's own lock, so creating a list or adding a repeating
/// group never waits on other people's transactions.
pub fn plan_structure(
    resolved: &ResolvedType,
    map: &ListMap,
) -> Result<Vec<StructureStep>, ListError> {
    let mut steps = Vec::new();
    if !map.item_exists {
        steps.push(StructureStep::create_item_table(map.table_no));
    }

    let mut groups = PlannedGroups::new(map.next_group);
    for group in &resolved.root.groups {
        groups.visit(group, None, map)?;
    }
    steps.append(&mut groups.steps);

    let mut wanted_fields = Vec::new();
    desired_fields(&resolved.root, None, &mut wanted_fields);
    let desired_columns: HashSet<Uuid> = wanted_fields
        .iter()
        .map(|wanted| wanted.field.column.id)
        .collect();

    let mut drops: Vec<_> = map
        .columns
        .values()
        .filter(|column| {
            !desired_columns.contains(&column.column)
                || wanted_fields.iter().any(|wanted| {
                    wanted.field.column.id == column.column && wanted.group != column.group
                })
        })
        .cloned()
        .collect();
    drops.sort_by_key(|column| column.column_no);
    for column in drops {
        steps.push(StructureStep::DropColumn {
            table_no: map.table_no,
            group_no: group_number(column.group, &map.groups),
            map: column,
        });
    }

    let moved: HashSet<Uuid> = wanted_fields
        .iter()
        .filter_map(|wanted| {
            map.columns
                .get(&wanted.field.column.id)
                .filter(|existing| existing.group != wanted.group)
                .map(|_| wanted.field.column.id)
        })
        .collect();
    let mut indexes = std::mem::take(&mut groups.indexes);
    let mut next_column = map.next_column;
    for wanted in wanted_fields {
        let existing = map.columns.get(&wanted.field.column.id);
        if existing.is_none() || moved.contains(&wanted.field.column.id) {
            let (data_type, shown) = pg_type(&wanted.field.column.kind);
            let column = ColumnMap {
                column: wanted.field.column.id,
                group: wanted.group,
                column_no: next_column,
                pg_type: data_type.into(),
                indexed: false,
                unique: false,
            };
            next_column += 1;
            let group_no = group_number(wanted.group, &groups.maps);
            steps.push(StructureStep::add_column(
                map.table_no,
                group_no,
                column.clone(),
                shown,
            ));
            let concurrently = groups.concurrently(map, group_no);
            indexes.extend(index_steps(
                map.table_no,
                group_no,
                &column,
                wanted.field,
                concurrently,
            ));
        } else if let Some(existing) = existing {
            let group_no = group_number(wanted.group, &groups.maps);
            let concurrently = groups.concurrently(map, group_no);
            indexes.extend(index_steps(
                map.table_no,
                group_no,
                existing,
                wanted.field,
                concurrently,
            ));
        }
    }

    let mut removed_groups: Vec<_> = map
        .groups
        .values()
        .filter(|group| !groups.desired.contains(&group.group))
        .cloned()
        .collect();
    removed_groups.sort_by_key(|group| std::cmp::Reverse(group.group_no.unwrap_or_default()));
    for group in removed_groups {
        steps.push(StructureStep::DropGroup {
            table_no: map.table_no,
            map: group,
        });
    }
    steps.append(&mut indexes);
    Ok(steps)
}

/// Applies one list's resolved content type to its generated PostgreSQL tables.
///
/// Returns `false` when the list remains pending after a lock timeout, advisory-lock contention,
/// or five generations arriving within the same run.
///
/// A purged list is never given tables: it is handed to the purge instead, and `true` means
/// its tables are gone. A purge that lands during the run stops it, still pending, so the sweep
/// finishes the purge.
pub async fn apply_structure(state: &AppState, list: Uuid) -> Result<bool, ListError> {
    apply_structure_for_repair(state, list)
        .await
        .map(|(finished, _, _, _)| finished)
}

/// Applies one list's structure and returns its resulting mapping for an immediate repair.
///
/// The returned mapping is derived from the applied plan, avoiding a second `list_map` read.
/// It is absent when the list was purged or the structure remains pending. The final boolean says
/// whether this run created an item or repeating-group table, so repair can refill every row.
/// The optional generation identifies newly added columns that also require a full refill.
pub async fn apply_structure_for_repair(
    state: &AppState,
    list: Uuid,
) -> Result<(bool, Option<ListMap>, bool, Option<i64>), ListError> {
    let db = state.db();
    if let Some(finished) = db.retry_list_purge(list).await? {
        return Ok((finished, None, false, None));
    }
    db.list(list).await?.ok_or(ListError::Unavailable)?;
    let result = db
        .with_list_structure_lock(list, |generation| async move {
            let mut passes = StructurePasses::new(generation);
            let mut tables_created = false;
            let mut refill_generation = None;
            while let Some(generation) = passes.next_generation() {
                if purged(state, list).await? {
                    return Ok((false, None, tables_created, refill_generation));
                }
                let (map, steps) = current_plan(state, list).await?;
                let should_record = map.structure_pending || !steps.is_empty();
                let applied = db.apply_steps(list, generation, &steps).await?;
                if applied != Applied::Pending && needs_column_refill(&steps) {
                    refill_generation = Some(generation);
                }
                if applied != Applied::Pending && steps.iter().any(|step| step.counts().2 > 0) {
                    tables_created = true;
                }
                if should_record && applied != Applied::Pending {
                    let (columns_added, columns_dropped, tables_added, tables_dropped) = steps
                        .iter()
                        .map(StructureStep::counts)
                        .fold((0, 0, 0, 0), |sum, counts| {
                            (
                                sum.0 + counts.0,
                                sum.1 + counts.1,
                                sum.2 + counts.2,
                                sum.3 + counts.3,
                            )
                        });
                    db.append_event(&NewEvent {
                        kind: "list.structure.changed",
                        actor: None,
                        subject: None,
                        document: None,
                        node: Some(NodeId(list)),
                        detail: json!({
                            "list": list,
                            "columns_added": columns_added,
                            "columns_dropped": columns_dropped,
                            "tables_added": tables_added,
                            "tables_dropped": tables_dropped,
                        }),
                    })
                    .await?;
                }
                if let Some(finished) = passes.applied(applied) {
                    let map = finished.then(|| map_after_steps(map, &steps));
                    return Ok((finished, map, tables_created, refill_generation));
                }
            }
            Ok((false, None, tables_created, refill_generation))
        })
        .await?;
    result.unwrap_or(Ok((false, None, false, None)))
}

fn needs_column_refill(steps: &[StructureStep]) -> bool {
    !steps
        .iter()
        .any(|step| matches!(step, StructureStep::CreateItemTable { .. }))
        && steps
            .iter()
            .any(|step| matches!(step, StructureStep::AddColumn { .. }))
}

fn map_after_steps(mut map: ListMap, steps: &[StructureStep]) -> ListMap {
    for step in steps {
        match step {
            StructureStep::CreateItemTable { .. } => map.item_exists = true,
            StructureStep::AddGroup { map: added, .. }
            | StructureStep::RecordGroup { map: added } => {
                if let Some(number) = added.group_no {
                    map.next_group = map.next_group.max(number.saturating_add(1));
                }
                map.groups.insert(added.group, added.clone());
            }
            StructureStep::AddColumn { map: added, .. } => {
                map.next_column = map.next_column.max(added.column_no.saturating_add(1));
                map.columns.insert(added.column, added.clone());
            }
            StructureStep::CreateIndex { column, unique, .. } => {
                if let Some(mapped) = map.columns.get_mut(column) {
                    mapped.indexed = true;
                    mapped.unique = *unique;
                }
            }
            StructureStep::DropIndex { column, .. } => {
                if let Some(mapped) = map.columns.get_mut(column) {
                    mapped.indexed = false;
                    mapped.unique = false;
                }
            }
            StructureStep::CreateGroupIndex {
                group_no, parent, ..
            } => {
                if let Some(mapped) = map
                    .groups
                    .values_mut()
                    .find(|mapped| mapped.group_no == Some(*group_no))
                {
                    if *parent {
                        mapped.parent_indexed = true;
                    } else {
                        mapped.item_indexed = true;
                    }
                }
            }
            StructureStep::DropColumn { map: dropped, .. } => {
                map.columns.remove(&dropped.column);
            }
            StructureStep::DropGroup { map: dropped, .. } => {
                map.groups.remove(&dropped.group);
            }
        }
    }
    map.structure_pending = false;
    map
}

/// Whether the list's node has been purged from the bin.
async fn purged(state: &AppState, list: Uuid) -> Result<bool, ListError> {
    Ok(state.db().list_purged(list).await?)
}

/// The list's current mapping and the steps that would bring it in line with its type.
async fn current_plan(
    state: &AppState,
    list: Uuid,
) -> Result<(ListMap, Vec<StructureStep>), ListError> {
    let db = state.db();
    let list_row = db.list(list).await?.ok_or(ListError::Unavailable)?;
    let types = db
        .types(Some(list_row.site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect::<HashMap<_, _>>();
    let columns = db
        .columns(Some(list_row.site))
        .await?
        .into_iter()
        .map(|row| (row.record.id, row.record))
        .collect::<HashMap<_, _>>();
    let resolved = super::resolve(list_row.content_type, &types, &columns)?;
    db.reset_structure_for_missing_item_table(list, list_row.table_no)
        .await?;
    db.forget_missing_group_tables(list).await?;
    let map = db.list_map(list).await?;
    let steps = plan_structure(&resolved, &map)?;
    Ok((map, steps))
}

/// Whether the list's generated tables and mapping rows hold every field of its type, so it
/// can store items. Only index steps may still be outstanding.
pub async fn storable(state: &AppState, list: Uuid) -> Result<bool, ListError> {
    let (_, steps) = current_plan(state, list).await?;
    Ok(steps.iter().all(StructureStep::index))
}

/// Whether a write may use the list's generated tables.
///
/// Missing tables mark the list unavailable before planning can forget their mappings, ensuring
/// the authoritative repair sweep refills data instead of a structure-only retry making empties.
pub async fn storable_for_write(state: &AppState, list: Uuid) -> Result<bool, ListError> {
    let present = state
        .db()
        .list_repair_state(list)
        .await?
        .is_some_and(|repair| repair.tables_present);
    if !present {
        state.db().mark_list_unavailable(list).await?;
        return Ok(false);
    }
    storable(state, list).await
}

/// How many times a new list's structure is tried before its creation is reported unavailable.
const NEW_LIST_ATTEMPTS: usize = 10;
/// The pause between those tries, while another structure run for the list finishes.
const NEW_LIST_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Applies a newly created list's structure until it can store items.
///
/// Index creation may stay pending for the retry sweep; tables and mapping rows may not. When
/// another run holds the list's structure lock, or a table step times out, the structure is
/// tried again a bounded number of times.
///
/// # Errors
/// Returns `Unavailable` when the list still cannot store items after every try, or the error
/// from planning or applying its structure.
pub async fn apply_new_list(state: &AppState, list: Uuid) -> Result<(), ListError> {
    for attempt in 0..NEW_LIST_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(NEW_LIST_RETRY_DELAY).await;
        }
        if apply_structure(state, list).await? || storable(state, list).await? {
            return Ok(());
        }
    }
    Err(ListError::Unavailable)
}

/// Applies a changed type to direct and derived lists, one list at a time.
pub async fn apply_to_lists(state: &AppState, type_id: Uuid) -> Result<(), ListError> {
    let lists = state.db().lists_affected_by_type(type_id).await?;
    let mut first_error = None;
    for list in lists {
        match apply_structure(state, list).await {
            Ok(_) => {
                let repair = state
                    .db()
                    .list_repair_state(list)
                    .await?
                    .is_some_and(|state| {
                        state.row.is_some_and(|row| row.unavailable)
                            || state.refill_generation.is_some()
                    });
                if repair {
                    let state = state.clone();
                    tokio::spawn(async move {
                        if let Err(error) = super::reconcile::repair_list(&state, list).await {
                            eprintln!(
                                "sharecraft-server: list {list} repair after structure change failed: {error}"
                            );
                        }
                    });
                }
            }
            Err(error) => {
                eprintln!("sharecraft-server: list {list} structure could not be applied: {error}");
                if let Err(mark_error) = state.db().mark_list_structure_pending(list).await {
                    eprintln!(
                        "sharecraft-server: list {list} could not be marked pending: {mark_error}"
                    );
                }
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Retries up to ten lists whose structure, unavailable mirror, or column refill is pending.
pub async fn retry_pending(state: &AppState) -> usize {
    let lists = match state.db().pending_list_work().await {
        Ok(lists) => lists,
        Err(error) => {
            eprintln!("sharecraft-server: pending list structures could not be read: {error}");
            return 0;
        }
    };
    let mut finished = 0;
    for (list, repair_needed) in lists {
        if repair_needed {
            if !repair_retry_ready(list, Instant::now()) {
                continue;
            }
            match super::reconcile::repair_list(state, list).await {
                Ok(_) => finished += 1,
                Err(error) => {
                    record_repair_failure(list, Instant::now());
                    eprintln!("sharecraft-server: list {list} repair failed: {error}");
                }
            }
            continue;
        }
        // A purged list is handed to its purge by `apply_structure`.
        match apply_structure(state, list).await {
            Ok(true) => finished += 1,
            Ok(false) => {}
            Err(error) => {
                eprintln!("sharecraft-server: list {list} structure retry failed: {error}");
            }
        }
    }
    finished
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use std::collections::HashMap;

    use records::{Applied, ColumnMap, GroupMap, ListMap, StructureStep};
    use revisions::{Author, ColumnKind, ColumnRecord, FieldUse, Level, Stamp};
    use uuid::Uuid;

    use super::{RepairRetryBackoff, StructurePasses, map_after_steps, plan_structure};
    use crate::lists::{ListError, ResolvedField, ResolvedGroup, ResolvedType};

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    fn field(value: u128, kind: ColumnKind) -> ResolvedField {
        let column = id(value);
        ResolvedField {
            column: ColumnRecord {
                schema: 1,
                id: column,
                level: Level::Org,
                name: format!("Field {value}"),
                description: String::new(),
                group: String::new(),
                kind,
                created: Stamp {
                    at: "2026-12-03T12:00:00Z".into(),
                    by: Author {
                        id: id(900).to_string(),
                        name: "Ann Tester".into(),
                    },
                },
                changed: None,
            },
            uses: FieldUse {
                column,
                required: false,
                hidden: false,
                default: None,
                read_only: false,
                indexed: false,
                unique: false,
            },
        }
    }

    fn text(value: u128) -> ResolvedField {
        field(
            value,
            ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        )
    }

    fn group(
        value: u128,
        repeating: bool,
        fields: Vec<ResolvedField>,
        groups: Vec<ResolvedGroup>,
    ) -> ResolvedGroup {
        ResolvedGroup {
            id: id(value),
            name: format!("Group {value}"),
            repeating,
            fields,
            groups,
        }
    }

    fn resolved(fields: Vec<ResolvedField>, groups: Vec<ResolvedGroup>) -> ResolvedType {
        ResolvedType {
            id: id(1),
            version: 1,
            chain: vec![(id(1), 1)],
            root: group(1, false, fields, groups),
        }
    }

    fn empty_map() -> ListMap {
        ListMap {
            list: id(2),
            table_no: 17,
            next_column: 1,
            next_group: 1,
            structure_pending: false,
            item_exists: false,
            columns: HashMap::new(),
            groups: HashMap::new(),
        }
    }

    #[test]
    fn request_during_run_is_picked_up_on_the_next_pass() {
        let mut passes = StructurePasses::new(1);

        assert_eq!(passes.next_generation(), Some(1));
        assert_eq!(passes.applied(Applied::Changed { generation: 2 }), None);
        assert_eq!(passes.next_generation(), Some(2));
        assert_eq!(passes.applied(Applied::Done), Some(true));
    }

    #[test]
    fn repeated_changes_stop_after_five_passes_and_stay_pending() {
        let mut passes = StructurePasses::new(1);

        for generation in 1..=5 {
            assert_eq!(passes.next_generation(), Some(generation));
            assert_eq!(
                passes.applied(Applied::Changed {
                    generation: generation + 1,
                }),
                None
            );
        }
        assert_eq!(passes.next_generation(), None);
    }

    #[test]
    fn plan_for_new_list_creates_everything() {
        let person = field(
            11,
            ColumnKind::Person {
                multiple: false,
                groups: false,
            },
        );
        let lines = group(20, true, vec![text(12)], Vec::new());

        let steps =
            plan_structure(&resolved(vec![person], vec![lines]), &empty_map()).expect("valid plan");

        assert!(matches!(
            steps[0],
            StructureStep::CreateItemTable { table_no: 17 }
        ));
        assert!(steps.iter().any(|step| matches!(
            step,
            StructureStep::AddGroup { map, .. } if map.group == id(20) && map.group_no == Some(1)
        )));
        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(step, StructureStep::AddColumn { .. }))
                .count(),
            2
        );
        assert!(steps.iter().filter_map(StructureStep::sql).any(|sql| {
            sql == "alter table lt_17 add column c_1 uuid, add column c_1_shown text"
        }));
    }

    #[test]
    fn applied_plan_yields_the_write_map_without_a_second_read() {
        let desired = resolved(
            vec![text(11)],
            vec![group(20, true, vec![text(12)], Vec::new())],
        );
        let original = empty_map();
        let steps = plan_structure(&desired, &original).expect("valid plan");

        let mapped = map_after_steps(original, &steps);

        assert!(mapped.item_exists);
        assert_eq!(mapped.columns.len(), 2);
        assert_eq!(
            mapped.groups.get(&id(20)).and_then(|map| map.group_no),
            Some(1)
        );
        assert_eq!(mapped.next_column, 3);
        assert_eq!(mapped.next_group, 2);
        assert!(!mapped.structure_pending);
    }

    #[test]
    fn plan_puts_every_index_after_tables_columns_and_mappings() {
        let mut indexed = text(11);
        indexed.uses.indexed = true;
        let mut unique = text(13);
        unique.uses.unique = true;
        let lines = group(20, true, vec![unique, text(14)], Vec::new());

        let steps = plan_structure(
            &resolved(vec![indexed, text(12)], vec![lines]),
            &empty_map(),
        )
        .expect("valid plan");

        let first_index = steps
            .iter()
            .position(StructureStep::index)
            .expect("plan has index steps");
        assert_eq!(
            steps.iter().filter(|step| step.index()).count(),
            4,
            "two field indexes and two relationship indexes"
        );
        assert!(
            steps[first_index..].iter().all(StructureStep::index),
            "a table, column or mapping step follows an index step: {steps:?}"
        );
        assert!(
            !steps.iter().any(StructureStep::concurrent),
            "a new list's tables are empty, so none of its indexes waits on other transactions"
        );
        assert_eq!(
            steps[..first_index]
                .iter()
                .filter(|step| matches!(step, StructureStep::AddColumn { .. }))
                .count(),
            4
        );
    }

    #[test]
    fn indexes_on_existing_tables_are_concurrent_and_on_new_tables_plain() {
        let mut map = empty_map();
        map.item_exists = true;
        map.next_group = 2;
        map.groups.insert(
            id(20),
            GroupMap {
                group: id(20),
                parent_group: None,
                repeating: true,
                group_no: Some(1),
                item_indexed: true,
                parent_indexed: false,
            },
        );
        let mut indexed = text(11);
        indexed.uses.indexed = true;
        let mut new_indexed = text(13);
        new_indexed.uses.indexed = true;
        let existing = group(20, true, vec![text(12)], Vec::new());
        let added = group(30, true, vec![new_indexed], Vec::new());

        let steps = plan_structure(&resolved(vec![indexed], vec![existing, added]), &map)
            .expect("valid plan");

        let concurrently = |wanted: &StructureStep| {
            steps
                .iter()
                .find(|step| {
                    let mut step = (*step).clone();
                    if let StructureStep::CreateIndex { concurrently, .. }
                    | StructureStep::CreateGroupIndex { concurrently, .. } = &mut step
                    {
                        *concurrently = false;
                    }
                    step == *wanted
                })
                .unwrap_or_else(|| panic!("{wanted:?} is planned: {steps:?}"))
                .concurrent()
        };
        let field_index =
            |column: u128, group_no: Option<i32>, column_no: i32| StructureStep::CreateIndex {
                table_no: 17,
                group_no,
                column: id(column),
                column_no,
                unique: false,
                concurrently: false,
            };
        let group_index = |group_no: i32, parent: bool| StructureStep::CreateGroupIndex {
            table_no: 17,
            group_no,
            parent,
            concurrently: false,
        };
        assert!(
            concurrently(&field_index(11, None, 1)),
            "existing item table"
        );
        assert!(concurrently(&group_index(1, true)), "existing group table");
        assert!(!concurrently(&group_index(2, false)), "new group table");
        assert!(!concurrently(&group_index(2, true)), "new group table");
        assert!(
            !concurrently(&field_index(13, Some(2), 3)),
            "new group table"
        );
    }

    #[test]
    fn plan_adds_only_whats_missing() {
        let mut map = empty_map();
        map.item_exists = true;
        map.next_column = 2;
        map.columns.insert(
            id(10),
            ColumnMap {
                column: id(10),
                group: None,
                column_no: 1,
                pg_type: "text".into(),
                indexed: false,
                unique: false,
            },
        );

        let steps = plan_structure(&resolved(vec![text(10), text(11)], Vec::new()), &map)
            .expect("valid plan");

        assert_eq!(steps.len(), 1);
        assert!(matches!(
            &steps[0],
            StructureStep::AddColumn { map, .. }
                if map.column == id(11) && map.column_no == 2
        ));
    }

    #[test]
    fn plan_drops_generated_indexes_when_the_use_relaxes() {
        let mut map = empty_map();
        map.item_exists = true;
        map.next_column = 3;
        map.columns.insert(
            id(10),
            ColumnMap {
                column: id(10),
                group: None,
                column_no: 1,
                pg_type: "text".into(),
                indexed: true,
                unique: true,
            },
        );
        map.columns.insert(
            id(11),
            ColumnMap {
                column: id(11),
                group: None,
                column_no: 2,
                pg_type: "text".into(),
                indexed: true,
                unique: false,
            },
        );

        let steps = plan_structure(&resolved(vec![text(10), text(11)], Vec::new()), &map)
            .expect("valid plan");

        for column_no in [1, 2] {
            for unique in [false, true] {
                assert!(steps.iter().any(|step| matches!(
                    step,
                    StructureStep::DropIndex {
                        table_no: 17,
                        column_no: actual_column,
                        unique: actual_unique,
                        concurrently: true,
                        ..
                    } if *actual_column == column_no && *actual_unique == unique
                )));
            }
        }
        assert!(
            steps
                .iter()
                .all(|step| !matches!(step, StructureStep::CreateIndex { .. }))
        );
    }

    #[test]
    fn plan_drops_removed_field_and_group() {
        let mut map = empty_map();
        map.item_exists = true;
        map.columns.insert(
            id(10),
            ColumnMap {
                column: id(10),
                group: Some(id(20)),
                column_no: 1,
                pg_type: "text".into(),
                indexed: false,
                unique: false,
            },
        );
        map.groups.insert(
            id(20),
            GroupMap {
                group: id(20),
                parent_group: None,
                repeating: true,
                group_no: Some(1),
                item_indexed: true,
                parent_indexed: true,
            },
        );

        let steps = plan_structure(&resolved(Vec::new(), Vec::new()), &map).expect("valid plan");

        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(step, StructureStep::DropColumn { .. }))
                .count(),
            1
        );
        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(step, StructureStep::DropGroup { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn single_group_fields_live_in_parent_table() {
        let nested_single = group(40, false, vec![text(14)], Vec::new());
        let repeating = group(30, true, vec![text(13)], vec![nested_single]);
        let single = group(20, false, vec![text(12)], vec![repeating]);

        let steps = plan_structure(&resolved(vec![text(11)], vec![single]), &empty_map())
            .expect("valid plan");
        let destinations: HashMap<Uuid, Option<Uuid>> = steps
            .iter()
            .filter_map(|step| match step {
                StructureStep::AddColumn { map, .. } => Some((map.column, map.group)),
                _ => None,
            })
            .collect();

        assert_eq!(destinations[&id(11)], None);
        assert_eq!(destinations[&id(12)], None);
        assert_eq!(destinations[&id(13)], Some(id(30)));
        assert_eq!(destinations[&id(14)], Some(id(30)));
    }

    #[test]
    fn plan_rejects_changed_group_repeating_flag_without_partial_steps() {
        let mut map = empty_map();
        map.item_exists = true;
        map.groups.insert(
            id(20),
            GroupMap {
                group: id(20),
                parent_group: None,
                repeating: false,
                group_no: None,
                item_indexed: false,
                parent_indexed: false,
            },
        );
        let changed = group(20, true, vec![text(12)], Vec::new());

        let result = plan_structure(&resolved(Vec::new(), vec![changed]), &map);

        assert!(matches!(result, Err(ListError::KindChange)));
    }

    #[test]
    fn unavailable_repair_failures_back_off_and_reset_after_success() {
        let list = id(91);
        let start = std::time::Instant::now();
        let mut backoff = RepairRetryBackoff::default();
        let expected = [60, 120, 240, 480, 960, 1_920, 3_600, 3_600];

        for seconds in expected {
            backoff.failed(list, start);
            assert!(!backoff.ready(list, start));
            assert!(!backoff.ready(list, start + std::time::Duration::from_secs(seconds - 1)));
            assert!(backoff.ready(list, start + std::time::Duration::from_secs(seconds)));
        }

        backoff.succeeded(list);
        assert!(backoff.ready(list, start));
        backoff.failed(list, start);
        assert!(backoff.ready(list, start + std::time::Duration::from_secs(60)));
    }
}
