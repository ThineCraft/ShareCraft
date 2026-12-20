//! Authoritative Git saves and PostgreSQL reads for list items.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{AccessError, ListBinAction, NewEvent, Perms, QuotaError, User, WriteRefused};
use revisions::{
    Author, CheckpointError, ColumnKind, ItemRecord, ItemVersion, ListChange, RevisionId, Stamp,
    TypeRef,
};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::values::{ItemInput, check_item};
use super::{ListError, ResolvedGroup, ResolvedType, locks, schema, shown, tables, upgrade};
use crate::checkpoint::Checkpointer;
use crate::{AppState, tree};

const MAX_ITEM_BYTES: usize = 1024 * 1024;

/// The largest request body the item routes read (2 MiB): room for any item whose stored JSON
/// fits [`MAX_ITEM_BYTES`], so an item just over that limit is answered `413 too_large` by
/// the item check rather than cut off by the server's 16 KiB default.
pub const MAX_ITEM_BODY: usize = 2 * 1024 * 1024;

/// A successful item save and the list commit that versions it.
#[derive(Clone, Debug, Serialize)]
pub struct SavedItem {
    /// The authoritative item record.
    pub item: ItemRecord,
    /// The commit containing this save.
    pub version: String,
    /// The flags the item carries after the save.
    pub flags: Vec<ItemFlag>,
}

/// One flag on an item as the pages show it: the column that needs attention, why, and for an
/// unconverted value the value as it was before the column's kind changed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ItemFlag {
    /// The column the flag is about.
    pub column: Uuid,
    /// `unconverted`, `required` or `unique`.
    pub reason: &'static str,
    /// The old value of an `unconverted` flag; null for the others.
    pub old: Option<Value>,
}

/// The result of restoring one historical item version.
#[derive(Clone, Debug, Serialize)]
pub struct RestoredItem {
    /// The restored item and its current version.
    #[serde(flatten)]
    pub saved: SavedItem,
    /// No new version was needed because the item already matched the requested version.
    pub unchanged: bool,
}

/// One PostgreSQL-backed page of live items.
#[derive(Clone, Debug, Serialize)]
pub struct ItemPage {
    /// Items newest first.
    pub items: Vec<Value>,
    /// Total live items before paging.
    pub total: u64,
}

/// One stage of a list's recycle bin.
#[derive(Clone, Debug, Serialize)]
pub struct BinPage {
    /// Deleted items, newest first.
    pub entries: Vec<BinEntry>,
    /// Whether another entry follows this page.
    pub more: bool,
    /// Opaque keyset cursor for the following page, when one exists.
    pub next: Option<String>,
}

/// One deleted item shown in a list's recycle bin.
#[derive(Clone, Debug, Serialize)]
pub struct BinEntry {
    /// Item identifier.
    pub item: Uuid,
    /// First root text value of the item's type, or an empty string.
    pub title: String,
    /// When it first entered the bin, in RFC 3339 form.
    pub deleted_at: String,
    /// Who deleted it.
    pub deleted_by: Author,
    /// Recycle-bin stage, 1 or 2.
    pub stage: u8,
    /// The authoritative item file could not be read consistently.
    pub damaged: bool,
}

/// One accepted item save shown in History.
#[derive(Clone, Debug, Serialize)]
pub struct HistoryVersion {
    /// The list commit containing the save.
    pub version: String,
    /// The commit time in strict ISO 8601 form.
    pub at: String,
    /// The person credited on the save.
    pub by: Author,
    /// Root column identifiers and group identifiers changed by this save.
    pub changed: Vec<Uuid>,
}

/// A newest-first page of accepted item saves.
#[derive(Clone, Debug, Serialize)]
pub struct HistoryPage {
    /// Accepted saves, newest first.
    pub versions: Vec<HistoryVersion>,
    /// Whether accepted saves older than this page exist.
    pub more: bool,
}

/// Names root columns whose canonical values differ and groups whose stored entries differ.
#[must_use]
pub fn changed_fields(old: &ItemRecord, new: &ItemRecord) -> Vec<Uuid> {
    let mut changed = HashSet::new();
    changed_ids(&old.values, &new.values, Value::is_null, &mut changed);
    changed_ids(
        &old.groups,
        &new.groups,
        |value| value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        &mut changed,
    );
    let mut changed = changed.into_iter().collect::<Vec<_>>();
    changed.sort_unstable();
    changed
}

fn changed_from(old: Option<&ItemRecord>, new: &ItemRecord) -> Vec<Uuid> {
    match old {
        Some(old) => changed_fields(old, new),
        None => {
            let mut empty = new.clone();
            empty.values.clear();
            empty.groups.clear();
            changed_fields(&empty, new)
        }
    }
}

fn accepted_versions(raw: Vec<ItemVersion>, item: Uuid, skip_next: &mut bool) -> Vec<ItemVersion> {
    let add = format!("list: add {item}");
    let change = format!("list: change {item}");
    let mut accepted = Vec::new();
    for version in raw {
        if revisions::accepted_item_change(&version, item, skip_next)
            && (version.message == add || version.message == change)
        {
            accepted.push(version);
        }
    }
    accepted
}

fn changed_ids(
    old: &serde_json::Map<String, Value>,
    new: &serde_json::Map<String, Value>,
    empty: impl Fn(&Value) -> bool,
    changed: &mut HashSet<Uuid>,
) {
    for key in old.keys().chain(new.keys()) {
        let old = old.get(key);
        let new = new.get(key);
        let equivalent =
            stored_values_equal(old, new) || (old.is_none_or(&empty) && new.is_none_or(&empty));
        if !equivalent && let Ok(id) = Uuid::parse_str(key) {
            changed.insert(id);
        }
    }
}

fn stored_values_equal(old: Option<&Value>, new: Option<&Value>) -> bool {
    match (old, new) {
        (None, None) => true,
        (None, Some(value)) | (Some(value), None) => {
            value.is_null()
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(serde_json::Map::is_empty)
        }
        (Some(Value::Array(old)), Some(Value::Array(new))) => {
            old.len() == new.len()
                && old
                    .iter()
                    .zip(new)
                    .all(|(old, new)| stored_values_equal(Some(old), Some(new)))
        }
        (Some(Value::Object(old)), Some(Value::Object(new))) => old
            .keys()
            .chain(new.keys())
            .all(|key| stored_values_equal(old.get(key), new.get(key))),
        (Some(old), Some(new)) => old == new,
    }
}

/// Saves a new or existing item through Git and its generated PostgreSQL tables.
///
/// # Errors
/// Returns access, validation, conflict, quota, Git, or mirror errors described by [`ListError`].
pub async fn save_item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Option<Uuid>,
    input: ItemInput,
    base_version: Option<String>,
    type_version: Option<u32>,
) -> Result<SavedItem, ListError> {
    let _guard = locks::one(list).await;
    save_item_locked(
        state,
        actor,
        list,
        item,
        input,
        base_version,
        type_version,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_item_locked(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Option<Uuid>,
    input: ItemInput,
    base_version: Option<String>,
    type_version: Option<u32>,
    restore_source: Option<&ItemRecord>,
) -> Result<SavedItem, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    let needs = if item.is_some() {
        Perms::EDIT
    } else {
        Perms::ADD
    };
    tree::require(&access, needs)?;
    // Read before the type and the map: a migration that starts or switches in between makes the
    // save's transaction refuse it (the rows are checked against the migrations they were made
    // with), and the save is answered `structure_pending` (503) and taken back.
    let active = state.db().active_migrations(list).await?;
    let (list_row, resolved) = schema::guard_list(state, list).await?;
    if list_row.unavailable || !tables::storable_for_write(state, list).await? {
        return Err(ListError::Unavailable);
    }
    refuse_stale_type(&resolved, type_version, &input.values, &input.groups)?;
    let id = item.unwrap_or_else(Uuid::new_v4);
    let current_version = state.db().item_version(list, id).await?;
    if current_version != base_version {
        return changed(state, list, id).await;
    }
    let previous = read_git_item(state, list, id).await?;
    if item.is_some() && previous.is_none() {
        return Err(AccessError::NotFound.into());
    }
    // What the save checks against is the item as it reads now: a field that moved (between the
    // item and a repeating group, or between single groups) is where it is now, so a read-only
    // field keeps its value.
    // The same holds for a column that was replaced by one of another kind: its converted value is
    // what the save checks against, so a read-only field keeps it.
    let map = state.lists_cache().map(state.db(), list).await?;
    let upgraded = previous.as_ref().map(|current| {
        let mut copy = current.clone();
        drop(upgrade::upgrade_item_with(
            &resolved,
            &map.flips,
            &map.moves,
            &mut copy,
        ));
        copy
    });
    let validation_previous = upgraded.as_ref().and_then(|current| {
        restore_source.map(|source| restore_validation_previous(current, source, &resolved))
    });
    let previous_for_check = validation_previous.as_ref().or(upgraded.as_ref());
    let people = state
        .db()
        .users()
        .await?
        .into_iter()
        .filter(|user| !user.disabled)
        .map(|user| (user.id.0, user.name))
        .collect::<HashMap<_, _>>();
    let targets = lookup_targets(state, actor, &resolved, &input, previous_for_check).await?;
    let mut checked = check_item(&resolved, &input, previous_for_check, &people, &targets)?;
    checked.changed = previous.as_ref().is_none_or(|before| {
        before.values != checked.item.values || before.groups != checked.item.groups
    });
    if item.is_some() && !checked.changed {
        // An item flagged `unique` that is saved as it is asks to be counted again: it goes back
        // under the unique index, which refuses it while another item still has its value.
        match state.db().unflag_unique(list, id).await {
            Ok(()) => {}
            Err(WriteRefused::Unique(constraint)) => {
                let map = state.lists_cache().map(state.db(), list).await?;
                return Err(ListError::InvalidValue {
                    column: unique_column(&map, constraint.as_deref()),
                    reason: "That value is already used.".into(),
                });
            }
            Err(WriteRefused::Access(error)) => return Err(error.into()),
            Err(WriteRefused::Failed(error) | WriteRefused::CommitOutcomeUnknown(error)) => {
                return Err(error.into());
            }
            Err(_) => return Err(ListError::Unavailable),
        }
        // The item as it was last saved, said to be under the type as it is now: the page learns of
        // a newer type even when nothing it sent was a change.
        let mut unchanged = previous.ok_or(AccessError::NotFound)?;
        unchanged.content_type = TypeRef {
            id: resolved.id,
            version: resolved.version,
        };
        return Ok(SavedItem {
            item: unchanged,
            version: current_version.ok_or(AccessError::NotFound)?,
            flags: item_flags(state, list, id).await?,
        });
    }
    let map = state.lists_cache().map(state.db(), list).await?;
    refuse_taken_entry_ids(
        state,
        &map,
        id,
        &resolved.root,
        &checked.item,
        upgraded.as_ref(),
    )
    .await?;
    let author = tree::author_of(actor);
    let at = tree::now_text();
    let (record, rows) = checked.finish(
        &resolved,
        &map,
        id,
        list,
        &author,
        &at,
        item.is_none(),
        &active,
    )?;
    let bytes = item_bytes(&record)?;
    if bytes > MAX_ITEM_BYTES {
        return Err(ListError::TooLarge);
    }
    // D224 follows the document model: every Git-stored item version counts its full JSON size.
    let reservation = state
        .db()
        .reserve_bytes(NodeId(list_row.site), bytes as u64)
        .await
        .map_err(|error| match error {
            QuotaError::Exceeded => ListError::Access(AccessError::QuotaExceeded),
            QuotaError::Db(error) => ListError::Db(error),
        })?;
    let expected_tip = list_tip(state, list).await?;
    let message = if item.is_some() {
        format!("list: change {id}")
    } else {
        format!("list: add {id}")
    };
    let revision = match write_git(
        state,
        author.clone(),
        message,
        list,
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await
    {
        Ok(revision) => revision,
        Err(error) => {
            crate::blobs::release(state.db(), reservation).await;
            return Err(error);
        }
    };
    let event = NewEvent {
        kind: if item.is_some() {
            "list.item.changed"
        } else {
            "list.item.created"
        },
        actor: Some(actor.id),
        subject: None,
        document: None,
        node: Some(NodeId(list)),
        detail: json!({ "list": list, "item": id }),
    };
    match state
        .db()
        .write_item(
            list,
            actor.id,
            needs,
            base_version.as_deref(),
            &revision.to_string(),
            &rows,
            event,
        )
        .await
    {
        Ok(()) => {
            crate::blobs::commit(state.db(), reservation).await;
            // Lookups that show this item's text now show the new text (D220).
            shown::after_save(state, list, id, &resolved, previous.as_ref(), &record).await;
            // The save is stored; a failure to read the flags back is not a failed save.
            let flags = flags_or_log(state, list, id).await;
            Ok(SavedItem {
                item: record,
                version: revision.to_string(),
                flags,
            })
        }
        Err(WriteRefused::Access(error)) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(error.into())
        }
        Err(WriteRefused::Changed) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            changed(state, list, id).await
        }
        Err(WriteRefused::Unique(constraint)) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::InvalidValue {
                column: unique_column(&map, constraint.as_deref()),
                reason: "That value is already used.".into(),
            })
        }
        Err(WriteRefused::Invalid {
            column,
            physical,
            constraint,
        }) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::InvalidValue {
                column: refused_column(&map, column, physical.as_deref(), constraint.as_deref()),
                reason: "The database refused that value.".into(),
            })
        }
        Err(WriteRefused::StructurePending) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(ListError::StructurePending)
        }
        Err(WriteRefused::MissingTable) => {
            take_back(state, list, &author, &revision, previous, id).await;
            crate::blobs::release(state.db(), reservation).await;
            Err(missing_table_error(state, list).await)
        }
        Err(WriteRefused::Failed(error) | WriteRefused::CommitOutcomeUnknown(error)) => {
            crate::blobs::commit(state.db(), reservation).await;
            if let Err(mark_error) = state.db().mark_list_unavailable(list).await {
                eprintln!(
                    "sharecraft-server: list {list} could not be marked unavailable: {mark_error}"
                );
            }
            repair_after_allowed_failure(state, list);
            eprintln!("sharecraft-server: list {list} mirror failed after Git commit: {error}");
            Err(ListError::Unavailable)
        }
    }
}

/// Changes item-level values while preserving every other value and group.
///
/// # Errors
/// Returns access, validation, conflict, quota, Git, or mirror errors described by [`ListError`].
pub async fn patch_item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
    values: serde_json::Map<String, Value>,
    base_version: String,
    type_version: Option<u32>,
) -> Result<SavedItem, ListError> {
    let _guard = locks::one(list).await;
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::EDIT)?;
    let (_, resolved) = schema::guard_list(state, list).await?;
    refuse_stale_type(&resolved, type_version, &values, &serde_json::Map::new())?;
    let current_version = state
        .db()
        .item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    if current_version != base_version {
        return changed(state, list, item).await;
    }
    let mut current = read_git_item_at(state, list, item, &current_version)
        .await?
        .filter(live_item)
        .ok_or(AccessError::NotFound)?;
    // The item as it reads now: what the patch leaves alone is saved where its field is now, and
    // a column replaced since the item was saved keeps its converted value (the save would
    // otherwise write the new column empty, and an empty value is never upgraded).
    let map = state.lists_cache().map(state.db(), list).await?;
    drop(upgrade::upgrade_item_with(
        &resolved,
        &map.flips,
        &map.moves,
        &mut current,
    ));
    for (key, value) in values {
        let column = Uuid::parse_str(&key).unwrap_or_default();
        let Some((field, group)) = resolved.field(column) else {
            return Err(ListError::InvalidValue {
                column,
                reason: "That column is not in this content type.".into(),
            });
        };
        if group.id != resolved.root.id {
            return Err(ListError::InvalidValue {
                column,
                reason: "Group fields cannot be changed here.".into(),
            });
        }
        if field.uses.read_only {
            return Err(ListError::InvalidValue {
                column,
                reason: "This column is read-only.".into(),
            });
        }
        current.values.insert(field.column.id.to_string(), value);
    }
    save_item_locked(
        state,
        actor,
        list,
        Some(item),
        ItemInput {
            values: current.values,
            groups: current.groups,
        },
        Some(base_version),
        None,
        None,
    )
    .await
}

/// Refuses a save from a page that read the type at `type_version`, when the type has changed
/// since and the save gives a value for a field the type no longer has (removed, or replaced by a
/// column of another kind): that value would be lost without a word. Nothing else of the older
/// type matters to a save. Answers `ItemTypeChanged` with the type as it is.
fn refuse_stale_type(
    resolved: &ResolvedType,
    type_version: Option<u32>,
    values: &serde_json::Map<String, Value>,
    groups: &serde_json::Map<String, Value>,
) -> Result<(), ListError> {
    let stale = type_version.is_some_and(|sent| sent < resolved.version);
    if stale && gives_lost_value(&resolved.root, values, groups) {
        return Err(ListError::ItemTypeChanged {
            resolved: Box::new(resolved.clone()),
        });
    }
    Ok(())
}

/// Whether the values and entries hold a value (not null, not an empty list) under a column or
/// group that `group` does not have.
fn gives_lost_value(
    group: &ResolvedGroup,
    values: &serde_json::Map<String, Value>,
    groups: &serde_json::Map<String, Value>,
) -> bool {
    let lost_value = values.iter().any(|(key, value)| {
        !value.is_null()
            && Uuid::parse_str(key)
                .is_ok_and(|column| group.fields.iter().all(|field| field.column.id != column))
    });
    if lost_value {
        return true;
    }
    groups.iter().any(|(key, entries)| {
        let Some(entries) = entries.as_array().filter(|entries| !entries.is_empty()) else {
            return false;
        };
        let Ok(id) = Uuid::parse_str(key) else {
            return false;
        };
        let Some(child) = group.groups.iter().find(|child| child.id == id) else {
            return true;
        };
        let none = serde_json::Map::new();
        entries.iter().any(|entry| {
            let part = |name: &str| entry.get(name).and_then(Value::as_object).unwrap_or(&none);
            gives_lost_value(child, part("values"), part("groups"))
        })
    })
}

/// The item's flags for the answer to a save that is already stored: a failure to read them is
/// logged and the answer carries none, so the save is not reported as failed.
async fn flags_or_log(state: &AppState, list: Uuid, item: Uuid) -> Vec<ItemFlag> {
    match item_flags(state, list, item).await {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("sharecraft-server: flags of item {item} in list {list} not read: {error}");
            Vec::new()
        }
    }
}

/// The flags an item carries now, oldest first.
///
/// # Errors
/// Returns the database failure.
pub async fn item_flags(
    state: &AppState,
    list: Uuid,
    item: Uuid,
) -> Result<Vec<ItemFlag>, ListError> {
    Ok(state
        .db()
        .flags(list, item)
        .await?
        .into_iter()
        .map(|flag| ItemFlag {
            column: flag.column,
            reason: flag.reason.as_str(),
            old: flag.old_value,
        })
        .collect())
}

/// Reads one visible item from Git and its mirrored version.
pub async fn item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
) -> Result<(ItemRecord, String), ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    schema::guard_list(state, list).await?;
    let version = state
        .db()
        .item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let item = read_git_item_at(state, list, item, &version)
        .await?
        .ok_or(AccessError::NotFound)?;
    let item = upgrade_for_display(state, list, item).await?;
    Ok((item, version))
}

/// Reads accepted saves of one visible item, newest first.
///
/// `before` is excluded, and `limit` is expected to be in `1..=100`.
///
/// # Errors
/// Returns access, Git, or database errors described by [`ListError`].
pub async fn history(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
    before: Option<RevisionId>,
    limit: usize,
) -> Result<HistoryPage, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    schema::guard_list(state, list).await?;
    read_git_item(state, list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let store = Arc::clone(state.checkpointer());
    let wanted = limit.saturating_add(1);
    let versions = tokio::task::spawn_blocking(move || {
        const CHUNK: usize = 100;
        let mut cursor = before;
        let mut accepted = Vec::new();
        let mut skip_next = false;
        loop {
            let raw = store.item_history(list, item, cursor.as_ref(), CHUNK)?;
            if raw.is_empty() {
                break;
            }
            let raw_len = raw.len();
            cursor = raw.last().map(|version| version.revision.clone());
            accepted.extend(accepted_versions(raw, item, &mut skip_next));
            if accepted.len() >= wanted || raw_len < CHUNK {
                break;
            }
        }
        accepted.truncate(wanted);
        let mut with_items = Vec::with_capacity(accepted.len());
        for version in accepted {
            if let Some(record) = store.read_item_at(list, item, &version.revision)? {
                with_items.push((version, record));
            }
        }
        Ok::<_, revisions::CheckpointError>(with_items)
    })
    .await
    .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))??;
    let more = versions.len() > limit;
    let mut out = Vec::with_capacity(limit.min(versions.len()));
    for (index, (version, record)) in versions.iter().take(limit).enumerate() {
        out.push(HistoryVersion {
            version: version.revision.to_string(),
            at: version.at.clone(),
            by: version.by.clone(),
            changed: changed_from(versions.get(index + 1).map(|(_, record)| record), record),
        });
    }
    Ok(HistoryPage {
        versions: out,
        more,
    })
}

/// Reads one historical item save and marks it with the item's current type version for display.
///
/// # Errors
/// Returns access, Git, or database errors described by [`ListError`].
pub async fn version(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
    version: RevisionId,
) -> Result<ItemRecord, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    schema::guard_list(state, list).await?;
    read_git_item(state, list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let record = read_accepted_git_item_at(state, list, item, version)
        .await?
        .ok_or(AccessError::NotFound)?;
    upgrade_for_display(state, list, record).await
}

/// Restores historical values as a new ordinary save based on `current_version`.
///
/// # Errors
/// Returns access, validation, conflict, quota, Git, or mirror errors described by [`ListError`].
pub async fn restore(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
    from: RevisionId,
    current_version: String,
) -> Result<RestoredItem, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::EDIT)?;
    schema::guard_list(state, list).await?;
    let current = read_current_item(state, list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let old = read_accepted_git_item_at(state, list, item, from)
        .await?
        .ok_or(AccessError::NotFound)?;
    // The old item as it reads now: a field that moved since is where it is now, so its old value
    // comes back there.
    let old = upgrade_for_display(state, list, old).await?;
    let input = restore_input(&old, &current);
    let saved = {
        let _guard = locks::one(list).await;
        save_item_locked(
            state,
            actor,
            list,
            Some(item),
            input,
            Some(current_version.clone()),
            None,
            Some(&old),
        )
        .await?
    };
    Ok(RestoredItem {
        unchanged: saved.version == current_version,
        saved,
    })
}

/// Deletes one live item from `base_version` into stage 1 of its list's bin.
///
/// # Errors
/// Returns access, conflict, Git, or mirror errors described by [`ListError`].
pub async fn delete_item(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
    base_version: String,
) -> Result<(), ListError> {
    let _guard = locks::one(list).await;
    require_bin_access(state, actor, list, Perms::DELETE).await?;
    let current_version = state.db().item_version(list, item).await?;
    if current_version.as_deref() != Some(&base_version) {
        return changed(state, list, item).await;
    }
    let previous = read_git_item(state, list, item)
        .await?
        .filter(live_item)
        .ok_or(AccessError::NotFound)?;
    let at = action_time();
    let stamp = Stamp {
        at: format_time(at)?,
        by: tree::author_of(actor),
    };
    let mut deleted = previous.clone();
    deleted.deleted = Some(stamp.clone());
    deleted.modified = Some(stamp);
    deleted.bin_stage = Some(1);
    deleted.purged = None;
    commit_bin(
        state,
        Some(actor),
        list,
        item,
        &base_version,
        previous,
        deleted,
        ListBinAction::Delete,
        None,
        at,
    )
    .await
    .map(drop)
}

/// Lists one stage of a visible list's recycle bin.
///
/// Stage 2 additionally requires `manage_site` on the list.
///
/// # Errors
/// Returns access, Git, or database errors described by [`ListError`].
pub async fn bin(
    state: &AppState,
    actor: &User,
    list: Uuid,
    stage: u8,
    before: Option<String>,
    limit: usize,
) -> Result<BinPage, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    if stage == 2 {
        tree::require(&access, Perms::MANAGE_SITE)?;
    } else if stage != 1 {
        return Err(AccessError::WrongPlace.into());
    }
    let (list_row, resolved) = schema::guard_list(state, list).await?;
    if list_row.unavailable {
        return Err(ListError::Unavailable);
    }
    let title = title_column(&resolved);
    let before = resolve_bin_cursor(state, list, stage, before.as_deref()).await?;
    let wanted = i64::try_from(limit.saturating_add(1)).map_err(git_error)?;
    let mut rows = state
        .db()
        .list_bin_page(list, i16::from(stage), before, wanted)
        .await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = if more {
        rows.last().map(encode_bin_cursor)
    } else {
        None
    };
    let mut entries = Vec::with_capacity(rows.len());
    for rows in rows.chunks(100) {
        for (row, record) in read_bin_batch(state, list, rows.to_vec()).await? {
            let deleted_at = row.deleted_at.format(&Rfc3339).map_err(git_error)?;
            let stage = u8::try_from(row.stage).map_err(git_error)?;
            let entry = match record {
                Ok(Some(record)) if record.deleted.is_some() && record.purged.is_none() => {
                    let deleted = record.deleted.as_ref().ok_or(ListError::Unavailable)?;
                    BinEntry {
                        item: row.item,
                        title: item_title(&record, title.as_deref()),
                        deleted_at,
                        deleted_by: deleted.by.clone(),
                        stage,
                        damaged: false,
                    }
                }
                Ok(_) => damaged_bin_entry(row.item, deleted_at, stage),
                Err(error) => {
                    eprintln!(
                        "sharecraft-server: list {list} bin item {} could not be read: {error}",
                        row.item
                    );
                    damaged_bin_entry(row.item, deleted_at, stage)
                }
            };
            entries.push(entry);
        }
    }
    Ok(BinPage {
        entries,
        more,
        next,
    })
}

async fn resolve_bin_cursor(
    state: &AppState,
    list: Uuid,
    stage: u8,
    before: Option<&str>,
) -> Result<Option<(OffsetDateTime, Uuid)>, ListError> {
    let Some(before) = before else {
        return Ok(None);
    };
    if let Some(cursor) = decode_bin_cursor(before) {
        return Ok(Some(cursor));
    }
    let item = Uuid::parse_str(before).map_err(|_| ListError::InvalidRequest)?;
    let row = state
        .db()
        .list_bin_item(list, item)
        .await?
        .filter(|row| row.stage == i16::from(stage))
        .ok_or(ListError::InvalidRequest)?;
    Ok(Some((row.deleted_at, row.item)))
}

fn encode_bin_cursor(row: &records::ListBinRow) -> String {
    format!(
        "1.{}.{}",
        row.deleted_at.unix_timestamp_nanos(),
        row.item.simple()
    )
}

fn decode_bin_cursor(cursor: &str) -> Option<(OffsetDateTime, Uuid)> {
    let cursor = cursor.strip_prefix("1.")?;
    let (timestamp, item) = cursor.split_once('.')?;
    let timestamp = timestamp.parse().ok()?;
    let deleted_at = OffsetDateTime::from_unix_timestamp_nanos(timestamp).ok()?;
    let item = Uuid::parse_str(item).ok()?;
    Some((deleted_at, item))
}

async fn read_bin_batch(
    state: &AppState,
    list: Uuid,
    rows: Vec<records::ListBinRow>,
) -> Result<
    Vec<(
        records::ListBinRow,
        Result<Option<ItemRecord>, CheckpointError>,
    )>,
    ListError,
> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        rows.into_iter()
            .map(|row| {
                let record = row
                    .version
                    .parse::<RevisionId>()
                    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)))
                    .and_then(|version| store.read_item_at(list, row.item, &version));
                (row, record)
            })
            .collect()
    })
    .await
    .map_err(|error| CheckpointError::Git(revisions::GitError::new(error)).into())
}

fn damaged_bin_entry(item: Uuid, deleted_at: String, stage: u8) -> BinEntry {
    BinEntry {
        item,
        title: String::new(),
        deleted_at,
        deleted_by: Author {
            id: String::new(),
            name: String::new(),
        },
        stage,
        damaged: true,
    }
}

/// Restores one deleted item from either bin stage.
///
/// # Errors
/// Returns access, Git, or mirror errors described by [`ListError`].
pub async fn restore_from_bin(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
) -> Result<SavedItem, ListError> {
    let _guard = locks::one(list).await;
    require_bin_access(state, actor, list, Perms::DELETE).await?;
    let version = state
        .db()
        .any_item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let previous = read_git_item(state, list, item)
        .await?
        .filter(deleted_item)
        .ok_or(AccessError::NotFound)?;
    if previous.bin_stage.unwrap_or(1) == 2 {
        require_bin_access(state, actor, list, Perms::MANAGE_SITE).await?;
    }
    let at = action_time();
    let mut restored = previous.clone();
    restored.deleted = None;
    restored.bin_stage = None;
    restored.modified = Some(Stamp {
        at: format_time(at)?,
        by: tree::author_of(actor),
    });
    let saved = commit_bin(
        state,
        Some(actor),
        list,
        item,
        &version,
        previous,
        restored,
        ListBinAction::Restore,
        None,
        at,
    )
    .await?;
    // The answer reads as the item reads now: a field that moved while it was in the bin is where
    // it is now.
    let mut saved = saved;
    saved.item = upgrade_for_display(state, list, saved.item).await?;
    Ok(saved)
}

/// Moves one stage-1 item into stage 2 of its list's bin.
///
/// # Errors
/// Returns access, Git, or mirror errors described by [`ListError`].
pub async fn to_second_stage(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
) -> Result<(), ListError> {
    let _guard = locks::one(list).await;
    require_bin_access(state, actor, list, Perms::DELETE).await?;
    let version = state
        .db()
        .any_item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let previous = read_git_item(state, list, item)
        .await?
        .filter(deleted_item)
        .ok_or(AccessError::NotFound)?;
    if previous.bin_stage.unwrap_or(1) != 1 {
        return Err(AccessError::WrongPlace.into());
    }
    let at = action_time();
    let mut staged = previous.clone();
    staged.bin_stage = Some(2);
    staged.modified = Some(Stamp {
        at: format_time(at)?,
        by: tree::author_of(actor),
    });
    commit_bin(
        state,
        Some(actor),
        list,
        item,
        &version,
        previous,
        staged,
        ListBinAction::SecondStage,
        None,
        at,
    )
    .await
    .map(drop)
}

/// Purges one stage-2 item, leaving its tombstone and history in Git.
///
/// # Errors
/// Returns access, Git, or mirror errors described by [`ListError`].
pub async fn purge(
    state: &AppState,
    actor: &User,
    list: Uuid,
    item: Uuid,
) -> Result<(), ListError> {
    let _guard = locks::one(list).await;
    require_bin_access(state, actor, list, Perms::MANAGE_SITE).await?;
    purge_locked(
        state,
        Some(actor),
        list,
        item,
        None,
        OffsetDateTime::now_utc(),
    )
    .await
}

/// Purges every list-bin item deleted at least [`records::BIN_DAYS`] days before `now`.
///
/// Either stage is purged without changing its deletion clock. Each item takes its list lock and
/// makes one list-ref commit before its PostgreSQL transaction. The answer counts purges.
pub async fn purge_due(state: &AppState, now: OffsetDateTime) -> usize {
    let due = match state.db().due_list_items(now).await {
        Ok(due) => due,
        Err(error) => {
            eprintln!("sharecraft-server: database failure: {error}");
            return 0;
        }
    };
    let mut purged = 0;
    for due in due {
        let _guard = locks::one(due.list).await;
        if !matches!(due.stage, 1 | 2) {
            continue;
        }
        let result = purge_locked(state, None, due.list, due.item, Some(&due), now).await;
        match result {
            Ok(()) => purged += 1,
            Err(ListError::Access(AccessError::NotFound | AccessError::WrongPlace)) => {}
            Err(error) => eprintln!(
                "sharecraft-server: could not advance list item {} in bin: {error}",
                due.item
            ),
        }
    }
    if purged > 0 {
        println!("sharecraft-server: purged {purged} list recycle bin item(s)");
    }
    purged
}

async fn require_bin_access(
    state: &AppState,
    actor: &User,
    list: Uuid,
    needs: Perms,
) -> Result<(), ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, needs)?;
    let (row, _) = schema::guard_list(state, list).await?;
    if row.unavailable || !tables::storable_for_write(state, list).await? {
        return Err(ListError::Unavailable);
    }
    Ok(())
}

async fn purge_locked(
    state: &AppState,
    actor: Option<&User>,
    list: Uuid,
    item: Uuid,
    selected: Option<&records::DueListItem>,
    at: OffsetDateTime,
) -> Result<(), ListError> {
    let list_row = state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    if list_row.unavailable || !tables::storable_for_write(state, list).await? {
        return Err(ListError::Unavailable);
    }
    let current = state
        .db()
        .list_bin_item(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    if selected.is_some_and(|selected| !purge_selection_matches(&current, selected)) {
        return Err(AccessError::NotFound.into());
    }
    let previous = read_git_item(state, list, item)
        .await?
        .filter(deleted_item)
        .ok_or(AccessError::NotFound)?;
    if !purge_stage_allowed(actor.is_some(), previous.bin_stage.unwrap_or(1)) {
        return Err(AccessError::WrongPlace.into());
    }
    let author = actor.map_or_else(tree::server_author, tree::author_of);
    let mut purged = previous.clone();
    purged.purged = Some(Stamp {
        at: format_time(at)?,
        by: author,
    });
    purged.bin_stage = None;
    commit_bin(
        state,
        actor,
        list,
        item,
        &current.version,
        previous,
        purged,
        ListBinAction::Purge,
        selected.map(|selected| selected.deleted_at),
        at,
    )
    .await
    .map(drop)
}

#[allow(clippy::too_many_arguments)]
async fn commit_bin(
    state: &AppState,
    actor: Option<&User>,
    list: Uuid,
    item: Uuid,
    expected_version: &str,
    previous: ItemRecord,
    record: ItemRecord,
    action: ListBinAction,
    expected_deleted_at: Option<OffsetDateTime>,
    at: OffsetDateTime,
) -> Result<SavedItem, ListError> {
    state.db().list(list).await?.ok_or(AccessError::NotFound)?;
    let author = actor.map_or_else(tree::server_author, tree::author_of);
    let restore_needs = if previous.bin_stage.unwrap_or(1) == 2 {
        Perms::MANAGE_SITE
    } else {
        Perms::DELETE
    };
    let (message, event_kind, needs) = match action {
        ListBinAction::Delete => (
            format!("list: delete {item}"),
            Some("list.item.deleted"),
            Perms::DELETE,
        ),
        ListBinAction::Restore => (
            format!("list: restore {item}"),
            Some("list.item.restored"),
            restore_needs,
        ),
        ListBinAction::SecondStage => (format!("list: second stage {item}"), None, Perms::DELETE),
        ListBinAction::Purge => (
            format!("list: purge {item}"),
            Some("list.item.purged"),
            Perms::MANAGE_SITE,
        ),
    };
    let expected_tip = list_tip(state, list).await?;
    let revision = match write_git(
        state,
        author.clone(),
        message,
        list,
        expected_tip,
        vec![record.clone()],
        Vec::new(),
    )
    .await
    {
        Ok(revision) => revision,
        Err(error) => return Err(error),
    };
    let event = event_kind.map(|kind| NewEvent {
        kind,
        actor: actor.map(|actor| actor.id),
        subject: None,
        document: None,
        node: Some(NodeId(list)),
        detail: json!({ "list": list, "item": item, "items": 1 }),
    });
    match state
        .db()
        .write_list_bin(
            list,
            item,
            actor.map(|actor| actor.id),
            needs,
            expected_version,
            expected_deleted_at,
            &revision.to_string(),
            at,
            action,
            event,
        )
        .await
    {
        Ok(()) => {
            // A deleted or restored item changes what lookups of it show (D220).
            if matches!(action, ListBinAction::Delete | ListBinAction::Restore) {
                shown::queue(state, list, Some(item)).await;
            }
            Ok(SavedItem {
                item: record,
                version: revision.to_string(),
                flags: flags_or_log(state, list, item).await,
            })
        }
        Err(WriteRefused::Access(error)) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            Err(error.into())
        }
        Err(WriteRefused::Changed) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            if action == ListBinAction::Delete {
                changed(state, list, item).await
            } else {
                Err(AccessError::NotFound.into())
            }
        }
        Err(WriteRefused::Unique(constraint)) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            let map = state.lists_cache().map(state.db(), list).await?;
            Err(ListError::InvalidValue {
                column: unique_column(&map, constraint.as_deref()),
                reason: "That value is already used.".into(),
            })
        }
        Err(WriteRefused::Invalid {
            column,
            physical,
            constraint,
        }) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            let map = state.lists_cache().map(state.db(), list).await?;
            Err(ListError::InvalidValue {
                column: refused_column(&map, column, physical.as_deref(), constraint.as_deref()),
                reason: "The database refused that value.".into(),
            })
        }
        Err(WriteRefused::StructurePending) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            Err(ListError::StructurePending)
        }
        Err(WriteRefused::MissingTable) => {
            take_back(state, list, &author, &revision, Some(previous), item).await;
            Err(missing_table_error(state, list).await)
        }
        Err(WriteRefused::Failed(error) | WriteRefused::CommitOutcomeUnknown(error)) => {
            if let Err(mark_error) = state.db().mark_list_unavailable(list).await {
                eprintln!(
                    "sharecraft-server: list {list} could not be marked unavailable: {mark_error}"
                );
            }
            repair_after_allowed_failure(state, list);
            eprintln!("sharecraft-server: list {list} bin mirror failed after Git commit: {error}");
            Err(ListError::Unavailable)
        }
    }
}

async fn missing_table_error(state: &AppState, list: Uuid) -> ListError {
    match state.db().list_repair_state(list).await {
        Ok(Some(repair)) if !repair.tables_present => {
            if let Err(error) = state.db().mark_list_unavailable(list).await {
                eprintln!(
                    "sharecraft-server: list {list} could not be marked unavailable: {error}"
                );
            }
            ListError::Unavailable
        }
        Ok(_) => ListError::StructurePending,
        Err(error) => {
            eprintln!(
                "sharecraft-server: list {list} table presence could not be checked after 42P01: \
                 {error}"
            );
            ListError::StructurePending
        }
    }
}

fn live_item(item: &ItemRecord) -> bool {
    item.deleted.is_none() && item.purged.is_none()
}

fn deleted_item(item: &ItemRecord) -> bool {
    item.deleted.is_some() && item.purged.is_none()
}

fn title_column(resolved: &ResolvedType) -> Option<String> {
    resolved
        .root
        .fields
        .iter()
        .find(|field| matches!(field.column.kind, ColumnKind::Text { .. }))
        .map(|field| field.column.id.to_string())
}

fn item_title(item: &ItemRecord, column: Option<&str>) -> String {
    column
        .and_then(|column| item.values.get(column))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn purge_selection_matches(current: &records::ListBinRow, selected: &records::DueListItem) -> bool {
    current.item == selected.item
        && current.version == selected.version
        && current.deleted_at == selected.deleted_at
}

const fn purge_stage_allowed(manual: bool, stage: u8) -> bool {
    matches!(stage, 1 | 2) && (!manual || stage == 2)
}

/// The time of a bin action, cut to the microsecond PostgreSQL stores.
///
/// The same instant is written to the item's Git stamps (as RFC 3339 text) and bound to the
/// mirrored row, so a repair that parses the Git text rebuilds exactly the row value.
fn action_time() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.replace_nanosecond(now.nanosecond() / 1_000 * 1_000)
        .unwrap_or(now)
}

fn format_time(at: OffsetDateTime) -> Result<String, ListError> {
    at.format(&Rfc3339).map_err(git_error)
}

fn git_error(error: impl std::fmt::Display) -> ListError {
    revisions::CheckpointError::Git(revisions::GitError::new(error)).into()
}

fn restore_input(old: &ItemRecord, current: &ItemRecord) -> ItemInput {
    let mut values = old.values.clone();
    copy_missing(&mut values, &current.values);
    let mut groups = old.groups.clone();
    merge_missing_group_fields(&mut groups, &current.groups);
    ItemInput { values, groups }
}

fn restore_validation_previous(
    current: &ItemRecord,
    source: &ItemRecord,
    resolved: &ResolvedType,
) -> ItemRecord {
    let mut previous = current.clone();
    merge_restore_validation_groups(&resolved.root.groups, &mut previous.groups, &source.groups);
    previous
}

fn merge_restore_validation_groups(
    definitions: &[ResolvedGroup],
    target: &mut serde_json::Map<String, Value>,
    source: &serde_json::Map<String, Value>,
) {
    for definition in definitions {
        let key = definition.id.to_string();
        let Some(source_entries) = source.get(&key).and_then(Value::as_array) else {
            continue;
        };
        let target_entries = target
            .entry(key)
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(target_entries) = target_entries.as_array_mut() else {
            continue;
        };
        for source_entry in source_entries {
            let source_id = source_entry.get("id");
            if let Some(target_entry) = target_entries
                .iter_mut()
                .find(|entry| entry.get("id") == source_id)
            {
                merge_restore_validation_entry(definition, target_entry, source_entry);
            } else {
                target_entries.push(restore_validation_entry(definition, source_entry));
            }
        }
    }
}

fn merge_restore_validation_entry(definition: &ResolvedGroup, target: &mut Value, source: &Value) {
    let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) else {
        return;
    };
    let target_groups = target
        .entry("groups")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(target_groups) = target_groups.as_object_mut() else {
        return;
    };
    let source_groups = source
        .get("groups")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merge_restore_validation_groups(&definition.groups, target_groups, &source_groups);
}

fn restore_validation_entry(definition: &ResolvedGroup, source: &Value) -> Value {
    let source = source.as_object();
    let source_values = source
        .and_then(|entry| entry.get("values"))
        .and_then(Value::as_object);
    let mut values = serde_json::Map::new();
    for field in &definition.fields {
        if !field.uses.read_only {
            continue;
        }
        let key = field.column.id.to_string();
        if let Some(value) = source_values.and_then(|source| source.get(&key)) {
            values.insert(key, value.clone());
        }
    }
    let source_groups = source
        .and_then(|entry| entry.get("groups"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut groups = serde_json::Map::new();
    merge_restore_validation_groups(&definition.groups, &mut groups, &source_groups);
    json!({
        "id": source.and_then(|entry| entry.get("id")).cloned().unwrap_or(Value::Null),
        "values": values,
        "groups": groups,
    })
}

fn copy_missing(
    target: &mut serde_json::Map<String, Value>,
    current: &serde_json::Map<String, Value>,
) {
    for (key, value) in current {
        target.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

fn merge_missing_group_fields(
    target: &mut serde_json::Map<String, Value>,
    current: &serde_json::Map<String, Value>,
) {
    for (key, current_entries) in current {
        let Some(target_entries) = target.get_mut(key) else {
            target.insert(key.clone(), current_entries.clone());
            continue;
        };
        let (Some(target_entries), Some(current_entries)) =
            (target_entries.as_array_mut(), current_entries.as_array())
        else {
            continue;
        };
        for target_entry in target_entries {
            let Some(id) = target_entry.get("id") else {
                continue;
            };
            let Some(current_entry) = current_entries
                .iter()
                .find(|entry| entry.get("id") == Some(id))
            else {
                continue;
            };
            merge_missing_entry_fields(target_entry, current_entry);
        }
    }
}

fn merge_missing_entry_fields(target: &mut Value, current: &Value) {
    let (Some(target), Some(current)) = (target.as_object_mut(), current.as_object()) else {
        return;
    };
    if let Some(current_values) = current.get("values").and_then(Value::as_object) {
        let target_values = target
            .entry("values")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(target_values) = target_values.as_object_mut() {
            copy_missing(target_values, current_values);
        }
    }
    if let Some(current_groups) = current.get("groups").and_then(Value::as_object) {
        let target_groups = target
            .entry("groups")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(target_groups) = target_groups.as_object_mut() {
            merge_missing_group_fields(target_groups, current_groups);
        }
    }
}

/// Lookup target lists used by this list that the caller may currently view.
pub async fn readable_lists(
    state: &AppState,
    actor: &User,
    list: Uuid,
) -> Result<Vec<Uuid>, ListError> {
    let (_, resolved) = schema::guard_list(state, list).await?;
    let mut candidates = HashSet::new();
    lookup_lists(&resolved.root, &mut candidates);
    let mut readable = Vec::new();
    for candidate in candidates {
        if tree::visible(state.db(), actor, NodeId(candidate))
            .await
            .is_ok_and(|(_, access)| access.perms.contains(Perms::VIEW))
        {
            readable.push(candidate);
        }
    }
    readable.sort_unstable();
    Ok(readable)
}

/// Reads a newest-first PostgreSQL page of visible list items.
pub async fn page(
    state: &AppState,
    actor: &User,
    list: Uuid,
    offset: u32,
    limit: u32,
) -> Result<ItemPage, ListError> {
    let (_, access) = tree::visible(state.db(), actor, NodeId(list)).await?;
    tree::require(&access, Perms::VIEW)?;
    let (row, _) = schema::guard_list(state, list).await?;
    if row.unavailable {
        return Err(ListError::Unavailable);
    }
    let map = state.lists_cache().map(state.db(), list).await?;
    let items = state
        .db()
        .item_page(list, &map, i64::from(offset), i64::from(limit))
        .await?;
    let total = state.db().item_count(&map).await?;
    Ok(ItemPage { items, total })
}

async fn changed<T>(state: &AppState, list: Uuid, item: Uuid) -> Result<T, ListError> {
    let version = state
        .db()
        .item_version(list, item)
        .await?
        .ok_or(AccessError::NotFound)?;
    let current = read_git_item_at(state, list, item, &version)
        .await?
        .filter(live_item)
        .ok_or(AccessError::NotFound)?;
    let current = upgrade_for_display(state, list, current).await?;
    Err(ListError::ItemChanged {
        item: Box::new(current),
        version,
    })
}

async fn read_current_item(
    state: &AppState,
    list: Uuid,
    item: Uuid,
) -> Result<Option<ItemRecord>, ListError> {
    let Some(record) = read_git_item(state, list, item).await? else {
        return Ok(None);
    };
    if !live_item(&record) {
        return Ok(None);
    }
    upgrade_for_display(state, list, record).await.map(Some)
}

async fn upgrade_for_display(
    state: &AppState,
    list: Uuid,
    mut record: ItemRecord,
) -> Result<ItemRecord, ListError> {
    let (_, resolved) = schema::guard_list(state, list).await?;
    record.content_type = TypeRef {
        id: resolved.id,
        version: resolved.version,
    };
    // Values that do not convert are flagged where the item is saved, not when it is read.
    let map = state.lists_cache().map(state.db(), list).await?;
    drop(upgrade::upgrade_item_with(
        &resolved,
        &map.flips,
        &map.moves,
        &mut record,
    ));
    Ok(record)
}

async fn read_git_item(
    state: &AppState,
    list: Uuid,
    item: Uuid,
) -> Result<Option<ItemRecord>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.read_item(list, item))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn read_git_item_at(
    state: &AppState,
    list: Uuid,
    item: Uuid,
    version: &str,
) -> Result<Option<ItemRecord>, ListError> {
    let version = version.parse::<RevisionId>().map_err(git_error)?;
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.read_item_at(list, item, &version))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn read_accepted_git_item_at(
    state: &AppState,
    list: Uuid,
    item: Uuid,
    version: RevisionId,
) -> Result<Option<ItemRecord>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || read_accepted_item_at(store.as_ref(), list, item, &version))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

fn read_accepted_item_at(
    store: &dyn Checkpointer,
    list: Uuid,
    item: Uuid,
    version: &RevisionId,
) -> Result<Option<ItemRecord>, revisions::CheckpointError> {
    const CHUNK: usize = 100;
    let mut cursor = None;
    let mut skip_next = false;
    loop {
        let raw = store.item_history(list, item, cursor.as_ref(), CHUNK)?;
        if raw.is_empty() {
            return Ok(None);
        }
        let raw_len = raw.len();
        cursor = raw.last().map(|entry| entry.revision.clone());
        if accepted_versions(raw, item, &mut skip_next)
            .iter()
            .any(|entry| &entry.revision == version)
        {
            return store.read_item_at(list, item, version);
        }
        if raw_len < CHUNK {
            return Ok(None);
        }
    }
}

async fn list_tip(state: &AppState, list: Uuid) -> Result<Option<RevisionId>, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.list_tip(list))
        .await
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
        .map_err(ListError::from)
}

async fn write_git(
    state: &AppState,
    author: Author,
    message: String,
    list: Uuid,
    expected_tip: Option<RevisionId>,
    items: Vec<ItemRecord>,
    remove: Vec<Uuid>,
) -> Result<RevisionId, ListError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        store.write_list(&ListChange {
            author: &author,
            message: &message,
            list,
            expected_tip: expected_tip.as_ref(),
            list_record: None,
            items: &items,
            remove: &remove,
        })
    })
    .await
    .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?
    .map_err(ListError::from)
}

async fn take_back(
    state: &AppState,
    list: Uuid,
    author: &Author,
    revision: &RevisionId,
    previous: Option<ItemRecord>,
    item: Uuid,
) {
    let (items, remove) = previous.map_or_else(
        || (Vec::new(), vec![item]),
        |record| (vec![record], Vec::new()),
    );
    match write_git(
        state,
        author.clone(),
        format!("list: take back {item}"),
        list,
        Some(revision.clone()),
        items,
        remove,
    )
    .await
    {
        Ok(tip) => {
            if let Err(error) = state.db().mark_list_synced(list, &tip.to_string()).await {
                eprintln!(
                    "sharecraft-server: list {list} take-back tip could not be recorded: {error}"
                );
                let _ = state.db().mark_list_unavailable(list).await;
                repair_after_allowed_failure(state, list);
            }
        }
        Err(error) => {
            eprintln!("sharecraft-server: could not take back list item {item}: {error}");
            let _ = state.db().mark_list_unavailable(list).await;
            repair_after_allowed_failure(state, list);
        }
    }
}

fn item_bytes(item: &ItemRecord) -> Result<usize, ListError> {
    let mut bytes = serde_json::to_vec_pretty(item)
        .map_err(|error| revisions::CheckpointError::Git(revisions::GitError::new(error)))?;
    bytes.push(b'\n');
    Ok(bytes.len())
}

async fn refuse_taken_entry_ids(
    state: &AppState,
    map: &records::ListMap,
    item: Uuid,
    root: &ResolvedGroup,
    checked: &ItemRecord,
    previous: Option<&ItemRecord>,
) -> Result<(), ListError> {
    let mut incoming = HashMap::<Uuid, HashSet<Uuid>>::new();
    collect_entry_ids(&root.groups, &checked.groups, &mut incoming);
    let mut previous_ids = HashMap::<Uuid, HashSet<Uuid>>::new();
    if let Some(previous) = previous {
        collect_entry_ids(&root.groups, &previous.groups, &mut previous_ids);
    }
    let incoming = entry_ids_not_in_previous(incoming, &previous_ids);
    if incoming.is_empty() {
        return Ok(());
    }
    for (group, ids) in incoming {
        // A repeating group whose table is not built yet holds no other item's entries;
        // `finish` or the mirror write then answers `structure_pending`.
        if !group_has_table(map, group) {
            continue;
        }
        let ids = ids.into_iter().collect::<Vec<_>>();
        if state
            .db()
            .group_entry_ids_taken(map, group, item, &ids)
            .await?
        {
            return Err(ListError::InvalidValue {
                column: group,
                reason: "entry_id_taken".into(),
            });
        }
    }
    Ok(())
}

fn entry_ids_not_in_previous(
    mut incoming: HashMap<Uuid, HashSet<Uuid>>,
    previous: &HashMap<Uuid, HashSet<Uuid>>,
) -> HashMap<Uuid, HashSet<Uuid>> {
    incoming.retain(|group, ids| {
        if let Some(previous) = previous.get(group) {
            ids.retain(|id| !previous.contains(id));
        }
        !ids.is_empty()
    });
    incoming
}

fn group_has_table(map: &records::ListMap, group: Uuid) -> bool {
    map.groups
        .get(&group)
        .is_some_and(|mapping| mapping.repeating && mapping.group_no.is_some())
}

/// Collects the entry ids of repeating groups, which have their own mirror tables.
/// A single group's entry lives in its parent's row, so its id is never checked, but the
/// repeating groups nested inside it are.
fn collect_entry_ids(
    definitions: &[ResolvedGroup],
    groups: &serde_json::Map<String, Value>,
    found: &mut HashMap<Uuid, HashSet<Uuid>>,
) {
    for definition in definitions {
        let Some(entries) = groups
            .get(&definition.id.to_string())
            .and_then(Value::as_array)
        else {
            continue;
        };
        for entry in entries {
            if definition.repeating
                && let Some(id) = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
            {
                found.entry(definition.id).or_default().insert(id);
            }
            if let Some(nested) = entry.get("groups").and_then(Value::as_object) {
                collect_entry_ids(&definition.groups, nested, found);
            }
        }
    }
}

fn unique_column(map: &records::ListMap, constraint: Option<&str>) -> Uuid {
    constraint_column(map, constraint)
}

fn refused_column(
    map: &records::ListMap,
    column: Option<Uuid>,
    physical: Option<&str>,
    constraint: Option<&str>,
) -> Uuid {
    column.unwrap_or_else(|| {
        physical_column(map, physical).unwrap_or_else(|| constraint_column(map, constraint))
    })
}

fn physical_column(map: &records::ListMap, physical: Option<&str>) -> Option<Uuid> {
    let number = physical?
        .strip_suffix("_shown")
        .unwrap_or(physical?)
        .strip_prefix("c_")?
        .parse::<i32>()
        .ok()?;
    map.columns
        .values()
        .find(|column| column.column_no == number)
        .map(|column| column.column)
}

fn constraint_column(map: &records::ListMap, constraint: Option<&str>) -> Uuid {
    map.columns
        .values()
        .find(|column| {
            let table = column.group.map_or_else(
                || records::item_table(map.table_no),
                |group| {
                    map.groups
                        .get(&group)
                        .and_then(|group| group.group_no)
                        .map_or_else(String::new, |group| {
                            records::group_table(map.table_no, group)
                        })
                },
            );
            let prefix = format!("{table}_c_{}", column.column_no);
            constraint.is_some_and(|constraint| {
                constraint
                    .strip_prefix(&prefix)
                    .is_some_and(|suffix| suffix.starts_with('_'))
            })
        })
        .map_or_else(Uuid::nil, |column| column.column)
}

async fn lookup_targets(
    state: &AppState,
    actor: &User,
    resolved: &ResolvedType,
    input: &ItemInput,
    previous: Option<&ItemRecord>,
) -> Result<HashMap<Uuid, String>, ListError> {
    let mut wanted = Vec::new();
    collect_lookups(
        &resolved.root,
        &input.values,
        &input.groups,
        previous.map(|item| &item.values),
        previous.map(|item| &item.groups),
        &mut wanted,
    );
    let mut targets = HashMap::new();
    for (column, target_list, shown, target_item) in wanted {
        let (_, access) = tree::visible(state.db(), actor, NodeId(target_list))
            .await
            .map_err(|_| ListError::InvalidValue {
                column,
                reason: "Choose an item from a readable list.".into(),
            })?;
        tree::require(&access, Perms::VIEW).map_err(|_| ListError::InvalidValue {
            column,
            reason: "Choose an item from a readable list.".into(),
        })?;
        let map = state.lists_cache().map(state.db(), target_list).await?;
        let text = state
            .db()
            .lookup_shown(target_list, &map, shown, target_item)
            .await?
            .ok_or(ListError::InvalidValue {
                column,
                reason: "Choose a readable item.".into(),
            })?;
        targets.insert(target_item, text);
    }
    Ok(targets)
}

fn collect_lookups(
    group: &ResolvedGroup,
    values: &serde_json::Map<String, Value>,
    groups: &serde_json::Map<String, Value>,
    previous_values: Option<&serde_json::Map<String, Value>>,
    previous_groups: Option<&serde_json::Map<String, Value>>,
    out: &mut Vec<(Uuid, Uuid, Uuid, Uuid)>,
) {
    for field in &group.fields {
        if let ColumnKind::Lookup { list, shown } = field.column.kind
            && !field.uses.read_only
            && let Some(item) = values
                .get(&field.column.id.to_string())
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
            && previous_values
                .and_then(|values| values.get(&field.column.id.to_string()))
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                != Some(item)
        {
            out.push((field.column.id, list, shown, item));
        }
    }
    for nested in &group.groups {
        if let Some(entries) = groups.get(&nested.id.to_string()).and_then(Value::as_array) {
            for entry in entries {
                let empty_values = serde_json::Map::new();
                let empty_groups = serde_json::Map::new();
                let values = entry
                    .get("values")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_values);
                let groups = entry
                    .get("groups")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_groups);
                let entry_id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok());
                let previous = previous_groups
                    .and_then(|groups| groups.get(&nested.id.to_string()))
                    .and_then(Value::as_array)
                    .and_then(|entries| {
                        if nested.repeating {
                            entries.iter().find(|entry| {
                                entry
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .and_then(|id| Uuid::parse_str(id).ok())
                                    == entry_id
                            })
                        } else {
                            entries.first().filter(|entry| {
                                entry_id.is_none()
                                    || entry
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .and_then(|id| Uuid::parse_str(id).ok())
                                        == entry_id
                            })
                        }
                    });
                collect_lookups(
                    nested,
                    values,
                    groups,
                    previous
                        .and_then(|entry| entry.get("values"))
                        .and_then(Value::as_object),
                    previous
                        .and_then(|entry| entry.get("groups"))
                        .and_then(Value::as_object),
                    out,
                );
            }
        }
    }
}

fn lookup_lists(group: &ResolvedGroup, out: &mut HashSet<Uuid>) {
    for field in &group.fields {
        if let ColumnKind::Lookup { list, .. } = field.column.kind {
            out.insert(list);
        }
    }
    for nested in &group.groups {
        lookup_lists(nested, out);
    }
}

/// Schedules the authoritative Git state to repair one list after an allowed write failed.
fn repair_after_allowed_failure(state: &AppState, list: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = super::reconcile::repair_list(&state, list).await {
            eprintln!("sharecraft-server: background repair of list {list} failed: {error}");
        }
    });
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use records::{ColumnMap, GroupMap, ListMap};
    use revisions::{
        Author, ColumnKind, ColumnRecord, FieldUse, Level, ListChange, RevisionStore, Stamp,
    };
    use serde_json::{Map, Value, json};
    use uuid::Uuid;

    use super::{
        accepted_versions, changed_fields, changed_from, collect_entry_ids, collect_lookups,
        decode_bin_cursor, encode_bin_cursor, entry_ids_not_in_previous, group_has_table,
        purge_selection_matches, purge_stage_allowed, read_accepted_item_at, refused_column,
        restore_input,
    };
    use crate::lists::{ResolvedField, ResolvedGroup};

    #[test]
    fn bin_cursor_round_trips_its_keyset() {
        let row = records::ListBinRow {
            item: Uuid::new_v4(),
            version: "version".into(),
            deleted_at: time::OffsetDateTime::from_unix_timestamp_nanos(1_234_567_890_123)
                .expect("timestamp"),
            stage: 1,
        };

        assert_eq!(
            decode_bin_cursor(&encode_bin_cursor(&row)),
            Some((row.deleted_at, row.item))
        );
    }

    #[test]
    fn timed_purge_requires_the_selected_version_and_deletion() {
        let item = Uuid::new_v4();
        let deleted_at = time::OffsetDateTime::from_unix_timestamp(1_000).expect("timestamp");
        let due = records::DueListItem {
            list: Uuid::new_v4(),
            item,
            version: "old".into(),
            deleted_at,
            stage: 2,
        };
        let mut current = records::ListBinRow {
            item,
            version: "old".into(),
            deleted_at,
            stage: 2,
        };
        assert!(purge_selection_matches(&current, &due));
        current.version = "restored-and-deleted-again".into();
        assert!(!purge_selection_matches(&current, &due));
        current.version = "old".into();
        current.deleted_at += time::Duration::seconds(1);
        assert!(!purge_selection_matches(&current, &due));
    }

    #[test]
    fn timed_purge_accepts_either_stage_but_manual_purge_needs_stage_two() {
        assert!(purge_stage_allowed(false, 1));
        assert!(purge_stage_allowed(false, 2));
        assert!(!purge_stage_allowed(true, 1));
        assert!(purge_stage_allowed(true, 2));
    }

    #[test]
    fn only_new_entry_ids_need_a_mirror_check() {
        let lines = Uuid::new_v4();
        let serials = Uuid::new_v4();
        let kept = Uuid::new_v4();
        let added = Uuid::new_v4();
        let previous = HashMap::from([(lines, HashSet::from([kept]))]);
        let incoming = HashMap::from([
            (lines, HashSet::from([kept, added])),
            (serials, HashSet::from([kept])),
        ]);

        assert_eq!(
            entry_ids_not_in_previous(incoming, &previous),
            HashMap::from([
                (lines, HashSet::from([added])),
                (serials, HashSet::from([kept])),
            ])
        );
    }

    fn group(repeating: bool, groups: Vec<ResolvedGroup>) -> ResolvedGroup {
        ResolvedGroup {
            id: Uuid::new_v4(),
            name: "Group".into(),
            repeating,
            fields: Vec::new(),
            groups,
        }
    }

    #[test]
    fn only_repeating_groups_give_entry_ids_to_check() {
        let inner_single = group(false, Vec::new());
        let inner_repeating = group(true, Vec::new());
        let lines = group(true, vec![inner_single.clone(), inner_repeating.clone()]);
        let details_repeating = group(true, Vec::new());
        let details = group(false, vec![details_repeating.clone()]);
        let [
            line,
            inner_single_entry,
            inner_line,
            details_entry,
            detail_line,
        ] = std::array::from_fn(|_| Uuid::new_v4());
        let groups = json!({
            lines.id.to_string(): [{
                "id": line.to_string(),
                "values": {},
                "groups": {
                    inner_single.id.to_string(): [
                        {"id": inner_single_entry.to_string(), "values": {}, "groups": {}}
                    ],
                    inner_repeating.id.to_string(): [
                        {"id": inner_line.to_string(), "values": {}, "groups": {}}
                    ]
                }
            }],
            details.id.to_string(): [{
                "id": details_entry.to_string(),
                "values": {},
                "groups": {
                    details_repeating.id.to_string(): [
                        {"id": detail_line.to_string(), "values": {}, "groups": {}}
                    ]
                }
            }]
        });
        let mut found = HashMap::new();

        collect_entry_ids(
            &[lines.clone(), details],
            groups.as_object().expect("groups"),
            &mut found,
        );

        assert_eq!(
            found,
            HashMap::from([
                (lines.id, HashSet::from([line])),
                (inner_repeating.id, HashSet::from([inner_line])),
                (details_repeating.id, HashSet::from([detail_line])),
            ])
        );
    }

    #[test]
    fn only_groups_with_a_table_are_checked_in_the_mirror() {
        let list = Uuid::new_v4();
        let [built, unbuilt, single, unmapped] = std::array::from_fn(|_| Uuid::new_v4());
        let mapping = |group, repeating, group_no| GroupMap {
            group,
            parent_group: None,
            repeating,
            group_no,
            item_indexed: true,
            parent_indexed: false,
        };
        let map = ListMap {
            list,
            table_no: 7,
            next_column: 2,
            next_group: 3,
            structure_pending: false,
            item_exists: true,
            columns: HashMap::new(),
            groups: HashMap::from([
                (built, mapping(built, true, Some(2))),
                (unbuilt, mapping(unbuilt, true, None)),
                (single, mapping(single, false, None)),
            ]),
            rules: Vec::new(),
            refill_pending: false,
            flips: Vec::new(),
            moves: Vec::new(),
        };

        assert!(group_has_table(&map, built));
        assert!(!group_has_table(&map, unbuilt));
        assert!(!group_has_table(&map, single));
        assert!(!group_has_table(&map, unmapped));
    }

    #[test]
    fn every_refusal_names_its_column() {
        let list = Uuid::new_v4();
        let item_column = Uuid::new_v4();
        let group = Uuid::new_v4();
        let group_column = Uuid::new_v4();
        let map = ListMap {
            list,
            table_no: 7,
            next_column: 4,
            next_group: 3,
            structure_pending: false,
            item_exists: true,
            columns: HashMap::from([
                (
                    item_column,
                    ColumnMap {
                        column: item_column,
                        group: None,
                        column_no: 2,
                        pg_type: "numeric".into(),
                        indexed: false,
                        unique: false,
                    },
                ),
                (
                    group_column,
                    ColumnMap {
                        column: group_column,
                        group: Some(group),
                        column_no: 3,
                        pg_type: "numeric".into(),
                        indexed: false,
                        unique: false,
                    },
                ),
            ]),
            groups: HashMap::from([(
                group,
                GroupMap {
                    group,
                    parent_group: None,
                    repeating: true,
                    group_no: Some(2),
                    item_indexed: true,
                    parent_indexed: false,
                },
            )]),
            rules: Vec::new(),
            refill_pending: false,
            flips: Vec::new(),
            moves: Vec::new(),
        };

        assert_eq!(
            refused_column(&map, None, None, Some("lt_7_c_2_check")),
            item_column
        );
        assert_eq!(
            refused_column(&map, None, None, Some("lt_7_g_2_c_3_check")),
            group_column
        );
        assert_eq!(
            refused_column(
                &map,
                Some(item_column),
                Some("c_3"),
                Some("lt_7_g_2_c_3_check")
            ),
            item_column
        );
        assert_eq!(refused_column(&map, None, Some("c_2"), None), item_column);
        assert_eq!(refused_column(&map, None, Some("c_3"), None), group_column);
        assert_eq!(
            refused_column(&map, None, None, Some("lt_7_pkey")),
            Uuid::nil()
        );
    }

    #[test]
    fn changed_fields_names_groups() {
        let list = Uuid::new_v4();
        let item = Uuid::new_v4();
        let title = Uuid::new_v4();
        let unchanged = Uuid::new_v4();
        let lines = Uuid::new_v4();
        let stamp = Stamp {
            at: "2026-12-04T12:00:00Z".into(),
            by: Author {
                id: Uuid::new_v4().to_string(),
                name: "Ann".into(),
            },
        };
        let old = revisions::ItemRecord {
            schema: 1,
            id: item,
            list,
            content_type: revisions::TypeRef {
                id: Uuid::new_v4(),
                version: 1,
            },
            values: json!({
                (title.to_string()): "Before",
                (unchanged.to_string()): "10.00"
            })
            .as_object()
            .expect("values")
            .clone(),
            groups: json!({
                (lines.to_string()): [{
                    "id": Uuid::new_v4(),
                    "values": { (unchanged.to_string()): "10.00" },
                    "groups": {}
                }]
            })
            .as_object()
            .expect("groups")
            .clone(),
            created: stamp,
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        };
        let mut new = old.clone();
        new.values.insert(title.to_string(), json!("After"));
        new.groups
            .get_mut(&lines.to_string())
            .and_then(serde_json::Value::as_array_mut)
            .expect("line entries")
            .push(json!({
                "id": Uuid::new_v4(),
                "values": { (unchanged.to_string()): "10.00" },
                "groups": {}
            }));

        let changed = changed_fields(&old, &new);

        assert_eq!(changed.len(), 2);
        assert!(changed.contains(&title));
        assert!(changed.contains(&lines));
        assert!(!changed.contains(&unchanged));
    }

    fn item_record(
        values: serde_json::Map<String, Value>,
        groups: serde_json::Map<String, Value>,
    ) -> revisions::ItemRecord {
        revisions::ItemRecord {
            schema: 1,
            id: Uuid::new_v4(),
            list: Uuid::new_v4(),
            content_type: revisions::TypeRef {
                id: Uuid::new_v4(),
                version: 1,
            },
            values,
            groups,
            created: Stamp {
                at: "2026-12-04T12:00:00Z".into(),
                by: Author {
                    id: Uuid::new_v4().to_string(),
                    name: "Ann".into(),
                },
            },
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }

    #[test]
    fn changed_fields_treats_missing_as_empty() {
        let empty_column = Uuid::new_v4();
        let filled_column = Uuid::new_v4();
        let empty_group = Uuid::new_v4();
        let old = item_record(Map::new(), Map::new());
        let new = item_record(
            json!({
                (empty_column.to_string()): null,
                (filled_column.to_string()): "value"
            })
            .as_object()
            .expect("values")
            .clone(),
            json!({ (empty_group.to_string()): [] })
                .as_object()
                .expect("groups")
                .clone(),
        );

        assert_eq!(changed_fields(&old, &new), vec![filled_column]);
    }

    #[test]
    fn first_version_lists_only_fields_with_values() {
        let empty_column = Uuid::new_v4();
        let filled_column = Uuid::new_v4();
        let empty_group = Uuid::new_v4();
        let new = item_record(
            json!({
                (empty_column.to_string()): null,
                (filled_column.to_string()): "value"
            })
            .as_object()
            .expect("values")
            .clone(),
            json!({ (empty_group.to_string()): [] })
                .as_object()
                .expect("groups")
                .clone(),
        );

        assert_eq!(changed_from(None, &new), vec![filled_column]);
    }

    #[test]
    fn restore_keeps_fields_added_since() {
        let title = Uuid::new_v4();
        let required_since = Uuid::new_v4();
        let group_since = Uuid::new_v4();
        let old = item_record(
            json!({ (title.to_string()): "Old title" })
                .as_object()
                .expect("values")
                .clone(),
            Map::new(),
        );
        let current = item_record(
            json!({
                (title.to_string()): "Current title",
                (required_since.to_string()): "required value"
            })
            .as_object()
            .expect("values")
            .clone(),
            json!({ (group_since.to_string()): [{
                "id": Uuid::new_v4(), "values": {}, "groups": {}
            }] })
            .as_object()
            .expect("groups")
            .clone(),
        );

        let input = restore_input(&old, &current);

        assert_eq!(
            input.values.get(&title.to_string()),
            Some(&json!("Old title"))
        );
        assert_eq!(
            input.values.get(&required_since.to_string()),
            Some(&json!("required value"))
        );
        assert_eq!(
            input.groups.get(&group_since.to_string()),
            current.groups.get(&group_since.to_string())
        );
    }

    #[test]
    fn taken_back_save_is_not_an_accepted_item_version() {
        let dir = tempfile::tempdir().expect("temp directory");
        let store = RevisionStore::open(&dir.path().join("lib.git")).expect("store");
        let list = Uuid::new_v4();
        let item = Uuid::new_v4();
        let author = Author {
            id: Uuid::new_v4().to_string(),
            name: "Ann".into(),
        };
        let mut original = item_record(
            json!({ (Uuid::new_v4().to_string()): "original" })
                .as_object()
                .expect("values")
                .clone(),
            Map::new(),
        );
        original.list = list;
        original.id = item;
        let add_message = format!("list: add {item}");
        let add = store
            .write_list(&ListChange {
                author: &author,
                message: &add_message,
                list,
                expected_tip: None,
                list_record: None,
                items: &[original.clone()],
                remove: &[],
            })
            .expect("add");
        let mut refused = original.clone();
        refused.modified = Some(original.created.clone());
        let change_message = format!("list: change {item}");
        let refused_version = store
            .write_list(&ListChange {
                author: &author,
                message: &change_message,
                list,
                expected_tip: Some(&add),
                list_record: None,
                items: &[refused],
                remove: &[],
            })
            .expect("refused save");
        let take_back_message = format!("list: take back {item}");
        store
            .write_list(&ListChange {
                author: &author,
                message: &take_back_message,
                list,
                expected_tip: Some(&refused_version),
                list_record: None,
                items: &[original],
                remove: &[],
            })
            .expect("take back");

        assert!(
            read_accepted_item_at(&store, list, item, &refused_version)
                .expect("history")
                .is_none()
        );
        assert!(
            read_accepted_item_at(&store, list, item, &add)
                .expect("history")
                .is_some()
        );
    }

    #[test]
    fn history_skips_take_back_and_the_save_it_reversed() {
        let item = Uuid::new_v4();
        let author = Author {
            id: Uuid::new_v4().to_string(),
            name: "Ann".into(),
        };
        let version = |digit: char, message: String| revisions::ItemVersion {
            revision: std::iter::repeat_n(digit, 40)
                .collect::<String>()
                .parse()
                .expect("revision"),
            at: "2026-12-04T12:00:00Z".into(),
            by: author.clone(),
            message,
        };
        let raw = vec![
            version('4', format!("list: change {item}")),
            version('3', format!("list: take back {item}")),
            version('2', format!("list: change {item}")),
            version('1', format!("list: add {item}")),
        ];
        let mut skip_next = false;

        let accepted = accepted_versions(raw, item, &mut skip_next);

        assert_eq!(
            accepted
                .iter()
                .map(|version| version.revision.to_string())
                .collect::<Vec<_>>(),
            vec!["4".repeat(40), "1".repeat(40)]
        );
        assert!(!skip_next);
    }

    #[test]
    fn collect_lookups_treats_missing_values_or_groups_as_empty() {
        let lookup = Uuid::new_v4();
        let target_list = Uuid::new_v4();
        let shown = Uuid::new_v4();
        let target_item = Uuid::new_v4();
        let nested_id = Uuid::new_v4();
        let previous_entry = Uuid::new_v4();
        let replacement_entry = Uuid::new_v4();
        let stamp = Stamp {
            at: "2026-12-04T12:00:00Z".into(),
            by: Author {
                id: Uuid::new_v4().to_string(),
                name: "Ann".into(),
            },
        };
        let field = ResolvedField {
            column: ColumnRecord {
                schema: 1,
                id: lookup,
                level: Level::Org,
                name: "Lookup".into(),
                description: String::new(),
                group: String::new(),
                kind: ColumnKind::Lookup {
                    list: target_list,
                    shown,
                },
                created: stamp,
                changed: None,
                replaced_by: None,
            },
            uses: FieldUse {
                column: lookup,
                required: false,
                hidden: false,
                default: None,
                read_only: false,
                indexed: false,
                unique: false,
            },
        };
        let root = ResolvedGroup {
            id: Uuid::new_v4(),
            name: "Root".into(),
            repeating: false,
            fields: Vec::new(),
            groups: vec![ResolvedGroup {
                id: nested_id,
                name: "Nested".into(),
                repeating: false,
                fields: vec![field],
                groups: Vec::new(),
            }],
        };
        let groups = json!({
            (nested_id.to_string()): [
                {
                    "id": replacement_entry,
                    "values": { (lookup.to_string()): { "id": target_item } }
                }
            ]
        });
        let previous_groups = json!({
            (nested_id.to_string()): [{
                "id": previous_entry,
                "values": { (lookup.to_string()): { "id": target_item } },
                "groups": {}
            }]
        });
        let mut wanted = Vec::new();

        collect_lookups(
            &root,
            &Map::new(),
            groups.as_object().expect("groups object"),
            None,
            previous_groups.as_object(),
            &mut wanted,
        );

        assert_eq!(wanted, vec![(lookup, target_list, shown, target_item)]);
    }
}
