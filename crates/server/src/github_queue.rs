//! The GitHub queue's sender (D170 to D190): the commit window, and the sender that turns runs
//! of queue entries into commits on the mirrored branch. Owned by the GitHub track (Plan 2).
//!
//! Changes apply in ShareCraft at once and wait in the library's queue. Once the library has
//! been quiet for `github_commit_quiet` (or its oldest change has waited `github_commit_oldest`,
//! or `github_commit_max_entries` wait, or someone asked to update now), what may go is taken in
//! queue order and cut into runs of one person each. Each run becomes one commit on the one
//! before (blobs, a tree on the previous tree, a commit), and the branch moves once, never by
//! force, to the last. Only then are the entries finished, under the source lock, and each
//! commit recorded, so the sync never takes ShareCraft's own commit for an outside change.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{NodeId, UserId};
use records::{
    NewEvent, NewGithubCommit, NewVersion, OpKind, QueueEntry, Queued, ScanState, SourceConfig,
    SourceMode, VersionReason,
};
use time::OffsetDateTime;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::history::HistoryRow;
use crate::config::Config;
use crate::github::{GithubError, Head, RepoRef, git_blob_id};
use crate::github_commit::{
    BranchTree, GithubDisposition, ItemAt, Planned, Step, View, author_email, github_disposition,
    in_folder, inline_text, message, pace, plan_steps, run_message, runs_by_person,
    with_co_authors,
};
use crate::secrets::Secret;
use crate::write_queue::{self, Gate, QueueKind};

/// Whether GitHub write-back is built: until it is, a GitHub library stays read-only whatever
/// its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = true;

/// The sentence of `409 github_lfs_path` (D177).
pub(crate) const LFS_SENTENCE: &str =
    "This file is stored with Git LFS, so ShareCraft can only read it.";

/// The largest file ShareCraft sends to GitHub (D177): GitHub warns above it and its blob API
/// is not meant for more.
pub(crate) const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// The sentence of a branch whose rules refuse ShareCraft's commits, when the rule itself cannot
/// be read.
const PROTECTED: &str =
    "The branch's rules no longer take ShareCraft's commits, so its changes wait.";

const CONTENT_MISSING: &str = "The content of this change is missing from this server.";
const SCAN_TOO_LARGE: &str =
    "The file is too large for the malware scanner, so it is not sent to GitHub.";

fn span(d: std::time::Duration) -> time::Duration {
    time::Duration::try_from(d).unwrap_or(time::Duration::MAX)
}

/// Whether the changes `queue` (the entries that may go) are due at `now` (D174): the newest is
/// `github_commit_quiet` old, or the oldest `github_commit_oldest`, or there are
/// `github_commit_max_entries`, or someone asked to update now (`flush`).
pub(crate) fn window_due(
    queue: &[QueueEntry],
    now: OffsetDateTime,
    cfg: &Config,
    flush: bool,
) -> bool {
    if queue.is_empty() {
        return false;
    }
    if flush || queue.len() >= cfg.github_commit_max_entries {
        return true;
    }
    let newest = queue.iter().map(|e| e.made_at).max().unwrap_or(now);
    let oldest = queue.iter().map(|e| e.made_at).min().unwrap_or(now);
    newest + span(cfg.github_commit_quiet) <= now || oldest + span(cfg.github_commit_oldest) <= now
}

/// The libraries someone asked to update now ("Update now"), until their next turn.
static UPDATE_NOW: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Someone asked to update `library` now: its waiting changes go at its next turn, without
/// waiting for the quiet time (never before an away library's retry time).
pub(crate) fn update_now(library: NodeId) {
    UPDATE_NOW
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0);
}

/// Whether someone asked to update `library` now; the ask is used up.
fn asked_now(library: NodeId) -> bool {
    UPDATE_NOW
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0)
}

/// The files whose live room the last person left (D178): the room's last save is sent at the
/// next turn, without the room cadence or the quiet time. Forgotten once it is sent, or when the
/// room is edited in again. Lost on a restart: the save then waits the usual window.
static ROOM_LEFT: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The last person left `node`'s live room: its waiting save goes at the next turn.
pub(crate) fn room_left(node: NodeId) {
    ROOM_LEFT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(node.0);
}

/// `node`'s live room is edited in again (or its last save was sent): the cadence applies again.
pub(crate) fn room_active(node: NodeId) {
    ROOM_LEFT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&node.0);
}

/// Whether `node`'s live room was emptied and its last save waits for the next turn (tests
/// only).
#[doc(hidden)]
pub fn room_left_for_tests(node: NodeId) -> bool {
    left_room(node)
}

fn left_room(node: NodeId) -> bool {
    ROOM_LEFT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&node.0)
}

/// Whether a live room on `node` is open, and not one its last person left.
fn in_open_room(state: &AppState, node: NodeId) -> bool {
    crate::sharepoint_live::live_room_open(state, collab_core::ids::DocId(node.0))
        && !left_room(node)
}

/// When each file's save last landed on the branch (the turn's time), so an open room's next
/// commit waits the cadence from it. A save staged while the one before was being sent keeps
/// that one's first stage; without this it would go at once. Forgotten after a day, and on a
/// restart (the first stage then counts alone).
static LANDED: LazyLock<Mutex<HashMap<Uuid, OffsetDateTime>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn note_landed(node: NodeId, at: OffsetDateTime) {
    let mut landed = LANDED.lock().unwrap_or_else(PoisonError::into_inner);
    landed.retain(|_, then| at - *then < time::Duration::DAY);
    landed.insert(node.0, at);
}

fn landed_at(node: NodeId) -> Option<OffsetDateTime> {
    LANDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&node.0)
        .copied()
}

/// Whether the room cadence (D178) holds the save `write` of `node` back at `now`: a room's
/// checkpoint (`write.room`) of a file with an open live room is committed at most every
/// `github_room_commit_every`, counted from the later
/// of the first checkpoint the waiting save holds (its `first_staged_at`) and the file's last
/// landed commit, so two commits of one open room are always at least that far apart.
fn room_holds(
    state: &AppState,
    node: NodeId,
    write: &records::PendingWrite,
    now: OffsetDateTime,
) -> bool {
    let since = landed_at(node).map_or(write.first_staged_at, |landed| {
        landed.max(write.first_staged_at)
    });
    write.room
        && in_open_room(state, node)
        && since + span(state.config().github_room_commit_every) > now
}

/// Whether `entry` makes its library's window due now (D178): the save of a room whose last
/// person left, or of an open room whose cadence has passed. Neither waits for the quiet time a
/// room's steady checkpoints would never leave.
fn room_due(state: &AppState, entry: &QueueEntry, now: OffsetDateTime) -> bool {
    let Queued::Content(write) = &entry.what else {
        return false;
    };
    write.room
        && (left_room(entry.node)
            || (in_open_room(state, entry.node) && !room_holds(state, entry.node, write, now)))
}

/// Test hook: the libraries whose outside versions fail to be kept, as the content store failing
/// would.
static KEEP_FAILS: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// While `fails`, every outside version the sync keeps for `library` fails as if the content
/// store could not take it (tests only).
pub fn set_keep_fails_for_tests(library: NodeId, fails: bool) {
    let mut set = KEEP_FAILS.lock().unwrap_or_else(PoisonError::into_inner);
    if fails {
        set.insert(library.0);
    } else {
        set.remove(&library.0);
    }
}

/// Test hook: the libraries whose next turn stops right after the branch moved, as a restart
/// between the move and the finish would.
static CRASH_AFTER_MOVE: LazyLock<Mutex<HashSet<Uuid>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Makes `library`'s next turn stop right after its branch moved, before its entries are
/// finished, as a restart there would (tests only).
pub fn stop_after_next_move_for_tests(library: NodeId) {
    CRASH_AFTER_MOVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0);
}

/// Per library, the fence of its sender: held for a whole turn, and by a switch back to
/// read-only from before it drops the waiting changes until the mode has changed. A turn never
/// overlaps a switch, so a change the switch discards never lands on the branch after it.
static SENDING: LazyLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The sender fence of `library` (see [`SENDING`]).
pub(crate) fn sending_fence(library: NodeId) -> Arc<tokio::sync::Mutex<()>> {
    Arc::clone(
        SENDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(library.0)
            .or_default(),
    )
}

/// The notice given when a paused turn is reached and the one that lets it go.
type Pause = (Arc<Notify>, Arc<Notify>);

/// Per library, a turn paused once its commits are made, before the branch moves (tests only).
static BEFORE_MOVE: LazyLock<Mutex<HashMap<Uuid, Pause>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses `library`'s next turn once its commits are made, before the branch moves (tests
/// only). Answers the notice given when it is reached and the one that lets it go.
pub fn pause_before_next_move_for_tests(library: NodeId) -> Pause {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    BEFORE_MOVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

/// Waits at `library`'s before-the-move gate, if a test set one.
async fn before_move_gate(library: NodeId) {
    let gate = BEFORE_MOVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

/// Per library, a sync paused before it takes an outside version of a file in (tests only).
static BEFORE_NEW_VERSION: LazyLock<Mutex<HashMap<Uuid, Pause>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses `library`'s next sync before it takes an outside version of a file in, after its
/// listing (tests only). Answers the notice given when it is reached and the one that lets it go.
pub fn pause_before_next_new_version_for_tests(library: NodeId) -> Pause {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    BEFORE_NEW_VERSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

/// Waits at `library`'s before-a-new-version gate, if a test set one.
pub(crate) async fn before_new_version_gate(library: NodeId) {
    let gate = BEFORE_NEW_VERSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

/// Why an outside version could not be kept: the sync stops, so nothing goes on top of it.
const NOT_KEPT: &str = "A version changed on GitHub could not be kept in History, so nothing was \
     changed. ShareCraft tries again at the next update.";

/// Keeps every outside change in `entries` (a read-and-write library's listing at `commit`, by
/// `author`) to a file whose change waits in the queue: its bytes go to the content store and
/// into the file's History as a covered version (`github.covered`, labelled with the outside Git
/// blob id, so it is kept once and named by the commit that goes on top of it, also after a
/// restart); ShareCraft's version goes on top when its commit is made.
///
/// # Errors
/// When any of them could not be read from GitHub or kept (the content store or the records
/// failed): the sync stops before it records the new head, so the sender builds nothing on top
/// of a version not kept. A file over [`MAX_FILE_BYTES`] is left in Git's own history.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cover_outside_changes(
    state: &AppState,
    library: NodeId,
    repo: &RepoRef,
    token: Option<&Secret>,
    commit: &str,
    author: Option<&str>,
    entries: &[crate::source::TreeEntry],
) -> Result<(), &'static str> {
    let db = state.db();
    let not_kept = |e: &dyn std::fmt::Display| {
        eprintln!("sharecraft-server: an outside version could not be kept: {e}");
        NOT_KEPT
    };
    let items = db.source_items(library).await.map_err(|e| not_kept(&e))?;
    let queued = db.queued_nodes(library).await.map_err(|e| not_kept(&e))?;
    if queued.nodes.is_empty() {
        return Ok(());
    }
    let waiting: HashMap<&str, &records::SourceItem> = items
        .iter()
        .filter(|item| queued.nodes.contains(&item.node) && item.blob_sha.is_some())
        .filter_map(|item| item.remote_id.as_deref().map(|path| (path, item)))
        .collect();
    for entry in entries {
        let Some(path) = entry.remote_id.as_deref() else {
            continue;
        };
        let Some(item) = waiting.get(path) else {
            continue;
        };
        if item.blob_sha.as_deref() == Some(entry.sha.as_str()) {
            continue;
        }
        let versions = db.versions_of(item.node).await.map_err(|e| not_kept(&e))?;
        let known =
            covered_since_sent(&versions).any(|v| v.label.as_deref() == Some(entry.sha.as_str()));
        if known {
            continue;
        }
        let bytes = match state
            .github()
            .blob(repo, &entry.sha, token, MAX_FILE_BYTES)
            .await
        {
            Ok(bytes) => bytes,
            Err(GithubError::TooLarge) => {
                eprintln!(
                    "sharecraft-server: an outside version over 50 MiB stays in Git's history only"
                );
                continue;
            }
            Err(e) => return Err(not_kept(&e)),
        };
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if KEEP_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&library.0)
        {
            return Err(not_kept(&"the content store failed (test)"));
        }
        let held = state
            .blobs()
            .write_bytes(bytes)
            .await
            .map_err(|e| not_kept(&e))?;
        let outside = Outside {
            library,
            node: item.node,
            path,
            sha: &entry.sha,
            commit,
            author,
        };
        keep_outside(state, &outside, held.blob(), size)
            .await
            .map_err(|e| not_kept(&e))?;
        drop(held);
    }
    Ok(())
}

/// An outside version of a file of a read-and-write GitHub library, as the sync lists it.
pub(crate) struct Outside<'a> {
    pub(crate) library: NodeId,
    pub(crate) node: NodeId,
    /// Where it is below the library's folder.
    pub(crate) path: &'a str,
    /// Its Git blob id.
    pub(crate) sha: &'a str,
    /// The commit the sync lists, and that commit's author.
    pub(crate) commit: &'a str,
    pub(crate) author: Option<&'a str>,
}

/// Keeps `outside` (its bytes `blob`, already stored and held by the caller) in the file's
/// History as a covered version, labelled with its Git blob id and named by `commit`, and records
/// `github.covered`: ShareCraft's waiting change goes on top of it.
pub(crate) async fn keep_outside(
    state: &AppState,
    outside: &Outside<'_>,
    blob: revisions::BlobRef,
    size: u64,
) -> Result<(), records::DbError> {
    let version = NewVersion {
        library: outside.library,
        node: outside.node,
        graph_version: Some(outside.commit),
        label: Some(outside.sha),
        size,
        modified_ns: None,
        modified_by: outside.author,
        by_user: None,
        blob: Some(blob),
        reason: VersionReason::Covered,
        covered: true,
        now: OffsetDateTime::now_utc(),
    };
    state.db().record_version(&version).await?;
    state.events().emit(NewEvent {
        kind: "github.covered",
        actor: None,
        subject: None,
        document: Some(collab_core::ids::DocId(outside.node.0)),
        node: Some(outside.library),
        detail: serde_json::json!({ "path": outside.path, "commit": outside.commit }),
    });
    Ok(())
}

/// The covered versions among `versions` (a file's History) kept since its last version sent: an
/// outside version is kept once until ShareCraft's next commit of the file, and again when GitHub
/// goes back to it after that.
pub(crate) fn covered_since_sent(
    versions: &[records::SourceVersion],
) -> impl Iterator<Item = &records::SourceVersion> {
    let sent = versions
        .iter()
        .filter(|v| v.reason == VersionReason::Sent)
        .map(|v| v.recorded_at)
        .max();
    versions
        .iter()
        .filter(move |v| v.covered && sent.is_none_or(|sent| v.recorded_at > sent))
}

/// The covered versions the commit of `saves` names, as `(path, "a1b2c3d by Name")`: each outside
/// version kept since the file's last version sent, from its History (so a restart forgets
/// none); `path` is where the commit puts the file.
async fn covered_of(
    state: &AppState,
    view: &View,
    saves: &[Save],
) -> Result<Vec<(String, String)>, records::DbError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for save in saves {
        if !seen.insert(save.node) {
            continue;
        }
        let versions = state.db().versions_of(save.node).await?;
        let sent = versions
            .iter()
            .filter(|v| v.reason == VersionReason::Sent)
            .map(|v| v.recorded_at)
            .max();
        let path = view
            .items
            .get(&save.node)
            .and_then(|item| item.branch.clone().or_else(|| Some(item.path.clone())))
            .unwrap_or_default();
        let mut covered: Vec<&records::SharePointVersion> = versions
            .iter()
            .filter(|v| v.covered && v.label.is_some() && v.graph_version.is_some())
            .filter(|v| sent.is_none_or(|sent| v.recorded_at > sent))
            .collect();
        covered.sort_by_key(|v| v.recorded_at);
        for v in covered {
            let commit = v.graph_version.as_deref().unwrap_or_default();
            let short = commit.get(..7).unwrap_or(commit);
            let from = match v.modified_by.as_deref() {
                Some(author) => format!("{short} by {author}"),
                None => short.to_owned(),
            };
            out.push((path.clone(), from));
        }
    }
    Ok(out)
}

/// The other people who edited the files of `saves` in a live room since each file's last commit
/// (D178), as `(name, no-mail address)`, without `by`, in the order they first edited: the
/// authors of the room's own Git revisions from the saved bytes back to the last version sent (or
/// to a version the room did not write, such as one taken from GitHub). A save that is not a
/// room's (an upload, a restore, a file session's save: `room` is not set on its queued change)
/// names nobody, also when its bytes are bytes a room once had. Read from Git, so a restart
/// forgets no one; a failure to read is logged and names nobody.
async fn room_editors(state: &AppState, saves: &[Save], by: UserId) -> Vec<(String, String)> {
    let mut out: Vec<(UserId, String)> = Vec::new();
    for save in saves.iter().filter(|save| save.room) {
        let doc = collab_core::ids::DocId(save.node.0);
        let store = Arc::clone(state.checkpointer());
        let history = match tokio::task::spawn_blocking(move || store.history(doc)).await {
            Ok(Ok(history)) => history,
            Ok(Err(e)) => {
                eprintln!("sharecraft-server: a file's live history could not be read: {e}");
                continue;
            }
            Err(e) => {
                eprintln!("sharecraft-server: a file's live history could not be read: {e}");
                continue;
            }
        };
        let sent = match state.db().versions_of(save.node).await {
            Ok(versions) => versions
                .into_iter()
                .filter(|v| v.reason == VersionReason::Sent)
                .max_by_key(|v| v.recorded_at)
                .and_then(|v| v.sha256),
            Err(e) => {
                eprintln!("sharecraft-server: a file's sent versions could not be read: {e}");
                continue;
            }
        };
        let saved = history
            .iter()
            .rposition(|info| info.blob.is_some_and(|blob| blob.sha256 == save.sha256));
        let Some(saved) = saved else {
            continue;
        };
        let mut editors: Vec<(UserId, String)> = Vec::new();
        for info in history.get(..=saved).unwrap_or_default().iter().rev() {
            if info.blob.map(|blob| blob.sha256) == sent
                || !crate::live_store::written_by_room(info)
            {
                break;
            }
            for author in info.authors.iter().rev() {
                if let Ok(id) = Uuid::parse_str(&author.id) {
                    editors.push((UserId(id), author.name.clone()));
                }
            }
        }
        // Oldest first, each person once.
        for (id, name) in editors.into_iter().rev() {
            if id != by && !out.iter().any(|(seen, _)| *seen == id) {
                out.push((id, name));
            }
        }
    }
    let mut named = Vec::with_capacity(out.len());
    for (id, credited) in out {
        let name = match state.db().user(id).await {
            Ok(Some(user)) => user.name,
            _ => credited,
        };
        named.push((name, author_email(id)));
    }
    named
}

/// One library's connection for a turn.
struct Conn {
    config: SourceConfig,
    repo: RepoRef,
    token: Secret,
    key: Uuid,
    last_commit: Option<String>,
}

async fn connect(state: &AppState, library: NodeId) -> Option<Conn> {
    let (config, status) = match state.db().source_of(library).await {
        Ok(Some(found)) => found,
        Ok(None) => return None,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a GitHub library's connection: {e}");
            return None;
        }
    };
    let repo = RepoRef::parse(&format!("{}/{}", config.owner, config.repo)).ok()?;
    let token = match crate::source_sync::token_of(state, &config).await {
        Ok(Some(token)) => token,
        Ok(None) => return None,
        Err(e) => {
            eprintln!("sharecraft-server: cannot open a GitHub library's token: {e}");
            return None;
        }
    };
    let key = config.token.map_or(library.0, |id| id.0);
    Some(Conn {
        last_commit: status.last_commit.clone(),
        config,
        repo,
        token,
        key,
    })
}

/// How a turn ended early.
enum Halt {
    /// Away (recorded), or failed: nothing more this turn.
    Stop,
    /// The branch moved: the sync takes it, and the commits are made again on it.
    Rebuild,
}

/// What failed while the commits were made: the library goes away, the commits are made again
/// on the moved head, or the run's entries fail.
async fn answer(
    state: &AppState,
    library: NodeId,
    run: &[i64],
    e: &GithubError,
    now: OffsetDateTime,
) -> Halt {
    match github_disposition(e) {
        GithubDisposition::Away(reason, until) => {
            write_queue::go_away(state, library, QueueKind::GitHub, reason, until, now).await;
        }
        GithubDisposition::Rebuild => return Halt::Rebuild,
        GithubDisposition::Fail(why) => {
            // Only the entry fails; what depends on it waits behind it (D182).
            for seq in run {
                if let Err(e) = state.db().fail_entry(*seq, &why).await {
                    eprintln!("sharecraft-server: cannot record a failed change: {e}");
                }
            }
            state.events().emit(NewEvent {
                kind: "github.write_failed",
                actor: None,
                subject: None,
                document: None,
                node: Some(library),
                detail: serde_json::json!({ "entries": run.len(), "error": why }),
            });
        }
    }
    Halt::Stop
}

/// Waits for the token's pacer; past the hour's count the library is away until it renews.
async fn paced(
    state: &AppState,
    library: NodeId,
    conn: &Conn,
    now: OffsetDateTime,
) -> Result<(), Halt> {
    let cfg = state.config();
    match pace(conn.key, cfg.github_pace_gap, cfg.github_pace_hourly).await {
        Ok(()) => Ok(()),
        Err(until) => {
            write_queue::go_away(
                state,
                library,
                QueueKind::GitHub,
                records::AwayReason::Throttled,
                Some(until),
                now,
            )
            .await;
            Err(Halt::Stop)
        }
    }
}

/// The entries of `queue` that may go now, in queue order: a failed or waiting entry, one still
/// being scanned, one held back until later, and everything that depends on any of them stay.
/// An infected change is withdrawn, and one the scanner cannot check fails. Also how many
/// entries were acted on. A room's change its cadence holds back stays too, unless someone
/// asked to update now (`asked`).
async fn ready(
    state: &AppState,
    library: NodeId,
    queue: &[QueueEntry],
    now: OffsetDateTime,
    asked: bool,
) -> Option<(Vec<QueueEntry>, usize)> {
    let db = state.db();
    let ancestors = match write_queue::ancestors_of(state, library, queue).await {
        Ok(found) => found,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read where queued items are: {e}");
            return None;
        }
    };
    let below = write_queue::below_of(&ancestors);
    let mut sorted: Vec<QueueEntry> = queue.to_vec();
    sorted.sort_by_key(|entry| entry.seq);
    let mut held: HashSet<i64> = HashSet::new();
    let mut acted = 0;
    for entry in &sorted {
        if held.contains(&entry.seq) {
            continue;
        }
        // A write of a DriveCraft sync run waits for its run to end, or to be quiet for two
        // minutes (D261), unless someone asked to update now.
        let hold = (!asked && crate::sync_runs::holds(entry, now))
            || match &entry.what {
                Queued::Content(write) => {
                    if write_queue::stuck(entry)
                        || write.next_try_at.is_some_and(|at| at > now)
                        || (!asked && room_holds(state, entry.node, write, now))
                    {
                        true
                    } else {
                        match db.availability(&write.blob.sha256).await {
                            Ok(None) => false,
                            Ok(Some(ScanState::Infected)) => {
                                if let Err(e) = db.drop_entries(&[entry.seq]).await {
                                    eprintln!(
                                        "sharecraft-server: cannot withdraw an infected change: {e}"
                                    );
                                }
                                acted += 1;
                                true
                            }
                            Ok(Some(ScanState::TooLarge)) => {
                                if let Err(e) = db.fail_entry(entry.seq, SCAN_TOO_LARGE).await {
                                    eprintln!(
                                        "sharecraft-server: cannot record a failed change: {e}"
                                    );
                                }
                                acted += 1;
                                true
                            }
                            Ok(Some(_)) | Err(_) => true,
                        }
                    }
                }
                Queued::Op { next_try_at, .. } => {
                    write_queue::stuck(entry) || next_try_at.is_some_and(|at| at > now)
                }
            };
        if hold {
            held.insert(entry.seq);
            held.extend(write_queue::dependents(&sorted, entry.seq, &below));
        }
    }
    let ready = sorted
        .into_iter()
        .filter(|entry| !held.contains(&entry.seq))
        .collect();
    Some((ready, acted))
}

/// `run` (the entries of one person, in queue order) cut into commits by sync run (D261).
fn split_by_sync_run(run: Vec<&QueueEntry>) -> Vec<Vec<&QueueEntry>> {
    cut_by_run(run, crate::sync_runs::id_of)
}

/// [`split_by_sync_run`] with `id_of` naming the run of an entry. Each run, and the entries of no
/// run, make a commit of their own, in order of first appearance, even when their entries are
/// interleaved in the queue, unless one item has entries of two runs (one may depend on the
/// other): then each stretch of one run in queue order is a commit.
fn cut_by_run<'a>(
    run: Vec<&'a QueueEntry>,
    id_of: impl Fn(&QueueEntry) -> Option<Uuid>,
) -> Vec<Vec<&'a QueueEntry>> {
    let ids: Vec<Option<Uuid>> = run.iter().map(|entry| id_of(entry)).collect();
    let mut owner: HashMap<NodeId, Option<Uuid>> = HashMap::new();
    let shared = run
        .iter()
        .zip(&ids)
        .any(|(entry, id)| *owner.entry(entry.node).or_insert(*id) != *id);
    let mut out: Vec<Vec<&QueueEntry>> = Vec::new();
    let mut places: HashMap<Option<Uuid>, usize> = HashMap::new();
    let mut last = None;
    for (entry, id) in run.into_iter().zip(ids) {
        let at = if shared {
            (last == Some(id)).then(|| out.len().saturating_sub(1))
        } else {
            places.get(&id).copied()
        };
        match at.and_then(|at| out.get_mut(at)) {
            Some(group) => group.push(entry),
            None => {
                places.insert(id, out.len());
                out.push(vec![entry]);
            }
        }
        last = Some(id);
    }
    out
}

/// A content change read for planning.
struct Save {
    seq: i64,
    node: NodeId,
    sha256: [u8; 32],
    size: u64,
    git_sha: String,
    blob: revisions::BlobRef,
    /// The change is a live room's checkpoint (`PendingWrite::room`).
    room: bool,
}

/// The planning steps of `run`, and its saves.
async fn steps_of(
    state: &AppState,
    run: &[&QueueEntry],
) -> Result<(Vec<Step>, Vec<Save>), (i64, &'static str)> {
    let mut steps = Vec::new();
    let mut saves = Vec::new();
    for entry in run {
        let seq = entry.seq;
        let node = entry.node;
        match &entry.what {
            Queued::Content(write) => {
                let path = state.blobs().store().path_of(&write.blob.sha256);
                let Ok(bytes) = tokio::fs::read(&path).await else {
                    return Err((seq, CONTENT_MISSING));
                };
                let git_sha = git_blob_id(&bytes);
                steps.push(Step::Save {
                    seq,
                    node,
                    path: write.path.clone(),
                    sha256: write.blob.sha256,
                    size: write.blob.size,
                    git_sha: git_sha.clone(),
                    text: inline_text(&bytes),
                });
                saves.push(Save {
                    seq,
                    node,
                    sha256: write.blob.sha256,
                    size: write.blob.size,
                    git_sha,
                    blob: write.blob,
                    room: write.room,
                });
            }
            Queued::Op {
                kind, name, parent, ..
            } => steps.push(match kind {
                OpKind::Folder => Step::Folder {
                    seq,
                    node,
                    parent: *parent,
                    name: name.clone().unwrap_or_default(),
                },
                OpKind::Rename => Step::Rename {
                    seq,
                    node,
                    parent: *parent,
                    name: name.clone().unwrap_or_default(),
                },
                OpKind::Delete | OpKind::Purge => Step::Delete { seq, node },
                OpKind::Restore => Step::Restore { seq, node },
            }),
        }
    }
    Ok((steps, saves))
}

/// One commit made in a turn.
struct Made {
    commit: String,
    parent: String,
    by: UserId,
    seqs: Vec<i64>,
}

/// Sends what waits in the GitHub library `library` at `now`, as commits; how many entries were
/// acted on (sent, failed or withdrawn).
pub(crate) async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    let probing = match write_queue::away_gate(state, library, now).await {
        Gate::Skip => return 0,
        Gate::Probe => true,
        Gate::Normal => false,
    };
    // Held for the whole turn: the switch back to read-only waits for it, so nothing it
    // discards can land on the branch after it (see `sending_fence`).
    let _sending = sending_fence(library).lock_owned().await;
    let db = state.db();
    let queue = match db.write_queue(library).await {
        Ok(queue) => queue,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's write queue: {e}");
            return 0;
        }
    };
    if queue.is_empty() {
        return 0;
    }
    // "Update now" also lets a room's change go before its cadence has passed.
    let asked = asked_now(library);
    let Some((ready, mut acted)) = ready(state, library, &queue, now, asked).await else {
        if asked {
            update_now(library);
        }
        return 0;
    };
    // A sync run that was ended goes at once, without the quiet time (D261).
    let flush = asked
        || ready
            .iter()
            .any(|entry| room_due(state, entry, now) || crate::sync_runs::finished(entry));
    if ready.is_empty() || !(probing || window_due(&ready, now, state.config(), flush)) {
        return acted;
    }
    // Claimed while they are sent, so a discard never undoes one meanwhile; one withdrawn since
    // the queue was read is not sent.
    let mut claims = Vec::new();
    let mut taken = Vec::new();
    for entry in ready {
        let deleting = matches!(
            entry.what,
            Queued::Op {
                kind: OpKind::Delete,
                ..
            }
        );
        let claim = if deleting {
            write_queue::claim_delete(state, library, entry.seq).await
        } else {
            write_queue::claim_entry(state, library, entry.seq).await
        };
        if let Some(claim) = claim {
            claims.push(claim);
            taken.push(entry);
        }
    }
    if taken.is_empty() {
        return acted;
    }
    let cfg = state.config();
    let mut turn = Turn {
        uploaded: uploaded_of(library),
        ..Turn::default()
    };
    for attempt in 0..=cfg.github_move_retries {
        match send(state, library, &taken, now, &mut turn).await {
            Ok(sent) => {
                acted += sent;
                // A room's last save is sent: its room counts the cadence again, from now. A save
                // staged while this one was sent (a late checkpoint of an emptied room) still
                // waits, and an emptied room's goes at the next turn as before.
                for entry in &taken {
                    if matches!(entry.what, Queued::Content(_)) {
                        note_landed(entry.node, now);
                        match state.db().pending_write(entry.node).await {
                            Ok(None) => room_active(entry.node),
                            Ok(Some(_)) => {}
                            Err(e) => eprintln!(
                                "sharecraft-server: whether a room's save still waits could not \
                                 be read: {e}"
                            ),
                        }
                    }
                }
                if probing {
                    // A commit went through: away for any reason, the library is back.
                    if let Err(e) = state.db().set_github_rule(library, None).await {
                        eprintln!("sharecraft-server: cannot clear a branch's rule: {e}");
                    }
                    write_queue::back(state, library, QueueKind::GitHub).await;
                }
                break;
            }
            Err(Halt::Stop) => break,
            Err(Halt::Rebuild) => {
                // Never by force: the sync takes what moved the branch, and the commits are
                // made again on top of it (D180, D184).
                if let Err(e) = crate::source_sync::sync_once(state, library, now).await {
                    eprintln!("sharecraft-server: a moved GitHub branch could not be synced: {e}");
                }
                if attempt == cfg.github_move_retries {
                    defer_all(state, &taken, now + span(cfg.github_move_wait)).await;
                }
            }
        }
    }
    drop(claims);
    for entry in turn.dropped_deletes {
        acted += drop_delete(state, library, &entry).await;
    }
    acted
}

/// The blobs sent for each library's commits not made yet, with when: a turn that stops part way
/// (the token's hourly count spent, say) carries on at the next one from where it stopped, so a
/// batch of more blobs than one hour's count still goes, over several hours. Forgotten once the
/// commits land, and after a day (GitHub may let go of a blob no commit names).
static UPLOADED: LazyLock<Mutex<HashMap<Uuid, HashMap<String, OffsetDateTime>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn uploaded_of(library: NodeId) -> HashSet<String> {
    let now = OffsetDateTime::now_utc();
    let mut all = UPLOADED.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(sent) = all.get_mut(&library.0) else {
        return HashSet::new();
    };
    sent.retain(|_, at| now - *at < time::Duration::DAY);
    sent.keys().cloned().collect()
}

fn note_uploaded(library: NodeId, git_sha: &str) {
    UPLOADED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(library.0)
        .or_default()
        .insert(git_sha.to_owned(), OffsetDateTime::now_utc());
}

fn forget_uploaded(library: NodeId) {
    UPLOADED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
}

/// What a turn carries from one try to the next.
#[derive(Default)]
struct Turn {
    /// The commits are made again on a moved branch.
    rebuilt: bool,
    /// Blobs sent this turn: never sent twice.
    uploaded: HashSet<String>,
    /// Deletes of files GitHub changed meanwhile: dropped once the claims end.
    dropped_deletes: Vec<QueueEntry>,
}

/// Every entry of `taken` waits until `until` (the branch kept moving).
async fn defer_all(state: &AppState, taken: &[QueueEntry], until: OffsetDateTime) {
    let db = state.db();
    for entry in taken {
        let done = match &entry.what {
            Queued::Content(write) => db
                .defer_write(entry.node, &write.blob.sha256, until)
                .await
                .map(|_| ()),
            Queued::Op { .. } => db.defer_op(entry.seq, until).await,
        };
        if let Err(e) = done {
            eprintln!("sharecraft-server: cannot hold a queued change back: {e}");
        }
    }
}

/// A delete of a file GitHub changed meanwhile is dropped (D180): the file comes back in
/// ShareCraft, and the sync brings GitHub's version (github.delete_dropped).
async fn drop_delete(state: &AppState, library: NodeId, entry: &QueueEntry) -> usize {
    let db = state.db();
    if let Err(e) = db.drop_entries(&[entry.seq]).await {
        eprintln!("sharecraft-server: cannot drop a delete: {e}");
        return 0;
    }
    let mut actors = Vec::new();
    if let Ok(Some(user)) = db.user(entry.by).await {
        actors.push(user);
    }
    if let Ok(Some((config, _))) = db.source_of(library).await
        && let Ok(Some(user)) = db.user(config.connected_by).await
    {
        actors.push(user);
    }
    // A sync meanwhile may have put its folder in the bin too (Git keeps no empty folder, and
    // the file was the folder's last): the folders above it come back first, top down.
    let mut chain = vec![entry.node];
    let mut above = db
        .node(entry.node)
        .await
        .ok()
        .flatten()
        .and_then(|n| n.parent);
    while let Some(parent) = above {
        match db.node(parent).await {
            Ok(Some(found)) if found.deleted => {
                chain.push(parent);
                above = found.parent;
            }
            _ => break,
        }
    }
    // Put back as the bin holds them, queueing nothing: their items keep their places on the
    // branch, so the sync brings GitHub's version of each, and what GitHub added below them.
    for node in chain.into_iter().rev() {
        for actor in actors.iter().filter(|user| !user.disabled) {
            let restore = crate::tree::TreeOp::Restore { id: node };
            match crate::tree::apply(state, actor, restore).await {
                Ok(_) => break,
                Err(e) => eprintln!(
                    "sharecraft-server: a file whose delete was dropped could not be restored: {e:?}"
                ),
            }
        }
        unhold_rows(db, library, node).await;
    }
    state.events().emit(NewEvent {
        kind: "github.delete_dropped",
        actor: None,
        subject: None,
        document: Some(collab_core::ids::DocId(entry.node.0)),
        node: Some(library),
        detail: serde_json::json!({}),
    });
    1
}

/// Puts the tracking rows of `node` (and of everything inside it), kept at the holding path
/// (`.sharecraft-bin/<day>/<node>/<path>`) while it was in the bin, back at its place on the
/// branch: the sync matches them there, so a file keeps its node and takes GitHub's version as a
/// change. Logged, not answered.
async fn unhold_rows(db: &records::Db, library: NodeId, node: NodeId) {
    let rows = match db.source_items(library).await {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("sharecraft-server: the tracking of a restored item could not be read: {e}");
            return;
        }
    };
    let Some(row) = rows.iter().find(|row| row.node == node) else {
        return;
    };
    let held = row.repository_path.trim_end_matches('/');
    let Some(place) = held_place(held, node) else {
        return;
    };
    let mut moves = vec![(held.to_owned(), place.to_owned())];
    if row.blob_sha.is_none() {
        moves.push((format!("{held}/"), format!("{place}/")));
    }
    for (from, to) in moves {
        if let Err(e) = db.move_source_items(library, &from, &to).await {
            eprintln!("sharecraft-server: the tracking of a restored item could not be moved: {e}");
        }
    }
}

/// The place on the branch of the holding path `held` of the bin entry `node`.
fn held_place(held: &str, node: NodeId) -> Option<&str> {
    if !crate::s3_write::is_held_path(held) {
        return None;
    }
    let marker = format!("/{}/", node.0.hyphenated());
    let at = held.find(&marker)?;
    Some(&held[at + marker.len()..])
}

/// Whether a file below `folder` (`""`: anywhere) on the branch is not what ShareCraft recorded:
/// changed on GitHub (another blob than the item's), or added there (no item has it).
fn changed_below(view: &View, folder: &str) -> bool {
    let recorded: HashMap<&str, Option<&str>> = view
        .items
        .values()
        .filter(|item| !item.folder)
        .filter_map(|item| {
            item.branch
                .as_deref()
                .map(|at| (at, item.blob_sha.as_deref()))
        })
        .collect();
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    };
    view.tree
        .entries
        .iter()
        .filter(|(path, (mode, _))| {
            *mode != crate::github::GitMode::Folder && path.starts_with(&prefix)
        })
        .any(|(path, (_, sha))| recorded.get(path.as_str()) != Some(&Some(sha.as_str())))
}

/// The recorded files whose blob on the branch (as `view` leaves it) is not the item's: changed
/// on GitHub while a change above them waited, and carried by ShareCraft's commit.
fn carried(view: &View) -> Vec<(NodeId, String)> {
    view.items
        .iter()
        .filter(|(_, item)| !item.folder)
        .filter_map(|(node, item)| {
            let at = item.branch.as_deref()?;
            let (_, sha) = view.tree.entries.get(at)?;
            (item.blob_sha.as_deref() != Some(sha.as_str())).then(|| (*node, sha.clone()))
        })
        .collect()
}

/// Takes GitHub's content of each file of `carried` (see [`carried`]) as the file's current
/// content, as a sync would: it shows in ShareCraft, and a later save goes on top of it. One that
/// cannot be read now is left to the next sync, which reads the branch in full.
async fn take_carried(state: &AppState, conn: &Conn, carried: &[(NodeId, String)]) {
    let db = state.db();
    for (node, sha) in carried {
        let bytes = match state
            .github()
            .blob(&conn.repo, sha, Some(&conn.token), MAX_FILE_BYTES)
            .await
        {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("sharecraft-server: a file GitHub changed could not be read: {e}");
                continue;
            }
        };
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let held = match state.blobs().write_bytes(bytes).await {
            Ok(held) => held,
            Err(e) => {
                eprintln!("sharecraft-server: a file GitHub changed could not be kept: {e}");
                continue;
            }
        };
        let taken = async {
            db.hold_github_content(
                *node,
                &records::new_external_revision(),
                &held.blob(),
                OffsetDateTime::now_utc(),
            )
            .await?;
            db.set_github_blob(*node, sha, size).await
        };
        if let Err(e) = taken.await {
            eprintln!("sharecraft-server: a file GitHub changed could not be recorded: {e}");
        }
        drop(held);
    }
}

/// Makes the commits of `taken` and moves the branch; finishes the entries.
async fn send(
    state: &AppState,
    library: NodeId,
    taken: &[QueueEntry],
    now: OffsetDateTime,
    turn: &mut Turn,
) -> Result<usize, Halt> {
    let db = state.db();
    let Some(conn) = connect(state, library).await else {
        return Err(Halt::Stop);
    };
    let github = state.github();
    let folder = conn.config.folder.trim_matches('/').to_owned();
    let (head, head_tree) = match github
        .head(&conn.repo, &conn.config.branch, Some(&conn.token), None)
        .await
    {
        Ok(Head::Moved { commit, tree, .. }) => (commit, tree),
        Ok(Head::NotModified) => return Err(Halt::Stop),
        Err(e) => return Err(answer(state, library, &[], &e, now).await),
    };
    let ours = match db.is_our_commit(library, &head).await {
        Ok(ours) => ours,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read ShareCraft's commits: {e}");
            return Err(Halt::Stop);
        }
    };
    if conn.last_commit.as_deref() != Some(head.as_str()) && !ours {
        // Moved outside: the sync takes it first, then the commits go on top of it.
        return Err(Halt::Rebuild);
    }
    if conn.last_commit.as_deref() != Some(head.as_str()) {
        // ShareCraft's own commits landed and their entries were not finished (a restart
        // between the move and the finish): what they did is finished as recorded before the
        // move, before anything is judged against the branch (a rename that landed is not taken
        // for one GitHub undid); then the turn starts again with what still waits.
        match db.github_landing(library, &head).await {
            Ok(Some(recorded)) => match serde_json::from_value::<Landing>(recorded) {
                Ok(landing) => {
                    finish(state, library, &landing, &head, now).await?;
                    return Err(Halt::Rebuild);
                }
                Err(e) => {
                    eprintln!("sharecraft-server: a landed commit's record is unreadable: {e}")
                }
            },
            Ok(None) => {}
            Err(e) => {
                eprintln!("sharecraft-server: cannot read ShareCraft's commits: {e}");
                return Err(Halt::Stop);
            }
        }
    }
    // Only what still waits: entries finished meanwhile (by a landed commit above) are not sent
    // again.
    let waiting: HashSet<i64> = match db.write_queue(library).await {
        Ok(queue) => queue.iter().map(|entry| entry.seq).collect(),
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's write queue: {e}");
            return Err(Halt::Stop);
        }
    };
    let still: Vec<QueueEntry> = taken
        .iter()
        .filter(|entry| waiting.contains(&entry.seq))
        .cloned()
        .collect();
    let taken = still.as_slice();
    let listing = match github
        .tree_index(&conn.repo, &head_tree, Some(&conn.token))
        .await
    {
        Ok(listing) => listing,
        Err(e) => return Err(answer(state, library, &[], &e, now).await),
    };
    let recorded = match db.source_items(library).await {
        Ok(items) => items,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's items: {e}");
            return Err(Halt::Stop);
        }
    };
    let mut view = View {
        library,
        tree: BranchTree::of(&listing, &folder),
        items: HashMap::new(),
        blobs: HashSet::new(),
    };
    let executables = match db.github_executables(library).await {
        Ok(found) => found,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's items: {e}");
            return Err(Halt::Stop);
        }
    };
    for item in &recorded {
        if let Some(sha) = &item.blob_sha {
            view.blobs.insert(sha.clone());
        }
        // Off the branch: whether it is in the bin on its own (a folder's restore leaves it).
        let binned = item.remote_id.is_none()
            && match db.node(item.node).await {
                Ok(found) => found.is_none_or(|node| node.deleted),
                Err(e) => {
                    eprintln!("sharecraft-server: cannot read a library's items: {e}");
                    return Err(Halt::Stop);
                }
            };
        view.items.insert(
            item.node,
            ItemAt {
                branch: item.remote_id.clone(),
                path: item.repository_path.clone(),
                blob_sha: item.blob_sha.clone(),
                folder: item.blob_sha.is_none(),
                binned,
                executable: executables.contains(&item.node),
            },
        );
    }
    let before = view.tree.clone();
    view.blobs.extend(turn.uploaded.iter().cloned());
    let start: HashMap<NodeId, Option<String>> = view
        .items
        .iter()
        .map(|(node, item)| (*node, item.branch.clone()))
        .collect();
    // What GitHub changed meanwhile decides some entries first (D180): a rename of something
    // GitHub deleted is dropped; a delete of a file GitHub changed is dropped and the file comes
    // back; a save of a file GitHub deleted writes it back.
    let mut kept: Vec<QueueEntry> = Vec::new();
    let mut recreated: Vec<NodeId> = Vec::new();
    let mut dropped = 0;
    for entry in taken {
        if turn.dropped_deletes.iter().any(|d| d.seq == entry.seq) {
            // Dropped on an earlier try of this turn: restored once, when the claims end.
            continue;
        }
        let item = view.items.get(&entry.node);
        let at = item.and_then(|item| item.branch.clone());
        let on_branch = at
            .as_ref()
            .and_then(|path| view.tree.entries.get(path).cloned());
        match &entry.what {
            Queued::Op {
                kind: OpKind::Rename,
                ..
            } if at.is_some() && on_branch.is_none() => {
                if let Err(e) = db.drop_entries(&[entry.seq]).await {
                    eprintln!("sharecraft-server: cannot drop a rename: {e}");
                    return Err(Halt::Stop);
                }
                state.events().emit(NewEvent {
                    kind: "github.rename_dropped",
                    actor: None,
                    subject: None,
                    document: None,
                    node: Some(library),
                    detail: serde_json::json!({ "node": entry.node.0.to_string() }),
                });
                dropped += 1;
            }
            Queued::Op {
                kind: OpKind::Delete,
                ..
            } if item.is_some_and(|item| !item.folder)
                && on_branch.as_ref().is_some_and(|(_, sha)| {
                    item.and_then(|item| item.blob_sha.as_deref()) != Some(sha.as_str())
                }) =>
            {
                turn.dropped_deletes.push(entry.clone());
            }
            // A delete of a folder in which GitHub changed or added a file meanwhile is dropped
            // the same way: the folder comes back, and the sync brings GitHub's files into it.
            Queued::Op {
                kind: OpKind::Delete,
                ..
            } if item.is_some_and(|item| item.folder)
                && at
                    .as_deref()
                    .is_some_and(|folder| changed_below(&view, folder)) =>
            {
                turn.dropped_deletes.push(entry.clone());
            }
            Queued::Content(_) => {
                if at.is_some() && on_branch.is_none() {
                    recreated.push(entry.node);
                }
                kept.push(entry.clone());
            }
            _ => kept.push(entry.clone()),
        }
    }
    let taken = kept.as_slice();
    // Plan every run first: a content missing fails its entry, and the turn ends.
    let mut plans: Vec<(UserId, Planned, Vec<Save>)> = Vec::new();
    for run in runs_by_person(taken)
        .into_iter()
        .flat_map(split_by_sync_run)
    {
        let (steps, saves) = match steps_of(state, &run).await {
            Ok(found) => found,
            Err((seq, why)) => {
                if let Err(e) = db.fail_entry(seq, why).await {
                    eprintln!("sharecraft-server: cannot record a failed change: {e}");
                }
                return Ok(1);
            }
        };
        let by = run.first().map_or(UserId(Uuid::nil()), |entry| entry.by);
        plans.push((by, plan_steps(&mut view, &steps), saves));
    }
    // One commit per run that changes the tree, each on the one before.
    let mut parent = head.clone();
    let mut parent_tree = head_tree.clone();
    let mut made: Vec<Made> = Vec::new();
    let mut landed_in: HashMap<i64, String> = HashMap::new();
    for (by, planned, saves) in &plans {
        if planned.changes.is_empty() {
            for seq in &planned.seqs {
                landed_in.insert(*seq, parent.clone());
            }
            continue;
        }
        for upload in planned.uploads.iter().filter(|upload| !upload.inline) {
            if turn.uploaded.contains(&upload.git_sha) {
                continue;
            }
            let Some(save) = saves.iter().find(|save| save.git_sha == upload.git_sha) else {
                continue;
            };
            let Some(held) = state.blobs().hold_stored(save.blob).await else {
                if let Err(e) = db.fail_entry(save.seq, CONTENT_MISSING).await {
                    eprintln!("sharecraft-server: cannot record a failed change: {e}");
                }
                return Ok(1);
            };
            let path = state.blobs().store().path_of(&save.sha256);
            let Ok(bytes) = tokio::fs::read(&path).await else {
                return Err(Halt::Stop);
            };
            drop(held);
            paced(state, library, &conn, now).await?;
            if let Err(e) = github.create_blob(&conn.repo, &conn.token, &bytes).await {
                return Err(answer(state, library, &[save.seq], &e, now).await);
            }
            turn.uploaded.insert(upload.git_sha.clone());
            note_uploaded(library, &upload.git_sha);
        }
        paced(state, library, &conn, now).await?;
        let tree = match github
            .create_tree(
                &conn.repo,
                &conn.token,
                &parent_tree,
                &in_folder(planned.changes.clone(), &folder),
            )
            .await
        {
            Ok(tree) => tree,
            Err(e) => return Err(answer(state, library, &planned.seqs, &e, now).await),
        };
        let name = match db.user(*by).await {
            Ok(Some(user)) => user.name,
            _ => "Someone".to_owned(),
        };
        let covered = match covered_of(state, &view, saves).await {
            Ok(covered) => covered,
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a file's covered versions: {e}");
                return Err(Halt::Stop);
            }
        };
        let editors = room_editors(state, saves, *by).await;
        // The writes of one DriveCraft sync run are named for it (D261).
        let written: Vec<&QueueEntry> = taken
            .iter()
            .filter(|entry| planned.seqs.contains(&entry.seq))
            .collect();
        let text = match crate::sync_runs::device_of(&written) {
            Some(device) => run_message(&name, &device, &planned.lines, &covered),
            None => message(&name, &planned.lines, &covered),
        };
        let text = with_co_authors(text, &editors);
        let email = author_email(*by);
        paced(state, library, &conn, now).await?;
        let commit = match github
            .create_commit(
                &conn.repo,
                &conn.token,
                &crate::github::NewCommit {
                    message: &text,
                    tree: &tree,
                    parent: &parent,
                    author_name: &name,
                    author_email: &email,
                },
            )
            .await
        {
            Ok(commit) => commit,
            Err(e) => return Err(answer(state, library, &planned.seqs, &e, now).await),
        };
        for seq in &planned.seqs {
            landed_in.insert(*seq, commit.clone());
        }
        made.push(Made {
            commit: commit.clone(),
            parent: parent.clone(),
            by: *by,
            seqs: planned.seqs.clone(),
        });
        parent = commit;
        parent_tree = tree;
    }
    let landing = landing_of(&plans, &view, &before, &start, &landed_in);
    if let Some(last) = made.last() {
        // Recorded before the move: a restart after it finds the commits ShareCraft's own, and
        // finishes their entries as they landed.
        for m in &made {
            let record = NewGithubCommit {
                library,
                commit: m.commit.clone(),
                parent: m.parent.clone(),
                by: Some(m.by),
                entries: u32::try_from(m.seqs.len()).unwrap_or(u32::MAX),
                rebuilt: turn.rebuilt,
                made_at: now,
            };
            if let Err(e) = db.record_github_commit(&record).await {
                eprintln!("sharecraft-server: cannot record a GitHub commit: {e}");
                return Err(Halt::Stop);
            }
        }
        let recorded = match serde_json::to_value(&landing) {
            Ok(value) => {
                db.record_github_landing(library, &last.commit, &value)
                    .await
            }
            Err(e) => {
                eprintln!("sharecraft-server: cannot record what a commit does: {e}");
                return Err(Halt::Stop);
            }
        };
        if let Err(e) = recorded {
            eprintln!("sharecraft-server: cannot record what a commit does: {e}");
            return Err(Halt::Stop);
        }
        paced(state, library, &conn, now).await?;
        before_move_gate(library).await;
        // Only a library still read and write has its branch moved: a switch back to read-only
        // made meanwhile leaves the commits unreferenced.
        match db.source_of(library).await {
            Ok(Some((config, _))) if config.mode == SourceMode::ReadWrite => {}
            Ok(_) => {
                if let Err(e) = db.clear_github_landing(library).await {
                    eprintln!("sharecraft-server: cannot let go of what a commit does: {e}");
                }
                return Err(Halt::Stop);
            }
            Err(e) => {
                eprintln!("sharecraft-server: cannot read a library's mode: {e}");
                return Err(Halt::Stop);
            }
        }
        if let Err(e) = github
            .move_branch(&conn.repo, &conn.token, &conn.config.branch, &parent)
            .await
        {
            if e == GithubError::Protected {
                // A rule turned on after the switch: named while the library is away (D181).
                let rule = match github
                    .branch_rules(&conn.repo, &conn.token, &conn.config.branch)
                    .await
                {
                    Ok(rules) => rules.obstacle().map(crate::github_switch::rule_sentence),
                    Err(_) => None,
                }
                .unwrap_or_else(|| PROTECTED.to_owned());
                if let Err(e) = db.set_github_rule(library, Some(&rule)).await {
                    eprintln!("sharecraft-server: cannot record a branch's rule: {e}");
                }
            }
            let halt = answer(state, library, &[], &e, now).await;
            if matches!(halt, Halt::Rebuild) {
                turn.rebuilt = true;
            }
            return Err(halt);
        }
        if CRASH_AFTER_MOVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&library.0)
        {
            return Err(Halt::Stop);
        }
    }
    finish(state, library, &landing, &parent, now).await?;
    take_carried(state, &conn, &carried(&view)).await;
    forget_uploaded(library);
    for node in recreated {
        state.events().emit(NewEvent {
            kind: "github.recreated",
            actor: None,
            subject: None,
            document: Some(collab_core::ids::DocId(node.0)),
            node: Some(library),
            detail: serde_json::json!({}),
        });
    }
    for m in &made {
        state.events().emit(NewEvent {
            kind: "github.committed",
            actor: Some(m.by),
            subject: None,
            document: None,
            node: Some(library),
            detail: serde_json::json!({
                "commit": m.commit,
                "entries": m.seqs.len(),
            }),
        });
    }
    let skipped: usize = plans.iter().map(|(_, p, _)| p.skipped_folders.len()).sum();
    Ok(taken.len().saturating_sub(skipped) + dropped)
}

/// What a turn's commits did, as the entries are finished once the branch has them. Recorded
/// with the last commit before the branch moves (`github_commits.landing`), so a restart between
/// the move and the finish finishes them as they landed (paths included).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Landing {
    /// Each save: its item takes its blob and path, and a `sent` version.
    saves: Vec<LandedSave>,
    /// Each structure change that is done (a new folder still empty stays queued).
    ops: Vec<i64>,
    /// Every item whose place on the branch changed: its path, or none (off the branch).
    places: Vec<(Uuid, Option<String>)>,
    /// The files that left the branch as executables.
    executable: Vec<Uuid>,
    /// The commits carry what GitHub changed that the items do not have yet.
    reread: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct LandedSave {
    node: Uuid,
    sha256: [u8; 32],
    size: u64,
    git_sha: String,
    by: Uuid,
    commit: Option<String>,
    at: Option<String>,
}

/// The [`Landing`] of `plans` on `view` (the branch as the commits leave it; `before` and
/// `start` as it was).
fn landing_of(
    plans: &[(UserId, Planned, Vec<Save>)],
    view: &View,
    before: &BranchTree,
    start: &HashMap<NodeId, Option<String>>,
    landed_in: &HashMap<i64, String>,
) -> Landing {
    let mut landing = Landing {
        // What GitHub changed while the items' own changes waited (kept back by the sync then,
        // and carried by these commits, a folder moved whole say) is not in the items yet: the
        // next sync reads the branch in full, so it shows, and a later save is judged against
        // it (D180).
        reread: changed_below(view, ""),
        ..Landing::default()
    };
    for (by, planned, saves) in plans {
        for save in saves {
            landing.saves.push(LandedSave {
                node: save.node.0,
                sha256: save.sha256,
                size: save.size,
                git_sha: save.git_sha.clone(),
                by: by.0,
                commit: landed_in.get(&save.seq).cloned(),
                at: view
                    .items
                    .get(&save.node)
                    .and_then(|item| item.branch.clone()),
            });
        }
        let saved: HashSet<i64> = saves.iter().map(|save| save.seq).collect();
        let waiting: HashSet<i64> = planned
            .skipped_folders
            .iter()
            .filter_map(|node| planned.folder_seqs.get(node).copied())
            .collect();
        landing.ops.extend(
            planned
                .seqs
                .iter()
                .filter(|seq| !saved.contains(seq) && !waiting.contains(seq)),
        );
    }
    for (node, item) in &view.items {
        let was = start.get(node).cloned().flatten();
        if was == item.branch {
            continue;
        }
        landing.places.push((node.0, item.branch.clone()));
        if item.branch.is_none()
            && was
                .and_then(|path| before.entries.get(&path).map(|(mode, _)| *mode))
                .is_some_and(|mode| mode == crate::github::GitMode::Executable)
        {
            landing.executable.push(node.0);
        }
    }
    landing
}

/// Finishes what `landing` did once the branch is at `head`, under the source lock: each save's
/// item takes its blob and path (and a `sent` version), each structure change is done, and every
/// item's path on the branch is recorded. The landing's record is let go.
async fn finish(
    state: &AppState,
    library: NodeId,
    landing: &Landing,
    head: &str,
    now: OffsetDateTime,
) -> Result<(), Halt> {
    let db = state.db();
    let Some(lock) = crate::source_write::finish_lock(state, library).await else {
        return Err(Halt::Stop);
    };
    let failed = |e: records::DbError| {
        eprintln!("sharecraft-server: cannot record what was committed to GitHub: {e}");
        Halt::Stop
    };
    db.github_sent(library, head, landing.reread)
        .await
        .map_err(failed)?;
    for save in &landing.saves {
        let node = NodeId(save.node);
        db.finish_write_as(
            node,
            &save.sha256,
            &save.git_sha,
            save.size,
            now,
            save.at.as_deref(),
        )
        .await
        .map_err(failed)?;
        let version = NewVersion {
            library,
            node,
            graph_version: save.commit.as_deref(),
            label: None,
            size: save.size,
            modified_ns: None,
            modified_by: None,
            by_user: Some(UserId(save.by)),
            blob: Some(revisions::BlobRef {
                sha256: save.sha256,
                size: save.size,
            }),
            reason: VersionReason::Sent,
            covered: false,
            // The clock's time, not the turn's: the covered versions kept after it are the
            // ones the next commit names (see `covered_of`).
            now: OffsetDateTime::now_utc(),
        };
        if let Err(e) = db.record_version(&version).await {
            eprintln!("sharecraft-server: cannot record a sent version: {e}");
        }
    }
    for seq in &landing.ops {
        db.finish_op(*seq).await.map_err(failed)?;
    }
    let mut gone = Vec::new();
    for (node, place) in &landing.places {
        match place {
            Some(path) => db
                .set_remote_id(NodeId(*node), path)
                .await
                .map_err(failed)?,
            None => gone.push(NodeId(*node)),
        }
    }
    if !gone.is_empty() {
        db.clear_remote_ids(&gone).await.map_err(failed)?;
        // Each file that left the branch keeps its mode, so a restore brings it back as it was.
        let executable: Vec<NodeId> = landing.executable.iter().copied().map(NodeId).collect();
        db.set_github_executable(&gone, &executable)
            .await
            .map_err(failed)?;
    }
    db.clear_github_landing(library).await.map_err(failed)?;
    drop(lock);
    if landing.reread {
        state.sources().wake(library);
    }
    Ok(())
}

/// The largest file a change to a GitHub library may be: the smaller of 50 MiB and the
/// server's largest file.
///
/// # Errors
/// A database failure.
pub(crate) async fn write_limit(state: &AppState) -> Result<u64, records::DbError> {
    Ok(state.config().max_file_bytes.min(MAX_FILE_BYTES))
}

/// GitHub's own rules on a change that puts an item at `path` (library-relative) under `name`,
/// after ShareCraft's own (see `write_queue::check_change`): a path stored with Git LFS, or one
/// an LFS pattern of the repository would send there, is read-only (D177).
///
/// # Errors
/// `GithubLfsPath`; a database failure.
pub(crate) async fn check_change(
    state: &AppState,
    library: NodeId,
    path: &str,
    name: &str,
    folder: bool,
) -> Result<(), ApiError> {
    let _ = name;
    if folder {
        return Ok(());
    }
    let db = state.db();
    let path = path.trim_matches('/');
    if db
        .is_lfs_path(library, path)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    {
        return Err(ApiError::GithubLfsPath);
    }
    let patterns = db
        .lfs_patterns(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if patterns.iter().any(|pattern| lfs_match(pattern, path)) {
        return Err(ApiError::GithubLfsPath);
    }
    Ok(())
}

/// Whether a save of `node` at `path` (library-relative) in `library` is refused because the file
/// is stored with Git LFS (D177): it is marked so, its path is, or an LFS pattern matches the
/// path. False for a library that is not GitHub's.
///
/// # Errors
/// A database failure.
pub(crate) async fn refuses_save(
    state: &AppState,
    library: NodeId,
    node: NodeId,
    path: &str,
) -> Result<bool, records::DbError> {
    lfs_save(state.db(), library, node, path).await
}

/// Whether the file `doc` lies in a GitHub library and is stored with Git LFS (see
/// [`refuses_save`]): such a file never opens as editable, nor in a live room (D177, D178).
///
/// # Errors
/// A database failure.
pub(crate) async fn lfs_file(db: &records::Db, doc: NodeId) -> Result<bool, records::DbError> {
    let Some(library) = db.source_library_of(doc).await? else {
        return Ok(false);
    };
    let path = match db.external_item(doc).await? {
        Some(item) => item.repository_path,
        None => db
            .source_item_of(doc)
            .await?
            .map(|item| item.repository_path)
            .unwrap_or_default(),
    };
    lfs_save(db, library, doc, &path).await
}

/// [`refuses_save`] on the records alone.
async fn lfs_save(
    db: &records::Db,
    library: NodeId,
    node: NodeId,
    path: &str,
) -> Result<bool, records::DbError> {
    let github = db
        .source_of(library)
        .await?
        .is_some_and(|(config, _)| config.kind == records::SourceKind::Github);
    if !github {
        return Ok(false);
    }
    let path = path.trim_matches('/');
    if db.is_lfs(node).await? || db.is_lfs_path(library, path).await? {
        return Ok(true);
    }
    Ok(db
        .lfs_patterns(library)
        .await?
        .iter()
        .any(|pattern| lfs_match(pattern, path)))
}

/// The LFS patterns of `.gitattributes` files: each `filter=lfs` line, as `<folder>//<pattern>`
/// (`//<pattern>` at the root). `files` are `(path of the .gitattributes, its text)`.
pub(crate) fn lfs_patterns_of(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, text) in files {
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(pattern) = parts.next() else {
                continue;
            };
            if parts.any(|attr| attr == "filter=lfs") {
                out.push(format!("{folder}//{}", pattern.trim_start_matches('/')));
            }
        }
    }
    out
}

/// Whether `path` matches the LFS `pattern` (`<folder>//<glob>`): a glob without `/` matches the
/// name of any file below the folder; one with `/` matches the path below it. `*` stops at `/`,
/// `**` does not.
pub(crate) fn lfs_match(pattern: &str, path: &str) -> bool {
    let (folder, glob) = pattern.split_once("//").unwrap_or(("", pattern));
    let below = if folder.is_empty() {
        path
    } else {
        match path.strip_prefix(folder).and_then(|p| p.strip_prefix('/')) {
            Some(below) => below,
            None => return false,
        }
    };
    if glob.contains('/') {
        glob_match(glob.as_bytes(), below.as_bytes())
    } else {
        let name = below.rsplit('/').next().unwrap_or(below);
        glob_match(glob.as_bytes(), name.as_bytes())
    }
}
fn glob_match(glob: &[u8], text: &[u8]) -> bool {
    match glob.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) if rest.first() == Some(&b'*') => {
            let rest = rest.get(1..).unwrap_or_default();
            let rest = rest.strip_prefix(b"/").unwrap_or(rest);
            (0..=text.len()).any(|i| glob_match(rest, text.get(i..).unwrap_or_default()))
        }
        Some((b'*', rest)) => (0..=text.len())
            .take_while(|i| *i == 0 || text.get(i - 1) != Some(&b'/'))
            .any(|i| glob_match(rest, text.get(i..).unwrap_or_default())),
        Some((b'?', rest)) => text
            .split_first()
            .is_some_and(|(c, tail)| *c != b'/' && glob_match(rest, tail)),
        Some((c, rest)) => text
            .split_first()
            .is_some_and(|(t, tail)| t == c && glob_match(rest, tail)),
    }
}

/// Reads the `.gitattributes` files of a GitHub library's listing (below its folder) and marks
/// the paths they send to Git LFS, keeping the patterns for paths not made yet (D177). Failures
/// are logged; the marks stay as they were.
pub(crate) async fn mark_lfs(
    state: &AppState,
    library: NodeId,
    repo: &RepoRef,
    token: Option<&Secret>,
    entries: &[crate::source::TreeEntry],
    folder: &str,
) {
    let below = |path: &str| -> Option<String> {
        if folder.is_empty() {
            Some(path.to_owned())
        } else {
            path.strip_prefix(folder)
                .and_then(|p| p.strip_prefix('/'))
                .map(str::to_owned)
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let Some(path) = below(&entry.path) else {
            continue;
        };
        if path.rsplit('/').next() != Some(".gitattributes") {
            continue;
        }
        match state
            .github()
            .blob(repo, &entry.sha, token, 1024 * 1024)
            .await
        {
            Ok(bytes) => files.push((path, String::from_utf8_lossy(&bytes).into_owned())),
            Err(e) => {
                eprintln!("sharecraft-server: a .gitattributes could not be read: {e}");
                return;
            }
        }
    }
    let patterns = lfs_patterns_of(&files);
    let paths: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == crate::source::EntryKind::File)
        .filter_map(|entry| below(&entry.path))
        .filter(|path| patterns.iter().any(|pattern| lfs_match(pattern, path)))
        .collect();
    let db = state.db();
    if let Err(e) = db.set_lfs_patterns(library, &patterns).await {
        eprintln!("sharecraft-server: cannot keep a library's LFS patterns: {e}");
    }
    if let Err(e) = db.set_lfs_paths(library, &paths).await {
        eprintln!("sharecraft-server: cannot mark a library's LFS paths: {e}");
    }
}

/// The rows this kind adds to a file's History, besides `source_versions` (D185): while a change
/// of the file waits, the version GitHub has now (the held content), so it can be opened and
/// restored. It is recorded as a version the first time it is shown (`replaced`, by GitHub),
/// so a restore finds it by its revision; once recorded, `source_versions` shows it.
///
/// # Errors
/// A database failure.
pub(crate) async fn history_rows(
    state: &AppState,
    node: NodeId,
) -> Result<Vec<HistoryRow>, ApiError> {
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    if db.pending_write(node).await.map_err(unavailable)?.is_none() {
        return Ok(Vec::new());
    }
    let Some(item) = db.external_item(node).await.map_err(unavailable)? else {
        return Ok(Vec::new());
    };
    let Some(sha256) = item.sha256 else {
        return Ok(Vec::new());
    };
    let shown = db
        .versions_of(node)
        .await
        .map_err(unavailable)?
        .iter()
        .any(|v| v.sha256 == Some(sha256));
    if shown {
        return Ok(Vec::new());
    }
    let now = OffsetDateTime::now_utc();
    let revision = db
        .record_version(&NewVersion {
            library: item.library,
            node,
            graph_version: None,
            label: None,
            size: item.size,
            modified_ns: None,
            modified_by: Some(GITHUB_NAME),
            by_user: None,
            blob: Some(revisions::BlobRef {
                sha256,
                size: item.size,
            }),
            reason: VersionReason::Replaced,
            covered: false,
            now,
        })
        .await
        .map_err(unavailable)?;
    Ok(vec![HistoryRow {
        revision: Some(revision),
        graph_version: None,
        size: item.size,
        modified_ns: None,
        recorded_at: Some(now),
        modified_by: Some(GITHUB_NAME.to_owned()),
        by_user: None,
        held: true,
        covered: false,
        sha256: Some(sha256),
    }])
}

/// How History names a version GitHub had.
const GITHUB_NAME: &str = "GitHub";

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn lfs_patterns_and_matches() {
        let patterns = lfs_patterns_of(&[
            (
                ".gitattributes".to_owned(),
                "*.psd filter=lfs diff=lfs
# no
*.md text
"
                .to_owned(),
            ),
            (
                "art/.gitattributes".to_owned(),
                "raw/** filter=lfs
"
                .to_owned(),
            ),
        ]);
        assert_eq!(
            patterns,
            vec!["//*.psd".to_owned(), "art//raw/**".to_owned()]
        );
        assert!(lfs_match(&patterns[0], "a/b/c.psd"));
        assert!(!lfs_match(&patterns[0], "c.md"));
        assert!(lfs_match(&patterns[1], "art/raw/x/y.bin"));
        assert!(!lfs_match(&patterns[1], "raw/y.bin"));
    }

    #[test]
    fn built() {
        assert!(crate::write_queue::QueueKind::GitHub.built());
    }

    fn entry(seq: i64, made_at: OffsetDateTime) -> QueueEntry {
        QueueEntry {
            seq,
            library: NodeId(Uuid::nil()),
            node: NodeId(Uuid::from_u128(u128::try_from(seq).unwrap_or(0))),
            by: UserId(Uuid::nil()),
            made_at,
            what: Queued::Op {
                kind: OpKind::Delete,
                name: None,
                parent: None,
                old_name: None,
                old_parent: None,
                base_tag: None,
                state: records::EntryState::Ready,
                error: None,
                attempts: 0,
                next_try_at: None,
            },
        }
    }

    #[test]
    fn interleaved_runs_are_a_commit_each_unless_they_share_an_item() {
        let now = OffsetDateTime::now_utc();
        let (a, b) = (Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2)));
        let id_of = |e: &QueueEntry| if e.seq % 2 == 1 { a } else { b };
        let entries: Vec<QueueEntry> = (1..=4).map(|seq| entry(seq, now)).collect();
        let seqs = |groups: &[Vec<&QueueEntry>]| -> Vec<Vec<i64>> {
            groups
                .iter()
                .map(|g| g.iter().map(|e| e.seq).collect())
                .collect()
        };
        // a1 b1 a2 b2 on four items: two commits.
        let groups = cut_by_run(entries.iter().collect(), id_of);
        assert_eq!(seqs(&groups), vec![vec![1, 3], vec![2, 4]]);
        // The fourth entry is about the first one's item: queue order is kept.
        let mut same = entries.clone();
        same[3].node = same[0].node;
        let groups = cut_by_run(same.iter().collect(), id_of);
        assert_eq!(seqs(&groups), vec![vec![1], vec![2], vec![3], vec![4]]);
    }

    #[test]
    fn the_window() {
        let cfg =
            Config::from_values(None, None, None, Some("postgres://x/y"), None, None).unwrap();
        let now = OffsetDateTime::now_utc();
        let s = time::Duration::seconds;
        assert!(!window_due(&[], now, &cfg, true));
        assert!(!window_due(&[entry(1, now - s(5))], now, &cfg, false));
        assert!(window_due(&[entry(1, now - s(5))], now, &cfg, true));
        assert!(window_due(&[entry(1, now - s(21))], now, &cfg, false));
        // Quiet broken, but the oldest has waited two minutes.
        assert!(window_due(
            &[entry(1, now - s(121)), entry(2, now - s(1))],
            now,
            &cfg,
            false
        ));
        let many: Vec<QueueEntry> = (1..=100).map(|i| entry(i, now)).collect();
        assert!(window_due(&many, now, &cfg, false));
    }
}
