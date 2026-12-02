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
use std::sync::{LazyLock, Mutex, PoisonError};

use collab_core::ids::{NodeId, UserId};
use records::{NewEvent, NewGithubCommit, NewVersion, OpKind, QueueEntry, Queued, ScanState, SourceConfig, VersionReason};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::history::HistoryRow;
use crate::config::Config;
use crate::github::{GithubError, Head, RepoRef, git_blob_id};
use crate::github_commit::{
    BranchTree, GithubDisposition, ItemAt, Planned, Step, View, author_email, github_disposition,
    in_folder, inline_text, message, pace, plan_steps, runs_by_person,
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
    /// Away (recorded), or waiting for the sync: nothing more this turn.
    Stop,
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
        GithubDisposition::Rebuild => {}
        GithubDisposition::Fail(why) => {
            for seq in run {
                if let Err(e) = state.db().fail_entry(*seq, &why).await {
                    eprintln!("sharecraft-server: cannot record a failed change: {e}");
                }
            }
        }
    }
    Halt::Stop
}

/// Waits for the token's pacer; past the hour's count the library is away until it renews.
async fn paced(state: &AppState, library: NodeId, conn: &Conn, now: OffsetDateTime) -> Result<(), Halt> {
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
/// entries were acted on.
async fn ready(
    state: &AppState,
    library: NodeId,
    queue: &[QueueEntry],
    now: OffsetDateTime,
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
        let hold = match &entry.what {
            Queued::Content(write) => {
                if write_queue::stuck(entry) || write.next_try_at.is_some_and(|at| at > now) {
                    true
                } else {
                    match db.availability(&write.blob.sha256).await {
                        Ok(None) => false,
                        Ok(Some(ScanState::Infected)) => {
                            if let Err(e) = db.drop_entries(&[entry.seq]).await {
                                eprintln!("sharecraft-server: cannot withdraw an infected change: {e}");
                            }
                            acted += 1;
                            true
                        }
                        Ok(Some(ScanState::TooLarge)) => {
                            if let Err(e) = db.fail_entry(entry.seq, SCAN_TOO_LARGE).await {
                                eprintln!("sharecraft-server: cannot record a failed change: {e}");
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

/// A content change read for planning.
struct Save {
    seq: i64,
    node: NodeId,
    sha256: [u8; 32],
    size: u64,
    git_sha: String,
    blob: revisions::BlobRef,
}

/// The planning steps of `run`, and its saves.
async fn steps_of(state: &AppState, run: &[&QueueEntry]) -> Result<(Vec<Step>, Vec<Save>), (i64, &'static str)> {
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
    let Some((ready, mut acted)) = ready(state, library, &queue, now).await else {
        return 0;
    };
    let flush = asked_now(library);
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
    match send(state, library, &taken, now).await {
        Ok(sent) => {
            acted += sent;
            if probing {
                write_queue::back(state, library, QueueKind::GitHub).await;
            }
        }
        Err(Halt::Stop) => {}
    }
    drop(claims);
    acted
}

/// Makes the commits of `taken` and moves the branch; finishes the entries.
async fn send(
    state: &AppState,
    library: NodeId,
    taken: &[QueueEntry],
    now: OffsetDateTime,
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
        // Moved outside: the sync takes it first; the next turn sends on top of it.
        if let Err(e) = crate::source_sync::sync_once(state, library, now).await {
            eprintln!("sharecraft-server: a GitHub library could not be synced before a commit: {e}");
        }
        return Err(Halt::Stop);
    }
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
    for item in &recorded {
        if let Some(sha) = &item.blob_sha {
            view.blobs.insert(sha.clone());
        }
        view.items.insert(
            item.node,
            ItemAt {
                branch: item.remote_id.clone(),
                path: item.repository_path.clone(),
                blob_sha: item.blob_sha.clone(),
                folder: item.blob_sha.is_none(),
            },
        );
    }
    let start: HashMap<NodeId, Option<String>> = view
        .items
        .iter()
        .map(|(node, item)| (*node, item.branch.clone()))
        .collect();
    // Plan every run first: a content missing fails its entry, and the turn ends.
    let mut plans: Vec<(UserId, Planned, Vec<Save>)> = Vec::new();
    for run in runs_by_person(taken) {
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
        let text = message(&name, &planned.lines, &[]);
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
    if !made.is_empty() {
        // Recorded before the move: a restart after it finds the commit ShareCraft's own.
        for m in &made {
            let record = NewGithubCommit {
                library,
                commit: m.commit.clone(),
                parent: m.parent.clone(),
                by: Some(m.by),
                entries: u32::try_from(m.seqs.len()).unwrap_or(u32::MAX),
                rebuilt: false,
                made_at: now,
            };
            if let Err(e) = db.record_github_commit(&record).await {
                eprintln!("sharecraft-server: cannot record a GitHub commit: {e}");
                return Err(Halt::Stop);
            }
        }
        paced(state, library, &conn, now).await?;
        if let Err(e) = github
            .move_branch(&conn.repo, &conn.token, &conn.config.branch, &parent)
            .await
        {
            return Err(answer(state, library, &[], &e, now).await);
        }
    }
    finish(state, library, &plans, &view, &start, &parent, &landed_in, now).await?;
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
    Ok(taken.len().saturating_sub(skipped))
}

/// Finishes the entries of `plans` once the branch is at `head`, under the source lock: each
/// save's item takes its blob and path (and a `sent` version), each structure change is done,
/// a new folder still empty stays queued, and every item's path on the branch is recorded.
#[allow(clippy::too_many_arguments)]
async fn finish(
    state: &AppState,
    library: NodeId,
    plans: &[(UserId, Planned, Vec<Save>)],
    view: &View,
    start: &HashMap<NodeId, Option<String>>,
    head: &str,
    landed_in: &HashMap<i64, String>,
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
    db.github_sent(library, head).await.map_err(failed)?;
    for (by, planned, saves) in plans {
        for save in saves {
            let at = view
                .items
                .get(&save.node)
                .and_then(|item| item.branch.clone());
            db.finish_write_as(
                save.node,
                &save.sha256,
                &save.git_sha,
                save.size,
                now,
                at.as_deref(),
            )
            .await
            .map_err(failed)?;
            let commit = landed_in.get(&save.seq).map(String::as_str);
            let version = NewVersion {
                library,
                node: save.node,
                graph_version: commit,
                label: None,
                size: save.size,
                modified_ns: None,
                modified_by: None,
                by_user: Some(*by),
                blob: Some(save.blob),
                reason: VersionReason::Sent,
                covered: false,
                now,
            };
            if let Err(e) = db.record_version(&version).await {
                eprintln!("sharecraft-server: cannot record a sent version: {e}");
            }
        }
        let saved: HashSet<i64> = saves.iter().map(|save| save.seq).collect();
        let waiting: HashSet<i64> = planned
            .skipped_folders
            .iter()
            .filter_map(|node| planned.folder_seqs.get(node).copied())
            .collect();
        for seq in planned
            .seqs
            .iter()
            .filter(|seq| !saved.contains(seq) && !waiting.contains(seq))
        {
            db.finish_op(*seq).await.map_err(failed)?;
        }
    }
    // Every item whose place on the branch changed.
    let mut gone = Vec::new();
    for (node, item) in &view.items {
        if start.get(node).cloned().flatten() == item.branch {
            continue;
        }
        match &item.branch {
            Some(path) => db.set_remote_id(*node, path).await.map_err(failed)?,
            None => gone.push(*node),
        }
    }
    if !gone.is_empty() {
        db.clear_remote_ids(&gone).await.map_err(failed)?;
    }
    drop(lock);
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
/// after ShareCraft's own (see `write_queue::check_change`). Task 8 adds LFS.
///
/// # Errors
/// The kind's refusal.
pub(crate) async fn check_change(
    state: &AppState,
    library: NodeId,
    path: &str,
    name: &str,
    folder: bool,
) -> Result<(), ApiError> {
    let _ = (state, library, path, name, folder);
    Ok(())
}

/// The rows this kind adds to a file's History, besides `source_versions`.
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
