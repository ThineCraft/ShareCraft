//! The queue worker of read-and-write SharePoint libraries: it sends each library's changes to
//! SharePoint in the order they were made (design section 6).
//!
//! **What it sends.** A content change (a save, an upload) is a row of `source_writes` with a
//! place in the library's queue (`seq`); a structure change (a new folder, a rename or move, a
//! delete) is a row of `sharepoint_ops`. Both are sent here, in the order [`runnable`] allows.
//! A new item whose name SharePoint already has goes out as `name (2)` … `name (20)`, and takes
//! that name in ShareCraft too.
//!
//! **Nothing is lost.** An entry leaves the queue only once SharePoint has answered for it and
//! the answer is recorded, under the library's source lock, so a listing never sees the entry
//! gone without its recorded tag. What each refusal means is decided in one place,
//! [`disposition`]. A failure of the whole library (SharePoint cannot be reached, asks for a long
//! wait, refuses the sign-in or the write role) takes the library away: its entries stay as they
//! are, editing carries on, and the library is tried again every [`REPROBE_EVERY`] (one entry,
//! the first that may go), or at once when a sync succeeds ([`back`]). A strict setting turned
//! on in SharePoint after the switch takes it away too, for that setting. Nothing expires and no
//! count of attempts gives up. A file checked out in SharePoint holds back only its own entries
//! and what depends on them, naming who has it, and is tried again every five minutes. A failure
//! that will not pass by itself fails the entry, which then waits for a person. An answer that
//! never came is found again: a new file whose name is taken by what is, by its size and
//! QuickXorHash, the file sent is adopted as it, never made a second time (see [`adopt`]).
//!
//! **When both sides changed** (design section 7). Before an entry for an item SharePoint has
//! is sent, the item is read afresh and [`decide`] says what to do: ShareCraft's change goes on
//! top, after the version it covers is fetched and kept (`sharepoint_hold::keep_covered`); an
//! edit beats a delete in either direction (a file gone there is made again, a delete of a file
//! changed there is dropped and the file restored here); a rename of an item gone there is
//! dropped; a folder gone there is made again for what is new in it; and nothing is written to
//! an item ShareCraft may not show. A tag ShareCraft wrote itself (a `sent` version, by size and
//! modified time) is never taken for a change made there.
//!
//! **One at a time.** The write worker calls [`send_due`] after the S3 writes
//! (`source_write::start_writer`); each library's entries are sent one after another, up to
//! [`WRITES_AT_ONCE`] in one turn.
//!
//! No token, upload address or word of Graph's answer reaches a log or an entry's error: the
//! sentences are ShareCraft's own (those of [`GraphError`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{NodeId, UserId};
use records::{
    AwayReason, COALESCE, EntryState, GraphItem, GraphKind, NewEvent, NewVersion, OpKind,
    PendingState, PendingWrite, QueueEntry, Queued, ScanState, User, VersionReason, graph_tag,
};
use time::OffsetDateTime;
use tokio::io::AsyncReadExt as _;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::graph::{
    DownloadUrl, Graph, GraphError, SERVER_TROUBLE, StrictSetting, Target, UploadBody, Written,
};
use crate::quickxor::QuickXor;
use crate::sharepoint_switch::strict_sentence;
use crate::sharepoint_write::renamed_by_sharepoint;
use crate::source_write::{REPROBE_EVERY, WRITES_AT_ONCE, finish_lock, numbered_name};

/// The last number a taken name is given in SharePoint: `name (2)` to `name (20)`.
pub const LAST_NUMBER: u32 = 20;
const ALL_NAMES_TAKEN: &str = "Every name from (2) to (20) is taken in SharePoint.";
const NO_FOLDER: &str =
    "Its folder is not in SharePoint and is not being made there, so it cannot be sent.";

/// Held while a delete is claimed for sending and while a restore decides what SharePoint
/// still has: the two never interleave (see [`claim_delete`]).
static DECIDING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
/// The deletes being sent now, by library and place in its queue.
static IN_FLIGHT: LazyLock<Mutex<HashSet<(Uuid, i64)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// Per library, a delete paused before it is sent (tests only): told when one is reached, and
/// waiting to be released.
type Gate = (Arc<Notify>, Arc<Notify>);
static DELETE_GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A delete claimed for sending; the claim ends when it is dropped.
struct Claim(Uuid, i64);

impl Drop for Claim {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(self.0, self.1));
    }
}

/// Claims the delete at `seq` of `library` for sending, if it is still queued.
async fn claim_delete(state: &AppState, library: NodeId, seq: i64) -> Option<Claim> {
    let _deciding = DECIDING.lock().await;
    let queued = match state.db().sharepoint_queue(library).await {
        Ok(queue) => queue.iter().any(|entry| entry.seq == seq),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
            false
        }
    };
    if !queued {
        return None;
    }
    IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((library.0, seq));
    Some(Claim(library.0, seq))
}

/// Claims the entry at `seq` of `library` (not a delete: see [`claim_delete`]) for sending, if
/// it is still queued: a discard deciding meanwhile either withdrew it first, or sees it in
/// flight and does not touch it.
async fn claim_entry(state: &AppState, library: NodeId, seq: i64) -> Option<Claim> {
    let _deciding = DECIDING.lock().await;
    match state.db().entry_queued(seq).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
            return None;
        }
    }
    IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((library.0, seq));
    Some(Claim(library.0, seq))
}

/// Held by a restore while it reads which deletes are queued and withdraws them, so no delete
/// is claimed for sending in between.
pub(crate) async fn deciding() -> tokio::sync::MutexGuard<'static, ()> {
    DECIDING.lock().await
}

/// Whether the entry at `seq` of `library` is being sent now: a restore takes a delete so as
/// sent, and a discard leaves the library busy.
pub(crate) fn delete_in_flight(library: NodeId, seq: i64) -> bool {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&(library.0, seq))
}

/// Pauses the next delete of `library` once it is claimed, before it is sent (tests only).
/// Answers the notice given when it is reached and the one that lets it go.
pub fn hold_next_delete_for_tests(library: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    DELETE_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

async fn delete_gate(library: NodeId) {
    let gate = DELETE_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

/// Whether the create of the folder `folder` is queued before `seq` in `library`'s queue and
/// has not failed (a failed create comes only when a person retries it).
async fn folder_coming(
    state: &AppState,
    library: NodeId,
    folder: Option<NodeId>,
    seq: i64,
) -> bool {
    let Some(folder) = folder else {
        return false;
    };
    match state.db().sharepoint_queue(library).await {
        Ok(queue) => queue.iter().any(|entry| {
            entry.node == folder
                && entry.seq < seq
                && is_folder_op(entry)
                && !matches!(
                    entry.what,
                    Queued::Op {
                        state: EntryState::Failed,
                        ..
                    }
                )
        }),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
            // Read again on the next turn rather than given up.
            true
        }
    }
}

/// How long an entry is held back when its content is still being scanned, or the library's
/// source lock could not be had to record what was sent.
const HELD_SECONDS: i64 = 5;
/// How long an entry waits when SharePoint answered that its item changed meanwhile: it is
/// tried again then.
const RETRY_SECONDS: i64 = 30;
/// How long an entry waits when its file is checked out or locked in SharePoint, or its name is
/// taken by a file that is not this one.
const WAITING_SECONDS: i64 = 300;

const CONTENT_MISSING: &str = "The content of this change is missing from this server.";
const SCAN_TOO_LARGE: &str =
    "The file is too large for the malware scanner, so it is not sent to SharePoint.";
const LOCKED: &str = "The file is checked out or locked in SharePoint. It is sent when it is free.";
const NAME_TAKEN: &str = "A file with this name is already in SharePoint. It is sent again later.";
/// Why a change of a file given permissions of its own in SharePoint (and so hidden) failed.
pub(crate) const RESTRICTED: &str = "This file now has its own permissions in SharePoint, so \
                                     ShareCraft did not write to it. An owner can discard the \
                                     change or save it elsewhere.";
/// What the library page adds to a strict setting's own sentence when one stopped the queue.
pub(crate) const STRICT_WAY_OUT: &str = "Turn the setting off in SharePoint, or discard the \
                                         waiting changes and switch the library back to \
                                         read-only.";

/// What a refused or failed write to SharePoint comes to (design section 6, "Waiting").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// SharePoint cannot take any change of the library now: it is away, its entries stay as
    /// they are, and it is tried again every five minutes.
    Away(AwayReason),
    /// The item cannot take this change now (it is checked out or locked): the entry and what
    /// depends on it wait, and are tried again every five minutes. The sentence says why; a
    /// checked-out file's names who has it once that is asked.
    Wait(String),
    /// It will not pass by itself: the entry fails, for a person to retry or discard.
    Fail(String),
    /// The name is taken in SharePoint: a new item goes out as `name (2)` … `name (20)`.
    Numbered,
    /// The item changed in SharePoint meanwhile.
    Conflict,
}

/// What `error`, the answer to a write, means for the entry and its library: the one mapping
/// of design section 6. A wait SharePoint asks for reaches here only when it is longer than the
/// client waits by itself (the hold-off gate paces the shorter ones), so it is away.
pub(crate) fn disposition(error: &GraphError) -> Disposition {
    match error {
        GraphError::Offline => Disposition::Away(AwayReason::Unreachable),
        GraphError::Failed(why) if *why == SERVER_TROUBLE => {
            Disposition::Away(AwayReason::Unreachable)
        }
        GraphError::Throttled { .. } => Disposition::Away(AwayReason::Throttled),
        GraphError::Unauthorized => Disposition::Away(AwayReason::SignIn),
        GraphError::Forbidden => Disposition::Away(AwayReason::Forbidden),
        GraphError::Locked => Disposition::Wait(LOCKED.to_owned()),
        GraphError::NameTaken => Disposition::Numbered,
        GraphError::Conflict | GraphError::Resync => Disposition::Conflict,
        GraphError::NotFound
        | GraphError::BadName
        | GraphError::TooLarge
        | GraphError::Failed(_) => Disposition::Fail(error.to_string()),
    }
}

/// The event of a queued delete dropped because SharePoint changed the file meanwhile.
pub(crate) const DELETE_DROPPED: &str = "sharepoint.delete_dropped";
/// The event of a queued rename or move dropped because SharePoint deleted the item meanwhile.
pub(crate) const RENAME_DROPPED: &str = "sharepoint.rename_dropped";
const NOT_RESTORED: &str = "SharePoint changed this file after it was deleted here, and \
                            ShareCraft could not bring it back. Restore it from the bin.";
const IN_BIN: &str = "This file is in the bin, so its change was not sent. Restore the file, or \
                      discard the change.";
const FLAGGED_COVERED: &str = "SharePoint marked its newer version of this file as malware, so \
                               ShareCraft did not write over it.";

/// What to do with a queued entry before it is sent, by what SharePoint has now (design section
/// 7, "When both sides changed"; see [`decide`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Before {
    /// Send it, based on `if_match` (the eTag just read; `None`: on no tag). With `cover`,
    /// SharePoint's file was changed there since the change was made: the version it covers is
    /// fetched and kept first (`sharepoint_hold::keep_covered`), unless it is ShareCraft's own.
    Send {
        if_match: Option<String>,
        cover: bool,
    },
    /// The item is gone there: a file is made again at its place (with its folders), a folder to
    /// hold what is new in it.
    Recreate,
    /// Not sent: the change is dropped, and this event recorded.
    Drop(&'static str),
    /// Not sent: held as failed, for this sentence.
    Hold(String),
}

/// The one table of design section 7: what to do with `entry` given `seen`, its item as Graph
/// answered just now (`None` when SharePoint no longer has it), and whether the library shows
/// items with permissions of their own. Folders above the item, the files below a folder being
/// deleted, and whether a changed tag is ShareCraft's own write are the worker's to look at.
///
/// - A content change: gone there, made again; given its own permissions, held; else sent on
///   the item's eTag, covering when its tag is not the one the change was based on.
/// - A delete: of a file changed there since, dropped (an edit beats a delete); gone there
///   already, done; else sent.
/// - A rename or move: gone there, dropped; else ShareCraft's name and place go on top.
/// - A new folder whose folder is gone: made again.
#[must_use]
pub(crate) fn decide(entry: &Queued, seen: Option<&GraphItem>, show_restricted: bool) -> Before {
    let seen = seen.filter(|item| !item.deleted);
    let hidden = seen.is_some_and(|item| item.own_permissions && !show_restricted);
    let send = Before::Send {
        if_match: None,
        cover: false,
    };
    match entry {
        Queued::Content(write) => match seen {
            None => Before::Recreate,
            Some(_) if hidden => Before::Hold(RESTRICTED.to_owned()),
            Some(item) => Before::Send {
                if_match: item.etag.clone(),
                cover: write.base_tag.as_deref() != Some(graph_tag(item).as_str()),
            },
        },
        Queued::Op { kind, base_tag, .. } => match (kind, seen) {
            (OpKind::Folder, None) => Before::Recreate,
            (OpKind::Folder, Some(_)) => send,
            // SharePoint never queues these; `send_op` fails one for a person.
            (OpKind::Restore | OpKind::Purge, _) => send,
            (_, Some(_)) if hidden => Before::Hold(RESTRICTED.to_owned()),
            (OpKind::Rename, None) => Before::Drop(RENAME_DROPPED),
            (OpKind::Rename, Some(_)) | (OpKind::Delete, None) => send,
            (OpKind::Delete, Some(item)) => {
                let edited = item.kind == GraphKind::File
                    && base_tag
                        .as_deref()
                        .is_some_and(|tag| tag != graph_tag(item));
                if edited {
                    Before::Drop(DELETE_DROPPED)
                } else {
                    send
                }
            }
        },
    }
}

/// The strict setting an away reason stands for, if it is one.
fn strict_of(reason: AwayReason) -> Option<StrictSetting> {
    match reason {
        AwayReason::CheckOut => Some(StrictSetting::CheckOut),
        AwayReason::Approval => Some(StrictSetting::Approval),
        AwayReason::MinorVersions => Some(StrictSetting::MinorVersions),
        AwayReason::RequiredColumns => Some(StrictSetting::RequiredColumns),
        AwayReason::Unreachable
        | AwayReason::Throttled
        | AwayReason::SignIn
        | AwayReason::Forbidden
        | AwayReason::Full
        | AwayReason::Gone
        | AwayReason::Protected => None,
    }
}

/// What the library page says of a library away for `reason` beyond its first sentence: for a
/// strict setting, the setting's own sentence and the way out; nothing for the others (the page
/// words those itself).
#[must_use]
pub(crate) fn away_sentence(reason: AwayReason) -> Option<String> {
    strict_of(reason).map(|setting| format!("{} {STRICT_WAY_OUT}", strict_sentence(setting)))
}

/// Takes `library` away for `reason` at `now` (a library away already keeps its start and takes
/// the new reason), logs and records `sharepoint.away` when it went away just now. Its turn ends.
async fn go_away(
    state: &AppState,
    library: NodeId,
    reason: AwayReason,
    now: OffsetDateTime,
) -> Step {
    match state.db().set_away(library, reason, now).await {
        Ok(true) => {
            eprintln!(
                "sharecraft-server: SharePoint library {} is away ({}); its changes wait",
                library.0,
                reason.as_str()
            );
            state.events().emit(NewEvent {
                kind: "sharepoint.away",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: serde_json::json!({ "reason": reason.as_str() }),
            });
        }
        Ok(false) => {}
        Err(e) => eprintln!("sharecraft-server: cannot record that a library is away: {e}"),
    }
    Step::Stop
}

/// Brings `library` back from away: logs and records `sharepoint.back`, and wakes the write
/// worker and the holder so its changes flow and its files are fetched at once. Nothing when it
/// was not away.
pub(crate) async fn back(state: &AppState, library: NodeId) {
    match state.db().clear_away(library).await {
        Ok(true) => {
            eprintln!(
                "sharecraft-server: SharePoint library {} is back; its changes are sent",
                library.0
            );
            state.events().emit(NewEvent {
                kind: "sharepoint.back",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: serde_json::json!({}),
            });
            state.writes().wake();
            state.holder().wake(library);
        }
        Ok(false) => {}
        Err(e) => eprintln!("sharecraft-server: cannot record that a library is back: {e}"),
    }
}

/// A sync of `library` read SharePoint through: a library away because SharePoint could not be
/// reached, asked for a wait or refused the sign-in is back at once. One away for its write role
/// or a strict setting is not: a read says nothing of those, so it waits for its next try.
pub(crate) async fn back_after_sync(state: &AppState, library: NodeId) {
    match state.db().away(library).await {
        Ok(Some(away))
            if matches!(
                away.reason,
                AwayReason::Unreachable | AwayReason::Throttled | AwayReason::SignIn
            ) =>
        {
            back(state, library).await;
        }
        Ok(_) => {}
        Err(e) => eprintln!("sharecraft-server: cannot read whether a library is away: {e}"),
    }
}

/// "Checked out in SharePoint by {name}." for the item `remote`, when SharePoint names who has
/// it; `None` when it does not, or cannot be asked.
async fn checked_out_sentence(conn: &Connection, remote: Option<&str>) -> Option<String> {
    let (item, _) = conn.graph.item(&conn.drive, remote?).await.ok()?;
    let who = item.checked_out_by?.trim().to_owned();
    (!who.is_empty()).then(|| format!("Checked out in SharePoint by {who}."))
}

/// Whether a queue entry is a structure change that makes a folder.
fn is_folder_op(entry: &QueueEntry) -> bool {
    matches!(
        entry.what,
        Queued::Op {
            kind: records::OpKind::Folder,
            ..
        }
    )
}

/// Whether the entry may go at `now`, leaving its dependencies aside: a content change once its
/// 30 seconds are up (or it is flushed), a structure change when it is ready; either once its
/// retry time has come. A failed entry never goes by itself: a person retries it.
fn due(entry: &QueueEntry, now: OffsetDateTime) -> bool {
    let come = |at: Option<OffsetDateTime>| at.is_none_or(|at| at <= now);
    match &entry.what {
        Queued::Content(write) => {
            write.state != PendingState::Failed
                && (write.flush || write.first_staged_at + COALESCE <= now)
                && come(write.next_try_at)
        }
        // A waiting structure change goes again once its time has come, as a waiting content
        // change does.
        Queued::Op {
            state, next_try_at, ..
        } => *state != EntryState::Failed && come(*next_try_at),
    }
}

/// Whether an entry is failed or waiting: it holds back only its own item and what is below it.
fn stuck(entry: &QueueEntry) -> bool {
    match &entry.what {
        Queued::Content(write) => {
            matches!(write.state, PendingState::Failed | PendingState::Waiting)
        }
        Queued::Op { state, .. } => *state != EntryState::Ready,
    }
}

/// The places (`seq`) of the entries of `queue` that may be sent at `now`, in order.
///
/// `ancestors` gives, for each entry's node, the folders above it up to its library, as the
/// tree has them now. An entry is held back by an earlier entry (by `seq`) of the same item, of
/// any kind; by an earlier folder create above it; and, for a structure change, by an earlier
/// structure change that is ready (structure keeps its order, so a swap of two names works). A
/// content change is also held back by any folder create above it that is still queued,
/// whatever its place: a file staged first and moved later into a new folder waits for that
/// folder. A failed or waiting entry holds back only the entries of its own item and below it;
/// those are held too, and a held structure change keeps no other structure change waiting.
/// That "whatever its place" rule is for content only, on purpose: for structure changes it
/// would deadlock ("rename X" 3, "folder F" 5, "move X into F" 6 would each wait on the other).
///
/// Places are taken in the order they were given, not the order they were committed, and
/// they may have gaps: only their order counts here.
#[must_use]
pub fn runnable(
    queue: &[QueueEntry],
    ancestors: &HashMap<NodeId, Vec<NodeId>>,
    now: OffsetDateTime,
) -> Vec<i64> {
    let mut sorted: Vec<&QueueEntry> = queue.iter().collect();
    sorted.sort_by_key(|entry| entry.seq);
    let queued_folders: HashSet<NodeId> = sorted
        .iter()
        .filter(|entry| is_folder_op(entry))
        .map(|entry| entry.node)
        .collect();
    let none = Vec::new();
    // What a failed or waiting entry holds back, and what that holds back in turn: such an
    // entry is held, and a held structure change does not keep later ones waiting.
    let held = held_back(&sorted, stuck, |node, folder| {
        ancestors
            .get(&node)
            .is_some_and(|above| above.contains(&folder))
    });
    // What the entries before the one looked at hold back.
    let mut earlier_nodes: HashSet<NodeId> = HashSet::new();
    let mut earlier_folders: HashSet<NodeId> = HashSet::new();
    let mut ready_op_before = false;
    let mut out = Vec::new();
    for entry in sorted {
        let above = ancestors.get(&entry.node).unwrap_or(&none);
        let is_op = matches!(entry.what, Queued::Op { .. });
        let blocked = earlier_nodes.contains(&entry.node)
            || above.iter().any(|folder| earlier_folders.contains(folder))
            || (is_op && ready_op_before)
            || (!is_op && above.iter().any(|folder| queued_folders.contains(folder)));
        if !blocked && due(entry, now) {
            out.push(entry.seq);
        }
        let held = held.contains(&entry.seq);
        earlier_nodes.insert(entry.node);
        if is_folder_op(entry) {
            earlier_folders.insert(entry.node);
        }
        if !held
            && let Queued::Op {
                state: EntryState::Ready,
                ..
            } = entry.what
        {
            ready_op_before = true;
        }
    }
    out
}

/// The one notion of "depends on", for [`runnable`] and [`dependents`]: the places of the
/// entries of `sorted` (in queue order) held back by an earlier entry that `starts` a hold, or
/// by an earlier entry held in turn. An entry holds back the later entries of its own item and,
/// when it makes a folder, the later entries of every item below that folder (`below(node,
/// folder)`), transitively. A content change below such a folder is held whatever its place, as
/// [`runnable`] holds it behind any queued folder create above it (a file saved first and moved
/// later into the new folder), and then holds the later entries of its own item too.
fn held_back(
    sorted: &[&QueueEntry],
    starts: impl Fn(&QueueEntry) -> bool,
    below: impl Fn(NodeId, NodeId) -> bool,
) -> HashSet<i64> {
    // Content changes held whatever their place; grows until nothing more is found.
    let mut early: HashSet<i64> = HashSet::new();
    loop {
        let mut held_nodes: HashSet<NodeId> = HashSet::new();
        let mut held_folders: HashSet<NodeId> = HashSet::new();
        let mut out = HashSet::new();
        for entry in sorted {
            let held = early.contains(&entry.seq)
                || held_nodes.contains(&entry.node)
                || held_folders.iter().any(|folder| below(entry.node, *folder));
            if held {
                out.insert(entry.seq);
            }
            if held || starts(entry) {
                held_nodes.insert(entry.node);
                if is_folder_op(entry) {
                    held_folders.insert(entry.node);
                }
            }
        }
        let more: Vec<i64> = sorted
            .iter()
            .filter(|entry| {
                matches!(entry.what, Queued::Content(_))
                    && !out.contains(&entry.seq)
                    && !starts(entry)
                    && held_folders.iter().any(|folder| below(entry.node, *folder))
            })
            .map(|entry| entry.seq)
            .collect();
        if more.is_empty() {
            return out;
        }
        early.extend(more);
    }
}

/// The places (`seq`, in order) of the entries of `queue` that depend on the entry at `failed`:
/// the later entries of the same item and, when it makes a folder, every later entry of an item
/// below that folder (`below` gives, for each folder, the items below it), transitively. The
/// same rule by which [`runnable`] holds them back while it is failed or waiting.
#[must_use]
pub(crate) fn dependents(
    queue: &[QueueEntry],
    failed: i64,
    below: &HashMap<NodeId, HashSet<NodeId>>,
) -> Vec<i64> {
    let mut sorted: Vec<&QueueEntry> = queue.iter().collect();
    sorted.sort_by_key(|entry| entry.seq);
    let held = held_back(
        &sorted,
        |entry| entry.seq == failed,
        |node, folder| {
            below
                .get(&folder)
                .is_some_and(|inside| inside.contains(&node))
        },
    );
    sorted
        .iter()
        .map(|entry| entry.seq)
        .filter(|seq| held.contains(seq))
        .collect()
}

/// For each folder of `ancestors` (the folders above each node), the nodes below it.
fn below_of(ancestors: &HashMap<NodeId, Vec<NodeId>>) -> HashMap<NodeId, HashSet<NodeId>> {
    let mut below: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for (node, above) in ancestors {
        for folder in above {
            below.entry(*folder).or_default().insert(*node);
        }
    }
    below
}

/// What to make of a file found at the name a new file was sent to, when SharePoint answered
/// that the name is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adopt {
    /// It is the file sent, whose answer was lost: recorded as this file, nothing sent again.
    AsIs,
    /// ShareCraft's own app wrote it after the change was made, so it is this file, though its
    /// bytes are not the ones queued (SharePoint rewrote them, or an earlier save of the file
    /// was sent): recorded as this file, and the queued bytes are sent to it.
    SendAgain,
    /// Someone else's file: this one waits for a free name.
    No,
}

/// Whether the file `found` at a taken name (its size, QuickXorHash, the application id that
/// last changed it and when, in nanoseconds) is the file `queued` (its size and QuickXorHash),
/// for ShareCraft's app `our_app`, whose change was first staged at `since`.
///
/// `since` is the first staging, not the first attempt: it is at or before that attempt, so it
/// still finds a lost answer, and it also finds one whose entry took a newer save meanwhile.
#[must_use]
pub fn adopt(
    found: (u64, Option<&str>, Option<&str>, Option<i64>),
    queued: (u64, &str),
    our_app: &str,
    since: OffsetDateTime,
) -> Adopt {
    let (size, quick_xor, writer, modified_ns) = found;
    if size == queued.0 && quick_xor == Some(queued.1) {
        return Adopt::AsIs;
    }
    let since_ns = i64::try_from(since.unix_timestamp_nanos()).unwrap_or(i64::MAX);
    let ours = !our_app.is_empty() && writer.is_some_and(|app| app.eq_ignore_ascii_case(our_app));
    if ours && modified_ns.is_some_and(|at| at >= since_ns) {
        return Adopt::SendAgain;
    }
    Adopt::No
}

/// The connection of one library, as one turn of the worker uses it.
struct Connection {
    library: NodeId,
    graph: Arc<Graph>,
    drive: String,
    /// The connected folder's id; `None` for the whole library.
    folder: Option<String>,
    /// The library's top folder's id, once asked for.
    root: Option<String>,
    /// ShareCraft's app (client) id in this tenant.
    client_id: String,
}

/// What sending one entry came to.
enum Step {
    /// Sent, failed or set waiting.
    Acted,
    /// Nothing done; looked at again later.
    Untouched,
    /// The library cannot take changes now: the rest of its turn is left.
    Stop,
}

/// Sends the entries of every read-and-write SharePoint library that may go at `now` (see
/// [`runnable`]), one after another, up to [`WRITES_AT_ONCE`] per library. A library that is
/// away sends nothing until [`REPROBE_EVERY`] has passed since it went away or was last tried;
/// then the first entry that may go is tried, and when SharePoint takes it the library is back
/// and the rest flow. Answers how many entries were acted on: sent, failed or set waiting.
pub async fn send_due(state: &AppState, now: OffsetDateTime) -> usize {
    let libraries = match state.db().read_write_sharepoint_libraries().await {
        Ok(libraries) => libraries,
        Err(e) => {
            eprintln!("sharecraft-server: cannot list the SharePoint libraries to send: {e}");
            return 0;
        }
    };
    let mut acted = 0;
    for library in libraries {
        acted += send_library(state, library, now).await;
    }
    acted
}

async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    let db = state.db();
    // Away: tried again once its five minutes are up, with one entry.
    let mut probing = match db.away(library).await {
        Ok(None) => false,
        Ok(Some(away)) => {
            let every =
                time::Duration::seconds(i64::try_from(REPROBE_EVERY.as_secs()).unwrap_or(300));
            if away.checked_at.unwrap_or(away.since) + every > now {
                return 0;
            }
            if let Err(e) = db.note_away_checked(library, now).await {
                eprintln!("sharecraft-server: cannot record a try of an away library: {e}");
                return 0;
            }
            true
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot read whether a library is away: {e}");
            return 0;
        }
    };
    let mut connection: Option<Connection> = None;
    let mut acted = 0;
    let mut taken = 0;
    // A structure change sent may let the entries after it go: the queue is read again then,
    // within the turn's [`WRITES_AT_ONCE`].
    'turn: loop {
        let queue = match db.sharepoint_queue(library).await {
            Ok(queue) => queue,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
                break;
            }
        };
        if queue.is_empty() {
            break;
        }
        let ancestors = match ancestors_of(state, library, &queue).await {
            Ok(ancestors) => ancestors,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read where queued items are: {e}");
                break;
            }
        };
        let by_seq: HashMap<i64, &QueueEntry> =
            queue.iter().map(|entry| (entry.seq, entry)).collect();
        let mut again = false;
        for seq in runnable(&queue, &ancestors, now) {
            if taken >= WRITES_AT_ONCE {
                break 'turn;
            }
            let Some(entry) = by_seq.get(&seq) else {
                continue;
            };
            taken += 1;
            if connection.is_none() {
                match connect(state, library).await {
                    Some(found) => connection = Some(found),
                    None => break 'turn,
                }
            }
            let Some(conn) = connection.as_mut() else {
                break 'turn;
            };
            let op = matches!(entry.what, Queued::Op { .. });
            // Claimed while it is sent, so a discard never undoes it meanwhile; one withdrawn
            // since the queue was read is not sent. A delete is claimed by `send_delete`.
            let is_delete = matches!(
                entry.what,
                Queued::Op {
                    kind: OpKind::Delete,
                    ..
                }
            );
            let claim = if is_delete {
                None
            } else {
                match claim_entry(state, library, seq).await {
                    Some(claim) => Some(claim),
                    None => continue,
                }
            };
            let step = if op {
                send_op(state, conn, entry, now).await
            } else {
                send_content(state, conn, entry, now).await
            };
            drop(claim);
            // The try of an away library: SharePoint took it (or refused only that entry), so
            // the library is back and the rest flow; still away, the turn ends. An entry left
            // untouched (still being scanned, say) is no answer: the next one is tried.
            if probing {
                match step {
                    Step::Stop => break 'turn,
                    Step::Acted => {
                        probing = false;
                        back(state, library).await;
                    }
                    Step::Untouched => {}
                }
            }
            match step {
                Step::Acted => {
                    acted += 1;
                    if op {
                        again = true;
                        break;
                    }
                }
                Step::Untouched => {}
                Step::Stop => break 'turn,
            }
        }
        if !again {
            break;
        }
    }
    acted
}

/// The connection of `library`, or `None` (logged) when it cannot be had now: its entries stay.
async fn connect(state: &AppState, library: NodeId) -> Option<Connection> {
    let (tenant, graph, drive, folder) =
        match crate::sharepoint_switch::connection_of(state, library).await {
            Ok(found) => found,
            Err(_) => {
                eprintln!(
                    "sharecraft-server: the changes of SharePoint library {} wait: its connection \
                     cannot be used now",
                    library.0
                );
                return None;
            }
        };
    // Without it a taken name is only adopted by its bytes.
    let client_id = match state.db().graph_tenant(tenant).await {
        Ok(Some(record)) => record.client_id,
        Ok(None) => String::new(),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a Microsoft 365 tenant: {e}");
            String::new()
        }
    };
    Some(Connection {
        library,
        graph,
        drive,
        folder,
        root: None,
        client_id,
    })
}

/// The folders above each queued node, up to its library, as the tree has them now.
async fn ancestors_of(
    state: &AppState,
    library: NodeId,
    queue: &[QueueEntry],
) -> Result<HashMap<NodeId, Vec<NodeId>>, records::DbError> {
    let db = state.db();
    let mut parents: HashMap<NodeId, Option<NodeId>> = HashMap::new();
    let mut out: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    for entry in queue {
        if out.contains_key(&entry.node) {
            continue;
        }
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut at = entry.node;
        while at != library && seen.insert(at) {
            let parent = match parents.get(&at) {
                Some(parent) => *parent,
                None => {
                    let parent = db.node(at).await?.and_then(|node| node.parent);
                    parents.insert(at, parent);
                    parent
                }
            };
            let Some(parent) = parent else {
                break;
            };
            chain.push(parent);
            at = parent;
        }
        out.insert(entry.node, chain);
    }
    Ok(out)
}

/// The QuickXorHash of the file at `path`, read in pieces.
async fn quick_xor_of(path: &Path) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut hash = QuickXor::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).await.ok()?;
        if read == 0 {
            return Some(hash.finalize_base64());
        }
        hash.update(buffer.get(..read)?);
    }
}

/// Sends the content entry `entry` of `conn`'s library.
async fn send_content(
    state: &AppState,
    conn: &mut Connection,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    // Read again: a newer save takes a new place, and is looked at in its own turn.
    let row = match db.pending_write(entry.node).await {
        Ok(Some(row)) if row.seq == Some(seq) => row,
        Ok(_) => return Step::Untouched,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued change: {e}");
            return Step::Untouched;
        }
    };
    match db.availability(&row.blob.sha256).await {
        Ok(None) => {}
        Ok(Some(ScanState::Infected)) => {
            // Never sent; the quarantine keeps its own marks on the content.
            if let Err(e) = db.drop_entries(&[seq]).await {
                eprintln!("sharecraft-server: cannot withdraw an infected change: {e}");
            }
            return Step::Acted;
        }
        Ok(Some(ScanState::TooLarge)) => {
            fail(state, seq, SCAN_TOO_LARGE).await;
            return Step::Acted;
        }
        // Still being scanned: looked at again shortly.
        Ok(Some(_)) => {
            defer(state, &row, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot read the scan of a change: {e}");
            return Step::Untouched;
        }
    }
    let Some(held) = state.blobs().hold_stored(row.blob).await else {
        fail(state, seq, CONTENT_MISSING).await;
        return Step::Acted;
    };
    let path = state.blobs().store().path_of(&row.blob.sha256);
    let Some(quick_xor) = quick_xor_of(&path).await else {
        fail(state, seq, CONTENT_MISSING).await;
        return Step::Acted;
    };
    let body = UploadBody {
        path,
        size: row.blob.size,
        quick_xor,
    };
    let step = send_row(state, conn, &row, seq, &body, now).await;
    drop(held);
    step
}

/// Sends the bytes of `row` (the entry at `seq`): to its SharePoint item when it has one, read
/// afresh so a later save uses the id a create got; else as a new file in its folder.
async fn send_row(
    state: &AppState,
    conn: &mut Connection,
    row: &PendingWrite,
    seq: i64,
    body: &UploadBody,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let remote = match db.source_item_of(row.node).await {
        Ok(item) => item.and_then(|item| item.remote_id),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let recreate = match remote {
        Some(id) => match send_to_item(state, conn, row, seq, body, &id, now).await {
            Some(step) => return step,
            // Gone in SharePoint: an edit beats a delete, so the file is made again.
            None => true,
        },
        None => false,
    };
    if recreate && let Err(e) = db.clear_remote_ids(&[row.node]).await {
        eprintln!("sharecraft-server: cannot forget the SharePoint id of a file made again: {e}");
        return Step::Untouched;
    }
    let step = send_new(state, conn, row, seq, body, now).await;
    if recreate
        && db
            .source_item_of(row.node)
            .await
            .ok()
            .flatten()
            .is_some_and(|item| item.remote_id.is_some())
    {
        recreated(state, conn.library, row.node, true);
    }
    step
}

/// Records `sharepoint.recreated` on `node` of `library`, made again in SharePoint because it
/// was gone there while ShareCraft had a change for it (`file`: a file, else a folder).
fn recreated(state: &AppState, library: NodeId, node: NodeId, file: bool) {
    eprintln!("sharecraft-server: an item SharePoint no longer had was made again");
    state.events().emit(NewEvent {
        kind: "sharepoint.recreated",
        actor: None,
        subject: None,
        document: file.then_some(collab_core::ids::DocId(node.0)),
        node: Some(node),
        detail: serde_json::json!({ "library": library.0.to_string() }),
    });
}

/// Whether the library `library` shows items with permissions of their own; `None` when that
/// cannot be read now.
async fn shows_restricted(state: &AppState, library: NodeId) -> Option<bool> {
    match state.db().graph_state(library).await {
        Ok(found) => Some(found.is_some_and(|graph| graph.show_restricted)),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's settings: {e}");
            None
        }
    }
}

/// The item `id` as Graph has it now: `Ok(None)` when SharePoint no longer has it.
async fn item_now(
    conn: &Connection,
    id: &str,
) -> Result<Option<(GraphItem, Option<DownloadUrl>)>, GraphError> {
    match conn.graph.item(&conn.drive, id).await {
        Ok((item, _)) if item.deleted => Ok(None),
        Ok(found) => Ok(Some(found)),
        Err(GraphError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether `seen` is a version ShareCraft knows already: one it sent (its own write echoed
/// back) or kept as covered, by its size and modified time.
async fn known_version(state: &AppState, node: NodeId, seen: &GraphItem) -> bool {
    let Some(modified) = seen.mtime_ns else {
        return false;
    };
    match state.db().versions_of(node).await {
        Ok(versions) => versions.iter().any(|v| {
            matches!(v.reason, VersionReason::Sent | VersionReason::Covered)
                && v.size == seen.size
                && v.modified_ns == Some(modified)
        }),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read the versions of a SharePoint file: {e}");
            false
        }
    }
}

/// Sends the bytes of `row` (the entry at `seq`) to its SharePoint item `id`, as [`decide`]
/// says, read afresh just before: on the item's eTag, after the version it covers is kept when
/// SharePoint changed the file meanwhile; held when the file now has permissions of its own. A
/// `412` (changed between the read and the write) starts again once; a second waits 30 seconds.
/// `None` when the item is gone there: the caller makes it again.
async fn send_to_item(
    state: &AppState,
    conn: &Connection,
    row: &PendingWrite,
    seq: i64,
    body: &UploadBody,
    id: &str,
    now: OffsetDateTime,
) -> Option<Step> {
    let Some(show) = shows_restricted(state, row.library).await else {
        return Some(Step::Untouched);
    };
    let entry = Queued::Content(row.clone());
    for attempt in 0..2 {
        let (seen, url) = match item_now(conn, id).await {
            Ok(Some((seen, url))) => (Some(seen), url),
            Ok(None) => (None, None),
            Err(error) => return Some(failed(state, conn, row, seq, Some(id), &error, now).await),
        };
        let (if_match, cover) = match decide(&entry, seen.as_ref(), show) {
            Before::Send { if_match, cover } => (if_match, cover),
            Before::Hold(why) => {
                held_restricted(state, row.library, row.node, seq, &why).await;
                return Some(Step::Acted);
            }
            Before::Recreate | Before::Drop(_) => return None,
        };
        let seen = seen?;
        // Never written to an item ShareCraft may not show, also for a folder above it.
        match restricted_above(state, conn, &seen).await {
            Some(false) => {}
            Some(true) => {
                held_restricted(state, row.library, row.node, seq, RESTRICTED).await;
                return Some(Step::Acted);
            }
            None => return Some(Step::Untouched),
        }
        if cover {
            // These very bytes: ShareCraft's own write, whose answer was lost.
            let same = seen.size == body.size
                && seen.quick_xor.as_deref() == Some(body.quick_xor.as_str());
            if same && row.waiting.is_none() {
                let written = Written {
                    item: seen,
                    strict: None,
                    sent_hash_matched: Some(true),
                };
                return Some(record_sent(state, row, &written, false, now).await);
            }
            if !known_version(state, row.node, &seen).await {
                let kept = match &url {
                    Some(url) => {
                        crate::sharepoint_hold::keep_covered(
                            state,
                            &conn.graph,
                            row.library,
                            row.node,
                            &seen,
                            url,
                        )
                        .await
                    }
                    None => Err(crate::external::ExternalError::Failed),
                };
                if let Err(error) = kept {
                    return Some(not_kept(state, row, seq, error, now).await);
                }
            }
        }
        match conn
            .graph
            .put_content(&conn.drive, Target::Item(id), body, if_match.as_deref())
            .await
        {
            Ok(written) => return Some(record_sent(state, row, &written, false, now).await),
            // Changed (or gone) between the read and the write: once more from the top.
            Err(GraphError::Conflict | GraphError::NotFound) if attempt == 0 => {}
            // Gone between the second read and its write: made again, as when it was gone.
            Err(GraphError::NotFound) => return None,
            Err(GraphError::Conflict) => {
                defer(state, row, now + time::Duration::seconds(RETRY_SECONDS)).await;
                return Some(Step::Untouched);
            }
            Err(error) => return Some(failed(state, conn, row, seq, Some(id), &error, now).await),
        }
    }
    Some(Step::Untouched)
}

/// The version a write would cover could not be kept, for `error`: the write waits, for
/// SharePoint to be reachable again, or a little; a version SharePoint marked as malware is
/// never fetched, and the change fails for a person to decide.
async fn not_kept(
    state: &AppState,
    row: &PendingWrite,
    seq: i64,
    error: crate::external::ExternalError,
    now: OffsetDateTime,
) -> Step {
    use crate::external::ExternalError;
    match error {
        ExternalError::Offline => go_away(state, row.library, AwayReason::Unreachable, now).await,
        ExternalError::Flagged => {
            fail(state, seq, FLAGGED_COVERED).await;
            Step::Acted
        }
        _ => {
            eprintln!(
                "sharecraft-server: the SharePoint version a change covers could not be kept; \
                 the change waits"
            );
            defer(state, row, now + time::Duration::seconds(RETRY_SECONDS)).await;
            Step::Untouched
        }
    }
}

/// Whether a delete of `node`, or of a folder above it (deleted ones included), is queued in
/// `library`; `None` when that cannot be read now.
async fn delete_queued_above(state: &AppState, library: NodeId, node: NodeId) -> Option<bool> {
    let db = state.db();
    let queue = match db.sharepoint_queue(library).await {
        Ok(queue) => queue,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
            return None;
        }
    };
    let deleting: HashSet<NodeId> = queue
        .iter()
        .filter(|entry| {
            matches!(
                entry.what,
                Queued::Op {
                    kind: OpKind::Delete,
                    ..
                }
            )
        })
        .map(|entry| entry.node)
        .collect();
    let mut seen = HashSet::new();
    let mut at = node;
    while at != library && seen.insert(at) {
        if deleting.contains(&at) {
            return Some(true);
        }
        match db.node(at).await {
            Ok(Some(found)) => match found.parent {
                Some(parent) => at = parent,
                None => break,
            },
            Ok(None) => break,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a queued item: {e}");
                return None;
            }
        }
    }
    Some(false)
}

/// Sends the bytes of `row` (the entry at `seq`) as a new file, in its folder as it is now. A
/// folder SharePoint no longer has is made again first, with any folder above it gone too.
async fn send_new(
    state: &AppState,
    conn: &mut Connection,
    row: &PendingWrite,
    seq: i64,
    body: &UploadBody,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let node = match db.node(row.node).await {
        Ok(Some(node)) if !node.deleted => node,
        // A file SharePoint had, in ShareCraft's bin with its change still queued. When a delete
        // of it (or of a folder above it) is queued, a person deleted it here after the change:
        // the delete supersedes the change, which goes. Otherwise something else binned it (a
        // listing): the change is never withdrawn quietly; it fails, for a person to restore
        // the file or discard the change.
        Ok(Some(_)) if matches!(db.source_item_of(row.node).await, Ok(Some(_)) | Err(_)) => {
            match delete_queued_above(state, row.library, row.node).await {
                Some(true) => {
                    eprintln!(
                        "sharecraft-server: a change of a file deleted here was withdrawn; its \
                         delete is queued"
                    );
                    if let Err(e) = db.drop_entries(&[seq]).await {
                        eprintln!(
                            "sharecraft-server: cannot withdraw a change of a deleted file: {e}"
                        );
                        return Step::Untouched;
                    }
                }
                Some(false) => {
                    eprintln!(
                        "sharecraft-server: a change of a file in the bin was held, not sent"
                    );
                    fail(state, seq, IN_BIN).await;
                }
                None => return Step::Untouched,
            }
            return Step::Acted;
        }
        // A new file deleted in ShareCraft is never made in SharePoint: its change goes.
        Ok(Some(_)) => {
            eprintln!("sharecraft-server: a change of a deleted new file was withdrawn, not sent");
            if let Err(e) = db.drop_entries(&[seq]).await {
                eprintln!("sharecraft-server: cannot withdraw a change of a deleted file: {e}");
                return Step::Untouched;
            }
            return Step::Acted;
        }
        Ok(None) => return Step::Untouched,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let mut parent = match parent_id(state, conn, node.parent).await {
        Ok(Some(parent)) => parent,
        // Its folder is not in SharePoint yet: it waits for it.
        Ok(None) => {
            defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        Err(error) => return failed(state, conn, row, seq, None, &error, now).await,
    };
    for attempt in 0..2 {
        let target = Target::New {
            parent: &parent,
            name: &node.name,
        };
        match conn
            .graph
            .put_content(&conn.drive, target, body, None)
            .await
        {
            Ok(written) => return record_sent(state, row, &written, true, now).await,
            Err(GraphError::NameTaken) => {
                return taken(state, conn, row, seq, body, (&parent, &node.name), now).await;
            }
            // Its folder is gone in SharePoint: it is made again to hold the file.
            Err(GraphError::NotFound) if attempt == 0 => {
                match remake_folders(state, conn, node.parent, row.by).await {
                    Ok(Some(made)) => parent = made,
                    Ok(None) => {
                        defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
                        return Step::Untouched;
                    }
                    Err(error) => return failed(state, conn, row, seq, None, &error, now).await,
                }
            }
            Err(error) => return failed(state, conn, row, seq, None, &error, now).await,
        }
    }
    Step::Untouched
}

/// The SharePoint id of the folder `folder`, made again in SharePoint when it is gone there,
/// with every folder above it that is gone too, each in the one above it as ShareCraft has it
/// (`by` made the change that needs it). A name taken there by a folder is that folder; one
/// taken by a file is numbered `(2)` to `(20)`, and the folder renamed here to match. Records
/// `sharepoint.recreated` for each folder made again. `Ok(None)` when a folder on the way is
/// not in SharePoint and not gone from it either (its create is still queued).
async fn remake_folders(
    state: &AppState,
    conn: &mut Connection,
    folder: Option<NodeId>,
    by: UserId,
) -> Result<Option<String>, GraphError> {
    let db = state.db();
    let Some(folder) = folder else {
        return Ok(None);
    };
    // The folders from the one below the library down to `folder`.
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut at = folder;
    while at != conn.library && seen.insert(at) {
        chain.push(at);
        match db.node(at).await {
            Ok(Some(node)) => match node.parent {
                Some(parent) => at = parent,
                None => return Ok(None),
            },
            Ok(None) => return Ok(None),
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a folder to make again: {e}");
                return Ok(None);
            }
        }
    }
    chain.reverse();
    let Some(mut parent) = parent_id(state, conn, Some(conn.library)).await? else {
        return Ok(None);
    };
    for folder in chain {
        let (remote, node) = match (db.source_item_of(folder).await, db.node(folder).await) {
            (Ok(item), Ok(Some(node))) => (item.and_then(|item| item.remote_id), node),
            _ => return Ok(None),
        };
        let Some(remote) = remote else {
            return Ok(None);
        };
        match item_now(conn, &remote).await? {
            Some((item, _)) if item.kind == GraphKind::Folder => {
                parent = remote;
                continue;
            }
            Some(_) | None => {}
        }
        let made = make_folder_again(state, conn, &node, &parent, by).await?;
        if let Err(e) = db.set_remote_id(folder, &made).await {
            eprintln!("sharecraft-server: cannot record a folder made again: {e}");
            return Ok(None);
        }
        recreated(state, conn.library, folder, false);
        parent = made;
    }
    Ok(Some(parent))
}

/// Makes the folder `node` again in SharePoint, in `parent`: its id.
async fn make_folder_again(
    state: &AppState,
    conn: &Connection,
    node: &records::Node,
    parent: &str,
    by: UserId,
) -> Result<String, GraphError> {
    for n in 1..=LAST_NUMBER {
        let name = crate::sharepoint_write::nth_name(&node.name, true, n);
        match conn.graph.create_folder(&conn.drive, parent, &name).await {
            Ok(item) => {
                if n > 1 {
                    renamed_by_sharepoint(state, conn.library, node.id, by, &name).await;
                }
                return Ok(item.id);
            }
            Err(GraphError::NameTaken) if n == 1 => {
                if let Ok(found) = conn.graph.child(&conn.drive, parent, &name).await
                    && found.kind == GraphKind::Folder
                {
                    return Ok(found.id);
                }
            }
            Err(GraphError::NameTaken) => {}
            Err(error) => return Err(error),
        }
    }
    Err(GraphError::NameTaken)
}

/// Whether `seen` (an item as Graph answered just now) sits below a folder with permissions of
/// its own in SharePoint while the library does not show such items, by the library's last
/// listing (the item itself too) and by the folders above it now. The folders are read from the
/// listing where it has them, else from Graph. As the listing judges, a chain that cannot be
/// followed to the library's top folder counts as restricted. `None` when that cannot be read
/// now.
async fn restricted_above(state: &AppState, conn: &Connection, seen: &GraphItem) -> Option<bool> {
    let db = state.db();
    if shows_restricted(state, conn.library).await? {
        return Some(false);
    }
    if seen.own_permissions {
        return Some(true);
    }
    match db.graph_chain(conn.library, &seen.id).await {
        Ok(chain)
            if chain
                .iter()
                .any(|item| !item.is_root && item.own_permissions) =>
        {
            return Some(true);
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("sharecraft-server: cannot read where a SharePoint item is: {e}");
            return None;
        }
    }
    let mut steps: HashSet<String> = HashSet::new();
    let mut at = seen.parent_id.clone();
    loop {
        let Some(id) = at else {
            return Some(true);
        };
        // The connected folder: the listing hides everything when it is restricted.
        if conn.folder.as_deref() == Some(id.as_str()) {
            return Some(false);
        }
        if !steps.insert(id.clone()) || steps.len() > 500 {
            return Some(true);
        }
        let item = match db.graph_item(conn.library, &id).await {
            Ok(Some(item)) => item,
            Ok(None) => match item_now(conn, &id).await {
                Ok(Some((item, _))) => item,
                Ok(None) => return Some(true),
                Err(_) => return None,
            },
            Err(e) => {
                eprintln!("sharecraft-server: cannot read where a SharePoint item is: {e}");
                return None;
            }
        };
        if item.is_root {
            return Some(false);
        }
        if item.own_permissions {
            return Some(true);
        }
        at = item.parent_id;
    }
}

/// The change at `seq` of `node` in `library` is for an item now restricted in SharePoint: it
/// fails with `why`, for an owner to discard or save elsewhere, and `sharepoint.restricted` is
/// recorded.
async fn held_restricted(state: &AppState, library: NodeId, node: NodeId, seq: i64, why: &str) {
    fail(state, seq, why).await;
    eprintln!(
        "sharecraft-server: a change of an item with its own permissions in SharePoint was not \
         sent"
    );
    state.events().emit(NewEvent {
        kind: "sharepoint.restricted",
        actor: None,
        subject: None,
        document: Some(collab_core::ids::DocId(node.0)),
        node: Some(library),
        detail: serde_json::json!({ "node": node.0.to_string() }),
    });
}

/// The SharePoint id of the folder `parent`: the connected folder (or the library's top folder)
/// for the library itself, else the folder's recorded id; `None` for a folder SharePoint does
/// not have yet.
async fn parent_id(
    state: &AppState,
    conn: &mut Connection,
    parent: Option<NodeId>,
) -> Result<Option<String>, GraphError> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    if parent == conn.library {
        if let Some(folder) = &conn.folder {
            return Ok(Some(folder.clone()));
        }
        if let Some(root) = &conn.root {
            return Ok(Some(root.clone()));
        }
        let root = conn.graph.root(&conn.drive).await?.id;
        conn.root = Some(root.clone());
        return Ok(Some(root));
    }
    match state.db().source_item_of(parent).await {
        Ok(item) => Ok(item.and_then(|item| item.remote_id)),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item's folder: {e}");
            Ok(None)
        }
    }
}

/// A new file's name was taken in SharePoint: when what is there is this file (its answer was
/// lost, see [`adopt`]), it is adopted; otherwise ours goes out under the first free numbered name.
async fn taken(
    state: &AppState,
    conn: &Connection,
    row: &PendingWrite,
    seq: i64,
    body: &UploadBody,
    (parent, name): (&str, &str),
    now: OffsetDateTime,
) -> Step {
    let (item, writer) = match conn.graph.child_and_writer(&conn.drive, parent, name).await {
        Ok(found) => found,
        // Gone again meanwhile: the next turn makes it.
        Err(GraphError::NotFound) => return Step::Untouched,
        Err(error) => return failed(state, conn, row, seq, None, &error, now).await,
    };
    let found = (
        item.size,
        item.quick_xor.as_deref(),
        writer.as_deref(),
        item.mtime_ns,
    );
    let queued = (body.size, body.quick_xor.as_str());
    let mut adopted = adopt(found, queued, &conn.client_id, row.first_staged_at);
    // A file found as sent while the entry was noted waiting (a strict setting left it
    // unpublished, say) may still be a draft: it is written again, never taken as sent.
    if adopted == Adopt::AsIs && row.waiting.is_some() {
        adopted = Adopt::SendAgain;
    }
    match adopted {
        Adopt::AsIs => {
            let written = Written {
                item,
                strict: None,
                sent_hash_matched: Some(true),
            };
            record_sent(state, row, &written, true, now).await
        }
        Adopt::SendAgain => match conn
            .graph
            .put_content(&conn.drive, Target::Item(&item.id), body, None)
            .await
        {
            Ok(written) => record_sent(state, row, &written, true, now).await,
            Err(error) => failed(state, conn, row, seq, Some(&item.id), &error, now).await,
        },
        // Someone else's file: ours goes out under the first free numbered name, and takes
        // that name here too.
        Adopt::No => {
            for n in 2..=LAST_NUMBER {
                let numbered = numbered_name(name, n);
                let target = Target::New {
                    parent,
                    name: &numbered,
                };
                match conn
                    .graph
                    .put_content(&conn.drive, target, body, None)
                    .await
                {
                    Ok(written) => {
                        renamed_by_sharepoint(state, row.library, row.node, row.by, &numbered)
                            .await;
                        let Ok(Some(moved)) = state.db().pending_write(row.node).await else {
                            return Step::Untouched;
                        };
                        return record_sent(state, &moved, &written, true, now).await;
                    }
                    Err(GraphError::NameTaken) => {}
                    Err(error) => return failed(state, conn, row, seq, None, &error, now).await,
                }
            }
            fail(state, seq, ALL_NAMES_TAKEN).await;
            Step::Acted
        }
    }
}

/// Sends the structure change `entry` of `conn`'s library.
async fn send_op(
    state: &AppState,
    conn: &mut Connection,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let Queued::Op {
        kind,
        name,
        parent,
        old_name,
        old_parent,
        ..
    } = &entry.what
    else {
        return Step::Untouched;
    };
    match kind {
        OpKind::Folder => send_folder(state, conn, entry, now).await,
        OpKind::Rename => {
            // Only what changed is sent: a name not changed is not sent, nor a folder.
            let name = name.as_deref().filter(|n| Some(*n) != old_name.as_deref());
            let parent = parent.filter(|p| Some(*p) != *old_parent);
            send_rename(state, conn, entry, name, parent, now).await
        }
        OpKind::Delete => send_delete(state, conn, entry, now).await,
        // SharePoint never queues these (a restore queues new items, a purge nothing); one
        // found here waits for a person rather than being guessed at.
        OpKind::Restore | OpKind::Purge => {
            fail(state, entry.seq, "SharePoint cannot take this change.").await;
            Step::Acted
        }
    }
}

/// Removes the structure change at `seq`, sent or no longer needed.
async fn finish(state: &AppState, seq: i64) -> Step {
    match state.db().finish_op(seq).await {
        Ok(_) => Step::Acted,
        Err(e) => {
            eprintln!("sharecraft-server: cannot record a sent structure change: {e}");
            Step::Untouched
        }
    }
}

/// Makes the folder of `entry` in SharePoint, under its name and in its folder as they are now
/// (a rename or move made before it was sent is folded into it). A name taken there by a folder
/// ShareCraft's app made since the change (an answer lost) is that folder; one taken by anything
/// else is numbered `(2)` to `(20)`, and the folder renamed here to match.
async fn send_folder(
    state: &AppState,
    conn: &mut Connection,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let node = match db.node(entry.node).await {
        Ok(Some(node)) if !node.deleted => node,
        // Deleted meanwhile: there is nothing to make.
        Ok(_) => return finish(state, seq).await,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued folder: {e}");
            return Step::Untouched;
        }
    };
    let mut parent = match parent_id(state, conn, node.parent).await {
        Ok(Some(parent)) => parent,
        // Its folder's create is queued before it: it waits for it.
        Ok(None) if folder_coming(state, conn.library, node.parent, seq).await => {
            defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        // Its folder is not in SharePoint and nothing before it makes it: it can never go,
        // so it waits for a person instead of holding the queue back.
        Ok(None) => {
            fail(state, seq, NO_FOLDER).await;
            return Step::Acted;
        }
        Err(error) => return op_failed(state, conn, seq, None, &error, now).await,
    };
    let mut remade = false;
    let mut n = 1;
    while n <= LAST_NUMBER {
        let name = crate::sharepoint_write::nth_name(&node.name, true, n);
        match conn.graph.create_folder(&conn.drive, &parent, &name).await {
            Ok(item) => {
                if n > 1 {
                    renamed_by_sharepoint(state, conn.library, node.id, entry.by, &name).await;
                }
                return match db.finish_folder_op(seq, node.id, &item.id).await {
                    Ok(_) => Step::Acted,
                    Err(e) => {
                        eprintln!("sharecraft-server: cannot record a sent folder: {e}");
                        Step::Untouched
                    }
                };
            }
            Err(GraphError::NameTaken) if n == 1 => {
                if let Some(id) = own_folder(conn, &parent, &name, entry.made_at).await {
                    return match db.finish_folder_op(seq, node.id, &id).await {
                        Ok(_) => Step::Acted,
                        Err(e) => {
                            eprintln!("sharecraft-server: cannot record a sent folder: {e}");
                            Step::Untouched
                        }
                    };
                }
            }
            Err(GraphError::NameTaken) => {}
            // Its folder is gone in SharePoint: it is made again to hold this one (once).
            Err(GraphError::NotFound) if !remade => {
                remade = true;
                match remake_folders(state, conn, node.parent, entry.by).await {
                    Ok(Some(made)) => parent = made,
                    Ok(None) => {
                        defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
                        return Step::Untouched;
                    }
                    Err(error) => return op_failed(state, conn, seq, None, &error, now).await,
                }
                continue;
            }
            Err(error) => return op_failed(state, conn, seq, None, &error, now).await,
        }
        n += 1;
    }
    fail(state, seq, ALL_NAMES_TAKEN).await;
    Step::Acted
}

/// The id of the folder `name` in `parent` when ShareCraft's app made it at or after `since`:
/// a create whose answer was lost.
async fn own_folder(
    conn: &Connection,
    parent: &str,
    name: &str,
    since: OffsetDateTime,
) -> Option<String> {
    let (item, writer) = conn
        .graph
        .child_and_writer(&conn.drive, parent, name)
        .await
        .ok()?;
    let since_ns = i64::try_from(since.unix_timestamp_nanos()).unwrap_or(i64::MAX);
    let ours = !conn.client_id.is_empty()
        && writer.is_some_and(|app| app.eq_ignore_ascii_case(&conn.client_id));
    (item.kind == GraphKind::Folder && ours && item.mtime_ns.is_some_and(|at| at >= since_ns))
        .then_some(item.id)
}

/// Renames and/or moves the item of `entry` in SharePoint by its id, in one call (a folder
/// moves whole). A name taken there is numbered `(2)` to `(20)`, and the item renamed here to
/// match. An item SharePoint no longer has is not made again for a rename: the change is
/// dropped (`sharepoint.rename_dropped`).
async fn send_rename(
    state: &AppState,
    conn: &mut Connection,
    entry: &QueueEntry,
    name: Option<&str>,
    parent: Option<NodeId>,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let remote = match db.source_item_of(entry.node).await {
        Ok(item) => item.and_then(|item| item.remote_id),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let node = match db.node(entry.node).await {
        Ok(node) => node,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    // Not in SharePoint (its create reads where it is now), or gone: nothing to send.
    let (Some(remote), Some(node)) = (remote, node) else {
        return finish(state, seq).await;
    };
    let parent_remote = match parent {
        None => None,
        Some(parent) => match parent_id(state, conn, Some(parent)).await {
            Ok(Some(id)) => Some(id),
            // Its new folder's create is queued before it: it waits for it.
            Ok(None) if folder_coming(state, conn.library, Some(parent), seq).await => {
                defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
                return Step::Untouched;
            }
            // A move into a folder SharePoint will never have before it (deleted here, or
            // made again only after it): the item has moved on since, by a later change of
            // its own, so only its name is sent now. It never holds the queue back.
            Ok(None) => None,
            Err(error) => return op_failed(state, conn, seq, Some(&remote), &error, now).await,
        },
    };
    if name.is_none() && parent_remote.is_none() {
        return finish(state, seq).await;
    }
    let folder = node.kind == records::NodeKind::Folder;
    // As SharePoint has it now: gone there, the rename is dropped; restricted, it is held.
    let Some(show) = shows_restricted(state, conn.library).await else {
        return Step::Untouched;
    };
    let seen = match item_now(conn, &remote).await {
        Ok(found) => found.map(|(item, _)| item),
        Err(error) => return op_failed(state, conn, seq, Some(&remote), &error, now).await,
    };
    match decide(&entry.what, seen.as_ref(), show) {
        Before::Hold(why) => {
            held_restricted(state, conn.library, entry.node, seq, &why).await;
            return Step::Acted;
        }
        Before::Drop(_) | Before::Recreate => {
            rename_dropped(state, entry.node, folder);
            return finish(state, seq).await;
        }
        Before::Send { .. } => {}
    }
    if let Some(seen) = &seen {
        match restricted_above(state, conn, seen).await {
            Some(false) => {}
            Some(true) => {
                held_restricted(state, conn.library, entry.node, seq, RESTRICTED).await;
                return Step::Acted;
            }
            None => return Step::Untouched,
        }
    }
    let base = name.map_or_else(|| node.name.clone(), str::to_owned);
    for n in 1..=LAST_NUMBER {
        let tried = (n > 1).then(|| crate::sharepoint_write::nth_name(&base, folder, n));
        let sent_name = tried.as_deref().or(name);
        match conn
            .graph
            .update_item(
                &conn.drive,
                &remote,
                sent_name,
                parent_remote.as_deref(),
                None,
            )
            .await
        {
            Ok(_) => {
                if let Some(numbered) = &tried {
                    renamed_by_sharepoint(state, conn.library, entry.node, entry.by, numbered)
                        .await;
                }
                return finish(state, seq).await;
            }
            Err(GraphError::NameTaken) => {}
            // Deleted there since it was read.
            Err(GraphError::NotFound) => {
                rename_dropped(state, entry.node, folder);
                return finish(state, seq).await;
            }
            Err(error) => return op_failed(state, conn, seq, Some(&remote), &error, now).await,
        }
    }
    fail(state, seq, ALL_NAMES_TAKEN).await;
    Step::Acted
}

/// Logs and records [`RENAME_DROPPED`] on `node` (a folder when `folder`): its rename or move
/// was not sent, because SharePoint no longer has the item. Nothing is made again for a rename.
fn rename_dropped(state: &AppState, node: NodeId, folder: bool) {
    eprintln!("sharecraft-server: a rename of an item SharePoint no longer has was dropped");
    state.events().emit(NewEvent {
        kind: RENAME_DROPPED,
        actor: None,
        subject: None,
        document: (!folder).then_some(collab_core::ids::DocId(node.0)),
        node: Some(node),
        detail: serde_json::json!({ "node": node.0.to_string() }),
    });
}

/// Deletes the item of `entry` in SharePoint, into its recycle bin; one already gone is done.
/// The tracking row of an item purged meanwhile goes once its delete is sent.
async fn send_delete(
    state: &AppState,
    conn: &mut Connection,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let remote = match db.source_item_of(entry.node).await {
        Ok(item) => item.and_then(|item| item.remote_id),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    // As SharePoint has it now: an edit made there beats this delete; a restricted item is
    // never deleted. Judged before the claim, so a restore that drops it is not taken for one
    // being sent.
    if let Some(remote) = &remote {
        match judge_delete(state, conn, entry, remote).await {
            Ok(None) => {}
            Ok(Some(step)) => return step,
            Err(error) => return op_failed(state, conn, seq, Some(remote), &error, now).await,
        }
    }
    // Claimed while it is sent: a restore made meanwhile takes it as sent (see
    // [`delete_in_flight`]). One withdrawn before the claim is not sent.
    let Some(_claim) = claim_delete(state, conn.library, seq).await else {
        return Step::Untouched;
    };
    delete_gate(conn.library).await;
    if let Some(remote) = remote
        && let Err(error) = conn.graph.delete_item(&conn.drive, &remote, false).await
    {
        return op_failed(state, conn, seq, Some(&remote), &error, now).await;
    }
    let step = finish(state, seq).await;
    if let Err(e) = db.forget_purged_item(entry.node).await {
        eprintln!("sharecraft-server: cannot forget a purged item: {e}");
    }
    step
}

/// What the queued delete `entry` of the SharePoint item `remote` comes to before it is sent, by
/// [`decide`] on the item as Graph has it now: `None` to send it; held when the item now has
/// permissions of its own (or a folder above it has); dropped, the item restored here, when the
/// file was changed there since it was deleted here (not by ShareCraft's own write), or for a
/// folder, when any file below it was.
async fn judge_delete(
    state: &AppState,
    conn: &Connection,
    entry: &QueueEntry,
    remote: &str,
) -> Result<Option<Step>, GraphError> {
    let Some(show) = shows_restricted(state, conn.library).await else {
        return Ok(Some(Step::Untouched));
    };
    let seen = item_now(conn, remote).await?.map(|(item, _)| item);
    let edited = match decide(&entry.what, seen.as_ref(), show) {
        Before::Hold(why) => {
            held_restricted(state, conn.library, entry.node, entry.seq, &why).await;
            return Ok(Some(Step::Acted));
        }
        Before::Drop(_) => match &seen {
            Some(seen) => !known_version(state, entry.node, seen).await,
            None => false,
        },
        Before::Send { .. } | Before::Recreate => false,
    };
    let Some(seen) = seen else {
        return Ok(None);
    };
    match restricted_above(state, conn, &seen).await {
        Some(false) => {}
        Some(true) => {
            held_restricted(state, conn.library, entry.node, entry.seq, RESTRICTED).await;
            return Ok(Some(Step::Acted));
        }
        None => return Ok(Some(Step::Untouched)),
    }
    let edited = edited
        || (seen.kind == GraphKind::Folder
            && match changed_below(state, conn, entry.node).await? {
                Some(changed) => changed,
                // Not known now: nothing is deleted on a guess; looked at again later.
                None => return Ok(Some(Step::Untouched)),
            });
    if !edited {
        return Ok(None);
    }
    Ok(Some(drop_delete(state, conn, entry).await))
}

/// Whether a file deleted here with the folder `folder` changed in SharePoint since: its tag
/// there is not the one it had when it was deleted, and is not ShareCraft's own write. None
/// when what was deleted with it cannot be read now.
async fn changed_below(
    state: &AppState,
    conn: &Connection,
    folder: NodeId,
) -> Result<Option<bool>, GraphError> {
    let db = state.db();
    let members = match db.binned_with(folder).await {
        Ok(members) => members,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read what was deleted with a folder: {e}");
            return Ok(None);
        }
    };
    for member in members.into_iter().filter(|member| *member != folder) {
        let row = match db.source_item_of(member).await {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read what was deleted with a folder: {e}");
                return Ok(None);
            }
        };
        let (Some(remote), Some(tag)) = (row.remote_id, row.blob_sha) else {
            continue;
        };
        if let Some((item, _)) = item_now(conn, &remote).await?
            && item.kind == GraphKind::File
            && graph_tag(&item) != tag
            && !known_version(state, member, &item).await
        {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

/// The queued delete `entry` is dropped, because SharePoint changed what it would delete (an
/// edit beats a delete): the item is restored from ShareCraft's bin (as the person who deleted
/// it, else as the one who connected the library), and the listing then brings SharePoint's
/// version. Records [`DELETE_DROPPED`] on it. When it cannot be restored, the delete fails for a
/// person to look at; nothing is deleted in SharePoint.
async fn drop_delete(state: &AppState, conn: &Connection, entry: &QueueEntry) -> Step {
    let db = state.db();
    let mut actors = Vec::new();
    if let Ok(Some(user)) = db.user(entry.by).await {
        actors.push(user);
    }
    if let Ok(Some((config, _))) = db.source_of(conn.library).await
        && let Ok(Some(user)) = db.user(config.connected_by).await
    {
        actors.push(user);
    }
    let mut restored = None;
    for actor in actors.iter().filter(|user| !user.disabled) {
        match crate::sharepoint_write::restore(state, actor, entry.node).await {
            Ok(done) => {
                restored = Some(done);
                break;
            }
            Err(e) => eprintln!(
                "sharecraft-server: an item whose delete was dropped could not be restored: {e:?}"
            ),
        }
    }
    let Some(restored) = restored else {
        fail(state, entry.seq, NOT_RESTORED).await;
        return Step::Acted;
    };
    // Back under its own name, SharePoint still has it where it is: nothing to send for it.
    if restored.renamed.is_none() {
        match db.sharepoint_queue(conn.library).await {
            Ok(queue) => {
                let renames: Vec<i64> = queue
                    .iter()
                    .filter(|e| {
                        e.node == entry.node
                            && matches!(
                                e.what,
                                Queued::Op {
                                    kind: OpKind::Rename,
                                    ..
                                }
                            )
                    })
                    .map(|e| e.seq)
                    .collect();
                if let Err(e) = db.drop_entries(&renames).await {
                    eprintln!("sharecraft-server: a restored item's rename stays queued: {e}");
                }
            }
            Err(e) => eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}"),
        }
    }
    let document = match db.node(entry.node).await {
        Ok(Some(node)) if node.kind == records::NodeKind::Document => {
            Some(collab_core::ids::DocId(entry.node.0))
        }
        _ => None,
    };
    eprintln!("sharecraft-server: a delete of an item SharePoint changed meanwhile was dropped");
    state.events().emit(NewEvent {
        kind: DELETE_DROPPED,
        actor: None,
        subject: None,
        document,
        node: Some(entry.node),
        detail: serde_json::json!({ "library": conn.library.0.to_string() }),
    });
    Step::Acted
}

/// What a refused or failed send of the structure change at `seq` (of the item `remote` in
/// SharePoint, if it has one there) means for it, by [`disposition`]: as [`failed`] for a
/// content change, but one that may pass by itself stays ready, held back, so the structure
/// changes after it keep their order.
async fn op_failed(
    state: &AppState,
    conn: &Connection,
    seq: i64,
    remote: Option<&str>,
    error: &GraphError,
    now: OffsetDateTime,
) -> Step {
    match disposition(error) {
        Disposition::Away(reason) => go_away(state, conn.library, reason, now).await,
        Disposition::Wait(why) => {
            let why = checked_out_sentence(conn, remote).await.unwrap_or(why);
            wait(
                state,
                seq,
                &why,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
        Disposition::Numbered | Disposition::Conflict => {
            defer_op(state, seq, now + time::Duration::seconds(RETRY_SECONDS)).await;
            Step::Untouched
        }
        Disposition::Fail(why) => {
            fail(state, seq, &why).await;
            Step::Acted
        }
    }
}
/// The structure change at `seq` is held back until `until`, still ready.
async fn defer_op(state: &AppState, seq: i64, until: OffsetDateTime) {
    if let Err(e) = state.db().defer_op(seq, until).await {
        eprintln!("sharecraft-server: cannot hold a queued change back: {e}");
    }
}

/// The away reason a strict setting gives.
fn away_reason(setting: StrictSetting) -> AwayReason {
    match setting {
        StrictSetting::CheckOut => AwayReason::CheckOut,
        StrictSetting::Approval => AwayReason::Approval,
        StrictSetting::MinorVersions => AwayReason::MinorVersions,
        StrictSetting::RequiredColumns => AwayReason::RequiredColumns,
    }
}

/// Records that SharePoint took `row`'s bytes, as `written` answers (`new`: the file was made
/// by this write), under the library's source lock: the item gets the answer's tag (so a later
/// listing of this write is not taken for a change made outside), a new file its SharePoint id,
/// and the bytes become a `sent` version. When a newer save came meanwhile its entry stays,
/// based on what was sent.
///
/// A write that a strict setting of the library left unpublished is not recorded: the library
/// goes away for that setting, and the entry stays to be sent again when it is back.
async fn record_sent(
    state: &AppState,
    row: &PendingWrite,
    written: &Written,
    new: bool,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    if let Some(setting) = written.strict {
        // Noted on the entry, so a new file found at its name next time is written again (it
        // may be an unpublished draft), not adopted as sent.
        if let Some(seq) = row.seq
            && let Err(e) = db.note_waiting(seq, strict_sentence(setting)).await
        {
            eprintln!("sharecraft-server: cannot note why a change waits: {e}");
        }
        return go_away(state, row.library, away_reason(setting), now).await;
    }
    let Some(lock) = finish_lock(state, row.library).await else {
        // Sent but not recorded: the next attempt sends to the item again (a new one is found
        // at its name and adopted), never loses it.
        defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
        return Step::Untouched;
    };
    match db.pending_write(row.node).await {
        Ok(Some(current)) if current.first_staged_at == row.first_staged_at => {}
        Ok(_) => {
            eprintln!(
                "sharecraft-server: a change was withdrawn while it was being sent; the next \
                 listing finds what was sent"
            );
            return Step::Acted;
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a sent change again: {e}");
            return Step::Untouched;
        }
    }
    let item = &written.item;
    let tag = graph_tag(item);
    let modified = item
        .mtime_ns
        .and_then(|ns| OffsetDateTime::from_unix_timestamp_nanos(i128::from(ns)).ok())
        .unwrap_or(now);
    // A new file's id is recorded in the same step as the finish: never a finished item that
    // SharePoint knows by an id the records do not.
    let remote_id = new.then_some(item.id.as_str());
    if let Err(e) = db
        .finish_write_as(
            row.node,
            &row.blob.sha256,
            &tag,
            item.size,
            modified,
            remote_id,
        )
        .await
    {
        // Sent again next time: to the item, or found at its name and adopted.
        eprintln!("sharecraft-server: cannot record a sent change: {e}");
        return Step::Untouched;
    }
    let version = NewVersion {
        library: row.library,
        node: row.node,
        graph_version: None,
        label: None,
        size: item.size,
        modified_ns: item.mtime_ns,
        modified_by: None,
        by_user: Some(row.by),
        blob: Some(row.blob),
        reason: VersionReason::Sent,
        covered: false,
        now,
    };
    if let Err(e) = db.record_version(&version).await {
        eprintln!("sharecraft-server: cannot record a sent version: {e}");
    }
    drop(lock);
    Step::Acted
}

/// What a refused or failed send of the entry at `seq` (`row`, to the item `remote` in
/// SharePoint when it has one there) means for it, by [`disposition`].
async fn failed(
    state: &AppState,
    conn: &Connection,
    row: &PendingWrite,
    seq: i64,
    remote: Option<&str>,
    error: &GraphError,
    now: OffsetDateTime,
) -> Step {
    match disposition(error) {
        // The library cannot take changes now: the entry stays as it is, and its turn ends.
        Disposition::Away(reason) => go_away(state, row.library, reason, now).await,
        // The file is checked out or locked there: it waits, naming who has it, and the
        // others go.
        Disposition::Wait(why) => {
            let why = checked_out_sentence(conn, remote).await.unwrap_or(why);
            wait(
                state,
                seq,
                &why,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
        // A write to an item by its id is not refused for its name; one that is waits.
        Disposition::Numbered => {
            wait(
                state,
                seq,
                NAME_TAKEN,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
        // Only a write based on a tag is refused so; one changed twice while it was sent (see
        // `send_to_item`) is tried again later.
        Disposition::Conflict => {
            defer(state, row, now + time::Duration::seconds(RETRY_SECONDS)).await;
            Step::Untouched
        }
        // Will not pass by itself: a person retries or discards it.
        Disposition::Fail(why) => {
            fail(state, seq, &why).await;
            Step::Acted
        }
    }
}
/// The entry at `seq` failed with `why`: it stays until a person retries or discards it.
async fn fail(state: &AppState, seq: i64, why: &str) {
    if let Err(e) = state.db().fail_entry(seq, why).await {
        eprintln!("sharecraft-server: cannot record a failed change: {e}");
    }
}

/// The entry at `seq` cannot be sent now, for `why`; it is tried again at `until`.
async fn wait(state: &AppState, seq: i64, why: &str, until: OffsetDateTime) {
    if let Err(e) = state.db().wait_entry(seq, why, until).await {
        eprintln!("sharecraft-server: cannot record a waiting change: {e}");
    }
}

/// `row` is held back until `until`, with no attempt counted and nothing recorded against it.
async fn defer(state: &AppState, row: &PendingWrite, until: OffsetDateTime) {
    if let Err(e) = state
        .db()
        .defer_write(row.node, &row.blob.sha256, until)
        .await
    {
        eprintln!("sharecraft-server: cannot hold a queued change back: {e}");
    }
}

// ---- a person's Retry and Discard ------------------------------------------------------------

/// The entry of `node` a person's Retry or Discard is about: its first failed or waiting entry,
/// else its first; with the whole queue of `library`. `None` when nothing of it is queued.
async fn chosen_entry(
    state: &AppState,
    library: NodeId,
    node: NodeId,
) -> Result<Option<(Vec<QueueEntry>, QueueEntry)>, records::DbError> {
    let queue = state.db().sharepoint_queue(library).await?;
    let mut own = queue.iter().filter(|entry| entry.node == node);
    let chosen = own
        .clone()
        .find(|entry| stuck(entry))
        .or_else(|| own.next())
        .cloned();
    Ok(chosen.map(|entry| (queue, entry)))
}

/// Whether `actor` may retry or discard a change made by `by` in `library`: its author, or one
/// who may manage access to the library (an owner).
async fn may_resolve(
    state: &AppState,
    actor: &User,
    library: NodeId,
    by: UserId,
) -> Result<bool, records::DbError> {
    if by == actor.id {
        return Ok(true);
    }
    Ok(state
        .db()
        .effective_access(actor.id, library)
        .await?
        .is_some_and(|held| held.can_manage_access()))
}

/// The queued change of `node` in `library` that `actor` may retry or discard, with the whole
/// queue: `404` when the person cannot see the node (live, or in the bin) or nothing of it is
/// queued; `403` unless the person made the change or is an owner of the library.
async fn own_entry(
    state: &AppState,
    actor: &User,
    library: NodeId,
    node: NodeId,
) -> Result<(Vec<QueueEntry>, QueueEntry), ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let sees = match db
        .effective_access(actor.id, node)
        .await
        .map_err(unavailable)?
    {
        Some(_) => true,
        // A deleted item whose delete failed is in the bin.
        None => db
            .access_as_if_live(actor.id, node)
            .await
            .map_err(unavailable)?
            .is_some(),
    };
    if !sees {
        return Err(ApiError::NotFound);
    }
    let (queue, entry) = chosen_entry(state, library, node)
        .await
        .map_err(unavailable)?
        .ok_or(ApiError::NotFound)?;
    if !may_resolve(state, actor, library, entry.by)
        .await
        .map_err(unavailable)?
    {
        return Err(ApiError::Forbidden);
    }
    Ok((queue, entry))
}

/// What the file page offers for the queued changes of `node` in `library`: whether `actor`
/// may retry or discard them, and, when so, how many queued changes depend on the one a
/// Discard is about. `None` when nothing of it is queued.
pub(crate) async fn resolve_mark(
    state: &AppState,
    actor: &User,
    library: NodeId,
    node: NodeId,
) -> Result<Option<(bool, Option<u64>)>, records::DbError> {
    let Some((queue, entry)) = chosen_entry(state, library, node).await? else {
        return Ok(None);
    };
    if !may_resolve(state, actor, library, entry.by).await? {
        return Ok(Some((false, None)));
    }
    let below = below_of(&ancestors_of(state, library, &queue).await?);
    let count = dependents(&queue, entry.seq, &below).len();
    Ok(Some((true, Some(u64::try_from(count).unwrap_or(u64::MAX)))))
}

/// Retry: the queued changes of `node` in `library` are made due now (a failed one ready again,
/// its attempts counted from 0), and the worker is woken. What depends on them was never failed:
/// it goes once they have gone. For the change's author or an owner of the library: `404` when
/// nothing of it is queued (or the person cannot see it), `403` for anyone else.
pub(crate) async fn retry(
    state: &AppState,
    actor: &User,
    library: NodeId,
    node: NodeId,
) -> Result<(), ApiError> {
    own_entry(state, actor, library, node).await?;
    let found = state
        .db()
        .retry_entries(library, node, OffsetDateTime::now_utc())
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if !found {
        return Err(ApiError::NotFound);
    }
    state.writes().wake();
    Ok(())
}

/// Discard: withdraws the change of `node` in `library` (its first failed or waiting change)
/// and every queued change that depends on it ([`dependents`]), each undone in ShareCraft, newest
/// first: a new file's content deletes it, a changed file's content shows SharePoint's bytes
/// again, a folder create removes the folder, a rename or move puts it back, a delete restores
/// it from the bin. Nothing is sent to SharePoint. For the change's author or an owner of the
/// library (`404`, `403` as for [`retry`]). With dependents, `confirmed` must be their count,
/// else `409 discard_has_dependents {count}` and nothing changes. Records
/// `source.write_discarded {node, count}`; answers how many changes were discarded.
///
/// The whole discard runs under the library's source lock (`409 source_busy` after ten
/// seconds), and the queue is read, counted and judged again under it. Every change but a delete
/// is withdrawn first, while no entry can be claimed for sending (`409 source_busy` when one of
/// them is being sent now), and only a change actually withdrawn is undone: a newer save that
/// restamped a content change meanwhile stays, with its file (`404` when nothing was left to
/// discard). A delete is undone by a restore, which withdraws it itself; when a name was taken
/// meanwhile the restore may queue a rename to put the item where it now is (D135).
pub(crate) async fn discard(
    state: &AppState,
    actor: &User,
    library: NodeId,
    node: NodeId,
    confirmed: Option<u64>,
) -> Result<u64, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    // A first judgement, outside the lock: a wrong count is answered at once.
    let (queue, entry) = own_entry(state, actor, library, node).await?;
    let ancestors = ancestors_of(state, library, &queue)
        .await
        .map_err(unavailable)?;
    let count = dependents(&queue, entry.seq, &below_of(&ancestors)).len();
    let count = u64::try_from(count).unwrap_or(u64::MAX);
    if count > 0 && confirmed != Some(count) {
        return Err(ApiError::DiscardHasDependents(count));
    }
    gate(&RECOUNT_GATES, library).await;
    let lock = crate::source_write::lock_source(db, library).await?;
    // Read again under the lock: the queue may have changed since.
    let (queue, entry) = own_entry(state, actor, library, node).await?;
    let ancestors = ancestors_of(state, library, &queue)
        .await
        .map_err(unavailable)?;
    let mut seqs = dependents(&queue, entry.seq, &below_of(&ancestors));
    let count = u64::try_from(seqs.len()).unwrap_or(u64::MAX);
    if count > 0 && confirmed != Some(count) {
        return Err(ApiError::DiscardHasDependents(count));
    }
    seqs.push(entry.seq);
    seqs.sort_unstable_by(|a, b| b.cmp(a));
    let by_seq: HashMap<i64, &QueueEntry> = queue.iter().map(|e| (e.seq, e)).collect();
    let chosen: Vec<&QueueEntry> = seqs
        .iter()
        .filter_map(|seq| by_seq.get(seq).copied())
        .collect();
    let is_delete = |e: &QueueEntry| {
        matches!(
            e.what,
            Queued::Op {
                kind: OpKind::Delete,
                ..
            }
        )
    };
    // Every undo is judged before anything is withdrawn: a new file's delete, a folder's
    // removal, a rename's or move's way back (its rights and a free name).
    for e in &chosen {
        check_undo(state, actor, e).await?;
    }
    gate(&DISCARD_GATES, library).await;
    // Withdrawn while no entry can be claimed for sending; one being sent now is left alone.
    let deciding = DECIDING.lock().await;
    if chosen.iter().any(|e| delete_in_flight(library, e.seq)) {
        return Err(ApiError::SourceBusy);
    }
    let mut withdrawn: HashSet<i64> = HashSet::new();
    for e in chosen.iter().filter(|e| !is_delete(e)) {
        if db.drop_entries(&[e.seq]).await.map_err(unavailable)? > 0 {
            withdrawn.insert(e.seq);
        }
    }
    drop(deciding);
    let mut discarded = 0u64;
    let mut outcome = Ok(());
    let todo: Vec<&QueueEntry> = chosen
        .into_iter()
        .filter(|e| is_delete(e) || withdrawn.contains(&e.seq))
        .collect();
    for (at, e) in todo.iter().enumerate() {
        if let Err(error) = undo(state, actor, library, e).await {
            // What was withdrawn and not undone goes back to the queue as it was (a delete
            // was never withdrawn), so ShareCraft and the queue still agree.
            let rest = todo.get(at..).unwrap_or_default();
            for back in rest.iter().filter(|e| !is_delete(e)) {
                if let Err(e) = db.requeue(back).await {
                    eprintln!("sharecraft-server: a change that could not be undone was lost: {e}");
                }
            }
            state.writes().wake();
            let left = u64::try_from(rest.len()).unwrap_or(u64::MAX);
            outcome = Err(if discarded == 0 {
                error
            } else {
                ApiError::DiscardIncomplete {
                    undone: discarded,
                    left,
                }
            });
            break;
        }
        discarded += 1;
    }
    drop(lock);
    if discarded > 0 {
        let document = db
            .node(node)
            .await
            .map_err(unavailable)?
            .filter(|found| found.kind == records::NodeKind::Document)
            .map(|_| collab_core::ids::DocId(node.0));
        state.events().emit(NewEvent {
            kind: "source.write_discarded",
            actor: Some(actor.id),
            subject: None,
            document,
            node: Some(library),
            detail: serde_json::json!({ "node": node.0.to_string(), "count": discarded }),
        });
    }
    outcome?;
    if discarded == 0 {
        // A newer change replaced the one the person saw: there was nothing left to discard.
        return Err(ApiError::NotFound);
    }
    Ok(discarded)
}

/// Whether the undo of `entry` (see [`undo`]) can be done now by `actor`, changing nothing: a
/// new file's delete (`delete` on it), a folder's removal (`delete` on it), a rename's or move's
/// way back (its rights and a free name, `409 name_taken`). A changed file's content needs
/// nothing; a delete's restore judges itself and withdraws nothing when refused.
async fn check_undo(state: &AppState, actor: &User, entry: &QueueEntry) -> Result<(), ApiError> {
    let db = state.db();
    let node = entry.node;
    match &entry.what {
        Queued::Content(_) => {
            let tracked = db
                .source_item_of(node)
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .is_some();
            // A live room's next checkpoint would queue the discarded bytes again.
            if crate::sharepoint_live::live_room_open(state, collab_core::ids::DocId(node.0)) {
                return Err(ApiError::SharePointFileOpen);
            }
            if !tracked {
                let access = db
                    .effective_access(actor.id, node)
                    .await
                    .map_err(|e| ApiError::unavailable(&e))?
                    .ok_or(ApiError::NotFound)?;
                crate::tree::require(&access, records::Perms::DELETE)?;
            }
            Ok(())
        }
        Queued::Op {
            kind: OpKind::Folder,
            ..
        } => crate::sharepoint_write::check_take_back_folder(state, actor, node).await,
        Queued::Op {
            kind: OpKind::Delete,
            ..
        } => Ok(()),
        Queued::Op {
            old_name,
            old_parent,
            ..
        } => {
            crate::sharepoint_write::check_put_back(
                state,
                actor,
                node,
                old_name.as_deref(),
                *old_parent,
            )
            .await
        }
    }
}
/// Undoes the queued change `entry` of `library` in ShareCraft, under the library's source lock
/// the discard holds (see [`discard`]). Every change but a delete was withdrawn already; a
/// delete is withdrawn by its restore, and one whose item is no longer in the bin (purged) just
/// goes.
async fn undo(
    state: &AppState,
    actor: &User,
    library: NodeId,
    entry: &QueueEntry,
) -> Result<(), ApiError> {
    let db = state.db();
    let node = entry.node;
    match &entry.what {
        Queued::Op {
            kind: OpKind::Delete,
            ..
        } => match crate::sharepoint_write::restore_held(state, actor, node).await {
            Ok(_) | Err(ApiError::NotFound) => {
                db.drop_entries(&[entry.seq])
                    .await
                    .map_err(|e| ApiError::unavailable(&e))?;
                Ok(())
            }
            Err(e) => Err(e),
        },
        Queued::Op {
            kind: OpKind::Folder,
            ..
        } => crate::sharepoint_write::take_back_folder(state, actor, node).await,
        Queued::Op {
            old_name,
            old_parent,
            ..
        } => {
            crate::sharepoint_write::put_back(
                state,
                actor,
                library,
                node,
                old_name.as_deref(),
                *old_parent,
            )
            .await
        }
        // A changed file shows SharePoint's bytes again (its withdrawal gave it a fresh
        // revision), also in a live room's history so they stay; a new file goes.
        Queued::Content(_) => {
            let tracked = db
                .source_item_of(node)
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .is_some();
            if tracked {
                crate::sharepoint_live::after_discard(state, collab_core::ids::DocId(node.0)).await
            } else {
                crate::api::nodes::delete_one(state, actor, node).await
            }
        }
    }
}

/// Per library, a discard paused once it has judged the queue under the lock (tests only).
static DISCARD_GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses the next discard in `library` once it has read and counted the queue under the
/// library's source lock, before it withdraws anything (tests only). Answers the notice given
/// when it is reached and the one that lets it go.
pub fn hold_next_discard_for_tests(library: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    DISCARD_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

/// Per library, a discard paused once it has judged the count outside the lock, before it takes
/// the lock and judges it again (tests only).
static RECOUNT_GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses the next discard in `library` after its first count, before it takes the library's
/// source lock and counts again (tests only). Answers the notice given when it is reached and
/// the one that lets it go.
pub fn hold_next_recount_for_tests(library: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    RECOUNT_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

/// Waits at the gate of `library` in `gates`, if a test set one.
async fn gate(gates: &Mutex<HashMap<Uuid, Gate>>, library: NodeId) {
    let gate = gates
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn disposition_maps_every_answer() {
        let away = Disposition::Away;
        assert_eq!(
            disposition(&GraphError::Offline),
            away(AwayReason::Unreachable)
        );
        assert_eq!(
            disposition(&GraphError::Failed(SERVER_TROUBLE)),
            away(AwayReason::Unreachable)
        );
        assert_eq!(
            disposition(&GraphError::Throttled {
                retry_after: Duration::from_secs(120)
            }),
            away(AwayReason::Throttled)
        );
        assert_eq!(
            disposition(&GraphError::Unauthorized),
            away(AwayReason::SignIn)
        );
        assert_eq!(
            disposition(&GraphError::Forbidden),
            away(AwayReason::Forbidden)
        );
        assert_eq!(
            disposition(&GraphError::Locked),
            Disposition::Wait(LOCKED.to_owned())
        );
        assert_eq!(disposition(&GraphError::NameTaken), Disposition::Numbered);
        assert_eq!(disposition(&GraphError::Conflict), Disposition::Conflict);
        for error in [
            GraphError::BadName,
            GraphError::TooLarge,
            GraphError::NotFound,
            GraphError::Failed("SharePoint refused the request."),
            GraphError::Failed("The SharePoint library is out of space."),
        ] {
            assert_eq!(disposition(&error), Disposition::Fail(error.to_string()));
        }
    }

    fn node(n: u128) -> NodeId {
        NodeId(Uuid::from_u128(n))
    }

    fn entry(seq: i64, of: u128, what: Queued) -> QueueEntry {
        QueueEntry {
            seq,
            library: node(1000),
            node: node(of),
            by: collab_core::ids::UserId(Uuid::from_u128(7)),
            made_at: OffsetDateTime::UNIX_EPOCH,
            what,
        }
    }

    fn op(seq: i64, of: u128, kind: OpKind, state: EntryState) -> QueueEntry {
        entry(
            seq,
            of,
            Queued::Op {
                kind,
                name: None,
                parent: None,
                old_name: None,
                old_parent: None,
                base_tag: None,
                state,
                error: None,
                attempts: 0,
                next_try_at: None,
            },
        )
    }

    fn content(seq: i64, of: u128, state: PendingState) -> QueueEntry {
        entry(
            seq,
            of,
            Queued::Content(PendingWrite {
                node: node(of),
                library: node(1000),
                path: format!("file-{of}"),
                blob: revisions::BlobRef::of(b"bytes"),
                revision: "0".repeat(40),
                base_tag: None,
                by: collab_core::ids::UserId(Uuid::from_u128(7)),
                state,
                error: None,
                attempts: 0,
                next_try_at: None,
                flush: true,
                first_staged_at: OffsetDateTime::UNIX_EPOCH,
                staged_at: OffsetDateTime::UNIX_EPOCH,
                seq: Some(seq),
                waiting: None,
            }),
        )
    }

    #[test]
    fn dependents_rule() {
        use EntryState::{Failed, Ready};
        // A folder 10 whose create failed; 12 a folder in it, 11 and 13 files in them; 14 and
        // 15 outside; 20 a file whose save failed; 30 a folder whose rename failed, 31 in it.
        let queue = vec![
            content(1, 14, PendingState::Ready),
            op(2, 10, OpKind::Folder, Failed),
            content(3, 11, PendingState::Ready),
            op(4, 12, OpKind::Folder, Ready),
            content(5, 13, PendingState::Ready),
            op(6, 14, OpKind::Rename, Ready),
            op(7, 10, OpKind::Rename, Ready),
            content(8, 15, PendingState::Ready),
            content(9, 20, PendingState::Failed),
            op(10, 20, OpKind::Rename, Ready),
            content(11, 20, PendingState::Ready),
            op(12, 30, OpKind::Rename, Failed),
            content(13, 31, PendingState::Ready),
        ];
        let below: HashMap<NodeId, HashSet<NodeId>> = [
            (
                node(10),
                [node(11), node(12), node(13)].into_iter().collect(),
            ),
            (node(12), std::iter::once(node(13)).collect()),
            (node(30), std::iter::once(node(31)).collect()),
        ]
        .into_iter()
        .collect();
        // Later entries of the same item, and what is below a folder whose create failed.
        assert_eq!(dependents(&queue, 2, &below), [3, 4, 5, 7]);
        assert_eq!(dependents(&queue, 9, &below), [10, 11]);
        // A failed rename of a folder holds back only the folder's own later entries.
        assert_eq!(dependents(&queue, 12, &below), Vec::<i64>::new());
        // An entry with nothing after it, and a place not in the queue.
        assert_eq!(dependents(&queue, 8, &below), Vec::<i64>::new());
        assert_eq!(dependents(&queue, 99, &below), Vec::<i64>::new());
        // The same notion as `runnable`: what a stuck entry holds back is what depends on it.
        let ancestors: HashMap<NodeId, Vec<NodeId>> = [
            (node(11), vec![node(10)]),
            (node(12), vec![node(10)]),
            (node(13), vec![node(12), node(10)]),
            (node(31), vec![node(30)]),
        ]
        .into_iter()
        .collect();
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        assert_eq!(runnable(&queue, &ancestors, now), [1, 8, 13]);
        assert_eq!(below_of(&ancestors), below);
    }

    /// A file's save staged before the folder it was later moved into: `runnable` holds it back
    /// behind that folder's create whatever its place, so a failed create counts it as one of
    /// its dependents too.
    #[test]
    fn content_staged_before_its_folder_depends_on_it() {
        use EntryState::{Failed, Ready};
        // 16 a file saved first, then moved into 10, a folder whose create failed.
        let queue = vec![
            content(1, 16, PendingState::Ready),
            op(2, 10, OpKind::Folder, Failed),
            op(3, 16, OpKind::Rename, Ready),
            content(4, 17, PendingState::Ready),
        ];
        let ancestors: HashMap<NodeId, Vec<NodeId>> =
            std::iter::once((node(16), vec![node(10)])).collect();
        let below = below_of(&ancestors);
        assert_eq!(dependents(&queue, 2, &below), [1, 3]);
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        assert_eq!(runnable(&queue, &ancestors, now), [4]);
    }

    fn seen(tag_bytes: &str) -> GraphItem {
        GraphItem {
            id: "01ITEM".to_owned(),
            parent_id: Some("01ROOT".to_owned()),
            name: "a.txt".to_owned(),
            kind: GraphKind::File,
            size: 5,
            etag: Some("\"{01ITEM},3\"".to_owned()),
            quick_xor: Some(tag_bytes.to_owned()),
            mtime_ns: Some(1),
            is_root: false,
            deleted: false,
            own_permissions: false,
            flagged: false,
            checked_out_by: None,
            modified_by: None,
            web_url: None,
        }
    }

    fn with_base(mut entry: QueueEntry, base: Option<&str>) -> Queued {
        match &mut entry.what {
            Queued::Content(write) => write.base_tag = base.map(str::to_owned),
            Queued::Op { base_tag, .. } => *base_tag = base.map(str::to_owned),
        }
        entry.what
    }

    #[test]
    fn decide_table() {
        let etag = Some("\"{01ITEM},3\"".to_owned());
        let same = seen("HASH");
        let tag = graph_tag(&same);
        let content = with_base(content(1, 2, PendingState::Ready), Some(&tag));
        // Content, same tag: sent on its tag.
        assert_eq!(
            decide(&content, Some(&same), false),
            Before::Send {
                if_match: etag.clone(),
                cover: false
            }
        );
        // Content, edited there: sent on its new tag, after the covered version is kept.
        let edited = seen("OTHER");
        assert_eq!(
            decide(&content, Some(&edited), false),
            Before::Send {
                if_match: etag.clone(),
                cover: true
            }
        );
        // Content, renamed or moved there: sent by id, nothing to cover.
        let mut moved = seen("HASH");
        moved.name = "b.txt".to_owned();
        moved.parent_id = Some("01ELSEWHERE".to_owned());
        assert_eq!(
            decide(&content, Some(&moved), false),
            Before::Send {
                if_match: etag.clone(),
                cover: false
            }
        );
        // Content, gone: made again.
        assert_eq!(decide(&content, None, false), Before::Recreate);
        let mut deleted = seen("HASH");
        deleted.deleted = true;
        assert_eq!(decide(&content, Some(&deleted), false), Before::Recreate);
        // Content, given its own permissions and so hidden: held as failed.
        let mut restricted = seen("HASH");
        restricted.own_permissions = true;
        assert_eq!(
            decide(&content, Some(&restricted), false),
            Before::Hold(RESTRICTED.to_owned())
        );
        // ... unless the library shows restricted items.
        assert!(matches!(
            decide(&content, Some(&restricted), true),
            Before::Send { .. }
        ));
        // Delete, edited there: dropped.
        let delete = with_base(op(3, 2, OpKind::Delete, EntryState::Ready), Some(&tag));
        assert_eq!(
            decide(&delete, Some(&edited), false),
            Before::Drop(DELETE_DROPPED)
        );
        assert_eq!(
            decide(&delete, Some(&same), false),
            Before::Send {
                if_match: None,
                cover: false
            }
        );
        // A folder's delete has no tag of its own: the files below are looked at by the worker.
        let folder_delete = with_base(op(4, 3, OpKind::Delete, EntryState::Ready), None);
        let mut folder = seen("HASH");
        folder.kind = GraphKind::Folder;
        folder.quick_xor = None;
        assert!(matches!(
            decide(&folder_delete, Some(&folder), false),
            Before::Send { .. }
        ));
        // Deleted on both sides: nothing to drop, the delete is done.
        assert!(matches!(decide(&delete, None, false), Before::Send { .. }));
        assert_eq!(
            decide(&delete, Some(&restricted), false),
            Before::Hold(RESTRICTED.to_owned())
        );
        // Rename, renamed or moved there: ours on top, on no tag.
        let rename = with_base(op(5, 2, OpKind::Rename, EntryState::Ready), None);
        assert_eq!(
            decide(&rename, Some(&moved), false),
            Before::Send {
                if_match: None,
                cover: false
            }
        );
        // Rename, gone: dropped.
        assert_eq!(decide(&rename, None, false), Before::Drop(RENAME_DROPPED));
        assert_eq!(
            decide(&rename, Some(&restricted), false),
            Before::Hold(RESTRICTED.to_owned())
        );
        // A new file or folder in a folder that is gone: the folder is made again (the entry
        // has no item of its own yet).
        let new_folder = with_base(op(6, 7, OpKind::Folder, EntryState::Ready), None);
        assert_eq!(decide(&new_folder, None, false), Before::Recreate);
    }

    #[test]
    fn only_a_strict_setting_has_its_own_sentence() {
        let sentence = away_sentence(AwayReason::CheckOut).unwrap_or_default();
        assert!(sentence.starts_with("This library requires files to be checked out"));
        assert!(sentence.ends_with(STRICT_WAY_OUT));
        assert_eq!(away_sentence(AwayReason::Unreachable), None);
        assert_eq!(away_sentence(AwayReason::Forbidden), None);
    }
}
