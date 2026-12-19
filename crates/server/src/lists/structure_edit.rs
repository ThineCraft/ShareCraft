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
use revisions::{ColumnKind, FieldUse, GroupDef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use table_core::convert::{Converted, convert, in_place, rule_for};
use uuid::Uuid;

use super::migrate::{has_shown, source_json};
use super::schema::{self, SchemaSnapshot};
use super::{ListError, ResolvedType};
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
            // Built with the repeating groups (plan 3, part D).
            ListEdit::SetRepeating { .. } | ListEdit::MoveField { .. } => {
                return Err(ListError::KindChange);
            }
        }
    }
    Ok(())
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
        "no_conversion": no_conversion,
    }))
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
