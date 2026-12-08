//! List settings and item records, each list versioned on its own Git ref.

use std::collections::{HashMap, HashSet};

use gix::object::tree::EntryKind;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::schema::{commit_on_ref, ref_tip};
use crate::sites::{file_bytes, read_sharded};
use crate::store::{RevisionStore, corrupt, read_blob, ref_target, valid_author};
use crate::tree::{Stamp, shard};
use crate::{Author, CheckpointError, GitError, RevisionId};

const RECORD_SCHEMA: u32 = 1;
const MAX_ITEM_BYTES: usize = 1024 * 1024;

/// The independent ref holding `list` and its items.
#[must_use]
pub fn list_ref(list: Uuid) -> String {
    format!("refs/sharecraft/lists/{list}")
}

/// A list's durable settings, stored at `lists/<list>/list.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListRecord {
    /// Format version; currently 1.
    pub schema: u32,
    /// The list's tree-node identifier.
    pub id: Uuid,
    /// The site containing the list.
    pub site: Uuid,
    /// The one content type used by the list.
    pub content_type: Uuid,
    /// Home database; `main` in the first slice.
    pub database: String,
    /// What the list is for.
    pub description: String,
    /// When and by whom it was created.
    pub created: Stamp,
    /// Views shared with everyone who can open the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<crate::ViewRecord>,
    /// The shared view selected when a person has no remembered choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_view: Option<Uuid>,
    /// Optimistic version for changes to shared views.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub views_version: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The content type and version against which an item was saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeRef {
    /// The content type.
    pub id: Uuid,
    /// Its structure version.
    pub version: u32,
}

/// One item in a list, stored as a JSON file under that list's folder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ItemRecord {
    /// Format version; currently 1.
    pub schema: u32,
    /// The item's lasting identifier.
    pub id: Uuid,
    /// The list containing it.
    pub list: Uuid,
    /// The type and version used to interpret its fields.
    #[serde(rename = "type")]
    pub content_type: TypeRef,
    /// Values keyed by column identifier.
    pub values: Map<String, Value>,
    /// Group entries keyed by group identifier.
    pub groups: Map<String, Value>,
    /// When and by whom it was created.
    pub created: Stamp,
    /// Its latest ordinary change, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<Stamp>,
    /// When and by whom it was deleted, if it is in the list's bin.
    pub deleted: Option<Stamp>,
    /// Recycle-bin stage, when explicitly recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_stage: Option<u8>,
    /// When and by whom it was purged; the item remains as a tombstone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged: Option<Stamp>,
}

/// One atomic change to a list record and its item files.
#[derive(Clone, Debug)]
pub struct ListChange<'a> {
    /// Who made the change; the commit author.
    pub author: &'a Author,
    /// Commit message.
    pub message: &'a str,
    /// The list whose independent ref changes.
    pub list: Uuid,
    /// The list ref tip from which the change was prepared.
    pub expected_tip: Option<&'a RevisionId>,
    /// Replacement list record, when its settings change.
    pub list_record: Option<&'a ListRecord>,
    /// Item records to add or replace.
    pub items: &'a [ItemRecord],
    /// Item files to remove outright during take-back of a create.
    pub remove: &'a [Uuid],
}

/// A commit that changed an item's file.
#[derive(Clone, Debug, PartialEq)]
pub struct ItemVersion {
    /// The list commit.
    pub revision: RevisionId,
    /// Commit time in strict ISO 8601 form.
    pub at: String,
    /// Commit author.
    pub by: Author,
    /// Commit message without its final newline.
    pub message: String,
}

/// Whether a repair snapshot covers every current item or only changes after a synced tip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListRepairScope {
    /// The database mirror must be compared with every current non-purged item.
    Full,
    /// Only the returned changed and removed items need to be compared.
    Incremental,
}

/// One current non-purged item and the accepted list commit mirrored as its version.
#[derive(Clone, Debug, PartialEq)]
pub struct VersionedItem {
    /// The current authoritative item file.
    pub item: ItemRecord,
    /// The newest accepted change that produced this state.
    pub version: ItemVersion,
}

/// The authoritative item changes needed to repair one list mirror.
#[derive(Clone, Debug, PartialEq)]
pub struct ListRepairSnapshot {
    /// Whether this is a full or incremental comparison.
    pub scope: ListRepairScope,
    /// Current items whose versions must be compared with PostgreSQL.
    pub items: Vec<VersionedItem>,
    /// Items removed or purged since the incremental base.
    pub removed: Vec<Uuid>,
    /// The list-ref tip represented by this snapshot.
    pub tip: RevisionId,
}

/// Applies the shared take-back rule to one item change, newest first.
///
/// A `list: take back <item>` change and the immediately older change it reverses are both
/// rejected. Other changes are accepted. History additionally selects ordinary add/change
/// messages from the accepted changes, while repair also keeps list-bin actions.
#[must_use]
pub fn accepted_item_change(version: &ItemVersion, item: Uuid, skip_next: &mut bool) -> bool {
    if *skip_next {
        *skip_next = false;
        return false;
    }
    if version.message == format!("list: take back {item}") {
        *skip_next = true;
        return false;
    }
    true
}

impl ListRecord {
    fn problem(&self, list: Uuid) -> Option<String> {
        if self.schema != RECORD_SCHEMA {
            return Some(format!("unknown schema {}", self.schema));
        }
        if self.id != list {
            return Some(format!("list record {} belongs to {list}", self.id));
        }
        if self.database != "main" {
            return Some(format!("unknown database {:?}", self.database));
        }
        None
    }
}

impl ItemRecord {
    fn problem(&self, list: Uuid) -> Option<String> {
        if self.schema != RECORD_SCHEMA {
            return Some(format!("unknown schema {}", self.schema));
        }
        if self.list != list {
            return Some(format!("item {} belongs to list {}", self.id, self.list));
        }
        if self.content_type.version == 0 {
            return Some("content type version is zero".into());
        }
        if self
            .bin_stage
            .is_some_and(|stage| !(1..=2).contains(&stage))
        {
            return Some("recycle-bin stage is not 1 or 2".into());
        }
        if self
            .values
            .keys()
            .chain(self.groups.keys())
            .any(|key| Uuid::parse_str(key).is_err())
        {
            return Some("a value or group key is not a UUID".into());
        }
        None
    }
}

fn list_record_path(list: Uuid) -> String {
    format!("lists/{list}/list.json")
}

fn items_dir(list: Uuid) -> String {
    format!("lists/{list}/items")
}

fn item_path(list: Uuid, item: Uuid) -> String {
    format!("{}/{}/{item}.json", items_dir(list), shard(item))
}

fn parse_list_record(
    commit: &gix::Commit<'_>,
    list: Uuid,
    bytes: &[u8],
) -> Result<ListRecord, CheckpointError> {
    let path = list_record_path(list);
    let record: ListRecord = serde_json::from_slice(bytes)
        .map_err(|error| corrupt(commit, format!("{path} cannot be read: {error}")))?;
    if let Some(problem) = record.problem(list) {
        return Err(corrupt(commit, format!("{path}: {problem}")));
    }
    Ok(record)
}

fn parse_item(
    commit: &gix::Commit<'_>,
    path: &str,
    bytes: &[u8],
) -> Result<ItemRecord, CheckpointError> {
    let record: ItemRecord = serde_json::from_slice(bytes)
        .map_err(|error| corrupt(commit, format!("{path} cannot be read: {error}")))?;
    if let Some(problem) = record.problem(record.list) {
        return Err(corrupt(commit, format!("{path}: {problem}")));
    }
    if item_path(record.list, record.id) != path {
        return Err(corrupt(
            commit,
            format!("{path} holds item {} of list {}", record.id, record.list),
        ));
    }
    Ok(record)
}

fn read_item_from_commit(
    commit: &gix::Commit<'_>,
    list: Uuid,
    item: Uuid,
) -> Result<Option<ItemRecord>, CheckpointError> {
    let path = item_path(list, item);
    read_blob(&commit.tree()?, &path)?
        .map(|bytes| parse_item(commit, &path, &bytes))
        .transpose()
}

fn blob_id(commit: &gix::Commit<'_>, path: &str) -> Result<Option<gix::ObjectId>, GitError> {
    Ok(commit
        .tree()?
        .lookup_entry_by_path(path)?
        .map(|entry| entry.object_id()))
}

fn tree_entries(
    repo: &gix::Repository,
    tree: Option<gix::ObjectId>,
    want_tree: bool,
) -> Result<HashMap<String, gix::ObjectId>, GitError> {
    let Some(tree) = tree else {
        return Ok(HashMap::new());
    };
    let tree = repo.find_object(tree)?.into_tree();
    let mut entries = HashMap::new();
    for entry in tree.iter() {
        let entry = entry.map_err(GitError::new)?;
        if entry.mode().is_tree() == want_tree {
            entries.insert(entry.filename().to_string(), entry.object_id());
        }
    }
    Ok(entries)
}

fn changed_item_ids(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
    parent: Option<&gix::Commit<'_>>,
    list: Uuid,
) -> Result<Vec<Uuid>, GitError> {
    let dir = items_dir(list);
    let current_dir = blob_id(commit, &dir)?;
    let parent_dir = parent
        .map(|parent| blob_id(parent, &dir))
        .transpose()?
        .flatten();
    if current_dir == parent_dir {
        return Ok(Vec::new());
    }
    let current_shards = tree_entries(repo, current_dir, true)?;
    let parent_shards = tree_entries(repo, parent_dir, true)?;
    let mut shards = current_shards
        .keys()
        .chain(parent_shards.keys())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    shards.sort_unstable();
    let mut changed = Vec::new();
    for shard in shards {
        let current = current_shards.get(&shard).copied();
        let parent = parent_shards.get(&shard).copied();
        if current == parent {
            continue;
        }
        let current_files = tree_entries(repo, current, false)?;
        let parent_files = tree_entries(repo, parent, false)?;
        let mut files = current_files
            .keys()
            .chain(parent_files.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        files.sort_unstable();
        for file in files {
            if current_files.get(&file) == parent_files.get(&file) {
                continue;
            }
            if let Some(id) = file
                .strip_suffix(".json")
                .and_then(|value| Uuid::parse_str(value).ok())
            {
                changed.push(id);
            }
        }
    }
    changed.sort_unstable();
    changed.dedup();
    Ok(changed)
}

fn item_version(commit: &gix::Commit<'_>) -> Result<ItemVersion, CheckpointError> {
    let time = commit.time()?;
    let at = time
        .format(gix::date::time::format::ISO8601_STRICT)
        .map_err(GitError::new)?;
    Ok(ItemVersion {
        revision: RevisionId::from_oid(commit.id().detach()),
        at,
        by: commit_author(commit)?,
        message: String::from_utf8_lossy(commit.message_raw()?)
            .trim_end_matches('\n')
            .to_owned(),
    })
}

fn commit_author(commit: &gix::Commit<'_>) -> Result<Author, CheckpointError> {
    let signature = commit.author()?;
    let email = String::from_utf8_lossy(signature.email);
    Ok(Author {
        id: email.split('@').next().unwrap_or_default().to_owned(),
        name: String::from_utf8_lossy(signature.name).into_owned(),
    })
}

fn record_repair_commit(
    repo: &gix::Repository,
    list: Uuid,
    commit: &gix::Commit<'_>,
    wanted: Option<&HashSet<Uuid>>,
    versions: &mut HashMap<Uuid, ItemVersion>,
    skip_next: &mut HashMap<Uuid, bool>,
) -> Result<(), CheckpointError> {
    let parent = commit
        .parent_ids()
        .next()
        .map(gix::Id::detach)
        .map(|parent| repo.find_commit(parent))
        .transpose()?;
    let changed = changed_item_ids(repo, commit, parent.as_ref(), list)?;
    if changed.is_empty() {
        return Ok(());
    }
    let version = item_version(commit)?;
    for item in changed {
        if wanted.is_some_and(|wanted| !wanted.contains(&item)) || versions.contains_key(&item) {
            continue;
        }
        if accepted_item_change(&version, item, skip_next.entry(item).or_insert(false)) {
            versions.insert(item, version.clone());
        }
    }
    Ok(())
}

fn repair_result(
    tip: &gix::Commit<'_>,
    list: Uuid,
    versions: HashMap<Uuid, ItemVersion>,
) -> Result<(Vec<VersionedItem>, Vec<Uuid>), CheckpointError> {
    let mut items = Vec::new();
    let mut removed = Vec::new();
    for (id, version) in versions {
        match read_item_from_commit(tip, list, id)? {
            Some(item) if item.purged.is_none() => items.push(VersionedItem { item, version }),
            Some(_) | None => removed.push(id),
        }
    }
    items.sort_by_key(|item| item.item.id);
    removed.sort_unstable();
    Ok((items, removed))
}

impl RevisionStore {
    /// Writes one list commit on its own ref, provided the caller's expected tip is current.
    ///
    /// # Errors
    /// `Stale` when `expected_tip` is not current, `InvalidTreeChange` for invalid input,
    /// `InvalidAuthor` for a bad author, otherwise an encoding or Git error.
    pub fn write_list(&self, change: &ListChange<'_>) -> Result<RevisionId, CheckpointError> {
        if change.list_record.is_none() && change.items.is_empty() && change.remove.is_empty() {
            return Err(CheckpointError::InvalidTreeChange(
                "a list change needs a list record, item or removal".into(),
            ));
        }
        if !valid_author(change.author) {
            return Err(CheckpointError::InvalidAuthor);
        }
        let mut files =
            Vec::with_capacity(change.items.len() + usize::from(change.list_record.is_some()));
        if let Some(record) = change.list_record {
            if let Some(problem) = record.problem(change.list) {
                return Err(CheckpointError::InvalidTreeChange(problem));
            }
            files.push((list_record_path(change.list), file_bytes(record)?));
        }
        let mut ids = HashSet::new();
        for record in change.items {
            if !ids.insert(record.id) {
                return Err(CheckpointError::InvalidTreeChange(format!(
                    "item {} given twice",
                    record.id
                )));
            }
            if let Some(problem) = record.problem(change.list) {
                return Err(CheckpointError::InvalidTreeChange(problem));
            }
            let bytes = file_bytes(record)?;
            if bytes.len() > MAX_ITEM_BYTES {
                return Err(CheckpointError::InvalidTreeChange(format!(
                    "item {} is larger than 1 MiB",
                    record.id
                )));
            }
            files.push((item_path(change.list, record.id), bytes));
        }
        let mut remove = Vec::with_capacity(change.remove.len());
        for id in change.remove {
            if !ids.insert(*id) {
                return Err(CheckpointError::InvalidTreeChange(format!(
                    "item {id} is both written and removed or removed twice"
                )));
            }
            remove.push(item_path(change.list, *id));
        }

        let _guard = self.lock();
        let repo = self.repo()?;
        let reference = list_ref(change.list);
        let current = ref_target(&repo, &reference)?;
        let expected = change.expected_tip.map(RevisionId::to_oid).transpose()?;
        if current != expected {
            return Err(CheckpointError::Stale {
                current: current.map(RevisionId::from_oid),
            });
        }
        let parent = ref_tip(&repo, &reference)?;
        let oid = commit_on_ref(
            &repo,
            parent.as_ref(),
            change.author,
            change.message,
            &reference,
            |editor| {
                for path in remove {
                    editor.remove(path.as_str())?;
                }
                for (path, bytes) in files {
                    let blob = repo.write_blob(&bytes)?.detach();
                    editor.upsert(path, EntryKind::Blob, blob)?;
                }
                Ok(())
            },
        )?;
        Ok(RevisionId::from_oid(oid))
    }

    /// The current commit of `list`, or `None` before its first change.
    ///
    /// # Errors
    /// Returns a Git error if the ref cannot be read.
    pub fn list_tip(&self, list: Uuid) -> Result<Option<RevisionId>, CheckpointError> {
        let repo = self.repo()?;
        Ok(ref_target(&repo, &list_ref(list))?.map(RevisionId::from_oid))
    }

    /// Reads the current settings record of `list`.
    ///
    /// # Errors
    /// `Corrupt` for an unreadable record, otherwise the Git error.
    pub fn read_list_record(&self, list: Uuid) -> Result<Option<ListRecord>, CheckpointError> {
        let repo = self.repo()?;
        let Some(commit) = ref_tip(&repo, &list_ref(list))? else {
            return Ok(None);
        };
        read_blob(&commit.tree()?, &list_record_path(list))?
            .map(|bytes| parse_list_record(&commit, list, &bytes))
            .transpose()
    }

    /// Reads the current version of `item` in `list`.
    ///
    /// # Errors
    /// `Corrupt` for an unreadable record, otherwise the Git error.
    pub fn read_item(&self, list: Uuid, item: Uuid) -> Result<Option<ItemRecord>, CheckpointError> {
        let repo = self.repo()?;
        let Some(commit) = ref_tip(&repo, &list_ref(list))? else {
            return Ok(None);
        };
        read_item_from_commit(&commit, list, item)
    }

    /// Reads `item` from the tree held by `at`.
    ///
    /// # Errors
    /// `Corrupt` for an unreadable record, otherwise the Git error.
    pub fn read_item_at(
        &self,
        list: Uuid,
        item: Uuid,
        at: &RevisionId,
    ) -> Result<Option<ItemRecord>, CheckpointError> {
        let repo = self.repo()?;
        let Some(object) = repo.try_find_object(at.to_oid()?)? else {
            return Ok(None);
        };
        let Ok(commit) = object.try_into_commit() else {
            return Ok(None);
        };
        read_item_from_commit(&commit, list, item)
    }

    /// Reads every current item in `list`, in no particular order.
    ///
    /// # Errors
    /// `Corrupt` for an unreadable or misplaced record, otherwise the Git error.
    pub fn read_items(&self, list: Uuid) -> Result<Vec<ItemRecord>, CheckpointError> {
        let repo = self.repo()?;
        let Some(commit) = ref_tip(&repo, &list_ref(list))? else {
            return Ok(Vec::new());
        };
        read_sharded(&repo, &commit, &items_dir(list), parse_item)
    }

    /// Reads every current item together with the newest commit that changed its file.
    ///
    /// # Errors
    /// `Corrupt` when a current item has no change in the list-ref history, otherwise the Git
    /// or item-read error.
    pub fn read_items_with_versions(
        &self,
        list: Uuid,
    ) -> Result<Vec<(ItemRecord, RevisionId)>, CheckpointError> {
        Ok(self
            .read_items_for_repair(list, None, true)?
            .items
            .into_iter()
            .map(|item| (item.item, item.version.revision))
            .collect())
    }

    /// Reads the current files and accepted versions needed to repair a list mirror.
    ///
    /// When `synced_tip` is an ancestor of the current tip and `force_full` is false, only item
    /// paths changed after that tip are returned. Otherwise every current non-purged item is
    /// returned after one newest-to-oldest history walk.
    ///
    /// # Errors
    /// `Corrupt` when a current item has no accepted change, otherwise a Git or item-read error.
    pub fn read_items_for_repair(
        &self,
        list: Uuid,
        synced_tip: Option<&RevisionId>,
        force_full: bool,
    ) -> Result<ListRepairSnapshot, CheckpointError> {
        self.read_items_for_repair_with_visit(list, synced_tip, force_full, || {})
    }

    /// The bytes of every accepted ordinary item save in `list`, from Git blob headers.
    ///
    /// The list history is walked once, newest to oldest. Bin changes count nothing, and a
    /// take-back and the save immediately before it are both skipped.
    ///
    /// # Errors
    /// Returns a Git error when the list history or a saved item blob cannot be read.
    pub fn list_usage_bytes(&self, list: Uuid) -> Result<u64, CheckpointError> {
        self.list_usage_bytes_with_visit(list, || {})
    }

    fn list_usage_bytes_with_visit(
        &self,
        list: Uuid,
        mut visit: impl FnMut(),
    ) -> Result<u64, CheckpointError> {
        let repo = self.repo()?;
        let Some(mut current) = ref_target(&repo, &list_ref(list))? else {
            return Err(CheckpointError::Git(GitError::new("list has no tip")));
        };
        let mut bytes = 0_u64;
        let mut skip_next = HashMap::<Uuid, bool>::new();
        loop {
            visit();
            let commit = repo.find_commit(current)?;
            let parent = commit
                .parent_ids()
                .next()
                .map(gix::Id::detach)
                .map(|parent| repo.find_commit(parent))
                .transpose()?;
            let changed = changed_item_ids(&repo, &commit, parent.as_ref(), list)?;
            if !changed.is_empty() {
                let version = item_version(&commit)?;
                for item in changed {
                    if !accepted_item_change(&version, item, skip_next.entry(item).or_insert(false))
                        || (version.message != format!("list: add {item}")
                            && version.message != format!("list: change {item}"))
                    {
                        continue;
                    }
                    let path = item_path(list, item);
                    let blob =
                        blob_id(&commit, &path)?.ok_or_else(|| CheckpointError::Corrupt {
                            revision: version.revision.clone(),
                            reason: format!("saved list item {item} is missing"),
                        })?;
                    let header = repo.find_header(blob)?;
                    if header.kind() != gix::objs::Kind::Blob {
                        return Err(CheckpointError::Corrupt {
                            revision: version.revision.clone(),
                            reason: format!("saved list item {item} is not a blob"),
                        });
                    }
                    bytes = bytes.checked_add(header.size()).ok_or_else(|| {
                        CheckpointError::Git(GitError::new(
                            "list-item usage exceeds the supported byte count",
                        ))
                    })?;
                }
            }
            let Some(parent) = parent else {
                break;
            };
            current = parent.id().detach();
        }
        Ok(bytes)
    }

    fn read_items_for_repair_with_visit(
        &self,
        list: Uuid,
        synced_tip: Option<&RevisionId>,
        force_full: bool,
        mut visit: impl FnMut(),
    ) -> Result<ListRepairSnapshot, CheckpointError> {
        let repo = self.repo()?;
        let Some(tip_oid) = ref_target(&repo, &list_ref(list))? else {
            return Err(CheckpointError::Git(GitError::new("list has no tip")));
        };
        let tip = RevisionId::from_oid(tip_oid);
        let tip_commit = repo.find_commit(tip_oid)?;
        let mut current = Some(tip_oid);
        let mut fallback_versions = None;
        let wanted_base = synced_tip.map(RevisionId::to_oid).transpose()?;
        if !force_full && let Some(base) = wanted_base {
            let mut versions = HashMap::new();
            let mut skip_next = HashMap::new();
            while let Some(oid) = current {
                if oid == base {
                    break;
                }
                visit();
                let commit = repo.find_commit(oid)?;
                current = commit.parent_ids().next().map(gix::Id::detach);
                record_repair_commit(&repo, list, &commit, None, &mut versions, &mut skip_next)?;
            }
            if current == Some(base) {
                let (items, removed) = repair_result(&tip_commit, list, versions)?;
                return Ok(ListRepairSnapshot {
                    scope: ListRepairScope::Incremental,
                    items,
                    removed,
                    tip,
                });
            }
            fallback_versions = Some(versions);
        }

        let current_items = read_sharded(&repo, &tip_commit, &items_dir(list), parse_item)?
            .into_iter()
            .filter(|item| item.purged.is_none())
            .map(|item| (item.id, item))
            .collect::<HashMap<_, _>>();
        let wanted = current_items.keys().copied().collect::<HashSet<_>>();
        let mut versions = fallback_versions.unwrap_or_default();
        let mut skip_next = HashMap::new();
        current = (!wanted.is_empty() && versions.is_empty()).then_some(tip_oid);
        while let Some(oid) = current {
            visit();
            let commit = repo.find_commit(oid)?;
            current = commit.parent_ids().next().map(gix::Id::detach);
            record_repair_commit(
                &repo,
                list,
                &commit,
                Some(&wanted),
                &mut versions,
                &mut skip_next,
            )?;
            if wanted.iter().all(|item| versions.contains_key(item)) {
                break;
            }
        }
        let mut items =
            current_items
                .into_values()
                .map(|item| {
                    let version = versions.get(&item.id).cloned().ok_or_else(|| {
                        CheckpointError::Corrupt {
                            revision: tip.clone(),
                            reason: format!(
                                "item {} has no accepted change in list history",
                                item.id
                            ),
                        }
                    })?;
                    Ok(VersionedItem { item, version })
                })
                .collect::<Result<Vec<_>, CheckpointError>>()?;
        items.sort_by_key(|item| item.item.id);
        Ok(ListRepairSnapshot {
            scope: ListRepairScope::Full,
            items,
            removed: Vec::new(),
            tip,
        })
    }

    /// Lists commits that changed `item`, newest first and excluding `before` when supplied.
    ///
    /// # Errors
    /// Returns a Git error if history cannot be read.
    pub fn item_history(
        &self,
        list: Uuid,
        item: Uuid,
        before: Option<&RevisionId>,
        limit: usize,
    ) -> Result<Vec<ItemVersion>, CheckpointError> {
        self.item_history_with_visit(list, item, before, limit, || {})
    }

    fn item_history_with_visit(
        &self,
        list: Uuid,
        item: Uuid,
        before: Option<&RevisionId>,
        limit: usize,
        mut visit: impl FnMut(),
    ) -> Result<Vec<ItemVersion>, CheckpointError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let repo = self.repo()?;
        let path = item_path(list, item);
        let mut current_blob = None;
        let mut current = match before {
            Some(revision) => {
                let Some(object) = repo.try_find_object(revision.to_oid()?)? else {
                    return Ok(Vec::new());
                };
                let Ok(commit) = object.try_into_commit() else {
                    return Ok(Vec::new());
                };
                let parent_id = commit.parent_ids().next().map(gix::Id::detach);
                let parent_blob = match parent_id {
                    Some(parent) => blob_id(&repo.find_commit(parent)?, &path)?,
                    None => None,
                };
                if parent_blob.is_none() {
                    return Ok(Vec::new());
                }
                current_blob = Some(parent_blob);
                parent_id
            }
            None => ref_target(&repo, &list_ref(list))?,
        };
        let mut versions = Vec::new();
        while let Some(oid) = current {
            visit();
            let commit = repo.find_commit(oid)?;
            let commit_blob = match current_blob.take() {
                Some(blob) => blob,
                None => blob_id(&commit, &path)?,
            };
            let parent_id = commit.parent_ids().next().map(gix::Id::detach);
            let parent_blob = match parent_id {
                Some(parent) => blob_id(&repo.find_commit(parent)?, &path)?,
                None => None,
            };
            if commit_blob != parent_blob {
                let time = commit.time()?;
                let at = time
                    .format(gix::date::time::format::ISO8601_STRICT)
                    .map_err(GitError::new)?;
                versions.push(ItemVersion {
                    revision: RevisionId::from_oid(commit.id().detach()),
                    at,
                    by: commit_author(&commit)?,
                    message: String::from_utf8_lossy(commit.message_raw()?)
                        .trim_end_matches('\n')
                        .to_owned(),
                });
                if versions.len() == limit {
                    break;
                }
            }
            if commit_blob.is_some() && parent_blob.is_none() {
                break;
            }
            current = parent_id;
            current_blob = Some(parent_blob);
        }
        Ok(versions)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::store::{MAIN, ref_target};
    use crate::{
        Author, CheckpointError, RevisionStore, SCHEMA_REF, Stamp, TreeChange, TreeRecord,
    };
    use serde_json::{Map, Value, json};
    use uuid::Uuid;

    fn author(id: &str) -> Author {
        Author {
            id: id.into(),
            name: id.into(),
        }
    }

    fn stamp(by: &str) -> Stamp {
        Stamp {
            at: "2026-12-03T12:00:00Z".into(),
            by: author(by),
        }
    }

    fn list_record(id: Uuid) -> ListRecord {
        ListRecord {
            schema: 1,
            id,
            site: Uuid::new_v4(),
            content_type: Uuid::new_v4(),
            database: "main".into(),
            description: "Orders".into(),
            created: stamp("ann"),
            views: Vec::new(),
            default_view: None,
            views_version: 0,
        }
    }

    fn item(list: Uuid, id: Uuid, value: i64) -> ItemRecord {
        let mut values = Map::new();
        values.insert("11111111-1111-4111-8111-111111111111".into(), json!(value));
        ItemRecord {
            schema: 1,
            id,
            list,
            content_type: TypeRef {
                id: Uuid::new_v4(),
                version: 1,
            },
            values,
            groups: Map::new(),
            created: stamp("ann"),
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }

    fn store() -> (tempfile::TempDir, RevisionStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = RevisionStore::open(&dir.path().join("lib.git")).unwrap();
        (dir, store)
    }

    #[test]
    fn list_record_without_views_reads_and_writes_as_before() {
        let bytes = br#"{
  "schema": 1,
  "id": "11111111-1111-4111-8111-111111111111",
  "site": "22222222-2222-4222-8222-222222222222",
  "content_type": "33333333-3333-4333-8333-333333333333",
  "database": "main",
  "description": "Orders",
  "created": {
    "at": "2026-12-03T12:00:00Z",
    "by": {
      "id": "ann",
      "name": "Ann"
    }
  }
}
"#;

        let record: ListRecord = serde_json::from_slice(bytes).unwrap();

        assert!(record.views.is_empty());
        assert_eq!(record.default_view, None);
        assert_eq!(record.views_version, 0);
        assert_eq!(file_bytes(&record).unwrap(), bytes);
    }

    fn save(
        store: &RevisionStore,
        list: Uuid,
        by: &Author,
        message: &str,
        record: Option<&ListRecord>,
        items: &[ItemRecord],
    ) -> crate::RevisionId {
        let tip = store.list_tip(list).unwrap();
        store
            .write_list(&ListChange {
                author: by,
                message,
                list,
                expected_tip: tip.as_ref(),
                list_record: record,
                items,
                remove: &[],
            })
            .unwrap()
    }

    #[test]
    fn items_commit_on_the_list_ref() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let record = list_record(list);
        let one = item(list, Uuid::new_v4(), 1);
        let repo = store.repo().unwrap();
        let main = ref_target(&repo, MAIN).unwrap();
        let schema = ref_target(&repo, SCHEMA_REF).unwrap();
        let revision = save(
            &store,
            list,
            &author("ann"),
            "Create",
            Some(&record),
            &[one],
        );
        let repo = store.repo().unwrap();
        assert_eq!(ref_target(&repo, MAIN).unwrap(), main);
        assert_eq!(ref_target(&repo, SCHEMA_REF).unwrap(), schema);
        assert_eq!(store.list_tip(list).unwrap(), Some(revision.clone()));
        assert_eq!(
            repo.find_commit(revision.to_oid().unwrap())
                .unwrap()
                .parent_ids()
                .count(),
            0
        );
    }

    #[test]
    fn two_lists_do_not_share_history() {
        let (_dir, store) = store();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let a_item = Uuid::new_v4();
        let b_item = Uuid::new_v4();
        save(
            &store,
            a,
            &author("ann"),
            "A",
            Some(&list_record(a)),
            &[item(a, a_item, 1)],
        );
        save(
            &store,
            b,
            &author("bob"),
            "B",
            Some(&list_record(b)),
            &[item(b, b_item, 2)],
        );
        assert!(store.read_item(a, b_item).unwrap().is_none());
        assert!(store.read_item(b, a_item).unwrap().is_none());
        assert_ne!(store.list_tip(a).unwrap(), store.list_tip(b).unwrap());
    }

    #[test]
    fn stale_tip_is_refused() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let id = Uuid::new_v4();
        let first = save(
            &store,
            list,
            &author("ann"),
            "First",
            None,
            &[item(list, id, 1)],
        );
        let second = save(
            &store,
            list,
            &author("ann"),
            "Second",
            None,
            &[item(list, id, 2)],
        );
        let result = store.write_list(&ListChange {
            author: &author("bob"),
            message: "Stale",
            list,
            expected_tip: Some(&first),
            list_record: None,
            items: &[item(list, id, 3)],
            remove: &[],
        });
        assert!(
            matches!(result, Err(CheckpointError::Stale { current: Some(ref id) }) if id == &second)
        );
        assert_eq!(store.list_tip(list).unwrap(), Some(second));
        assert_eq!(
            store
                .read_item(list, id)
                .unwrap()
                .unwrap()
                .values
                .values()
                .next(),
            Some(&Value::from(2))
        );
    }

    #[test]
    fn remove_deletes_one_item_and_keeps_the_others() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let removed = Uuid::new_v4();
        let kept = Uuid::new_v4();
        let record = list_record(list);
        save(
            &store,
            list,
            &author("ann"),
            "Create",
            Some(&record),
            &[item(list, removed, 1), item(list, kept, 2)],
        );
        let tip = store.list_tip(list).unwrap().unwrap();
        store
            .write_list(&ListChange {
                author: &author("ann"),
                message: "Take back create",
                list,
                expected_tip: Some(&tip),
                list_record: None,
                items: &[],
                remove: &[removed],
            })
            .unwrap();

        assert!(store.read_item(list, removed).unwrap().is_none());
        assert_eq!(
            store
                .read_item(list, kept)
                .unwrap()
                .unwrap()
                .values
                .values()
                .next(),
            Some(&Value::from(2))
        );
    }

    #[test]
    fn current_items_include_the_revision_that_last_changed_each_file() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let first_id = Uuid::new_v4();
        let second_id = Uuid::new_v4();
        let first = save(
            &store,
            list,
            &author("ann"),
            "First",
            Some(&list_record(list)),
            &[item(list, first_id, 1)],
        );
        let second = save(
            &store,
            list,
            &author("ann"),
            "Second",
            None,
            &[item(list, second_id, 2)],
        );

        let versions = store
            .read_items_with_versions(list)
            .unwrap()
            .into_iter()
            .map(|(item, version)| (item.id, version))
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(versions.get(&first_id), Some(&first));
        assert_eq!(versions.get(&second_id), Some(&second));
    }

    #[test]
    fn repair_snapshot_walks_list_history_once_for_every_current_item() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let mut expected = std::collections::HashMap::new();
        for value in 0..24 {
            let id = Uuid::new_v4();
            let message = format!("list: add {id}");
            let revision = save(
                &store,
                list,
                &author("ann"),
                &message,
                (value == 0).then(|| list_record(list)).as_ref(),
                &[item(list, id, value)],
            );
            expected.insert(id, revision);
        }
        let mut visited = 0;

        let snapshot = store
            .read_items_for_repair_with_visit(list, None, true, || visited += 1)
            .unwrap();

        assert_eq!(snapshot.scope, ListRepairScope::Full);
        assert_eq!(visited, 24, "the list history must be walked only once");
        assert_eq!(snapshot.items.len(), expected.len());
        for item in snapshot.items {
            assert_eq!(expected.get(&item.item.id), Some(&item.version.revision));
        }
    }

    #[test]
    fn usage_bytes_walk_history_once_and_use_blob_sizes() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let id = Uuid::new_v4();
        save(
            &store,
            list,
            &author("ann"),
            "Create list",
            Some(&list_record(list)),
            &[],
        );
        let first = item(list, id, 1);
        let raw_first = serde_json::to_vec(&first).unwrap();
        let repo = store.repo().unwrap();
        let reference = list_ref(list);
        let parent = ref_tip(&repo, &reference).unwrap().unwrap();
        commit_on_ref(
            &repo,
            Some(&parent),
            &author("ann"),
            &format!("list: add {id}"),
            &reference,
            |editor| {
                let blob = repo.write_blob(&raw_first)?.detach();
                editor.upsert(item_path(list, id), EntryKind::Blob, blob)?;
                Ok(())
            },
        )
        .unwrap();
        let accepted = item(list, id, 22);
        save(
            &store,
            list,
            &author("bob"),
            &format!("list: change {id}"),
            None,
            std::slice::from_ref(&accepted),
        );
        save(
            &store,
            list,
            &author("cam"),
            &format!("list: change {id}"),
            None,
            &[item(list, id, 333)],
        );
        save(
            &store,
            list,
            &author("cam"),
            &format!("list: take back {id}"),
            None,
            std::slice::from_ref(&accepted),
        );
        let mut deleted = accepted.clone();
        deleted.bin_stage = Some(1);
        save(
            &store,
            list,
            &author("dan"),
            &format!("list: delete {id}"),
            None,
            &[deleted],
        );
        save(
            &store,
            list,
            &author("dan"),
            &format!("list: restore {id}"),
            None,
            std::slice::from_ref(&accepted),
        );
        let accepted_bytes = serde_json::to_vec_pretty(&accepted).unwrap().len() + 1;
        let mut visited = 0;

        let bytes = store
            .list_usage_bytes_with_visit(list, || visited += 1)
            .unwrap();

        assert_eq!(visited, 7, "each list commit must be visited exactly once");
        assert_eq!(bytes, raw_first.len() as u64 + accepted_bytes as u64);
    }

    #[test]
    fn non_ancestor_repair_falls_back_without_walking_the_list_twice() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let foreign_list = Uuid::new_v4();
        let foreign = save(
            &store,
            foreign_list,
            &author("ann"),
            "Foreign",
            Some(&list_record(foreign_list)),
            &[item(foreign_list, Uuid::new_v4(), 1)],
        );
        for value in 0..2 {
            let id = Uuid::new_v4();
            save(
                &store,
                list,
                &author("ann"),
                &format!("list: add {id}"),
                (value == 0).then(|| list_record(list)).as_ref(),
                &[item(list, id, value)],
            );
        }
        let mut visited = 0;

        let snapshot = store
            .read_items_for_repair_with_visit(list, Some(&foreign), false, || visited += 1)
            .unwrap();

        assert_eq!(snapshot.scope, ListRepairScope::Full);
        assert_eq!(snapshot.items.len(), 2);
        assert_eq!(visited, 2, "the failed ancestor walk is the full walk");
    }

    #[test]
    fn repair_snapshot_uses_the_last_accepted_save_before_a_take_back() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let id = Uuid::new_v4();
        let accepted = item(list, id, 1);
        let accepted_revision = save(
            &store,
            list,
            &author("ann"),
            &format!("list: add {id}"),
            Some(&list_record(list)),
            std::slice::from_ref(&accepted),
        );
        let refused_revision = save(
            &store,
            list,
            &author("ann"),
            &format!("list: change {id}"),
            None,
            &[item(list, id, 2)],
        );
        save(
            &store,
            list,
            &author("ann"),
            &format!("list: take back {id}"),
            None,
            &[accepted],
        );

        let snapshot = store.read_items_for_repair(list, None, true).unwrap();

        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].version.revision, accepted_revision);
        assert_ne!(snapshot.items[0].version.revision, refused_revision);
    }

    #[test]
    fn incremental_repair_snapshot_contains_only_items_changed_after_synced_tip() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let changed = Uuid::new_v4();
        let steady = Uuid::new_v4();
        save(
            &store,
            list,
            &author("ann"),
            &format!("list: add {changed}"),
            Some(&list_record(list)),
            &[item(list, changed, 1)],
        );
        let synced = save(
            &store,
            list,
            &author("ann"),
            &format!("list: add {steady}"),
            None,
            &[item(list, steady, 2)],
        );
        let newest = save(
            &store,
            list,
            &author("bob"),
            &format!("list: change {changed}"),
            None,
            &[item(list, changed, 3)],
        );
        let mut visited = 0;

        let snapshot = store
            .read_items_for_repair_with_visit(list, Some(&synced), false, || visited += 1)
            .unwrap();

        assert_eq!(snapshot.scope, ListRepairScope::Incremental);
        assert_eq!(snapshot.tip, newest);
        assert_eq!(visited, 1);
        assert_eq!(snapshot.removed, Vec::<Uuid>::new());
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].item.id, changed);
        assert_eq!(snapshot.items[0].version.revision, newest);
    }

    #[test]
    fn list_record_survives_an_item_only_write() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let record = list_record(list);
        save(&store, list, &author("ann"), "Create", Some(&record), &[]);
        save(
            &store,
            list,
            &author("ann"),
            "Add item",
            None,
            &[item(list, Uuid::new_v4(), 1)],
        );

        assert_eq!(store.read_list_record(list).unwrap(), Some(record));
    }

    #[test]
    fn history_lists_only_commits_that_changed_the_item() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        save(
            &store,
            list,
            &author("ann"),
            "A1",
            None,
            &[item(list, a, 1)],
        );
        save(
            &store,
            list,
            &author("bob"),
            "B1",
            None,
            &[item(list, b, 1)],
        );
        save(
            &store,
            list,
            &author("cam"),
            "A2",
            None,
            &[item(list, a, 2)],
        );
        save(
            &store,
            list,
            &author("dan"),
            "B2",
            None,
            &[item(list, b, 2)],
        );
        save(
            &store,
            list,
            &author("eve"),
            "A3",
            None,
            &[item(list, a, 3)],
        );
        let history = store.item_history(list, a, None, 20).unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(
            history.iter().map(|v| v.by.id.as_str()).collect::<Vec<_>>(),
            vec!["eve", "cam", "ann"]
        );
        assert_eq!(
            history
                .iter()
                .map(|v| v.message.as_str())
                .collect::<Vec<_>>(),
            vec!["A3", "A2", "A1"]
        );
    }

    #[test]
    fn item_history_stops_at_the_items_add_commit() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let item_id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut before_add = None;
        for value in 0..8 {
            let revision = save(
                &store,
                list,
                &author("other"),
                "Other before",
                None,
                &[item(list, other, value)],
            );
            if value == 4 {
                before_add = Some(revision);
            }
        }
        save(
            &store,
            list,
            &author("ann"),
            "Add item",
            None,
            &[item(list, item_id, 1)],
        );
        save(
            &store,
            list,
            &author("other"),
            "Other after add",
            None,
            &[item(list, other, 8)],
        );
        save(
            &store,
            list,
            &author("bob"),
            "Change item",
            None,
            &[item(list, item_id, 2)],
        );
        save(
            &store,
            list,
            &author("other"),
            "Other after change",
            None,
            &[item(list, other, 9)],
        );
        save(
            &store,
            list,
            &author("cam"),
            "Change item again",
            None,
            &[item(list, item_id, 3)],
        );
        let mut visited = 0;

        let history = store
            .item_history_with_visit(list, item_id, None, 20, || visited += 1)
            .unwrap();

        assert_eq!(history.len(), 3);
        assert_eq!(visited, 5, "commits older than the add must not be walked");

        visited = 0;
        let older = store
            .item_history_with_visit(list, item_id, before_add.as_ref(), 20, || visited += 1)
            .unwrap();
        assert!(older.is_empty());
        assert_eq!(visited, 0, "an already-absent parent ends the walk");
    }

    #[test]
    fn item_history_pages_with_before_and_limit() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let id = Uuid::new_v4();
        for (by, value) in [("ann", 1), ("bob", 2), ("cam", 3), ("dan", 4)] {
            save(
                &store,
                list,
                &author(by),
                by,
                None,
                &[item(list, id, value)],
            );
        }

        let first_page = store.item_history(list, id, None, 2).unwrap();
        assert_eq!(first_page.len(), 2);
        assert_eq!(
            first_page
                .iter()
                .map(|version| version.by.id.as_str())
                .collect::<Vec<_>>(),
            vec!["dan", "cam"]
        );
        let second_page = store
            .item_history(list, id, Some(&first_page[1].revision), 2)
            .unwrap();
        assert_eq!(second_page.len(), 2);
        assert_eq!(
            second_page
                .iter()
                .map(|version| version.by.id.as_str())
                .collect::<Vec<_>>(),
            vec!["bob", "ann"]
        );
    }

    #[test]
    fn read_item_at_gives_the_old_values() {
        let (_dir, store) = store();
        let list = Uuid::new_v4();
        let id = Uuid::new_v4();
        let first = save(
            &store,
            list,
            &author("ann"),
            "First",
            None,
            &[item(list, id, 1)],
        );
        save(
            &store,
            list,
            &author("bob"),
            "Second",
            None,
            &[item(list, id, 2)],
        );
        let old = store.read_item_at(list, id, &first).unwrap().unwrap();
        assert_eq!(old.values.values().next(), Some(&Value::from(1)));
    }

    #[test]
    fn tree_accepts_list_kind() {
        let (_dir, store) = store();
        let id = Uuid::new_v4();
        let records = [TreeRecord {
            schema: 1,
            id,
            kind: "list".into(),
            parent: Some(Uuid::new_v4()),
            site: Uuid::new_v4(),
            name: "Orders".into(),
            created: stamp("ann"),
            deleted: None,
            bin_stage: None,
            deleted_with: None,
            purged: None,
        }];
        store
            .write_tree(&TreeChange {
                author: &author("ann"),
                message: "Create list",
                records: &records,
            })
            .unwrap();
        assert_eq!(
            store.read_tree_record(id).unwrap(),
            Some(records[0].clone())
        );
    }
}
