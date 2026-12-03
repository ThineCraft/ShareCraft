//! Ported from DriveCraft src/engine.rs (pull_remote) and src/catalog.rs (remote_path) at 60d012d (MIT, ThineCraft).
//!
//! The SharePoint source: a library connected to an approved SharePoint document library,
//! kept in step through Graph delta queries and shown through the source engine's external
//! mode (nothing is downloaded while syncing).
//!
//! A sync first pulls the library's changes ([`pull`]) page by page into the library's item
//! table (`source_graph_items`), each page in one transaction with the bookmark that resumes
//! after it: the cursor (a next link) while the walk goes on, the delta link once it ends. A
//! walk cut short resumes from its cursor. A delta link that is no longer good (410) starts one
//! full walk over; what that walk does not see is deleted when it ends. Nothing reaches the
//! library before the walk has its delta link. Then the listing is built from the whole table,
//! in memory, by walking parents ([`entries_of`]): a folder renamed in SharePoint is reported
//! alone, and what is in it moves with it here.
//!
//! No link, token or answer of Graph's reaches an error, an event or a log line: every message
//! here is a plain sentence of ours.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use collab_core::ids::NodeId;
use records::{
    GRAPH_WITHDRAWN, GraphItem, GraphKind, GraphState, SourceConfig, SourceState, SourceStatus,
    graph_tag,
};
use time::OffsetDateTime;

use crate::AppState;
use crate::blobs::Held;
use crate::graph::{Graph, GraphError};
use crate::s3_source::MAX_RELATIVE_CHARS;
use crate::source::{ContentMode, EntryKind, Listing, Look, SourceCaps, StorageSource, TreeEntry};
use crate::source_sync::{Hidden, SyncError};

/// The deepest an item may be below the connected folder; deeper items are hidden as long.
pub const MAX_DEPTH: usize = 100;

/// The failure recorded when a complete listing finds nothing while the library holds items.
pub const EMPTY_LISTING: &str = "SharePoint returned nothing; nothing was removed.";
const UNAUTHORIZED: &str =
    "ShareCraft could not sign in to Microsoft 365. An administrator can check the app's secret.";
const FORBIDDEN: &str = "ShareCraft is no longer allowed to read this SharePoint site.";
const NO_BOOKMARK: &str = "SharePoint's change list ended without a bookmark";
const RESYNC_TWICE: &str =
    "SharePoint asked twice to read the library from the start, so nothing was changed.";
const LINK_REPEATED: &str =
    "SharePoint's change list went round in a circle, so nothing was changed.";
const MOVED_ON: &str = "The library's SharePoint changes were read again meanwhile, so nothing was \
                        changed.";
const STOPPED: &str = "The library is being disconnected, so nothing was changed.";
const NO_ROOT: &str =
    "SharePoint's change list did not name the library's top folder, so nothing was changed.";
const FOLDER_GONE: &str =
    "The SharePoint folder this library shows is gone. A library owner can connect it again.";
const OFFLINE: &str = "SharePoint could not be reached, so nothing was changed.";

/// A library connected to a SharePoint document library.
pub(crate) struct GraphSource;

/// What a pull found out about the library, for its listing.
pub(crate) struct GraphSeen {
    /// The generation of the library's walk the table was filled under.
    pub generation: i64,
    pub library: NodeId,
    /// The connected folder's driveItem id; `None` for the whole library.
    pub folder_id: Option<String>,
    pub show_restricted: bool,
}

impl StorageSource for GraphSource {
    type Seen = GraphSeen;

    fn content(&self) -> ContentMode {
        ContentMode::External
    }

    async fn look(
        &self,
        state: &AppState,
        config: &SourceConfig,
        status: &SourceStatus,
        dirty: bool,
    ) -> Result<Look<Self::Seen>, SyncError> {
        let started = Instant::now();
        let db = state.db();
        let library = config.library;
        // A withdrawn approval took the library's Graph state with it.
        let graph_state = db
            .graph_state(library)
            .await
            .map_err(database_failed)?
            .ok_or_else(withdrawn)?;
        let approved = db
            .graph_libraries()
            .await
            .map_err(database_failed)?
            .into_iter()
            .find(|approved| approved.id == graph_state.approval)
            .ok_or_else(withdrawn)?;
        let graph = state
            .graphs()
            .for_tenant(state, approved.tenant)
            .await
            .map_err(graph_failed)?;
        let folder_id = graph_state.folder_id.clone();
        let show_restricted = graph_state.show_restricted;
        let mut pulled = pull(state, &graph, library, &approved.drive_id, graph_state).await;
        // Another front end may have renewed the connection's secret: this one's client is
        // refused, so the connection is read again and, when its secret changed, the pull is
        // tried once more with a new client (design D98).
        if matches!(pulled, Err(SyncError::NotConnected(_)))
            && graph.sign_in_refused()
            && let Some(newer) = state.graphs().rebuilt(state, approved.tenant, &graph).await
        {
            let again = db
                .graph_state(library)
                .await
                .map_err(database_failed)?
                .ok_or_else(withdrawn)?;
            pulled = pull(state, &newer, library, &approved.drive_id, again).await;
        }
        let pulled = pulled?;
        // SharePoint answered the whole pull: a library away because it could not be reached
        // (or refused the sign-in) is back at once, and its changes flow.
        if config.mode == records::SourceMode::ReadWrite {
            crate::write_queue::back_after_read(
                state,
                library,
                crate::write_queue::QueueKind::SharePoint,
            )
            .await;
        }

        // Nothing new in SharePoint, and the library holds what the table says: the last sync
        // ended well, nothing waits out its grace, and nothing was left half applied.
        if pulled.items == 0
            && !pulled.resynced
            && !dirty
            && status.state == SourceState::Ok
            && !db
                .source_missing_any(library)
                .await
                .map_err(database_failed)?
        {
            return Ok(Look::Unchanged { etag: None });
        }
        Ok(Look::Listing(Box::new(Listing {
            entries: Vec::new(),
            protected: HashSet::new(),
            bookmark: String::new(),
            etag: None,
            credit: None,
            hidden: Hidden::default(),
            took: started.elapsed(),
            modified: HashMap::new(),
            gone: HashSet::new(),
            seen: GraphSeen {
                generation: pulled.generation,
                library,
                folder_id,
                show_restricted,
            },
        })))
    }

    async fn list(
        &self,
        state: &AppState,
        listing: &mut Listing<Self::Seen>,
    ) -> Result<(), SyncError> {
        let db = state.db();
        let seen = &listing.seen;
        // A walk started over since the pull (a withdrawn approval, or another server) leaves
        // the table as it was not pulled.
        match db
            .graph_state(seen.library)
            .await
            .map_err(database_failed)?
        {
            None => return Err(withdrawn()),
            Some(now) if now.generation != seen.generation || now.delta_link.is_none() => {
                return Err(SyncError::Failed(MOVED_ON.to_owned()));
            }
            Some(_) => {}
        }
        let items = db
            .graph_items(seen.library)
            .await
            .map_err(database_failed)?;
        let built = entries_of(&items, seen.folder_id.as_deref(), seen.show_restricted).map_err(
            |missing| match missing {
                NoBase::Root => SyncError::Failed(NO_ROOT.to_owned()),
                NoBase::Folder => SyncError::NotConnected(FOLDER_GONE.to_owned()),
            },
        )?;
        let settings = db.share_settings().await.map_err(database_failed)?;
        let files = built
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .count();
        if files > settings.max_files {
            return Err(SyncError::Failed(format!(
                "The library holds more than {} files, the most this server shows for one \
                 library, so nothing was changed.",
                settings.max_files
            )));
        }
        // A library that shows nothing at all while ShareCraft holds items is not believed:
        // nothing is removed on its word. One whose items are all hidden (empty restricted
        // folders, say) is a true answer. The rows of items in ShareCraft's bin (at the holding
        // path) are not items SharePoint should list.
        if built.entries.is_empty()
            && built.hidden.total() == 0
            && built.unshown == 0
            && db
                .source_items(seen.library)
                .await
                .map_err(database_failed)?
                .iter()
                .any(|item| !crate::s3_write::is_held_path(&item.repository_path))
        {
            return Err(SyncError::Failed(EMPTY_LISTING.to_owned()));
        }
        listing.entries = built.entries;
        listing.hidden = built.hidden;
        listing.modified = built.modified;
        listing.gone = built.gone;
        Ok(())
    }

    async fn caps(&self, state: &AppState) -> Result<SourceCaps, SyncError> {
        let settings = state.db().share_settings().await.map_err(database_failed)?;
        Ok(SourceCaps {
            max_files: settings.max_files,
            max_bytes: None,
        })
    }

    async fn fetch(
        &self,
        _state: &AppState,
        _config: &SourceConfig,
        _listing: &Listing<Self::Seen>,
        _caps: SourceCaps,
        _needed: &HashMap<String, u64>,
    ) -> Result<HashMap<String, Held>, SyncError> {
        Ok(HashMap::new())
    }
}

/// What a pull did.
struct Pulled {
    /// Items reported, each once per page.
    items: usize,
    /// The walk was started over from the beginning.
    resynced: bool,
    generation: i64,
}

/// Pulls the library's changes into its item table until Graph gives a delta link: from the
/// cursor of a walk cut short, else from the delta link, else from the start. A delta link no
/// longer good starts one full walk over; a second one in the same pull fails.
async fn pull(
    state: &AppState,
    graph: &Graph,
    library: NodeId,
    drive: &str,
    graph_state: GraphState,
) -> Result<Pulled, SyncError> {
    let db = state.db();
    let mut generation = graph_state.generation;
    // A walk from the start (no delta link yet, or a resync) lists every item, and SharePoint
    // marks every one of them as having changed permissions; its `shared` facet there is the
    // truth, so nothing is read again item by item (which would cost a request per file).
    let mut from_start = graph_state.delta_link.is_none();
    let mut link = graph_state.cursor.or(graph_state.delta_link);
    let mut resynced = false;
    let mut items = 0_usize;
    let mut followed: HashSet<String> = HashSet::new();
    loop {
        if state.sources().is_stopping(library) {
            return Err(SyncError::Failed(STOPPED.to_owned()));
        }
        let page = match graph.delta(drive, link.as_deref()).await {
            Ok(page) => page,
            Err(GraphError::Resync) => {
                if resynced {
                    return Err(SyncError::Failed(RESYNC_TWICE.to_owned()));
                }
                resynced = true;
                from_start = true;
                // The state may have gone with a withdrawn approval meanwhile.
                if db
                    .graph_state(library)
                    .await
                    .map_err(database_failed)?
                    .is_none()
                {
                    return Err(withdrawn());
                }
                generation = db
                    .begin_graph_resync(library)
                    .await
                    .map_err(database_failed)?;
                link = None;
                followed.clear();
                continue;
            }
            Err(error) => return Err(graph_failed(error)),
        };
        if page.next_link.is_none() && page.delta_link.is_none() {
            return Err(SyncError::Failed(format!(
                "{NO_BOOKMARK}, so nothing was changed."
            )));
        }
        // Graph may name an item more than once in a round: the last word about it stands.
        let mut page_items = last_of_each(page.items);
        // An item whose permissions changed since the last listing says nothing of them in the
        // change feed that can be trusted: its permissions are read again, one item at a time.
        for item in &mut page_items {
            if from_start || item.deleted || !page.shared_changed.contains(&item.id) {
                continue;
            }
            match graph.item(drive, &item.id).await {
                Ok((fresh, _)) => {
                    item.own_permissions = fresh.own_permissions;
                    item.flagged = item.flagged || fresh.flagged;
                }
                // Gone since: the next change list says so.
                Err(GraphError::NotFound) => {}
                Err(error) => return Err(graph_failed(error)),
            }
        }
        items = items.saturating_add(page_items.len());
        let applied = db
            .apply_graph_page(
                library,
                generation,
                &page_items,
                page.next_link.as_deref(),
                page.delta_link.as_deref(),
            )
            .await
            .map_err(database_failed)?;
        if !applied {
            let gone = db
                .graph_state(library)
                .await
                .map_err(database_failed)?
                .is_none();
            return Err(if gone {
                withdrawn()
            } else {
                SyncError::Failed(MOVED_ON.to_owned())
            });
        }
        if page.delta_link.is_some() {
            break;
        }
        let Some(next) = page.next_link else {
            return Err(SyncError::Failed(format!(
                "{NO_BOOKMARK}, so nothing was changed."
            )));
        };
        if !followed.insert(next.clone()) {
            return Err(SyncError::Failed(LINK_REPEATED.to_owned()));
        }
        link = Some(next);
    }
    Ok(Pulled {
        items,
        resynced,
        generation,
    })
}

/// `items` with each id once, at its last place and as last reported.
fn last_of_each(items: Vec<GraphItem>) -> Vec<GraphItem> {
    let mut last: HashMap<String, usize> = HashMap::new();
    for (at, item) in items.iter().enumerate() {
        last.insert(item.id.clone(), at);
    }
    items
        .into_iter()
        .enumerate()
        .filter(|(at, item)| last.get(&item.id) == Some(at))
        .map(|(_, item)| item)
        .collect()
}

/// Why the item table cannot be listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoBase {
    /// The library's top folder is not in the table.
    Root,
    /// The connected folder is not in the table (deleted in SharePoint).
    Folder,
}

/// The entries the item table makes below the connected folder, what they hide, and each
/// file's modified time by its id.
#[derive(Debug, Default)]
pub struct Built {
    pub entries: Vec<TreeEntry>,
    pub hidden: Hidden,
    pub modified: HashMap<String, i64>,
    /// Items below the connected folder (and the folder itself) not shown, folders included:
    /// a listing that hides everything is not an empty answer.
    pub unshown: usize,
    /// Ids of items hidden because they are restricted or flagged as malware (folders and what
    /// is inside them included): they leave the library at once, not after the grace polls.
    pub gone: HashSet<String>,
}

/// Why an item below the connected folder is hidden, with everything below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Package,
    Flagged,
    Restricted,
    System,
}

/// Where an item is, as far as its listing goes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    /// Not below the connected folder, or its parents do not lead there.
    Outside,
    /// Over [`MAX_DEPTH`] below the connected folder.
    TooDeep,
    /// Below the connected folder, at `path`, `depth` levels down; hidden for `reason`, its own
    /// (`inherited` false) or a parent's.
    Below {
        path: String,
        depth: usize,
        reason: Option<Reason>,
        inherited: bool,
    },
}

/// The listing the live `items` of a library make below `base` (a folder's driveItem id;
/// `None` for the library's top folder). Pure.
///
/// Paths are built from parents in one pass over the items held in memory, as DriveCraft's
/// `remote_path` builds them, each folder's once. An item whose parents do not lead to `base`
/// is not listed and not counted. Hidden, with everything below them, and counted (files and
/// packages; a folder is not a file): packages (`packages`; only the package itself is
/// counted), items SharePoint flagged (`flagged`), unless `show_restricted` items with
/// permissions of their own (`restricted`), and `~$` lock files and the file the write check makes (`system`). Paths over 400
/// characters and items over [`MAX_DEPTH`] levels down are hidden as long. Unless
/// `show_restricted`, a connected folder that has permissions of its own, or is inside a folder
/// that has, is restricted with everything in it: only the library's top folder's own
/// permissions never count. Names ShareCraft refuses, file policies and sizes are left to the
/// engine.
///
/// # Errors
/// `Root` when the table has no top folder, `Folder` when `base` is not in it.
pub fn entries_of(
    items: &[GraphItem],
    base: Option<&str>,
    show_restricted: bool,
) -> Result<Built, NoBase> {
    let by_id: HashMap<&str, &GraphItem> =
        items.iter().map(|item| (item.id.as_str(), item)).collect();
    let base_id = match base {
        Some(id) => by_id
            .get(id)
            .map(|item| item.id.as_str())
            .ok_or(NoBase::Folder)?,
        None => items
            .iter()
            .find(|item| item.is_root)
            .map(|item| item.id.as_str())
            .ok_or(NoBase::Root)?,
    };
    let base_restricted = !show_restricted && restricted_from_above(base_id, &by_id);
    let mut places: HashMap<&str, Place> = HashMap::new();
    places.insert(
        base_id,
        Place::Below {
            path: String::new(),
            depth: 0,
            reason: base_restricted.then_some(Reason::Restricted),
            inherited: false,
        },
    );
    let mut built = Built {
        unshown: usize::from(base_restricted),
        ..Built::default()
    };
    for item in items {
        if item.id == base_id {
            continue;
        }
        let place = place_of(item.id.as_str(), &by_id, &mut places, show_restricted);
        let counted = item.kind != GraphKind::Folder;
        if matches!(
            place,
            Place::TooDeep
                | Place::Below {
                    reason: Some(_),
                    ..
                }
        ) {
            built.unshown = built.unshown.saturating_add(1);
        }
        match place {
            Place::Outside => {}
            Place::TooDeep => {
                if counted {
                    built.hidden.too_long = built.hidden.too_long.saturating_add(1);
                }
            }
            Place::Below {
                reason: Some(reason),
                inherited,
                ..
            } => {
                // The cause is known (permissions, a malware flag): no grace for these.
                if matches!(reason, Reason::Restricted | Reason::Flagged) {
                    built.gone.insert(item.id.clone());
                }
                // What is inside a package is the package's own business: it counts once.
                if counted && !(inherited && reason == Reason::Package) {
                    let count = match reason {
                        Reason::Package => &mut built.hidden.packages,
                        Reason::Flagged => &mut built.hidden.flagged,
                        Reason::Restricted => &mut built.hidden.restricted,
                        Reason::System => &mut built.hidden.system,
                    };
                    *count = count.saturating_add(1);
                }
            }
            Place::Below {
                path, reason: None, ..
            } => {
                if path.chars().count() > MAX_RELATIVE_CHARS {
                    built.unshown = built.unshown.saturating_add(1);
                    if counted {
                        built.hidden.too_long = built.hidden.too_long.saturating_add(1);
                    }
                    continue;
                }
                match item.kind {
                    GraphKind::Folder => built.entries.push(TreeEntry {
                        path,
                        kind: EntryKind::Dir,
                        sha: String::new(),
                        size: 0,
                        remote_id: Some(item.id.clone()),
                    }),
                    GraphKind::File => {
                        built
                            .modified
                            .insert(item.id.clone(), item.mtime_ns.unwrap_or(0));
                        built.entries.push(TreeEntry {
                            path,
                            kind: EntryKind::File,
                            sha: graph_tag(item),
                            size: item.size,
                            remote_id: Some(item.id.clone()),
                        });
                    }
                    // Always given a reason.
                    GraphKind::Package => {}
                }
            }
        }
    }
    built
        .entries
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(built)
}

/// Whether the folder `base`, or a folder above it, has permissions of its own. The library's
/// top folder never counts. A chain that cannot be followed to the top folder (an item or a
/// parent not seen, a loop, an end that is not the top folder) counts as restricted: what
/// cannot be shown to be open is hidden.
fn restricted_from_above(base: &str, by_id: &HashMap<&str, &GraphItem>) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut id = base;
    loop {
        let Some(item) = by_id.get(id) else {
            return true;
        };
        if item.is_root {
            return false;
        }
        if !seen.insert(id) || item.own_permissions {
            return true;
        }
        match item.parent_id.as_deref() {
            Some(parent) => id = parent,
            None => return true,
        }
    }
}

/// The reason `item` itself is hidden, if any.
fn own_reason(item: &GraphItem, show_restricted: bool) -> Option<Reason> {
    if item.kind == GraphKind::Package {
        Some(Reason::Package)
    } else if item.flagged {
        Some(Reason::Flagged)
    } else if item.own_permissions && !show_restricted {
        Some(Reason::Restricted)
    } else if item.name.starts_with("~$") || crate::sharepoint_switch::is_check_file(&item.name) {
        Some(Reason::System)
    } else {
        None
    }
}

/// The place of the item `id`, with the places of its parents on the way, each worked out
/// once. The chain is followed upwards without recursion; a chain that loops, or ends at an
/// item that is not there, a file, or the library's top folder outside the connected folder,
/// is outside.
fn place_of<'a>(
    id: &'a str,
    by_id: &HashMap<&'a str, &'a GraphItem>,
    places: &mut HashMap<&'a str, Place>,
    show_restricted: bool,
) -> Place {
    // The items from `id` up to the first one whose place is known (or that is outside).
    let mut chain: Vec<&'a GraphItem> = Vec::new();
    let mut on_chain: HashSet<&'a str> = HashSet::new();
    let mut at = id;
    let mut above = loop {
        if let Some(place) = places.get(at) {
            break place.clone();
        }
        let Some(item) = by_id.get(at).copied() else {
            break Place::Outside;
        };
        if !on_chain.insert(at) || item.is_root {
            // A loop, or the top folder when a folder below it is connected.
            break Place::Outside;
        }
        chain.push(item);
        match item.parent_id.as_deref() {
            Some(parent) => at = parent,
            None => break Place::Outside,
        }
    };
    // Down again: each item's place from its parent's.
    for item in chain.iter().rev() {
        let place = match above {
            Place::Outside => Place::Outside,
            Place::TooDeep => Place::TooDeep,
            Place::Below {
                path,
                depth,
                reason,
                ..
            } => {
                // Only a folder or a package holds items.
                let in_a_file = item
                    .parent_id
                    .as_deref()
                    .and_then(|parent| by_id.get(parent))
                    .is_some_and(|parent| parent.kind == GraphKind::File);
                if in_a_file {
                    Place::Outside
                } else if depth >= MAX_DEPTH {
                    Place::TooDeep
                } else {
                    let own = own_reason(item, show_restricted);
                    Place::Below {
                        path: if path.is_empty() {
                            item.name.clone()
                        } else {
                            format!("{path}/{}", item.name)
                        },
                        depth: depth + 1,
                        inherited: reason.is_some(),
                        reason: reason.or(own),
                    }
                }
            }
        };
        places.insert(item.id.as_str(), place.clone());
        above = place;
    }
    places.get(id).cloned().unwrap_or(Place::Outside)
}

fn withdrawn() -> SyncError {
    SyncError::NotConnected(GRAPH_WITHDRAWN.to_owned())
}

fn database_failed(error: impl std::fmt::Display) -> SyncError {
    eprintln!("sharecraft-server: database failure: {error}");
    SyncError::Failed("The database could not be read, so nothing was changed.".to_owned())
}

/// The plain error for a Graph failure. Graph's errors carry sentences of ours only.
fn graph_failed(error: GraphError) -> SyncError {
    match error {
        GraphError::Unauthorized => SyncError::NotConnected(UNAUTHORIZED.to_owned()),
        GraphError::Forbidden => SyncError::NotConnected(FORBIDDEN.to_owned()),
        GraphError::Throttled { retry_after } => {
            let now = OffsetDateTime::now_utc();
            let wait = time::Duration::try_from(retry_after).unwrap_or(time::Duration::HOUR);
            SyncError::RateLimited(now.checked_add(wait).unwrap_or(now))
        }
        GraphError::Offline => SyncError::Failed(OFFLINE.to_owned()),
        other => SyncError::Failed(format!("{other} Nothing was changed.")),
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

    fn item(id: &str, parent: Option<&str>, name: &str, kind: GraphKind) -> GraphItem {
        GraphItem {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            name: name.to_owned(),
            kind,
            size: 3,
            etag: None,
            quick_xor: Some("AAAA".to_owned()),
            mtime_ns: Some(7),
            is_root: false,
            deleted: false,
            own_permissions: false,
            flagged: false,
            checked_out_by: None,
            modified_by: None,
            web_url: None,
        }
    }

    fn root() -> GraphItem {
        GraphItem {
            is_root: true,
            // The top folder's own sharing facet never counts.
            own_permissions: true,
            ..item("R", None, "root", GraphKind::Folder)
        }
    }

    fn folder(id: &str, parent: &str, name: &str) -> GraphItem {
        item(id, Some(parent), name, GraphKind::Folder)
    }

    fn file(id: &str, parent: &str, name: &str) -> GraphItem {
        item(id, Some(parent), name, GraphKind::File)
    }

    fn paths(built: &Built) -> Vec<(&str, EntryKind)> {
        built
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect()
    }

    #[test]
    fn paths_come_from_parents_and_carry_ids_and_tags() {
        let mut nohash = file("N", "D", "new.txt");
        nohash.quick_xor = None;
        let built = entries_of(
            &[
                file("B", "D", "b.txt"),
                root(),
                folder("D", "R", "docs"),
                folder("E", "R", "empty"),
                nohash,
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            paths(&built),
            [
                ("docs", EntryKind::Dir),
                ("docs/b.txt", EntryKind::File),
                ("docs/new.txt", EntryKind::File),
                ("empty", EntryKind::Dir),
            ]
        );
        assert_eq!(built.entries[1].sha, "q3-AAAA");
        assert_eq!(built.entries[2].sha, "m3-7");
        assert_eq!(built.entries[0].remote_id.as_deref(), Some("D"));
        assert_eq!(built.modified.get("B"), Some(&7));
        assert_eq!(built.hidden, Hidden::default());
    }

    #[test]
    fn a_chain_that_does_not_reach_the_base_is_skipped_uncounted() {
        let looped_a = folder("A", "B", "a");
        let looped_b = folder("B", "A", "b");
        let built = entries_of(
            &[
                root(),
                file("O", "missing", "orphan.txt"),
                looped_a,
                looped_b,
                file("L", "A", "in-loop.txt"),
                file("F", "R", "f.txt"),
                file("U", "F", "under-a-file.txt"),
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(paths(&built), [("f.txt", EntryKind::File)]);
        assert_eq!(built.hidden.total(), 0);
    }

    #[test]
    fn packages_flagged_restricted_and_lock_files_hide_what_is_below() {
        let notebook = item("P", Some("R"), "Notebook", GraphKind::Package);
        let mut flagged = file("M", "R", "bad.pdf");
        flagged.flagged = true;
        let mut restricted = folder("S", "R", "Secret");
        restricted.own_permissions = true;
        let built = entries_of(
            &[
                root(),
                notebook,
                file("P1", "P", "section.one"),
                flagged,
                restricted.clone(),
                file("S1", "S", "a.txt"),
                folder("S2", "S", "inner"),
                file("S3", "S2", "b.txt"),
                file("T", "R", "~$draft.docx"),
                file("K", "R", "kept.txt"),
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(paths(&built), [("kept.txt", EntryKind::File)]);
        assert_eq!(built.hidden.packages, 1, "the notebook alone");
        assert_eq!(built.hidden.flagged, 1);
        assert_eq!(built.hidden.restricted, 2, "the files inside");
        assert_eq!(built.hidden.system, 1);

        let shown =
            entries_of(&[root(), restricted, file("S1", "S", "a.txt")], None, true).unwrap();
        assert_eq!(
            paths(&shown),
            [
                ("Secret", EntryKind::Dir),
                ("Secret/a.txt", EntryKind::File)
            ]
        );
    }

    #[test]
    fn a_connected_folder_shows_its_subtree_only() {
        let items = [
            root(),
            folder("T", "R", "Team"),
            file("A", "T", "a.txt"),
            file("O", "R", "outside.txt"),
        ];
        let built = entries_of(&items, Some("T"), false).unwrap();
        assert_eq!(paths(&built), [("a.txt", EntryKind::File)]);
        assert_eq!(built.hidden.total(), 0);
        assert_eq!(
            entries_of(&items, Some("gone"), false).unwrap_err(),
            NoBase::Folder
        );
        assert_eq!(
            entries_of(&[file("A", "T", "a.txt")], None, false).unwrap_err(),
            NoBase::Root
        );
    }

    #[test]
    fn a_restricted_connected_folder_or_one_inside_a_restricted_folder_hides_everything() {
        let mut secret = folder("S", "R", "Secret");
        secret.own_permissions = true;
        let items = [
            root(),
            secret,
            file("A", "S", "a.txt"),
            folder("P", "S", "Plans"),
            file("B", "P", "b.txt"),
            folder("E", "P", "empty"),
        ];
        // The restricted folder connected itself, then a folder inside it.
        for (base, files) in [("S", 2), ("P", 1)] {
            let built = entries_of(&items, Some(base), false).unwrap();
            assert!(built.entries.is_empty(), "{base}: {:?}", paths(&built));
            assert_eq!(built.hidden.restricted, files, "{base}");
            assert!(built.unshown > 0);
            let shown = entries_of(&items, Some(base), true).unwrap();
            assert_eq!(shown.hidden.total(), 0, "{base}");
            assert!(!shown.entries.is_empty());
        }
        // The top folder's own sharing never counts.
        let built = entries_of(
            &[root(), folder("T", "R", "Team"), file("A", "T", "a.txt")],
            Some("T"),
            false,
        )
        .unwrap();
        assert_eq!(paths(&built), [("a.txt", EntryKind::File)]);
    }

    #[test]
    fn a_connected_folder_whose_chain_cannot_be_followed_is_hidden() {
        // A parent not seen, an item not seen, a chain that ends below the top folder and a loop.
        let orphan_chain = [
            root(),
            folder("T", "missing", "Team"),
            file("A", "T", "a.txt"),
        ];
        let no_parent = [
            root(),
            item("T", None, "Team", GraphKind::Folder),
            file("A", "T", "a.txt"),
        ];
        let looped = [
            root(),
            folder("T", "U", "Team"),
            folder("U", "T", "Up"),
            file("A", "T", "a.txt"),
        ];
        for (what, items) in [
            ("parent not seen", &orphan_chain[..]),
            ("no parent", &no_parent[..]),
            ("loop", &looped[..]),
        ] {
            let built = entries_of(items, Some("T"), false).unwrap();
            assert!(built.entries.is_empty(), "{what}: {:?}", paths(&built));
            assert_eq!(built.hidden.restricted, 1, "{what}");
            assert!(built.gone.contains("A"), "{what}");
            let shown = entries_of(items, Some("T"), true).unwrap();
            assert!(
                paths(&shown).contains(&("a.txt", EntryKind::File)),
                "{what}: {:?}",
                paths(&shown)
            );
        }
        // The connected folder itself missing from the table is the folder-gone answer.
        assert_eq!(
            entries_of(&[root()], Some("T"), false).unwrap_err(),
            NoBase::Folder
        );
    }

    #[test]
    fn only_empty_restricted_folders_are_hidden_not_nothing() {
        let mut secret = folder("S", "R", "Secret");
        secret.own_permissions = true;
        let built = entries_of(&[root(), secret], None, false).unwrap();
        assert!(built.entries.is_empty());
        assert_eq!(built.hidden.total(), 0);
        assert_eq!(built.unshown, 1);
    }

    #[test]
    fn deep_and_long_items_are_hidden_as_long() {
        let mut items = vec![root()];
        let mut parent = "R".to_owned();
        for level in 0..MAX_DEPTH {
            let id = format!("D{level}");
            items.push(folder(&id, &parent, "d"));
            parent = id;
        }
        // At depth 100 (allowed) and 101 (too deep); the path is short enough either way.
        items.push(file("deep-ok", &format!("D{}", MAX_DEPTH - 2), "ok.txt"));
        items.push(file("too-deep", &parent, "x.txt"));
        let built = entries_of(&items, None, false).unwrap();
        assert!(
            built
                .entries
                .iter()
                .any(|e| e.remote_id.as_deref() == Some("deep-ok"))
        );
        assert!(
            !built
                .entries
                .iter()
                .any(|e| e.remote_id.as_deref() == Some("too-deep"))
        );
        assert_eq!(built.hidden.too_long, 1);

        let long = "x".repeat(200);
        let built = entries_of(
            &[
                root(),
                folder("A", "R", &long),
                file("F", "A", &long),
                file("S", "A", "short.txt"),
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(built.hidden.too_long, 1);
        assert_eq!(built.entries.len(), 2);
    }

    #[test]
    fn a_page_keeps_each_item_once_as_last_reported() {
        let first = file("A", "R", "old.txt");
        let later = file("A", "R", "new.txt");
        let kept = last_of_each(vec![first, file("B", "R", "b.txt"), later]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].id, "B");
        assert_eq!(kept[1].name, "new.txt");
    }
}
