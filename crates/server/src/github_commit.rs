//! The pure commit builder, the commit message, the pacer and the one mapping of GitHub's
//! answers (D174, D175, D179, D183). Owned by the GitHub track (Plan 2).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use collab_core::ids::{NodeId, UserId};
use records::{AwayReason, QueueEntry};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::github::{GitMode, GithubError, TreeChange, TreeTo};

/// What a GitHub answer to a write comes to (D182): the library goes away, with GitHub's
/// retry time when it gave one; the commits are built again on the moved head; or only the
/// entry fails, with a sentence for the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GithubDisposition {
    Away(AwayReason, Option<OffsetDateTime>),
    Rebuild,
    Fail(String),
}

/// The one mapping of GitHub's answers to what happens (as `disposition` does for Graph).
pub(crate) fn github_disposition(e: &GithubError) -> GithubDisposition {
    match e {
        GithubError::Network(_) | GithubError::Other(_) | GithubError::Truncated => {
            GithubDisposition::Away(AwayReason::Unreachable, None)
        }
        GithubError::RateLimited { retry_at } | GithubError::SecondaryLimit { retry_at } => {
            GithubDisposition::Away(AwayReason::Throttled, Some(*retry_at))
        }
        GithubError::Unauthorized => GithubDisposition::Away(AwayReason::SignIn, None),
        GithubError::Forbidden => GithubDisposition::Away(AwayReason::Forbidden, None),
        GithubError::Protected => GithubDisposition::Away(AwayReason::Protected, None),
        GithubError::NotFound | GithubError::Archived => {
            GithubDisposition::Away(AwayReason::Gone, None)
        }
        GithubError::NotFastForward => GithubDisposition::Rebuild,
        GithubError::Rejected(sentence) => GithubDisposition::Fail((*sentence).to_owned()),
        GithubError::TooLarge => GithubDisposition::Fail(TOO_LARGE.to_owned()),
    }
}

/// The sentence of an entry too large for GitHub.
pub(crate) const TOO_LARGE: &str =
    "This file is larger than GitHub takes from ShareCraft (50 MiB), so it cannot be sent.";

/// One token's pacer: when its next content-creating request may go, and its count this hour.
struct Pacer {
    next: tokio::time::Instant,
    hour_from: OffsetDateTime,
    count: u32,
}

/// Every token's pacer, by the token's key (D183). In a static, as `sharepoint_queue`'s gates
/// are, so `lib.rs` is not edited.
static PACERS: LazyLock<Mutex<HashMap<Uuid, Pacer>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Starts a new hour for every token's pacer, as if an hour had passed (tests only).
pub fn renew_pacers_for_tests() {
    for pacer in PACERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values_mut()
    {
        pacer.count = 0;
        pacer.hour_from = OffsetDateTime::now_utc();
    }
}

/// Waits until a content-creating request (blob, tree, commit, branch move) with the token
/// `token_key` may go: at least `gap` after the one before, and at most `hourly` in an hour.
///
/// # Errors
/// When this hour's count is spent: the time the next hour starts.
pub(crate) async fn pace(
    token_key: Uuid,
    gap: Duration,
    hourly: u32,
) -> Result<(), OffsetDateTime> {
    let at = {
        let mut pacers = PACERS.lock().unwrap_or_else(PoisonError::into_inner);
        let now = OffsetDateTime::now_utc();
        let pacer = pacers.entry(token_key).or_insert_with(|| Pacer {
            next: tokio::time::Instant::now(),
            hour_from: now,
            count: 0,
        });
        if now - pacer.hour_from >= time::Duration::HOUR {
            pacer.hour_from = now;
            pacer.count = 0;
        }
        if pacer.count >= hourly {
            return Err(pacer.hour_from + time::Duration::HOUR);
        }
        pacer.count += 1;
        let at = pacer.next.max(tokio::time::Instant::now());
        pacer.next = at + gap;
        at
    };
    tokio::time::sleep_until(at).await;
    Ok(())
}

// ---- Building a commit (D175, D176, D179) ----------------------------------------------------

/// Small UTF-8 text goes in the tree request itself, with no blob of its own (Task 2's reading
/// of GitHub's trees API: `content` takes text, so binary bytes always go as a blob).
pub(crate) const INLINE_MAX: u64 = 64 * 1024;

/// The text of `bytes` when it may go inline: at most [`INLINE_MAX`], UTF-8, no NUL.
pub(crate) fn inline_text(bytes: &[u8]) -> Option<String> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > INLINE_MAX || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

/// The queue cut into runs of one person each, in queue order: a new run starts where `by`
/// changes (A, A, B, A makes three runs).
pub(crate) fn runs_by_person(entries: &[QueueEntry]) -> Vec<Vec<&QueueEntry>> {
    let mut runs: Vec<Vec<&QueueEntry>> = Vec::new();
    for entry in entries {
        match runs.last_mut() {
            Some(run) if run.last().is_some_and(|last| last.by == entry.by) => run.push(entry),
            _ => runs.push(vec![entry]),
        }
    }
    runs
}

/// The author email of a person's commits: never a mail address (D179).
pub(crate) fn author_email(user: UserId) -> String {
    let hex = user.0.simple().to_string();
    format!("{}@users.sharecraft.invalid", hex.get(..8).unwrap_or(&hex))
}

/// The longest first line of a commit message.
pub(crate) const SUBJECT_MAX: usize = 72;

/// The first line of a message for `lines` (one per change).
fn subject_of(lines: &[String]) -> String {
    let subject = match lines {
        [] => "Update files".to_owned(),
        [one] => one.clone(),
        many => {
            let n = many.len();
            let uploads: Vec<&str> = many
                .iter()
                .filter_map(|line| line.strip_prefix("Upload "))
                .collect();
            let all = |word: &str| many.iter().all(|line| line.starts_with(word));
            if uploads.len() == n {
                let dirs: HashSet<&str> = uploads.iter().map(|path| parent_of(path)).collect();
                match dirs.into_iter().collect::<Vec<_>>().as_slice() {
                    [""] => format!("Upload {n} files"),
                    [dir] => format!("Upload {n} files to {dir}"),
                    _ => format!("Upload {n} files"),
                }
            } else if all("Update ") {
                format!("Update {n} files")
            } else if all("Delete ") {
                format!("Delete {n} items")
            } else if all("Rename ") {
                format!("Rename {n} items")
            } else {
                format!("Change {n} items")
            }
        }
    };
    clip(subject)
}

/// `subject` cut to [`SUBJECT_MAX`] characters.
fn clip(subject: String) -> String {
    if subject.chars().count() <= SUBJECT_MAX {
        subject
    } else {
        let mut cut: String = subject.chars().take(SUBJECT_MAX - 1).collect();
        cut.push('…');
        cut
    }
}

/// A commit message (D179): the first line (at most 72 characters) says what changed; the body
/// lists every change when there are several, and each file whose outside version this one
/// covers (`(path, "a1b2c3d by Name")`); then the trailers.
pub(crate) fn message(person: &str, lines: &[String], covered: &[(String, String)]) -> String {
    titled(subject_of(lines), person, lines, covered)
}

/// The message of a commit of one DriveCraft sync run (D261): `DriveCraft: <n> changes from
/// <device>`, the body and trailers as [`message`]'s.
pub(crate) fn run_message(
    person: &str,
    device: &str,
    lines: &[String],
    covered: &[(String, String)],
) -> String {
    let device = device.replace(['\n', '\r'], " ");
    let n = lines.len().max(1);
    let subject = clip(format!(
        "DriveCraft: {n} {} from {}",
        if n == 1 { "change" } else { "changes" },
        device.trim()
    ));
    titled(subject, person, lines, covered)
}

/// A commit message with the first line `subject`.
fn titled(subject: String, person: &str, lines: &[String], covered: &[(String, String)]) -> String {
    let mut text = subject;
    let mut body: Vec<String> = Vec::new();
    if lines.len() > 1 {
        body.extend(lines.iter().cloned());
    }
    for (path, from) in covered {
        body.push(format!("{path} replaces the version from {from}."));
    }
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&body.join("\n"));
    }
    let person = person.replace(['\n', '\r'], " ");
    text.push_str(&format!(
        "\n\nEdited-in: ShareCraft\nShareCraft-Person: {}",
        person.trim()
    ));
    text
}

/// `text` (a [`message`]) with one `Co-authored-by` trailer per other editor of a live room
/// (D178), each `(name, no-mail address)`, in the trailer block after `ShareCraft-Person`, so
/// GitHub shows them as the commit's co-authors.
pub(crate) fn with_co_authors(mut text: String, editors: &[(String, String)]) -> String {
    for (name, email) in editors {
        let name = name.replace(['\n', '\r', '<', '>'], " ");
        text.push_str(&format!("\nCo-authored-by: {} <{email}>", name.trim()));
    }
    text
}

/// The changes that move the folder `old` to `new`: removed at `old` and set whole to its tree
/// `tree` at `new`; or, without `whole`, one pair per file of `files` (`(path below old, blob,
/// mode)`), for when GitHub keeps the subtree of a folder set to a tree id (Task 10's check).
pub(crate) fn folder_move(
    old: &str,
    new: &str,
    tree: &str,
    files: &[(String, String, GitMode)],
    whole: bool,
) -> Vec<TreeChange> {
    let mut out = vec![TreeChange {
        path: old.to_owned(),
        mode: GitMode::Folder,
        to: TreeTo::Remove,
    }];
    if whole {
        out.push(TreeChange {
            path: new.to_owned(),
            mode: GitMode::Folder,
            to: TreeTo::Tree(tree.to_owned()),
        });
    } else {
        for (below, blob, mode) in files {
            out.push(TreeChange {
                path: format!("{new}/{below}"),
                mode: *mode,
                to: TreeTo::Blob(blob.clone()),
            });
        }
    }
    out
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn is_below(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// What the branch holds, by path below the connection's folder: every file with its mode and
/// blob, every folder with its tree id (empty once something below it changed).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BranchTree {
    pub entries: BTreeMap<String, (GitMode, String)>,
}

impl BranchTree {
    /// The tree of a recursive listing below `folder` (the connection's folder, `""` for all).
    pub(crate) fn of(listing: &[(String, GitMode, String)], folder: &str) -> BranchTree {
        let folder = folder.trim_matches('/');
        let entries = listing
            .iter()
            .filter_map(|(path, mode, sha)| {
                let below = if folder.is_empty() {
                    Some(path.as_str())
                } else {
                    path.strip_prefix(folder).and_then(|p| p.strip_prefix('/'))
                };
                below.map(|p| (p.to_owned(), (*mode, sha.clone())))
            })
            .collect();
        BranchTree { entries }
    }

    fn files(&self) -> BTreeMap<&str, &(GitMode, String)> {
        self.entries
            .iter()
            .filter(|(_, (mode, _))| *mode != GitMode::Folder)
            .map(|(path, entry)| (path.as_str(), entry))
            .collect()
    }

    fn files_below(&self, folder: &str) -> Vec<(String, String, GitMode)> {
        self.entries
            .iter()
            .filter(|(path, (mode, _))| *mode != GitMode::Folder && is_below(path, folder))
            .map(|(path, (mode, sha))| {
                (
                    path.get(folder.len() + 1..).unwrap_or_default().to_owned(),
                    sha.clone(),
                    *mode,
                )
            })
            .collect()
    }

    fn has_below(&self, folder: &str) -> bool {
        self.entries
            .iter()
            .any(|(path, (mode, _))| *mode != GitMode::Folder && is_below(path, folder))
    }

    /// Every folder above `path` has changed: its tree id is no longer known.
    fn touch_above(&mut self, path: &str) {
        let mut at = parent_of(path);
        while !at.is_empty() {
            self.entries
                .insert(at.to_owned(), (GitMode::Folder, String::new()));
            at = parent_of(at);
        }
    }

    fn set_file(&mut self, path: &str, mode: GitMode, sha: &str) {
        self.touch_above(path);
        self.entries.insert(path.to_owned(), (mode, sha.to_owned()));
    }

    fn remove(&mut self, path: &str) {
        self.entries
            .retain(|p, _| p.as_str() != path && !is_below(p, path));
        self.touch_above(path);
    }

    fn move_folder(&mut self, old: &str, new: &str) {
        let moved: Vec<(String, (GitMode, String))> = self
            .entries
            .iter()
            .filter(|(p, _)| p.as_str() == old || is_below(p, old))
            .map(|(p, e)| {
                (
                    format!("{new}{}", p.get(old.len()..).unwrap_or_default()),
                    e.clone(),
                )
            })
            .collect();
        self.remove(old);
        self.touch_above(new);
        self.entries.extend(moved);
    }
}

/// One tracked item as the planner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ItemAt {
    /// Its path on the branch as planned so far; `None` when the branch does not have it.
    pub branch: Option<String>,
    /// Its path in ShareCraft (`repository_path`).
    pub path: String,
    pub blob_sha: Option<String>,
    pub folder: bool,
    /// In the bin (deleted on its own, not with the folder being restored): a restore of a
    /// folder above it does not bring it back.
    pub binned: bool,
    /// An executable file (mode 100755): it comes back as one.
    pub executable: bool,
}

/// The branch and the library's items as the commits planned so far leave them.
#[derive(Clone, Debug)]
pub(crate) struct View {
    pub library: NodeId,
    pub tree: BranchTree,
    pub items: HashMap<NodeId, ItemAt>,
    /// The blobs the repository has (or that a planned upload adds).
    pub blobs: HashSet<String>,
}

/// One queue entry, read for planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// A content change: `path` is where ShareCraft has the file now, for a file the branch
    /// does not have yet.
    Save {
        seq: i64,
        node: NodeId,
        path: String,
        sha256: [u8; 32],
        size: u64,
        git_sha: String,
        text: Option<String>,
    },
    Folder {
        seq: i64,
        node: NodeId,
        parent: Option<NodeId>,
        name: String,
    },
    Rename {
        seq: i64,
        node: NodeId,
        parent: Option<NodeId>,
        name: String,
    },
    Delete {
        seq: i64,
        node: NodeId,
    },
    Restore {
        seq: i64,
        node: NodeId,
    },
}

impl Step {
    pub(crate) fn seq(&self) -> i64 {
        match self {
            Step::Save { seq, .. }
            | Step::Folder { seq, .. }
            | Step::Rename { seq, .. }
            | Step::Delete { seq, .. }
            | Step::Restore { seq, .. } => *seq,
        }
    }
}

/// Bytes to store as a blob before the tree that names them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Upload {
    pub node: NodeId,
    pub sha256: [u8; 32],
    pub git_sha: String,
    pub inline: bool,
}

/// One person's run, planned: the entries it finishes, the tree changes on the previous tree,
/// the blobs to send first, one line per change, and the new folders still empty (D176).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Planned {
    pub seqs: Vec<i64>,
    pub changes: Vec<TreeChange>,
    pub uploads: Vec<Upload>,
    pub lines: Vec<String>,
    pub skipped_folders: Vec<NodeId>,
    /// The entry of each new folder of the run.
    pub folder_seqs: HashMap<NodeId, i64>,
}

fn parent_path(view: &View, parent: Option<NodeId>) -> String {
    match parent {
        None => String::new(),
        Some(parent) if parent == view.library => String::new(),
        Some(parent) => view
            .items
            .get(&parent)
            .map(|item| item.branch.clone().unwrap_or_else(|| item.path.clone()))
            .unwrap_or_default(),
    }
}

/// Plans one person's run on `view` (D175), and leaves `view` as the run's commit leaves the
/// branch. A folder moved whole goes as its tree id when nothing else in the run is below it;
/// else file by file.
pub(crate) fn plan_steps(view: &mut View, steps: &[Step]) -> Planned {
    let before = view.tree.clone();
    let mut planned = Planned::default();
    let mut texts: HashMap<String, String> = HashMap::new();
    let mut whole_moves: Vec<(String, String)> = Vec::new();
    let mut new_folders: Vec<(i64, NodeId)> = Vec::new();
    for step in steps {
        planned.seqs.push(step.seq());
        match step {
            Step::Save {
                node,
                path,
                sha256,
                git_sha,
                text,
                ..
            } => {
                let at = view.items.get(node).and_then(|item| item.branch.clone());
                let (target, mode) = match &at {
                    Some(at) => (
                        at.clone(),
                        view.tree
                            .entries
                            .get(at)
                            .map_or(GitMode::File, |(mode, _)| *mode),
                    ),
                    None => (path.clone(), GitMode::File),
                };
                let mode = if mode == GitMode::Folder {
                    GitMode::File
                } else {
                    mode
                };
                planned.lines.push(if at.is_some() {
                    format!("Update {target}")
                } else {
                    format!("Upload {target}")
                });
                view.tree.set_file(&target, mode, git_sha);
                if let Some(text) = text {
                    texts.insert(git_sha.clone(), text.clone());
                }
                if text.is_none() && view.blobs.insert(git_sha.clone()) {
                    planned.uploads.push(Upload {
                        node: *node,
                        sha256: *sha256,
                        git_sha: git_sha.clone(),
                        inline: false,
                    });
                } else if text.is_some() {
                    planned.uploads.push(Upload {
                        node: *node,
                        sha256: *sha256,
                        git_sha: git_sha.clone(),
                        inline: true,
                    });
                }
                let item = view.items.entry(*node).or_insert_with(|| ItemAt {
                    branch: None,
                    path: path.clone(),
                    blob_sha: None,
                    folder: false,
                    binned: false,
                    executable: false,
                });
                item.executable = mode == GitMode::Executable;
                item.branch = Some(target);
                item.blob_sha = Some(git_sha.clone());
            }
            Step::Folder {
                seq,
                node,
                parent,
                name,
            } => {
                let path = join(&parent_path(view, *parent), name);
                let item = view.items.entry(*node).or_insert_with(|| ItemAt {
                    branch: None,
                    path: path.clone(),
                    blob_sha: None,
                    folder: true,
                    binned: false,
                    executable: false,
                });
                item.path = path;
                item.folder = true;
                new_folders.push((*seq, *node));
            }
            Step::Rename {
                node, parent, name, ..
            } => {
                let new = join(&parent_path(view, *parent), name);
                let Some(item) = view.items.get(node).cloned() else {
                    continue;
                };
                let Some(old) = item.branch.clone() else {
                    if let Some(item) = view.items.get_mut(node) {
                        item.path = new;
                    }
                    continue;
                };
                if old == new {
                    continue;
                }
                planned.lines.push(format!("Rename {old} to {new}"));
                if item.folder {
                    view.tree.move_folder(&old, &new);
                    whole_moves.push((old.clone(), new.clone()));
                    for other in view.items.values_mut() {
                        if let Some(at) = other.branch.as_mut()
                            && (at.as_str() == old || is_below(at, &old))
                        {
                            *at = format!("{new}{}", at.get(old.len()..).unwrap_or_default());
                        }
                    }
                } else {
                    let (mode, sha) = view
                        .tree
                        .entries
                        .get(&old)
                        .cloned()
                        .unwrap_or((GitMode::File, item.blob_sha.clone().unwrap_or_default()));
                    view.tree.remove(&old);
                    view.tree.set_file(&new, mode, &sha);
                    if let Some(item) = view.items.get_mut(node) {
                        item.branch = Some(new.clone());
                    }
                }
                if let Some(item) = view.items.get_mut(node) {
                    item.path = new;
                }
            }
            Step::Delete { node, .. } => {
                let Some(old) = view.items.get(node).and_then(|item| item.branch.clone()) else {
                    continue;
                };
                planned.lines.push(format!("Delete {old}"));
                let before_delete = view.tree.clone();
                view.tree.remove(&old);
                for other in view.items.values_mut() {
                    if let Some(at) = other
                        .branch
                        .as_deref()
                        .filter(|at| *at == old || is_below(at, &old))
                    {
                        // Its mode, for a restore.
                        other.executable = before_delete
                            .entries
                            .get(at)
                            .is_some_and(|(mode, _)| *mode == GitMode::Executable);
                        other.branch = None;
                    }
                }
            }
            Step::Restore { node, .. } => {
                let Some(item) = view.items.get(node).cloned() else {
                    continue;
                };
                let mode = |other: &ItemAt| {
                    if other.executable {
                        GitMode::Executable
                    } else {
                        GitMode::File
                    }
                };
                let mut put: Vec<(NodeId, String, String, GitMode)> = Vec::new();
                if item.folder {
                    // What was deleted with the folder comes back with it; what was deleted on
                    // its own before stays in the bin.
                    for (id, other) in &view.items {
                        if other.branch.is_none()
                            && !other.binned
                            && is_below(&other.path, &item.path)
                            && let Some(sha) = &other.blob_sha
                        {
                            put.push((*id, other.path.clone(), sha.clone(), mode(other)));
                        }
                    }
                } else if item.branch.is_none()
                    && let Some(sha) = &item.blob_sha
                {
                    put.push((*node, item.path.clone(), sha.clone(), mode(&item)));
                }
                if !put.is_empty() {
                    planned.lines.push(format!("Restore {}", item.path));
                }
                for (id, path, sha, mode) in put {
                    view.tree.set_file(&path, mode, &sha);
                    if let Some(other) = view.items.get_mut(&id) {
                        other.branch = Some(path);
                    }
                }
            }
        }
    }
    // A new folder is on the branch once a file below it is; until then its entry waits.
    for (seq, node) in new_folders {
        planned.folder_seqs.insert(node, seq);
        let Some(item) = view.items.get(&node).cloned() else {
            continue;
        };
        let at = item.branch.clone().unwrap_or(item.path.clone());
        if view.tree.has_below(&at) {
            if let Some(item) = view.items.get_mut(&node) {
                item.branch = Some(at);
            }
        } else {
            planned.skipped_folders.push(node);
        }
    }
    // Folders that came onto the branch with a file below them.
    for item in view.items.values_mut() {
        if item.folder
            && item.branch.is_none()
            && matches!(
                view.tree.entries.get(&item.path),
                Some((GitMode::Folder, _))
            )
        {
            item.branch = Some(item.path.clone());
        }
    }
    planned.changes = diff(&before, &view.tree, &whole_moves, &texts);
    planned
}

/// The tree changes that turn `before` into `after`, file by file, except a folder moved whole
/// (its tree id) and a folder removed whole (one entry).
fn diff(
    before: &BranchTree,
    after: &BranchTree,
    whole_moves: &[(String, String)],
    texts: &HashMap<String, String>,
) -> Vec<TreeChange> {
    let files_before = before.files();
    let files_after = after.files();
    let mut done_before: HashSet<String> = HashSet::new();
    let mut done_after: HashSet<String> = HashSet::new();
    let mut changes = Vec::new();
    for (old, new) in whole_moves {
        let Some((GitMode::Folder, tree)) = before.entries.get(old) else {
            continue;
        };
        if tree.is_empty() || before.entries.contains_key(new) || after.has_below(old) {
            continue;
        }
        let was = before.files_below(old);
        let now = after.files_below(new);
        if was.is_empty() || was != now {
            continue;
        }
        changes.extend(folder_move(old, new, tree, &was, true));
        done_before.extend(was.iter().map(|(below, _, _)| format!("{old}/{below}")));
        done_after.extend(now.iter().map(|(below, _, _)| format!("{new}/{below}")));
    }
    // A folder emptied entirely goes as one entry, its topmost folder only.
    let mut removed: Vec<String> = Vec::new();
    for (path, (mode, _)) in &before.entries {
        if *mode != GitMode::Folder
            || after.entries.contains_key(path)
            || after.has_below(path)
            || removed.iter().any(|r| is_below(path, r))
            || done_before.iter().any(|d| is_below(d, path))
        {
            continue;
        }
        removed.push(path.clone());
        changes.push(TreeChange {
            path: path.clone(),
            mode: GitMode::Folder,
            to: TreeTo::Remove,
        });
    }
    for (path, (mode, _)) in &files_before {
        if done_before.contains(*path)
            || removed.iter().any(|r| is_below(path, r))
            || files_after.contains_key(path)
        {
            continue;
        }
        changes.push(TreeChange {
            path: (*path).to_owned(),
            mode: *mode,
            to: TreeTo::Remove,
        });
    }
    for (path, entry) in &files_after {
        if done_after.contains(*path) || files_before.get(path) == Some(entry) {
            continue;
        }
        let (mode, sha) = entry;
        let to = match texts.get(sha) {
            Some(text) => TreeTo::Inline(text.clone()),
            None => TreeTo::Blob(sha.clone()),
        };
        changes.push(TreeChange {
            path: (*path).to_owned(),
            mode: *mode,
            to,
        });
    }
    changes
}

/// The changes with the connection's `folder` put in front of every path.
pub(crate) fn in_folder(changes: Vec<TreeChange>, folder: &str) -> Vec<TreeChange> {
    let folder = folder.trim_matches('/');
    if folder.is_empty() {
        return changes;
    }
    changes
        .into_iter()
        .map(|change| TreeChange {
            path: format!("{folder}/{}", change.path),
            ..change
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn disposition_table() {
        let at = OffsetDateTime::now_utc();
        use GithubDisposition::{Away, Fail, Rebuild};
        assert_eq!(
            github_disposition(&GithubError::Network("x".into())),
            Away(AwayReason::Unreachable, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Other("GitHub answered 502".into())),
            Away(AwayReason::Unreachable, None)
        );
        assert_eq!(
            github_disposition(&GithubError::RateLimited { retry_at: at }),
            Away(AwayReason::Throttled, Some(at))
        );
        assert_eq!(
            github_disposition(&GithubError::SecondaryLimit { retry_at: at }),
            Away(AwayReason::Throttled, Some(at))
        );
        assert_eq!(
            github_disposition(&GithubError::Unauthorized),
            Away(AwayReason::SignIn, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Forbidden),
            Away(AwayReason::Forbidden, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Protected),
            Away(AwayReason::Protected, None)
        );
        assert_eq!(
            github_disposition(&GithubError::NotFound),
            Away(AwayReason::Gone, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Archived),
            Away(AwayReason::Gone, None)
        );
        assert_eq!(github_disposition(&GithubError::NotFastForward), Rebuild);
        assert_eq!(
            github_disposition(&GithubError::Rejected(crate::github::REJECTED)),
            Fail(crate::github::REJECTED.to_owned())
        );
        assert_eq!(
            github_disposition(&GithubError::TooLarge),
            Fail(TOO_LARGE.to_owned())
        );
    }

    #[tokio::test]
    async fn pace_spaces_requests_by_the_gap() {
        let key = Uuid::new_v4();
        let started = std::time::Instant::now();
        for _ in 0..3 {
            pace(key, Duration::from_millis(50), 400).await.unwrap();
        }
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    // ---- Building a commit (Task 4): D175 row by row ----

    const LIB: NodeId = NodeId(Uuid::from_u128(1));

    fn node(n: u128) -> NodeId {
        NodeId(Uuid::from_u128(n))
    }

    fn sha(c: char) -> String {
        std::iter::repeat_n(c, 40).collect()
    }

    /// A branch with `files` (path, blob, mode) and the folders above them (tree ids `t<path>`
    /// padded), each tracked as node 100 + its place.
    fn view(files: &[(&str, &str, GitMode)]) -> View {
        let mut v = View {
            library: LIB,
            tree: BranchTree::default(),
            items: HashMap::new(),
            blobs: HashSet::new(),
        };
        for (n, (path, blob, mode)) in (100..).zip(files) {
            v.tree
                .entries
                .insert((*path).to_owned(), (*mode, (*blob).to_owned()));
            v.blobs.insert((*blob).to_owned());
            v.items.insert(
                node(n),
                ItemAt {
                    branch: Some((*path).to_owned()),
                    path: (*path).to_owned(),
                    blob_sha: Some((*blob).to_owned()),
                    folder: false,
                    binned: false,
                    executable: *mode == GitMode::Executable,
                },
            );
            let mut at = parent_of(path);
            while !at.is_empty() {
                v.tree
                    .entries
                    .insert(at.to_owned(), (GitMode::Folder, sha('f')));
                at = parent_of(at);
            }
        }
        v
    }

    fn folder_item(v: &mut View, id: NodeId, path: &str) {
        v.items.insert(
            id,
            ItemAt {
                branch: Some(path.to_owned()),
                path: path.to_owned(),
                blob_sha: None,
                folder: true,
                binned: false,
                executable: false,
            },
        );
    }

    fn save(seq: i64, of: NodeId, path: &str, git: &str) -> Step {
        Step::Save {
            seq,
            node: of,
            path: path.to_owned(),
            sha256: [0; 32],
            size: 3,
            git_sha: git.to_owned(),
            text: None,
        }
    }

    fn rename(seq: i64, of: NodeId, parent: Option<NodeId>, name: &str) -> Step {
        Step::Rename {
            seq,
            node: of,
            parent,
            name: name.to_owned(),
        }
    }

    fn blob(path: &str, mode: GitMode, sha: &str) -> TreeChange {
        TreeChange {
            path: path.to_owned(),
            mode,
            to: TreeTo::Blob(sha.to_owned()),
        }
    }

    fn remove(path: &str, mode: GitMode) -> TreeChange {
        TreeChange {
            path: path.to_owned(),
            mode,
            to: TreeTo::Remove,
        }
    }

    #[test]
    fn a_save_is_one_blob_and_one_path() {
        let mut v = view(&[("budget.xlsx", &sha('a'), GitMode::File)]);
        let p = plan_steps(&mut v, &[save(1, node(100), "budget.xlsx", &sha('b'))]);
        assert_eq!(
            p.changes,
            vec![blob("budget.xlsx", GitMode::File, &sha('b'))]
        );
        assert_eq!(p.uploads.len(), 1);
        assert_eq!(p.uploads[0].git_sha, sha('b'));
        assert_eq!(p.lines, vec!["Update budget.xlsx".to_owned()]);
    }

    #[test]
    fn an_executable_stays_executable() {
        let mut v = view(&[("run.sh", &sha('a'), GitMode::Executable)]);
        let p = plan_steps(&mut v, &[save(1, node(100), "run.sh", &sha('b'))]);
        assert_eq!(
            p.changes,
            vec![blob("run.sh", GitMode::Executable, &sha('b'))]
        );
    }

    #[test]
    fn a_file_rename_sends_no_bytes() {
        let mut v = view(&[("notes.md", &sha('a'), GitMode::File)]);
        folder_item(&mut v, node(9), "archive");
        let p = plan_steps(&mut v, &[rename(1, node(100), Some(node(9)), "notes.md")]);
        assert!(p.uploads.is_empty());
        assert_eq!(
            p.changes,
            vec![
                remove("notes.md", GitMode::File),
                blob("archive/notes.md", GitMode::File, &sha('a')),
            ]
        );
        assert_eq!(
            p.lines,
            vec!["Rename notes.md to archive/notes.md".to_owned()]
        );
    }

    #[test]
    fn a_folder_move_is_two_entries() {
        let mut v = view(&[
            ("docs/a.md", &sha('a'), GitMode::File),
            ("docs/b.md", &sha('b'), GitMode::File),
        ]);
        folder_item(&mut v, node(9), "docs");
        let p = plan_steps(&mut v, &[rename(1, node(9), Some(LIB), "manuals")]);
        assert_eq!(
            p.changes,
            vec![
                remove("docs", GitMode::Folder),
                TreeChange {
                    path: "manuals".to_owned(),
                    mode: GitMode::Folder,
                    to: TreeTo::Tree(sha('f')),
                },
            ]
        );
        assert_eq!(v.items[&node(100)].branch.as_deref(), Some("manuals/a.md"));
    }

    #[test]
    fn a_folder_move_without_whole_removal_lists_each_file() {
        let files = vec![
            ("a.md".to_owned(), sha('a'), GitMode::File),
            ("x/b.sh".to_owned(), sha('b'), GitMode::Executable),
        ];
        assert_eq!(
            folder_move("docs", "manuals", &sha('f'), &files, false),
            vec![
                remove("docs", GitMode::Folder),
                blob("manuals/a.md", GitMode::File, &sha('a')),
                blob("manuals/x/b.sh", GitMode::Executable, &sha('b')),
            ]
        );
        // A folder moved and changed in one run goes file by file.
        let mut v = view(&[
            ("docs/a.md", &sha('a'), GitMode::File),
            ("docs/b.md", &sha('b'), GitMode::File),
        ]);
        folder_item(&mut v, node(9), "docs");
        let p = plan_steps(
            &mut v,
            &[
                save(1, node(100), "docs/a.md", &sha('c')),
                rename(2, node(9), Some(LIB), "manuals"),
            ],
        );
        assert_eq!(
            p.changes,
            vec![
                remove("docs", GitMode::Folder),
                blob("manuals/a.md", GitMode::File, &sha('c')),
                blob("manuals/b.md", GitMode::File, &sha('b')),
            ]
        );
    }

    #[test]
    fn a_copy_within_reuses_blob_ids() {
        let mut v = view(&[("a.md", &sha('a'), GitMode::File)]);
        let p = plan_steps(&mut v, &[save(1, node(7), "copy of a.md", &sha('a'))]);
        assert!(p.uploads.is_empty(), "{:?}", p.uploads);
        assert_eq!(
            p.changes,
            vec![blob("copy of a.md", GitMode::File, &sha('a'))]
        );
    }

    #[test]
    fn a_delete_removes_the_path() {
        let mut v = view(&[
            ("a.md", &sha('a'), GitMode::File),
            ("old/b.md", &sha('b'), GitMode::File),
        ]);
        folder_item(&mut v, node(9), "old");
        let p = plan_steps(
            &mut v,
            &[
                Step::Delete {
                    seq: 1,
                    node: node(100),
                },
                Step::Delete {
                    seq: 2,
                    node: node(9),
                },
            ],
        );
        assert_eq!(
            p.changes,
            vec![
                remove("old", GitMode::Folder),
                remove("a.md", GitMode::File)
            ]
        );
        assert_eq!(v.items[&node(101)].branch, None);
    }

    #[test]
    fn a_restore_sets_the_blob_it_had() {
        let mut v = view(&[("a.md", &sha('a'), GitMode::File)]);
        plan_steps(
            &mut v,
            &[Step::Delete {
                seq: 1,
                node: node(100),
            }],
        );
        let p = plan_steps(
            &mut v,
            &[Step::Restore {
                seq: 2,
                node: node(100),
            }],
        );
        assert_eq!(p.changes, vec![blob("a.md", GitMode::File, &sha('a'))]);
        assert!(p.uploads.is_empty());
    }

    #[test]
    fn a_restored_executable_stays_executable() {
        let mut v = view(&[("run.sh", &sha('a'), GitMode::Executable)]);
        plan_steps(
            &mut v,
            &[Step::Delete {
                seq: 1,
                node: node(100),
            }],
        );
        // As a later turn reads it back: off the branch, recorded as an executable.
        v.items.get_mut(&node(100)).unwrap().branch = None;
        let p = plan_steps(
            &mut v,
            &[Step::Restore {
                seq: 2,
                node: node(100),
            }],
        );
        assert_eq!(
            p.changes,
            vec![blob("run.sh", GitMode::Executable, &sha('a'))]
        );
    }

    #[test]
    fn a_folder_restore_leaves_what_was_binned_on_its_own() {
        let mut v = view(&[
            ("old/b.md", &sha('b'), GitMode::File),
            ("old/c.md", &sha('c'), GitMode::File),
        ]);
        folder_item(&mut v, node(9), "old");
        // c.md was deleted on its own first, then the folder.
        plan_steps(
            &mut v,
            &[
                Step::Delete {
                    seq: 1,
                    node: node(101),
                },
                Step::Delete {
                    seq: 2,
                    node: node(9),
                },
            ],
        );
        v.items.get_mut(&node(101)).unwrap().binned = true;
        let p = plan_steps(
            &mut v,
            &[Step::Restore {
                seq: 3,
                node: node(9),
            }],
        );
        assert_eq!(p.changes, vec![blob("old/b.md", GitMode::File, &sha('b'))]);
        assert_eq!(v.items[&node(101)].branch, None, "c.md stays in the bin");
    }

    #[test]
    fn an_empty_folder_makes_no_entry() {
        let mut v = view(&[]);
        let p = plan_steps(
            &mut v,
            &[Step::Folder {
                seq: 1,
                node: node(9),
                parent: Some(LIB),
                name: "New".to_owned(),
            }],
        );
        assert!(p.changes.is_empty());
        assert_eq!(p.skipped_folders, vec![node(9)]);
        let p = plan_steps(
            &mut v,
            &[
                Step::Folder {
                    seq: 1,
                    node: node(9),
                    parent: Some(LIB),
                    name: "New".to_owned(),
                },
                save(2, node(10), "New/a.md", &sha('a')),
            ],
        );
        assert!(p.skipped_folders.is_empty());
        assert_eq!(p.changes, vec![blob("New/a.md", GitMode::File, &sha('a'))]);
        assert_eq!(v.items[&node(9)].branch.as_deref(), Some("New"));
    }

    #[test]
    fn a_save_queued_after_a_rename_lands_at_the_new_path() {
        let mut v = view(&[("a.md", &sha('a'), GitMode::File)]);
        let p = plan_steps(
            &mut v,
            &[
                rename(1, node(100), Some(LIB), "b.md"),
                save(2, node(100), "b.md", &sha('b')),
            ],
        );
        assert_eq!(
            p.changes,
            vec![
                remove("a.md", GitMode::File),
                blob("b.md", GitMode::File, &sha('b')),
            ]
        );
    }

    #[test]
    fn small_text_goes_inline() {
        assert_eq!(inline_text(b"hello\n").as_deref(), Some("hello\n"));
        assert_eq!(inline_text(b"a\0b"), None);
        assert_eq!(inline_text(&[0xff, 0xfe]), None);
        assert_eq!(inline_text(&vec![b'a'; 64 * 1024 + 1]), None);
        let mut v = view(&[]);
        let p = plan_steps(
            &mut v,
            &[Step::Save {
                seq: 1,
                node: node(7),
                path: "a.md".to_owned(),
                sha256: [0; 32],
                size: 6,
                git_sha: sha('a'),
                text: Some("hello\n".to_owned()),
            }],
        );
        assert_eq!(
            p.changes,
            vec![TreeChange {
                path: "a.md".to_owned(),
                mode: GitMode::File,
                to: TreeTo::Inline("hello\n".to_owned()),
            }]
        );
        assert!(p.uploads.iter().all(|u| u.inline));
    }

    fn entry(seq: i64, by: u128) -> QueueEntry {
        QueueEntry {
            seq,
            library: LIB,
            node: node(50 + u128::try_from(seq).unwrap()),
            by: UserId(Uuid::from_u128(by)),
            made_at: OffsetDateTime::now_utc(),
            what: records::Queued::Op {
                kind: records::OpKind::Delete,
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
    fn runs_are_cut_by_person() {
        let queue = vec![entry(1, 1), entry(2, 1), entry(3, 2), entry(4, 1)];
        let runs = runs_by_person(&queue);
        let seqs: Vec<Vec<i64>> = runs
            .iter()
            .map(|run| run.iter().map(|e| e.seq).collect())
            .collect();
        assert_eq!(seqs, vec![vec![1, 2], vec![3], vec![4]]);
    }

    fn trailers(text: &str) -> &str {
        text.rsplit_once("\n\n").unwrap().1
    }

    #[test]
    fn message_of_one_change() {
        let text = message("Ada", &["Update budget.xlsx".to_owned()], &[]);
        assert_eq!(
            text,
            "Update budget.xlsx\n\nEdited-in: ShareCraft\nShareCraft-Person: Ada"
        );
    }

    #[test]
    fn message_of_a_rename() {
        let text = message(
            "Ada",
            &["Rename notes.md to archive/notes.md".to_owned()],
            &[],
        );
        assert!(text.starts_with("Rename notes.md to archive/notes.md\n\n"));
    }

    #[test]
    fn message_of_an_upload_of_many() {
        let lines: Vec<String> = (0..14)
            .map(|i| format!("Upload photos/2026/{i}.jpg"))
            .collect();
        let text = message("Ada", &lines, &[]);
        let mut parts = text.split("\n\n");
        assert_eq!(parts.next(), Some("Upload 14 files to photos/2026"));
        assert_eq!(parts.next().unwrap().lines().count(), 14);
    }

    #[test]
    fn subject_never_exceeds_72() {
        let long = format!("Update {}", "a/".repeat(60));
        let text = message("Ada", &[long], &[]);
        let first = text.lines().next().unwrap();
        assert!(first.chars().count() <= SUBJECT_MAX, "{first}");
    }

    #[test]
    fn trailers_end_the_message() {
        let text = message(
            "Ada Admin",
            &["Update a.md".to_owned(), "Delete b.md".to_owned()],
            &[("a.md".to_owned(), "a1b2c3d by Bob".to_owned())],
        );
        assert_eq!(
            trailers(&text),
            "Edited-in: ShareCraft\nShareCraft-Person: Ada Admin"
        );
        assert!(text.contains("a.md replaces the version from a1b2c3d by Bob."));
    }

    #[test]
    fn co_authors_join_the_trailers() {
        let text = with_co_authors(
            message("Ada Admin", &["Update book.xlsx".to_owned()], &[]),
            &[(
                "Bob <Builder>".to_owned(),
                "0a1b2c3d@users.sharecraft.invalid".to_owned(),
            )],
        );
        assert_eq!(
            trailers(&text),
            "Edited-in: ShareCraft\nShareCraft-Person: Ada Admin\n\
             Co-authored-by: Bob  Builder <0a1b2c3d@users.sharecraft.invalid>"
        );
        assert_eq!(with_co_authors("x".to_owned(), &[]), "x");
    }

    #[test]
    fn author_email_is_not_mail() {
        let email = author_email(UserId(Uuid::from_u128(
            0xabcd_ef01_2345_6789_0000_0000_0000_0000,
        )));
        assert_eq!(email, "abcdef01@users.sharecraft.invalid");
    }

    #[tokio::test]
    async fn pace_refuses_past_the_hourly_count() {
        let key = Uuid::new_v4();
        pace(key, Duration::ZERO, 2).await.unwrap();
        pace(key, Duration::ZERO, 2).await.unwrap();
        let until = pace(key, Duration::ZERO, 2).await.unwrap_err();
        let now = OffsetDateTime::now_utc();
        assert!(until > now && until <= now + time::Duration::HOUR);
    }
}
