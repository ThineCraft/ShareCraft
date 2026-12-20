//! A list's structure edits, and the check that tells what saving them would do.
//!
//! The check reads nothing it changes. It counts, by streaming the affected columns
//! `copy_batch` rows at a time (at most [`CHECK_LIMIT`] rows for the whole check, after which the
//! answer says it was not counted), the values a kind change cannot convert and the items a
//! newly required or unique field would flag. The counts cover every list the update of the
//! list's type would reach, the type's own lists and those of the types derived from it; the
//! sample items and their titles come only from lists the caller can see.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{AccessError, ListMap, NodeKind, Perms, RuleKind, ScanRow, User};
use revisions::{Author, ColumnKind, ColumnRecord, FieldUse, GroupDef, Level, TypeChange};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use table_core::convert::{Converted, convert, in_place, rule_for};
use uuid::Uuid;

use super::migrate::{has_shown, source_json};
use super::schema::{self, NewReplacement, SchemaSnapshot};
use super::{ListError, ResolvedGroup, ResolvedType};
use crate::AppState;
use crate::tree;

/// The most rows one count reads; past it the answer says the count is not complete.
pub const CHECK_LIMIT: u64 = 5_000_000;
/// How many sample items each count returns.
pub const SAMPLE_ITEMS: usize = 20;
/// The most edits one check takes.
const MAX_EDITS: usize = 200;

/// The sentence shown when "Update the type" is greyed out for an organisation type.
const ONLY_ADMIN: &str = "Only an administrator can change organisation types.";
/// The sentence shown when "Update the type" is greyed out for a site's type.
const NOT_THIS_SITE: &str = "You can't manage types on that site.";

/// Which column an added field uses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ColumnChoice {
    /// A column that is already in the gallery.
    Existing {
        /// The column.
        id: Uuid,
    },
    /// A column made with the edit.
    New {
        /// Display name.
        name: String,
        /// Explanatory text.
        description: String,
        /// Gallery group used to find the column.
        group: String,
        /// Value kind and settings.
        kind: ColumnKind,
    },
}

/// One change to a list's columns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "edit", rename_all = "snake_case")]
pub enum ListEdit {
    /// Adds a field to the item or to a group.
    AddField {
        /// The containing group, or the item when absent.
        #[serde(default)]
        under: Option<Uuid>,
        /// The column the field uses.
        column: ColumnChoice,
        /// How the field is used.
        uses: FieldUse,
    },
    /// Adds a group to the item or to another group.
    AddGroup {
        /// The containing group, or the item when absent.
        #[serde(default)]
        under: Option<Uuid>,
        /// The group to add.
        group: GroupDef,
    },
    /// Takes a field or a group out.
    Remove {
        /// The column or group.
        id: Uuid,
    },
    /// Changes how a field is used.
    ChangeUse {
        /// The column.
        column: Uuid,
        /// The new use.
        uses: FieldUse,
    },
    /// Changes the kind of a column; its values follow by the rule between the two kinds.
    ChangeKind {
        /// The column whose kind changes.
        column: Uuid,
        /// The new kind.
        kind: ColumnKind,
        /// The new column's name, when it is not the old one's.
        #[serde(default)]
        name: Option<String>,
        /// Between choice kinds, the new name of each renamed choice, or `null` for a removed one.
        #[serde(default)]
        choice_renames: BTreeMap<String, Option<String>>,
    },
    /// Makes a group repeating, or single.
    SetRepeating {
        /// The group.
        group: Uuid,
        /// Whether an item may hold several entries.
        repeating: bool,
    },
    /// Moves a column into a group, or out to the item.
    MoveField {
        /// The column.
        column: Uuid,
        /// The group it goes to, or the item when absent.
        #[serde(default)]
        to: Option<Uuid>,
    },
}

/// What the check asks about: the edits, made to the type as it was at `type_version`.
#[derive(Clone, Debug, Deserialize)]
pub struct CheckInput {
    /// The version of the list's type the edits were made against.
    pub type_version: u32,
    /// The edits.
    pub edits: Vec<ListEdit>,
}

/// One list a type update reaches.
struct Reach {
    list: Uuid,
    table_no: i32,
    content_type: Uuid,
    map: Arc<ListMap>,
    /// Whether the caller may see the list (its name, its items).
    visible: bool,
}

/// The lists a type update reaches, in running order: the type's own lists by name, then the
/// derived types' lists by name.
async fn reached(state: &AppState, type_id: Uuid) -> Result<Vec<Reach>, ListError> {
    let db = state.db();
    let mut found = Vec::new();
    for list in db.job_lists_for_type(type_id).await? {
        let Some(row) = db.list(list).await? else {
            continue;
        };
        let map = state.lists_cache().map(db, list).await?;
        found.push(Reach {
            list,
            table_no: row.table_no,
            content_type: row.content_type,
            map,
            visible: false,
        });
    }
    Ok(found)
}

async fn live_items(state: &AppState, reaches: &[Reach]) -> Result<u64, ListError> {
    let mut items = 0_u64;
    for reach in reaches {
        if reach.map.item_exists {
            items = items.saturating_add(state.db().item_count(&reach.map).await?);
        }
    }
    Ok(items)
}

/// How many lists an update of the type reaches and how many live items they hold.
///
/// # Errors
/// Returns a database failure.
pub async fn usage(state: &AppState, type_id: Uuid) -> Result<(u64, u64), ListError> {
    let reaches = reached(state, type_id).await?;
    let items = live_items(state, &reaches).await?;
    Ok((u64::try_from(reaches.len()).unwrap_or(u64::MAX), items))
}

/// Checks that `actor` may change the columns of the list, and reads the list.
async fn manage_list(
    state: &AppState,
    actor: &User,
    list: Uuid,
) -> Result<records::ListRow, ListError> {
    let (node, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    if node.kind != NodeKind::List {
        return Err(AccessError::NotFound.into());
    }
    tree::require(&access, Perms::MANAGE_SITE)?;
    state
        .db()
        .list(list)
        .await?
        .ok_or_else(|| AccessError::NotFound.into())
}

/// The name of a kind as it is stored: `text`, `currency`, `choice`, and so on.
fn kind_name(kind: &ColumnKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.get("kind").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// Refuses an edit that names something the type does not have, and the edits not built yet.
fn validate(
    resolved: &ResolvedType,
    schema: &SchemaSnapshot,
    edits: &[ListEdit],
) -> Result<(), ListError> {
    if edits.len() > MAX_EDITS {
        return Err(ListError::InvalidStructure {
            field: Uuid::nil(),
            reason: format!("more than {MAX_EDITS} edits"),
        });
    }
    // One kind change and one use change at most per column, and none for a column taken out.
    let removed: HashSet<Uuid> = edits
        .iter()
        .filter_map(|edit| match edit {
            ListEdit::Remove { id } => Some(*id),
            _ => None,
        })
        .collect();
    let (mut kinds, mut uses_changed) = (HashSet::new(), HashSet::new());
    for edit in edits {
        let (column, seen) = match edit {
            ListEdit::ChangeKind { column, .. } => (*column, &mut kinds),
            ListEdit::ChangeUse { column, .. } => (*column, &mut uses_changed),
            _ => continue,
        };
        if !seen.insert(column) || removed.contains(&column) {
            return Err(ListError::InvalidStructure {
                field: column,
                reason: "the column is changed twice, or changed and removed".into(),
            });
        }
    }
    let added: AddedGroups<'_> = edits
        .iter()
        .filter_map(|edit| match edit {
            ListEdit::AddGroup { under, group } => Some((group.id, (*under, group))),
            _ => None,
        })
        .collect();
    let mut moved = HashSet::new();
    let mut columns = HashSet::new();
    let mut groups = HashSet::new();
    let group_known =
        |id: Uuid, groups: &HashSet<Uuid>| resolved.group(id).is_some() || groups.contains(&id);
    for edit in edits {
        match edit {
            ListEdit::AddField {
                under,
                column,
                uses,
            } => {
                if under.is_some_and(|under| !group_known(under, &groups)) {
                    return Err(ListError::InvalidRequest);
                }
                let id = match column {
                    ColumnChoice::Existing { id } => {
                        if schema.column(*id).is_none() || resolved.field(*id).is_some() {
                            return Err(ListError::InvalidRequest);
                        }
                        if schema
                            .column(*id)
                            .is_some_and(|column| column.replaced_by.is_some())
                        {
                            return Err(ListError::InvalidStructure {
                                field: *id,
                                reason: "the column was replaced by another".into(),
                            });
                        }
                        *id
                    }
                    ColumnChoice::New { name, .. } => {
                        if name.trim().is_empty() {
                            return Err(ListError::InvalidRequest);
                        }
                        uses.column
                    }
                };
                if !columns.insert(id) {
                    return Err(ListError::InvalidRequest);
                }
            }
            ListEdit::AddGroup { under, group } => {
                if under.is_some_and(|under| !group_known(under, &groups))
                    || resolved.group(group.id).is_some()
                    || !groups.insert(group.id)
                {
                    return Err(ListError::InvalidRequest);
                }
            }
            ListEdit::Remove { id } => {
                let is_group = *id != resolved.root.id && resolved.group(*id).is_some();
                if resolved.field(*id).is_none() && !is_group {
                    return Err(ListError::InvalidRequest);
                }
            }
            ListEdit::ChangeUse { column, .. } => {
                if resolved.field(*column).is_none() && !columns.contains(column) {
                    return Err(ListError::InvalidRequest);
                }
            }
            ListEdit::ChangeKind { column, .. } => {
                if resolved.field(*column).is_none() {
                    return Err(ListError::InvalidRequest);
                }
            }
            ListEdit::SetRepeating { group, repeating } => {
                // A group the same edits add is switched where it is made.
                if groups.contains(group) {
                    continue;
                }
                let Some(known) = resolved
                    .group(*group)
                    .filter(|known| known.id != resolved.root.id)
                else {
                    return Err(ListError::InvalidRequest);
                };
                if known.repeating == *repeating {
                    return Err(ListError::InvalidRequest);
                }
                // Only a group directly under the item, with no groups of its own, is moved
                // between its table and the item table.
                let top = resolved
                    .root
                    .groups
                    .iter()
                    .any(|child| child.id == known.id);
                if !top || !known.groups.is_empty() {
                    return Err(ListError::KindChange);
                }
            }
            ListEdit::MoveField { column, to } => {
                if !moved.insert(*column) || removed.contains(column) || kinds.contains(column) {
                    return Err(ListError::InvalidStructure {
                        field: *column,
                        reason: "the column is moved twice, or moved and changed or removed".into(),
                    });
                }
                // A group the edits add is there to move into only after it is added.
                if to.is_some_and(|to| resolved.group(to).is_none() && !groups.contains(&to)) {
                    return Err(ListError::InvalidRequest);
                }
                move_kind(resolved, &added, *column, *to)?;
            }
        }
    }
    Ok(())
}

/// What a move does to the stored values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveKind {
    /// Nothing is stored anywhere else: only the type changes (a move within the item table, or
    /// within a repeating group's table).
    Metadata,
    /// The value goes from the item table into the repeating group's table.
    Into(Uuid),
    /// The value goes from the repeating group's table into the item table.
    Out(Uuid),
}

/// The groups the edits add: the group they are added under, and the group.
type AddedGroups<'a> = HashMap<Uuid, (Option<Uuid>, &'a GroupDef)>;

/// The table a group's fields are stored in, as the nearest repeating group around it (itself
/// when it repeats): `None` for the item table. The outer `None` says the group is not there.
fn container_place(
    group: &ResolvedGroup,
    target: Uuid,
    place: Option<Uuid>,
) -> Option<Option<Uuid>> {
    let here = if group.repeating {
        Some(group.id)
    } else {
        place
    };
    if group.id == target {
        return Some(here);
    }
    group
        .groups
        .iter()
        .find_map(|child| container_place(child, target, here))
}

/// What moving the column to the group `to` (the item when absent) does.
///
/// Only a move between the item itself and a repeating group directly under it that has no groups
/// of its own changes where values are stored and is built.
///
/// # Errors
/// Returns `InvalidRequest` for a column or group the type does not have, or a move to where the
/// column is already, and `KindChange` for a move between tables that is not built.
fn move_kind(
    resolved: &ResolvedType,
    added: &AddedGroups<'_>,
    column: Uuid,
    to: Option<Uuid>,
) -> Result<MoveKind, ListError> {
    let (_, from) = resolved.field(column).ok_or(ListError::InvalidRequest)?;
    let from_id = from.id;
    if from_id == to.unwrap_or(resolved.root.id) {
        return Err(ListError::InvalidRequest);
    }
    let from_place =
        container_place(&resolved.root, from_id, None).ok_or(ListError::InvalidRequest)?;
    let plain_top = |group: Uuid| {
        resolved
            .root
            .groups
            .iter()
            .any(|top| top.id == group && top.repeating && top.groups.is_empty())
    };
    // The place of the container the field goes to, and whether it is a plain repeating group
    // directly under the item.
    let (to_place, to_plain) = match to {
        None => (None, false),
        Some(group) => match container_place(&resolved.root, group, None) {
            Some(place) => (place, plain_top(group)),
            None => {
                let (under, definition) = added.get(&group).ok_or(ListError::InvalidRequest)?;
                // A group added inside another group is not known well enough here.
                if under.is_some() {
                    return Err(ListError::KindChange);
                }
                (
                    definition.repeating.then_some(group),
                    definition.repeating && definition.groups.is_empty(),
                )
            }
        },
    };
    if from_place == to_place {
        return Ok(MoveKind::Metadata);
    }
    match (from_place, to_place) {
        // The item table holds the item's own fields and those of single groups: one place.
        (None, Some(group)) if to_plain && to == Some(group) => Ok(MoveKind::Into(group)),
        (Some(group), None) if from_id == group && plain_top(group) => Ok(MoveKind::Out(group)),
        _ => Err(ListError::KindChange),
    }
}

/// The groups the edits make a field move into or out of, in the order of the edits.
fn moved_into_or_out_of(
    resolved: &ResolvedType,
    edits: &[ListEdit],
) -> Result<Vec<(Uuid, MoveKind)>, ListError> {
    let added: AddedGroups<'_> = edits
        .iter()
        .filter_map(|edit| match edit {
            ListEdit::AddGroup { under, group } => Some((group.id, (*under, group))),
            _ => None,
        })
        .collect();
    let mut found = Vec::new();
    for edit in edits {
        if let ListEdit::MoveField { column, to } = edit {
            found.push((*column, move_kind(resolved, &added, *column, *to)?));
        }
    }
    Ok(found)
}

/// Counts the rows a check may read.
struct Budget {
    /// Set when a count was cut short; every later count answers not-counted without reading.
    spent: bool,
    seen: u64,
    limit: u64,
}

/// Streams one column across the lists named by `targets` (an index into `reaches` and the
/// physical column's number, `None` for a column the list does not have yet, which reads as
/// empty), `copy_batch` rows at a time, handing each batch to `visit`. Stops at the budget and
/// says whether every row was read.
async fn stream<F>(
    state: &AppState,
    reaches: &[Reach],
    targets: &[(usize, Option<i32>)],
    shown: bool,
    budget: &mut Budget,
    mut visit: F,
) -> Result<bool, ListError>
where
    F: FnMut(usize, &[ScanRow]),
{
    let batch = u64::try_from(state.config().list_migration.copy_batch.max(1)).unwrap_or(u64::MAX);
    // A count that came after another was cut reads nothing: the budget is gone.
    if budget.spent {
        return Ok(false);
    }
    for &(index, column_no) in targets {
        let Some(reach) = reaches.get(index) else {
            continue;
        };
        if !reach.map.item_exists {
            continue;
        }
        let mut after = None;
        loop {
            // One row more than the budget allows tells there is more than it covers.
            let remaining = budget.limit.saturating_sub(budget.seen);
            let want = remaining.saturating_add(1).min(batch);
            let rows = state
                .db()
                .scan_column(
                    reach.table_no,
                    column_no,
                    shown,
                    after,
                    i64::try_from(want).unwrap_or(i64::MAX),
                )
                .await?;
            let Some(last) = rows.last().map(|row| row.id) else {
                break;
            };
            let got = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            if got > remaining {
                let keep = usize::try_from(remaining).unwrap_or(usize::MAX);
                visit(index, rows.get(..keep).unwrap_or_default());
                budget.spent = true;
                return Ok(false);
            }
            budget.seen = budget.seen.saturating_add(got);
            visit(index, &rows);
            if got < want {
                break;
            }
            after = Some(last);
        }
    }
    Ok(true)
}

/// One counted item: the list it is in, its id and the value that was counted.
type Hit = (usize, Uuid, Value);

/// A count and the first sample items, which only visible lists add to.
#[derive(Default)]
struct Hits {
    count: u64,
    sample: Vec<Hit>,
}

impl Hits {
    fn add(&mut self, reaches: &[Reach], index: usize, id: Uuid, value: Option<&Value>) {
        self.count = self.count.saturating_add(1);
        if self.sample.len() < SAMPLE_ITEMS && reaches.get(index).is_some_and(|reach| reach.visible)
        {
            self.sample
                .push((index, id, value.cloned().unwrap_or(Value::Null)));
        }
    }
}

/// The title of each sample item, from the first text column of its list's type.
async fn sample_json(
    state: &AppState,
    reaches: &[Reach],
    sample: &[Hit],
) -> Result<Vec<Value>, ListError> {
    let mut titles: HashMap<Uuid, String> = HashMap::new();
    let mut indexes: Vec<usize> = sample.iter().map(|(index, ..)| *index).collect();
    indexes.sort_unstable();
    indexes.dedup();
    for index in indexes {
        let Some(reach) = reaches.get(index) else {
            continue;
        };
        let resolved = schema::resolved(state, reach.content_type).await?;
        let Some(number) = title_number(&resolved, &reach.map) else {
            continue;
        };
        let ids: Vec<Uuid> = sample
            .iter()
            .filter(|(at, ..)| *at == index)
            .map(|(_, id, _)| *id)
            .collect();
        for (id, value) in state
            .db()
            .column_of_items(reach.table_no, number, &ids)
            .await?
        {
            if let Some(Value::String(title)) = value {
                titles.insert(id, title);
            }
        }
    }
    Ok(sample
        .iter()
        .map(|(index, id, value)| {
            json!({
                "item": id,
                "list": reaches.get(*index).map(|reach| reach.list),
                "title": titles.get(id).cloned().unwrap_or_default(),
                "value": value,
            })
        })
        .collect())
}

/// The physical column of the type's first text column, which names an item.
fn title_number(resolved: &ResolvedType, map: &ListMap) -> Option<i32> {
    let field = resolved
        .root
        .fields
        .iter()
        .find(|field| matches!(field.column.kind, ColumnKind::Text { .. }))?;
    let column = map.columns.get(&field.column.id)?;
    column.group.is_none().then_some(column.column_no)
}

/// The lists that hold a column in their item table, with its physical number. A list that does
/// not have it yet reads as `None` when `absent_is_empty`, and is left out otherwise. The flag
/// says whether a list keeps the column in a repeating group's table, which is not read.
fn targets_of(
    reaches: &[Reach],
    column: Uuid,
    absent_is_empty: bool,
) -> (Vec<(usize, Option<i32>)>, bool) {
    let mut targets = Vec::new();
    let mut skipped = false;
    for (index, reach) in reaches.iter().enumerate() {
        match reach.map.columns.get(&column) {
            Some(mapped) if mapped.group.is_some() => skipped = true,
            Some(mapped) => targets.push((index, Some(mapped.column_no))),
            None if absent_is_empty => targets.push((index, None)),
            None => {}
        }
    }
    (targets, skipped)
}

/// The values a kind change cannot convert.
async fn count_unconvertible(
    state: &AppState,
    reaches: &[Reach],
    column: Uuid,
    from: &ColumnKind,
    rule: &table_core::convert::ConvertRule,
    budget: &mut Budget,
) -> Result<(Hits, bool), ListError> {
    let (targets, skipped) = targets_of(reaches, column, false);
    let mut hits = Hits::default();
    let complete = stream(
        state,
        reaches,
        &targets,
        has_shown(from),
        budget,
        |index, rows| {
            for row in rows {
                let Some(old) = source_json(from, row.value.clone(), row.shown.clone()) else {
                    continue;
                };
                if matches!(convert(rule, &old), Converted::Unconvertible) {
                    hits.add(reaches, index, row.id, row.value.as_ref());
                }
            }
        },
    )
    .await?;
    Ok((hits, complete && !skipped))
}

fn is_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }
}

/// The items a newly required or unique field would flag.
async fn count_breaking(
    state: &AppState,
    reaches: &[Reach],
    column: Uuid,
    rule: RuleKind,
    budget: &mut Budget,
) -> Result<(Hits, bool), ListError> {
    let (targets, skipped) = targets_of(reaches, column, true);
    let mut hits = Hits::default();
    let complete = match rule {
        RuleKind::Required => {
            stream(state, reaches, &targets, false, budget, |index, rows| {
                for row in rows.iter().filter(|row| row.live) {
                    if is_empty(row.value.as_ref()) {
                        hits.add(reaches, index, row.id, None);
                    }
                }
            })
            .await?
        }
        RuleKind::Unique => {
            let mut lists = UniqueScan::default();
            let complete = stream(state, reaches, &targets, false, budget, |index, rows| {
                lists.visit(&mut hits, reaches, index, rows);
            })
            .await?;
            lists.finish(&mut hits, reaches);
            complete
        }
    };
    Ok((hits, complete && !skipped))
}

/// Finds, list by list, the items whose value another live item created earlier has too: the
/// ones a unique rule would flag. Items that are flagged already are left out, as the rule's own
/// scan leaves them.
#[derive(Default)]
struct UniqueScan {
    index: Option<usize>,
    /// Each value's earliest item: `(created, id)`.
    first: HashMap<u64, (i64, Uuid)>,
    /// The first sample items that lose to an earlier one, with their values.
    losers: BTreeMap<Uuid, Value>,
    lost: u64,
}

impl UniqueScan {
    fn visit(&mut self, hits: &mut Hits, reaches: &[Reach], index: usize, rows: &[ScanRow]) {
        if self.index != Some(index) {
            self.finish(hits, reaches);
            self.index = Some(index);
        }
        for row in rows.iter().filter(|row| row.live && !row.unconverted) {
            let Some(value) = row.value.as_ref() else {
                continue;
            };
            // A 64-bit hash stands for the value, so memory is 8 bytes of key per distinct value.
            // Two different values with one hash would be counted as duplicates: a preview may over-count
            // by that (about never at 64 bits), which is acceptable.
            let key = {
                let mut hasher = DefaultHasher::new();
                value.to_string().hash(&mut hasher);
                hasher.finish()
            };
            let mine = (row.created, row.id);
            let loser = match self.first.get(&key).copied() {
                None => {
                    self.first.insert(key, mine);
                    continue;
                }
                Some(earliest) if mine < earliest => {
                    self.first.insert(key, mine);
                    // The item that was the earliest loses to this one.
                    (earliest.1, value)
                }
                Some(_) => (row.id, value),
            };
            self.lost = self.lost.saturating_add(1);
            self.losers.insert(loser.0, loser.1.clone());
            if self.losers.len() > SAMPLE_ITEMS {
                self.losers.pop_last();
            }
        }
    }

    /// Adds the finished list's counts to `hits` and starts a new list.
    fn finish(&mut self, hits: &mut Hits, reaches: &[Reach]) {
        if let Some(index) = self.index.take() {
            hits.count = hits.count.saturating_add(self.lost);
            let visible = reaches.get(index).is_some_and(|reach| reach.visible);
            for (id, value) in std::mem::take(&mut self.losers) {
                if visible && hits.sample.len() < SAMPLE_ITEMS {
                    hits.sample.push((index, id, value));
                }
            }
        }
        self.first.clear();
        self.losers.clear();
        self.lost = 0;
    }
}

/// The rules an edit switches on for a field the items may already break: `(column, name,
/// rule)`.
fn rules_turned_on(
    resolved: &ResolvedType,
    schema: &SchemaSnapshot,
    edits: &[ListEdit],
) -> Vec<(Uuid, String, RuleKind)> {
    let mut found = Vec::new();
    for edit in edits {
        match edit {
            ListEdit::AddField { column, uses, .. } => {
                let (id, name) = match column {
                    ColumnChoice::Existing { id } => (
                        *id,
                        schema
                            .column(*id)
                            .map(|column| column.name.clone())
                            .unwrap_or_default(),
                    ),
                    ColumnChoice::New { name, .. } => (uses.column, name.clone()),
                };
                if uses.required {
                    found.push((id, name.clone(), RuleKind::Required));
                }
                if uses.unique {
                    found.push((id, name, RuleKind::Unique));
                }
            }
            ListEdit::ChangeUse { column, uses } => {
                let Some((field, _)) = resolved.field(*column) else {
                    // A column added by this same edit list holds no values yet: nothing breaks,
                    // and no entry is made. (The AddField's own uses is what is counted.)
                    continue;
                };
                let name = field.column.name.clone();
                if uses.required && !field.uses.required {
                    found.push((*column, name.clone(), RuleKind::Required));
                }
                if uses.unique && !field.uses.unique {
                    found.push((*column, name, RuleKind::Unique));
                }
            }
            _ => {}
        }
    }
    found
}

/// Works out what saving the edits as an update of the list's type would do, for
/// `POST /api/lists/{id}/structure/check`.
///
/// # Errors
/// Returns `Forbidden` without `manage_site` on the list's site, `TypeChanged` when the type has
/// a newer version than the edits were made against, `InvalidRequest` for an edit naming what the
/// type does not have, `KindChange` for a repeating-group edit, or a Git or database failure.
pub async fn check(
    state: &AppState,
    actor: &User,
    list: Uuid,
    input: CheckInput,
) -> Result<Value, ListError> {
    check_limited(state, actor, list, input, CHECK_LIMIT).await
}

/// [`check`] with another most-rows limit, for tests that cannot make millions of rows.
///
/// # Errors
/// As [`check`].
pub async fn check_limited(
    state: &AppState,
    actor: &User,
    list: Uuid,
    input: CheckInput,
    limit: u64,
) -> Result<Value, ListError> {
    let row = manage_list(state, actor, list).await?;
    let resolved = schema::resolved(state, row.content_type).await?;
    if resolved.version != input.type_version {
        return Err(ListError::TypeChanged);
    }
    let snapshot = SchemaSnapshot::read(state).await?;
    validate(&resolved, &snapshot, &input.edits)?;
    let record = schema::type_record(state, row.content_type).await?;
    // The groups whose tables the edits write: those switched, and those a field moves into or
    // out of.
    let moves = moved_into_or_out_of(&resolved, &input.edits)?;
    let mut switched: Vec<Uuid> = input
        .edits
        .iter()
        .filter_map(|edit| match edit {
            ListEdit::SetRepeating { group, .. } => Some(*group),
            _ => None,
        })
        .collect();
    for (_, kind) in &moves {
        if let MoveKind::Into(group) | MoveKind::Out(group) = kind
            && !switched.contains(group)
        {
            switched.push(*group);
        }
    }
    // A group of the parent type is switched in the parent type: saved here, it would be refused.
    if let Some(parent) = record.parent
        && !switched.is_empty()
    {
        let parent = schema::resolved(state, parent).await?;
        if switched.iter().any(|group| parent.group(*group).is_some()) {
            return Err(ListError::KindChange);
        }
    }
    // As the save does: a group a derived type has groups inside of is not switched.
    if !switched.is_empty() && snapshot.descendant_has_groups_in(record.id, &switched)? {
        return Err(ListError::KindChange);
    }
    let (can_update, reason) = match schema::authorize(state, actor, &record.level).await {
        Ok(()) => (true, None),
        Err(ListError::Access(
            AccessError::Forbidden | AccessError::ForbiddenBelow | AccessError::NotFound,
        )) => (
            false,
            Some(match record.level {
                revisions::Level::Org => ONLY_ADMIN,
                revisions::Level::Site(_) => NOT_THIS_SITE,
            }),
        ),
        Err(error) => return Err(error),
    };

    let mut reaches = reached(state, row.content_type).await?;
    for reach in &mut reaches {
        reach.visible = tree::visible(state.db(), actor, NodeId(reach.list))
            .await
            .is_ok_and(|(node, _)| !node.deleted);
    }
    let items = live_items(state, &reaches).await?;
    // One budget for the whole check: once it is spent, every later count says it is not complete.
    let mut budget = Budget {
        seen: 0,
        limit,
        spent: false,
    };

    let mut conversions = Vec::new();
    let mut no_conversion = Vec::new();
    for edit in &input.edits {
        let ListEdit::ChangeKind {
            column,
            kind,
            choice_renames,
            ..
        } = edit
        else {
            continue;
        };
        let Some((field, _)) = resolved.field(*column) else {
            continue;
        };
        let (name, from) = (&field.column.name, &field.column.kind);
        if in_place(from, kind) {
            continue;
        }
        let Ok(rule) = rule_for(from, kind, choice_renames) else {
            no_conversion.push(json!({ "column": column, "name": name }));
            continue;
        };
        let (hits, counted) =
            count_unconvertible(state, &reaches, *column, from, &rule, &mut budget).await?;
        conversions.push(json!({
            "column": column,
            "name": name,
            "from": kind_name(from),
            "to": kind_name(kind),
            "unconvertible": hits.count,
            "counted": counted,
            "sample": sample_json(state, &reaches, &hits.sample).await?,
        }));
    }

    let mut rules = Vec::new();
    for (column, name, rule) in rules_turned_on(&resolved, &snapshot, &input.edits) {
        let (hits, counted) = count_breaking(state, &reaches, column, rule, &mut budget).await?;
        rules.push(json!({
            "column": column,
            "name": name,
            "rule": rule.as_str(),
            "breaking": hits.count,
            "counted": counted,
            "sample": sample_json(state, &reaches, &hits.sample).await?,
        }));
    }

    // A repeating group made single keeps each item's first entry: an item with more entries is
    // flagged, with the others as the old value.
    let mut groups = Vec::new();
    for edit in &input.edits {
        let ListEdit::SetRepeating {
            group,
            repeating: false,
        } = edit
        else {
            continue;
        };
        let Some(known) = resolved.group(*group) else {
            continue;
        };
        let (hits, counted) = count_extra_entries(state, &reaches, *group, &mut budget).await?;
        groups.push(json!({
            "group": group,
            "name": known.name,
            "extra": hits.count,
            "counted": counted,
            "sample": sample_json(state, &reaches, &hits.sample).await?,
        }));
    }

    // A field moved into a repeating group goes to each item's first entry. One moved out keeps
    // the first entry's value: an item whose other entries hold a different value is flagged,
    // with those values as the old value.
    let mut moved = Vec::new();
    for (column, kind) in &moves {
        let (MoveKind::Into(group) | MoveKind::Out(group)) = kind else {
            continue;
        };
        let name = resolved
            .field(*column)
            .map(|(field, _)| field.column.name.clone())
            .unwrap_or_default();
        let (hits, counted) = if matches!(kind, MoveKind::Out(_)) {
            count_differing_entries(state, &reaches, *group, *column, &mut budget).await?
        } else {
            (Hits::default(), true)
        };
        moved.push(json!({
            "column": column,
            "name": name,
            "group": group,
            "into": matches!(kind, MoveKind::Into(_)),
            "differing": hits.count,
            "counted": counted,
            "sample": sample_json(state, &reaches, &hits.sample).await?,
        }));
    }

    Ok(json!({
        "type": {
            "id": record.id,
            "name": record.name,
            "level": record.level,
            "version": record.version,
            "lists": reaches.len(),
            "items": items,
            "can_update": can_update,
            "reason": reason,
        },
        "conversions": conversions,
        "rules": rules,
        "groups": groups,
        "moves": moved,
        "no_conversion": no_conversion,
    }))
}

/// The items whose entries after the first, in the repeating group, hold a value of the column
/// that differs from the first entry's and is not empty, across the lists: the ones that moving
/// the column out of the group flags. The value of a hit is the number of such entries.
async fn count_differing_entries(
    state: &AppState,
    reaches: &[Reach],
    group: Uuid,
    column: Uuid,
    budget: &mut Budget,
) -> Result<(Hits, bool), ListError> {
    let batch = u64::try_from(state.config().list_migration.copy_batch.max(1)).unwrap_or(u64::MAX);
    let mut hits = Hits::default();
    if budget.spent {
        return Ok((hits, false));
    }
    for (index, reach) in reaches.iter().enumerate() {
        let Some(group_no) = reach
            .map
            .groups
            .get(&group)
            .filter(|mapped| mapped.repeating)
            .and_then(|mapped| mapped.group_no)
        else {
            continue;
        };
        let Some(mapped) = reach
            .map
            .columns
            .get(&column)
            .filter(|mapped| mapped.group == Some(group))
        else {
            continue;
        };
        let mut after = None;
        loop {
            let remaining = budget.limit.saturating_sub(budget.seen);
            let want = remaining.saturating_add(1).min(batch);
            let rows = state
                .db()
                .items_with_differing_entries(
                    reach.table_no,
                    group_no,
                    mapped.column_no,
                    &mapped.pg_type,
                    after,
                    i64::try_from(want).unwrap_or(i64::MAX),
                )
                .await?;
            let Some(last) = rows.last().map(|(id, _)| *id) else {
                break;
            };
            let got = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            let keep = usize::try_from(remaining).unwrap_or(usize::MAX);
            for (id, entries) in rows.iter().take(keep) {
                hits.add(reaches, index, *id, Some(&json!(entries)));
            }
            if got > remaining {
                budget.spent = true;
                return Ok((hits, false));
            }
            budget.seen = budget.seen.saturating_add(got);
            if got < want {
                break;
            }
            after = Some(last);
        }
    }
    Ok((hits, true))
}

/// The items that hold more than one entry of a repeating group, across the lists: the ones that
/// making the group single flags. The value of a hit is the number of entries.
async fn count_extra_entries(
    state: &AppState,
    reaches: &[Reach],
    group: Uuid,
    budget: &mut Budget,
) -> Result<(Hits, bool), ListError> {
    let batch = u64::try_from(state.config().list_migration.copy_batch.max(1)).unwrap_or(u64::MAX);
    let mut hits = Hits::default();
    if budget.spent {
        return Ok((hits, false));
    }
    for (index, reach) in reaches.iter().enumerate() {
        let Some(group_no) = reach
            .map
            .groups
            .get(&group)
            .filter(|mapped| mapped.repeating)
            .and_then(|mapped| mapped.group_no)
        else {
            continue;
        };
        let mut after = None;
        loop {
            let remaining = budget.limit.saturating_sub(budget.seen);
            let want = remaining.saturating_add(1).min(batch);
            let rows = state
                .db()
                .items_with_extra_entries(
                    reach.table_no,
                    group_no,
                    after,
                    i64::try_from(want).unwrap_or(i64::MAX),
                )
                .await?;
            let Some(last) = rows.last().map(|(id, _)| *id) else {
                break;
            };
            let got = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            let keep = usize::try_from(remaining).unwrap_or(usize::MAX);
            for (id, entries) in rows.iter().take(keep) {
                hits.add(reaches, index, *id, Some(&json!(entries)));
            }
            if got > remaining {
                budget.spent = true;
                return Ok((hits, false));
            }
            budget.seen = budget.seen.saturating_add(got);
            if got < want {
                break;
            }
            after = Some(last);
        }
    }
    Ok((hits, true))
}

/// Works out what changing a shared column's kind in the gallery would do, for
/// `POST /api/columns/{id}/check`: how many types, lists and live items it reaches, and how many
/// values cannot be converted (with the first sample items from lists the caller can see).
///
/// # Errors
/// Returns `Forbidden` without the column's owner level, `NoConversion` when no rule links the two
/// kinds, `InvalidRequest` for a column that was replaced already, or a Git or database failure.
pub async fn check_column(
    state: &AppState,
    actor: &User,
    column: Uuid,
    kind: ColumnKind,
    renames: BTreeMap<String, Option<String>>,
) -> Result<Value, ListError> {
    check_column_limited(state, actor, column, kind, renames, CHECK_LIMIT).await
}

/// [`check_column`] with another most-rows limit, for tests that cannot make millions of rows.
///
/// # Errors
/// As [`check_column`].
pub async fn check_column_limited(
    state: &AppState,
    actor: &User,
    column: Uuid,
    kind: ColumnKind,
    renames: BTreeMap<String, Option<String>>,
    limit: u64,
) -> Result<Value, ListError> {
    let Some(plan) = schema::plan_column_kind(state, actor, column, kind, &renames).await? else {
        return Ok(json!({
            "in_place": true,
            "types": 0,
            "lists": 0,
            "items": 0,
            "unconvertible": 0,
            "counted": true,
            "sample": [],
        }));
    };
    let mut reaches: Vec<Reach> = Vec::new();
    let mut seen = HashSet::new();
    for type_id in &plan.introducers {
        for reach in reached(state, *type_id).await? {
            if seen.insert(reach.list) {
                reaches.push(reach);
            }
        }
    }
    for reach in &mut reaches {
        reach.visible = tree::visible(state.db(), actor, NodeId(reach.list))
            .await
            .is_ok_and(|(node, _)| !node.deleted);
    }
    let items = live_items(state, &reaches).await?;
    let mut budget = Budget {
        seen: 0,
        limit,
        spent: false,
    };
    let (hits, counted) = count_unconvertible(
        state,
        &reaches,
        plan.old.id,
        &plan.old.kind,
        &plan.rule,
        &mut budget,
    )
    .await?;
    Ok(json!({
        "in_place": false,
        "types": plan.updated.len(),
        "lists": reaches.len(),
        "items": items,
        "unconvertible": hits.count,
        "counted": counted,
        "sample": sample_json(state, &reaches, &hits.sample).await?,
    }))
}

/// One step of a list's edits, in the form types are written in.
pub(super) enum Op {
    Add {
        under: Option<Uuid>,
        field: FieldUse,
    },
    AddGroup {
        under: Option<Uuid>,
        group: GroupDef,
    },
    Remove {
        id: Uuid,
    },
    Use {
        column: Uuid,
        field: FieldUse,
    },
    /// The field of `old` is now the field `field.column`, in the same place.
    Replace {
        old: Uuid,
        field: FieldUse,
    },
    /// The group is made repeating, or single.
    SetRepeating {
        group: Uuid,
        repeating: bool,
    },
    /// The field of the column goes to the group, or to the item when `to` is absent.
    Move {
        column: Uuid,
        to: Option<Uuid>,
    },
}

/// The edits turned into steps, with the columns they make and the replacements they ask for.
pub(super) struct Planned {
    /// New columns, at the level of the type that is written.
    pub columns: Vec<ColumnRecord>,
    pub ops: Vec<Op>,
    /// One for each kind change; the rule is made later from the two columns' kinds.
    pub replaced: Vec<NewReplacement>,
}

/// The use of a field once the column `new` replaces its column: the same use, with the default
/// following the values: kept when it converts to a value, dropped when it is empty or does not
/// fit. A default of null (emptied on purpose) stays.
pub(super) fn replacement_field(
    old: &FieldUse,
    new: Uuid,
    rule: &table_core::convert::ConvertRule,
) -> FieldUse {
    let mut field = old.clone();
    field.column = new;
    field.default = match old.default.as_ref() {
        Some(Value::Null) => Some(Value::Null),
        Some(default) => match convert(rule, default) {
            Converted::Value(value) => Some(value),
            Converted::Empty | Converted::Unconvertible => None,
        },
        None => None,
    };
    field
}

/// Turns the edits into steps, once, for a new derived type and for an update of the type alike.
///
/// `resolved` is the structure the edits were made to and `columns` every column Git holds.
/// New columns (from a new field and from a kind change) are made at `level`; a kind change
/// keeps the old column's name unless the edit gives one, with the old column's group and
/// description, and puts the new column where the old field was, with the old field's use
/// (its default converted by the replacement's rule: kept when it becomes a value, else dropped).
///
/// # Errors
/// Returns `InvalidRequest` for a column that is unknown or already exists, `KindChange` for a
/// repeating-group edit, or a structure error for a new column's definition.
pub(super) fn plan(
    resolved: &ResolvedType,
    columns: &HashMap<Uuid, ColumnRecord>,
    level: &Level,
    author: &Author,
    edits: &[ListEdit],
) -> Result<Planned, ListError> {
    let mut planned = Planned {
        columns: Vec::new(),
        ops: Vec::new(),
        replaced: Vec::new(),
    };
    for edit in edits {
        match edit {
            ListEdit::AddField {
                under,
                column,
                uses,
            } => {
                let mut field = uses.clone();
                match column {
                    ColumnChoice::Existing { id } => {
                        let Some(existing) = columns.get(id) else {
                            return Err(ListError::InvalidRequest);
                        };
                        if existing.replaced_by.is_some() {
                            return Err(ListError::InvalidStructure {
                                field: *id,
                                reason: "the column was replaced by another".into(),
                            });
                        }
                        field.column = *id;
                    }
                    ColumnChoice::New {
                        name,
                        description,
                        group,
                        kind,
                    } => {
                        let id = uses.column;
                        if columns.contains_key(&id) {
                            return Err(ListError::InvalidRequest);
                        }
                        let record = ColumnRecord {
                            schema: 1,
                            id,
                            level: level.clone(),
                            name: name.trim().to_owned(),
                            description: description.clone(),
                            group: group.clone(),
                            kind: kind.clone(),
                            created: schema::stamp(author),
                            changed: None,
                            replaced_by: None,
                        };
                        schema::validate_column(&record)?;
                        planned.columns.push(record);
                    }
                }
                planned.ops.push(Op::Add {
                    under: *under,
                    field,
                });
            }
            ListEdit::AddGroup { under, group } => planned.ops.push(Op::AddGroup {
                under: *under,
                group: group.clone(),
            }),
            ListEdit::Remove { id } => planned.ops.push(Op::Remove { id: *id }),
            ListEdit::ChangeUse { column, uses } => {
                let mut field = uses.clone();
                field.column = *column;
                // A column added by the same edits is only changed in the step that adds it.
                let added = planned.ops.iter_mut().rev().find_map(|op| match op {
                    Op::Add { field, .. } if field.column == *column => Some(field),
                    _ => None,
                });
                match added {
                    Some(slot) => *slot = field,
                    None => planned.ops.push(Op::Use {
                        column: *column,
                        field,
                    }),
                }
            }
            ListEdit::ChangeKind {
                column,
                kind,
                name,
                choice_renames,
            } => {
                let (old, _) = resolved.field(*column).ok_or(ListError::InvalidRequest)?;
                let id = Uuid::new_v4();
                let record = ColumnRecord {
                    schema: 1,
                    id,
                    level: level.clone(),
                    name: name
                        .as_deref()
                        .map_or_else(|| old.column.name.clone(), |name| name.trim().to_owned()),
                    description: old.column.description.clone(),
                    group: old.column.group.clone(),
                    kind: kind.clone(),
                    created: schema::stamp(author),
                    changed: None,
                    replaced_by: None,
                };
                schema::validate_column(&record)?;
                let rule = rule_for(&old.column.kind, kind, choice_renames)
                    .map_err(|_| ListError::NoConversion)?;
                let field = replacement_field(&old.uses, id, &rule);
                planned.columns.push(record);
                planned.ops.push(Op::Replace {
                    old: *column,
                    field,
                });
                planned.replaced.push(NewReplacement {
                    old: *column,
                    new: id,
                    renames: choice_renames.clone(),
                });
            }
            ListEdit::SetRepeating { group, repeating } => planned.ops.push(Op::SetRepeating {
                group: *group,
                repeating: *repeating,
            }),
            ListEdit::MoveField { column, to } => planned.ops.push(Op::Move {
                column: *column,
                to: *to,
            }),
        }
    }
    Ok(planned)
}

fn find_group(groups: &mut [GroupDef], id: Uuid) -> Option<&mut GroupDef> {
    groups.iter_mut().find_map(|group| {
        if group.id == id {
            Some(group)
        } else {
            find_group(&mut group.groups, id)
        }
    })
}

fn remove_id(fields: &mut Vec<FieldUse>, groups: &mut Vec<GroupDef>, id: Uuid) -> bool {
    if let Some(index) = fields.iter().position(|field| field.column == id) {
        fields.remove(index);
        return true;
    }
    if let Some(index) = groups.iter().position(|group| group.id == id) {
        groups.remove(index);
        return true;
    }
    groups
        .iter_mut()
        .any(|group| remove_id(&mut group.fields, &mut group.groups, id))
}

/// Puts `field` in the place of the field of `column`; gives the field back when there is none.
fn replace_field(
    fields: &mut [FieldUse],
    groups: &mut [GroupDef],
    column: Uuid,
    field: FieldUse,
) -> Result<(), FieldUse> {
    if let Some(slot) = fields.iter_mut().find(|slot| slot.column == column) {
        *slot = field;
        return Ok(());
    }
    let mut field = field;
    for group in groups.iter_mut() {
        match replace_field(&mut group.fields, &mut group.groups, column, field) {
            Ok(()) => return Ok(()),
            Err(back) => field = back,
        }
    }
    Err(field)
}

/// Makes the steps in a base type's own fields and groups, a replaced field keeping its place.
pub(super) fn apply_base(fields: &mut Vec<FieldUse>, groups: &mut Vec<GroupDef>, ops: Vec<Op>) {
    for op in ops {
        match op {
            Op::Add { under: None, field } => fields.push(field),
            Op::Add {
                under: Some(under),
                field,
            } => {
                if let Some(group) = find_group(groups, under) {
                    group.fields.push(field);
                }
            }
            Op::AddGroup { under: None, group } => groups.push(group),
            Op::AddGroup {
                under: Some(under),
                group,
            } => {
                if let Some(parent) = find_group(groups, under) {
                    parent.groups.push(group);
                }
            }
            Op::Remove { id } => {
                remove_id(fields, groups, id);
            }
            Op::Use { column, field } | Op::Replace { old: column, field } => {
                // A column the type does not hold itself changes nothing here.
                let _ = replace_field(fields, groups, column, field);
            }
            Op::SetRepeating { group, repeating } => {
                if let Some(found) = find_group(groups, group) {
                    found.repeating = repeating;
                }
            }
            Op::Move { column, to } => {
                // Taken out only when the group it goes to is there to take it.
                let there = to.is_none_or(|to| find_group(groups, to).is_some());
                if there && let Some(field) = take_field_use(fields, groups, column) {
                    match to.and_then(|to| find_group(groups, to)) {
                        Some(group) => group.fields.push(field),
                        None => fields.push(field),
                    }
                }
            }
        }
    }
}

/// Takes the field of `column` out of the fields and the groups, wherever it is.
fn take_field_use(
    fields: &mut Vec<FieldUse>,
    groups: &mut [GroupDef],
    column: Uuid,
) -> Option<FieldUse> {
    if let Some(index) = fields.iter().position(|field| field.column == column) {
        return Some(fields.remove(index));
    }
    groups
        .iter_mut()
        .find_map(|group| take_field_use(&mut group.fields, &mut group.groups, column))
}

/// The group that holds the column's field: `None` for the item itself.
fn container_of(resolved: &ResolvedType, column: Uuid) -> Option<Uuid> {
    resolved
        .field(column)
        .map(|(_, group)| group.id)
        .filter(|group| *group != resolved.root.id)
}

/// Makes the steps in a derived type's changes. A field or group the type added itself is
/// changed or taken out of its own changes; an inherited one gets a change of its own. A
/// replaced field is taken out and the new one added in the same group.
///
/// # Errors
/// Returns `KindChange` for a switch of a group the type inherits: it belongs to the parent type.
pub(super) fn apply_derived(
    changes: &mut Vec<TypeChange>,
    before: &ResolvedType,
    ops: Vec<Op>,
) -> Result<(), ListError> {
    for op in ops {
        match op {
            Op::Add { under, field } => changes.push(TypeChange::AddField { under, field }),
            Op::AddGroup { under, group } => changes.push(TypeChange::AddGroup { under, group }),
            Op::Remove { id } => {
                changes.retain(
                    |change| !matches!(change, TypeChange::ChangeUse { column, .. } if *column == id),
                );
                let own = changes.iter().position(|change| match change {
                    TypeChange::AddField { field, .. } => field.column == id,
                    TypeChange::AddGroup { group, .. } => group.id == id,
                    _ => false,
                });
                match own {
                    Some(index) => {
                        changes.remove(index);
                    }
                    None => changes.push(TypeChange::Remove { id }),
                }
            }
            Op::Use { column, field } => {
                let mut found = false;
                for change in changes.iter_mut() {
                    match change {
                        TypeChange::AddField { field: own, .. } if own.column == column => {
                            own.clone_from(&field);
                            found = true;
                        }
                        TypeChange::ChangeUse {
                            column: at,
                            field: own,
                        } if *at == column => {
                            own.clone_from(&field);
                            found = true;
                        }
                        _ => {}
                    }
                }
                if !found {
                    changes.push(TypeChange::ChangeUse { column, field });
                }
            }
            Op::Replace { old, field } => {
                let under = container_of(before, old);
                changes.retain(
                    |change| !matches!(change, TypeChange::ChangeUse { column, .. } if *column == old),
                );
                let own = changes.iter_mut().find_map(|change| match change {
                    TypeChange::AddField { field: own, .. } if own.column == old => Some(own),
                    _ => None,
                });
                if let Some(own) = own {
                    *own = field;
                } else {
                    changes.push(TypeChange::Remove { id: old });
                    changes.push(TypeChange::AddField { under, field });
                }
            }
            Op::SetRepeating { group, repeating } => {
                if !set_repeating_derived(changes, group, repeating) {
                    return Err(ListError::KindChange);
                }
            }
            Op::Move { column, to } => move_derived(changes, before, column, to),
        }
    }
    Ok(())
}

/// Moves a field of a derived type. A field the type added itself (as a field of its own, or inside
/// a group it added) is moved where it is added; an inherited one is taken out and added again in
/// the group it goes to, which is how a move reads.
fn move_derived(
    changes: &mut Vec<TypeChange>,
    before: &ResolvedType,
    column: Uuid,
    to: Option<Uuid>,
) {
    if let Some(under) = changes.iter_mut().find_map(|change| match change {
        TypeChange::AddField { under, field } if field.column == column => Some(under),
        _ => None,
    }) {
        *under = to;
        return;
    }
    // Inside a group the type added itself: taken out of it, added where it goes.
    let mut taken = None;
    for change in changes.iter_mut() {
        if let TypeChange::AddGroup { group, .. } = change
            && let Some(field) = take_field_use(&mut group.fields, &mut group.groups, column)
        {
            taken = Some(field);
            break;
        }
    }
    let field = match taken {
        Some(field) => field,
        None => {
            let Some((known, _)) = before.field(column) else {
                return;
            };
            changes.retain(
                |change| !matches!(change, TypeChange::ChangeUse { column: at, .. } if *at == column),
            );
            changes.push(TypeChange::Remove { id: column });
            known.uses.clone()
        }
    };
    // Into a group the type added itself: put in the group's own fields.
    if let Some(to) = to {
        for change in changes.iter_mut() {
            if let TypeChange::AddGroup { group, .. } = change
                && let Some(found) = find_group(std::slice::from_mut(group), to)
            {
                found.fields.push(field);
                return;
            }
        }
    }
    changes.push(TypeChange::AddField { under: to, field });
}

/// A group the type added itself (or one inside such a group) is switched where it is added.
/// An inherited group is never switched from a derived type: it belongs to the parent type.
/// Says whether the group was one the type added.
fn set_repeating_derived(changes: &mut [TypeChange], group: Uuid, repeating: bool) -> bool {
    for change in changes.iter_mut() {
        if let TypeChange::AddGroup { group: own, .. } = change
            && let Some(found) = find_group(std::slice::from_mut(own), group)
        {
            found.repeating = repeating;
            return true;
        }
    }
    false
}
/// How a list's edits are saved.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveChoice {
    /// A new derived type for this list alone.
    NewType {
        /// The new type's name.
        name: String,
    },
    /// The list's own type, which every list that uses it follows.
    UpdateType {},
}

/// The body of `PUT /api/lists/{id}/structure`.
#[derive(Clone, Debug, Deserialize)]
pub struct SaveInput {
    /// The version of the list's type the edits were made against.
    pub type_version: u32,
    /// The edits.
    pub edits: Vec<ListEdit>,
    /// Where to save them.
    pub save: SaveChoice,
}

/// What a save made: the type the list now has, and the job that converts its lists, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    /// The type the edits are saved in.
    pub type_id: Uuid,
    /// Its version.
    pub version: u32,
    /// The job that copies and checks the lists, when there is copying or a new rule.
    pub job: Option<Uuid>,
}

/// Saves a list's column edits as a new derived type for the list or as an update of its type
/// (D193).
///
/// # Errors
/// Returns `Forbidden` without `manage_site` on the list's site, or, for an update, without the
/// right to manage the type, before anything is written; `TypeChanged` for a stale
/// `type_version`; `InvalidRequest` for an edit naming what the type does not have;
/// `KindChange` for a repeating-group edit; `NoConversion`; `TypeNameTaken`; or a Git or
/// database failure.
pub async fn save(
    state: &AppState,
    actor: &User,
    list: Uuid,
    input: SaveInput,
) -> Result<Saved, ListError> {
    let row = manage_list(state, actor, list).await?;
    if matches!(input.save, SaveChoice::UpdateType {}) {
        schema::authorize_type_edit(state, actor, row.content_type).await?;
    }
    let resolved = schema::resolved(state, row.content_type).await?;
    if resolved.version != input.type_version {
        return Err(ListError::TypeChanged);
    }
    let snapshot = SchemaSnapshot::read(state).await?;
    validate(&resolved, &snapshot, &input.edits)?;
    let (record, job) = match input.save {
        SaveChoice::NewType { name } => {
            schema::save_as_new_type(
                state,
                actor,
                &row,
                schema::NewTypeForList {
                    name,
                    expected_version: input.type_version,
                    edits: input.edits,
                },
            )
            .await?
        }
        SaveChoice::UpdateType {} => {
            schema::change_type(
                state,
                actor,
                row.content_type,
                schema::TypeEdit {
                    structure: Some(schema::StructureEdit { edits: input.edits }),
                    ..schema::TypeEdit::default()
                },
                input.type_version,
            )
            .await?
        }
    };
    Ok(Saved {
        type_id: record.id,
        version: record.version,
        job,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn edits_read_by_their_tag() {
        let edit: ListEdit = serde_json::from_value(json!({
            "edit": "change_kind",
            "column": Uuid::nil(),
            "kind": { "kind": "number", "decimals": null, "min": null, "max": null },
        }))
        .unwrap();
        assert!(matches!(
            edit,
            ListEdit::ChangeKind { name: None, ref choice_renames, .. } if choice_renames.is_empty()
        ));
        let edit: ListEdit = serde_json::from_value(json!({
            "edit": "add_field",
            "column": { "source": "existing", "id": Uuid::nil() },
            "uses": {
                "column": Uuid::nil(), "required": false, "hidden": false, "default": null,
                "read_only": false, "indexed": false, "unique": false,
            },
        }))
        .unwrap();
        assert!(matches!(
            edit,
            ListEdit::AddField {
                under: None,
                column: ColumnChoice::Existing { .. },
                ..
            }
        ));
    }

    #[test]
    fn empty_values_are_the_stored_empty_forms() {
        assert!(is_empty(None));
        assert!(is_empty(Some(&json!(null))));
        assert!(is_empty(Some(&json!(""))));
        assert!(is_empty(Some(&json!([]))));
        assert!(!is_empty(Some(&json!("a"))));
        assert!(!is_empty(Some(&json!(0))));
        assert!(!is_empty(Some(&json!(false))));
    }

    #[test]
    fn the_earliest_item_of_a_value_keeps_it() {
        let (older, newer, newest) = (Uuid::from_u128(3), Uuid::from_u128(1), Uuid::from_u128(2));
        let row = |id, created| ScanRow {
            id,
            live: true,
            unconverted: false,
            created,
            value: Some(json!("same")),
            shown: None,
        };
        let mut scan = UniqueScan::default();
        let mut hits = Hits::default();
        // Id order is not creation order: the item with the largest id is the oldest.
        scan.visit(
            &mut hits,
            &[],
            0,
            &[row(newer, 20), row(newest, 30), row(older, 10)],
        );
        scan.finish(&mut hits, &[]);
        assert_eq!(hits.count, 2);
    }
}
