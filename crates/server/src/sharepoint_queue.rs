//! The queue worker of read-and-write SharePoint libraries: it sends each library's changes to
//! SharePoint in the order they were made (design section 6).
//!
//! **What it sends.** A content change (a save, an upload) is a row of `source_writes` with a
//! place in the library's queue (`seq`). This module sends those; structure changes (rows of
//! `sharepoint_ops`) are left in the queue for their sender (Task 8), but they order the content
//! changes all the same (see [`runnable`]).
//!
//! **Nothing is lost.** An entry leaves the queue only once SharePoint has answered for it and
//! the answer is recorded, under the library's source lock, so a listing never sees the entry
//! gone without its recorded tag. A failure that may pass (SharePoint cannot be reached, asks
//! for a wait, refuses the sign-in) leaves the entry as it is, to be tried again; a failure that
//! will not pass by itself fails the entry, which then waits for a person. An answer that never
//! came is found again: a new file whose name is taken by what is, by its size and
//! QuickXorHash, the file sent is adopted as it, never made a second time (see [`adopt`]).
//!
//! **One at a time.** The write worker calls [`send_due`] after the S3 writes
//! (`source_write::start_writer`); each library's entries are sent one after another, up to
//! [`WRITES_AT_ONCE`] in one turn.
//!
//! No token, upload address or word of Graph's answer reaches a log or an entry's error: the
//! sentences are ShareCraft's own (those of [`GraphError`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use collab_core::ids::NodeId;
use records::{
    AwayReason, COALESCE, EntryState, NewVersion, PendingState, PendingWrite, QueueEntry, Queued,
    ScanState, VersionReason, graph_tag,
};
use time::OffsetDateTime;
use tokio::io::AsyncReadExt as _;

use crate::AppState;
use crate::graph::{Graph, GraphError, StrictSetting, Target, UploadBody, Written};
use crate::quickxor::QuickXor;
use crate::source_write::{WRITES_AT_ONCE, finish_lock};

/// How long an entry is held back when its content is still being scanned, or the library's
/// source lock could not be had to record what was sent.
const HELD_SECONDS: i64 = 5;
/// How long an entry waits when SharePoint could not be reached or refused the sign-in, or a
/// short wait it asked for: the library is looked at again then (away comes with Task 9).
const RETRY_SECONDS: i64 = 30;
/// How long an entry waits when its file is checked out or locked in SharePoint, or its name is
/// taken by a file that is not this one.
const WAITING_SECONDS: i64 = 300;

const CONTENT_MISSING: &str = "The content of this change is missing from this server.";
const SCAN_TOO_LARGE: &str =
    "The file is too large for the malware scanner, so it is not sent to SharePoint.";
const LOCKED: &str = "The file is checked out or locked in SharePoint. It is sent when it is free.";
const NAME_TAKEN: &str = "A file with this name is already in SharePoint. It is sent again later.";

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
        Queued::Op {
            state, next_try_at, ..
        } => *state == EntryState::Ready && come(*next_try_at),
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
/// folder. A failed or waiting entry holds back only the entries of its own item and below it.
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
        earlier_nodes.insert(entry.node);
        if is_folder_op(entry) {
            earlier_folders.insert(entry.node);
        }
        if let Queued::Op {
            state: EntryState::Ready,
            ..
        } = entry.what
        {
            ready_op_before = true;
        }
    }
    out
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
/// [`runnable`]), one after another, up to [`WRITES_AT_ONCE`] per library; a library that is
/// away is left until it is back. Answers how many entries were acted on: sent, failed or set
/// waiting. Structure changes are not sent here (Task 8).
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
    match db.away(library).await {
        Ok(None) => {}
        // Away: sent when it is back.
        Ok(Some(_)) => return 0,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read whether a library is away: {e}");
            return 0;
        }
    }
    let queue = match db.sharepoint_queue(library).await {
        Ok(queue) => queue,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a SharePoint library's queue: {e}");
            return 0;
        }
    };
    if queue.is_empty() {
        return 0;
    }
    let ancestors = match ancestors_of(state, library, &queue).await {
        Ok(ancestors) => ancestors,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read where queued items are: {e}");
            return 0;
        }
    };
    let by_seq: HashMap<i64, &QueueEntry> = queue.iter().map(|entry| (entry.seq, entry)).collect();
    let mut connection: Option<Connection> = None;
    let mut acted = 0;
    let mut taken = 0;
    for seq in runnable(&queue, &ancestors, now) {
        if taken >= WRITES_AT_ONCE {
            break;
        }
        let Some(entry) = by_seq.get(&seq) else {
            continue;
        };
        // Structure changes are sent by their own sender (Task 8).
        if !matches!(entry.what, Queued::Content(_)) {
            continue;
        }
        taken += 1;
        if connection.is_none() {
            match connect(state, library).await {
                Some(found) => connection = Some(found),
                None => return acted,
            }
        }
        let Some(conn) = connection.as_mut() else {
            return acted;
        };
        match send_content(state, conn, entry, now).await {
            Step::Acted => acted += 1,
            Step::Untouched => {}
            Step::Stop => break,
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
    if let Some(id) = remote {
        return match conn
            .graph
            .put_content(&conn.drive, Target::Item(&id), body, None)
            .await
        {
            Ok(written) => record_sent(state, row, &written, false, now).await,
            Err(error) => failed(state, row, seq, &error, now).await,
        };
    }
    let node = match db.node(row.node).await {
        Ok(Some(node)) => node,
        Ok(None) => return Step::Untouched,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let parent = match parent_id(state, conn, node.parent).await {
        Ok(Some(parent)) => parent,
        // Its folder is not in SharePoint yet: it waits for it.
        Ok(None) => {
            defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        Err(error) => return failed(state, row, seq, &error, now).await,
    };
    let target = Target::New {
        parent: &parent,
        name: &node.name,
    };
    match conn
        .graph
        .put_content(&conn.drive, target, body, None)
        .await
    {
        Ok(written) => record_sent(state, row, &written, true, now).await,
        Err(GraphError::NameTaken) => {
            taken(state, conn, row, seq, body, (&parent, &node.name), now).await
        }
        Err(error) => failed(state, row, seq, &error, now).await,
    }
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
/// lost, see [`adopt`]), it is adopted; otherwise the entry waits (Task 8 numbers the name).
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
        Err(error) => return failed(state, row, seq, &error, now).await,
    };
    let found = (
        item.size,
        item.quick_xor.as_deref(),
        writer.as_deref(),
        item.mtime_ns,
    );
    let queued = (body.size, body.quick_xor.as_str());
    match adopt(found, queued, &conn.client_id, row.first_staged_at) {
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
            Err(error) => failed(state, row, seq, &error, now).await,
        },
        Adopt::No => {
            wait(
                state,
                seq,
                NAME_TAKEN,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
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
        if let Err(e) = db.set_away(row.library, away_reason(setting), now).await {
            eprintln!("sharecraft-server: cannot record that a library is away: {e}");
        }
        return Step::Stop;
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

/// What a refused or failed send of the entry at `seq` (`row`) means for it.
async fn failed(
    state: &AppState,
    row: &PendingWrite,
    seq: i64,
    error: &GraphError,
    now: OffsetDateTime,
) -> Step {
    match error {
        // May pass by itself: the entry stays as it is, and the library's turn ends.
        GraphError::Offline | GraphError::Unauthorized | GraphError::Forbidden => {
            eprintln!(
                "sharecraft-server: the changes of SharePoint library {} wait: {error}",
                row.library.0
            );
            defer(state, row, now + time::Duration::seconds(RETRY_SECONDS)).await;
            Step::Stop
        }
        GraphError::Throttled { retry_after } => {
            eprintln!(
                "sharecraft-server: the changes of SharePoint library {} wait: {error}",
                row.library.0
            );
            let asked = i64::try_from(retry_after.as_secs()).unwrap_or(i64::MAX);
            let wait = asked.max(RETRY_SECONDS);
            defer(state, row, now + time::Duration::seconds(wait)).await;
            Step::Stop
        }
        // The file is checked out or locked there: it waits, and the others go.
        GraphError::Locked => {
            wait(
                state,
                seq,
                LOCKED,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
        GraphError::NameTaken => {
            wait(
                state,
                seq,
                NAME_TAKEN,
                now + time::Duration::seconds(WAITING_SECONDS),
            )
            .await;
            Step::Acted
        }
        // Only a write based on a tag is refused so, and none is here: tried again later.
        GraphError::Conflict | GraphError::Resync => {
            defer(state, row, now + time::Duration::seconds(RETRY_SECONDS)).await;
            Step::Untouched
        }
        // Will not pass by itself: a person retries or discards it.
        GraphError::NotFound
        | GraphError::BadName
        | GraphError::TooLarge
        | GraphError::Failed(_) => {
            fail(state, seq, &error.to_string()).await;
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
