//! The file-share queue's sender (D153 to D169): turns each queue entry of a read-and-write
//! file-share library into steps on the share, through `share_write`, the only module that
//! changes a share. Owned by the file-share track (Plan 1).
//!
//! **Names.** `source_items.remote_id` is an item's path on the share (`None`: not there yet);
//! `repository_path` is ShareCraft's own path, which moves at once. An entry is sent to the
//! item's `remote_id`, or for a new item to its folder's `remote_id` and its name, and the path
//! it lands at is recorded afterwards, under the library's source lock, with the size and time
//! the share answered (as the tag), so the next listing sees no change.
//!
//! **Faults.** What each refusal means is decided in one place, [`share_disposition`]: a share
//! that cannot be reached, is full, gone, or refuses the sign-in takes the library away; a file
//! open in another program holds back only its own entries; a name taken there is numbered
//! `(2)` to `(20)`, here too.
//!
//! **A restart.** An entry whose step was made but not recorded is adopted when its effect is
//! there already (the target holds the entry's bytes; the folder is there; the old path is gone
//! and the new one there; the item is gone): nothing is written twice.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::{LazyLock, Mutex};

use collab_core::ids::{DocId, NodeId};
use records::{
    AwayReason, NewEvent, NewVersion, NodeKind, OpKind, PendingWrite, QueueEntry, Queued,
    ScanState, User, VersionReason, external_tag, external_tag_parts,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::history::HistoryRow;
use crate::share::FsKind;
use crate::share_write::{
    self, FAILED, ShareBase, ShareConn, ShareFault, Written, make_dir, rename, to_bin,
    write_content,
};
use crate::sharepoint_write::{nth_name, renamed_by_sharepoint};
use crate::source_write::{Restored, finish_lock};
use crate::write_queue::{self, EntrySender, QueueEvent, QueueKind, Step, claim_delete};

/// Whether file-share write-back is built: until it is, a file-share library stays read-only
/// whatever its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = true;

/// The last number a taken name is given on the share: `name (2)` to `name (20)`.
const LAST_NUMBER: u32 = 20;
/// How long an entry is held back when its content is still being scanned, its folder is not
/// on the share yet, or the source lock could not be had.
const HELD_SECONDS: i64 = 5;
/// The first wait of a file open in another program, doubled each try up to
/// [`LOCK_RETRY_MAX`] (`share_lock_retry_first`, `share_lock_retry_max`).
const LOCK_RETRY_FIRST: i64 = 30;
const LOCK_RETRY_MAX: i64 = 300;
/// The longest path, in characters, of an item in a file-share library (D159).
const MAX_PATH_CHARS: usize = 400;

/// Why an entry waits for a file open in another program.
pub(crate) const LOCKED: &str =
    "Open in another program on the share. It goes to the share when that program closes it.";
/// Why an entry the share refused failed while the folder itself can be written.
pub(crate) const DENIED: &str =
    "The server\u{2019}s account may not change this item on the share.";
const ALL_NAMES_TAKEN: &str = "Every name from (2) to (20) is taken on the share.";
const CONTENT_MISSING: &str = "The content of this change is missing from this server.";
const SCAN_TOO_LARGE: &str =
    "The file is too large for the malware scanner, so it is not sent to the share.";
const BAD_NAME: &str = "The file server refuses this name. Rename the item.";
const UNSUPPORTED: &str = "The file server cannot make this change.";
const ESCAPED: &str =
    "This path leaves the connected folder on the share, so ShareCraft did not change it.";
const NO_FOLDER: &str =
    "Its folder is not on the share and is not being made there, so it cannot be sent.";

/// What a refused or failed step on the share comes to (D159, D161).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShareDisposition {
    /// The share cannot take any change of the library now: it is away.
    Away(AwayReason),
    /// The item cannot take this change now: the entry and what depends on it wait.
    Wait(&'static str),
    /// It will not pass by itself: the entry fails, for a person.
    Fail(String),
    /// The name is taken on the share: a new item goes out as `name (2)` … `name (20)`.
    Numbered,
    /// The account may not change the item: the folder is checked, and the library goes away
    /// only when the folder itself is refused.
    Recheck,
}

/// The one mapping of a share's refusals (D159).
#[must_use]
pub(crate) fn share_disposition(fault: &ShareFault) -> ShareDisposition {
    match fault {
        ShareFault::Offline => ShareDisposition::Away(AwayReason::Unreachable),
        ShareFault::Full => ShareDisposition::Away(AwayReason::Full),
        ShareFault::Locked => ShareDisposition::Wait(LOCKED),
        ShareFault::Denied => ShareDisposition::Recheck,
        ShareFault::NameTaken => ShareDisposition::Numbered,
        ShareFault::Gone => ShareDisposition::Fail(FAILED.to_owned()),
        ShareFault::BadName => ShareDisposition::Fail(BAD_NAME.to_owned()),
        ShareFault::Unsupported => ShareDisposition::Fail(UNSUPPORTED.to_owned()),
        ShareFault::Escape => ShareDisposition::Fail(ESCAPED.to_owned()),
        ShareFault::Other(why) => ShareDisposition::Fail(why.clone()),
    }
}

/// The connection of one library for one turn of the worker.
pub(crate) struct ShareSender {
    conn: ShareConn,
}

impl EntrySender for ShareSender {
    async fn connect(state: &AppState, library: NodeId) -> Option<Self> {
        connect(state, library).await
    }

    async fn send(&mut self, state: &AppState, entry: &QueueEntry, now: OffsetDateTime) -> Step {
        if matches!(entry.what, Queued::Op { .. }) {
            send_op(state, &self.conn, entry, now).await
        } else {
            send_content(state, &self.conn, entry, now).await
        }
    }
}

/// Sends the entries of the file-share library `library` that may go at `now`; how many were
/// acted on.
pub(crate) async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    write_queue::drive_entries::<ShareSender>(state, library, QueueKind::FileShare, now).await
}

async fn go_away(
    state: &AppState,
    library: NodeId,
    reason: AwayReason,
    now: OffsetDateTime,
) -> Step {
    write_queue::go_away(state, library, QueueKind::FileShare, reason, None, now).await
}

/// The share of `library` for a turn: signed in with its stored login, its connected folder
/// there inside its approved root. A refused login, a share that cannot be reached and a
/// connected folder gone take the library away.
async fn connect(state: &AppState, library: NodeId) -> Option<ShareSender> {
    let now = OffsetDateTime::now_utc();
    let config = match state.db().source_of(library).await {
        Ok(Some((config, _))) => config,
        _ => return None,
    };
    let root = records::SharePath::parse(config.location.as_deref()?).ok()?;
    if let Err(error) = crate::share::signed_in(state, &root).await {
        go_away(state, library, away_for_login(&error), now).await;
        return None;
    }
    let Ok(conn) = crate::share_switch::conn_for(state, library).await else {
        eprintln!(
            "sharecraft-server: the changes of file-share library {} wait: its connection \
             cannot be used now",
            library.0
        );
        return None;
    };
    let fs = conn.fs.clone();
    let root = conn.root.clone();
    let looked = tokio::task::spawn_blocking(move || fs.stat(&root, &root))
        .await
        .map_err(|_| ShareFault::Other(FAILED.to_owned()))
        .and_then(|stat| stat.map_err(|e| share_write::fault_of(&e)));
    match looked {
        Ok(stat) if stat.kind == FsKind::Dir => Some(ShareSender { conn }),
        Ok(_) | Err(ShareFault::Gone) => {
            go_away(state, library, AwayReason::Gone, now).await;
            None
        }
        Err(ShareFault::Denied) => {
            go_away(state, library, AwayReason::Forbidden, now).await;
            None
        }
        Err(_) => {
            go_away(state, library, AwayReason::Unreachable, now).await;
            None
        }
    }
}

/// Why the library is away when its stored login could not be used: a refused or lost login
/// waits for an administrator (`sign_in`); anything else is tried again (`unreachable`).
fn away_for_login(error: &crate::source_sync::SyncError) -> AwayReason {
    match error {
        crate::source_sync::SyncError::NotConnected(_) => AwayReason::SignIn,
        _ => AwayReason::Unreachable,
    }
}

/// The path on the share of `node` of `library`: `""` for the library itself; `None` when it
/// is not on the share yet.
async fn share_path(state: &AppState, library: NodeId, node: NodeId) -> Result<Option<String>, ()> {
    if node == library {
        return Ok(Some(String::new()));
    }
    match state.db().source_item_of(node).await {
        Ok(item) => Ok(item.and_then(|item| item.remote_id)),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            Err(())
        }
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn last_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn event(
    state: &AppState,
    kind: &'static str,
    node: NodeId,
    file: bool,
    detail: serde_json::Value,
) {
    state.events().emit(NewEvent {
        kind,
        actor: None,
        subject: None,
        document: file.then_some(DocId(node.0)),
        node: Some(node),
        detail,
    });
}

/// The SHA-256 (hex) of the file at `path` on the share when its size is `size` and it may be
/// read back (D157); `None` otherwise.
async fn share_sha(conn: &ShareConn, path: &str, size: u64) -> Option<String> {
    if size > share_write::READ_BACK_LIMIT {
        return None;
    }
    let fs = conn.fs.clone();
    let root = conn.root.clone();
    let at = conn.at(path);
    tokio::task::spawn_blocking(move || {
        let stat = fs.stat_own(&root, &at).ok()?;
        if stat.size != size || stat.kind != FsKind::File {
            return None;
        }
        let mut reader = fs.open_own(&root, &at).ok()?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(buffer.get(..read)?);
        }
        Some(crate::s3_sign::hex(&hasher.finalize()))
    })
    .await
    .ok()
    .flatten()
}

/// What the share has at `path`, without following a link.
async fn stat_of(conn: &ShareConn, path: &str) -> Result<crate::share::FsStat, ShareFault> {
    let fs = conn.fs.clone();
    let root = conn.root.clone();
    let at = conn.at(path);
    tokio::task::spawn_blocking(move || fs.stat_own(&root, &at))
        .await
        .map_err(|_| ShareFault::Other(FAILED.to_owned()))?
        .map_err(|e| share_write::fault_of(&e))
}

/// An entry's id in the share's holding folder: the same for every try of it.
fn entry_id(seq: i64) -> Uuid {
    Uuid::from_u128(u128::from(seq.unsigned_abs()))
}

// ---- content -------------------------------------------------------------------------------

/// Sends the content entry `entry`.
async fn send_content(
    state: &AppState,
    conn: &ShareConn,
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
    let step = send_row(state, conn, &row, seq, now).await;
    drop(held);
    step
}

/// Sends the bytes of `row` (the entry at `seq`): over the file's path on the share when it has
/// one, else as a new file in its folder there.
async fn send_row(
    state: &AppState,
    conn: &ShareConn,
    row: &PendingWrite,
    seq: i64,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let item = match db.source_item_of(row.node).await {
        Ok(item) => item,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let node = match db.node(row.node).await {
        Ok(Some(node)) => node,
        Ok(None) => return Step::Untouched,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    let remote = item.as_ref().and_then(|item| item.remote_id.clone());
    // What ShareCraft last knew of the file there, from its tag: a change there since is kept.
    let base = match (&remote, &item) {
        (Some(_), Some(item)) => {
            let size = u64::try_from(item.size).unwrap_or(0);
            item.blob_sha
                .as_deref()
                .and_then(|tag| external_tag_parts(tag, size))
                .map(|parts| ShareBase {
                    size,
                    modified_ns: parts.mtime_ns,
                    sha256: None,
                })
        }
        _ => None,
    };
    let target = match &remote {
        Some(path) => path.clone(),
        None => {
            let parent = node.parent.unwrap_or(row.library);
            match share_path(state, row.library, parent).await {
                Ok(Some(folder)) => join(&folder, &node.name),
                Ok(None) if folder_coming(state, row.library, parent, seq).await => {
                    defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
                    return Step::Untouched;
                }
                Ok(None) => {
                    fail(state, seq, NO_FOLDER).await;
                    return Step::Acted;
                }
                Err(()) => return Step::Untouched,
            }
        }
    };
    let sha = crate::s3_sign::hex(&row.blob.sha256);
    // A step made before a restart and not recorded: the share holds these bytes already.
    if share_sha(conn, &target, row.blob.size).await.as_deref() == Some(sha.as_str()) {
        return match stat_of(conn, &target).await {
            Ok(stat) => {
                let written = Written {
                    size: stat.size,
                    modified_ns: stat.mtime_ns,
                    covered: None,
                    recreated: false,
                };
                record_sent(state, row, &target, &written, now).await
            }
            Err(fault) => failed(state, conn, seq, Some(row.node), &fault, now).await,
        };
    }
    let local = state.blobs().store().path_of(&row.blob.sha256);
    let mut sent_to = target.clone();
    let mut n = 1;
    let mut remade = false;
    loop {
        let answer = write_content(
            conn,
            &sent_to,
            &local,
            &sha,
            row.blob.size,
            base.as_ref(),
            entry_id(seq),
            now.date(),
        )
        .await;
        match answer {
            Ok(written) => {
                if n > 1 {
                    renamed_by_sharepoint(
                        state,
                        row.library,
                        row.node,
                        row.by,
                        last_name(&sent_to),
                    )
                    .await;
                }
                if written.recreated {
                    event(
                        state,
                        QueueKind::FileShare.event(QueueEvent::Recreated),
                        row.node,
                        true,
                        json!({ "library": row.library.0.to_string() }),
                    );
                }
                return record_sent(state, row, &sent_to, &written, now).await;
            }
            // A new file whose name something else has there: numbered, here too.
            Err(ShareFault::NameTaken) if remote.is_none() && n < LAST_NUMBER => {
                n += 1;
                sent_to = join(parent_path(&target), &nth_name(&node.name, false, n));
            }
            Err(ShareFault::NameTaken) if remote.is_none() => {
                fail(state, seq, ALL_NAMES_TAKEN).await;
                return Step::Acted;
            }
            // Its folder is gone from the share: made again, once (an edit beats a delete).
            Err(ShareFault::Gone) if !remade => {
                remade = true;
                if let Err(fault) = make_dir(conn, parent_path(&sent_to)).await {
                    return failed(state, conn, seq, Some(row.node), &fault, now).await;
                }
            }
            Err(fault) => {
                return failed(state, conn, seq, Some(row.node), &fault, now).await;
            }
        }
    }
}

/// Records that the share took `row`'s bytes at `path` (the file's path there from now on),
/// under the library's source lock, and keeps them as a `sent` version.
async fn record_sent(
    state: &AppState,
    row: &PendingWrite,
    path: &str,
    written: &Written,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let Some(lock) = finish_lock(state, row.library).await else {
        defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
        return Step::Untouched;
    };
    if let Some(seq) = row.seq {
        unlocked(seq);
    }
    let tag = external_tag(written.size, written.modified_ns);
    let modified =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(written.modified_ns)).unwrap_or(now);
    if let Err(e) = db
        .finish_write_as(
            row.node,
            &row.blob.sha256,
            &tag,
            written.size,
            modified,
            Some(path),
        )
        .await
    {
        eprintln!("sharecraft-server: cannot record a sent change: {e}");
        return Step::Untouched;
    }
    let version = NewVersion {
        library: row.library,
        node: row.node,
        graph_version: None,
        label: None,
        size: written.size,
        modified_ns: Some(written.modified_ns),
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

// ---- structure -----------------------------------------------------------------------------

async fn send_op(
    state: &AppState,
    conn: &ShareConn,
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
            let name = name.as_deref().filter(|n| Some(*n) != old_name.as_deref());
            let parent = parent.filter(|p| Some(*p) != *old_parent);
            send_rename(state, conn, entry, name, parent, now).await
        }
        OpKind::Delete => send_delete(state, conn, entry, now).await,
        OpKind::Restore => send_restore(state, conn, entry, now).await,
        OpKind::Purge => send_purge(state, conn, entry, now).await,
    }
}

async fn finish(state: &AppState, seq: i64) -> Step {
    unlocked(seq);
    match state.db().finish_op(seq).await {
        Ok(_) => Step::Acted,
        Err(e) => {
            eprintln!("sharecraft-server: cannot record a sent structure change: {e}");
            Step::Untouched
        }
    }
}

/// A new folder: made in its folder's path on the share, numbered when the name is a file's
/// there; a folder already there is taken as it is (adopted).
async fn send_folder(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let node = match db.node(entry.node).await {
        Ok(Some(node)) if !node.deleted => node,
        Ok(_) => return finish(state, seq).await,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued folder: {e}");
            return Step::Untouched;
        }
    };
    let parent = node.parent.unwrap_or(conn.library);
    let folder = match share_path(state, conn.library, parent).await {
        Ok(Some(folder)) => folder,
        Ok(None) if folder_coming(state, conn.library, parent, seq).await => {
            defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        Ok(None) => {
            fail(state, seq, NO_FOLDER).await;
            return Step::Acted;
        }
        Err(()) => return Step::Untouched,
    };
    for n in 1..=LAST_NUMBER {
        let name = nth_name(&node.name, true, n);
        let path = join(&folder, &name);
        match make_dir(conn, &path).await {
            Ok(()) => {
                if n > 1 {
                    renamed_by_sharepoint(state, conn.library, node.id, entry.by, &name).await;
                }
                return match db.finish_folder_op(seq, node.id, &path).await {
                    Ok(_) => Step::Acted,
                    Err(e) => {
                        eprintln!("sharecraft-server: cannot record a sent folder: {e}");
                        Step::Untouched
                    }
                };
            }
            Err(ShareFault::NameTaken) => {}
            Err(fault) => {
                return failed(state, conn, seq, Some(entry.node), &fault, now).await;
            }
        }
    }
    fail(state, seq, ALL_NAMES_TAKEN).await;
    Step::Acted
}

/// Whether the create of the folder `folder` is queued before `seq` and has not failed.
async fn folder_coming(state: &AppState, library: NodeId, folder: NodeId, seq: i64) -> bool {
    match state.db().write_queue(library).await {
        Ok(queue) => queue.iter().any(|entry| {
            entry.node == folder
                && entry.seq < seq
                && write_queue::is_folder_op(entry)
                && !matches!(
                    entry.what,
                    Queued::Op {
                        state: records::EntryState::Failed,
                        ..
                    }
                )
        }),
        Err(_) => true,
    }
}

/// A rename or move: the item's path on the share goes to its new folder's path and name;
/// everything below it follows. Gone there: dropped (D158). Already moved (a restart): adopted.
async fn send_rename(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    name: Option<&str>,
    parent: Option<NodeId>,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let Ok(remote) = share_path(state, conn.library, entry.node).await else {
        return Step::Untouched;
    };
    let node = match db.node(entry.node).await {
        Ok(node) => node,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a queued item: {e}");
            return Step::Untouched;
        }
    };
    // Not on the share yet (its create reads where it is now), or gone here: nothing to send.
    let (Some(remote), Some(node)) = (remote.filter(|r| !r.is_empty()), node) else {
        return finish(state, seq).await;
    };
    let folder_path = match parent {
        None => parent_path(&remote).to_owned(),
        Some(parent) => match share_path(state, conn.library, parent).await {
            Ok(Some(path)) => path,
            Ok(None) if folder_coming(state, conn.library, parent, seq).await => {
                defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
                return Step::Untouched;
            }
            Ok(None) => {
                fail(state, seq, NO_FOLDER).await;
                return Step::Acted;
            }
            Err(()) => return Step::Untouched,
        },
    };
    let base = name.map_or_else(|| last_name(&remote).to_owned(), str::to_owned);
    let folder = node.kind == NodeKind::Folder;
    if join(&folder_path, &base) == remote {
        return finish(state, seq).await;
    }
    if let Err(ShareFault::Gone) = stat_of(conn, &remote).await {
        let to = join(&folder_path, &base);
        if stat_of(conn, &to).await.is_ok() {
            return renamed(state, conn, seq, entry.node, &remote, &to).await;
        }
        event(
            state,
            QueueKind::FileShare.event(QueueEvent::RenameDropped),
            entry.node,
            !folder,
            json!({ "library": conn.library.0.to_string() }),
        );
        return finish(state, seq).await;
    }
    for n in 1..=LAST_NUMBER {
        let sent = nth_name(&base, folder, n);
        let to = join(&folder_path, &sent);
        match rename(conn, &remote, &to).await {
            Ok(()) => {
                if n > 1 {
                    renamed_by_sharepoint(state, conn.library, entry.node, entry.by, &sent).await;
                }
                return renamed(state, conn, seq, entry.node, &remote, &to).await;
            }
            Err(ShareFault::NameTaken) => {}
            Err(fault) => {
                return failed(state, conn, seq, Some(entry.node), &fault, now).await;
            }
        }
    }
    fail(state, seq, ALL_NAMES_TAKEN).await;
    Step::Acted
}

/// Records that the item `node` is at `to` on the share now, and so is everything below it.
async fn renamed(
    state: &AppState,
    conn: &ShareConn,
    seq: i64,
    node: NodeId,
    from: &str,
    to: &str,
) -> Step {
    let db = state.db();
    let Some(lock) = finish_lock(state, conn.library).await else {
        return Step::Untouched;
    };
    if let Err(e) = db.set_remote_id(node, to).await {
        eprintln!("sharecraft-server: cannot record a sent rename: {e}");
        return Step::Untouched;
    }
    if let Err(e) = db.rebase_share_paths(conn.library, from, to).await {
        eprintln!("sharecraft-server: cannot record where a moved folder's items are: {e}");
    }
    let step = finish(state, seq).await;
    drop(lock);
    step
}

/// A delete: the item moves into the share's holding folder (D162), where a restore finds it
/// and the bin's purge removes it. Gone there already: done.
async fn send_delete(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let Ok(remote) = share_path(state, conn.library, entry.node).await else {
        return Step::Untouched;
    };
    let Some(_claim) = claim_delete(state, conn.library, seq).await else {
        return Step::Untouched;
    };
    if let Some(remote) = remote.filter(|r| !r.is_empty()) {
        match to_bin(conn, &remote, entry.node.0, now.date()).await {
            Ok(held) => {
                if let Err(e) = db
                    .hold_record(entry.node, conn.library, &held, 1, now)
                    .await
                {
                    eprintln!("sharecraft-server: cannot record a held item: {e}");
                }
            }
            Err(ShareFault::Gone) => {}
            Err(fault) => {
                return failed(state, conn, seq, Some(entry.node), &fault, now).await;
            }
        }
    }
    let step = finish(state, seq).await;
    if let Err(e) = db.forget_purged_item(entry.node).await {
        eprintln!("sharecraft-server: cannot forget a purged item: {e}");
    }
    step
}

/// A restore: the held item goes back from the holding folder to where the item is now in
/// ShareCraft, numbered when that name is taken there.
async fn send_restore(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let seq = entry.seq;
    let held = match db.held(entry.node).await {
        Ok(held) => held,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return Step::Untouched;
        }
    };
    let node = match db.node(entry.node).await {
        Ok(Some(node)) if !node.deleted => node,
        Ok(_) => return finish(state, seq).await,
        Err(_) => return Step::Untouched,
    };
    let Some(held) = held else {
        return finish(state, seq).await;
    };
    let parent = node.parent.unwrap_or(conn.library);
    let folder = match share_path(state, conn.library, parent).await {
        Ok(Some(folder)) => folder,
        Ok(None) => {
            defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
        Err(()) => return Step::Untouched,
    };
    let is_folder = node.kind == NodeKind::Folder;
    for n in 1..=LAST_NUMBER {
        let name = nth_name(&node.name, is_folder, n);
        let to = join(&folder, &name);
        match share_write::from_bin(conn, &held.root, &to).await {
            Ok(()) => {
                if n > 1 {
                    renamed_by_sharepoint(state, conn.library, node.id, entry.by, &name).await;
                }
                if let Err(e) = db.forget_held(entry.node).await {
                    eprintln!("sharecraft-server: cannot forget a held item: {e}");
                }
                return renamed(state, conn, seq, entry.node, &held.root, &to).await;
            }
            Err(ShareFault::NameTaken) => {}
            Err(fault) => {
                return failed(state, conn, seq, Some(entry.node), &fault, now).await;
            }
        }
    }
    fail(state, seq, ALL_NAMES_TAKEN).await;
    Step::Acted
}

/// A purge: the held item is removed from the holding folder.
async fn send_purge(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let held = match db.held(entry.node).await {
        Ok(held) => held,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return Step::Untouched;
        }
    };
    if let Some(held) = held {
        if let Err(fault) = share_write::purge_held(conn, &held.root).await {
            return failed(state, conn, entry.seq, Some(entry.node), &fault, now).await;
        }
        if let Err(e) = db.forget_held(entry.node).await {
            eprintln!("sharecraft-server: cannot forget a held item: {e}");
        }
    }
    let step = finish(state, entry.seq).await;
    if let Err(e) = db.forget_purged_item(entry.node).await {
        eprintln!("sharecraft-server: cannot forget a purged item: {e}");
    }
    step
}

// ---- faults --------------------------------------------------------------------------------

/// The waits of entries held back by a file open in another program, by place in the queue:
/// how many times each has found it open. Kept in memory; a restart starts them again.
static LOCK_WAITS: LazyLock<Mutex<HashMap<i64, u32>>> = LazyLock::new(Mutex::default);

/// The wait after the `tries`-th time an entry found its file open: 30 s, doubled each time,
/// at most 5 minutes.
fn lock_wait(tries: u32) -> i64 {
    LOCK_RETRY_FIRST
        .saturating_mul(1_i64 << tries.min(8))
        .min(LOCK_RETRY_MAX)
}

/// Forgets the lock waits of the entry at `seq`, sent or given up.
fn unlocked(seq: i64) {
    LOCK_WAITS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&seq);
}

/// What the refusal `fault` of the entry at `seq` of `conn`'s
/// library means for it, by [`share_disposition`].
async fn failed(
    state: &AppState,
    conn: &ShareConn,
    seq: i64,
    node: Option<NodeId>,
    fault: &ShareFault,
    now: OffsetDateTime,
) -> Step {
    let library = conn.library;
    if *fault == ShareFault::Escape {
        state.events().emit(NewEvent {
            kind: "source.escape_refused",
            actor: None,
            subject: None,
            document: None,
            node: Some(library),
            detail: json!({ "entry": seq }),
        });
    }
    match share_disposition(fault) {
        ShareDisposition::Away(reason) => go_away(state, library, reason, now).await,
        ShareDisposition::Wait(why) => {
            // A wait is not an attempt: the tries of one lock are counted here.
            let tries = {
                let mut waits = LOCK_WAITS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tries = waits.entry(seq).or_insert(0);
                *tries += 1;
                *tries - 1
            };
            if tries == 0
                && let Some(node) = node
            {
                event(
                    state,
                    "share.locked",
                    node,
                    true,
                    json!({ "library": library.0.to_string() }),
                );
            }
            let until = now + time::Duration::seconds(lock_wait(tries));
            wait(state, seq, why, until).await;
            Step::Acted
        }
        // Only a new item is numbered; an item already there whose new name is taken fails.
        ShareDisposition::Numbered => {
            fail(state, seq, ALL_NAMES_TAKEN).await;
            Step::Acted
        }
        ShareDisposition::Recheck => {
            // The folder itself refused: the library goes away; only this item: it fails.
            if share_write::write_check(conn).await.is_err() {
                return go_away(state, library, AwayReason::Forbidden, now).await;
            }
            fail(state, seq, DENIED).await;
            Step::Acted
        }
        ShareDisposition::Fail(why) => {
            fail(state, seq, &why).await;
            Step::Acted
        }
    }
}

async fn fail(state: &AppState, seq: i64, why: &str) {
    unlocked(seq);
    if let Err(e) = state.db().fail_entry(seq, why).await {
        eprintln!("sharecraft-server: cannot record a failed change: {e}");
    }
}

async fn wait(state: &AppState, seq: i64, why: &str, until: OffsetDateTime) {
    if let Err(e) = state.db().wait_entry(seq, why, until).await {
        eprintln!("sharecraft-server: cannot record a waiting change: {e}");
    }
}

async fn defer(state: &AppState, row: &PendingWrite, until: OffsetDateTime) {
    if let Err(e) = state
        .db()
        .defer_write(row.node, &row.blob.sha256, until)
        .await
    {
        eprintln!("sharecraft-server: cannot hold a queued change back: {e}");
    }
}

async fn defer_op(state: &AppState, seq: i64, until: OffsetDateTime) {
    if let Err(e) = state.db().defer_op(seq, until).await {
        eprintln!("sharecraft-server: cannot hold a queued change back: {e}");
    }
}

// ---- hooks of the shared write path ---------------------------------------------------------

/// The largest file a change to a file-share library may be: the server's largest file (D165).
///
/// # Errors
/// A database failure.
pub(crate) async fn write_limit(state: &AppState) -> Result<u64, records::DbError> {
    Ok(state.config().max_file_bytes)
}

/// Windows' rules on a change that puts an item at `path` (library-relative) under `name`
/// (D159): no `< > : " / \ | ? *`, no trailing dot or space, no device name, none of
/// ShareCraft's own names there, at most 400 characters of path. A name that differs only in
/// case is refused by ShareCraft's own rule before this.
///
/// # Errors
/// `422 invalid_name`.
pub(crate) async fn check_change(
    state: &AppState,
    library: NodeId,
    path: &str,
    name: &str,
    folder: bool,
) -> Result<(), ApiError> {
    let _ = (state, library, folder);
    if !records::windows_safe_name(name) || share_write::is_ours(name) {
        return Err(ApiError::InvalidName);
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(ApiError::InvalidName);
    }
    Ok(())
}

/// The rows this kind adds to a file's History, besides `source_versions`: none.
///
/// # Errors
/// A database failure.
pub(crate) async fn history_rows(
    state: &AppState,
    node: NodeId,
) -> Result<Vec<HistoryRow>, ApiError> {
    let _ = (state, node);
    Ok(Vec::new())
}

/// Restores the bin entry `entry` of a read-and-write file-share library (D162).
///
/// # Errors
/// `409 sharepoint_action_unavailable` until restores are built (Task 6).
pub(crate) async fn restore(
    state: &AppState,
    actor: &User,
    entry: NodeId,
) -> Result<Restored, ApiError> {
    let _ = (state, actor, entry);
    Err(ApiError::SharePointActionUnavailable)
}

/// Told when the bin entry `entry` of the file-share library `library` is purged.
#[expect(
    dead_code,
    reason = "the file-share track calls it from the purge (Task 6)"
)]
pub(crate) async fn purged(state: &AppState, library: NodeId, entry: NodeId) {
    let _ = (state, library, entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_is_built() {
        assert!(crate::write_queue::QueueKind::FileShare.built());
    }

    #[test]
    fn faults_map_to_dispositions() {
        assert_eq!(
            share_disposition(&ShareFault::Offline),
            ShareDisposition::Away(AwayReason::Unreachable)
        );
        assert_eq!(
            share_disposition(&ShareFault::Full),
            ShareDisposition::Away(AwayReason::Full)
        );
        assert_eq!(
            share_disposition(&ShareFault::Locked),
            ShareDisposition::Wait(LOCKED)
        );
        assert_eq!(
            share_disposition(&ShareFault::Denied),
            ShareDisposition::Recheck
        );
        assert_eq!(
            share_disposition(&ShareFault::NameTaken),
            ShareDisposition::Numbered
        );
        assert!(matches!(
            share_disposition(&ShareFault::Escape),
            ShareDisposition::Fail(_)
        ));
    }

    #[test]
    fn a_refused_login_goes_away_sign_in() {
        use crate::source_sync::SyncError;
        assert_eq!(
            away_for_login(&SyncError::NotConnected("refused".into())),
            AwayReason::SignIn
        );
        assert_eq!(
            away_for_login(&SyncError::Failed("unreachable".into())),
            AwayReason::Unreachable
        );
    }

    #[test]
    fn a_lock_wait_doubles_up_to_five_minutes() {
        assert_eq!(lock_wait(0), 30);
        assert_eq!(lock_wait(1), 60);
        assert_eq!(lock_wait(3), 240);
        assert_eq!(lock_wait(4), 300);
        assert_eq!(lock_wait(40), 300);
    }

    #[test]
    fn paths_split_at_the_last_name() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("x/y", "a"), "x/y/a");
        assert_eq!(last_name("x/y/a"), "a");
        assert_eq!(parent_path("x/y/a"), "x/y");
        assert_eq!(parent_path("a"), "");
    }
}
