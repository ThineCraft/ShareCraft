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
use crate::sharepoint_queue::Before;
use crate::sharepoint_write::{nth_name, renamed_by_sharepoint};
use crate::source_write::{Restored, finish_lock};
use crate::write_queue::{self, EntrySender, QueueEvent, QueueKind, Step, claim_delete};

/// Whether file-share write-back is built: until it is, a file-share library stays read-only
/// whatever its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = true;

/// The base tag of a save made on no version the share has: a live room's state put back on top
/// of a version changed on the share (`sharepoint_live`). Whatever the share has when it is sent
/// is kept, in the holding folder and in History. Never a real tag (`x{size}-{modified ns}`).
pub(crate) const COVER_BASE: &str = "x-covers";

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
const NOT_RESTORED: &str = "The file share changed this file after it was deleted here, and \
                            ShareCraft could not bring it back. Restore it from the bin.";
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
/// acted on. The first call starts the holding folders' daily sweep ([`sweep_share_holding`]).
pub(crate) async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    start_sweep(state);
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
    // What ShareCraft last knew of the file there, from its tag and the bytes it read: a change
    // there since is kept; the same bytes with a new time are not a change (D158).
    let known = match db.external_item(row.node).await {
        Ok(found) => found.and_then(|item| item.sha256),
        Err(_) => None,
    };
    // An item there whose tag says nothing is taken as changed there: what it has is kept. So
    // is whatever it has under a save based on no version of it (`COVER_BASE`).
    let base = match (&remote, &item) {
        (Some(_), Some(_)) if row.base_tag.as_deref() == Some(COVER_BASE) => Some(UNKNOWN_BASE),
        (Some(_), Some(item)) => Some(item.blob_sha.as_deref().and_then(base_of).map_or(
            UNKNOWN_BASE,
            |base| ShareBase {
                sha256: known.map(|sha| crate::s3_sign::hex(&sha)),
                ..base
            },
        )),
        (Some(_), None) => Some(UNKNOWN_BASE),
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
    // A file restored from the bin whose copy waits in the holding folder: it goes back there
    // first (D162), and is not written again when its bytes are the ones restored.
    let mut base = base;
    let mut target = target;
    if remote.is_none() {
        match back_from_holding(state, conn, row.node, &target, seq, now).await {
            Ok(Some((back, path))) => {
                if path != target {
                    renamed_by_sharepoint(state, row.library, row.node, row.by, last_name(&path))
                        .await;
                }
                base = Some(back);
                target = path;
            }
            Ok(None) => {}
            Err(step) => return step,
        }
    }
    let new_file = base.is_none();
    let sha = crate::s3_sign::hex(&row.blob.sha256);
    // A step made before a restart and not recorded: the share holds these bytes already. What
    // that try covered is kept before the write is taken as sent (F4).
    if share_sha(conn, &target, row.blob.size).await.as_deref() == Some(sha.as_str()) {
        let covers = share_write::covers_of(conn, entry_id(seq), base.as_ref()).await;
        if !keep_all_covered(state, conn, row.library, row.node, &covers, now).await {
            defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
            return Step::Untouched;
        }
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
                // Every version this entry's tries covered is kept before the write is taken
                // as sent; one that cannot be recorded leaves the entry waiting (F4).
                let mut covers: Vec<String> = written.covered.iter().cloned().collect();
                if written.covered.is_some() {
                    for held in share_write::covers_of(conn, entry_id(seq), base.as_ref()).await {
                        if !covers.contains(&held) {
                            covers.push(held);
                        }
                    }
                }
                if !keep_all_covered(state, conn, row.library, row.node, &covers, now).await {
                    defer(state, row, now + time::Duration::seconds(HELD_SECONDS)).await;
                    return Step::Untouched;
                }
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
            Err(ShareFault::NameTaken) if new_file && n < LAST_NUMBER => {
                n += 1;
                sent_to = join(parent_path(&target), &nth_name(&node.name, false, n));
            }
            Err(ShareFault::NameTaken) if new_file => {
                fail(state, seq, ALL_NAMES_TAKEN).await;
                return Step::Acted;
            }
            // Its folder is gone from the share: made again, once (an edit beats a delete).
            Err(ShareFault::Gone) if !remade => {
                remade = true;
                if let Err(fault) = make_dir(conn, parent_path(&sent_to)).await {
                    return failed(state, conn, seq, Some(row.node), &fault, now).await;
                }
                event(
                    state,
                    QueueKind::FileShare.event(QueueEvent::Recreated),
                    row.node,
                    true,
                    json!({ "library": row.library.0.to_string(), "folder": parent_path(&sent_to) }),
                );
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

/// The base of an item whose tag says nothing: never matched, so what the share has is kept.
const UNKNOWN_BASE: ShareBase = ShareBase {
    size: u64::MAX,
    modified_ns: i64::MIN,
    sha256: None,
};

/// What a file-share tag (`x{size}-{modified ns}`) says of the file.
fn base_of(tag: &str) -> Option<ShareBase> {
    let (size, _) = tag.strip_prefix('x')?.split_once('-')?;
    let size: u64 = size.parse().ok()?;
    let parts = external_tag_parts(tag, size)?;
    Some(ShareBase {
        size,
        modified_ns: parts.mtime_ns,
        sha256: None,
    })
}

/// What to do with a queued entry before it is sent, by what the share has now (D158):
/// `seen` is the item at its path there (`None`: gone), `base` what ShareCraft last knew of it,
/// `same_bytes` whether the share's bytes are still the ones ShareCraft knew.
///
/// - a save: gone there, `Recreate` (with its folders); changed there, `Send { cover: true }`
///   (its version is kept in the holding folder); else `Send`;
/// - a delete of a file changed there: dropped (an edit beats a delete); else `Send` (one gone
///   already is done when sent);
/// - a rename or move of an item gone there: dropped; else `Send`;
/// - a new folder whose folder is gone: `Recreate`.
#[must_use]
pub(crate) fn decide_share(
    entry: &Queued,
    seen: Option<&crate::share::FsStat>,
    base: Option<&ShareBase>,
    same_bytes: bool,
) -> Before {
    let send = |cover| Before::Send {
        if_match: None,
        cover,
    };
    let changed = |seen: &crate::share::FsStat| {
        seen.kind == FsKind::File
            && base.is_some_and(|base| {
                (seen.size, seen.mtime_ns) != (base.size, base.modified_ns) && !same_bytes
            })
    };
    match entry {
        Queued::Content(_) => match seen {
            None => Before::Recreate,
            Some(seen) => send(changed(seen)),
        },
        Queued::Op { kind, .. } => match (kind, seen) {
            (OpKind::Folder, None) => Before::Recreate,
            (OpKind::Rename, None) => {
                Before::Drop(QueueKind::FileShare.event(QueueEvent::RenameDropped))
            }
            (OpKind::Delete, Some(seen)) if changed(seen) => {
                Before::Drop(QueueKind::FileShare.event(QueueEvent::DeleteDropped))
            }
            _ => send(false),
        },
    }
}

/// Keeps every one of `covers` ([`keep_covered`]); `false` when one could not be recorded, and
/// the write is then not taken as sent: it is tried again, and finds them again (F4).
async fn keep_all_covered(
    state: &AppState,
    conn: &ShareConn,
    library: NodeId,
    node: NodeId,
    covers: &[String],
    now: OffsetDateTime,
) -> bool {
    if covers.is_empty() {
        return true;
    }
    let named: std::collections::HashSet<String> =
        match state.db().share_holding_named(library).await {
            Ok(named) => named.into_iter().collect(),
            Err(e) => {
                eprintln!("sharecraft-server: cannot read what the holding folder keeps: {e}");
                return false;
            }
        };
    for held in covers.iter().filter(|held| !named.contains(*held)) {
        if keep_covered(state, conn, library, node, held, now)
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

/// The share's own version a write went on top of, kept in the holding folder at `held`
/// (D158): read into ShareCraft and recorded as a covered version of `node`, with its place in
/// the holding folder, in one transaction; `share.covered` is logged. A copy that cannot be
/// read stays there, recorded.
///
/// # Errors
/// The version could not be recorded: the copy stays in the holding folder, and the write
/// waits (F4).
async fn keep_covered(
    state: &AppState,
    conn: &ShareConn,
    library: NodeId,
    node: NodeId,
    held: &str,
    now: OffsetDateTime,
) -> Result<(), ()> {
    let stat = stat_of(conn, held).await.ok();
    let fs = conn.fs.clone();
    let root = conn.root.clone();
    let at = conn.at(held);
    let reader = tokio::task::spawn_blocking(move || fs.open_own(&root, &at)).await;
    let stored = match reader {
        Ok(Ok(reader)) => state
            .blobs()
            .write_reader(reader, state.config().max_file_bytes)
            .await
            .ok(),
        _ => None,
    };
    let version = NewVersion {
        library,
        node,
        graph_version: None,
        label: None,
        size: stat.as_ref().map_or(0, |s| s.size),
        modified_ns: stat.as_ref().map(|s| s.mtime_ns),
        modified_by: None,
        by_user: None,
        blob: stored.as_ref().map(crate::blobs::Held::blob),
        reason: VersionReason::Covered,
        covered: true,
        now,
    };
    let recorded = state.db().record_held_version(&version, held).await;
    drop(stored);
    if let Err(e) = recorded {
        eprintln!("sharecraft-server: a covered file-share version was not kept: {e}");
        return Err(());
    }
    eprintln!("sharecraft-server: a file-share version was kept before ShareCraft wrote over it");
    event(
        state,
        QueueKind::FileShare.event(QueueEvent::Covered),
        node,
        true,
        json!({
            "library": library.0.to_string(),
            "size": stat.map_or(0, |s| s.size),
        }),
    );
    Ok(())
}

/// A restored file whose copy waits in the holding folder goes back to `target` (D162),
/// numbered `(2)` to `(20)` when that name is taken there. Its base there and the path it went
/// to are answered, so the bytes are written over it only when they differ; `None` when nothing
/// is held, the copy is gone, or every name is taken (then it goes as a new file).
async fn back_from_holding(
    state: &AppState,
    conn: &ShareConn,
    node: NodeId,
    target: &str,
    seq: i64,
    now: OffsetDateTime,
) -> Result<Option<(ShareBase, String)>, Step> {
    let db = state.db();
    let held = match db.held(node).await {
        Ok(Some(held)) => held,
        Ok(None) => return Ok(None),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return Err(Step::Untouched);
        }
    };
    for n in 1..=LAST_NUMBER {
        let to = if n == 1 {
            target.to_owned()
        } else {
            join(parent_path(target), &nth_name(last_name(target), false, n))
        };
        match share_write::from_bin(conn, &held.root, &to).await {
            Ok(()) => {
                if let Err(e) = db.forget_held(node).await {
                    eprintln!("sharecraft-server: cannot forget a held item: {e}");
                }
                return match stat_of(conn, &to).await {
                    Ok(stat) => Ok(Some((
                        ShareBase {
                            size: stat.size,
                            modified_ns: stat.mtime_ns,
                            sha256: None,
                        },
                        to,
                    ))),
                    Err(fault) => Err(failed(state, conn, seq, Some(node), &fault, now).await),
                };
            }
            Err(ShareFault::NameTaken) => {}
            Err(ShareFault::Gone) => {
                if let Err(e) = db.forget_held(node).await {
                    eprintln!("sharecraft-server: cannot forget a held item: {e}");
                }
                return Ok(None);
            }
            Err(fault) => return Err(failed(state, conn, seq, Some(node), &fault, now).await),
        }
    }
    Ok(None)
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
    // A folder restored from the bin whose copy waits in the holding folder goes back with
    // everything in it (D162); its files then find their bytes there and are not written again.
    let mut holding = match db.held(node.id).await {
        Ok(held) => held.map(|held| held.root),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return Step::Untouched;
        }
    };
    for n in 1..=LAST_NUMBER {
        let name = nth_name(&node.name, true, n);
        let path = join(&folder, &name);
        let made = match &holding {
            Some(held) => match share_write::from_bin(conn, held, &path).await {
                Ok(()) => {
                    // What came back in it whose bytes ShareCraft never held is named there.
                    if let Err(e) = db
                        .adopt_share_paths_below(conn.library, node.id, &path)
                        .await
                    {
                        eprintln!("sharecraft-server: a restored folder's files stay unnamed: {e}");
                    }
                    if let Err(e) = db.forget_held(node.id).await {
                        eprintln!("sharecraft-server: cannot forget a held item: {e}");
                    }
                    Ok(())
                }
                Err(ShareFault::Gone) => {
                    if let Err(e) = db.forget_held(node.id).await {
                        eprintln!("sharecraft-server: cannot forget a held item: {e}");
                    }
                    holding = None;
                    make_dir(conn, &path).await
                }
                Err(fault) => Err(fault),
            },
            None => make_dir(conn, &path).await,
        };
        match made {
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
            return renamed(state, conn, seq, entry.node, &remote, &to, now).await;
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
                return renamed(state, conn, seq, entry.node, &remote, &to, now).await;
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
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let Some(lock) = finish_lock(state, conn.library).await else {
        return Step::Untouched;
    };
    unlocked(seq);
    // The item, everything below it and the entry in one transaction (F3): a failure records
    // nothing, and the next try finds the move made and adopts it.
    let step = match db
        .finish_share_rename(seq, conn.library, node, from, to)
        .await
    {
        Ok(_) => Step::Acted,
        Err(e) => {
            eprintln!("sharecraft-server: cannot record a sent rename: {e}");
            defer_op(state, seq, now + time::Duration::seconds(HELD_SECONDS)).await;
            Step::Untouched
        }
    };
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
    let remote = remote.filter(|r| !r.is_empty());
    // A file changed there since it was deleted here is not deleted: an edit beats a delete.
    if let Some(remote) = &remote
        && let Queued::Op {
            base_tag: Some(tag),
            ..
        } = &entry.what
        && let Some(base) = base_of(tag)
        && let Ok(seen) = stat_of(conn, remote).await
    {
        let same_bytes = match last_known_sha(state, entry.node).await {
            Some(known) => share_sha(conn, remote, seen.size).await.as_deref() == Some(&known),
            None => false,
        };
        if let Before::Drop(_) = decide_share(&entry.what, Some(&seen), Some(&base), same_bytes) {
            return drop_delete(state, conn, entry, now).await;
        }
    }
    let Some(_claim) = claim_delete(state, conn.library, seq).await else {
        return Step::Untouched;
    };
    if let Some(remote) = remote {
        match to_bin(conn, &remote, entry.node.0, now.date()).await {
            // Purged from the bin before its delete went out: nothing is held for it.
            Ok(held) if is_purged(state, entry.node).await => {
                if let Err(fault) = share_write::purge_held(conn, &held).await {
                    eprintln!(
                        "sharecraft-server: a purged item stays in the holding folder until the \
                         sweep: {fault:?}"
                    );
                }
            }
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

/// The SHA-256 (hex) of the bytes ShareCraft last had of the file `node`: its newest recorded
/// version that holds bytes.
async fn last_known_sha(state: &AppState, node: NodeId) -> Option<String> {
    let versions = state.db().versions_of(node).await.ok()?;
    versions
        .iter()
        .filter_map(|v| v.sha256.map(|sha| (v.recorded_at, sha)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, sha)| crate::s3_sign::hex(&sha))
}

/// A delete of a file the share changed since: not sent. The file is restored from
/// ShareCraft's bin (as the person who deleted it, else as the one who connected the library),
/// which withdraws the delete, and the next listing brings the share's version.
/// `share.delete_dropped` is logged. A restore that may pass later (the library busy with a
/// listing, the database or the share away for a moment) waits and tries again (O3). When it
/// cannot be restored, the delete fails for a person to look at; nothing is deleted on the share.
async fn drop_delete(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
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
    let mut restored = false;
    let mut later = false;
    for actor in actors.iter().filter(|user| !user.disabled) {
        match restore(state, actor, entry.node).await {
            Ok(_) => {
                restored = true;
                break;
            }
            Err(e) => {
                later |= restore_may_pass_later(&e);
                eprintln!(
                    "sharecraft-server: a file whose delete was dropped could not be restored: {e:?}"
                );
            }
        }
    }
    if !restored && later {
        defer_op(
            state,
            entry.seq,
            now + time::Duration::seconds(HELD_SECONDS),
        )
        .await;
        return Step::Untouched;
    }
    if !restored {
        fail(state, entry.seq, NOT_RESTORED).await;
        return Step::Acted;
    }
    // Still queued only if the restore could not withdraw it: it goes now, unsent.
    if let Err(e) = db.drop_entries(&[entry.seq]).await {
        eprintln!("sharecraft-server: a dropped delete stays queued: {e}");
    }
    let file =
        matches!(db.node(entry.node).await, Ok(Some(node)) if node.kind == NodeKind::Document);
    eprintln!("sharecraft-server: a delete of a file the share changed meanwhile was dropped");
    event(
        state,
        QueueKind::FileShare.event(QueueEvent::DeleteDropped),
        entry.node,
        file,
        json!({ "library": conn.library.0.to_string() }),
    );
    // The share's version comes in with the next listing.
    state.sources().wake(conn.library);
    Step::Acted
}

/// Whether a restore refused with `error` may pass if tried again: the library busy with a
/// listing or another change, or the database, the secret store or the share away for now.
fn restore_may_pass_later(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::SourceBusy
            | ApiError::Unavailable
            | ApiError::SecretStoreUnavailable
            | ApiError::SourceUnavailable(..)
            | ApiError::ShareUnreachable(_)
    )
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
                return renamed(state, conn, seq, entry.node, &held.root, &to, now).await;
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

/// A purge: the held item (its path in the holding folder is the op's `name`, kept when the
/// purge was queued) is removed from the holding folder.
async fn send_purge(
    state: &AppState,
    conn: &ShareConn,
    entry: &QueueEntry,
    now: OffsetDateTime,
) -> Step {
    let db = state.db();
    let held = match db.held(entry.node).await {
        Ok(held) => held.map(|held| held.root),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return Step::Untouched;
        }
    };
    let queued = match &entry.what {
        Queued::Op { name, .. } => name.clone(),
        Queued::Content(_) => None,
    };
    if let Some(root) = held.or(queued) {
        if let Err(fault) = share_write::purge_held(conn, &root).await {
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

/// The rows this kind adds to a file's History, besides `source_versions`: the share's own
/// version of the file as last read, when ShareCraft holds its bytes and records no version with
/// them yet. It is recorded then (pinned, so a later save does not lose it), so it can be opened
/// and restored like any kept version; a share keeps no versions of its own.
///
/// # Errors
/// A database failure.
pub(crate) async fn history_rows(
    state: &AppState,
    node: NodeId,
) -> Result<Vec<HistoryRow>, ApiError> {
    let db = state.db();
    let item = || async {
        db.external_item(node)
            .await
            .map_err(|e| ApiError::unavailable(&e))
    };
    let Some(mut found) = item().await? else {
        return Ok(Vec::new());
    };
    if found.sha256.is_none() {
        // Not held yet (the holder has not reached it): read it as an open would. A file that
        // cannot be read now has no such row.
        if let Ok(Some(ready)) = crate::external::materialise(state, node).await {
            drop(ready);
            match item().await? {
                Some(again) => found = again,
                None => return Ok(Vec::new()),
            }
        }
    }
    let item = found;
    let Some(sha256) = item.sha256 else {
        return Ok(Vec::new());
    };
    let stored = db
        .versions_of(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if stored.iter().any(|v| v.sha256 == Some(sha256)) {
        return Ok(Vec::new());
    }
    let now = OffsetDateTime::now_utc();
    let revision = db
        .record_version(&records::NewVersion {
            library: item.library,
            node,
            graph_version: None,
            label: None,
            size: item.size,
            modified_ns: Some(item.mtime_ns),
            modified_by: None,
            by_user: None,
            blob: Some(revisions::BlobRef {
                sha256,
                size: item.size,
            }),
            reason: records::VersionReason::Listed,
            covered: false,
            now,
        })
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(vec![HistoryRow {
        revision: Some(revision),
        graph_version: None,
        size: item.size,
        modified_ns: Some(item.mtime_ns),
        recorded_at: Some(now),
        modified_by: None,
        by_user: None,
        held: true,
        covered: false,
        sha256: Some(sha256),
    }])
}

/// Restores the bin entry `entry` of a read-and-write file-share library (D162), as the shared
/// restore does under the library's source lock: a delete not sent yet is withdrawn and nothing
/// reaches the share (the rename it queues finds the item where it is); an item the share holds
/// in its holding folder is queued as new, and its sender moves the held copy back
/// ([`back_from_holding`], [`send_folder`]) rather than writing it again.
///
/// # Errors
/// As the shared restore; `409 source_busy` when the library's lock cannot be had.
pub(crate) async fn restore(
    state: &AppState,
    actor: &User,
    entry: NodeId,
) -> Result<Restored, ApiError> {
    let library = state
        .db()
        .source_library_of(entry)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let lock = crate::source_write::lock_source(state.db(), library).await?;
    let restored = crate::sharepoint_write::restore_held(state, actor, entry).await;
    drop(lock);
    restored
}

/// Whether the node `node` was purged from the bin.
async fn is_purged(state: &AppState, node: NodeId) -> bool {
    state.db().is_purged(node).await.unwrap_or(false)
}

/// Told when the bin entry `entry` of the file-share library `library` is purged (D162). In a
/// read-and-write library whose writes are not blocked, a purge is queued (once) and removes the
/// held item from the holding folder when it goes, waiting with the rest while the share is
/// away. In any other, nothing is written: the hold is forgotten, `source.held_left` is logged,
/// and the held files stay for an administrator.
pub(crate) async fn purged(state: &AppState, library: NodeId, entry: NodeId) {
    let db = state.db();
    let config = match db.source_of(library).await {
        Ok(found) => found.map(|(config, _)| config),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's source: {e}");
            return;
        }
    };
    let blocked = matches!(
        db.write_state(library).await,
        Ok(Some((records::WriteState::Blocked, _)))
    );
    let queued = match config {
        Some(config) if config.mode == records::SourceMode::ReadWrite && !blocked => {
            queue_purge(state, library, entry, config.connected_by).await
        }
        _ => false,
    };
    if queued {
        return;
    }
    let objects = match db.held(entry).await {
        Ok(Some(held)) => held.objects,
        _ => 0,
    };
    if let Err(e) = db.forget_held(entry).await {
        eprintln!("sharecraft-server: cannot forget a held item: {e}");
    }
    state.events().emit(NewEvent {
        kind: "source.held_left",
        actor: None,
        subject: None,
        document: None,
        node: Some(library),
        detail: json!({ "node": entry.0.to_string(), "objects": objects }),
    });
}

/// Queues the purge of the held item of `entry`, unless one is queued already; whether it is.
async fn queue_purge(
    state: &AppState,
    library: NodeId,
    entry: NodeId,
    by: collab_core::ids::UserId,
) -> bool {
    let db = state.db();
    match db.write_queue(library).await {
        Ok(entries) => {
            let waiting = entries.iter().any(|queued| {
                queued.node == entry
                    && matches!(
                        queued.what,
                        Queued::Op {
                            kind: OpKind::Purge,
                            ..
                        }
                    )
            });
            if waiting {
                return true;
            }
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's queue: {e}");
            return false;
        }
    }
    // The held path goes with the purge: the bin's purge may forget the hold before it is sent.
    let root = match db.held(entry).await {
        Ok(Some(held)) => held.root,
        Ok(None) => return true,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a held item: {e}");
            return false;
        }
    };
    let op = records::NewOp {
        library,
        node: entry,
        kind: OpKind::Purge,
        name: Some(&root),
        parent: None,
        old_name: None,
        old_parent: None,
        base_tag: None,
        by,
        now: OffsetDateTime::now_utc(),
    };
    match db.queue_op(&op).await {
        Ok(_) => {
            state.writes().wake();
            true
        }
        Err(e) => {
            eprintln!("sharecraft-server: cannot queue a purge: {e}");
            false
        }
    }
}

// ---- the holding folder's sweep ------------------------------------------------------------

/// How old a day folder of a share's holding folder must be before the sweep empties it.
const SWEEP_AFTER_DAYS: i64 = 94;
/// How often the sweep runs, and how long after the queue's first turn it first runs.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const SWEEP_FIRST: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Whether the daily sweep's task was started.
static SWEEP_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the daily sweep of the holding folders, once (from the queue's first turn).
fn start_sweep(state: &AppState) {
    if SWEEP_STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(SWEEP_FIRST).await;
        loop {
            sweep_share_holding(&state, OffsetDateTime::now_utc()).await;
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
}

/// The daily sweep of every read-and-write file-share library's holding folder that can be
/// reached (D162): removes the held and covered items whose day folder is more than 94 days
/// before `now` and that no bin entry or kept version names; nothing outside `.sharecraft-bin`
/// is touched. Logs `source.holding_swept {count}` for a library it removed any from. Answers
/// how many it removed; a library away or failing is left for the next day.
pub async fn sweep_share_holding(state: &AppState, now: OffsetDateTime) -> usize {
    let db = state.db();
    let libraries = match db.read_write_held_libraries().await {
        Ok(libraries) => libraries,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return 0;
        }
    };
    let Some(older_than) = now
        .to_offset(time::UtcOffset::UTC)
        .checked_sub(time::Duration::days(SWEEP_AFTER_DAYS))
        .map(OffsetDateTime::date)
    else {
        return 0;
    };
    let mut swept = 0;
    for library in libraries {
        if !matches!(db.source_of(library).await, Ok(Some((config, _))) if config.kind == records::SourceKind::Share)
        {
            continue;
        }
        if matches!(db.away(library).await, Ok(Some(_))) {
            continue;
        }
        let keep = match db.share_holding_named(library).await {
            Ok(named) => named.into_iter().collect(),
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                continue;
            }
        };
        let Ok(conn) = crate::share_switch::conn_for(state, library).await else {
            continue;
        };
        let count = share_write::sweep_holding(&conn, older_than, &keep).await;
        if count > 0 {
            swept += count;
            state.events().emit(NewEvent {
                kind: "source.holding_swept",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: json!({ "count": count }),
            });
        }
    }
    swept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_is_built() {
        assert!(crate::write_queue::QueueKind::FileShare.built());
    }

    #[test]
    fn a_busy_or_away_restore_is_tried_again() {
        assert!(restore_may_pass_later(&ApiError::SourceBusy));
        assert!(restore_may_pass_later(&ApiError::Unavailable));
        assert!(restore_may_pass_later(&ApiError::ShareUnreachable(
            "offline"
        )));
        assert!(!restore_may_pass_later(&ApiError::NotFound));
        assert!(!restore_may_pass_later(&ApiError::SourceItemNotHeld));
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

    fn op(kind: OpKind) -> Queued {
        Queued::Op {
            kind,
            name: None,
            parent: None,
            old_name: None,
            old_parent: None,
            base_tag: Some("x3-100".to_owned()),
            state: records::EntryState::Ready,
            error: None,
            attempts: 0,
            next_try_at: None,
        }
    }

    fn file(size: u64, mtime_ns: i64) -> crate::share::FsStat {
        crate::share::FsStat {
            kind: FsKind::File,
            size,
            mtime_ns,
            attributes: 0,
        }
    }

    #[test]
    fn a_tag_gives_the_base() {
        let base = base_of("x3-100");
        assert_eq!(base.map(|b| (b.size, b.modified_ns)), Some((3, 100)));
        assert!(base_of("nonsense").is_none());
    }

    #[test]
    fn both_sides_changed_follows_the_table() {
        let base = ShareBase {
            size: 3,
            modified_ns: 100,
            sha256: None,
        };
        let same = file(3, 100);
        let changed = file(5, 200);
        let send = Before::Send {
            if_match: None,
            cover: false,
        };
        let delete = op(OpKind::Delete);
        assert_eq!(
            decide_share(&delete, Some(&changed), Some(&base), false),
            Before::Drop("share.delete_dropped")
        );
        assert_eq!(
            decide_share(&delete, Some(&changed), Some(&base), true),
            send
        );
        assert_eq!(decide_share(&delete, Some(&same), Some(&base), false), send);
        assert_eq!(decide_share(&delete, None, Some(&base), false), send);
        let rename = op(OpKind::Rename);
        assert_eq!(
            decide_share(&rename, None, None, false),
            Before::Drop("share.rename_dropped")
        );
        assert_eq!(decide_share(&rename, Some(&same), None, false), send);
        assert_eq!(
            decide_share(&op(OpKind::Folder), None, None, false),
            Before::Recreate
        );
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
