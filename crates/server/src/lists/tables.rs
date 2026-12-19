//! Bringing each list's generated PostgreSQL tables in line with its resolved content type.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use records::{
    ActiveMigration, Applied, ColumnMap, FlipField, FlipSpec, GroupMap, ListMap, Location,
    MigrationState, NewEvent, RuleKind, StructureStep, needs_column_refill, pg_type,
};
use revisions::ColumnRecord;
use serde_json::json;
use table_core::convert::{ConvertRule, compose};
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

/// The steps that bring the rules of an existing item-table column in line with its use, and
/// whether a unique index has to wait for the flagging to finish.
///
/// A rule newly wanted starts a scan of the column (`FlagRule`) unless one is running or the rule
/// was applied before; a rule no longer wanted is cleared (`ClearRule`) when it was applied or
/// left anything behind (a scan running or stopped). A column that is itself being copied into a
/// replacement waits.
fn rule_steps(
    map: &ListMap,
    active: &[ActiveMigration],
    field: &ResolvedField,
    existing: &ColumnMap,
) -> (Vec<StructureStep>, bool) {
    let column = field.column.id;
    if active
        .iter()
        .any(|migration| migration.kind == "column" && migration.old_id == column)
        || flipping(active, column)
    {
        return (Vec::new(), field.uses.unique && !existing.unique);
    }
    let on = |migration: &ActiveMigration, rule| {
        migration.old_id == column && migration.rule_kind() == Some(rule)
    };
    let running = |rule| {
        active.iter().any(|migration| {
            on(migration, rule)
                && matches!(
                    migration.state,
                    MigrationState::Copying | MigrationState::Indexing
                )
        })
    };
    // A column has one unfinished rule migration at a time: the other rule waits its turn, and
    // is planned again when the first finishes.
    let other_running = |rule| {
        active.iter().any(|migration| {
            migration.old_id == column
                && migration.rule_kind().is_some_and(|other| other != rule)
                && matches!(
                    migration.state,
                    MigrationState::Copying | MigrationState::Indexing
                )
        })
    };
    let applied = |rule| map.rules.contains(&(column, rule));
    let left_over = |rule| active.iter().any(|migration| on(migration, rule));
    let flag = |rule| StructureStep::FlagRule {
        table_no: map.table_no,
        column,
        physical: format!("c_{}", existing.column_no),
        rule,
    };
    let clear = |rule| StructureStep::ClearRule {
        table_no: map.table_no,
        column,
        rule,
    };
    let mut steps = Vec::new();
    let mut starts = Vec::new();
    if field.uses.required {
        if !applied(RuleKind::Required)
            && !running(RuleKind::Required)
            && !other_running(RuleKind::Required)
        {
            starts.push(flag(RuleKind::Required));
        }
    } else if applied(RuleKind::Required) || left_over(RuleKind::Required) {
        steps.push(clear(RuleKind::Required));
    }
    let mut unique_waits = false;
    if field.uses.unique {
        if !existing.unique {
            unique_waits = true;
            if !running(RuleKind::Unique) && !other_running(RuleKind::Unique) {
                starts.push(flag(RuleKind::Unique));
            }
        }
    } else if applied(RuleKind::Unique) || left_over(RuleKind::Unique) {
        steps.push(clear(RuleKind::Unique));
    }
    // One start per column and plan; the other follows when this one is done. None while rows
    // are still to be refilled from Git: a scan would judge values that are about to arrive. The
    // repair that does the refill plans again when it is done.
    if !map.refill_pending {
        steps.extend(starts.into_iter().take(1));
    }
    (steps, unique_waits)
}

/// A group at the item level that the type has made repeating (or single) while the list still has
/// it the other way round.
struct WantedFlip {
    group: Uuid,
    to_repeating: bool,
    fields: Vec<ResolvedField>,
}

/// The type with each group that is to be flipped as the list has it now, and the flips wanted.
///
/// Only a group directly under the item, with no groups of its own, is flipped (anything else is
/// left as the type has it, and planning refuses it). Until the flip switches, the list is served
/// and planned as it was: the group keeps its table, or its place in the item table.
fn without_flips(resolved: &ResolvedType, map: &ListMap) -> (ResolvedType, Vec<WantedFlip>) {
    let mut adjusted = resolved.clone();
    let mut flips = Vec::new();
    for group in &mut adjusted.root.groups {
        let Some(existing) = map.groups.get(&group.id) else {
            continue;
        };
        if existing.repeating != group.repeating && group.groups.is_empty() {
            flips.push(WantedFlip {
                group: group.id,
                to_repeating: group.repeating,
                fields: group.fields.clone(),
            });
            group.repeating = existing.repeating;
        }
    }
    (adjusted, flips)
}

/// Whether a group migration that has not ended moves this column.
fn flipping(active: &[ActiveMigration], column: Uuid) -> bool {
    active.iter().any(|migration| {
        migration.error.as_deref() != Some(super::migrate::ABANDONED)
            && migration
                .flip()
                .is_some_and(|spec| spec.fields.iter().any(|field| field.column == column))
    })
}

/// What the plan does for a wanted column that has no mapping.
enum Placement {
    /// Start copying `old` into it.
    Start { old: Uuid, rule: ConvertRule },
    /// A migration it depends on is still running; nothing yet.
    Wait,
}

/// Where an unmapped column's values come from while its list still runs on older columns.
enum Origin {
    /// A mapped column that this column replaces (through any number of replacements), with the
    /// rule from it, and no migration yet from it.
    Mapped(Uuid, ConvertRule),
    /// A mapped column whose values are being copied into this column (or into one it replaces):
    /// the list is served from it until the switch.
    Migrating(Uuid),
    /// Nothing mapped to read from: the column is simply new.
    Fresh,
}

fn origin(
    column: Uuid,
    resolved: &ResolvedType,
    map: &ListMap,
    active: &[ActiveMigration],
) -> Origin {
    let mut current = column;
    let mut rule: Option<ConvertRule> = None;
    for _ in 0..=resolved.replaced.len() {
        if let Some(migration) = active
            .iter()
            .find(|migration| migration.new_id == current && migration.kind == "column")
        {
            return Origin::Migrating(migration.old_id);
        }
        let Some(replacement) = resolved
            .replaced
            .iter()
            .rev()
            .find(|replacement| replacement.new == current)
        else {
            return Origin::Fresh;
        };
        rule = match rule {
            None => Some(replacement.rule.clone()),
            Some(next) => match compose(&replacement.rule, &next) {
                Ok(rule) => Some(rule),
                Err(_) => return Origin::Fresh,
            },
        };
        current = replacement.old;
        if map.columns.contains_key(&current) {
            return match rule {
                Some(_)
                    if active.iter().any(|migration| {
                        migration.old_id == current && migration.kind == "column"
                    }) =>
                {
                    Origin::Migrating(current)
                }
                Some(rule) => Origin::Mapped(current, rule),
                None => Origin::Fresh,
            };
        }
    }
    Origin::Fresh
}

/// The type a list is served with while its columns are being migrated: the place of each
/// replacing column that is not switched to yet shows the column it replaces, with the replacing
/// column's use settings. Forms, views and saves therefore keep using the old column until the
/// switch. A type without such a place is returned as it is.
///
/// `columns` holds every column definition, because a replaced column is no longer in the type.
#[must_use]
pub fn serving_type(
    resolved: &ResolvedType,
    map: &ListMap,
    active: &[ActiveMigration],
    columns: &HashMap<Uuid, ColumnRecord>,
) -> ResolvedType {
    let mut serving = resolved.clone();
    if !resolved.replaced.is_empty() {
        serve_group(&mut serving.root, resolved, map, active, columns);
    }
    // A group the type has made repeating (or single) is served as the list has it until the
    // flip switches.
    for group in &mut serving.root.groups {
        if let Some(existing) = map.groups.get(&group.id)
            && existing.repeating != group.repeating
            && group.groups.is_empty()
        {
            group.repeating = existing.repeating;
        }
    }
    // A field the type has moved into or out of a repeating group is served where the list has it.
    drop(without_moves(&mut serving, map));
    serving
}

fn serve_group(
    group: &mut ResolvedGroup,
    resolved: &ResolvedType,
    map: &ListMap,
    active: &[ActiveMigration],
    columns: &HashMap<Uuid, ColumnRecord>,
) {
    for field in &mut group.fields {
        if map.columns.contains_key(&field.column.id) {
            continue;
        }
        // A replacement not started yet (its list waits for its turn in a job) is served from the
        // old column too: the new one has no physical column until the migration starts.
        let (Origin::Migrating(old) | Origin::Mapped(old, _)) =
            origin(field.column.id, resolved, map, active)
        else {
            continue;
        };
        if let Some(column) = columns.get(&old) {
            field.column = column.clone();
            field.uses.column = old;
        }
    }
    for child in &mut group.groups {
        serve_group(child, resolved, map, active, columns);
    }
}

/// Plans the generated DDL and mapping changes needed to match a resolved content type.
///
/// A column that replaces a mapped column in the item table does not drop and add: it starts a
/// migration, which copies the values converted (see [`StructureStep::StartMigration`]). The old
/// column stays mapped and wanted while a migration from it is unfinished, and a replacement that
/// builds on a column still being migrated waits for it. A replacement in a repeating group's
/// table keeps the plain path: the old column is dropped, the new one added and refilled from Git.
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
    active: &[ActiveMigration],
) -> Result<Vec<StructureStep>, ListError> {
    let mut steps = Vec::new();
    if !map.item_exists {
        steps.push(StructureStep::create_item_table(map.table_no));
    }

    // A group to be switched between single and repeating is planned as the list has it; the
    // switch itself is a migration, started below.
    let (mut adjusted, flips) = without_flips(resolved, map);
    // The same for a field the type has moved into or out of a repeating group.
    let moves = without_moves(&mut adjusted, map);
    let resolved = &adjusted;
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

    // What each unmapped wanted column does: start a migration from a mapped column, wait for one
    // already running, or (absent) be added plainly.
    // An abandoned migration (its columns left the type) no longer holds its old column.
    let mut migrating: HashSet<Uuid> = active
        .iter()
        .filter(|migration| {
            migration.kind == "column"
                && migration.error.as_deref() != Some(super::migrate::ABANDONED)
        })
        .map(|migration| migration.old_id)
        .collect();
    let mut placements: HashMap<Uuid, Placement> = HashMap::new();
    for wanted in &wanted_fields {
        let column = wanted.field.column.id;
        if map.columns.contains_key(&column) {
            continue;
        }
        match origin(column, resolved, map, active) {
            Origin::Migrating(_) => {
                placements.insert(column, Placement::Wait);
            }
            Origin::Mapped(old, rule) => {
                let in_item_table = wanted.group.is_none()
                    && map
                        .columns
                        .get(&old)
                        .is_some_and(|mapped| mapped.group.is_none());
                if in_item_table {
                    migrating.insert(old);
                    placements.insert(column, Placement::Start { old, rule });
                }
            }
            Origin::Fresh => {}
        }
    }

    let mut drops: Vec<_> = map
        .columns
        .values()
        .filter(|column| {
            !migrating.contains(&column.column)
                && (!desired_columns.contains(&column.column)
                    || wanted_fields.iter().any(|wanted| {
                        wanted.field.column.id == column.column && wanted.group != column.group
                    }))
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
        match placements.remove(&wanted.field.column.id) {
            Some(Placement::Wait) => continue,
            Some(Placement::Start { old, rule }) => {
                let Some(source) = map.columns.get(&old) else {
                    continue;
                };
                let (data_type, shown) = pg_type(&wanted.field.column.kind);
                steps.push(StructureStep::StartMigration {
                    list: map.list,
                    old,
                    new: wanted.field.column.id,
                    rule,
                    source: Location {
                        table_no: map.table_no,
                        column_no: source.column_no,
                        group: source.group,
                    },
                    target_column_no: next_column,
                    pg_type: data_type.into(),
                    shown,
                    group: wanted.group,
                });
                next_column += 1;
                continue;
            }
            None => {}
        }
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
            // A rule on a column that already holds items is applied to them by a migration, in
            // the item table only: it flags what breaks the rule. A unique index waits for that.
            let (rules, unique_waits) = if wanted.group.is_none() && existing.group.is_none() {
                rule_steps(map, active, wanted.field, existing)
            } else {
                (Vec::new(), false)
            };
            let mut field = wanted.field.clone();
            if unique_waits {
                field.uses.unique = false;
                field.uses.indexed = wanted.field.uses.indexed || existing.indexed;
            }
            indexes.extend(index_steps(
                map.table_no,
                group_no,
                existing,
                &field,
                concurrently,
            ));
            indexes.extend(rules);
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
    let mut next_group = groups.next_group;
    for flip in flips {
        if let Some(step) = start_flip(&flip, map, active, &mut next_column, &mut next_group) {
            steps.push(step);
        }
    }
    steps.extend(start_moves(&moves, map, active, &mut next_column));
    steps.append(&mut indexes);
    Ok(steps)
}

/// The step that starts a flip, once every field of the group is where the list has the group now
/// and none is being copied elsewhere. A flip already running (or failed, which keeps the list as
/// it was until the job is retried) is left alone, and one that is not ready yet is planned again
/// when the fields it waits for are in place.
fn start_flip(
    flip: &WantedFlip,
    map: &ListMap,
    active: &[ActiveMigration],
    next_column: &mut i32,
    next_group: &mut i32,
) -> Option<StructureStep> {
    // An abandoned flip (the type asked for the other way again) no longer holds its group.
    if active.iter().any(|migration| {
        migration.kind == "group"
            && migration.old_id == flip.group
            && migration.error.as_deref() != Some(super::migrate::ABANDONED)
    }) {
        return None;
    }
    let now = map.groups.get(&flip.group)?;
    let mut mapped = Vec::with_capacity(flip.fields.len());
    for field in &flip.fields {
        let column = map.columns.get(&field.column.id)?;
        let place = now.repeating.then_some(flip.group);
        if column.group != place
            || active.iter().any(|migration| {
                migration.kind == "column"
                    && (migration.old_id == field.column.id || migration.new_id == field.column.id)
            })
        {
            return None;
        }
        mapped.push(column);
    }
    let group_no = if flip.to_repeating {
        let number = *next_group;
        *next_group += 1;
        number
    } else {
        now.group_no?
    };
    let mut fields = Vec::with_capacity(mapped.len());
    for (column, field) in mapped.into_iter().zip(&flip.fields) {
        let (data_type, shown) = pg_type(&field.column.kind);
        fields.push(FlipField {
            column: field.column.id,
            from: column.column_no,
            to: *next_column,
            pg_type: data_type.into(),
            shown,
        });
        *next_column += 1;
    }
    Some(StructureStep::StartGroupFlip {
        list: map.list,
        table_no: map.table_no,
        group: flip.group,
        spec: FlipSpec {
            to_repeating: flip.to_repeating,
            group_no,
            fields,
            started: String::new(),
            moved: false,
        },
    })
}

/// A field the type has moved between the item level and a repeating group while the list still
/// has it at the other place.
struct WantedMove {
    /// The repeating group the field goes into, or comes out of.
    group: Uuid,
    /// Whether the field goes into the group (false: out to the item level).
    into_group: bool,
    field: ResolvedField,
}

/// The repeating group a field is stored in: the nearest repeating group around it, `None` for
/// the item table.
fn collect_places(
    group: &ResolvedGroup,
    place: Option<Uuid>,
    found: &mut Vec<(Uuid, Option<Uuid>)>,
) {
    found.extend(group.fields.iter().map(|field| (field.column.id, place)));
    for child in &group.groups {
        let inside = if child.repeating {
            Some(child.id)
        } else {
            place
        };
        collect_places(child, inside, found);
    }
}

/// Takes the field of `column` out of the group or the groups inside it.
fn take_field(group: &mut ResolvedGroup, column: Uuid) -> Option<ResolvedField> {
    if let Some(index) = group
        .fields
        .iter()
        .position(|field| field.column.id == column)
    {
        return Some(group.fields.remove(index));
    }
    group
        .groups
        .iter_mut()
        .find_map(|child| take_field(child, column))
}

/// Puts every field the type has moved between the item level and a repeating group back where the
/// list has it now, and returns the moves wanted. Only a group directly under the item, with no
/// groups of its own, takes part (a move anywhere else is refused when the type is saved). Until a
/// move switches, the list is served and planned as it was: the field keeps its column.
fn without_moves(resolved: &mut ResolvedType, map: &ListMap) -> Vec<WantedMove> {
    let mut places = Vec::new();
    collect_places(&resolved.root, None, &mut places);
    let mut moves = Vec::new();
    for (column, wanted) in places {
        let Some(existing) = map.columns.get(&column) else {
            continue;
        };
        if existing.group == wanted || existing.group.is_some() == wanted.is_some() {
            continue;
        }
        let Some(group) = existing.group.or(wanted) else {
            continue;
        };
        if !resolved
            .root
            .groups
            .iter()
            .any(|top| top.id == group && top.repeating && top.groups.is_empty())
        {
            continue;
        }
        let Some(field) = take_field(&mut resolved.root, column) else {
            continue;
        };
        moves.push(WantedMove {
            group,
            into_group: wanted.is_some(),
            field: field.clone(),
        });
        match existing.group {
            None => resolved.root.fields.push(field),
            Some(old) => {
                if let Some(top) = resolved.root.groups.iter_mut().find(|top| top.id == old) {
                    top.fields.push(field);
                }
            }
        }
    }
    moves
}

/// The steps that start the moves wanted, one group at a time and one direction at a time, once
/// the group is repeating in the list and none of the fields is being converted. A group with an
/// unfinished flip or move (or a failed one, which keeps the list as it was until the job is
/// retried) is left alone, and its other moves are planned again when it ends.
fn start_moves(
    moves: &[WantedMove],
    map: &ListMap,
    active: &[ActiveMigration],
    next_column: &mut i32,
) -> Vec<StructureStep> {
    let mut steps = Vec::new();
    let mut started = HashSet::new();
    for first in moves {
        if started.contains(&first.group)
            || active.iter().any(|migration| {
                migration.kind == "group"
                    && migration.old_id == first.group
                    && migration.error.as_deref() != Some(super::migrate::ABANDONED)
            })
        {
            continue;
        }
        let Some(group_no) = map
            .groups
            .get(&first.group)
            .filter(|mapped| mapped.repeating)
            .and_then(|mapped| mapped.group_no)
        else {
            continue;
        };
        let mut fields = Vec::new();
        for wanted in moves
            .iter()
            .filter(|wanted| wanted.group == first.group && wanted.into_group == first.into_group)
        {
            let column = wanted.field.column.id;
            if active.iter().any(|migration| {
                migration.kind == "column"
                    && (migration.old_id == column || migration.new_id == column)
            }) {
                continue;
            }
            let Some(existing) = map.columns.get(&column) else {
                continue;
            };
            let (data_type, shown) = pg_type(&wanted.field.column.kind);
            fields.push(FlipField {
                column,
                from: existing.column_no,
                to: *next_column,
                pg_type: data_type.into(),
                shown,
            });
            *next_column += 1;
        }
        if fields.is_empty() {
            continue;
        }
        started.insert(first.group);
        steps.push(StructureStep::StartGroupFlip {
            list: map.list,
            table_no: map.table_no,
            group: first.group,
            spec: FlipSpec {
                to_repeating: first.into_group,
                group_no,
                fields,
                started: String::new(),
                moved: true,
            },
        });
    }
    steps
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
        if finished {
            state.lists_cache().invalidate_list(list).await;
        }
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
                    // A group flip waits for its fields to be in place: when this pass put them
                    // there, the next one starts the flip.
                    if finished
                        && !steps.is_empty()
                        && current_plan(state, list)
                            .await?
                            .1
                            .iter()
                            .any(|step| matches!(step, StructureStep::StartGroupFlip { .. }))
                    {
                        continue;
                    }
                    let map = finished.then(|| map_after_steps(map, &steps));
                    return Ok((finished, map, tables_created, refill_generation));
                }
            }
            Ok((false, None, tables_created, refill_generation))
        })
        .await?;
    result.unwrap_or(Ok((false, None, false, None)))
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
            StructureStep::StartMigration {
                target_column_no, ..
            } => {
                // The new column is not mapped until the switch.
                map.next_column = map.next_column.max(target_column_no.saturating_add(1));
            }
            StructureStep::StartGroupFlip { spec, .. } => {
                // The new places are not mapped until the switch; only their numbers are spent.
                if let Some(highest) = spec.fields.iter().map(|field| field.to).max() {
                    map.next_column = map.next_column.max(highest.saturating_add(1));
                }
                if spec.to_repeating {
                    map.next_group = map.next_group.max(spec.group_no.saturating_add(1));
                }
            }
            // A started rule is applied when its scan finishes, not before.
            StructureStep::FlagRule { .. } => {}
            StructureStep::ClearRule { column, rule, .. } => {
                map.rules.retain(|applied| *applied != (*column, *rule));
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
    let active = db.active_migrations(list).await?;
    let mut steps = plan_structure(&resolved, &map, &active)?;
    // A list that waits for its turn in a type update's job gets its additive and removal steps
    // at once; its conversions and rule scans start when the job claims it.
    if steps.iter().any(holds_for_turn) && db.list_waits_for_turn(list).await? {
        steps.retain(|step| !holds_for_turn(step));
    }
    Ok((map, steps))
}

/// Whether the step starts a conversion or a rule scan, which a job lets run one list at a time.
fn holds_for_turn(step: &StructureStep) -> bool {
    matches!(
        step,
        StructureStep::StartMigration { .. }
            | StructureStep::FlagRule { .. }
            | StructureStep::StartGroupFlip { .. }
    )
}

/// Whether the list still has a conversion or rule scan to start, or rows to refill before one
/// may. A job list is not done while it has.
pub(super) async fn starts_pending(state: &AppState, list: Uuid) -> Result<bool, ListError> {
    let (map, steps) = current_plan(state, list).await?;
    Ok(map.refill_pending || steps.iter().any(holds_for_turn))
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

    use records::{
        ActiveMigration, Applied, ColumnMap, GroupMap, ListMap, MigrationState, StructureStep,
        needs_column_refill,
    };
    use revisions::{Author, ColumnKind, ColumnRecord, FieldUse, Level, Stamp};
    use table_core::Replacement;
    use table_core::convert::ConvertRule;
    use uuid::Uuid;

    use super::{
        RepairRetryBackoff, StructurePasses, map_after_steps, plan_structure, serving_type,
    };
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
                replaced_by: None,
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
            replaced: Vec::new(),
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
            rules: Vec::new(),
            refill_pending: false,
            flips: Vec::new(),
            moves: Vec::new(),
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

        let steps = plan_structure(&resolved(vec![person], vec![lines]), &empty_map(), &[])
            .expect("valid plan");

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
        let steps = plan_structure(&desired, &original, &[]).expect("valid plan");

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
            &[],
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

        let steps = plan_structure(&resolved(vec![indexed], vec![existing, added]), &map, &[])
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

        let steps = plan_structure(&resolved(vec![text(10), text(11)], Vec::new()), &map, &[])
            .expect("valid plan");

        assert_eq!(steps.len(), 1);
        assert!(matches!(
            &steps[0],
            StructureStep::AddColumn { map, .. }
                if map.column == id(11) && map.column_no == 2
        ));
    }

    fn number(value: u128) -> ResolvedField {
        field(
            value,
            ColumnKind::Number {
                decimals: None,
                min: None,
                max: None,
            },
        )
    }

    fn text_to_number() -> ConvertRule {
        ConvertRule::Plain {
            from: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            to: ColumnKind::Number {
                decimals: None,
                min: None,
                max: None,
            },
        }
    }

    fn number_to_text() -> ConvertRule {
        ConvertRule::Plain {
            from: ColumnKind::Number {
                decimals: None,
                min: None,
                max: None,
            },
            to: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
        }
    }

    fn replacement(old: u128, new: u128, rule: ConvertRule) -> Replacement {
        Replacement {
            old: id(old),
            new: id(new),
            rule,
            version: 2,
        }
    }

    fn mapped(column: u128, column_no: i32, group: Option<u128>, pg_type: &str) -> ColumnMap {
        ColumnMap {
            column: id(column),
            group: group.map(id),
            column_no,
            pg_type: pg_type.into(),
            indexed: false,
            unique: false,
        }
    }

    /// A list whose item table holds `columns`.
    fn map_with(columns: Vec<ColumnMap>) -> ListMap {
        let mut map = empty_map();
        map.item_exists = true;
        map.next_column = columns
            .iter()
            .map(|column| column.column_no)
            .max()
            .unwrap_or(0)
            + 1;
        for column in columns {
            map.columns.insert(column.column, column);
        }
        map
    }

    fn migrating(old: u128, new: u128, target_column_no: i32) -> ActiveMigration {
        let location = |column_no: i32| {
            serde_json::json!({
                "table": "lt_17",
                "physical": format!("c_{column_no}"),
                "group_id": null,
            })
        };
        ActiveMigration {
            id: id(500),
            list_id: id(2),
            job_id: None,
            kind: "column".into(),
            old_id: id(old),
            new_id: id(new),
            rule: serde_json::to_value(text_to_number()).expect("rule"),
            source: location(1),
            target: location(target_column_no),
            state: MigrationState::Copying,
            last_id: None,
            copied: 0,
            unconverted: 0,
            total: 10,
            error: None,
        }
    }

    fn replacing(
        fields: Vec<ResolvedField>,
        groups: Vec<ResolvedGroup>,
        replaced: Vec<Replacement>,
    ) -> ResolvedType {
        ResolvedType {
            replaced,
            ..resolved(fields, groups)
        }
    }

    #[test]
    fn replacement_plans_a_migration_not_a_drop_and_add() {
        let map = map_with(vec![mapped(10, 1, None, "text")]);
        let wanted = replacing(
            vec![number(11)],
            Vec::new(),
            vec![replacement(10, 11, text_to_number())],
        );

        let steps = plan_structure(&wanted, &map, &[]).expect("valid plan");

        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(matches!(
            &steps[0],
            StructureStep::StartMigration {
                old, new, rule, source, target_column_no: 2, pg_type, shown: false, group: None, ..
            } if *old == id(10)
                && *new == id(11)
                && *rule == text_to_number()
                && source.column_no == 1
                && source.table_no == 17
                && pg_type == "numeric"
        ));
        assert!(!steps.iter().any(|step| matches!(
            step,
            StructureStep::DropColumn { .. } | StructureStep::AddColumn { .. }
        )));
        assert!(
            !needs_column_refill(&steps),
            "a migration copies; it does not refill from Git"
        );
        let after = map_after_steps(map, &steps);
        assert!(after.columns.contains_key(&id(10)) && !after.columns.contains_key(&id(11)));
        assert_eq!(after.next_column, 3);
    }

    #[test]
    fn replacement_on_a_new_list_is_a_plain_add() {
        let wanted = replacing(
            vec![number(11)],
            Vec::new(),
            vec![replacement(10, 11, text_to_number())],
        );

        let steps = plan_structure(&wanted, &empty_map(), &[]).expect("valid plan");

        assert!(steps.iter().any(
            |step| matches!(step, StructureStep::AddColumn { map, .. } if map.column == id(11))
        ));
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, StructureStep::StartMigration { .. }))
        );
    }

    #[test]
    fn second_replacement_waits_for_the_first() {
        // A (c_1) is being copied into B (c_2); the type now wants C in place of B.
        let map = map_with(vec![mapped(10, 1, None, "text")]);
        let active = [migrating(10, 11, 2)];
        let wanted = replacing(
            vec![text(12)],
            Vec::new(),
            vec![
                replacement(10, 11, text_to_number()),
                replacement(11, 12, number_to_text()),
            ],
        );

        let steps = plan_structure(&wanted, &map, &active).expect("valid plan");

        assert!(steps.is_empty(), "{steps:?}");
    }

    #[test]
    fn active_migration_keeps_old_column_wanted() {
        let map = map_with(vec![mapped(10, 1, None, "text")]);
        let active = [migrating(10, 11, 2)];
        let wanted = replacing(
            vec![number(11)],
            Vec::new(),
            vec![replacement(10, 11, text_to_number())],
        );

        let steps = plan_structure(&wanted, &map, &active).expect("valid plan");

        assert!(steps.is_empty(), "{steps:?}");
    }

    #[test]
    fn replacement_in_a_group_is_drop_add_and_refill() {
        let mut map = map_with(vec![mapped(10, 1, Some(20), "text")]);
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
        map.next_group = 2;
        let lines = group(20, true, vec![number(11)], Vec::new());
        let wanted = replacing(
            Vec::new(),
            vec![lines],
            vec![replacement(10, 11, text_to_number())],
        );

        let steps = plan_structure(&wanted, &map, &[]).expect("valid plan");

        assert!(steps.iter().any(
            |step| matches!(step, StructureStep::DropColumn { map, .. } if map.column == id(10))
        ));
        assert!(steps.iter().any(
            |step| matches!(step, StructureStep::AddColumn { map, group_no: Some(1), .. } if map.column == id(11))
        ));
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, StructureStep::StartMigration { .. }))
        );
        assert!(needs_column_refill(&steps));
    }

    #[test]
    fn serving_type_shows_the_old_column_in_the_new_ones_place() {
        let map = map_with(vec![mapped(10, 1, None, "text")]);
        let active = [migrating(10, 11, 2)];
        let old = text(10);
        let mut new = number(11);
        new.uses.required = true;
        let wanted = replacing(
            vec![new],
            Vec::new(),
            vec![replacement(10, 11, text_to_number())],
        );
        let columns = HashMap::from([(id(10), old.column.clone())]);

        let serving = serving_type(&wanted, &map, &active, &columns);

        let shown = &serving.root.fields[0];
        assert_eq!(shown.column.id, id(10));
        assert_eq!(shown.uses.column, id(10));
        assert!(shown.uses.required, "the new column's use settings stay");
        // Not started yet (the list waits for its turn in a job): the old column is still the
        // one the list stores. A switched column (mapped) is served as itself.
        assert_eq!(serving_type(&wanted, &map, &[], &columns), serving);
        let switched = map_with(vec![mapped(11, 2, None, "numeric")]);
        assert_eq!(serving_type(&wanted, &switched, &[], &columns), wanted);
    }

    #[test]
    fn serving_type_follows_a_waiting_replacement_to_the_old_column() {
        let map = map_with(vec![mapped(10, 1, None, "text")]);
        let active = [migrating(10, 11, 2)];
        let wanted = replacing(
            vec![text(12)],
            Vec::new(),
            vec![
                replacement(10, 11, text_to_number()),
                replacement(11, 12, number_to_text()),
            ],
        );
        let columns = HashMap::from([(id(10), text(10).column)]);

        let serving = serving_type(&wanted, &map, &active, &columns);

        assert_eq!(serving.root.fields[0].column.id, id(10));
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

        let steps = plan_structure(&resolved(vec![text(10), text(11)], Vec::new()), &map, &[])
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

        let steps =
            plan_structure(&resolved(Vec::new(), Vec::new()), &map, &[]).expect("valid plan");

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

        let steps = plan_structure(&resolved(vec![text(11)], vec![single]), &empty_map(), &[])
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
    fn plan_rejects_changed_repeating_flag_of_a_group_with_groups_without_partial_steps() {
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
        // Only a group without groups of its own is switched: this one is refused.
        let inner = group(21, false, vec![text(13)], Vec::new());
        let changed = group(20, true, vec![text(12)], vec![inner]);

        let result = plan_structure(&resolved(Vec::new(), vec![changed]), &map, &[]);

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
