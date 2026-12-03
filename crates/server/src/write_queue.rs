//! The ordered write queue every store that takes changes later shares: SharePoint, file shares
//! and GitHub (plans/2026-12-02-writeback-shared.html). What is not one store's own lives here:
//! which kinds queue ([`QueueKind`]), the ordering rule ([`runnable`], [`dependents`]), the
//! claims that keep a discard from undoing an entry being sent, the "away" gate and its re-probe
//! every [`REPROBE_EVERY`] (or at the store's own retry time, if later), [`go_away`] and
//! [`back`], and the per-entry loop ([`drive_entries`]) over an [`EntrySender`]. [`send_due`]
//! hands each read-and-write queued library to its kind's sender; a kind whose track is not
//! built yet ([`QueueKind::built`]) sends nothing.
//!
//! What each store's answers mean, and how one entry is sent, stay with the store:
//! `sharepoint_queue` (Graph), `share_queue` (a file share), `github_queue` (GitHub).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use collab_core::ids::NodeId;
use records::{
    AwayReason, COALESCE, EntryState, NewEvent, OpKind, PendingState, QueueEntry, Queued,
    SourceKind,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::source_write::{REPROBE_EVERY, WRITES_AT_ONCE};

/// A kind of library whose changes wait in the queue when it is read and write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueueKind {
    SharePoint,
    FileShare,
    GitHub,
}

/// What a queue records about a library or an entry, named per kind by [`QueueKind::event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEvent {
    /// The library went away.
    Away,
    /// The library is back.
    Back,
    /// ShareCraft's change went on top of a change made in the store, which is kept.
    Covered,
    /// An item gone from the store was made again for ShareCraft's change.
    Recreated,
    /// A delete was dropped: the store changed the file meanwhile.
    DeleteDropped,
    /// A rename or move was dropped: the store deleted the item meanwhile.
    RenameDropped,
}

/// Test override of [`QueueKind::built`] for the file-share and GitHub stubs, in that order.
static FORCE_BUILT: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

/// Makes `kind` count as built (or not) in this process, whatever its `BUILT` says. For tests of
/// what a built kind does before its track is merged; the process is shared, so a test that turns
/// a kind on holds a lock against the tests that need it off.
#[doc(hidden)]
pub fn set_built_for_tests(kind: QueueKind, built: bool) {
    match kind {
        QueueKind::SharePoint => {}
        QueueKind::FileShare => FORCE_BUILT[0].store(built, Ordering::Relaxed),
        QueueKind::GitHub => FORCE_BUILT[1].store(built, Ordering::Relaxed),
    }
}

impl QueueKind {
    /// The queue kind of a library connected to `kind`; `None` for a store that does not queue
    /// (S3 writes through its own worker).
    #[must_use]
    pub fn of(kind: SourceKind) -> Option<QueueKind> {
        match kind {
            SourceKind::SharePoint => Some(QueueKind::SharePoint),
            SourceKind::Share => Some(QueueKind::FileShare),
            SourceKind::Github => Some(QueueKind::GitHub),
            SourceKind::S3 => None,
        }
    }

    /// Whether this kind's write-back is built: until it is, a library of the kind stays
    /// read-only whatever its records say, and the queue sends nothing for it.
    #[must_use]
    pub fn built(self) -> bool {
        match self {
            QueueKind::SharePoint => true,
            QueueKind::FileShare => {
                crate::share_queue::BUILT || FORCE_BUILT[0].load(Ordering::Relaxed)
            }
            QueueKind::GitHub => {
                crate::github_queue::BUILT || FORCE_BUILT[1].load(Ordering::Relaxed)
            }
        }
    }

    /// Whether a read-and-write library of this kind holds every file on this server (the
    /// holder fetches them, and they are kept, not cached). GitHub's files are mirrored into
    /// the content store already.
    #[must_use]
    pub fn holds_files(self) -> bool {
        matches!(self, QueueKind::SharePoint | QueueKind::FileShare)
    }

    /// The name of `e` for this kind: `sharepoint.away`, `share.covered`,
    /// `github.delete_dropped` and so on.
    #[must_use]
    pub const fn event(self, e: QueueEvent) -> &'static str {
        match (self, e) {
            (QueueKind::SharePoint, QueueEvent::Away) => "sharepoint.away",
            (QueueKind::SharePoint, QueueEvent::Back) => "sharepoint.back",
            (QueueKind::SharePoint, QueueEvent::Covered) => "sharepoint.covered",
            (QueueKind::SharePoint, QueueEvent::Recreated) => "sharepoint.recreated",
            (QueueKind::SharePoint, QueueEvent::DeleteDropped) => "sharepoint.delete_dropped",
            (QueueKind::SharePoint, QueueEvent::RenameDropped) => "sharepoint.rename_dropped",
            (QueueKind::FileShare, QueueEvent::Away) => "share.away",
            (QueueKind::FileShare, QueueEvent::Back) => "share.back",
            (QueueKind::FileShare, QueueEvent::Covered) => "share.covered",
            (QueueKind::FileShare, QueueEvent::Recreated) => "share.recreated",
            (QueueKind::FileShare, QueueEvent::DeleteDropped) => "share.delete_dropped",
            (QueueKind::FileShare, QueueEvent::RenameDropped) => "share.rename_dropped",
            (QueueKind::GitHub, QueueEvent::Away) => "github.away",
            (QueueKind::GitHub, QueueEvent::Back) => "github.back",
            (QueueKind::GitHub, QueueEvent::Covered) => "github.covered",
            (QueueKind::GitHub, QueueEvent::Recreated) => "github.recreated",
            (QueueKind::GitHub, QueueEvent::DeleteDropped) => "github.delete_dropped",
            (QueueKind::GitHub, QueueEvent::RenameDropped) => "github.rename_dropped",
        }
    }

    /// How the pages name the store: "SharePoint", "the file share", "GitHub".
    #[must_use]
    pub const fn store_name(self) -> &'static str {
        match self {
            QueueKind::SharePoint => "SharePoint",
            QueueKind::FileShare => "the file share",
            QueueKind::GitHub => "GitHub",
        }
    }

    /// How a log line names a library of this kind.
    fn log_name(self) -> &'static str {
        match self {
            QueueKind::SharePoint => "SharePoint",
            QueueKind::FileShare => "File-share",
            QueueKind::GitHub => "GitHub",
        }
    }

    /// Whether a successful read of the store (a sync, a listing) brings a library of this
    /// kind back from `reason`: a read says the store can be reached and the sign-in works, but
    /// nothing of a refused write or a strict setting.
    ///
    /// - SharePoint: unreachable, throttled, sign-in (as before the queue was shared).
    /// - File share: unreachable, sign-in (D160, D161).
    /// - GitHub: unreachable, throttled (D182).
    #[must_use]
    pub fn back_after_read(self, reason: AwayReason) -> bool {
        match self {
            QueueKind::SharePoint => matches!(
                reason,
                AwayReason::Unreachable | AwayReason::Throttled | AwayReason::SignIn
            ),
            QueueKind::FileShare => {
                matches!(reason, AwayReason::Unreachable | AwayReason::SignIn)
            }
            QueueKind::GitHub => {
                matches!(reason, AwayReason::Unreachable | AwayReason::Throttled)
            }
        }
    }
}

/// What sending one entry came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Sent, failed or set waiting.
    Acted,
    /// Nothing done; looked at again later.
    Untouched,
    /// The library cannot take changes now: the rest of its turn is left.
    Stop,
}

/// What the away state lets a library's turn do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Away, and not due for a try: nothing is sent.
    Skip,
    /// Away and due: the try is recorded; one entry is tried, and if the store takes it the
    /// library is back.
    Probe,
    /// Not away.
    Normal,
}

/// [`REPROBE_EVERY`] as a time span.
fn reprobe_every() -> time::Duration {
    time::Duration::seconds(i64::try_from(REPROBE_EVERY.as_secs()).unwrap_or(300))
}

/// What the away state of `library` lets its turn at `now` do. An away library is tried again
/// once [`REPROBE_EVERY`] has passed since it went away or was last tried, and never before
/// the store's own retry time (`away_until`); the try is recorded here.
pub(crate) async fn away_gate(state: &AppState, library: NodeId, now: OffsetDateTime) -> Gate {
    let db = state.db();
    match db.away(library).await {
        Ok(None) => Gate::Normal,
        Ok(Some(away)) => {
            let reprobe = away.checked_at.unwrap_or(away.since) + reprobe_every();
            let due = away.until.map_or(reprobe, |until| reprobe.max(until));
            if due > now {
                return Gate::Skip;
            }
            if let Err(e) = db.note_away_checked(library, now).await {
                eprintln!("sharecraft-server: cannot record a try of an away library: {e}");
                return Gate::Skip;
            }
            Gate::Probe
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot read whether a library is away: {e}");
            Gate::Skip
        }
    }
}

/// Takes `library`, of `kind`, away for `reason` at `now`, with the store's own retry time
/// `until` if it gave one (a library away already keeps its start and takes the new reason and
/// time); logs and records `{kind}.away` when it went away just now. Its turn ends.
pub(crate) async fn go_away(
    state: &AppState,
    library: NodeId,
    kind: QueueKind,
    reason: AwayReason,
    until: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Step {
    match state.db().set_away_until(library, reason, now, until).await {
        Ok(true) => {
            eprintln!(
                "sharecraft-server: {} library {} is away ({}); its changes wait",
                kind.log_name(),
                library.0,
                reason.as_str()
            );
            state.events().emit(NewEvent {
                kind: kind.event(QueueEvent::Away),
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

/// Brings `library`, of `kind`, back from away: logs and records `{kind}.back`, and wakes the
/// write worker (and the holder, for a kind that holds its files) so its changes flow at once.
/// Nothing when it was not away.
pub(crate) async fn back(state: &AppState, library: NodeId, kind: QueueKind) {
    match state.db().clear_away(library).await {
        Ok(true) => {
            eprintln!(
                "sharecraft-server: {} library {} is back; its changes are sent",
                kind.log_name(),
                library.0
            );
            state.events().emit(NewEvent {
                kind: kind.event(QueueEvent::Back),
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: serde_json::json!({}),
            });
            state.writes().wake();
            if kind.holds_files() {
                state.holder().wake(library);
            }
        }
        Ok(false) => {}
        Err(e) => eprintln!("sharecraft-server: cannot record that a library is back: {e}"),
    }
}

/// A read of `library`'s store (a sync, a listing) went through: a library away for a reason a
/// read settles ([`QueueKind::back_after_read`]) is back at once. One away for another reason is
/// not: a read says nothing of it, so it waits for its next try.
pub(crate) async fn back_after_read(state: &AppState, library: NodeId, kind: QueueKind) {
    match state.db().away(library).await {
        Ok(Some(away)) if kind.back_after_read(away.reason) => back(state, library, kind).await,
        Ok(_) => {}
        Err(e) => eprintln!("sharecraft-server: cannot read whether a library is away: {e}"),
    }
}

/// Held while a delete is claimed for sending and while a restore decides what the store still
/// has: the two never interleave (see [`claim_delete`]).
static DECIDING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
/// The entries being sent now, by library and place in its queue.
static IN_FLIGHT: LazyLock<Mutex<HashSet<(Uuid, i64)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// An entry claimed for sending; the claim ends when it is dropped.
pub(crate) struct Claim(Uuid, i64);

impl Drop for Claim {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(self.0, self.1));
    }
}

fn claim(library: NodeId, seq: i64) -> Claim {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((library.0, seq));
    Claim(library.0, seq)
}

/// Claims the delete at `seq` of `library` for sending, if it is still in the library's queue.
/// A sender claims its deletes itself (a restore takes a delete in flight as sent).
pub(crate) async fn claim_delete(state: &AppState, library: NodeId, seq: i64) -> Option<Claim> {
    let _deciding = DECIDING.lock().await;
    let queued = match state.db().write_queue(library).await {
        Ok(queue) => queue.iter().any(|entry| entry.seq == seq),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's write queue: {e}");
            false
        }
    };
    queued.then(|| claim(library, seq))
}

/// Claims the entry at `seq` of `library` (not a delete: see [`claim_delete`]) for sending, if
/// it is still queued: a discard deciding meanwhile either withdrew it first, or sees it in
/// flight and does not touch it.
pub(crate) async fn claim_entry(state: &AppState, library: NodeId, seq: i64) -> Option<Claim> {
    let _deciding = DECIDING.lock().await;
    match state.db().entry_queued(seq).await {
        Ok(true) => Some(claim(library, seq)),
        Ok(false) => None,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's write queue: {e}");
            None
        }
    }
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

/// Whether a queue entry is a structure change that makes a folder.
pub(crate) fn is_folder_op(entry: &QueueEntry) -> bool {
    matches!(
        entry.what,
        Queued::Op {
            kind: OpKind::Folder,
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
pub(crate) fn stuck(entry: &QueueEntry) -> bool {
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
pub(crate) fn below_of(
    ancestors: &HashMap<NodeId, Vec<NodeId>>,
) -> HashMap<NodeId, HashSet<NodeId>> {
    let mut below: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for (node, above) in ancestors {
        for folder in above {
            below.entry(*folder).or_default().insert(*node);
        }
    }
    below
}

/// The folders above each queued node, up to its library, as the tree has them now.
pub(crate) async fn ancestors_of(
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

/// How one store sends the entries of one library, one at a time, for [`drive_entries`].
pub(crate) trait EntrySender: Sized + Send {
    /// The connection of `library` for one turn, or `None` (logged) when it cannot be had now:
    /// its entries stay.
    fn connect(state: &AppState, library: NodeId) -> impl Future<Output = Option<Self>> + Send;

    /// Sends `entry` (content or structure) at `now`. A delete is claimed by the sender
    /// ([`claim_delete`]); every other entry comes here claimed.
    fn send(
        &mut self,
        state: &AppState,
        entry: &QueueEntry,
        now: OffsetDateTime,
    ) -> impl Future<Output = Step> + Send;
}

/// Sends the entries of `library`, of `kind`, that may go at `now` (see [`runnable`]), one
/// after another through `S`, up to [`WRITES_AT_ONCE`]. A library that is away sends nothing
/// until [`away_gate`] lets it try; then the first entry that may go is tried, and when the
/// store takes it (or refuses only that entry) the library is back and the rest flow. Answers
/// how many entries were acted on: sent, failed or set waiting.
pub(crate) async fn drive_entries<S: EntrySender>(
    state: &AppState,
    library: NodeId,
    kind: QueueKind,
    now: OffsetDateTime,
) -> usize {
    let db = state.db();
    let mut probing = match away_gate(state, library, now).await {
        Gate::Skip => return 0,
        Gate::Probe => true,
        Gate::Normal => false,
    };
    let mut sender: Option<S> = None;
    let mut acted = 0;
    let mut taken = 0;
    // A structure change sent may let the entries after it go: the queue is read again then,
    // within the turn's [`WRITES_AT_ONCE`].
    'turn: loop {
        let queue = match db.write_queue(library).await {
            Ok(queue) => queue,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a library's write queue: {e}");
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
            if sender.is_none() {
                match S::connect(state, library).await {
                    Some(found) => sender = Some(found),
                    None => break 'turn,
                }
            }
            let Some(conn) = sender.as_mut() else {
                break 'turn;
            };
            let op = matches!(entry.what, Queued::Op { .. });
            // Claimed while it is sent, so a discard never undoes it meanwhile; one withdrawn
            // since the queue was read is not sent. A delete is claimed by its sender.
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
            let step = conn.send(state, entry, now).await;
            drop(claim);
            // The try of an away library: the store took it (or refused only that entry), so
            // the library is back and the rest flow; still away, the turn ends. An entry left
            // untouched (still being scanned, say) is no answer: the next one is tried.
            if probing {
                match step {
                    Step::Stop => break 'turn,
                    Step::Acted => {
                        probing = false;
                        back(state, library, kind).await;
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

/// Sends the entries of every read-and-write queued library that may go at `now`, each through
/// its kind's sender: SharePoint through [`drive_entries`], a file share and GitHub through
/// their own modules. A kind not built yet sends nothing. Answers how many entries were acted
/// on: sent, failed or set waiting. A closed live room's checkpoints that its last stage could
/// not queue are queued first (`sharepoint_live::retry_unstaged`).
pub async fn send_due(state: &AppState, now: OffsetDateTime) -> usize {
    // A closed live room's checkpoints its last stage could not queue are queued first.
    crate::sharepoint_live::retry_unstaged(state).await;
    let libraries = match state.db().read_write_queued_libraries().await {
        Ok(libraries) => libraries,
        Err(e) => {
            eprintln!("sharecraft-server: cannot list the queued libraries to send: {e}");
            return 0;
        }
    };
    let mut acted = 0;
    for (library, source) in libraries {
        let Some(kind) = QueueKind::of(source) else {
            continue;
        };
        if !kind.built() {
            continue;
        }
        acted += match kind {
            QueueKind::SharePoint => {
                drive_entries::<crate::sharepoint_queue::SharePointSender>(
                    state, library, kind, now,
                )
                .await
            }
            QueueKind::FileShare => crate::share_queue::send_library(state, library, now).await,
            QueueKind::GitHub => crate::github_queue::send_library(state, library, now).await,
        };
    }
    acted
}

/// A queued kind's own rules on a change that puts an item at `path` (library-relative) under
/// `name`, after ShareCraft's own: called by the folder create, the rename or move, the stage
/// and the copy into a library of that kind. SharePoint judges its names when the change is
/// sent.
///
/// # Errors
/// The kind's refusal.
pub(crate) async fn check_change(
    state: &AppState,
    kind: QueueKind,
    library: NodeId,
    path: &str,
    name: &str,
    folder: bool,
) -> Result<(), crate::api::ApiError> {
    match kind {
        QueueKind::SharePoint => Ok(()),
        QueueKind::FileShare => {
            crate::share_queue::check_change(state, library, path, name, folder).await
        }
        QueueKind::GitHub => {
            crate::github_queue::check_change(state, library, path, name, folder).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_of_sources() {
        assert_eq!(QueueKind::of(SourceKind::S3), None);
        assert_eq!(
            QueueKind::of(SourceKind::SharePoint),
            Some(QueueKind::SharePoint)
        );
        assert_eq!(QueueKind::of(SourceKind::Share), Some(QueueKind::FileShare));
        assert_eq!(QueueKind::of(SourceKind::Github), Some(QueueKind::GitHub));
        assert!(QueueKind::SharePoint.holds_files());
        assert!(QueueKind::FileShare.holds_files());
        assert!(!QueueKind::GitHub.holds_files());
        assert_eq!(QueueKind::SharePoint.store_name(), "SharePoint");
        assert_eq!(QueueKind::FileShare.store_name(), "the file share");
        assert_eq!(QueueKind::GitHub.store_name(), "GitHub");
    }

    #[test]
    fn event_names() {
        assert_eq!(
            QueueKind::SharePoint.event(QueueEvent::Away),
            "sharepoint.away"
        );
        assert_eq!(
            QueueKind::FileShare.event(QueueEvent::Covered),
            "share.covered"
        );
        assert_eq!(
            QueueKind::GitHub.event(QueueEvent::DeleteDropped),
            "github.delete_dropped"
        );
        // Every name is the kind's prefix, a dot, and the event's word.
        for (kind, prefix) in [
            (QueueKind::SharePoint, "sharepoint"),
            (QueueKind::FileShare, "share"),
            (QueueKind::GitHub, "github"),
        ] {
            for (event, word) in [
                (QueueEvent::Away, "away"),
                (QueueEvent::Back, "back"),
                (QueueEvent::Covered, "covered"),
                (QueueEvent::Recreated, "recreated"),
                (QueueEvent::DeleteDropped, "delete_dropped"),
                (QueueEvent::RenameDropped, "rename_dropped"),
            ] {
                assert_eq!(kind.event(event), format!("{prefix}.{word}"));
            }
        }
    }

    #[test]
    fn back_after_read_table() {
        use AwayReason::*;
        let all = [
            Unreachable,
            Throttled,
            SignIn,
            Forbidden,
            CheckOut,
            Approval,
            MinorVersions,
            RequiredColumns,
            Full,
            Gone,
            Protected,
        ];
        let table = [
            (QueueKind::SharePoint, vec![Unreachable, Throttled, SignIn]),
            (QueueKind::FileShare, vec![Unreachable, SignIn]),
            (QueueKind::GitHub, vec![Unreachable, Throttled]),
        ];
        for (kind, back) in table {
            for reason in all {
                assert_eq!(
                    kind.back_after_read(reason),
                    back.contains(&reason),
                    "{kind:?} {reason:?}"
                );
            }
        }
        assert!(!QueueKind::GitHub.back_after_read(SignIn));
        assert!(!QueueKind::FileShare.back_after_read(Forbidden));
    }

    /// Each track's own module says whether it is built (and tests that it is not yet, in
    /// `share_queue` and `github_queue`, so the track that flips it owns the test); the kind
    /// follows it.
    #[test]
    fn stubs_are_not_built() {
        assert!(QueueKind::SharePoint.built());
        assert_eq!(QueueKind::FileShare.built(), crate::share_queue::BUILT);
        assert_eq!(QueueKind::GitHub.built(), crate::github_queue::BUILT);
    }
}
