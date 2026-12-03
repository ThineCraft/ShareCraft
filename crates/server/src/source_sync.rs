//! Keeping a connected library in step with a branch of a GitHub repository.
//!
//! A sync ([`sync_once`]) reads the branch's head with a conditional request (an unchanged
//! branch costs no rate limit and changes nothing but `last_checked_at`), then its tree. What
//! the library shows of the tree ([`shown_names`], then the library's file policies and the
//! largest file the server takes) is compared with what it holds ([`plan`]). Every byte the
//! plan needs is read (one tarball when more than [`TARBALL_FROM`] files are needed, otherwise
//! single blobs, four at a time), checked against its Git blob id and stored in the content
//! store **before anything in the library changes**: a sync that fails while reading changes
//! nothing. Then the plan is applied file by file through the tree and upload functions every
//! other change uses, as the person who connected the library, each item recorded in
//! `source_items` as it is done, so a sync cut short leaves a state the next one repairs: a
//! node found by name but not recorded is adopted, never duplicated.
//!
//! Removed files go to the site's recycle bin. Sync bytes are counted in the site's usage but
//! never refused for its quota. Uploaded content is held for the malware scanner as any upload
//! is. One sync at a time per library: a PostgreSQL advisory lock.
//!
//! The worker ([`start_worker`], [`tick_once`]) syncs the libraries that are due (their poll
//! time passed and no retry time ahead) every minute, and a library at once when it is woken
//! ([`Sources::wake`]: a webhook delivery, a change of the connection, a read that found a
//! changed file). A file share is listed again at its next check time ([`next_share_check`]):
//! the wait doubles with each listing in a row that changed nothing, at most an hour, and is
//! never less than four times the last listing took. At most [`MAX_SYNCS`]
//! run at once. A rate limit is waited out (`retry_at`); a connection that no longer works
//! (`not_connected`) is not tried again until an owner changes it or presses "Sync now"; any
//! other failure is retried after a back-off of a minute, doubled for each failure in a row, at
//! most an hour.
//!
//! No token, response body or other secret reaches an event, a log line, `last_error` or an
//! error: every message here is a plain sentence of ours.

use std::borrow::Cow;
use std::collections::hash_map::Entry as HashEntry;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use collab_core::ids::{DocId, NodeId};
use futures_util::{StreamExt, TryStreamExt};
use records::{
    DEFAULT_SOURCE_MAX_BYTES, DEFAULT_SOURCE_MAX_FILES, Editor, ExternalEntry, GraphTag, NewEvent,
    Node, NodeKind, SOURCE_MAX_BYTES, SOURCE_MAX_FILES, SourceConfig, SourceItem, SourceKind,
    SourceLock, SourceMode, SourceState, SourceStatus, SourceSyncTransition, UploadTarget, User,
    check_name, check_size, external_tag_parts, graph_tag_parts, is_format_char,
    validate_document_name, validate_node_name,
};
use revisions::RevisionId;
use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::{Notify, OwnedRwLockWriteGuard, RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::AppState;
use crate::api::content::{Created, create_uploaded};
use crate::api::nodes::{after_rename, delete_one, move_one};
use crate::api::uploads::{store_version, uploads_path};
use crate::blobs::Held;
use crate::file_room::SaveReply;
use crate::github::{GithubError, Head, RepoRef, TarLimits, for_each_in_tarball, git_blob_id};
use crate::graph_source::GraphSource;
use crate::library_events::LibraryEvent;
use crate::s3_source::S3Source;
use crate::secrets::{Secret, SecretError};
use crate::share::ShareSource;
use crate::source::{ContentMode, EntryKind, Listing, Look, SourceCaps, StorageSource, TreeEntry};
use crate::tree::{self, TreeOp, unique_node_name};

/// More files than this to read are read from one tarball rather than one by one.
pub const TARBALL_FROM: usize = 20;
/// Blob requests made at once.
const BLOBS_AT_ONCE: usize = 4;
/// Room a tarball's limits leave beyond what the tree lists.
const TAR_SLACK: u64 = 1 << 20;
/// A connection still `syncing` after this long, with no sync holding its lock, was cut short.
pub const STALE_SYNC: time::Duration = time::Duration::minutes(15);
/// The longest GitHub author name a revision note carries, in characters.
const MAX_AUTHOR_CHARS: usize = 100;
/// Attempts at storing a new version when the file session's revision moved meanwhile.
const VERSION_ATTEMPTS: usize = 3;
/// How many complete polls an external item may be absent before it is recycled.
pub const MISSING_GRACE_POLLS: u32 = 1;

/// One item of the repository as the library shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The collision-adjusted path displayed in the library.
    pub path: String,
    /// The original path in the repository, below the configured folder.
    pub repository_path: String,
    pub sha: String,
    pub size: u64,
    pub dir: bool,
    /// The identity the store gives the item across renames and moves (a SharePoint driveItem
    /// id); `None` where the path is the identity.
    pub remote_id: Option<String>,
}

/// What a sync changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub add: Vec<Entry>,
    pub change: Vec<(SourceItem, Entry)>,
    pub remove: Vec<SourceItem>,
    pub moves: Vec<(SourceItem, Entry)>,
    /// Items that stay where they are in the tree but are recorded again: what is inside a
    /// moved folder (its path changed with the folder's). Nothing in the library changes for
    /// them.
    pub follow: Vec<(SourceItem, Entry)>,
    pub unchanged: usize,
}

/// What the repository holds that the library does not show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hidden {
    pub symlinks: usize,
    pub submodules: usize,
    pub policy: usize,
    pub too_big: usize,
    pub unnameable: usize,
    pub renamed: usize,
    pub system: usize,
    pub offline: usize,
    pub too_long: usize,
    pub unreadable: usize,
    /// Archived objects: shown (so not in [`Hidden::total`]) but not readable until restored.
    pub archived: usize,
    /// OneNote notebooks and other SharePoint packages.
    pub packages: usize,
    /// Items SharePoint flagged as malware.
    pub flagged: usize,
    /// Files below an item with SharePoint permissions of its own.
    pub restricted: usize,
}

impl Hidden {
    /// How many files are not shown at all (`renamed` files are shown, so not counted).
    #[must_use]
    pub fn total(&self) -> usize {
        self.symlinks
            .saturating_add(self.submodules)
            .saturating_add(self.policy)
            .saturating_add(self.too_big)
            .saturating_add(self.unnameable)
            .saturating_add(self.system)
            .saturating_add(self.offline)
            .saturating_add(self.too_long)
            .saturating_add(self.unreadable)
            .saturating_add(self.packages)
            .saturating_add(self.flagged)
            .saturating_add(self.restricted)
    }

    /// Adds the counts of `other` to these.
    pub fn add(&mut self, other: &Hidden) {
        self.symlinks = self.symlinks.saturating_add(other.symlinks);
        self.submodules = self.submodules.saturating_add(other.submodules);
        self.policy = self.policy.saturating_add(other.policy);
        self.too_big = self.too_big.saturating_add(other.too_big);
        self.unnameable = self.unnameable.saturating_add(other.unnameable);
        self.renamed = self.renamed.saturating_add(other.renamed);
        self.system = self.system.saturating_add(other.system);
        self.offline = self.offline.saturating_add(other.offline);
        self.too_long = self.too_long.saturating_add(other.too_long);
        self.unreadable = self.unreadable.saturating_add(other.unreadable);
        self.archived = self.archived.saturating_add(other.archived);
        self.packages = self.packages.saturating_add(other.packages);
        self.flagged = self.flagged.saturating_add(other.flagged);
        self.restricted = self.restricted.saturating_add(other.restricted);
    }

    /// Counts grouped for the source details shown by the API and pages.
    #[must_use]
    pub fn detail(&self) -> serde_json::Value {
        serde_json::json!({
            "links": self.symlinks,
            "submodules": self.submodules,
            "types": self.policy,
            "size": self.too_big,
            "names": self.unnameable,
            "system": self.system,
            "offline": self.offline,
            "long": self.too_long,
            "unreadable": self.unreadable,
            "archived": self.archived,
            "packages": self.packages,
            "flagged": self.flagged,
            "restricted": self.restricted,
        })
    }
}

/// The difference between what the library holds (`known`) and what it should show (`wanted`).
///
/// First by identity, for items the store names by one (`remote_id`, a SharePoint driveItem
/// id; GitHub, shares and S3 have none):
///
/// - an entry and the known item with its identity are the same node wherever either is. Still
///   in place once the folders it is in have moved, it is unchanged (same tag) or a change;
///   elsewhere it is a move, and a change too when the tag differs. A folder moves with all it
///   holds, which stays unchanged and is only recorded again (`follow`);
/// - an identity that is now a folder where it was a file, or the other way round, is a removal
///   and an addition;
/// - an identity given more than once on either side identifies nothing and is not recorded.
///
/// Then by path, for everything identity did not match:
///
/// - a file at the same path with the same blob is unchanged; with another blob it is a change
///   (a new version of the same document);
/// - a file whose path vanished and a new file with the same blob, exactly one of each and opened
///   by the same editor, is a move (the same node renamed or re-parented);
/// - folders are matched by path alone (a folder without an identity is never moved: its files
///   are); an item inside a folder that moved by identity matches no path;
/// - an entry at an item's path under another identity is another item: the item is removed
///   and the entry added; the blob rule is for what has no identity;
/// - everything else is added or removed.
///
/// `unchanged` counts files. `add` and `remove` come in path order, so a folder comes before
/// what is in it.
#[must_use]
pub fn plan(wanted: &[Entry], known: &[SourceItem]) -> Plan {
    plan_with_repairs(wanted, known, &HashSet::new())
}

fn plan_with_repairs(wanted: &[Entry], known: &[SourceItem], repairs: &HashSet<NodeId>) -> Plan {
    let mut plan = Plan::default();

    // An identity given more than once on either side identifies nothing: it is matched by
    // path, and an entry does not carry it to be recorded.
    let mut given: HashMap<&str, (usize, usize)> = HashMap::new();
    for id in wanted.iter().filter_map(|e| e.remote_id.as_deref()) {
        given.entry(id).or_default().0 += 1;
    }
    for id in known.iter().filter_map(|i| i.remote_id.as_deref()) {
        given.entry(id).or_default().1 += 1;
    }
    let ambiguous: HashSet<String> = given
        .iter()
        .filter(|(_, (w, k))| *w > 1 || *k > 1)
        .map(|(id, _)| (*id).to_owned())
        .collect();
    let wanted: Cow<'_, [Entry]> = if ambiguous.is_empty() {
        Cow::Borrowed(wanted)
    } else {
        Cow::Owned(
            wanted
                .iter()
                .cloned()
                .map(|mut entry| {
                    if entry
                        .remote_id
                        .as_ref()
                        .is_some_and(|id| ambiguous.contains(id))
                    {
                        entry.remote_id = None;
                    }
                    entry
                })
                .collect(),
        )
    };
    let known_by_id: HashMap<&str, &SourceItem> = known
        .iter()
        .filter_map(|item| {
            let id = item.remote_id.as_deref()?;
            (!ambiguous.contains(id)).then_some((id, item))
        })
        .collect();

    // Identity first: each entry with a known identity is that item, wherever either is.
    let mut pairs: Vec<(&SourceItem, &Entry)> = Vec::new();
    let mut by_identity: HashSet<NodeId> = HashSet::new();
    let mut rest: Vec<&Entry> = Vec::new();
    let mut remade: Vec<Entry> = Vec::new();
    for entry in wanted.iter() {
        let Some(item) = entry
            .remote_id
            .as_deref()
            .and_then(|id| known_by_id.get(id))
        else {
            rest.push(entry);
            continue;
        };
        by_identity.insert(item.node);
        if entry.dir == item.blob_sha.is_none() {
            pairs.push((item, entry));
        } else {
            // A file that became a folder, or the other way round.
            plan.remove.push((*item).clone());
            remade.push(entry.clone());
        }
    }

    // Where each folder matched by identity ends: a folder that moves takes what it holds.
    let moved: HashMap<&str, &str> = pairs
        .iter()
        .filter(|(_, entry)| entry.dir)
        .map(|(item, entry)| (item.path.as_str(), entry.path.as_str()))
        .collect();
    let any_moved = moved.iter().any(|(from, to)| from != to);
    let kept: HashSet<&str> = rest
        .iter()
        .filter(|entry| entry.dir)
        .map(|entry| entry.path.as_str())
        .collect();
    // Whether `item` is still where it was once its folders have moved, under the same name
    // and in the folder `entry` is in.
    let in_place = |item: &SourceItem, entry: &Entry| {
        if !any_moved {
            return item.path == entry.path;
        }
        last_name(&item.path) == last_name(&entry.path)
            && final_place(parent_path(&item.path), &moved, &kept).as_deref()
                == Some(parent_path(&entry.path))
    };
    for (item, entry) in pairs {
        let stays = in_place(item, entry) && !repairs.contains(&item.node);
        let recorded_again =
            item.path != entry.path || item.repository_path != entry.repository_path;
        let pair = || (item.clone(), entry.clone());
        if entry.dir {
            if !stays {
                plan.moves.push(pair());
            } else if recorded_again {
                plan.follow.push(pair());
            }
            continue;
        }
        let same = item.blob_sha.as_deref() == Some(entry.sha.as_str());
        match (stays, same) {
            (true, true) => {
                plan.unchanged += 1;
                if recorded_again {
                    plan.follow.push(pair());
                }
            }
            (true, false) => plan.change.push(pair()),
            (false, same) => {
                plan.moves.push(pair());
                if !same {
                    plan.change.push(pair());
                }
            }
        }
    }

    // Then paths, for everything else. An item inside a folder that moved is not where its
    // path says, so its path matches nothing.
    let unmatched: Vec<&SourceItem> = known
        .iter()
        .filter(|item| !by_identity.contains(&item.node))
        .collect();
    let usable = |item: &SourceItem| {
        !any_moved
            || final_place(parent_path(&item.path), &moved, &kept).as_deref()
                == Some(parent_path(&item.path))
    };
    by_path(&rest, &unmatched, repairs, &usable, &mut plan);
    plan.add.extend(remade);
    plan.add.sort_by(|a, b| a.path.cmp(&b.path));
    plan.remove.sort_by(|a, b| a.path.cmp(&b.path));
    plan
}

/// Where the known folder at `path` ends after a sync, if it stays: a folder matched by
/// identity ends where its entry is (`moved`); another stays only where a shown folder still is
/// (`kept`), inside a folder that stays.
fn final_place(path: &str, moved: &HashMap<&str, &str>, kept: &HashSet<&str>) -> Option<String> {
    if path.is_empty() {
        return Some(String::new());
    }
    if let Some(to) = moved.get(path) {
        return Some((*to).to_owned());
    }
    let parent = parent_path(path);
    (kept.contains(path) && final_place(parent, moved, kept).as_deref() == Some(parent))
        .then(|| path.to_owned())
}

/// The path rules of [`plan`] for `wanted` and `known` (what identity did not match), into
/// `plan`. Only items `usable` are matched by path, and not to an entry with another identity
/// than recorded: two identities at a path are two items. An item recorded with no identity
/// is the entry at its path that has one, and is recorded again under it (`follow`). The
/// single-blob move rule is for items and entries without an identity.
fn by_path(
    wanted: &[&Entry],
    known: &[&SourceItem],
    repairs: &HashSet<NodeId>,
    usable: &dyn Fn(&SourceItem) -> bool,
    plan: &mut Plan,
) {
    let known_at: HashMap<&str, &SourceItem> = known
        .iter()
        .filter(|item| usable(item))
        .map(|item| (item.repository_path.as_str(), *item))
        .collect();
    let mut handled: HashSet<NodeId> = HashSet::new();
    let mut new = Vec::new();
    for &entry in wanted {
        let found = known_at
            .get(entry.repository_path.as_str())
            .filter(|item| item.remote_id.is_none() || item.remote_id == entry.remote_id);
        if let Some(item) = found {
            handled.insert(item.node);
        }
        // Recorded with no identity, now listed with one: recorded again under it.
        let gains_id = found.is_some_and(|item| item.remote_id != entry.remote_id);
        match found {
            None => new.push(entry),
            Some(item) => match (&item.blob_sha, entry.dir) {
                (None, true) if item.path == entry.path && !repairs.contains(&item.node) => {
                    if gains_id {
                        plan.follow.push(((*item).clone(), entry.clone()));
                    }
                }
                (Some(sha), false)
                    if *sha == entry.sha
                        && item.path == entry.path
                        && !repairs.contains(&item.node) =>
                {
                    plan.unchanged += 1;
                    if gains_id {
                        plan.follow.push(((*item).clone(), entry.clone()));
                    }
                }
                (Some(sha), false) if *sha == entry.sha => {
                    plan.moves.push(((*item).clone(), entry.clone()));
                }
                (Some(_), false) if item.path == entry.path && !repairs.contains(&item.node) => {
                    plan.change.push(((*item).clone(), entry.clone()));
                }
                (Some(_), false) => {
                    plan.moves.push(((*item).clone(), entry.clone()));
                    plan.change.push(((*item).clone(), entry.clone()));
                }
                // A folder that became a file, or the other way round.
                _ => {
                    plan.remove.push((*item).clone());
                    new.push(entry);
                }
            },
        }
    }
    let vanished: Vec<&SourceItem> = known
        .iter()
        .filter(|item| !handled.contains(&item.node))
        .copied()
        .collect();

    // Found moved by blob: only what has no identity of its own.
    let blob_new = |e: &Entry| !e.dir && e.remote_id.is_none();
    let mut new_by_blob: HashMap<&str, usize> = HashMap::new();
    for entry in new.iter().filter(|e| blob_new(e)) {
        *new_by_blob.entry(entry.sha.as_str()).or_default() += 1;
    }
    let mut gone_by_blob: HashMap<&str, usize> = HashMap::new();
    for item in vanished.iter().filter(|item| item.remote_id.is_none()) {
        if let Some(sha) = &item.blob_sha {
            *gone_by_blob.entry(sha.as_str()).or_default() += 1;
        }
    }
    let single = |counts: &HashMap<&str, usize>, sha: &str| counts.get(sha) == Some(&1);
    let mut moved_blobs = HashSet::new();
    for item in vanished.iter().filter(|item| item.remote_id.is_none()) {
        let Some(sha) = item.blob_sha.as_deref() else {
            continue;
        };
        if !single(&gone_by_blob, sha) || !single(&new_by_blob, sha) {
            continue;
        }
        let Some(entry) = new.iter().find(|e| blob_new(e) && e.sha == sha) else {
            continue;
        };
        if Editor::for_file_name(last_name(&item.path))
            != Editor::for_file_name(last_name(&entry.path))
        {
            continue;
        }
        plan.moves.push(((*item).clone(), (*entry).clone()));
        moved_blobs.insert(sha.to_owned());
    }
    plan.add.extend(
        new.into_iter()
            .filter(|e| !blob_new(e) || !moved_blobs.contains(&e.sha))
            .cloned(),
    );
    plan.remove.extend(
        vanished
            .into_iter()
            .filter(|item| {
                item.remote_id.is_some()
                    || item
                        .blob_sha
                        .as_ref()
                        .is_none_or(|sha| !moved_blobs.contains(sha))
            })
            .cloned(),
    );
}

/// The last name of a `/`-separated path.
fn last_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `parent/name`, or `name` at the top.
fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// The unsuffixed collision family of `name`, when it already ends in a numbered suffix. This
/// lets a generated `a (1).md` that meets a literal name continue as `a (2).md`, and lets a
/// new literal `a (2).md` continue the existing `a.md`, `a (2).md` allocation as
/// `a (3).md`, rather than starting a second suffix family.
fn collision_base_name(name: &str, editor: Editor) -> Option<String> {
    let lower = name.to_lowercase();
    let split = match editor.native_extension() {
        Some(ext) if lower.ends_with(ext) => name.len().checked_sub(ext.len())?,
        _ => name.rfind('.').filter(|dot| *dot > 0).unwrap_or(name.len()),
    };
    let (stem, extension) = name.split_at_checked(split)?;
    let open = stem.rfind(" (")?;
    let number = stem.get(open + 2..stem.len().checked_sub(1)?)?;
    if !stem.ends_with(')') || number.parse::<u32>().ok().is_none_or(|n| n < 1) {
        return None;
    }
    Some(format!("{}{extension}", stem.get(..open)?))
}

/// `name` with `number` before the extension, using the same extension split as collision
/// allocation. The ordinary uniqueness allocator advances this number if the generated name
/// is also a literal repository name in the folder.
fn numbered_file_name(name: &str, number: usize) -> String {
    let editor = Editor::for_file_name(name);
    let lower = name.to_lowercase();
    let split = match editor.native_extension() {
        Some(ext) if lower.ends_with(ext) => name.len().saturating_sub(ext.len()),
        _ => name.rfind('.').filter(|dot| *dot > 0).unwrap_or(name.len()),
    };
    let (stem, extension) = name.split_at_checked(split).unwrap_or((name, ""));
    tree::fit(stem, extension, &format!(" ({number})"))
}

fn allocated_file_name(name: &str, names: &HashSet<String>) -> String {
    let editor = Editor::for_file_name(name);
    let candidate = if names.contains(&name.to_lowercase()) {
        collision_base_name(name, editor).unwrap_or_else(|| name.to_owned())
    } else {
        name.to_owned()
    };
    unique_node_name(&candidate, Some(editor), names)
}

/// Whether ShareCraft takes `name` as it is for a folder (`file` false) or a file: no empty,
/// `.` or `..` name, no control, invisible or refused character, no name over the length
/// limit or ending in a dot, nothing trimmed, and for a file a name its editor accepts.
fn nameable(name: &str, file: bool) -> bool {
    if validate_node_name(name) != Ok(name) {
        return false;
    }
    !file || validate_document_name(name, Editor::for_file_name(name)).is_ok()
}

/// What of the tree `entries` the library shows, below `folder` (`/`-separated, outer slashes
/// ignored; empty for the whole repository), with paths relative to it, and what it hides.
///
/// Symbolic links and submodules are hidden and counted, never shown as files. A file with a
/// name ShareCraft refuses anywhere in its path (see [`nameable`]) is hidden and counted as
/// unnameable. Files whose sibling names are equal ignoring case are ordered by original
/// repository path byte order and all shown with numbered suffixes starting at `(1)`; every
/// member is counted as renamed. Folders retain the ordinary first-name-wins allocation and
/// are shown only when they hold a shown file. Policy and size are judged by the caller.
///
/// The result is in path order, each folder before what is in it.
#[must_use]
pub fn shown_names(entries: Vec<TreeEntry>, folder: &str) -> (Vec<Entry>, Hidden) {
    shown_names_with_allocations(entries, folder, &[], false, false)
}

/// As [`shown_names`], preserving displayed folder allocations. File allocations are recomputed
/// from original repository paths so a collision group can grow, shrink and renumber while the
/// source identity remains attached to the same node.
///
/// `bucket` is true for an S3 library, where a folder is a key prefix rather than an object:
/// every folder's repository path ends in `/` (so a file `a` and a folder `a/` are distinct
/// records, whatever is beside them), and a folder listed on its own (a zero-byte marker) is
/// shown even when it holds no shown file. A file whose exact path is also a folder's (only a
/// bucket can hold both) is numbered and the folder keeps the name, unless the file already
/// shows under its own name, which it then keeps.
///
/// `listed_folders` is true where a folder listed on its own is a real item of the store and
/// shown even when it holds no shown file (a bucket's zero-byte marker; a SharePoint folder).
fn shown_names_with_allocations(
    entries: Vec<TreeEntry>,
    folder: &str,
    allocated: &[SourceItem],
    bucket: bool,
    listed_folders_shown: bool,
) -> (Vec<Entry>, Hidden) {
    let folder = folder.trim_matches('/');
    let mut hidden = Hidden::default();
    let mut files: Vec<(String, String, u64)> = Vec::new();
    let mut listed_folders: Vec<String> = Vec::new();
    // The store's identity of each item that has one, by path below `folder`.
    let mut ids: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let relative = if folder.is_empty() {
            Some(entry.path.as_str())
        } else {
            entry
                .path
                .strip_prefix(folder)
                .and_then(|rest| rest.strip_prefix('/'))
        };
        let Some(relative) = relative.filter(|r| !r.is_empty()) else {
            continue;
        };
        if let Some(id) = &entry.remote_id {
            ids.insert(relative.trim_end_matches('/').to_owned(), id.clone());
        }
        match entry.kind {
            EntryKind::Symlink => hidden.symlinks += 1,
            EntryKind::Submodule => hidden.submodules += 1,
            EntryKind::Dir => {
                if (bucket || listed_folders_shown)
                    && relative.split('/').all(|name| nameable(name, false))
                {
                    listed_folders.push(relative.to_owned());
                }
            }
            EntryKind::File => {
                let mut parts = relative.split('/').rev();
                let file_ok = parts.next().is_some_and(|name| nameable(name, true));
                if file_ok && parts.all(|name| nameable(name, false)) {
                    files.push((relative.to_owned(), entry.sha, entry.size));
                } else {
                    hidden.unnameable += 1;
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    listed_folders.sort();
    listed_folders.dedup();

    // Every folder shown: those holding a shown file and, for a bucket, those listed alone.
    let mut folder_paths: HashSet<String> = HashSet::new();
    let ancestors = |path: &str, into: &mut HashSet<String>| {
        let mut parent = parent_path(path);
        while !parent.is_empty() && into.insert(parent.to_owned()) {
            parent = parent_path(parent);
        }
    };
    for (path, _, _) in &files {
        ancestors(path, &mut folder_paths);
    }
    for path in &listed_folders {
        folder_paths.insert(path.clone());
        ancestors(path, &mut folder_paths);
    }

    // Files that already show under their own name keep it beside a folder of that name.
    let shown_plain: HashSet<&str> = allocated
        .iter()
        .filter(|item| {
            item.blob_sha.is_some() && last_name(&item.path) == last_name(&item.repository_path)
        })
        .map(|item| item.repository_path.as_str())
        .collect();

    // Collision membership and numbering come only from original repository siblings. Because
    // `files` is in path byte order, insertion order is the required numbering order. Literal
    // names outside a collision group are reserved so generated `(1)`, `(2)` ... names advance
    // through the ordinary case-insensitive uniqueness mechanism instead of displacing them.
    let mut groups: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (path, _, _) in &files {
        groups
            .entry((parent_path(path).to_owned(), last_name(path).to_lowercase()))
            .or_default()
            .push(path.clone());
    }
    let mut collision_numbers = HashMap::new();
    let mut plain_file_names: HashMap<String, HashSet<String>> = HashMap::new();
    for ((parent, _), paths) in groups {
        let beside_folder = paths.len() == 1
            && paths.first().is_some_and(|path| {
                folder_paths.contains(path) && !shown_plain.contains(path.as_str())
            });
        if paths.len() > 1 || beside_folder {
            for (index, path) in paths.into_iter().enumerate() {
                collision_numbers.insert(path, index + 1);
            }
        } else if let Some(path) = paths.first() {
            plain_file_names
                .entry(parent)
                .or_default()
                .insert(last_name(path).to_lowercase());
        }
    }

    let mut wanted = folder_paths.clone();
    wanted.extend(files.iter().map(|(path, _, _)| path.clone()));
    let mut reserved: HashMap<String, HashMap<String, String>> = HashMap::new();
    for item in allocated.iter().filter(|item| item.blob_sha.is_none()) {
        let original = item
            .repository_path
            .strip_suffix('/')
            .unwrap_or(&item.repository_path);
        if !wanted.contains(original) {
            continue;
        }
        reserved
            .entry(parent_path(original).to_owned())
            .or_default()
            .insert(original.to_owned(), last_name(&item.path).to_owned());
    }

    // What to show, in path order: each file, and each folder listed on its own (no leaf).
    let mut items: Vec<(String, Option<(String, u64)>)> = files
        .into_iter()
        .map(|(path, sha, size)| (path, Some((sha, size))))
        .chain(listed_folders.into_iter().map(|path| (path, None)))
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));

    // Shown path of each folder, by its path in the repository; lower-cased names taken in
    // each shown folder.
    let mut folders: HashMap<String, String> = HashMap::new();
    let mut taken: HashMap<String, HashSet<String>> = HashMap::new();
    let mut shown = Vec::new();
    for (path, leaf) in items {
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = if leaf.is_some() {
            match parts.pop() {
                Some(name) => name,
                None => continue,
            }
        } else {
            ""
        };
        let mut original = String::new();
        let mut parent = String::new();
        for part in parts {
            let original_parent = original.clone();
            original = join(&original, part);
            if let Some(known) = folders.get(&original) {
                parent = known.clone();
                continue;
            }
            let names = taken.entry(parent.clone()).or_default();
            if let Some(for_parent) = reserved.get(&original_parent) {
                names.extend(for_parent.values().map(|name| name.to_lowercase()));
            }
            if let Some(literals) = plain_file_names.get(&original_parent) {
                names.extend(literals.iter().cloned());
            }
            let given = reserved
                .get(&original_parent)
                .and_then(|for_parent| for_parent.get(&original))
                .filter(|name| nameable(name, false))
                .cloned()
                .unwrap_or_else(|| unique_node_name(part, None, names));
            if given != part {
                hidden.renamed += 1;
            }
            names.insert(given.to_lowercase());
            let at = join(&parent, &given);
            folders.insert(original.clone(), at.clone());
            shown.push(Entry {
                path: at.clone(),
                repository_path: if bucket {
                    format!("{original}/")
                } else {
                    original.clone()
                },
                sha: String::new(),
                size: 0,
                dir: true,
                remote_id: ids.get(&original).cloned(),
            });
            parent = at;
        }
        let Some((sha, size)) = leaf else {
            continue;
        };
        let names = taken.entry(parent.clone()).or_default();
        let original_parent = parent_path(&path);
        if let Some(for_parent) = reserved.get(original_parent) {
            names.extend(for_parent.values().map(|name| name.to_lowercase()));
        }
        if let Some(literals) = plain_file_names.get(original_parent) {
            names.extend(literals.iter().cloned());
        }
        let given = collision_numbers.get(&path).map_or_else(
            || name.to_owned(),
            |number| {
                // A collision member may never fall back to the unsuffixed base when a literal
                // numbered name is taken: every member must remain visibly numbered.
                let mut unavailable = names.clone();
                unavailable.insert(name.to_lowercase());
                allocated_file_name(&numbered_file_name(name, *number), &unavailable)
            },
        );
        if given != name {
            hidden.renamed += 1;
        }
        names.insert(given.to_lowercase());
        let remote_id = ids.get(&path).cloned();
        shown.push(Entry {
            path: join(&parent, &given),
            repository_path: path,
            sha,
            size,
            dir: false,
            remote_id,
        });
    }
    shown.sort_by(|a, b| a.path.cmp(&b.path));
    (shown, hidden)
}

/// What a sync that changed the library did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncReport {
    /// The commit now mirrored.
    pub commit: String,
    /// Files added, given new versions, moved to the recycle bin, and moved or renamed.
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub moved: usize,
    pub hidden: Hidden,
    /// The bytes of every file the library now mirrors.
    pub bytes: u64,
}

/// Why a sync did not happen. Each message is a plain sentence of ours.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    /// The repository, branch or token no longer works; someone must change the connection.
    #[error("{0}")]
    NotConnected(String),
    /// GitHub's rate limit is reached until then.
    #[error("GitHub's rate limit is reached; the library is synced again after {0}")]
    RateLimited(OffsetDateTime),
    /// Anything else; worth trying again later.
    #[error("{0}")]
    Failed(String),
}

/// The authenticated context the token of `library` is sealed with.
#[must_use]
pub fn token_context(library: NodeId) -> Vec<u8> {
    format!("source-token:{}", library.0).into_bytes()
}

/// The authenticated context the webhook secret of `library` is sealed with.
#[must_use]
pub fn webhook_context(library: NodeId) -> Vec<u8> {
    format!("source-webhook:{}", library.0).into_bytes()
}

/// Abandons every upload session whose file would go into the connected library `library`
/// (into it or anything below it), whoever started it: a session started while the library
/// was still empty and ordinary must not finish into it once it is connected. Answers how many
/// were abandoned; failures are logged.
pub async fn abandon_uploads_into(state: &AppState, library: NodeId) -> usize {
    let db = state.db();
    let site = match db.node(library).await {
        Ok(Some(node)) => node.site,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return 0;
        }
    };
    let sessions = match db.uploads_in_site(site).await {
        Ok(sessions) => sessions,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return 0;
        }
    };
    let mut abandoned = 0;
    for id in sessions {
        let session = match db.upload_session(id).await {
            Ok(Some(session)) => session,
            // Finished or abandoned meanwhile.
            Ok(None) => continue,
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                continue;
            }
        };
        let place = match session.target {
            UploadTarget::NewFile { parent } => parent,
            UploadTarget::NewVersion { doc } => doc.into(),
        };
        match db.source_library_of(place).await {
            Ok(Some(found)) if found == library => {}
            Ok(_) => continue,
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                continue;
            }
        }
        match crate::api::uploads::abandon_session(state, id).await {
            Ok(()) => abandoned += 1,
            Err(e) => eprintln!(
                "sharecraft-server: could not abandon an upload into library {}: {}",
                library.0,
                e.code()
            ),
        }
    }
    abandoned
}

/// Puts each connection left `syncing` and last checked before `before` back to `connecting`
/// when its source advisory lock is free, so it is due again; how many. The server's start calls
/// it with the time it starts (no sync of this process runs before), [`sync_once`] with
/// [`STALE_SYNC`] ago. A failure is logged.
pub async fn recover_stale_syncs(state: &AppState, before: OffsetDateTime) -> usize {
    match state.db().reset_stale_syncs(before).await {
        Ok(n) => usize::try_from(n).unwrap_or(usize::MAX),
        Err(e) => {
            eprintln!("sharecraft-server: cannot recover cut-short syncs: {e}");
            0
        }
    }
}

/// The most syncs that run at once.
pub const MAX_SYNCS: usize = 2;
/// How often the worker looks for due libraries when nothing wakes it.
const POLL: std::time::Duration = std::time::Duration::from_secs(60);
/// How soon a library is tried again when its sync found it busy or changed meanwhile.
const AGAIN_SOON: std::time::Duration = std::time::Duration::from_secs(1);
/// The most due libraries taken at a time.
const BATCH: i64 = 32;
/// The wait after a first failed sync, in seconds; it doubles with each failure in a row.
const FIRST_BACK_OFF: i64 = 60;
/// The longest wait after failed syncs, in seconds.
const MAX_BACK_OFF: i64 = 60 * 60;
/// The longest a quiet share waits for its next listing, in seconds, unless its own poll time
/// is longer or its listing is slow (see [`next_share_check`]).
const MAX_SHARE_INTERVAL: u64 = 60 * 60;
/// A share is listed again no sooner than this many times as long as its last listing took, so
/// listing loads the file server at most about a fifth of the time.
const LISTING_SPACING: u32 = 4;

/// When a share listed at `now` is listed again: `poll_seconds × 2^quiet_polls` (the listings in
/// a row that changed nothing), at most an hour or `poll_seconds` if that is longer, and never
/// sooner than four times `listing_took` after `now`. Pure; saturates rather than overflows.
#[must_use]
pub fn next_share_check(
    now: OffsetDateTime,
    poll_seconds: u32,
    quiet_polls: u32,
    listing_took: std::time::Duration,
) -> OffsetDateTime {
    let poll = u64::from(poll_seconds.max(1));
    let cap = MAX_SHARE_INTERVAL.max(poll);
    let doubled = 1_u64
        .checked_shl(quiet_polls)
        .and_then(|factor| poll.checked_mul(factor))
        .map_or(cap, |seconds| seconds.min(cap));
    let interval =
        std::time::Duration::from_secs(doubled).max(listing_took.saturating_mul(LISTING_SPACING));
    let longest = std::time::Duration::from_secs(cap);
    time::Duration::try_from(interval)
        .ok()
        .and_then(|interval| now.checked_add(interval))
        .or_else(|| {
            time::Duration::try_from(longest)
                .ok()
                .and_then(|longest| now.checked_add(longest))
        })
        .unwrap_or(now)
}

/// The longest a quiet SharePoint library waits for its next read, in seconds, unless its own
/// poll time is longer (see [`next_graph_check`]).
pub const MAX_GRAPH_INTERVAL: u64 = 30 * 60;

/// When a SharePoint library read at `now` is read again: `poll_seconds × 2^quiet_polls` (the
/// reads in a row that found nothing changed), at most 1 800 seconds or `poll_seconds` if that is
/// longer. Pure; saturates rather than overflows.
#[must_use]
pub fn next_graph_check(
    now: OffsetDateTime,
    poll_seconds: u32,
    quiet_polls: u32,
) -> OffsetDateTime {
    let poll = u64::from(poll_seconds.max(1));
    let cap = MAX_GRAPH_INTERVAL.max(poll);
    let seconds = 1_u64
        .checked_shl(quiet_polls)
        .and_then(|factor| poll.checked_mul(factor))
        .map_or(cap, |seconds| seconds.min(cap));
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| now.checked_add(time::Duration::seconds(seconds)))
        .unwrap_or(now)
}

/// The sync worker's shared state: the libraries woken (a set, so wakes coalesce), the ones
/// being synced, the failures in a row of each, and the turns.
pub struct Sources {
    /// Woken and not yet looked at.
    pending: Mutex<HashSet<NodeId>>,
    /// Being synced (or waiting for a turn); `true` when woken again meanwhile.
    running: Mutex<HashMap<NodeId, bool>>,
    /// Failed syncs in a row, for the back-off. Kept in memory only.
    failures: Mutex<HashMap<NodeId, u32>>,
    /// Share listings in a row that changed nothing, for the adaptive poll (see
    /// [`next_share_check`]). Kept in memory only, so a restart starts every count over.
    quiet: Mutex<HashMap<NodeId, u32>>,
    /// Libraries being disconnected: no sync of them starts, a listing under way gives up at
    /// its next folder, and a sync that ends meanwhile does not make them due again.
    stopping: Mutex<HashMap<NodeId, usize>>,
    /// Taken by each running sync.
    turns: Arc<Semaphore>,
    /// A test seam held immediately before a worker starts a chosen source.
    start_gate: Arc<RwLock<()>>,
    /// Signals a worker waiting at [`Sources::start_gate`].
    start_held: Notify,
    /// A test seam held as a spawned worker child enters its future.
    child_start_gate: Arc<RwLock<()>>,
    /// Signals that a worker child reached [`Sources::child_start_gate`].
    child_started: Notify,
    /// Told when a library is woken.
    wake: Notify,
    /// A test seam: listings that stand in for a library's store, each entry with the identity
    /// a store such as SharePoint gives it (see [`Sources::script_listing_for_tests`]).
    scripted: Mutex<HashMap<NodeId, Vec<TreeEntry>>>,
}

impl Default for Sources {
    fn default() -> Self {
        Sources {
            pending: Mutex::new(HashSet::new()),
            running: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            quiet: Mutex::new(HashMap::new()),
            stopping: Mutex::new(HashMap::new()),
            turns: Arc::new(Semaphore::new(MAX_SYNCS)),
            start_gate: Arc::new(RwLock::new(())),
            start_held: Notify::new(),
            child_start_gate: Arc::new(RwLock::new(())),
            child_started: Notify::new(),
            wake: Notify::new(),
            scripted: Mutex::new(HashMap::new()),
        }
    }
}

/// Locks `m`, also if a holder panicked.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sources {
    /// Asks the worker to sync `library` at once, without waiting for its poll time (a webhook
    /// delivery, a change of the connection). Wakes before it runs coalesce into one sync; a
    /// wake while it runs syncs it again after. A connection that stopped (`not_connected`) or
    /// waits for a retry time is not synced by a wake. A wake ignores a share's next check
    /// time and starts its count of quiet listings over.
    pub fn wake(&self, library: NodeId) {
        lock(&self.quiet).remove(&library);
        lock(&self.pending).insert(library);
        self.wake.notify_one();
    }

    /// Whether `library` was woken and not yet looked at, forgetting the wake. A test seam: the
    /// servers of tests that run no workers keep every wake here.
    #[doc(hidden)]
    pub fn take_wake_for_tests(&self, library: NodeId) -> bool {
        lock(&self.pending).remove(&library)
    }

    /// Makes the next syncs of `library` read `entries` (whatever its kind) instead of its
    /// store, read on demand as a share's files are. A test seam for the identity rules of the
    /// plan, which no connected store exercises yet.
    #[doc(hidden)]
    pub fn script_listing_for_tests(&self, library: NodeId, entries: Vec<TreeEntry>) {
        lock(&self.scripted).insert(library, entries);
    }

    /// The listing scripted for `library`, if a test scripted one.
    fn scripted(&self, library: NodeId) -> Option<Vec<TreeEntry>> {
        lock(&self.scripted).get(&library).cloned()
    }

    /// Forgets the failures in a row of `library`: someone changed the connection.
    pub(crate) fn forget_failures(&self, library: NodeId) {
        lock(&self.failures).remove(&library);
    }

    /// Counts a finished share listing of `library` and answers its quiet listings in a row: a
    /// listing that `changed` something, or one woken again while it ran (the wake asked for a
    /// fresh start), starts the count over; one that changed nothing adds one.
    fn quiet_after(&self, library: NodeId, changed: bool) -> u32 {
        let woken = lock(&self.running).get(&library).copied().unwrap_or(false);
        let mut quiet = lock(&self.quiet);
        if changed || woken {
            quiet.remove(&library);
            return 0;
        }
        let count = quiet.entry(library).or_insert(0);
        // From 32 on the interval is at its cap whatever the count.
        *count = count.saturating_add(1).min(32);
        *count
    }

    /// Starts the count of quiet listings of `library` over: its listing failed.
    fn forget_quiet(&self, library: NodeId) {
        lock(&self.quiet).remove(&library);
    }

    /// Stops the syncs of `library` until the answer is dropped (a disconnect): none starts, a
    /// listing under way gives up at its next folder, and one that ends meanwhile does not make
    /// the library due again; a listing that gives up records nothing. Stops of one library
    /// are counted, so the syncs stay stopped until every holder has dropped its answer.
    pub fn stop(&self, library: NodeId) -> Stopping<'_> {
        let mut stopping = lock(&self.stopping);
        let holders = stopping.entry(library).or_insert(0);
        *holders = holders.saturating_add(1);
        Stopping {
            sources: self,
            library,
        }
    }

    /// Whether `library` is being synced, or is woken and waits for its turn.
    pub(crate) fn is_running(&self, library: NodeId) -> bool {
        lock(&self.running).contains_key(&library) || lock(&self.pending).contains(&library)
    }

    /// Whether `library` is being disconnected (see [`Sources::stop`]).
    pub(crate) fn is_stopping(&self, library: NodeId) -> bool {
        lock(&self.stopping).contains_key(&library)
    }

    /// Holds worker source starts until the returned guard is dropped.
    ///
    /// This is a test seam for changes recorded after a worker takes its global turn but before
    /// it atomically starts the source.
    #[doc(hidden)]
    pub async fn hold_starts(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.start_gate).write_owned().await
    }

    /// Waits until a worker reaches the held pre-transition start gate.
    #[doc(hidden)]
    pub async fn wait_start_held(&self) {
        self.start_held.notified().await;
    }

    /// Holds spawned worker children before they enter their sync future.
    #[doc(hidden)]
    pub async fn hold_child_starts(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.child_start_gate).write_owned().await
    }

    /// Waits until a spawned worker child is held by [`Sources::hold_child_starts`].
    #[doc(hidden)]
    pub async fn wait_child_start(&self) {
        self.child_started.notified().await;
    }

    fn take_pending(&self) -> Vec<NodeId> {
        std::mem::take(&mut *lock(&self.pending))
            .into_iter()
            .collect()
    }

    fn has_pending(&self) -> bool {
        !lock(&self.pending).is_empty()
    }

    /// Takes `library` to sync; `false` if it is being synced already, which then, if `woken`,
    /// syncs it again after.
    fn start(&self, library: NodeId, woken: bool) -> bool {
        let mut running = lock(&self.running);
        match running.get_mut(&library) {
            Some(again) => {
                *again |= woken;
                false
            }
            None => {
                running.insert(library, false);
                true
            }
        }
    }

    /// Gives `library` up after its sync; whether it was woken meanwhile.
    fn done(&self, library: NodeId) -> bool {
        lock(&self.running).remove(&library).unwrap_or(false)
    }

    /// The wait after a failed sync of `library`: 60 seconds, doubled for each failure in a
    /// row before it, at most an hour. Counts this failure.
    fn back_off(&self, library: NodeId) -> time::Duration {
        let mut failures = lock(&self.failures);
        let before = failures.entry(library).or_insert(0);
        let seconds = (0..*before).fold(FIRST_BACK_OFF, |s, _| (s * 2).min(MAX_BACK_OFF));
        *before = before.saturating_add(1).min(32);
        time::Duration::seconds(seconds)
    }
}

/// The syncs of a library stopped by [`Sources::stop`], until this is dropped.
pub struct Stopping<'a> {
    sources: &'a Sources,
    library: NodeId,
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        let mut stopping = lock(&self.sources.stopping);
        if let HashEntry::Occupied(mut holders) = stopping.entry(self.library) {
            *holders.get_mut() = holders.get().saturating_sub(1);
            if *holders.get() == 0 {
                holders.remove();
            }
        }
    }
}

/// Syncs every library that is woken (see [`Sources::wake`]) or due (see
/// [`records::Db::due_sources`]) as of `now`, at most [`MAX_SYNCS`] at once, and waits for
/// them. Answers how many syncs it started. A library already being synced is left to that
/// sync. It ends by keeping the file-share cache within its size ([`crate::external::evict`]),
/// so a lowered size takes effect by the next tick.
pub async fn tick_once(state: &AppState, now: OffsetDateTime) -> usize {
    let mut running = JoinSet::new();
    let count = start_due(state, now, &mut running).await;
    while let Some(sync) = running.join_next().await {
        if let Err(e) = sync {
            eprintln!("sharecraft-server: a sync did not finish: {e}");
        }
    }
    crate::external::evict(state).await;
    count
}

/// Starts the syncs of the libraries woken or due as of `now` in `running`; how many.
async fn start_due(state: &AppState, now: OffsetDateTime, running: &mut JoinSet<()>) -> usize {
    recover_stale_syncs(state, now.checked_sub(STALE_SYNC).unwrap_or(now)).await;
    let sources = state.sources();
    let db = state.db();
    let woken = sources.take_pending();
    let mut chosen: Vec<(NodeId, bool)> = Vec::new();
    match db.wakeable_sources(now, &woken).await {
        Ok(ids) => chosen.extend(ids.into_iter().map(|id| (id, true))),
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            // Kept, to be looked at again soon.
            lock(&sources.pending).extend(woken);
        }
    }
    match db.due_sources(now, BATCH).await {
        Ok(ids) => {
            for id in ids {
                if !chosen.iter().any(|(c, _)| *c == id) {
                    chosen.push((id, false));
                }
            }
        }
        Err(e) => eprintln!("sharecraft-server: database failure: {e}"),
    }
    let mut started = 0;
    for (library, _) in chosen.into_iter().filter(|(library, woken)| {
        !sources.is_stopping(*library) && sources.start(*library, *woken)
    }) {
        started += 1;
        let mut guard = RunningGuard::new(state.clone(), library);
        running.spawn({
            let state = state.clone();
            async move {
                state.sources().child_started.notify_one();
                let child_start = state.sources().child_start_gate.read().await;
                drop(child_start);
                guard.finish(sync_one(&state, library, now).await);
            }
        });
    }
    started
}

/// Removes a child from the in-memory running set whether it returns or is aborted with its
/// worker. A wake received while it ran is restored; a busy or superseded start is retried soon.
struct RunningGuard {
    state: AppState,
    library: NodeId,
    retry_soon: bool,
}

impl RunningGuard {
    fn new(state: AppState, library: NodeId) -> Self {
        Self {
            state,
            library,
            retry_soon: false,
        }
    }

    fn finish(&mut self, retry_soon: bool) {
        self.retry_soon = retry_soon;
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let sources = self.state.sources();
        if sources.done(self.library) {
            sources.wake(self.library);
        } else if self.retry_soon {
            let state = self.state.clone();
            let library = self.library;
            tokio::spawn(async move {
                tokio::time::sleep(AGAIN_SOON).await;
                state.sources().wake(library);
            });
        } else if sources.has_pending() {
            sources.wake.notify_one();
        }
    }
}

/// Tells a library's watchers about a sync (D140): an update is under way when it is made, a
/// change once it is dropped having applied one, and the update has ended once it is dropped,
/// whatever the outcome (an error, or a task cut short, included).
struct SyncEvents<'a> {
    state: &'a AppState,
    library: NodeId,
    applied: bool,
    /// What the library's status was when the sync started.
    before: (SourceState, Option<String>),
}

impl<'a> SyncEvents<'a> {
    fn start(state: &'a AppState, library: NodeId, before: &SourceStatus) -> Self {
        state
            .library_events()
            .notify(library, LibraryEvent::Updating(true));
        Self {
            state,
            library,
            applied: false,
            before: (before.state, before.last_error.clone()),
        }
    }

    /// Notes how the sync ended, to be told before the update ends: a change when it applied a
    /// listing, failed while applying (half applied), or left the library's status (state or
    /// last error: away, back, failed, not connected) other than it was.
    async fn settle(&mut self, applied: bool, failed_applying: bool) {
        let after = match self.state.db().source_of(self.library).await {
            Ok(Some((_, status))) => Some((status.state, status.last_error)),
            Ok(None) => None,
            Err(_) => Some(self.before.clone()),
        };
        self.applied = applied || failed_applying || after.is_some_and(|a| a != self.before);
    }
}

impl Drop for SyncEvents<'_> {
    fn drop(&mut self) {
        let events = self.state.library_events();
        if self.applied {
            events.notify(self.library, LibraryEvent::Changed);
        }
        events.notify(self.library, LibraryEvent::Updating(false));
    }
}

/// A worker start after its per-library advisory lock has been considered.
enum WorkerStart {
    Started(Box<StartedSync>),
    BusyOrSuperseded,
    Ineligible,
}

struct StartedSync {
    source_lock: SourceLock,
    config: SourceConfig,
    status: SourceStatus,
    generation: i64,
}

async fn start_worker_sync(state: &AppState, library: NodeId, now: OffsetDateTime) -> WorkerStart {
    let db = state.db();
    let source_lock = match db.try_lock_source(library).await {
        Ok(Some(source_lock)) => source_lock,
        Ok(None) => return WorkerStart::BusyOrSuperseded,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return WorkerStart::Ineligible;
        }
    };
    // Being disconnected: the turn is given up at once for the disconnect to take.
    if state.sources().is_stopping(library) {
        return WorkerStart::Ineligible;
    }
    let generation = match db.source_generation(library).await {
        Ok(Some(generation)) => generation,
        Ok(None) => return WorkerStart::Ineligible,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return WorkerStart::Ineligible;
        }
    };
    let (config, status) = match db.source_of(library).await {
        Ok(Some(source)) => source,
        Ok(None) => return WorkerStart::Ineligible,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return WorkerStart::Ineligible;
        }
    };
    state.sources().start_held.notify_one();
    let start_guard = state.sources().start_gate.read().await;
    let transition = db
        .mark_source_syncing_if_eligible(library, now, generation)
        .await;
    drop(start_guard);
    match transition {
        Ok(SourceSyncTransition::Started) => WorkerStart::Started(Box::new(StartedSync {
            source_lock,
            config,
            status,
            generation,
        })),
        Ok(SourceSyncTransition::Superseded) => WorkerStart::BusyOrSuperseded,
        Ok(SourceSyncTransition::Ineligible) => WorkerStart::Ineligible,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            WorkerStart::Ineligible
        }
    }
}

/// Syncs `library` as of `now`, taking a turn first, and keeps the back-off: after a failure
/// worth retrying (`failed`) no sync is tried before 60 seconds, doubled for each failure in a
/// row, at most an hour; a success, or a stop for someone to act on (`not_connected`), starts
/// the count over. Whether it is to be tried again soon: it was busy (`Ok(None)` while
/// another sync of it ran), or changed meanwhile (due again at once).
async fn sync_one(state: &AppState, library: NodeId, now: OffsetDateTime) -> bool {
    let waiting = std::time::Instant::now();
    let Ok(_turn) = Arc::clone(&state.sources().turns).acquire_owned().await else {
        return false;
    };
    let outcome = match start_worker_sync(state, library, now).await {
        WorkerStart::Started(started) => {
            let queued = waiting.elapsed();
            let StartedSync {
                source_lock,
                config,
                status,
                generation,
            } = *started;
            let mut events = SyncEvents::start(state, library, &status);
            let outcome = run_kind(state, &config, &status, now, generation).await;
            let half = matches!(&outcome, Err(failure) if failure.applying);
            let finished = finish(state, &config, status, now, queued, outcome, generation).await;
            events.settle(matches!(finished, Ok(Some(_))), half).await;
            drop(source_lock);
            finished
        }
        WorkerStart::BusyOrSuperseded => return true,
        WorkerStart::Ineligible => return false,
    };
    let current = match state.db().source_of(library).await {
        Ok(Some((_, status))) => status.state,
        // Disconnected meanwhile.
        Ok(None) => return false,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return false;
        }
    };
    let sources = state.sources();
    match (outcome, current) {
        (Err(SyncError::Failed(_)), SourceState::Failed) => {
            let until = now.checked_add(sources.back_off(library)).unwrap_or(now);
            if let Err(e) = state.db().back_off_source(library, until).await {
                eprintln!("sharecraft-server: database failure: {e}");
            }
            false
        }
        (_, SourceState::Ok | SourceState::NotConnected) => {
            sources.forget_failures(library);
            false
        }
        (_, SourceState::Connecting | SourceState::Syncing) => true,
        _ => false,
    }
}

/// The sync worker, running until dropped.
pub struct Worker {
    task: JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the sync worker: it starts the syncs of woken and due libraries whenever a library
/// is woken and every minute (every second while a woken library waits), without waiting for
/// them to finish. At most once a minute it also keeps the file-share cache within its size
/// ([`crate::external::evict`]), so a lowered size takes effect within a minute.
pub fn start_worker(state: AppState) -> Worker {
    let task = tokio::spawn(async move {
        let mut running = JoinSet::new();
        let mut evicted: Option<tokio::time::Instant> = None;
        let mut swept: Option<tokio::time::Instant> = None;
        // The sweep runs on its own task (owned here, so dropping the worker stops it): a
        // provider that hangs must not hold up the syncs. A tick is skipped while one runs.
        let mut sweeping = JoinSet::new();
        loop {
            while sweeping.try_join_next().is_some() {}
            while let Some(finished) = running.try_join_next() {
                if let Err(e) = finished {
                    eprintln!("sharecraft-server: a sync did not finish: {e}");
                }
            }
            // The JoinSet owns every started sync, so dropping this worker stops them too.
            start_due(&state, OffsetDateTime::now_utc(), &mut running).await;
            if evicted.is_none_or(|at| at.elapsed() >= POLL.saturating_sub(AGAIN_SOON)) {
                crate::external::evict(&state).await;
                evicted = Some(tokio::time::Instant::now());
            }
            // Secrets forgotten while their values live at the secret provider are deleted
            // there, and a delete that failed is tried again.
            if sweeping.is_empty()
                && swept.is_none_or(|at| at.elapsed() >= POLL.saturating_sub(AGAIN_SOON))
            {
                let state = state.clone();
                sweeping.spawn(async move {
                    state.secret_store().sweep_forgotten(state.db()).await;
                });
                swept = Some(tokio::time::Instant::now());
            }
            let wait = if state.sources().has_pending() {
                AGAIN_SOON
            } else {
                POLL
            };
            tokio::select! {
                () = state.sources().wake.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    });
    Worker { task }
}

/// Syncs `library` with its branch as of `now`. `Ok(None)` means no new report: either the
/// branch was unchanged or this sync was busy/superseded. Callers other than the worker must
/// check the source state to tell which. Otherwise the answer says what changed. The
/// connection's status says how it went; `source.synced` (counts and the short commit id) or
/// `source.failed` (the reason) is recorded. A connection left `syncing` by a sync cut short
/// over [`STALE_SYNC`] ago is made due again first.
///
/// # Errors
/// `NotConnected` when the library is not connected, or the repository, branch, token or the
/// person who connected it no longer works; `RateLimited` until GitHub allows requests again;
/// `Failed` for anything else. None of them changes anything in the library unless the
/// failure came while applying, where what was applied stays recorded.
pub async fn sync_once(
    state: &AppState,
    library: NodeId,
    now: OffsetDateTime,
) -> Result<Option<SyncReport>, SyncError> {
    recover_stale_syncs(state, now.checked_sub(STALE_SYNC).unwrap_or(now)).await;
    let db = state.db();
    let Some(_turn) = db.try_lock_source(library).await.map_err(db_failed)? else {
        return Ok(None);
    };
    let not_connected =
        || SyncError::NotConnected("This library is not connected to a repository.".to_owned());
    // Read before the configuration: a change between the two reads moves the generation, so
    // this sync then records nothing (see `finish`).
    let generation = db
        .source_generation(library)
        .await
        .map_err(db_failed)?
        .ok_or_else(not_connected)?;
    let Some((config, status)) = db.source_of(library).await.map_err(db_failed)? else {
        return Err(not_connected());
    };
    // Holding the lock, nothing else is syncing it: a `syncing` state here was cut short. If
    // the connection changed since it was read, the sync woken by that change does the work.
    if !db
        .mark_source_syncing(library, now, generation)
        .await
        .map_err(db_failed)?
    {
        return Ok(None);
    }
    let mut events = SyncEvents::start(state, library, &status);
    let outcome = run_kind(state, &config, &status, now, generation).await;
    let half = matches!(&outcome, Err(failure) if failure.applying);
    let finished = finish(
        state,
        &config,
        status.clone(),
        now,
        std::time::Duration::ZERO,
        outcome,
        generation,
    )
    .await;
    events.settle(matches!(finished, Ok(Some(_))), half).await;
    finished
}

/// Runs a sync of the library `config` connects, with the source of its kind.
async fn run_kind(
    state: &AppState,
    config: &SourceConfig,
    status: &SourceStatus,
    now: OffsetDateTime,
    generation: i64,
) -> Result<Outcome, Failure> {
    if let Some(entries) = state.sources().scripted(config.library) {
        return run(&Scripted(entries), state, config, status, now, generation).await;
    }
    match config.kind {
        SourceKind::Github => run(&GithubSource, state, config, status, now, generation).await,
        SourceKind::Share => run(&ShareSource, state, config, status, now, generation).await,
        SourceKind::S3 => run(&S3Source, state, config, status, now, generation).await,
        SourceKind::SharePoint => run(&GraphSource, state, config, status, now, generation).await,
    }
}

/// A listing scripted by a test (see [`Sources::script_listing_for_tests`]): read as it is,
/// its files read on demand.
struct Scripted(Vec<TreeEntry>);

impl StorageSource for Scripted {
    type Seen = ();

    fn content(&self) -> ContentMode {
        ContentMode::External
    }

    async fn look(
        &self,
        _state: &AppState,
        _config: &SourceConfig,
        _status: &SourceStatus,
        _dirty: bool,
    ) -> Result<Look<()>, SyncError> {
        Ok(Look::Listing(Box::new(Listing {
            entries: self.0.clone(),
            protected: HashSet::new(),
            bookmark: String::new(),
            etag: None,
            credit: None,
            hidden: Hidden::default(),
            took: std::time::Duration::ZERO,
            modified: HashMap::new(),
            gone: HashSet::new(),
            seen: (),
        })))
    }

    async fn list(&self, _state: &AppState, _listing: &mut Listing<()>) -> Result<(), SyncError> {
        Ok(())
    }

    async fn caps(&self, _state: &AppState) -> Result<SourceCaps, SyncError> {
        Ok(SourceCaps {
            max_files: usize::try_from(DEFAULT_SOURCE_MAX_FILES).unwrap_or(usize::MAX),
            max_bytes: None,
        })
    }

    async fn fetch(
        &self,
        _state: &AppState,
        _config: &SourceConfig,
        _listing: &Listing<()>,
        _caps: SourceCaps,
        _needed: &HashMap<String, u64>,
    ) -> Result<HashMap<String, Held>, SyncError> {
        Ok(HashMap::new())
    }
}

/// What a sync that did not fail found.
enum Outcome {
    /// Nothing to do; the ETag to keep.
    Unchanged {
        etag: Option<String>,
        listing_detail: Option<serde_json::Value>,
        /// How long the listing took (zero when nothing was listed).
        took: std::time::Duration,
        /// The source said so before anything was listed: nothing changed there since the last
        /// read (a SharePoint library's schedule backs off on these reads only).
        quiet: bool,
    },
    /// The library now mirrors `report.commit`.
    Synced {
        report: SyncReport,
        etag: Option<String>,
        files: usize,
        content: ContentMode,
        took: std::time::Duration,
    },
}

/// How long until `at`, from `now`, in plain words: "in about 5 minutes", never a raw time.
fn wait_words(at: OffsetDateTime, now: OffsetDateTime) -> String {
    let seconds = u64::try_from((at - now).whole_seconds()).unwrap_or(0);
    let minutes = seconds.div_ceil(60).max(1);
    match minutes {
        1 => "in about a minute".to_owned(),
        2..=119 => format!("in about {minutes} minutes"),
        _ => format!("in about {} hours", minutes.div_ceil(60)),
    }
}

/// Records how the sync of `config` went, as of `now`, in its status and the event log. The
/// status is written only if the connection is still at `generation`: a change made meanwhile
/// (another branch or folder, a token, "Sync now") must not be undone by this sync's bookmark.
/// Then the connection is only made due again at once, marked half applied when it is.
/// `queued` is how long the sync waited after `now` before it started listing.
async fn finish(
    state: &AppState,
    config: &SourceConfig,
    before: SourceStatus,
    now: OffsetDateTime,
    queued: std::time::Duration,
    outcome: Result<Outcome, Failure>,
    generation: i64,
) -> Result<Option<SyncReport>, SyncError> {
    let library = config.library;
    // Being disconnected (see [`Sources::stop`]): a sync that gave up, or failed meanwhile,
    // records no failure, event or back-off; the disconnect removes the connection, or makes
    // it due again itself if it fails.
    if state.sources().is_stopping(library)
        && let Err(Failure { error, .. }) = outcome
    {
        state.sources().forget_quiet(library);
        return Err(error);
    }
    let mut status = SourceStatus {
        last_checked_at: Some(now),
        ..before
    };
    // Recorded only with the status: a sync whose connection changed meanwhile records neither.
    let event: Option<NewEvent>;
    let listing_detail: Option<serde_json::Value>;
    // A share is listed again after an interval that grows while its listings change nothing
    // (see [`next_share_check`]); other sources keep their poll time.
    let share = matches!(config.kind, SourceKind::Share);
    let sources = state.sources();
    let next_check = |changed: bool, took: std::time::Duration| {
        share.then(|| {
            let quiet = sources.quiet_after(library, changed);
            // Counted from when the listing finished, not from `now`: a sync that waited for a
            // turn must not find its next check already past. Whole seconds, so a quick listing
            // keeps the times a tick was given.
            let listed = time::Duration::try_from(std::time::Duration::from_secs(
                queued.saturating_add(took).as_secs(),
            ))
            .ok()
            .and_then(|elapsed| now.checked_add(elapsed))
            .unwrap_or(now);
            next_share_check(listed, config.poll_seconds, quiet, took)
        })
    };
    // A SharePoint library is read again after an interval that grows while its reads find
    // nothing changed; the count is kept in its table (see [`next_graph_check`]).
    let graph = matches!(config.kind, SourceKind::SharePoint);
    let graph_next = async |quiet: bool, took: std::time::Duration| {
        let quiet_polls = match state.db().graph_quiet_step(library, quiet).await {
            Ok(count) => count,
            Err(e) => {
                eprintln!(
                    "sharecraft-server: cannot count the quiet reads of library {}: {e}",
                    library.0
                );
                0
            }
        };
        let listed = time::Duration::try_from(std::time::Duration::from_secs(
            queued.saturating_add(took).as_secs(),
        ))
        .ok()
        .and_then(|elapsed| now.checked_add(elapsed))
        .unwrap_or(now);
        next_graph_check(listed, config.poll_seconds, quiet_polls)
    };
    let answer = match outcome {
        Ok(Outcome::Unchanged {
            etag,
            listing_detail: detail,
            took,
            quiet,
        }) => {
            status.next_check_at = if graph {
                Some(graph_next(quiet, took).await)
            } else {
                next_check(false, took)
            };
            status.state = SourceState::Ok;
            status.etag = etag;
            status.last_error = None;
            status.retry_at = None;
            listing_detail = detail;
            event = None;
            Ok(None)
        }
        Ok(Outcome::Synced {
            report,
            etag,
            files,
            content,
            took,
        }) => {
            status.next_check_at = if graph {
                Some(graph_next(false, took).await)
            } else {
                next_check(true, took)
            };
            status.state = SourceState::Ok;
            status.etag = etag;
            status.last_commit = (!report.commit.is_empty()).then(|| report.commit.clone());
            status.last_synced_at = Some(now);
            status.last_error = None;
            status.retry_at = None;
            status.files = i64::try_from(files).unwrap_or(i64::MAX);
            status.bytes = i64::try_from(report.bytes).unwrap_or(i64::MAX);
            // Files not shown at all. Files shown under a suffixed name (`renamed`) are shown,
            // so they are not counted here; the `source.synced` event carries their number.
            status.hidden = i64::try_from(report.hidden.total()).unwrap_or(i64::MAX);
            listing_detail =
                matches!(content, ContentMode::External).then(|| report.hidden.detail());
            let detail = if matches!(content, ContentMode::External) {
                json!({
                    "added": report.added,
                    "changed": report.changed,
                    "removed": report.removed,
                    "moved": report.moved,
                    "hidden": report.hidden.total(),
                    "renamed": report.hidden.renamed,
                    "files": files,
                    "seconds": took.as_secs_f64(),
                })
            } else {
                json!({
                    "commit": short(&report.commit),
                    "added": report.added,
                    "changed": report.changed,
                    "removed": report.removed,
                    "moved": report.moved,
                    "hidden": report.hidden.total(),
                    "renamed": report.hidden.renamed,
                    "bytes": report.bytes,
                })
            };
            event = Some(NewEvent {
                kind: "source.synced",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail,
            });
            Ok(Some(report))
        }
        Err(Failure { error: e, applying }) => {
            listing_detail = None;
            // Retried after the back-off (`retry_at`), not after a quiet share's long interval.
            status.next_check_at = None;
            if share {
                sources.forget_quiet(library);
            }
            if graph && let Err(e) = state.db().reset_graph_quiet(library).await {
                eprintln!(
                    "sharecraft-server: cannot reset the quiet reads of library {}: {e}",
                    library.0
                );
            }
            if applying {
                // Half applied: never answered as unchanged, even at the last commit.
                status.etag = Some(DIRTY_ETAG.to_owned());
            }
            status.state = match e {
                SyncError::NotConnected(_) => SourceState::NotConnected,
                SyncError::RateLimited(_) => SourceState::RateLimited,
                SyncError::Failed(_) => SourceState::Failed,
            };
            status.retry_at = match e {
                SyncError::RateLimited(at) => Some(at),
                _ => None,
            };
            let reason = match (&e, config.kind) {
                (SyncError::RateLimited(at), SourceKind::SharePoint) => format!(
                    "SharePoint asked ShareCraft to slow down; the library is synced again {}.",
                    wait_words(*at, now)
                ),
                _ => e.to_string(),
            };
            status.last_error = Some(reason.clone());
            event = Some(NewEvent {
                kind: "source.failed",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: json!({ "reason": reason }),
            });
            Err(e)
        }
    };
    let db = state.db();
    let recorded = match db.set_source_status_if(library, &status, generation).await {
        Ok(true) => {
            if let Some(detail) = listing_detail
                && let Err(e) = db
                    .record_listing(library, generation, status.next_check_at, &detail)
                    .await
            {
                eprintln!(
                    "sharecraft-server: cannot record the listing of library {}: {e}",
                    library.0
                );
            }
            if let Some(event) = event {
                state.events().emit(event);
            }
            Ok(())
        }
        // Changed meanwhile: due again at once, still marked if the library is half applied.
        // Being disconnected: not made due again; the disconnect removes the connection, or
        // makes it due itself if it fails.
        Ok(false) if sources.is_stopping(library) => {
            sources.forget_quiet(library);
            Ok(())
        }
        Ok(false) => {
            sources.forget_quiet(library);
            let dirty = (status.etag.as_deref() == Some(DIRTY_ETAG)).then_some(DIRTY_ETAG);
            if let (SourceState::RateLimited, Some(until), Some(error)) =
                (status.state, status.retry_at, status.last_error.as_deref())
            {
                db.rate_limit_source(library, until, error, dirty).await
            } else {
                db.requeue_source(library, dirty).await
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = recorded {
        eprintln!(
            "sharecraft-server: cannot record the sync of library {}: {e}",
            library.0
        );
    }
    // A SharePoint sync that changed files: the holder fetches what is new.
    if graph && matches!(answer, Ok(Some(_))) {
        state.holder().wake(library);
    }
    answer
}

/// The first seven characters of a commit id.
fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The `etag` recorded as a sync starts applying (and kept when it fails or is cut short while
/// applying): the library may be half way between two commits, so the next sync reads the branch in full (no conditional request) and applies
/// its plan even when the branch is back at `last_commit`. It is never sent to GitHub.
const DIRTY_ETAG: &str = "sharecraft:applied-in-part";

/// A failed sync, and whether it failed while applying (see [`DIRTY_ETAG`]).
struct Failure {
    error: SyncError,
    applying: bool,
}

impl From<SyncError> for Failure {
    fn from(error: SyncError) -> Self {
        Failure {
            error,
            applying: false,
        }
    }
}

/// The GitHub details needed after a repository has been listed.
pub(crate) struct GithubSeen {
    repo: RepoRef,
    token: Option<Secret>,
    commit: String,
    tree: String,
    whole: Option<Whole>,
    /// GitHub track: the library, whether it is read and write, its connection's folder, and
    /// the head commit's author.
    library: NodeId,
    read_write: bool,
    folder: String,
    author: Option<String>,
}

/// GitHub as a connected-library storage source.
pub(crate) struct GithubSource;

impl StorageSource for GithubSource {
    type Seen = GithubSeen;

    fn content(&self) -> ContentMode {
        ContentMode::Mirrored
    }

    async fn look(
        &self,
        state: &AppState,
        config: &SourceConfig,
        status: &SourceStatus,
        dirty: bool,
    ) -> Result<Look<Self::Seen>, SyncError> {
        let started = std::time::Instant::now();
        let repo = RepoRef::parse(&format!("{}/{}", config.owner, config.repo)).map_err(|_| {
            SyncError::NotConnected(
                "The repository's name is not one GitHub uses; connect the library again."
                    .to_owned(),
            )
        })?;
        let token = token_of(state, config).await?;
        let github = state.github();
        let sent_etag = if dirty { None } else { status.etag.as_deref() };
        let head = github
            .head(&repo, &config.branch, token.as_ref(), sent_etag)
            .await
            .map_err(github_error)?;
        let (commit, tree_sha, etag, author) = match head {
            Head::NotModified => {
                return Ok(Look::Unchanged {
                    etag: status.etag.clone(),
                });
            }
            Head::Moved {
                commit,
                tree,
                etag,
                author,
            } => (commit, tree, etag, author),
        };
        // GitHub track: ShareCraft's own commit is never an outside change.
        let read_write = config.mode == SourceMode::ReadWrite;
        if read_write
            && status.last_commit.as_deref() != Some(commit.as_str())
            && state
                .db()
                .is_our_commit(config.library, &commit)
                .await
                .map_err(db_failed)?
        {
            return Ok(Look::Unchanged {
                etag: status.etag.clone(),
            });
        }
        Ok(Look::Listing(Box::new(Listing {
            entries: Vec::new(),
            protected: HashSet::new(),
            bookmark: commit.clone(),
            etag,
            credit: author.clone(),
            hidden: Hidden::default(),
            took: started.elapsed(),
            modified: HashMap::new(),
            gone: HashSet::new(),
            seen: GithubSeen {
                repo,
                token,
                commit,
                tree: tree_sha,
                whole: None,
                library: config.library,
                read_write,
                folder: config.folder.trim_matches('/').to_owned(),
                author,
            },
        })))
    }

    async fn list(
        &self,
        state: &AppState,
        listing: &mut Listing<Self::Seen>,
    ) -> Result<(), SyncError> {
        let entries = state
            .github()
            .tree(
                &listing.seen.repo,
                &listing.seen.tree,
                listing.seen.token.as_ref(),
            )
            .await
            .map_err(github_error)?;
        listing.seen.whole = Some(Whole::of(&entries).ok_or_else(too_big_to_add)?);
        listing.entries = entries;
        // GitHub track: paths sent to Git LFS are marked read-only (D177).
        crate::github_queue::mark_lfs(
            state,
            listing.seen.library,
            &listing.seen.repo,
            listing.seen.token.as_ref(),
            &listing.entries,
            &listing.seen.folder,
        )
        .await;
        // GitHub track: in a read-and-write library an item is named by its path on the branch
        // (the listing contract of a queued library), and an outside change to a file with a
        // change waiting is kept as a covered version.
        if listing.seen.read_write {
            let folder = listing.seen.folder.clone();
            for entry in &mut listing.entries {
                entry.remote_id = below(&entry.path, &folder).map(str::to_owned);
            }
            crate::github_queue::cover_outside_changes(
                state,
                listing.seen.library,
                &listing.seen.repo,
                listing.seen.token.as_ref(),
                &listing.seen.commit,
                listing.seen.author.as_deref(),
                &listing.entries,
            )
            .await
            .map_err(failed)?;
        }
        Ok(())
    }

    async fn caps(&self, state: &AppState) -> Result<SourceCaps, SyncError> {
        let db = state.db();
        let read = |value: Option<serde_json::Value>, default: i64| {
            value
                .and_then(|v| v.as_i64())
                .filter(|n| *n >= 1)
                .unwrap_or(default)
        };
        let files = read(
            db.setting(SOURCE_MAX_FILES).await.map_err(db_failed)?,
            DEFAULT_SOURCE_MAX_FILES,
        );
        let bytes = read(
            db.setting(SOURCE_MAX_BYTES).await.map_err(db_failed)?,
            DEFAULT_SOURCE_MAX_BYTES,
        );
        Ok(SourceCaps {
            max_files: usize::try_from(files).unwrap_or(usize::MAX),
            max_bytes: Some(u64::try_from(bytes).unwrap_or(u64::MAX)),
        })
    }

    async fn fetch(
        &self,
        state: &AppState,
        config: &SourceConfig,
        listing: &Listing<Self::Seen>,
        caps: SourceCaps,
        needed: &HashMap<String, u64>,
    ) -> Result<HashMap<String, Held>, SyncError> {
        let whole = listing.seen.whole.ok_or_else(too_big_to_add)?;
        let reading = Reading {
            repo: &listing.seen.repo,
            token: listing.seen.token.as_ref(),
            commit: &listing.seen.commit,
            folder: config.folder.trim_matches('/'),
            whole,
        };
        if needed.is_empty() {
            return Ok(HashMap::new());
        }
        if caps.tarball_worth_trying(needed.len(), whole) {
            match by_tarball(state, &reading, needed).await {
                Ok(fetched) => return Ok(fetched),
                Err(TarFailure::Failed(e)) => return Err(e),
                Err(TarFailure::TooLarge) => {
                    println!(
                        "sharecraft-server: a tarball was over its limits; reading files singly"
                    );
                }
            }
        }
        by_blobs(state, &reading, needed).await
    }
}

/// Leaves the queue of the SharePoint library `library` alone in `listing`: each recorded item
/// with a queue entry, and each recorded item at or below a folder whose create is queued, is
/// protected (it keeps its recorded entry, and nothing is planned for it); a listed item whose
/// delete is queued is dropped from the listing, so it is neither added again nor followed to a
/// new name. The queue is read after the recorded items, inside the sync's locked pass, as the
/// pending writes are.
async fn protect_queued<T>(
    db: &records::Db,
    library: NodeId,
    recorded: &[SourceItem],
    listing: &mut Listing<T>,
    paths: bool,
) -> Result<(), SyncError> {
    let queued = db.queued_nodes(library).await.map_err(db_failed)?;
    if queued.nodes.is_empty() && queued.deleted_remote_ids.is_empty() {
        return Ok(());
    }
    // A folder SharePoint no longer lists that holds a queued change (of a file it holds, or a
    // new file in it) stays too: an edit beats a delete, and the worker makes the folder again
    // for it. A folder still listed is not held back, so its renames there still come.
    let listed: HashSet<&str> = listing
        .entries
        .iter()
        .filter_map(|entry| entry.remote_id.as_deref())
        .collect();
    let mut queued_paths: Vec<String> = recorded
        .iter()
        .filter(|item| queued.nodes.contains(&item.node))
        .map(|item| item.repository_path.clone())
        .collect();
    queued_paths.extend(
        db.pending_writes_of(library)
            .await
            .map_err(db_failed)?
            .into_iter()
            .filter(|row| row.seq.is_some())
            .map(|row| row.path),
    );
    for item in recorded.iter().filter(|item| item.blob_sha.is_none()) {
        let gone = item
            .remote_id
            .as_deref()
            .is_some_and(|id| !listed.contains(id));
        let prefix = format!("{}/", item.repository_path.trim_end_matches('/'));
        if gone && queued_paths.iter().any(|path| path.starts_with(&prefix)) {
            listing.protected.insert(item.node);
        }
    }
    // The folders with a queued change (a create, or a rename or move SharePoint has not had
    // yet), as `repository_path` prefixes ending in `/`: everything below them is where
    // ShareCraft put it, not where the listing still has it.
    let queued_folders: Vec<String> = recorded
        .iter()
        .filter(|item| item.blob_sha.is_none() && queued.nodes.contains(&item.node))
        .map(|item| format!("{}/", item.repository_path.trim_end_matches('/')))
        .collect();
    let mut protected_ids: HashSet<&str> = HashSet::new();
    for item in recorded {
        let below = queued_folders
            .iter()
            .any(|folder| format!("{}/", item.repository_path).starts_with(folder.as_str()));
        if queued.nodes.contains(&item.node) || below {
            listing.protected.insert(item.node);
            if let Some(id) = &item.remote_id {
                protected_ids.insert(id.as_str());
            }
        }
    }
    // GitHub track: where an item is named by its path, what is below a folder whose delete is
    // queued is ShareCraft's too: it keeps its recorded entry and nothing new is added below it
    // (the sender judges what GitHub changed there, D180).
    let below_deleted: Vec<String> = if paths {
        queued
            .deleted_remote_ids
            .iter()
            .map(|id| format!("{}/", id.trim_end_matches('/')))
            .collect()
    } else {
        Vec::new()
    };
    let is_below_deleted = |id: &str| {
        below_deleted
            .iter()
            .any(|folder| id.starts_with(folder.as_str()))
    };
    for item in recorded {
        if let Some(id) = &item.remote_id
            && is_below_deleted(id)
        {
            listing.protected.insert(item.node);
        }
    }
    // A protected item keeps its recorded entry: the listing's own entry of it (by its
    // SharePoint id, at the place it had before a queued move) is dropped, as is an item whose
    // delete is queued.
    listing.entries.retain(|entry| {
        entry.remote_id.as_ref().is_none_or(|id| {
            !queued.deleted_remote_ids.contains(id)
                && !protected_ids.contains(id.as_str())
                && !is_below_deleted(id)
        })
    });
    Ok(())
}

/// The source-independent sync itself: reads, checks, then applies.
async fn run<S: StorageSource>(
    source: &S,
    state: &AppState,
    config: &SourceConfig,
    status: &SourceStatus,
    now: OffsetDateTime,
    generation: i64,
) -> Result<Outcome, Failure> {
    let db = state.db();
    let library = config.library;
    let dirty = status.etag.as_deref() == Some(DIRTY_ETAG);
    let mut listing = match source.look(state, config, status, dirty).await? {
        Look::Unchanged { etag } => {
            return Ok(Outcome::Unchanged {
                etag,
                listing_detail: None,
                took: std::time::Duration::ZERO,
                quiet: true,
            });
        }
        Look::Listing(listing) => *listing,
    };
    if !dirty
        && !listing.bookmark.is_empty()
        && status.last_commit.as_deref() == Some(listing.bookmark.as_str())
    {
        return Ok(Outcome::Unchanged {
            etag: listing.etag.or_else(|| status.etag.clone()),
            listing_detail: None,
            took: listing.took,
            quiet: false,
        });
    }
    let user = connector(state, config, &listing.bookmark, listing.credit.as_deref()).await?;
    source.list(state, &mut listing).await?;
    // The rows of items deleted into a bucket's holding folder stay with their bin entries
    // until they are restored or purged; the listing never sees the holding folder.
    let recorded: Vec<SourceItem> = db
        .source_items(library)
        .await
        .map_err(db_failed)?
        .into_iter()
        .filter(|item| !crate::s3_write::is_held_path(&item.repository_path))
        .collect();
    // Files with a change waiting to be written are left alone: a tracked one keeps its
    // recorded entry and nothing is planned for it; a new one's path is not taken from the
    // listing (its write may have landed before its finish was recorded).
    let pending = db.pending_writes_of(library).await.map_err(db_failed)?;
    if !pending.is_empty() {
        let tracked: HashSet<NodeId> = recorded.iter().map(|item| item.node).collect();
        let mut new_paths = HashSet::new();
        for row in pending {
            if tracked.contains(&row.node) {
                listing.protected.insert(row.node);
            } else {
                new_paths.insert(row.path);
            }
        }
        let folder = config.folder.trim_matches('/');
        listing.entries.retain(|entry| {
            below(&entry.path, folder).is_none_or(|path| !new_paths.contains(path))
        });
    }
    // A read-and-write queued library's queue (SharePoint, file share, GitHub) is left alone in
    // the same way: every item with an entry, and everything below a folder whose create is
    // queued, keeps its recorded entry; an item whose delete is queued is not taken from the
    // listing again.
    let queued_kind = crate::write_queue::QueueKind::of(config.kind);
    if queued_kind.is_some_and(|kind| kind == crate::write_queue::QueueKind::SharePoint)
        || (queued_kind.is_some() && config.mode == SourceMode::ReadWrite)
    {
        protect_queued(
            db,
            library,
            &recorded,
            &mut listing,
            config.kind == SourceKind::Github,
        )
        .await?;
    }
    let protected_paths: HashSet<String> = recorded
        .iter()
        .filter(|item| listing.protected.contains(&item.node))
        .map(|item| item.repository_path.clone())
        .collect();

    // The library's file policies and the largest file the server takes, judged before names
    // are given, so a hidden file never pushes a shown sibling to a suffix.
    let policies = tree::policies_at(db, library).await.map_err(|e| {
        eprintln!(
            "sharecraft-server: cannot read the policies of library {}: {e}",
            library.0
        );
        failed("The library's file policies could not be read, so nothing was changed.")
    })?;
    let mut largest = state.config().max_file_bytes;
    // A library connected read and write whose store holds its files (SharePoint, file share)
    // holds every file: the store's largest file limits one there, not half the cache.
    let holds_all = config.mode == SourceMode::ReadWrite
        && crate::write_queue::QueueKind::of(config.kind)
            .is_some_and(crate::write_queue::QueueKind::holds_files);
    if matches!(source.content(), ContentMode::External) && !holds_all {
        let settings = db.share_settings().await.map_err(db_failed)?;
        largest = largest.min(settings.cache_max_bytes / 2);
    }
    let mut refused = std::mem::take(&mut listing.hidden);
    let folder = config.folder.trim_matches('/');
    let tree: Vec<TreeEntry> = std::mem::take(&mut listing.entries)
        .into_iter()
        .filter(|entry| {
            if protected_paths.contains(entry.path.as_str()) {
                return false;
            }
            if entry.kind != EntryKind::File || below(&entry.path, folder).is_none() {
                return true;
            }
            let name = last_name(&entry.path);
            if let Some((settings, org)) = &policies {
                if check_name(name, settings, org).is_err() {
                    refused.policy += 1;
                    return false;
                }
                if check_size(entry.size, settings).is_err() {
                    refused.too_big += 1;
                    return false;
                }
            }
            if entry.size > largest {
                refused.too_big += 1;
                return false;
            }
            true
        })
        .collect();
    let bucket = matches!(config.kind, SourceKind::S3);
    let sharepoint = matches!(config.kind, SourceKind::SharePoint);
    let (mut shown, mut hidden) =
        shown_names_with_allocations(tree, folder, &recorded, bucket, sharepoint);
    shown.extend(
        recorded
            .iter()
            .filter(|item| listing.protected.contains(&item.node))
            .map(|item| Entry {
                path: item.path.clone(),
                repository_path: item.repository_path.clone(),
                sha: item.blob_sha.clone().unwrap_or_default(),
                size: u64::try_from(item.size).unwrap_or(0),
                dir: item.blob_sha.is_none(),
                remote_id: item.remote_id.clone(),
            }),
    );
    shown.sort_by(|left, right| left.path.cmp(&right.path));
    hidden.add(&refused);

    let files = shown.iter().filter(|e| !e.dir).count();
    let bytes =
        total_size(shown.iter().filter(|e| !e.dir).map(|e| e.size)).ok_or_else(too_big_to_add)?;
    let caps = source.caps(state).await?;
    if caps.exceeded_by(files, bytes) {
        if files > caps.max_files {
            return Err(failed(&format!(
                "The repository has {files} files to show, more than the {} this server \
                 mirrors for one library, so nothing was changed.",
                caps.max_files
            ))
            .into());
        }
        if let Some(max_bytes) = caps.max_bytes {
            return Err(failed(&format!(
                "The repository's files hold {bytes} bytes, more than the {max_bytes} this server \
                 mirrors for one library, so nothing was changed."
            ))
            .into());
        }
    }

    // A tracked node is usable only when it is live at the displayed parent and name recorded
    // for it. A live file elsewhere is kept as a repair candidate so the planner moves the same
    // node back; a missing/deleted node (and a misplaced folder) is planned as lost.
    let locations: HashMap<NodeId, _> = db
        .source_item_locations(library)
        .await
        .map_err(db_failed)?
        .into_iter()
        .map(|location| (location.node, location))
        .collect();
    let mut ordered = recorded;
    ordered.sort_by_key(|item| item.path.matches('/').count());
    let mut known = Vec::new();
    let mut lost = Vec::new();
    let mut repairs = HashSet::new();
    let mut valid_folders: HashMap<String, NodeId> = HashMap::new();
    for item in ordered {
        if listing.protected.contains(&item.node) {
            if item.blob_sha.is_none() {
                valid_folders.insert(item.path.clone(), item.node);
            }
            known.push(item);
            continue;
        }
        let expected_parent = if parent_path(&item.path).is_empty() {
            Some(library)
        } else {
            valid_folders.get(parent_path(&item.path)).copied()
        };
        let location = locations.get(&item.node);
        let live = location.is_some_and(|at| !at.deleted && at.name.is_some());
        let correct = live
            && expected_parent.is_some_and(|parent| {
                location.is_some_and(|at| {
                    at.parent == Some(parent) && at.name.as_deref() == Some(last_name(&item.path))
                })
            });
        if correct {
            if item.blob_sha.is_none() {
                valid_folders.insert(item.path.clone(), item.node);
            }
            known.push(item);
        } else if live && (item.blob_sha.is_some() || item.remote_id.is_some()) {
            // A folder the store names (SharePoint) is the same folder wherever it is: moved
            // back, never lost and made again, so its own permissions stay with it.
            repairs.insert(item.node);
            known.push(item);
        } else {
            lost.push(item.node);
        }
    }
    let plannable_shown: Vec<Entry> = shown
        .iter()
        .filter(|entry| !protected_paths.contains(&entry.repository_path))
        .cloned()
        .collect();
    let plannable_known: Vec<SourceItem> = known
        .iter()
        .filter(|item| !listing.protected.contains(&item.node))
        .cloned()
        .collect();
    let mut plan = plan_with_repairs(&plannable_shown, &plannable_known, &repairs);
    if matches!(source.content(), ContentMode::External) {
        // An empty file found moved by its tag alone is not trusted to be the same file; one
        // the store names by the same identity is.
        let doubtful =
            |(item, entry): &(SourceItem, Entry)| entry.size == 0 && !same_item(item, entry);
        let zero_moves: Vec<(SourceItem, Entry)> =
            plan.moves.iter().filter(|m| doubtful(m)).cloned().collect();
        plan.moves.retain(|m| !doubtful(m));
        for (item, entry) in zero_moves {
            plan.remove.push(item);
            plan.add.push(entry);
        }
        let missing: Vec<NodeId> = plan.remove.iter().map(|item| item.node).collect();
        db.clear_missing_except(library, &missing)
            .await
            .map_err(db_failed)?;
    }

    if matches!(source.content(), ContentMode::External)
        && lost.is_empty()
        && plan.add.is_empty()
        && plan.change.is_empty()
        && plan.remove.is_empty()
        && plan.moves.is_empty()
        && plan.follow.is_empty()
        && status.files == i64::try_from(files).unwrap_or(i64::MAX)
        && status.bytes == i64::try_from(bytes).unwrap_or(i64::MAX)
        && status.hidden == i64::try_from(hidden.total()).unwrap_or(i64::MAX)
    {
        return Ok(Outcome::Unchanged {
            etag: None,
            listing_detail: Some(hidden.detail()),
            took: listing.took,
            quiet: false,
        });
    }

    let mut needed: HashMap<String, u64> = HashMap::new();
    for entry in plan
        .add
        .iter()
        .chain(plan.change.iter().map(|(_, e)| e))
        .filter(|e| !e.dir)
    {
        needed.insert(entry.sha.clone(), entry.size);
    }
    let fetched = source.fetch(state, config, &listing, caps, &needed).await?;

    // Marked half applied before anything changes, so a sync cut short by the process ending
    // never answers unchanged later, even when the branch is back at the last commit. A sync
    // that finishes replaces the marker with the branch's entity tag.
    if matches!(source.content(), ContentMode::Mirrored) {
        db.mark_source_etag(library, DIRTY_ETAG)
            .await
            .map_err(db_failed)?;
    }
    let counts = apply(
        state,
        library,
        &user,
        &known,
        &lost,
        plan,
        &fetched,
        &listing.modified,
        &listing.gone,
        source.content(),
        config.kind,
        (&listing.bookmark, listing.credit.as_deref()),
        now,
        config.poll_seconds,
        generation,
    )
    .await
    .map_err(|error| Failure {
        error,
        applying: true,
    })?;
    drop(fetched);
    // GitHub track: a file the sync added to a read-and-write GitHub library has its content
    // held as the item's at once, as the switch holds every file's (D172).
    if config.kind == SourceKind::Github
        && config.mode == SourceMode::ReadWrite
        && let Err(e) = crate::github_switch::hold_contents(state, library).await
    {
        eprintln!("sharecraft-server: a GitHub file's content could not be held: {e:?}");
    }
    Ok(Outcome::Synced {
        report: SyncReport {
            commit: listing.bookmark,
            added: counts.added,
            changed: counts.changed,
            removed: counts.removed,
            moved: counts.moved,
            hidden,
            bytes,
        },
        etag: listing.etag,
        files,
        content: source.content(),
        took: listing.took,
    })
}

/// `Failed` with `message`.
fn failed(message: &str) -> SyncError {
    SyncError::Failed(message.to_owned())
}

/// The error for sizes that overflow when added up.
fn too_big_to_add() -> SyncError {
    failed("The repository lists sizes too large to add up, so nothing was changed.")
}

/// The sum of `sizes`; `None` if it overflows.
fn total_size(mut sizes: impl Iterator<Item = u64>) -> Option<u64> {
    sizes.try_fold(0u64, u64::checked_add)
}

/// `path` relative to `folder` (no outer slashes; empty for the whole repository), if it is
/// below it.
fn below<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    let relative = if folder.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(folder)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    relative.filter(|r| !r.is_empty())
}

/// A GitHub author name fit to be shown: control and invisible format characters dropped,
/// trimmed, at most [`MAX_AUTHOR_CHARS`]; `None` if nothing is left.
fn clean_author(author: &str) -> Option<String> {
    let kept: String = author
        .chars()
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .collect();
    let cut: String = kept.trim().chars().take(MAX_AUTHOR_CHARS).collect();
    let cut = cut.trim_end().to_owned();
    (!cut.is_empty()).then_some(cut)
}

/// The error for a database failure, which is logged.
fn db_failed(e: impl std::fmt::Display) -> SyncError {
    eprintln!("sharecraft-server: database failure while syncing: {e}");
    failed("The database could not be reached, so the sync stopped.")
}

/// The plain error for a GitHub failure. Never the response or the token.
fn github_error(e: GithubError) -> SyncError {
    match e {
        GithubError::NotFound => SyncError::NotConnected(
            "The repository or branch was not found on GitHub, or the token cannot see it."
                .to_owned(),
        ),
        GithubError::Unauthorized => SyncError::NotConnected(
            "GitHub refused the token: it is wrong, expired or revoked, or may not read this \
             repository."
                .to_owned(),
        ),
        GithubError::RateLimited { retry_at } => SyncError::RateLimited(retry_at),
        GithubError::Truncated => failed(
            "The repository has too many files for GitHub to list at once, so nothing was \
             changed.",
        ),
        GithubError::TooLarge => {
            failed("A file from GitHub was larger than its listing said, so nothing was changed.")
        }
        GithubError::Network(_) => failed("GitHub could not be reached, so nothing was changed."),
        GithubError::Other(_) => {
            failed("GitHub's answer could not be used, so nothing was changed.")
        }
        // Answers to writes only; a read never gets them.
        GithubError::SecondaryLimit { retry_at } => SyncError::RateLimited(retry_at),
        GithubError::Forbidden
        | GithubError::NotFastForward
        | GithubError::Archived
        | GithubError::Protected
        | GithubError::Rejected(_) => {
            failed("GitHub's answer could not be used, so nothing was changed.")
        }
    }
}

/// The connection's token, opened, if it has one.
pub(crate) async fn token_of(
    state: &AppState,
    config: &SourceConfig,
) -> Result<Option<Secret>, SyncError> {
    let Some(id) = config.token else {
        return Ok(None);
    };
    let gone = || {
        SyncError::NotConnected(
            "The stored token could not be opened; set the token again.".to_owned(),
        )
    };
    let plain = match state
        .secret_store()
        .get(state.db(), id, &token_context(config.library))
        .await
    {
        Ok(Some(plain)) => plain,
        Ok(None) => return Err(gone()),
        // Worth trying again later: the sync is not marked disconnected.
        Err(SecretError::Unavailable(sentence)) => return Err(failed(&sentence)),
        // The provider lost the value: the library says so, and the token is entered again.
        Err(lost @ SecretError::Lost) => return Err(SyncError::NotConnected(lost.to_string())),
        Err(_) => return Err(gone()),
    };
    String::from_utf8(plain)
        .map(|text| Some(Secret::new(text)))
        .map_err(|_| gone())
}

/// The person who connected the library, as the sync is credited: their account, named
/// `<name> via GitHub <commit>`, with ` by <author>` when the commit names one, so each
/// revision says where it came from.
async fn connector(
    state: &AppState,
    config: &SourceConfig,
    commit: &str,
    author: Option<&str>,
) -> Result<User, SyncError> {
    let user = state
        .db()
        .user(config.connected_by)
        .await
        .map_err(db_failed)?
        .filter(|user| !user.disabled)
        .ok_or_else(|| {
            SyncError::NotConnected(
                "The person who connected this library no longer has an account; connect it \
                 again."
                    .to_owned(),
            )
        })?;
    let by: String = author
        .and_then(clean_author)
        .map(|a| format!(" by {a}"))
        .unwrap_or_default();
    Ok(User {
        name: format!("{} via GitHub {}{by}", user.name, short(commit)),
        ..user
    })
}

/// The caps on what one library mirrors: files and bytes.
pub(crate) async fn caps(state: &AppState) -> Result<(usize, u64), SyncError> {
    let caps = GithubSource.caps(state).await?;
    Ok((caps.max_files, caps.max_bytes.unwrap_or(u64::MAX)))
}

/// The whole tree's size: its entries, and its files' bytes and the largest.
#[derive(Clone, Copy, Debug)]
struct Whole {
    entries: usize,
    bytes: u64,
    largest: u64,
}

impl SourceCaps {
    fn tarball_worth_trying(self, needed: usize, whole: Whole) -> bool {
        needed > TARBALL_FROM
            && self
                .max_bytes
                .is_some_and(|max_bytes| whole.bytes <= max_bytes)
    }
}

impl Whole {
    /// `None` when the sizes overflow when added up.
    fn of(tree: &[TreeEntry]) -> Option<Whole> {
        Some(Whole {
            entries: tree.len(),
            bytes: total_size(tree.iter().map(|e| e.size))?,
            largest: tree.iter().map(|e| e.size).max().unwrap_or(0),
        })
    }
}

/// What reading the files needs.
struct Reading<'a> {
    repo: &'a RepoRef,
    token: Option<&'a Secret>,
    commit: &'a str,
    /// The mirrored folder, without outer slashes.
    folder: &'a str,
    whole: Whole,
}

/// Why reading the tarball did not work.
enum TarFailure {
    /// It is larger than the limits allow: the files are read one by one instead.
    TooLarge,
    Failed(SyncError),
}

/// The message for bytes that do not match their id.
const MISMATCH: &str =
    "A file read from GitHub did not match the repository's record of it, so nothing was changed.";

/// Reads `needed` one blob request each, [`BLOBS_AT_ONCE`] at a time.
async fn by_blobs(
    state: &AppState,
    reading: &Reading<'_>,
    needed: &HashMap<String, u64>,
) -> Result<HashMap<String, Held>, SyncError> {
    // Each request owns what it uses, so the whole sync stays `Send` for any caller.
    let reads = needed.iter().map(|(sha, size)| {
        let github = state.github().clone();
        let blobs = Arc::clone(state.blobs());
        let repo = reading.repo.clone();
        let token = reading.token.cloned();
        let (sha, size) = (sha.clone(), *size);
        async move {
            let bytes = github
                .blob(&repo, &sha, token.as_ref(), size)
                .await
                .map_err(github_error)?;
            if git_blob_id(&bytes) != sha {
                return Err(failed(MISMATCH));
            }
            let held = blobs.write_bytes(bytes).await.map_err(store_failed)?;
            Ok((sha, held))
        }
    });
    let reads: Vec<_> = reads.collect();
    futures_util::stream::iter(reads)
        .buffer_unordered(BLOBS_AT_ONCE)
        .try_collect()
        .await
}

/// The error for content that could not be stored, which is logged.
fn store_failed(e: String) -> SyncError {
    eprintln!("sharecraft-server: cannot store a file read from GitHub: {e}");
    failed("A file read from GitHub could not be stored, so nothing was changed.")
}

/// Reads `needed` from the commit's tarball, downloaded to a temporary file in the uploads
/// folder and read in one pass: each file below the folder whose size is needed is read, and
/// kept when its blob id is.
async fn by_tarball(
    state: &AppState,
    reading: &Reading<'_>,
    needed: &HashMap<String, u64>,
) -> Result<HashMap<String, Held>, TarFailure> {
    let unreadable = || {
        TarFailure::Failed(failed(
            "The download from GitHub could not be read, so nothing was changed.",
        ))
    };
    let dir = uploads_path(&state.config().data_dir);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        eprintln!("sharecraft-server: cannot make the uploads folder: {e}");
        unreadable()
    })?;
    let dest = dir.join(format!("github-{}.tar.gz", Uuid::new_v4().simple()));
    let whole = reading.whole;
    let entries = u64::try_from(whole.entries).unwrap_or(u64::MAX);
    // The download is compressed: never more than its contents and headers.
    let limit = whole
        .bytes
        .saturating_add(entries.saturating_mul(4096))
        .saturating_add(TAR_SLACK);
    match state
        .github()
        .tarball(reading.repo, reading.commit, reading.token, &dest, limit)
        .await
    {
        Ok(()) => {}
        Err(GithubError::TooLarge) => return Err(TarFailure::TooLarge),
        Err(e) => return Err(TarFailure::Failed(github_error(e))),
    }
    // The listing bounds what the tarball holds, with room for what it adds besides the listed
    // files: GitHub's pax header, long-name records and the like, a few KiB each.
    let limits = TarLimits {
        max_entry_bytes: whole.largest.max(TAR_SLACK),
        max_total_bytes: whole
            .bytes
            .saturating_add(entries.saturating_mul(4096))
            .saturating_add(TAR_SLACK),
        // The listing's entries, the top folder and the header GitHub adds.
        max_entries: whole.entries.saturating_add(16),
    };
    let handle = tokio::runtime::Handle::current();
    let blobs = Arc::clone(state.blobs());
    let wanted = needed.clone();
    let prefix = if reading.folder.is_empty() {
        String::new()
    } else {
        format!("{}/", reading.folder)
    };
    let path = dest.clone();
    let read = tokio::task::spawn_blocking(move || {
        let sizes: HashSet<u64> = wanted.values().copied().collect();
        let mut got: HashMap<String, Held> = HashMap::new();
        let result = for_each_in_tarball(&path, &limits, &mut |name, reader, size| {
            if !name.starts_with(&prefix) || !sizes.contains(&size) {
                return Ok(());
            }
            let mut bytes = Vec::new();
            reader.take(size).read_to_end(&mut bytes)?;
            let id = git_blob_id(&bytes);
            if wanted.contains_key(&id) && !got.contains_key(&id) {
                let held = handle
                    .block_on(blobs.write_bytes(bytes))
                    .map_err(std::io::Error::other)?;
                got.insert(id, held);
            }
            Ok(())
        });
        let _ = std::fs::remove_file(&path);
        result.map(|()| got)
    })
    .await;
    let got = match read {
        Ok(Ok(got)) => got,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::FileTooLarge => {
            return Err(TarFailure::TooLarge);
        }
        Ok(Err(e)) => {
            eprintln!(
                "sharecraft-server: cannot read a tarball from GitHub: {}",
                e.kind()
            );
            return Err(unreadable());
        }
        Err(e) => {
            eprintln!("sharecraft-server: reading a tarball did not finish: {e}");
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(unreadable());
        }
    };
    if got.len() < needed.len() {
        return Err(TarFailure::Failed(failed(
            "The download from GitHub did not hold every file it should, so nothing was changed.",
        )));
    }
    Ok(got)
}

/// What applying a plan did.
#[derive(Default)]
struct Counts {
    added: usize,
    changed: usize,
    removed: usize,
    moved: usize,
}

/// The `/`-separated parent path of `path`; empty at the top.
fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Whether the gone folder `node` may be taken over by the new folder `entry` of its name:
/// never when the store names them as two items (another folder, another node).
fn same_folder(gone: &HashMap<NodeId, SourceItem>, node: NodeId, entry: &Entry) -> bool {
    gone.get(&node)
        .is_some_and(|item| item.remote_id.is_none() || item.remote_id == entry.remote_id)
}

/// Whether the live node of a name `entry` takes is the gone folder `node` the store names as
/// another item (a file, or a folder of another identity): it gives the name up (see
/// [`Applying::park`]) rather than stopping the sync.
fn displaced(gone: &HashMap<NodeId, SourceItem>, node: NodeId, entry: &Entry) -> bool {
    gone.get(&node).is_some_and(|item| {
        item.remote_id.is_some() && (!entry.dir || item.remote_id != entry.remote_id)
    })
}

/// Whether `entry` is `item` by the store's own identity (never for GitHub, shares or S3).
fn same_item(item: &SourceItem, entry: &Entry) -> bool {
    item.remote_id.is_some() && item.remote_id == entry.remote_id
}

/// The removed items of `plan` that the store names and whose place another item takes: at
/// the path they are recorded at, or the one they have once the folders they are in moved
/// (compared as names are, ignoring case). Empty for GitHub, shares and S3.
fn taken_places(plan: &Plan) -> HashSet<NodeId> {
    if plan.remove.iter().all(|item| item.remote_id.is_none()) {
        return HashSet::new();
    }
    let taken: HashSet<String> = plan
        .add
        .iter()
        .chain(plan.moves.iter().map(|(_, entry)| entry))
        .chain(plan.follow.iter().map(|(_, entry)| entry))
        .flat_map(|entry| {
            [
                entry.path.to_lowercase(),
                entry.repository_path.to_lowercase(),
            ]
        })
        .collect();
    let moved: HashMap<&str, &str> = plan
        .moves
        .iter()
        .filter(|(item, entry)| entry.dir && same_item(item, entry))
        .map(|(item, entry)| (item.path.as_str(), entry.path.as_str()))
        .collect();
    plan.remove
        .iter()
        .filter(|item| item.remote_id.is_some())
        .filter(|item| {
            taken.contains(&item.path.to_lowercase())
                || taken.contains(&item.repository_path.to_lowercase())
                || taken.contains(&carried(&item.path, &moved).to_lowercase())
        })
        .map(|item| item.node)
        .collect()
}

/// Where `path` is once the folders in `moved` (from, to) have moved: below the deepest of
/// them that holds it.
fn carried(path: &str, moved: &HashMap<&str, &str>) -> String {
    let mut parent = parent_path(path);
    while !parent.is_empty() {
        if let Some(to) = moved.get(parent) {
            let rest = path.get(parent.len()..).unwrap_or_default();
            return format!("{to}{rest}");
        }
        parent = parent_path(parent);
    }
    path.to_owned()
}

/// `entry` as `item` is recorded before it moves: at its new place, with its old content tag
/// (a change is recorded when its content is).
fn at_new_place(item: &SourceItem, entry: &Entry) -> Entry {
    if entry.dir {
        return entry.clone();
    }
    Entry {
        sha: item.blob_sha.clone().unwrap_or_default(),
        size: u64::try_from(item.size).unwrap_or(0),
        ..entry.clone()
    }
}

/// The plan's changes being made in one library.
struct Applying<'a> {
    state: &'a AppState,
    library: NodeId,
    user: &'a User,
    mode: ContentMode,
    kind: SourceKind,
    /// The node of each folder path, as known or made.
    folders: HashMap<String, NodeId>,
    /// Every node recorded as an item when the sync started.
    tracked: HashSet<NodeId>,
    fetched: &'a HashMap<String, Held>,
    /// The modified time of each file whose tag carries none, by its identity in the store.
    modified: &'a HashMap<String, i64>,
    /// The commit (GitHub) the listing is of, and its author.
    commit: &'a str,
    author: Option<&'a str>,
}

/// Applies `plan` in `library` for `user`, with the bytes `fetched` (blob id to stored
/// content). First the rows of the `lost` items (nodes gone outside the sync) are dropped;
/// then files removed (freeing their names), folders made, shallowest first, files moved (out
/// of the folders that go; under a temporary name where the final one is still taken), the
/// folders gone binned, deepest first, the moved files given their final names, and last the
/// files changed and added. Each item is recorded as it is done.
///
/// Items the store names by identity (SharePoint) that move, folders included, and what they
/// carry along are first recorded where they end, and moved before anything is added (shallowest
/// folders first, then files), so the names they leave are free for the additions. One going
/// into a folder not made yet takes a temporary name where it is and moves once the folder is
/// made. A plan without such items (GitHub, shares, S3) is applied as before.
#[allow(clippy::too_many_arguments)]
async fn apply(
    state: &AppState,
    library: NodeId,
    user: &User,
    known: &[SourceItem],
    lost: &[NodeId],
    mut plan: Plan,
    fetched: &HashMap<String, Held>,
    modified: &HashMap<String, i64>,
    gone: &HashSet<String>,
    mode: ContentMode,
    kind: SourceKind,
    (commit, author): (&str, Option<&str>),
    now: OffsetDateTime,
    poll_seconds: u32,
    generation: i64,
) -> Result<Counts, SyncError> {
    if !lost.is_empty() {
        state
            .db()
            .remove_source_items(library, lost)
            .await
            .map_err(db_failed)?;
    }
    // An identity that an addition takes from an item that goes (it changed from file to
    // folder or back) is taken from the item's record first: an identity is held once.
    let added_ids: HashSet<&str> = plan
        .add
        .iter()
        .filter_map(|entry| entry.remote_id.as_deref())
        .collect();
    for item in plan.remove.iter().filter(|item| {
        item.remote_id
            .as_deref()
            .is_some_and(|id| added_ids.contains(id))
    }) {
        let freed = SourceItem {
            remote_id: None,
            ..item.clone()
        };
        state
            .db()
            .replace_source_item(library, &freed)
            .await
            .map_err(db_failed)?;
    }
    // An item the store names that is gone while another takes its place (its name, or the
    // name it has once its folder moved) is removed now, not after the grace polls: its
    // identity proves it gone, and a name or record still held would stop the other.
    // So is one the listing leaves out for a cause known now (permissions, a malware flag).
    let mut at_once = taken_places(&plan);
    at_once.extend(
        plan.remove
            .iter()
            .filter(|item| {
                item.remote_id
                    .as_deref()
                    .is_some_and(|id| gone.contains(id))
            })
            .map(|item| item.node),
    );
    if matches!(mode, ContentMode::External) && !plan.remove.is_empty() {
        let nodes: Vec<NodeId> = plan
            .remove
            .iter()
            .map(|item| item.node)
            .filter(|node| !at_once.contains(node))
            .collect();
        let seconds = i64::from(poll_seconds.saturating_mul(MISSING_GRACE_POLLS));
        let expired = state
            .db()
            .note_missing(library, &nodes, now, time::Duration::seconds(seconds))
            .await
            .map_err(db_failed)?;
        let expired: HashSet<NodeId> = expired.into_iter().collect();
        plan.remove
            .retain(|item| expired.contains(&item.node) || at_once.contains(&item.node));
    }
    let mut work = Applying {
        state,
        library,
        user,
        mode,
        kind,
        folders: known
            .iter()
            .filter(|item| item.blob_sha.is_none())
            .map(|item| (item.path.clone(), item.node))
            .collect(),
        tracked: known.iter().map(|item| item.node).collect(),
        fetched,
        modified,
        commit,
        author,
    };
    let mut counts = Counts::default();
    let mut applied_operations = 0_usize;
    let (gone_folders, gone_files): (Vec<SourceItem>, Vec<SourceItem>) = plan
        .remove
        .into_iter()
        .partition(|item| item.blob_sha.is_none());
    // Folders whose node a new folder (the same name in another case) takes over.
    let mut gone_folders: HashMap<NodeId, SourceItem> = gone_folders
        .into_iter()
        .map(|item| (item.node, item))
        .collect();

    for item in gone_files {
        work.to_bin(&item).await?;
        counts.removed += 1;
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    let (by_identity, moves): (Vec<_>, Vec<_>) = std::mem::take(&mut plan.moves)
        .into_iter()
        .partition(|(item, entry)| same_item(item, entry));
    let mut waiting = Vec::new();
    let mut later: Vec<&(SourceItem, Entry)> = Vec::new();
    if !by_identity.is_empty() || !plan.follow.is_empty() {
        let relocated = |(item, entry): &&(SourceItem, Entry)| {
            same_item(item, entry)
                && (item.path != entry.path || item.repository_path != entry.repository_path)
        };
        for (item, entry) in by_identity
            .iter()
            .chain(plan.follow.iter())
            .chain(plan.change.iter().filter(relocated))
        {
            work.record(item.node, &at_new_place(item, entry)).await?;
        }
        let folders: Vec<&(SourceItem, Entry)> = by_identity
            .iter()
            .chain(plan.follow.iter())
            .filter(|(_, entry)| entry.dir)
            .collect();
        for pair in &folders {
            work.folders.remove(&pair.0.path);
        }
        for pair in &folders {
            work.folders.insert(pair.1.path.clone(), pair.0.node);
        }
        let new_folders: HashSet<&str> = plan
            .add
            .iter()
            .filter(|entry| entry.dir)
            .map(|entry| entry.path.as_str())
            .collect();
        let mut ordered: Vec<&(SourceItem, Entry)> = by_identity.iter().collect();
        ordered.sort_by_key(|pair| (!pair.1.dir, pair.1.path.matches('/').count()));
        // Whether a folder not made yet holds where `path` goes. Everything going below one
        // waits for it, so nothing moves into a folder that is still inside what moves.
        let below_new = |path: &str| {
            let mut parent = parent_path(path);
            while !parent.is_empty() {
                if new_folders.contains(parent) {
                    return true;
                }
                parent = parent_path(parent);
            }
            false
        };
        for pair in ordered {
            let (item, entry) = pair;
            if below_new(&entry.path) {
                work.vacate(item).await?;
                later.push(pair);
                continue;
            }
            if let Some(last) = work.move_file(item, entry).await? {
                waiting.push(last);
            }
            counts.moved += 1;
            applied_operations = applied_operations.saturating_add(1);
            check_generation(state, library, generation, applied_operations).await?;
        }
    }
    // A folder the store names that is gone while something new takes its name gives the name
    // up now (a temporary one) and goes to the bin with the other gone folders after the moves,
    // so what moves out of it is never binned with it, and its node is never another folder's.
    // Where it is now counts: inside a folder moved by identity, it went along.
    let add_names: HashSet<String> = plan
        .add
        .iter()
        .map(|entry| entry.path.to_lowercase())
        .collect();
    let moved_folders: HashMap<&str, &str> = by_identity
        .iter()
        .filter(|(_, entry)| entry.dir)
        .map(|(item, entry)| (item.path.as_str(), entry.path.as_str()))
        .collect();
    for item in gone_folders
        .values()
        .filter(|item| item.remote_id.is_some())
    {
        let now_at = carried(&item.path, &moved_folders);
        if !add_names.contains(&now_at.to_lowercase()) {
            continue;
        }
        work.park(item, &now_at).await?;
        work.folders.remove(&item.path);
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    if matches!(mode, ContentMode::External) {
        // A file replacing a folder needs that folder's name freed before the combined batch is
        // created. Other gone folders stay until after moves, preserving the existing ordering.
        let file_add_paths: HashSet<&str> = plan
            .add
            .iter()
            .filter(|entry| !entry.dir)
            .map(|entry| entry.path.as_str())
            .collect();
        let replaced_folders: Vec<NodeId> = gone_folders
            .iter()
            .filter(|(_, item)| {
                item.remote_id.is_none() && file_add_paths.contains(item.path.as_str())
            })
            .map(|(node, _)| *node)
            .collect();
        for node in replaced_folders {
            let Some(item) = gone_folders.remove(&node) else {
                continue;
            };
            work.to_bin(&item).await?;
            work.folders.remove(&item.path);
            applied_operations = applied_operations.saturating_add(1);
            check_generation(state, library, generation, applied_operations).await?;
        }
        let adds: Vec<&Entry> = plan
            .add
            .iter()
            .filter(|entry| entry.dir)
            .chain(plan.add.iter().filter(|entry| !entry.dir))
            .collect();
        let added = work
            .add_external_batches(
                &adds,
                &mut gone_folders,
                state.config().normalized_source_create_batch_size(),
                generation,
            )
            .await?;
        counts.added = counts.added.saturating_add(added);
        applied_operations = applied_operations.saturating_add(adds.len());
    } else {
        for entry in plan.add.iter().filter(|e| e.dir) {
            work.add_folder(entry, &mut gone_folders).await?;
            applied_operations = applied_operations.saturating_add(1);
            check_generation(state, library, generation, applied_operations).await?;
        }
    }
    for (item, entry) in later.into_iter().chain(moves.iter()) {
        if let Some(last) = work.move_file(item, entry).await? {
            waiting.push(last);
        }
        counts.moved += 1;
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    let mut gone_folders: Vec<SourceItem> = gone_folders.into_values().collect();
    gone_folders.sort_by(|a, b| b.path.cmp(&a.path));
    for item in gone_folders {
        work.to_bin(&item).await?;
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    for (node, entry) in waiting {
        work.final_name(node, entry).await?;
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    for (item, entry) in &plan.change {
        work.new_version(item.node, entry).await?;
        counts.changed += 1;
        applied_operations = applied_operations.saturating_add(1);
        check_generation(state, library, generation, applied_operations).await?;
    }
    if !matches!(mode, ContentMode::External) {
        for entry in plan.add.iter().filter(|e| !e.dir) {
            work.add_file(entry).await?;
            counts.added += 1;
            applied_operations = applied_operations.saturating_add(1);
            check_generation(state, library, generation, applied_operations).await?;
        }
    }
    Ok(counts)
}

async fn check_generation(
    state: &AppState,
    library: NodeId,
    generation: i64,
    applied_operations: usize,
) -> Result<(), SyncError> {
    if !applied_operations.is_multiple_of(100) {
        return Ok(());
    }
    let current = state
        .db()
        .source_generation(library)
        .await
        .map_err(db_failed)?;
    if current == Some(generation) {
        Ok(())
    } else {
        Err(failed(
            "The source changed while its files were being listed, so the sync stopped.",
        ))
    }
}

/// `name` with a suffix no other name has, before the extension its editor needs: the
/// temporary name of a file moved to where its final name is still taken.
fn temporary_name(name: &str) -> String {
    let editor = Editor::for_file_name(name);
    let lower = name.to_lowercase();
    let split = match editor.native_extension() {
        Some(ext) if lower.ends_with(ext) => name.len().saturating_sub(ext.len()),
        _ => name.rfind('.').filter(|dot| *dot > 0).unwrap_or(name.len()),
    };
    let (stem, extension) = name.split_at_checked(split).unwrap_or((name, ""));
    let tag = Uuid::new_v4().simple().to_string();
    let suffix = format!(" ~sync {}", tag.get(..8).unwrap_or(&tag));
    tree::fit(stem, extension, &suffix)
}

/// The modified time of the external file `entry`: from its tag, or for a SharePoint file
/// whose tag names its content, from `modified` by its identity.
fn external_mtime(
    entry: &Entry,
    kind: SourceKind,
    modified: &HashMap<String, i64>,
) -> Result<i64, SyncError> {
    if kind == SourceKind::SharePoint {
        let known = entry
            .remote_id
            .as_deref()
            .and_then(|id| modified.get(id))
            .copied();
        return match (graph_tag_parts(&entry.sha, entry.size), known) {
            (Some(_), Some(ns)) | (Some(GraphTag::Modified(ns)), None) => Ok(ns),
            _ => Err(failed("A SharePoint file had an invalid change tag.")),
        };
    }
    external_tag_parts(&entry.sha, entry.size)
        .map(|parts| parts.mtime_ns)
        .ok_or_else(|| {
            if kind == SourceKind::S3 {
                failed("An object in the bucket had an invalid change tag.")
            } else {
                failed("A file on the share had an invalid change tag.")
            }
        })
}

impl Applying<'_> {
    /// Creates new share nodes in count-bounded commits. Existing untracked nodes keep the
    /// adopt-by-path replacement used before batching.
    async fn add_external_batches(
        &mut self,
        entries: &[&Entry],
        gone: &mut HashMap<NodeId, SourceItem>,
        batch_size: usize,
        generation: i64,
    ) -> Result<usize, SyncError> {
        let mut batch = Vec::with_capacity(batch_size);
        let mut added_files = 0_usize;
        let mut adopted_since_check = 0_usize;
        let mut children: HashMap<NodeId, HashMap<String, Option<Node>>> = HashMap::new();
        let mut git_ids = tree::external_tree_ids(self.state).await.map_err(|e| {
            eprintln!("sharecraft-server: sync could not read the content tree: {e:?}");
            failed("The content tree could not be read, so the sync stopped.")
        })?;
        for entry in entries {
            let parent = self.folder(parent_path(&entry.path))?;
            let name = last_name(&entry.path);
            if let HashEntry::Vacant(slot) = children.entry(parent) {
                let known = self
                    .state
                    .db()
                    .live_children(parent)
                    .await
                    .map_err(db_failed)?
                    .into_iter()
                    .map(|node| (node.name.to_lowercase(), Some(node)))
                    .collect();
                slot.insert(known);
            }
            let existing = children
                .get(&parent)
                .and_then(|known| known.get(&name.to_lowercase()))
                .cloned()
                .flatten();
            if entry.dir {
                match existing {
                    Some(node)
                        if node.kind == NodeKind::Folder && !self.tracked.contains(&node.id) =>
                    {
                        self.record(node.id, entry).await?;
                        self.folders.insert(entry.path.clone(), node.id);
                        adopted_since_check = adopted_since_check.saturating_add(1);
                        if adopted_since_check == batch_size {
                            self.ensure_external_generation(generation).await?;
                            adopted_since_check = 0;
                        }
                        continue;
                    }
                    Some(node)
                        if node.kind == NodeKind::Folder
                            && same_folder(gone, node.id, entry)
                            && gone.remove(&node.id).is_some() =>
                    {
                        if node.name != name {
                            self.change(
                                TreeOp::Rename {
                                    id: node.id,
                                    name: name.to_owned(),
                                },
                                &entry.path,
                            )
                            .await?;
                        }
                        self.record(node.id, entry).await?;
                        self.folders.insert(entry.path.clone(), node.id);
                        adopted_since_check = adopted_since_check.saturating_add(1);
                        if adopted_since_check == batch_size {
                            self.ensure_external_generation(generation).await?;
                            adopted_since_check = 0;
                        }
                        continue;
                    }
                    Some(node) if displaced(gone, node.id, entry) => {
                        if let Some(item) = gone.get(&node.id) {
                            self.park(item, &entry.path).await?;
                        }
                    }
                    Some(_) => return Err(taken(&entry.path)),
                    None => {}
                }
            } else {
                match existing {
                    Some(node)
                        if node.kind == NodeKind::Document && !self.tracked.contains(&node.id) =>
                    {
                        self.record(node.id, entry).await?;
                        added_files = added_files.saturating_add(1);
                        adopted_since_check = adopted_since_check.saturating_add(1);
                        if adopted_since_check == batch_size {
                            self.ensure_external_generation(generation).await?;
                            adopted_since_check = 0;
                        }
                        continue;
                    }
                    Some(node) if displaced(gone, node.id, entry) => {
                        if let Some(item) = gone.get(&node.id) {
                            self.park(item, &entry.path).await?;
                        }
                    }
                    Some(_) => return Err(taken(&entry.path)),
                    None => {}
                }
            }
            let id = NodeId(Uuid::new_v4());
            if let Some(known) = children.get_mut(&parent) {
                known.insert(name.to_lowercase(), None);
            }
            if entry.dir {
                self.folders.insert(entry.path.clone(), id);
            } else {
                added_files = added_files.saturating_add(1);
            }
            let mtime_ns = if entry.dir {
                0
            } else {
                external_mtime(entry, self.kind, self.modified)?
            };
            batch.push(tree::ExternalNodeCreate {
                id,
                parent,
                name: name.to_owned(),
                path: entry.path.clone(),
                repository_path: entry.repository_path.clone(),
                size: entry.size,
                mtime_ns,
                tag: (!entry.dir).then(|| entry.sha.clone()),
                editor: (!entry.dir).then(|| Editor::for_file_name(name)),
                remote_id: entry.remote_id.clone(),
            });
            if batch.len() == batch_size {
                self.commit_external_batch(&batch, generation, &git_ids)
                    .await?;
                git_ids.extend(batch.iter().map(|create| create.id.0));
                batch.clear();
            }
        }
        if !batch.is_empty() {
            self.commit_external_batch(&batch, generation, &git_ids)
                .await?;
        }
        if adopted_since_check > 0 {
            self.ensure_external_generation(generation).await?;
        }
        Ok(added_files)
    }

    async fn commit_external_batch(
        &self,
        batch: &[tree::ExternalNodeCreate],
        generation: i64,
        git_ids: &HashSet<Uuid>,
    ) -> Result<(), SyncError> {
        tree::create_external_nodes(self.state, self.user, self.library, batch, git_ids)
            .await
            .map_err(|e| {
                if self.kind == SourceKind::S3 {
                    eprintln!("sharecraft-server: sync could not add a batch of S3 items: {e:?}");
                    failed("A batch of S3 items could not be added, so the sync stopped.")
                } else if self.kind == SourceKind::SharePoint {
                    eprintln!(
                        "sharecraft-server: sync could not add a batch of SharePoint items: {e:?}"
                    );
                    failed("A batch of SharePoint items could not be added, so the sync stopped.")
                } else {
                    eprintln!("sharecraft-server: sync could not add a file-share batch: {e:?}");
                    failed("A batch of file-share items could not be added, so the sync stopped.")
                }
            })?;
        self.ensure_external_generation(generation).await
    }

    async fn ensure_external_generation(&self, generation: i64) -> Result<(), SyncError> {
        let current = self
            .state
            .db()
            .source_generation(self.library)
            .await
            .map_err(db_failed)?;
        if current == Some(generation) {
            Ok(())
        } else {
            Err(failed(
                "The source changed while its files were being listed, so the sync stopped.",
            ))
        }
    }

    /// The node of the folder at `path` (the library at the top).
    fn folder(&self, path: &str) -> Result<NodeId, SyncError> {
        if path.is_empty() {
            return Ok(self.library);
        }
        self.folders.get(path).copied().ok_or_else(|| {
            failed(&format!(
                "The folder {path} was not made, so the sync stopped."
            ))
        })
    }

    /// Records `node` as holding `entry`, replacing any item it held before.
    async fn record(&self, node: NodeId, entry: &Entry) -> Result<(), SyncError> {
        let db = self.state.db();
        if matches!(self.mode, ContentMode::External) && !entry.dir {
            let mtime_ns = external_mtime(entry, self.kind, self.modified)?;
            return db
                .record_external_item(
                    self.library,
                    &ExternalEntry {
                        node,
                        path: entry.path.clone(),
                        repository_path: entry.repository_path.clone(),
                        size: entry.size,
                        mtime_ns,
                        tag: Some(entry.sha.clone()),
                        remote_id: entry.remote_id.clone(),
                    },
                )
                .await
                .map_err(db_failed);
        }
        let item = SourceItem {
            node,
            path: entry.path.clone(),
            repository_path: entry.repository_path.clone(),
            blob_sha: (!entry.dir).then(|| entry.sha.clone()),
            size: i64::try_from(entry.size).unwrap_or(i64::MAX),
            remote_id: entry.remote_id.clone(),
        };
        db.replace_source_item(self.library, &item)
            .await
            .map_err(db_failed)
    }

    /// A fresh hold on the content of blob `sha`, read earlier.
    async fn held(&self, sha: &str, path: &str) -> Result<Held, SyncError> {
        let missing = || {
            failed(&format!(
                "The content of {path} was not read, so the sync stopped."
            ))
        };
        let blob = self.fetched.get(sha).ok_or_else(missing)?.blob();
        self.state
            .blobs()
            .hold_stored(blob)
            .await
            .ok_or_else(missing)
    }

    /// Moves the node of `item` to the recycle bin and forgets the item. A node gone already
    /// is only forgotten.
    async fn to_bin(&self, item: &SourceItem) -> Result<(), SyncError> {
        let live = self
            .state
            .db()
            .node(item.node)
            .await
            .map_err(db_failed)?
            .is_some_and(|n| !n.deleted);
        if live {
            delete_one(self.state, self.user, item.node)
                .await
                .map_err(|e| {
                    eprintln!(
                        "sharecraft-server: sync could not delete {}: {e:?}",
                        item.path
                    );
                    failed(&format!(
                        "{} could not be moved to the recycle bin, so the sync stopped.",
                        item.path
                    ))
                })?;
        }
        self.state
            .db()
            .remove_source_items(self.library, &[item.node])
            .await
            .map_err(db_failed)
    }

    /// Makes the folder `entry`, or adopts one of its name there (ignoring case): one the sync
    /// made but did not record, or a recorded one about to go that is not another item the store
    /// names (see [`same_folder`]).
    async fn add_folder(
        &mut self,
        entry: &Entry,
        gone: &mut HashMap<NodeId, SourceItem>,
    ) -> Result<(), SyncError> {
        let parent = self.folder(parent_path(&entry.path))?;
        let name = last_name(&entry.path);
        let db = self.state.db();
        let mut existing = db.live_child_named(parent, name).await.map_err(db_failed)?;
        if let Some(item) = existing
            .as_ref()
            .filter(|node| displaced(gone, node.id, entry))
            .and_then(|node| gone.get(&node.id))
        {
            self.park(item, &entry.path).await?;
            existing = None;
        }
        let node = match existing {
            Some(node) if node.kind == NodeKind::Folder && !self.tracked.contains(&node.id) => {
                node.id
            }
            Some(node)
                if node.kind == NodeKind::Folder
                    && same_folder(gone, node.id, entry)
                    && gone.remove(&node.id).is_some() =>
            {
                if node.name != name {
                    self.change(
                        TreeOp::Rename {
                            id: node.id,
                            name: name.to_owned(),
                        },
                        &entry.path,
                    )
                    .await?;
                }
                node.id
            }
            Some(_) => return Err(taken(&entry.path)),
            None => {
                let id = NodeId(Uuid::new_v4());
                self.change(
                    TreeOp::Create {
                        parent: Some(parent),
                        kind: NodeKind::Folder,
                        name: name.to_owned(),
                        id,
                    },
                    &entry.path,
                )
                .await?;
                id
            }
        };
        self.record(node, entry).await?;
        self.folders.insert(entry.path.clone(), node);
        Ok(())
    }

    /// Applies one tree change for the sync's person.
    async fn change(&self, op: TreeOp, path: &str) -> Result<(), SyncError> {
        tree::apply(self.state, self.user, op)
            .await
            .map(drop)
            .map_err(|e| {
                eprintln!("sharecraft-server: sync could not change {path}: {e}");
                failed(&format!(
                    "{path} could not be written, so the sync stopped."
                ))
            })
    }

    /// Renames the file `node` to `name`, telling its open session.
    async fn rename(&self, node: NodeId, name: &str, path: &str) -> Result<(), SyncError> {
        self.change(
            TreeOp::Rename {
                id: node,
                name: name.to_owned(),
            },
            path,
        )
        .await?;
        after_rename(self.state, DocId(node.0)).await;
        Ok(())
    }

    /// Gives the node of `item` a temporary name where it is, so the name it leaves is free
    /// for an addition (before it moves into a folder not made yet, or goes to the bin), and
    /// answers that name.
    async fn vacate(&self, item: &SourceItem) -> Result<String, SyncError> {
        let node = self
            .state
            .db()
            .node(item.node)
            .await
            .map_err(db_failed)?
            .ok_or_else(|| failed(&format!("{} is gone, so the sync stopped.", item.path)))?;
        let name = temporary_name(&node.name);
        self.rename(node.id, &name, &item.path).await?;
        Ok(name)
    }

    /// Frees the name of the gone folder `item`, which is now at `now_at`, for something new:
    /// a temporary name, and its record under that name so the record does not hold the path
    /// either; nor its identity, which an addition may hold now. It goes to the bin with the
    /// other gone folders after the moves.
    async fn park(&self, item: &SourceItem, now_at: &str) -> Result<(), SyncError> {
        let name = self.vacate(item).await?;
        let parked = join(parent_path(now_at), &name);
        let parked = SourceItem {
            path: parked.clone(),
            repository_path: parked,
            remote_id: None,
            ..item.clone()
        };
        self.state
            .db()
            .replace_source_item(self.library, &parked)
            .await
            .map_err(db_failed)
    }

    /// Moves the node of `item` to where `entry` is, as a move by hand is made: through
    /// [`move_one`], which rechecks the open sessions below it, so anyone who cannot see the
    /// new place loses the file. A file that is also renamed first takes a temporary name, so
    /// its old name cannot collide where it goes. When its final name is still taken there (by
    /// a folder about to go), the node and entry are answered, for [`Applying::final_name`]
    /// once the folders are gone; otherwise it is renamed and recorded now.
    async fn move_file(
        &self,
        item: &SourceItem,
        entry: &Entry,
    ) -> Result<Option<(NodeId, Entry)>, SyncError> {
        let parent = self.folder(parent_path(&entry.path))?;
        let name = last_name(&entry.path);
        let db = self.state.db();
        let node = db
            .node(item.node)
            .await
            .map_err(db_failed)?
            .ok_or_else(|| failed(&format!("{} is gone, so the sync stopped.", item.path)))?;
        let free = db
            .name_free(parent, name, Some(node.id))
            .await
            .map_err(db_failed)?;
        let moving = node.parent != Some(parent);
        // Where the final name is free and only the folder changes, the node moves as it is.
        if !free || (moving && node.name != name) {
            self.rename(node.id, &temporary_name(name), &entry.path)
                .await?;
        }
        if moving {
            move_one(self.state, self.user, node.id, parent)
                .await
                .map_err(|e| {
                    eprintln!(
                        "sharecraft-server: sync could not move {}: {e:?}",
                        entry.path
                    );
                    failed(&format!(
                        "{} could not be moved, so the sync stopped.",
                        entry.path
                    ))
                })?;
        }
        if !free {
            return Ok(Some((node.id, entry.clone())));
        }
        self.final_name(node.id, entry.clone()).await?;
        Ok(None)
    }

    /// Gives the moved file `node` the name of `entry`, if it has not, and records it.
    async fn final_name(&self, node: NodeId, entry: Entry) -> Result<(), SyncError> {
        let name = last_name(&entry.path);
        let current = self
            .state
            .db()
            .node(node)
            .await
            .map_err(db_failed)?
            .ok_or_else(|| failed(&format!("{} is gone, so the sync stopped.", entry.path)))?;
        if current.name != name {
            self.rename(node, name, &entry.path).await?;
        }
        self.record(node, &entry).await
    }

    /// Whether this is a GitHub library connected read and write (GitHub track).
    async fn github_read_write(&self) -> Result<bool, SyncError> {
        Ok(self
            .state
            .db()
            .source_of(self.library)
            .await
            .map_err(db_failed)?
            .is_some_and(|(config, _)| config.mode == SourceMode::ReadWrite))
    }

    /// Stores the content of `entry` as a new version of the file `node`, through its file
    /// session as an uploaded version is, and records it.
    async fn new_version(&self, node: NodeId, entry: &Entry) -> Result<(), SyncError> {
        if matches!(self.mode, ContentMode::External) {
            return self.record(node, entry).await;
        }
        // GitHub track: a read-and-write GitHub library holds each file's content as the item's
        // (see `github_switch::hold_contents`); an outside change becomes the held content at
        // once, never a change of ShareCraft's to send back.
        if self.kind == SourceKind::Github && self.github_read_write().await? {
            crate::github_queue::before_new_version_gate(self.library).await;
            let held = self.held(&entry.sha, &entry.path).await?;
            // Under the lock a live room's checkpoint is committed and staged under, so none
            // lands between the look at the queue and the outside version taken in.
            let _aligned = self.state.live_aligns().lock().await;
            let waiting = self
                .state
                .db()
                .pending_write(node)
                .await
                .map_err(db_failed)?;
            if waiting.is_some() {
                // A change was queued since the listing (a room's checkpoint, D184): the outside
                // version is kept as covered, as for any file with a change waiting, and
                // ShareCraft's change goes on top of it when it is sent.
                let outside = crate::github_queue::Outside {
                    library: self.library,
                    node,
                    path: entry.remote_id.as_deref().unwrap_or(&entry.path),
                    sha: &entry.sha,
                    commit: self.commit,
                    author: self.author,
                };
                let versions = self.state.db().versions_of(node).await.map_err(db_failed)?;
                let known = crate::github_queue::covered_since_sent(&versions)
                    .any(|v| v.label.as_deref() == Some(entry.sha.as_str()));
                if !known {
                    crate::github_queue::keep_outside(
                        self.state,
                        &outside,
                        held.blob(),
                        entry.size,
                    )
                    .await
                    .map_err(db_failed)?;
                }
                return Ok(());
            }
            // Recorded first: recording a new blob lets go of the item's held content.
            self.record(node, entry).await?;
            self.state
                .db()
                .hold_github_content(
                    node,
                    &records::new_external_revision(),
                    &held.blob(),
                    OffsetDateTime::now_utc(),
                )
                .await
                .map_err(db_failed)?;
            drop(held);
            // An open live room on the file takes the outside version into its history: its
            // next checkpoint meets it and puts the room's state back on top, keeping it as
            // covered (D178, D180).
            let doc = DocId(node.0);
            if crate::sharepoint_live::live_room_open(self.state, doc) {
                crate::sharepoint_live::adopt_outside_change_locked(self.state, doc).await;
            }
            return Ok(());
        }
        let db = self.state.db();
        let doc = DocId(node.0);
        let document = db
            .document(doc)
            .await
            .map_err(db_failed)?
            .ok_or_else(|| failed(&format!("{} is gone, so the sync stopped.", entry.path)))?;
        let mut base = document
            .revision
            .as_deref()
            .and_then(|text| text.parse::<RevisionId>().ok());
        let mut reply = SaveReply::Failed;
        for _ in 0..VERSION_ATTEMPTS {
            let held = self.held(&entry.sha, &entry.path).await?;
            reply = store_version(
                self.state,
                self.user,
                doc,
                &document.name,
                base.clone(),
                held,
            )
            .await;
            match &reply {
                SaveReply::Conflict { current } => base = current.clone(),
                _ => break,
            }
        }
        match reply {
            SaveReply::Saved(_) | SaveReply::Unchanged(_) => self.record(node, entry).await,
            SaveReply::BeingEdited => Err(failed(&format!(
                "{} is open for editing, so its new version waits for the next sync.",
                entry.path
            ))),
            _ => Err(failed(&format!(
                "The new version of {} could not be stored, so the sync stopped.",
                entry.path
            ))),
        }
    }

    /// Makes the file `entry` with its content as its first version, or, for a file of its
    /// name there that the sync made but did not record, stores it as a new version.
    async fn add_file(&self, entry: &Entry) -> Result<(), SyncError> {
        let parent = self.folder(parent_path(&entry.path))?;
        let name = last_name(&entry.path);
        let existing = self
            .state
            .db()
            .live_child_named(parent, name)
            .await
            .map_err(db_failed)?;
        match existing {
            Some(node) if node.kind == NodeKind::Document && !self.tracked.contains(&node.id) => {
                if matches!(self.mode, ContentMode::External) {
                    return self.record(node.id, entry).await;
                }
                return self.new_version(node.id, entry).await;
            }
            Some(_) => return Err(taken(&entry.path)),
            None => {}
        }
        if matches!(self.mode, ContentMode::External) {
            let id = DocId(Uuid::new_v4());
            tree::create_document(
                self.state,
                self.user,
                parent,
                id,
                name,
                Editor::for_file_name(name),
                Some(entry.size),
            )
            .await
            .map_err(|e| {
                eprintln!(
                    "sharecraft-server: sync could not add {}: {e:?}",
                    entry.path
                );
                failed(&format!(
                    "{} could not be added, so the sync stopped.",
                    entry.path
                ))
            })?;
            return self.record(NodeId(id.0), entry).await;
        }
        let held = self.held(&entry.sha, &entry.path).await?;
        let created = create_uploaded(
            self.state,
            self.user,
            parent,
            name,
            Editor::for_file_name(name),
            held,
            false,
        )
        .await;
        match created {
            Ok(Created::Done { doc, .. }) => self.record(NodeId(doc.0), entry).await,
            Ok(Created::Failed(_)) => Err(failed(&format!(
                "{} could not be stored, so the sync stopped.",
                entry.path
            ))),
            Err(e) => {
                eprintln!(
                    "sharecraft-server: sync could not add {}: {e:?}",
                    entry.path
                );
                Err(failed(&format!(
                    "{} could not be added, so the sync stopped.",
                    entry.path
                )))
            }
        }
    }
}

/// The error for a path whose name something else in the library holds.
fn taken(path: &str) -> SyncError {
    failed(&format!(
        "{path} cannot be shown: something else in the library has its name."
    ))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use collab_core::ids::NodeId;
    use uuid::Uuid;

    use super::*;
    use crate::github::EntryKind;

    fn file(path: &str, sha: &str) -> Entry {
        Entry {
            path: path.to_owned(),
            repository_path: path.to_owned(),
            sha: sha.to_owned(),
            size: 1,
            dir: false,
            remote_id: None,
        }
    }

    #[test]
    fn a_wait_is_said_in_minutes_never_as_a_raw_time() {
        let now = OffsetDateTime::UNIX_EPOCH;
        let after = |seconds: i64| wait_words(now + time::Duration::seconds(seconds), now);
        assert_eq!(after(-5), "in about a minute");
        assert_eq!(after(30), "in about a minute");
        assert_eq!(after(300), "in about 5 minutes");
        assert_eq!(after(301), "in about 6 minutes");
        assert_eq!(after(3 * 3600), "in about 3 hours");
        assert!(!after(300).contains("+00"));
    }

    fn known(path: &str, sha: &str) -> SourceItem {
        SourceItem {
            node: NodeId(Uuid::new_v4()),
            path: path.to_owned(),
            repository_path: path.to_owned(),
            blob_sha: Some(sha.to_owned()),
            size: 1,
            remote_id: None,
        }
    }

    fn tree(path: &str, kind: EntryKind, sha: &str) -> TreeEntry {
        TreeEntry {
            path: path.to_owned(),
            kind,
            sha: sha.to_owned(),
            size: 3,
            remote_id: None,
        }
    }

    fn paths(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.path.as_str()).collect()
    }

    fn file_paths(entries: &[Entry]) -> Vec<&str> {
        entries
            .iter()
            .filter(|e| !e.dir)
            .map(|e| e.path.as_str())
            .collect()
    }

    #[test]
    fn sizes_that_overflow_are_refused_not_wrapped() {
        assert_eq!(total_size([1, 2, 3].into_iter()), Some(6));
        assert_eq!(total_size([u64::MAX, 1].into_iter()), None);
        let huge = |path: &str| TreeEntry {
            path: path.to_owned(),
            kind: EntryKind::File,
            sha: "s".to_owned(),
            size: u64::MAX / 2 + 1,
            remote_id: None,
        };
        assert!(Whole::of(&[huge("a"), huge("b")]).is_none());
        assert!(Whole::of(&[huge("a")]).is_some());
    }

    #[test]
    fn one_cap_snapshot_drives_enforcement_and_tarball_selection() {
        let whole = Whole {
            entries: 25,
            bytes: 80,
            largest: 4,
        };
        let snapshot = SourceCaps {
            max_files: 30,
            max_bytes: Some(100),
        };
        assert!(!snapshot.exceeded_by(25, 80));
        assert!(snapshot.tarball_worth_trying(25, whole));

        let changed_later = SourceCaps {
            max_files: 30,
            max_bytes: Some(50),
        };
        assert!(changed_later.exceeded_by(25, 80));
        assert!(!changed_later.tarball_worth_trying(25, whole));
    }

    #[test]
    fn author_names_lose_control_and_format_characters() {
        assert_eq!(
            clean_author("Octo\u{202E}Cat\u{200B}\n").as_deref(),
            Some("OctoCat")
        );
        assert_eq!(clean_author(" \u{2066}\t "), None);
        let long = "n".repeat(300);
        assert_eq!(clean_author(&long).map(|a| a.chars().count()), Some(100));
    }

    #[test]
    fn temporary_names_keep_the_editor_extension() {
        for name in ["report.docx", "model.solidcraft.json", "notes.md", "README"] {
            let temporary = temporary_name(name);
            assert_ne!(temporary, name);
            assert_eq!(
                Editor::for_file_name(&temporary),
                Editor::for_file_name(name),
                "{temporary}"
            );
            assert!(nameable(&temporary, true), "{temporary}");
        }
        assert!(temporary_name("model.solidcraft.json").ends_with(".solidcraft.json"));
    }

    #[test]
    fn unchanged_changed_added_removed() {
        let same = known("same.md", "a1");
        let edited = known("edited.md", "b1");
        let gone = known("gone.md", "c1");
        let wanted = [
            file("same.md", "a1"),
            file("edited.md", "b2"),
            file("new.md", "d1"),
        ];
        let plan = plan(&wanted, &[same, edited.clone(), gone.clone()]);
        assert_eq!(plan.unchanged, 1);
        assert_eq!(plan.change, vec![(edited, file("edited.md", "b2"))]);
        assert_eq!(plan.add, vec![file("new.md", "d1")]);
        assert_eq!(plan.remove, vec![gone]);
        assert!(plan.moves.is_empty());
    }

    #[test]
    fn a_rename_with_the_same_blob_is_a_move() {
        let old = known("docs/old.md", "a1");
        let wanted = [file("guide/new.md", "a1")];
        let plan = plan(&wanted, std::slice::from_ref(&old));
        assert_eq!(plan.moves, vec![(old, file("guide/new.md", "a1"))]);
        assert!(plan.add.is_empty());
        assert!(plan.remove.is_empty());
    }

    #[test]
    fn two_files_with_one_blob_are_not_mistaken_for_a_move() {
        // One vanished, two new with its blob: which one moved cannot be told.
        let old = known("old.md", "a1");
        let wanted = [file("one.md", "a1"), file("two.md", "a1")];
        let plan = plan(&wanted, std::slice::from_ref(&old));
        assert!(plan.moves.is_empty());
        assert_eq!(paths(&plan.add), ["one.md", "two.md"]);
        assert_eq!(plan.remove, vec![old]);

        // Two vanished with one blob, one new: the same.
        let (a, b) = (known("a.md", "x1"), known("b.md", "x1"));
        let plan = super::plan(&[file("c.md", "x1")], &[a.clone(), b.clone()]);
        assert!(plan.moves.is_empty());
        assert_eq!(paths(&plan.add), ["c.md"]);
        assert_eq!(plan.remove, vec![a, b]);
    }

    #[test]
    fn a_move_to_another_kind_of_file_is_a_remove_and_an_add() {
        // The same bytes under an extension another editor opens: not a rename.
        let old = known("report.md", "a1");
        let plan = plan(&[file("report.docx", "a1")], std::slice::from_ref(&old));
        assert!(plan.moves.is_empty());
        assert_eq!(plan.remove, vec![old]);
        assert_eq!(paths(&plan.add), ["report.docx"]);
    }

    #[test]
    fn folders_are_matched_by_path() {
        let folder = SourceItem {
            node: NodeId(Uuid::new_v4()),
            path: "docs".to_owned(),
            repository_path: "docs".to_owned(),
            blob_sha: None,
            size: 0,
            remote_id: None,
        };
        let wanted = [Entry {
            path: "docs".to_owned(),
            repository_path: "docs".to_owned(),
            sha: String::new(),
            size: 0,
            dir: true,
            remote_id: None,
        }];
        let plan = plan(&wanted, std::slice::from_ref(&folder));
        assert!(plan.add.is_empty() && plan.remove.is_empty() && plan.change.is_empty());
        let gone = super::plan(&[], std::slice::from_ref(&folder));
        assert_eq!(gone.remove, vec![folder]);
    }

    fn file_id(path: &str, sha: &str, id: &str) -> Entry {
        Entry {
            remote_id: Some(id.to_owned()),
            ..file(path, sha)
        }
    }

    fn dir_id(path: &str, id: &str) -> Entry {
        Entry {
            path: path.to_owned(),
            repository_path: path.to_owned(),
            sha: String::new(),
            size: 0,
            dir: true,
            remote_id: Some(id.to_owned()),
        }
    }

    fn known_id(path: &str, sha: &str, id: &str) -> SourceItem {
        SourceItem {
            remote_id: Some(id.to_owned()),
            ..known(path, sha)
        }
    }

    fn known_dir(path: &str, id: &str) -> SourceItem {
        SourceItem {
            node: NodeId(Uuid::new_v4()),
            path: path.to_owned(),
            repository_path: path.to_owned(),
            blob_sha: None,
            size: 0,
            remote_id: Some(id.to_owned()),
        }
    }

    #[test]
    fn same_remote_id_renamed_is_a_move() {
        // Two files with one tag, both renamed: by tag alone neither could be told apart.
        let (x, y) = (known_id("x.md", "s1", "01X"), known_id("y.md", "s1", "01Y"));
        let wanted = [file_id("x2.md", "s1", "01X"), file_id("y2.md", "s1", "01Y")];
        let plan = plan(&wanted, &[x.clone(), y.clone()]);
        assert_eq!(
            plan.moves,
            vec![
                (x, file_id("x2.md", "s1", "01X")),
                (y, file_id("y2.md", "s1", "01Y"))
            ]
        );
        assert!(plan.add.is_empty() && plan.remove.is_empty() && plan.change.is_empty());
        assert_eq!(plan.unchanged, 0);
    }

    #[test]
    fn same_remote_id_moved_and_changed() {
        let old = known_id("docs/a.md", "s1", "01A");
        let entry = file_id("guide/a.md", "s2", "01A");
        let plan = plan(std::slice::from_ref(&entry), std::slice::from_ref(&old));
        assert_eq!(plan.moves, vec![(old.clone(), entry.clone())]);
        assert_eq!(plan.change, vec![(old, entry)]);
        assert!(plan.add.is_empty() && plan.remove.is_empty());
    }

    #[test]
    fn folder_rename_keeps_folder_and_children() {
        let docs = known_dir("docs", "01D");
        let a = known_id("docs/a.md", "s1", "01A");
        let sub = known_dir("docs/sub", "01S");
        let b = known_id("docs/sub/b.md", "s2", "01B");
        let wanted = [
            dir_id("guide", "01D"),
            file_id("guide/a.md", "s1", "01A"),
            dir_id("guide/sub", "01S"),
            file_id("guide/sub/b.md", "s2", "01B"),
        ];
        let plan = plan(&wanted, &[docs.clone(), a.clone(), sub.clone(), b.clone()]);
        assert_eq!(plan.moves, vec![(docs, dir_id("guide", "01D"))]);
        assert_eq!(plan.unchanged, 2);
        let mut follow: Vec<(NodeId, &str)> = plan
            .follow
            .iter()
            .map(|(item, entry)| (item.node, entry.path.as_str()))
            .collect();
        follow.sort_by_key(|(_, path)| *path);
        assert_eq!(
            follow,
            [
                (a.node, "guide/a.md"),
                (sub.node, "guide/sub"),
                (b.node, "guide/sub/b.md")
            ]
        );
        assert!(plan.add.is_empty() && plan.remove.is_empty() && plan.change.is_empty());
    }

    #[test]
    fn folder_moved_into_sibling() {
        let a = known_dir("a", "01A");
        let b = known_dir("b", "01B");
        let x = known_id("b/x.md", "s1", "01X");
        let wanted = [
            dir_id("a", "01A"),
            dir_id("a/b", "01B"),
            file_id("a/b/x.md", "s1", "01X"),
        ];
        let plan = plan(&wanted, &[a, b.clone(), x.clone()]);
        assert_eq!(plan.moves, vec![(b, dir_id("a/b", "01B"))]);
        assert_eq!(plan.follow, vec![(x, file_id("a/b/x.md", "s1", "01X"))]);
        assert_eq!(plan.unchanged, 1);
        assert!(plan.add.is_empty() && plan.remove.is_empty() && plan.change.is_empty());
    }

    #[test]
    fn swap_two_names_by_id() {
        let one = known_id("a.md", "s1", "01");
        let two = known_id("b.md", "s2", "02");
        let wanted = [file_id("a.md", "s2", "02"), file_id("b.md", "s1", "01")];
        let plan = plan(&wanted, &[one.clone(), two.clone()]);
        let mut moves = plan.moves.clone();
        moves.sort_by(|l, r| l.1.path.cmp(&r.1.path));
        assert_eq!(
            moves,
            vec![
                (two, file_id("a.md", "s2", "02")),
                (one, file_id("b.md", "s1", "01"))
            ]
        );
        assert!(plan.change.is_empty() && plan.add.is_empty() && plan.remove.is_empty());
        assert_eq!(plan.unchanged, 0);
    }

    #[test]
    fn remote_id_kind_change_is_remove_and_add() {
        // A file became a folder under the same identity.
        let x = known_id("x", "s1", "01K");
        let wanted = [dir_id("x", "01K"), file_id("x/y.md", "s2", "01Y")];
        let plan = plan(&wanted, std::slice::from_ref(&x));
        assert_eq!(plan.remove, vec![x]);
        assert_eq!(paths(&plan.add), ["x", "x/y.md"]);
        assert!(plan.moves.is_empty() && plan.change.is_empty() && plan.follow.is_empty());

        // And a folder became a file somewhere else.
        let folder = known_dir("f", "01F");
        let plan = super::plan(
            &[file_id("g.md", "s1", "01F")],
            std::slice::from_ref(&folder),
        );
        assert_eq!(plan.remove, vec![folder]);
        assert_eq!(plan.add, vec![file_id("g.md", "s1", "01F")]);
        assert!(plan.moves.is_empty());
    }

    #[test]
    fn an_identity_is_matched_before_a_path() {
        // 01 moved to c.md; a new item 02 now has its old path and tag.
        let one = known_id("a.md", "s1", "01");
        let wanted = [file_id("a.md", "s1", "02"), file_id("c.md", "s1", "01")];
        let plan = plan(&wanted, std::slice::from_ref(&one));
        assert_eq!(plan.moves, vec![(one, file_id("c.md", "s1", "01"))]);
        assert_eq!(plan.add, vec![file_id("a.md", "s1", "02")]);
        assert_eq!(plan.unchanged, 0);
        assert!(plan.remove.is_empty() && plan.change.is_empty());
    }

    #[test]
    fn a_new_identity_at_the_same_path_is_a_new_item() {
        // Deleted and made again under the same name: another item, so another node.
        let old = known_id("a.md", "s1", "01");
        let entry = file_id("a.md", "s1", "02");
        let plan = plan(std::slice::from_ref(&entry), std::slice::from_ref(&old));
        assert_eq!(plan.remove, vec![old]);
        assert_eq!(plan.add, vec![entry]);
        assert_eq!(plan.unchanged, 0);
        assert!(plan.moves.is_empty() && plan.follow.is_empty() && plan.change.is_empty());
    }

    #[test]
    fn an_item_recorded_without_identity_is_the_listed_one_at_its_path() {
        let old = known("a.md", "s1");
        let folder = SourceItem {
            blob_sha: None,
            ..known("docs", "")
        };
        let wanted = [dir_id("docs", "01D"), file_id("a.md", "s1", "01")];
        let plan = plan(&wanted, &[old.clone(), folder.clone()]);
        assert_eq!(plan.unchanged, 1);
        let mut follow = plan.follow.clone();
        follow.sort_by(|l, r| l.1.path.cmp(&r.1.path));
        assert_eq!(
            follow,
            vec![
                (old, file_id("a.md", "s1", "01")),
                (folder, dir_id("docs", "01D"))
            ]
        );
        assert!(plan.add.is_empty() && plan.remove.is_empty() && plan.moves.is_empty());
    }

    #[test]
    fn an_identity_that_vanished_is_not_found_moved_by_its_tag() {
        let old = known_id("a.md", "s1", "01");
        let entry = file_id("c.md", "s1", "02");
        let plan = plan(std::slice::from_ref(&entry), std::slice::from_ref(&old));
        assert_eq!(plan.remove, vec![old]);
        assert_eq!(plan.add, vec![entry]);
        assert!(plan.moves.is_empty());
    }

    #[test]
    fn what_moved_with_its_folder_is_not_matched_by_path() {
        // Folder a was renamed b and its x.md deleted; a new folder a holds a new a/x.md with
        // the same content.
        let a = known_dir("a", "01A");
        let x = known_id("a/x.md", "s1", "01X");
        let wanted = [
            dir_id("a", "01N"),
            file_id("a/x.md", "s1", "02X"),
            dir_id("b", "01A"),
        ];
        let plan = plan(&wanted, &[a.clone(), x.clone()]);
        assert_eq!(plan.moves, vec![(a, dir_id("b", "01A"))]);
        assert_eq!(plan.remove, vec![x]);
        assert_eq!(
            plan.add,
            vec![dir_id("a", "01N"), file_id("a/x.md", "s1", "02X")]
        );
        assert!(plan.follow.is_empty() && plan.change.is_empty());
        assert_eq!(plan.unchanged, 0);
    }

    #[test]
    fn duplicate_remote_ids_identify_nothing_and_are_not_recorded() {
        let a = known_id("a.md", "s1", "01");
        let wanted = [file_id("a.md", "s1", "01"), file_id("b.md", "s2", "01")];
        let plan = plan(&wanted, std::slice::from_ref(&a));
        // Neither entry can be told to be the item, and neither carries the identity.
        assert_eq!(plan.remove, vec![a]);
        assert_eq!(plan.add, vec![file("a.md", "s1"), file("b.md", "s2")]);
        assert_eq!(plan.unchanged, 0);
        assert!(plan.moves.is_empty() && plan.follow.is_empty());
    }

    #[test]
    fn identities_reach_entries_from_the_listing() {
        let with_id = |path: &str, kind: EntryKind, id: &str| TreeEntry {
            remote_id: Some(id.to_owned()),
            ..tree(path, kind, if kind == EntryKind::Dir { "" } else { "s" })
        };
        let (shown, _) = shown_names(
            vec![
                with_id("docs", EntryKind::Dir, "01D"),
                with_id("docs/a.md", EntryKind::File, "01A"),
                tree("plain.md", EntryKind::File, "s"),
            ],
            "",
        );
        let ids: Vec<(&str, Option<&str>)> = shown
            .iter()
            .map(|e| (e.path.as_str(), e.remote_id.as_deref()))
            .collect();
        assert_eq!(
            ids,
            [
                ("docs", Some("01D")),
                ("docs/a.md", Some("01A")),
                ("plain.md", None)
            ]
        );
    }

    #[test]
    fn case_collisions_number_every_file_and_leave_other_siblings_unchanged() {
        let (shown, hidden) = shown_names(
            vec![
                tree("a.md", EntryKind::File, "s2"),
                tree("A.md", EntryKind::File, "s1"),
                tree("Docs/x.md", EntryKind::File, "s3"),
                tree("docs/y.md", EntryKind::File, "s4"),
            ],
            "",
        );
        assert_eq!(
            paths(&shown),
            [
                "A (1).md",
                "Docs",
                "Docs/x.md",
                "a (2).md",
                "docs (2)",
                "docs (2)/y.md",
            ]
        );
        let lower = shown.iter().find(|e| e.path == "a (2).md").unwrap();
        assert_eq!(lower.sha, "s2");
        assert_eq!(hidden.renamed, 3);
        assert_eq!(hidden.unnameable, 0);
    }

    #[test]
    fn three_way_case_collision_is_numbered_by_original_path_byte_order() {
        let (shown, hidden) = shown_names(
            vec![
                tree("readme.md", EntryKind::File, "s3"),
                tree("README.md", EntryKind::File, "s1"),
                tree("Readme.md", EntryKind::File, "s2"),
                tree("notes.md", EntryKind::File, "s4"),
            ],
            "",
        );
        assert_eq!(
            paths(&shown),
            [
                "README (1).md",
                "Readme (2).md",
                "notes.md",
                "readme (3).md",
            ]
        );
        assert_eq!(hidden.renamed, 3);
    }

    #[test]
    fn case_collision_in_a_subfolder_numbers_only_that_folders_group() {
        let (shown, hidden) = shown_names(
            vec![
                tree("docs/Readme.md", EntryKind::File, "s1"),
                tree("docs/readme.md", EntryKind::File, "s2"),
                tree("Readme.md", EntryKind::File, "s3"),
            ],
            "",
        );
        assert_eq!(
            paths(&shown),
            [
                "Readme.md",
                "docs",
                "docs/Readme (1).md",
                "docs/readme (2).md"
            ]
        );
        assert_eq!(hidden.renamed, 2);
    }

    #[test]
    fn in_a_bucket_a_file_beside_a_folder_of_its_exact_name_is_numbered_and_the_folder_keeps_it() {
        let (shown, hidden) = shown_names_with_allocations(
            vec![
                tree("a", EntryKind::File, "s1"),
                tree("a/b.md", EntryKind::File, "s2"),
            ],
            "",
            &[],
            true,
            false,
        );
        assert_eq!(paths(&shown), ["a", "a (1)", "a/b.md"]);
        let folder = shown.iter().find(|e| e.path == "a").unwrap();
        assert!(folder.dir);
        assert_eq!(folder.repository_path, "a/");
        let file = shown.iter().find(|e| e.path == "a (1)").unwrap();
        assert!(!file.dir);
        assert_eq!(file.repository_path, "a");
        assert_eq!(hidden.renamed, 1);
    }

    #[test]
    fn a_file_beside_a_folder_differing_in_case_keeps_the_old_naming() {
        for bucket in [false, true] {
            let (shown, hidden) = shown_names_with_allocations(
                vec![
                    tree("README", EntryKind::File, "s1"),
                    tree("readme/guide.md", EntryKind::File, "s2"),
                ],
                "",
                &[],
                bucket,
                false,
            );
            assert_eq!(
                paths(&shown),
                ["README", "readme (2)", "readme (2)/guide.md"],
                "bucket {bucket}"
            );
            assert_eq!(hidden.renamed, 1);
            let folder = shown.iter().find(|e| e.dir).unwrap();
            let expected = if bucket { "readme/" } else { "readme" };
            assert_eq!(folder.repository_path, expected);
        }
    }

    #[test]
    fn a_bucket_shows_a_folder_listed_alone_and_other_sources_do_not() {
        let entries = || {
            vec![
                tree("empty", EntryKind::Dir, ""),
                tree("empty/inner", EntryKind::Dir, ""),
                tree("bad./x", EntryKind::Dir, ""),
                tree("kept.md", EntryKind::File, "s1"),
            ]
        };
        let (shown, _) = shown_names_with_allocations(entries(), "", &[], true, false);
        assert_eq!(paths(&shown), ["empty", "empty/inner", "kept.md"]);
        assert!(shown.iter().filter(|e| e.path != "kept.md").all(|e| e.dir));
        let (shown, _) = shown_names(entries(), "");
        assert_eq!(paths(&shown), ["kept.md"]);
    }

    #[test]
    fn a_sharepoint_folder_listed_alone_is_shown_without_a_bucket_slash() {
        let mut entries = vec![
            tree("empty", EntryKind::Dir, ""),
            tree("empty/inner", EntryKind::Dir, ""),
            tree("bad./x", EntryKind::Dir, ""),
            tree("kept.md", EntryKind::File, "s1"),
        ];
        for (at, entry) in entries.iter_mut().enumerate() {
            entry.remote_id = Some(format!("id{at}"));
        }
        let (shown, _) = shown_names_with_allocations(entries, "", &[], false, true);
        assert_eq!(paths(&shown), ["empty", "empty/inner", "kept.md"]);
        let inner = shown.iter().find(|e| e.path == "empty/inner").unwrap();
        assert!(inner.dir);
        assert_eq!(inner.repository_path, "empty/inner");
        assert_eq!(inner.remote_id.as_deref(), Some("id1"));
    }

    #[test]
    fn a_file_already_shown_under_its_name_keeps_it_when_a_folder_of_that_name_appears() {
        let recorded = [SourceItem {
            node: NodeId(Uuid::new_v4()),
            path: "a".to_owned(),
            repository_path: "a".to_owned(),
            blob_sha: Some("s1".to_owned()),
            size: 1,
            remote_id: None,
        }];
        let (shown, _) = shown_names_with_allocations(
            vec![
                tree("a", EntryKind::File, "s1"),
                tree("a/b.md", EntryKind::File, "s2"),
            ],
            "",
            &recorded,
            true,
            false,
        );
        assert_eq!(paths(&shown), ["a", "a (2)", "a (2)/b.md"]);
        let file = shown.iter().find(|e| e.path == "a").unwrap();
        assert!(!file.dir);
    }

    #[test]
    fn literal_numbered_name_stays_plain_and_collision_group_remains_unique() {
        let (shown, hidden) = shown_names(
            vec![
                tree("Readme.md", EntryKind::File, "s1"),
                tree("readme.md", EntryKind::File, "s2"),
                tree("Readme (1).md", EntryKind::File, "s3"),
            ],
            "",
        );
        assert_eq!(
            paths(&shown),
            ["Readme (1).md", "Readme (2).md", "readme (3).md"]
        );
        assert_eq!(hidden.renamed, 2);
    }

    #[test]
    fn a_file_named_a_dot_dot_is_unnameable() {
        let (shown, hidden) = shown_names(
            vec![
                tree("..", EntryKind::File, "s1"),
                tree("docs/../x.md", EntryKind::File, "s2"),
                tree("./y.md", EntryKind::File, "s3"),
                tree("ends-in-a-dot.", EntryKind::File, "s4"),
                tree("ok.md", EntryKind::File, "s5"),
            ],
            "",
        );
        assert_eq!(paths(&shown), ["ok.md"]);
        assert_eq!(hidden.unnameable, 4);
    }

    #[test]
    fn symlinks_and_submodules_are_hidden_and_counted() {
        let (shown, hidden) = shown_names(
            vec![
                tree("docs", EntryKind::Dir, "t1"),
                tree("docs/link.md", EntryKind::Symlink, "s1"),
                tree("vendor", EntryKind::Submodule, "c1"),
                tree("docs/real.md", EntryKind::File, "s2"),
            ],
            "",
        );
        assert_eq!(paths(&shown), ["docs", "docs/real.md"]);
        assert_eq!(hidden.symlinks, 1);
        assert_eq!(hidden.submodules, 1);
    }

    #[test]
    fn folder_prefix_is_stripped_and_outside_files_are_ignored() {
        let (shown, hidden) = shown_names(
            vec![
                tree("README.md", EntryKind::File, "s1"),
                tree("docs", EntryKind::Dir, "t1"),
                tree("docs/guide.md", EntryKind::File, "s2"),
                tree("docs/api/index.md", EntryKind::File, "s3"),
                tree("docsite/other.md", EntryKind::File, "s4"),
                tree("docs/only-a-link", EntryKind::Symlink, "s5"),
                tree("elsewhere/link", EntryKind::Symlink, "s6"),
            ],
            "/docs/",
        );
        assert_eq!(paths(&shown), ["api", "api/index.md", "guide.md"]);
        assert!(shown.iter().find(|e| e.path == "api").unwrap().dir);
        assert_eq!(file_paths(&shown), ["api/index.md", "guide.md"]);
        // What is outside the folder is not counted either.
        assert_eq!(hidden.symlinks, 1);
    }

    #[test]
    fn empty_names_and_names_over_255_are_unnameable() {
        let long = "x".repeat(300);
        let (shown, hidden) = shown_names(
            vec![
                tree("docs//a.md", EntryKind::File, "s1"),
                tree(&format!("{long}.md"), EntryKind::File, "s2"),
                tree(&format!("{long}/a.md"), EntryKind::File, "s3"),
                tree("tab\there.md", EntryKind::File, "s4"),
                tree("fine.md", EntryKind::File, "s5"),
            ],
            "",
        );
        assert_eq!(paths(&shown), ["fine.md"]);
        assert_eq!(hidden.unnameable, 4);
    }
}
