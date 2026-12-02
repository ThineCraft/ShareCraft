//! A fake GitHub REST API for tests and development: an axum app on 127.0.0.1 serving one
//! repository from an in-memory model, with the endpoints the GitHub client uses, ETags and
//! `304`, tarballs built with the real `tar` and `flate2`, the Git Data write side, branch
//! protection and rulesets, and switches that force GitHub's failures.
//!
//! ```text
//! GET   /repos/{o}/{r}                          the repository (archived, private, size)
//! GET   /repos/{o}/{r}/commits/{ref}            the head of a branch (or a commit), ETag, 304
//! GET   /repos/{o}/{r}/git/trees/{sha}          recursive listing
//! GET   /repos/{o}/{r}/git/blobs/{sha}          base64 JSON, or raw bytes
//! GET   /repos/{o}/{r}/tarball/{sha}            302 to /_codeload/...
//! POST  /repos/{o}/{r}/git/blobs                201 {sha}
//! POST  /repos/{o}/{r}/git/trees                base_tree; sha null removes a path (a folder
//!                                               too); inline content; a folder set to a tree id
//! POST  /repos/{o}/{r}/git/commits              201 {sha}
//! GET   /repos/{o}/{r}/git/commits/{sha}
//! PATCH /repos/{o}/{r}/git/refs/heads/{branch}  force false: 422 "Update is not a fast forward"
//!                                               unless the new commit descends from the head;
//!                                               422 naming the rule on a protected branch
//! GET   /repos/{o}/{r}/branches/{b}             protected
//! GET   /repos/{o}/{r}/branches/{b}/protection  404 "Branch not protected" without rules
//! GET   /repos/{o}/{r}/rules/branches/{b}       the rulesets' rules for the branch
//! ```
//!
//! `cargo xtask fake-github [--port 8211] [--owner o] [--repo r] [--branch b] [--files n]`
//! serves a sample public repository for development. In tests it stops when dropped.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    dead_code
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures_util::StreamExt;
use time::OffsetDateTime;

/// The author name every commit the fake makes itself carries.
pub const AUTHOR_NAME: &str = "Octo Cat";
/// The author address every commit the fake makes itself carries.
pub const AUTHOR_EMAIL: &str = "octo@example.invalid";

/// A commit the fake made: its id and its root tree's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitId {
    pub sha: String,
    pub tree: String,
}

/// One entry of a commit's tree, as a test describes it.
#[derive(Clone, Debug)]
pub enum FakeEntry {
    /// A regular file: its path and bytes.
    File(String, Vec<u8>),
    /// A symbolic link (mode 120000): its path and target.
    Symlink(String, String),
    /// A submodule (type `commit`): its path and the commit it pins.
    Submodule(String, String),
}

/// A commit on a branch, as [`FakeGithub::commits_on`] lists it.
#[derive(Clone, Debug)]
pub struct FakeCommit {
    pub sha: String,
    pub parent: Option<String>,
    pub tree: String,
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    /// The paths of the files (not folders) in its tree.
    pub paths: Vec<String>,
}

/// A rule on a branch, set as classic protection or as a ruleset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeRule {
    PullRequests,
    StatusChecks,
    Signed,
    PushLimited,
    /// Requires a linear history: a fast-forward move is no obstacle.
    LinearHistory,
    /// Forbids force pushes: a fast-forward move is no obstacle.
    NoForcePush,
}

impl FakeRule {
    /// Whether the rule refuses a direct, fast-forward, unsigned commit.
    fn blocks(self) -> bool {
        matches!(
            self,
            FakeRule::PullRequests
                | FakeRule::StatusChecks
                | FakeRule::Signed
                | FakeRule::PushLimited
        )
    }

    fn ruleset_type(self) -> &'static str {
        match self {
            FakeRule::PullRequests => "pull_request",
            FakeRule::StatusChecks => "required_status_checks",
            FakeRule::Signed => "required_signatures",
            FakeRule::PushLimited => "update",
            FakeRule::LinearHistory => "required_linear_history",
            FakeRule::NoForcePush => "non_fast_forward",
        }
    }

    fn violation(self) -> &'static str {
        match self {
            FakeRule::PullRequests => "Changes must be made through a pull request.",
            FakeRule::StatusChecks => "Required status check \"ci\" is expected.",
            FakeRule::Signed => "Commits must have verified signatures.",
            FakeRule::PushLimited => "Cannot update this protected ref.",
            FakeRule::LinearHistory => "This branch must not contain merge commits.",
            FakeRule::NoForcePush => "Cannot force-push to this branch.",
        }
    }
}

/// One row of a recursive tree listing, its path relative to the tree.
#[derive(Clone, Debug)]
struct TreeRow {
    path: String,
    mode: String,
    kind: &'static str,
    sha: String,
    size: Option<u64>,
}

#[derive(Clone, Debug)]
struct CommitRecord {
    tree: String,
    parents: Vec<String>,
    author_name: String,
    author_email: String,
    date: String,
    message: String,
}

/// The repository the fake serves.
#[derive(Default)]
pub struct FakeRepo {
    /// Branch name to commit id.
    pub branches: BTreeMap<String, String>,
    commits: HashMap<String, CommitRecord>,
    /// Tree id (root or folder) to its recursive listing, paths relative to that tree.
    trees: HashMap<String, Vec<TreeRow>>,
    /// Blob id to bytes.
    pub blobs: HashMap<String, Vec<u8>>,
}

#[derive(Default)]
struct Model {
    owner: String,
    name: String,
    repo: FakeRepo,
    /// The one token that is valid; the repository is private when set.
    token: Option<String>,
    size_kb: Option<u64>,
    made: u64,
    truncate_trees: bool,
    hold_open_blobs: bool,
    archived: bool,
    /// (branch, rule, as a ruleset)
    rules: Vec<(String, FakeRule, bool)>,
    /// The reset time (seconds since 1970) for the next request's primary rate-limit answer.
    rate_limit_next: Option<i64>,
    /// The message of a bare 403 the next request is answered with.
    forbid_next: Option<String>,
    /// Seconds for the next request's `429` with `retry-after`.
    retry_after_next: Option<u64>,
    /// Seconds for the next request's `403` naming the secondary limit, with `retry-after`.
    secondary_limit_next: Option<u64>,
    /// A status the next request is answered with; its body echoes the `Authorization` header.
    fail_next: Option<u16>,
    /// A status the next write request is answered with.
    refuse_write_next: Option<u16>,
    /// Files outside pushes commit on the branch just before the next ref moves, one each.
    push_before_next_move: Vec<Vec<(String, Vec<u8>)>>,
    /// Where tarball downloads are redirected; this fake itself when unset.
    redirect_tarballs_to: Option<String>,
    counts: HashMap<String, usize>,
    last_headers: HeaderMap,
    content_requests: Vec<(String, Instant)>,
    moves: Vec<(String, bool)>,
}

/// A running fake GitHub. Dropping it stops it.
pub struct FakeGithub {
    pub addr: SocketAddr,
    model: Arc<Mutex<Model>>,
    blob_gate: Arc<tokio::sync::RwLock<()>>,
    blobs_waiting: Arc<AtomicUsize>,
    commit_gate: Arc<tokio::sync::RwLock<()>>,
    commits_waiting: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeGithub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The Git object id of `kind` with `data`, lower-case hex, computed with gix directly (not
/// with the code under test).
fn object_id(kind: gix::objs::Kind, data: &[u8]) -> String {
    gix::objs::compute_hash(gix::hash::Kind::Sha1, kind, data)
        .unwrap()
        .to_string()
}

fn now_text() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

impl Model {
    fn add_blob(&mut self, bytes: &[u8]) -> String {
        let sha = object_id(gix::objs::Kind::Blob, bytes);
        self.repo.blobs.insert(sha.clone(), bytes.to_vec());
        sha
    }

    /// Stores the tree holding `leaves` (files, links and submodules; paths relative to it)
    /// and every folder tree inside it; answers its id. Folder ids depend only on what they
    /// hold, so a folder moved whole keeps its id.
    fn store_tree(&mut self, leaves: &[TreeRow]) -> String {
        let mut dirs = BTreeSet::new();
        for leaf in leaves {
            if let Some((dir, _)) = leaf.path.split_once('/') {
                dirs.insert(dir.to_owned());
            }
        }
        let mut rows: Vec<TreeRow> = leaves.to_vec();
        for dir in &dirs {
            let prefix = format!("{dir}/");
            let inner: Vec<TreeRow> = leaves
                .iter()
                .filter_map(|leaf| {
                    leaf.path.strip_prefix(&prefix).map(|rest| TreeRow {
                        path: rest.to_owned(),
                        ..leaf.clone()
                    })
                })
                .collect();
            let sha = self.store_tree(&inner);
            let inner_rows = self.repo.trees[&sha].clone();
            rows.push(TreeRow {
                path: dir.clone(),
                mode: "040000".to_owned(),
                kind: "tree",
                sha,
                size: None,
            });
            // Nested folders of the folder, with their paths from this tree.
            for row in inner_rows.into_iter().filter(|row| row.kind == "tree") {
                rows.push(TreeRow {
                    path: format!("{dir}/{}", row.path),
                    ..row
                });
            }
        }
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        let mut sorted_leaves: Vec<&TreeRow> = leaves.iter().collect();
        sorted_leaves.sort_by(|a, b| a.path.cmp(&b.path));
        let listing: String = sorted_leaves
            .iter()
            .map(|row| format!("{} {} {}\n", row.mode, row.path, row.sha))
            .collect();
        let sha = object_id(gix::objs::Kind::Tree, listing.as_bytes());
        self.repo.trees.insert(sha.clone(), rows);
        sha
    }

    fn leaves(&self, tree: &str) -> Option<Vec<TreeRow>> {
        Some(
            self.repo
                .trees
                .get(tree)?
                .iter()
                .filter(|row| row.kind != "tree")
                .cloned()
                .collect(),
        )
    }

    fn make_commit(
        &mut self,
        tree: &str,
        parents: Vec<String>,
        author_name: &str,
        author_email: &str,
        message: &str,
    ) -> String {
        self.made += 1;
        let text = format!(
            "tree {tree}\nparents {}\nauthor {author_name} <{author_email}>\nn {}\n\n{message}",
            parents.join(" "),
            self.made
        );
        let sha = object_id(gix::objs::Kind::Commit, text.as_bytes());
        self.repo.commits.insert(
            sha.clone(),
            CommitRecord {
                tree: tree.to_owned(),
                parents,
                author_name: author_name.to_owned(),
                author_email: author_email.to_owned(),
                date: now_text(),
                message: message.to_owned(),
            },
        );
        sha
    }

    /// Commits `leaves` as the whole tree of `branch` by the fake's own author.
    fn commit_leaves(&mut self, branch: &str, leaves: &[TreeRow]) -> CommitId {
        let tree = self.store_tree(leaves);
        let parents = self
            .repo
            .branches
            .get(branch)
            .cloned()
            .into_iter()
            .collect();
        let message = format!("Outside change {}", self.made + 1);
        let sha = self.make_commit(&tree, parents, AUTHOR_NAME, AUTHOR_EMAIL, &message);
        self.repo.branches.insert(branch.to_owned(), sha.clone());
        CommitId { sha, tree }
    }

    /// Commits `files` on top of `branch`'s tree, removing `removed`.
    fn push(&mut self, branch: &str, files: &[(String, Vec<u8>)], removed: &[String]) -> CommitId {
        let mut leaves = self.head_leaves(branch);
        leaves.retain(|leaf| {
            !removed
                .iter()
                .any(|gone| leaf.path == *gone || leaf.path.starts_with(&format!("{gone}/")))
                && !files.iter().any(|(path, _)| leaf.path == *path)
        });
        for (path, bytes) in files {
            let sha = self.add_blob(bytes);
            leaves.push(TreeRow {
                path: path.clone(),
                mode: "100644".to_owned(),
                kind: "blob",
                sha,
                size: Some(bytes.len() as u64),
            });
        }
        self.commit_leaves(branch, &leaves)
    }

    fn head_leaves(&self, branch: &str) -> Vec<TreeRow> {
        self.repo
            .branches
            .get(branch)
            .and_then(|head| self.repo.commits.get(head))
            .and_then(|commit| self.leaves(&commit.tree))
            .unwrap_or_default()
    }

    fn descends_from(&self, commit: &str, ancestor: &str) -> bool {
        let mut todo = vec![commit.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(sha) = todo.pop() {
            if sha == ancestor {
                return true;
            }
            if !seen.insert(sha.clone()) {
                continue;
            }
            if let Some(record) = self.repo.commits.get(&sha) {
                todo.extend(record.parents.iter().cloned());
            }
        }
        false
    }

    fn commit_json(&self, sha: &str) -> Option<serde_json::Value> {
        let record = self.repo.commits.get(sha)?;
        Some(serde_json::json!({
            "sha": sha,
            "tree": { "sha": record.tree },
            "parents": record.parents.iter().map(|p| serde_json::json!({ "sha": p })).collect::<Vec<_>>(),
            "message": record.message,
            "author": { "name": record.author_name, "email": record.author_email, "date": record.date },
            "committer": { "name": "GitHub", "email": "noreply@github.com", "date": record.date },
            "verification": { "verified": false, "reason": "unsigned" },
        }))
    }
}

impl FakeGithub {
    /// Starts a fake serving the empty public repository `owner/name` on a free port.
    pub async fn start(owner: &str, name: &str) -> FakeGithub {
        FakeGithub::start_at(owner, name, 0).await.unwrap()
    }

    /// Starts a fake serving the empty public repository `owner/name` on `port` of 127.0.0.1.
    pub async fn start_at(owner: &str, name: &str, port: u16) -> std::io::Result<FakeGithub> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let addr = listener.local_addr()?;
        let model = Arc::new(Mutex::new(Model {
            owner: owner.to_owned(),
            name: name.to_owned(),
            ..Model::default()
        }));
        let blob_gate = Arc::new(tokio::sync::RwLock::new(()));
        let blobs_waiting = Arc::new(AtomicUsize::new(0));
        let commit_gate = Arc::new(tokio::sync::RwLock::new(()));
        let commits_waiting = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(handle).with_state(Shared {
            model: model.clone(),
            addr,
            blob_gate: blob_gate.clone(),
            blobs_waiting: blobs_waiting.clone(),
            commit_gate: commit_gate.clone(),
            commits_waiting: commits_waiting.clone(),
        });
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(FakeGithub {
            addr,
            model,
            blob_gate,
            blobs_waiting,
            commit_gate,
            commits_waiting,
            task,
        })
    }

    /// `http://127.0.0.1:<port>`, the API base address to give the client.
    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Commits `files` (path, bytes) as the whole tree of `branch`, creating the branch.
    pub fn commit(&self, branch: &str, files: &[(&str, Vec<u8>)]) -> CommitId {
        let entries = files
            .iter()
            .map(|(path, bytes)| FakeEntry::File((*path).to_owned(), bytes.clone()))
            .collect();
        self.commit_entries(branch, entries)
    }

    /// Commits `entries` as the whole tree of `branch`, creating the branch.
    pub fn commit_entries(&self, branch: &str, entries: Vec<FakeEntry>) -> CommitId {
        let mut model = self.model.lock().unwrap();
        let mut leaves = Vec::new();
        for entry in &entries {
            let row = match entry {
                FakeEntry::File(path, bytes) => TreeRow {
                    path: path.clone(),
                    mode: "100644".to_owned(),
                    kind: "blob",
                    sha: model.add_blob(bytes),
                    size: Some(bytes.len() as u64),
                },
                FakeEntry::Symlink(path, target) => TreeRow {
                    path: path.clone(),
                    mode: "120000".to_owned(),
                    kind: "blob",
                    sha: model.add_blob(target.as_bytes()),
                    size: Some(target.len() as u64),
                },
                FakeEntry::Submodule(path, sha) => TreeRow {
                    path: path.clone(),
                    mode: "160000".to_owned(),
                    kind: "commit",
                    sha: sha.clone(),
                    size: None,
                },
            };
            leaves.push(row);
        }
        model.commit_leaves(branch, &leaves)
    }

    /// An outside push: commits `files` on top of `branch`'s tree, keeping every other file.
    pub fn push(&self, branch: &str, files: &[(&str, Vec<u8>)]) -> CommitId {
        let files: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(path, bytes)| ((*path).to_owned(), bytes.clone()))
            .collect();
        self.model.lock().unwrap().push(branch, &files, &[])
    }

    /// An outside push that removes `paths` (a folder removes all below it) from `branch`.
    pub fn push_removal(&self, branch: &str, paths: &[&str]) -> CommitId {
        let removed: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        self.model.lock().unwrap().push(branch, &[], &removed)
    }

    /// Points `branch` at the earlier commit `sha`, as a force-push back would.
    pub fn reset_branch(&self, branch: &str, sha: &str) {
        let mut model = self.model.lock().unwrap();
        assert!(model.repo.commits.contains_key(sha), "no such commit");
        model
            .repo
            .branches
            .insert(branch.to_owned(), sha.to_owned());
    }

    /// The commit `branch` points at.
    pub fn last_commit(&self, branch: &str) -> String {
        self.model.lock().unwrap().repo.branches[branch].clone()
    }

    /// The commits of `branch`, newest first, following first parents.
    pub fn commits_on(&self, branch: &str) -> Vec<FakeCommit> {
        let model = self.model.lock().unwrap();
        let mut out = Vec::new();
        let mut next = model.repo.branches.get(branch).cloned();
        while let Some(sha) = next {
            let Some(record) = model.repo.commits.get(&sha) else {
                break;
            };
            let mut paths: Vec<String> = model
                .leaves(&record.tree)
                .unwrap_or_default()
                .into_iter()
                .map(|row| row.path)
                .collect();
            paths.sort();
            out.push(FakeCommit {
                sha: sha.clone(),
                parent: record.parents.first().cloned(),
                tree: record.tree.clone(),
                author_name: record.author_name.clone(),
                author_email: record.author_email.clone(),
                message: record.message.clone(),
                paths,
            });
            next = record.parents.first().cloned();
        }
        out
    }

    /// The bytes of the file at `path` on `branch`, if there is one.
    pub fn file_at(&self, branch: &str, path: &str) -> Option<Vec<u8>> {
        let model = self.model.lock().unwrap();
        let row = model
            .head_leaves(branch)
            .into_iter()
            .find(|row| row.path == path && row.kind == "blob")?;
        model.repo.blobs.get(&row.sha).cloned()
    }

    /// The mode (`100644`, `100755`, `120000`, `160000`) of `path` on `branch`.
    pub fn mode_at(&self, branch: &str, path: &str) -> Option<String> {
        let model = self.model.lock().unwrap();
        model
            .head_leaves(branch)
            .into_iter()
            .find(|row| row.path == path)
            .map(|row| row.mode)
    }

    /// The id of the folder `path`'s tree on `branch` (`""` for the root).
    pub fn tree_at(&self, branch: &str, path: &str) -> Option<String> {
        let model = self.model.lock().unwrap();
        let head = model.repo.branches.get(branch)?;
        let root = model.repo.commits.get(head)?.tree.clone();
        if path.is_empty() {
            return Some(root);
        }
        model.repo.trees[&root]
            .iter()
            .find(|row| row.kind == "tree" && row.path == path)
            .map(|row| row.sha.clone())
    }

    /// Sets `rule` on `branch` as classic branch protection.
    pub fn protect(&self, branch: &str, rule: FakeRule) {
        let mut model = self.model.lock().unwrap();
        model.rules.push((branch.to_owned(), rule, false));
    }

    /// Sets `rule` on `branch` as a ruleset.
    pub fn ruleset(&self, branch: &str, rule: FakeRule) {
        let mut model = self.model.lock().unwrap();
        model.rules.push((branch.to_owned(), rule, true));
    }

    /// Archives the repository: it reports `archived`, and every write is refused with `403`.
    pub fn archive(&self) {
        self.model.lock().unwrap().archived = true;
    }

    /// The next request is refused by a secondary rate limit as GitHub answers a write: `403`
    /// naming the secondary limit, with `retry-after`.
    pub fn secondary_limit_next(&self, retry_after: u64) {
        self.model.lock().unwrap().secondary_limit_next = Some(retry_after);
    }

    /// Just before the next ref move, an outside push commits `files` on the branch. Called
    /// again, the move after that is preceded by another push, and so on.
    pub fn push_before_next_move(&self, files: &[(&str, Vec<u8>)]) {
        self.model.lock().unwrap().push_before_next_move.push(
            files
                .iter()
                .map(|(path, bytes)| ((*path).to_owned(), bytes.clone()))
                .collect(),
        );
    }

    /// The next write request (blob, tree, commit or ref move) is answered with `status`:
    /// `401` bad credentials, `403` the token may not write, `422` GitHub refused the content.
    pub fn refuse_write_next(&self, status: u16) {
        self.model.lock().unwrap().refuse_write_next = Some(status);
    }

    /// The content-creating requests received, in order: `blob`, `tree`, `commit` or `ref`,
    /// with the time each arrived.
    pub fn content_requests(&self) -> Vec<(String, Instant)> {
        self.model.lock().unwrap().content_requests.clone()
    }

    /// Every ref move asked for, in order: the commit and whether it was forced.
    pub fn moves(&self) -> Vec<(String, bool)> {
        self.model.lock().unwrap().moves.clone()
    }

    /// Deletes `branch`; its commits stay readable by id.
    pub fn delete_branch(&self, branch: &str) {
        self.model.lock().unwrap().repo.branches.remove(branch);
    }

    /// Renames the repository to `name`: the old name is no longer found, as for a repository
    /// renamed (with no redirect left) or deleted.
    pub fn rename_repo(&self, name: &str) {
        self.model.lock().unwrap().name = name.to_owned();
    }

    /// Every tree listing from now on is truncated, as GitHub's is for a very large tree.
    pub fn force_truncate_trees(&self) {
        self.model.lock().unwrap().truncate_trees = true;
    }

    /// Makes the repository private, readable only with `token`; any other token is refused
    /// with `401`, and no token gets `404`, as GitHub answers.
    pub fn require_token(&self, token: &str) {
        self.model.lock().unwrap().token = Some(token.to_owned());
    }

    /// The next request is refused by the primary rate limit, which resets at `reset`.
    pub fn rate_limit_next(&self, reset: OffsetDateTime) {
        self.model.lock().unwrap().rate_limit_next = Some(reset.unix_timestamp());
    }

    /// Like [`FakeGithub::rate_limit_next`], with the reset given as raw seconds since 1970,
    /// however far off.
    pub fn rate_limit_next_epoch(&self, reset: i64) {
        self.model.lock().unwrap().rate_limit_next = Some(reset);
    }

    /// The next request is answered with a bare 403 (no rate-limit headers) whose message is
    /// `message`.
    pub fn forbid_next(&self, message: &str) {
        self.model.lock().unwrap().forbid_next = Some(message.to_owned());
    }

    /// The next request is refused by a secondary rate limit: `429` with `retry-after`.
    pub fn retry_after_next(&self, seconds: u64) {
        self.model.lock().unwrap().retry_after_next = Some(seconds);
    }

    /// The next request is answered with `status`, its body echoing the `Authorization`
    /// header it carried.
    pub fn fail_next(&self, status: u16) {
        self.model.lock().unwrap().fail_next = Some(status);
    }

    /// The blob endpoint serves `sha` with its first byte changed from now on (same length), as
    /// a corrupted download would arrive. Tarballs are unaffected.
    pub fn corrupt_blob(&self, sha: &str) {
        let mut model = self.model.lock().unwrap();
        let bytes = model.repo.blobs.get_mut(sha).unwrap();
        bytes[0] ^= 0xff;
    }

    /// Blob bodies from now on are sent in full but never end.
    pub fn hold_open_blob_bodies(&self) {
        self.model.lock().unwrap().hold_open_blobs = true;
    }

    /// Tarball downloads are redirected to `origin` (another server) instead of this one.
    pub fn redirect_tarballs_to(&self, origin: &str) {
        self.model.lock().unwrap().redirect_tarballs_to = Some(origin.to_owned());
    }

    /// Overrides the repository size GitHub reports, in KiB.
    pub fn set_size_kb(&self, size_kb: u64) {
        self.model.lock().unwrap().size_kb = Some(size_kb);
    }

    /// The size the repository reports, in KiB: set, or its blobs' bytes rounded up.
    pub fn size_kb(&self) -> u64 {
        let model = self.model.lock().unwrap();
        size_kb(&model)
    }

    /// How many requests reached `endpoint`: `repo`, `commits`, `commits_not_modified` (the
    /// `304` answers among `commits`), `trees`, `blobs`, `tarball`, `codeload` (the download a
    /// tarball request redirects to), `create_blob`, `create_tree`, `create_commit`, `commit`
    /// (reading one by id), `move`, `branch`, `protection` or `rules`.
    pub fn count(&self, endpoint: &str) -> usize {
        let model = self.model.lock().unwrap();
        model.counts.get(endpoint).copied().unwrap_or(0)
    }

    /// Holds every blob read until the answer is dropped: a sync that reads blobs waits in the
    /// middle, before it changes anything.
    pub async fn hold_blobs(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.blob_gate.clone().write_owned().await
    }

    /// Waits (at most five seconds) until a blob request is held by [`FakeGithub::hold_blobs`].
    pub async fn wait_blob_held(&self) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.blobs_waiting.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no blob request arrived"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Holds every head request (`/commits/{ref}`) until the answer is dropped.
    pub async fn hold_commits(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.commit_gate.clone().write_owned().await
    }

    /// Waits until `count` head requests are held by [`FakeGithub::hold_commits`].
    pub async fn wait_commits_held(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.commits_waiting.load(Ordering::SeqCst) < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{count} commit requests did not arrive"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The headers of the last request received.
    pub fn last_headers(&self) -> HeaderMap {
        self.model.lock().unwrap().last_headers.clone()
    }
}

fn size_kb(model: &Model) -> u64 {
    model.size_kb.unwrap_or_else(|| {
        let bytes: u64 = model.repo.blobs.values().map(|b| b.len() as u64).sum();
        bytes.div_ceil(1024)
    })
}

#[derive(Clone)]
struct Shared {
    model: Arc<Mutex<Model>>,
    addr: SocketAddr,
    blob_gate: Arc<tokio::sync::RwLock<()>>,
    blobs_waiting: Arc<AtomicUsize>,
    commit_gate: Arc<tokio::sync::RwLock<()>>,
    commits_waiting: Arc<AtomicUsize>,
}

fn json(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn message(status: StatusCode, text: &str) -> Response {
    json(status, serde_json::json!({ "message": text }))
}

fn not_found() -> Response {
    message(StatusCode::NOT_FOUND, "Not Found")
}

fn invalid(text: &str) -> Response {
    message(StatusCode::UNPROCESSABLE_ENTITY, text)
}

/// Decodes `%XX` escapes in a path segment.
fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&segment[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn is_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

async fn handle(State(shared): State<Shared>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    let method = parts.method.clone();
    let owned: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(str::to_owned)
        .collect();
    if method == Method::GET && owned.len() > 4 && owned[0] == "repos" && owned[3] == "commits" {
        shared.commits_waiting.fetch_add(1, Ordering::SeqCst);
        drop(shared.commit_gate.read().await);
        shared.commits_waiting.fetch_sub(1, Ordering::SeqCst);
    }
    if method == Method::GET && path.contains("/git/blobs/") {
        shared.blobs_waiting.fetch_add(1, Ordering::SeqCst);
        drop(shared.blob_gate.read().await);
        shared.blobs_waiting.fetch_sub(1, Ordering::SeqCst);
    }
    let body = axum::body::to_bytes(body, 256 << 20)
        .await
        .unwrap_or_default();
    let headers = parts.headers;
    let mut model = shared.model.lock().unwrap();
    model.last_headers = headers.clone();
    let segments: Vec<&str> = owned.iter().map(String::as_str).collect();

    if let ["_codeload", _, _, "legacy.tar.gz", commit] = segments.as_slice() {
        *model.counts.entry("codeload".into()).or_default() += 1;
        return match tarball(&model, commit) {
            Some(bytes) => (StatusCode::OK, bytes).into_response(),
            None => not_found(),
        };
    }
    let ["repos", owner, name, rest @ ..] = segments.as_slice() else {
        return not_found();
    };
    let get = method == Method::GET;
    let post = method == Method::POST;
    let patch = method == Method::PATCH;
    let endpoint = match rest {
        [] if get => "repo",
        ["commits", ..] if get => "commits",
        ["git", "trees", _] if get => "trees",
        ["git", "blobs", _] if get => "blobs",
        ["tarball", _] if get => "tarball",
        ["git", "blobs"] if post => "create_blob",
        ["git", "trees"] if post => "create_tree",
        ["git", "commits"] if post => "create_commit",
        ["git", "commits", _] if get => "commit",
        ["git", "refs", "heads", _, ..] if patch => "move",
        ["branches", _, .., "protection"] if get => "protection",
        ["branches", _, ..] if get => "branch",
        ["rules", "branches", _, ..] if get => "rules",
        _ => return not_found(),
    };
    *model.counts.entry(endpoint.into()).or_default() += 1;
    let write = !get;
    if write {
        let kind = match endpoint {
            "create_blob" => "blob",
            "create_tree" => "tree",
            "create_commit" => "commit",
            _ => "ref",
        };
        model
            .content_requests
            .push((kind.to_owned(), Instant::now()));
    }

    if let Some(reset) = model.rate_limit_next.take() {
        return (
            StatusCode::FORBIDDEN,
            [
                ("x-ratelimit-remaining", "0".to_owned()),
                ("x-ratelimit-reset", reset.to_string()),
            ],
            r#"{"message":"API rate limit exceeded"}"#,
        )
            .into_response();
    }
    if let Some(seconds) = model.retry_after_next.take() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", seconds.to_string())],
            r#"{"message":"You have exceeded a secondary rate limit"}"#,
        )
            .into_response();
    }
    if let Some(seconds) = model.secondary_limit_next.take() {
        return (
            StatusCode::FORBIDDEN,
            [
                ("retry-after", seconds.to_string()),
                ("content-type", "application/json".to_owned()),
            ],
            r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#,
        )
            .into_response();
    }
    let authorization = headers
        .get(header::AUTHORIZATION)
        .map(|v| v.to_str().unwrap().to_owned());
    if let Some(text) = model.forbid_next.take() {
        return message(StatusCode::FORBIDDEN, &text);
    }
    if let Some(status) = model.fail_next.take() {
        let echoed = authorization.clone().unwrap_or_default();
        return (
            StatusCode::from_u16(status).unwrap(),
            format!("something broke; you sent {echoed}"),
        )
            .into_response();
    }
    if let Some(given) = &authorization {
        let token = given.strip_prefix("Bearer ").unwrap_or_default();
        if model.token.as_deref().is_some_and(|valid| valid != token) {
            return message(StatusCode::UNAUTHORIZED, "Bad credentials");
        }
    } else if model.token.is_some() {
        return not_found();
    }
    if *owner != model.owner || *name != model.name {
        return not_found();
    }
    if write {
        if authorization.is_none() {
            return message(StatusCode::UNAUTHORIZED, "Requires authentication");
        }
        if model.archived {
            return message(
                StatusCode::FORBIDDEN,
                "Repository was archived so is read-only.",
            );
        }
        if let Some(status) = model.refuse_write_next.take() {
            let text = match status {
                401 => "Bad credentials",
                403 => "Resource not accessible by personal access token",
                422 => "Invalid tree info",
                _ => "Refused",
            };
            return message(StatusCode::from_u16(status).unwrap(), text);
        }
    }
    let input: serde_json::Value = if write {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return message(StatusCode::BAD_REQUEST, "Problems parsing JSON"),
        }
    } else {
        serde_json::Value::Null
    };

    match rest {
        [] => json(
            StatusCode::OK,
            serde_json::json!({
                "full_name": format!("{}/{}", model.owner, model.name),
                "private": model.token.is_some(),
                "size": size_kb(&model),
                "default_branch": model.repo.branches.keys().next().cloned()
                    .unwrap_or_else(|| "main".to_owned()),
                "archived": model.archived,
            }),
        ),
        ["commits", reference @ ..] => {
            let reference = decode(&reference.join("/"));
            let sha = match model.repo.branches.get(&reference) {
                Some(sha) => sha.clone(),
                None if model.repo.commits.contains_key(&reference) => reference.clone(),
                None => {
                    // GitHub answers 422 for a ref that names no commit.
                    return invalid(&format!("No commit found for SHA: {reference}"));
                }
            };
            let etag = format!("\"{sha}\"");
            let matches = headers
                .get(header::IF_NONE_MATCH)
                .is_some_and(|given| given.to_str().unwrap() == etag);
            if matches {
                *model
                    .counts
                    .entry("commits_not_modified".into())
                    .or_default() += 1;
                return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
            }
            let record = model.repo.commits.get(&sha).unwrap().clone();
            let mut response = json(
                StatusCode::OK,
                serde_json::json!({
                    "sha": sha,
                    "parents": record.parents.iter().map(|p| serde_json::json!({ "sha": p })).collect::<Vec<_>>(),
                    "commit": {
                        "tree": { "sha": record.tree },
                        "message": record.message,
                        "author": { "name": record.author_name, "email": record.author_email, "date": record.date },
                    },
                }),
            );
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
            response
        }
        ["git", "trees", sha] => {
            let Some(rows) = model.repo.trees.get(*sha) else {
                return not_found();
            };
            let mut rows = rows.clone();
            if model.truncate_trees {
                rows.truncate(rows.len() / 2);
            }
            json(
                StatusCode::OK,
                serde_json::json!({
                    "sha": sha,
                    "tree": tree_json(&rows),
                    "truncated": model.truncate_trees,
                }),
            )
        }
        ["git", "blobs", sha] => {
            let Some(bytes) = model.repo.blobs.get(*sha).cloned() else {
                return not_found();
            };
            let raw = headers
                .get(header::ACCEPT)
                .is_some_and(|accept| accept == "application/vnd.github.raw+json");
            if !raw {
                let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return json(
                    StatusCode::OK,
                    serde_json::json!({ "sha": sha, "size": bytes.len(), "encoding": "base64", "content": content }),
                );
            }
            if model.hold_open_blobs {
                let first =
                    futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(bytes))]);
                let body = Body::from_stream(first.chain(futures_util::stream::pending()));
                return (StatusCode::OK, body).into_response();
            }
            (StatusCode::OK, bytes).into_response()
        }
        ["tarball", commit] => {
            let target = model
                .redirect_tarballs_to
                .clone()
                .unwrap_or_else(|| format!("http://{}", shared.addr));
            let location = format!(
                "{target}/_codeload/{}/{}/legacy.tar.gz/{commit}",
                model.owner, model.name
            );
            (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
        }
        ["git", "blobs"] => create_blob(&mut model, &input),
        ["git", "trees"] => create_tree(&mut model, &input),
        ["git", "commits"] => create_commit(&mut model, &input),
        ["git", "commits", sha] => match model.commit_json(sha) {
            Some(value) => json(StatusCode::OK, value),
            None => not_found(),
        },
        ["git", "refs", "heads", branch @ ..] => {
            let branch = decode(&branch.join("/"));
            move_ref(&mut model, &branch, &input)
        }
        ["branches", branch @ .., "protection"] => {
            let branch = decode(&branch.join("/"));
            protection(&model, &branch)
        }
        ["branches", branch @ ..] => {
            let branch = decode(&branch.join("/"));
            let Some(sha) = model.repo.branches.get(&branch).cloned() else {
                return message(StatusCode::NOT_FOUND, "Branch not found");
            };
            let protected = model.rules.iter().any(|(b, _, _)| *b == branch);
            json(
                StatusCode::OK,
                serde_json::json!({ "name": branch, "commit": { "sha": sha }, "protected": protected }),
            )
        }
        ["rules", "branches", branch @ ..] => {
            let branch = decode(&branch.join("/"));
            let rules: Vec<serde_json::Value> = model
                .rules
                .iter()
                .filter(|(b, _, ruleset)| *b == branch && *ruleset)
                .map(|(_, rule, _)| {
                    serde_json::json!({
                        "type": rule.ruleset_type(),
                        "ruleset_source_type": "Repository",
                        "ruleset_source": format!("{}/{}", model.owner, model.name),
                        "ruleset_id": 1,
                    })
                })
                .collect();
            json(StatusCode::OK, serde_json::Value::Array(rules))
        }
        _ => not_found(),
    }
}

fn tree_json(rows: &[TreeRow]) -> Vec<serde_json::Value> {
    rows.iter()
        .map(|row| {
            let mut value = serde_json::json!({
                "path": row.path, "mode": row.mode, "type": row.kind, "sha": row.sha,
            });
            if let Some(size) = row.size {
                value["size"] = size.into();
            }
            value
        })
        .collect()
}

fn create_blob(model: &mut Model, input: &serde_json::Value) -> Response {
    let Some(content) = input["content"].as_str() else {
        return invalid("Invalid request.\n\n\"content\" wasn't supplied.");
    };
    let bytes = match input["encoding"].as_str().unwrap_or("utf-8") {
        "base64" => match base64::engine::general_purpose::STANDARD.decode(content) {
            Ok(bytes) => bytes,
            Err(_) => return invalid("Invalid base64 content"),
        },
        "utf-8" => content.as_bytes().to_vec(),
        _ => return invalid("Invalid encoding"),
    };
    let sha = model.add_blob(&bytes);
    json(
        StatusCode::CREATED,
        serde_json::json!({ "sha": sha, "url": format!("/git/blobs/{sha}") }),
    )
}

fn create_tree(model: &mut Model, input: &serde_json::Value) -> Response {
    let mut leaves = match input["base_tree"].as_str() {
        Some(base) => match model.leaves(base) {
            Some(leaves) => leaves,
            None => return invalid("base_tree is not a valid tree oid"),
        },
        None => Vec::new(),
    };
    let Some(entries) = input["tree"].as_array() else {
        return invalid("Invalid request.\n\n\"tree\" wasn't supplied.");
    };
    for entry in entries {
        let Some(path) = entry["path"].as_str() else {
            return invalid("Invalid tree info");
        };
        if !valid_path(path) {
            return invalid("Invalid tree info");
        }
        let mode = entry["mode"].as_str().unwrap_or("100644").to_owned();
        let kind = entry["type"].as_str().unwrap_or("blob");
        let under = format!("{path}/");
        let clear = |leaves: &mut Vec<TreeRow>| {
            leaves.retain(|leaf| leaf.path != path && !leaf.path.starts_with(&under));
        };
        if let Some(content) = entry["content"].as_str() {
            clear(&mut leaves);
            let sha = model.add_blob(content.as_bytes());
            leaves.push(TreeRow {
                path: path.to_owned(),
                mode,
                kind: "blob",
                sha,
                size: Some(content.len() as u64),
            });
            continue;
        }
        match &entry["sha"] {
            serde_json::Value::Null => clear(&mut leaves),
            serde_json::Value::String(sha) => match kind {
                "tree" => {
                    let Some(inner) = model.leaves(sha) else {
                        return invalid("tree.sha is not a valid tree");
                    };
                    clear(&mut leaves);
                    leaves.extend(inner.into_iter().map(|leaf| TreeRow {
                        path: format!("{path}/{}", leaf.path),
                        ..leaf
                    }));
                }
                "commit" => {
                    clear(&mut leaves);
                    leaves.push(TreeRow {
                        path: path.to_owned(),
                        mode: "160000".to_owned(),
                        kind: "commit",
                        sha: sha.clone(),
                        size: None,
                    });
                }
                _ => {
                    let Some(size) = model.repo.blobs.get(sha).map(|b| b.len() as u64) else {
                        return invalid("tree.sha is not a valid blob");
                    };
                    clear(&mut leaves);
                    leaves.push(TreeRow {
                        path: path.to_owned(),
                        mode,
                        kind: "blob",
                        sha: sha.clone(),
                        size: Some(size),
                    });
                }
            },
            _ => return invalid("Invalid tree info"),
        }
    }
    let sha = model.store_tree(&leaves);
    let rows = model.repo.trees[&sha].clone();
    json(
        StatusCode::CREATED,
        serde_json::json!({ "sha": sha, "tree": tree_json(&rows), "truncated": false }),
    )
}

fn create_commit(model: &mut Model, input: &serde_json::Value) -> Response {
    let Some(tree) = input["tree"].as_str() else {
        return invalid("Invalid request.\n\n\"tree\" wasn't supplied.");
    };
    if !model.repo.trees.contains_key(tree) {
        return invalid("Tree SHA does not exist");
    }
    let mut parents = Vec::new();
    for parent in input["parents"].as_array().cloned().unwrap_or_default() {
        let Some(parent) = parent.as_str() else {
            return invalid("Invalid parents");
        };
        if !model.repo.commits.contains_key(parent) {
            return invalid("Parent SHA does not exist or is not a commit object");
        }
        parents.push(parent.to_owned());
    }
    let message_text = input["message"].as_str().unwrap_or_default().to_owned();
    let author_name = input["author"]["name"]
        .as_str()
        .unwrap_or(AUTHOR_NAME)
        .to_owned();
    let author_email = input["author"]["email"]
        .as_str()
        .unwrap_or(AUTHOR_EMAIL)
        .to_owned();
    let sha = model.make_commit(tree, parents, &author_name, &author_email, &message_text);
    json(StatusCode::CREATED, model.commit_json(&sha).unwrap())
}

fn move_ref(model: &mut Model, branch: &str, input: &serde_json::Value) -> Response {
    let Some(sha) = input["sha"].as_str().map(str::to_owned) else {
        return invalid("Invalid request.\n\n\"sha\" wasn't supplied.");
    };
    let force = input["force"].as_bool().unwrap_or(false);
    model.moves.push((sha.clone(), force));
    if !model.push_before_next_move.is_empty()
        && let files = model.push_before_next_move.remove(0)
        && model.repo.branches.contains_key(branch)
    {
        model.push(branch, &files, &[]);
    }
    let Some(head) = model.repo.branches.get(branch).cloned() else {
        return invalid("Reference does not exist");
    };
    if !is_sha(&sha) || !model.repo.commits.contains_key(&sha) {
        return invalid("Object does not exist");
    }
    let blocking: Vec<(FakeRule, bool)> = model
        .rules
        .iter()
        .filter(|(b, rule, _)| b == branch && rule.blocks())
        .map(|(_, rule, ruleset)| (*rule, *ruleset))
        .collect();
    if let Some((_, false)) = blocking.iter().find(|(_, ruleset)| !ruleset) {
        return invalid(&format!(
            "Protected branch update failed for refs/heads/{branch}."
        ));
    }
    if let Some((rule, _)) = blocking.first() {
        return message(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "Repository rule violations found\n\n{}\n\n",
                rule.violation()
            ),
        );
    }
    if !force && !model.descends_from(&sha, &head) {
        return invalid("Update is not a fast forward");
    }
    model.repo.branches.insert(branch.to_owned(), sha.clone());
    json(
        StatusCode::OK,
        serde_json::json!({
            "ref": format!("refs/heads/{branch}"),
            "object": { "sha": sha, "type": "commit" },
        }),
    )
}

fn protection(model: &Model, branch: &str) -> Response {
    let classic: Vec<FakeRule> = model
        .rules
        .iter()
        .filter(|(b, _, ruleset)| b == branch && !ruleset)
        .map(|(_, rule, _)| *rule)
        .collect();
    if classic.is_empty() {
        return message(StatusCode::NOT_FOUND, "Branch not protected");
    }
    let has = |rule: FakeRule| classic.contains(&rule);
    let mut value = serde_json::json!({
        "url": format!("/repos/{}/{}/branches/{branch}/protection", model.owner, model.name),
        "required_signatures": { "enabled": has(FakeRule::Signed) },
        "required_linear_history": { "enabled": has(FakeRule::LinearHistory) },
        "allow_force_pushes": { "enabled": !has(FakeRule::NoForcePush) },
        "allow_deletions": { "enabled": false },
        "enforce_admins": { "enabled": false },
    });
    if has(FakeRule::PullRequests) {
        value["required_pull_request_reviews"] =
            serde_json::json!({ "required_approving_review_count": 1 });
    }
    if has(FakeRule::StatusChecks) {
        value["required_status_checks"] = serde_json::json!({ "strict": true, "contexts": ["ci"] });
    }
    if has(FakeRule::PushLimited) {
        value["restrictions"] = serde_json::json!({ "users": [], "teams": [], "apps": [] });
    }
    json(StatusCode::OK, value)
}

/// The gzipped tarball of `commit`, under the top folder `owner-repo-<sha>/`, with a pax
/// global header first as GitHub's has.
fn tarball(model: &Model, commit: &str) -> Option<Vec<u8>> {
    let record = model.repo.commits.get(commit)?;
    let leaves = model.leaves(&record.tree)?;
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    let top = format!("{}-{}-{commit}", model.owner, model.name);

    let pax = {
        let body = format!("comment={commit}\n");
        // The record length counts itself: two digits and a space.
        let len = body.len() + 3;
        format!("{len} {body}")
    };
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::XGlobalHeader);
    header.set_path("pax_global_header").unwrap();
    header.set_size(pax.len() as u64);
    header.set_mode(0o666);
    header.set_cksum();
    builder.append(&header, pax.as_bytes()).unwrap();

    let mut dirs = BTreeSet::new();
    for leaf in &leaves {
        let mut parent = leaf.path.as_str();
        while let Some((dir, _)) = parent.rsplit_once('/') {
            dirs.insert(dir.to_owned());
            parent = dir;
        }
    }
    let dir_header = |name: &str, builder: &mut tar::Builder<_>| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o775);
        header.set_size(0);
        builder
            .append_data(&mut header, format!("{name}/"), std::io::empty())
            .unwrap();
    };
    dir_header(&top, &mut builder);
    for dir in &dirs {
        dir_header(&format!("{top}/{dir}"), &mut builder);
    }
    for leaf in &leaves {
        let path = &leaf.path;
        match (leaf.kind, leaf.mode.as_str()) {
            // GitHub's tarballs hold a submodule as an empty folder.
            ("commit", _) => dir_header(&format!("{top}/{path}"), &mut builder),
            (_, "120000") => {
                let target = String::from_utf8(model.repo.blobs[&leaf.sha].clone()).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder
                    .append_link(&mut header, format!("{top}/{path}"), target)
                    .unwrap();
            }
            (_, mode) => {
                let bytes = &model.repo.blobs[&leaf.sha];
                let mut header = tar::Header::new_gnu();
                header.set_mode(if mode == "100755" { 0o775 } else { 0o664 });
                header.set_size(bytes.len() as u64);
                builder
                    .append_data(&mut header, format!("{top}/{path}"), bytes.as_slice())
                    .unwrap();
            }
        }
    }
    let mut gz = builder.into_inner().unwrap();
    gz.flush().unwrap();
    Some(gz.finish().unwrap())
}

/// `cargo xtask fake-github`: serves a sample public repository on 127.0.0.1 until stopped.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut port: u16 = 8211;
    let mut owner = "octo-org".to_owned();
    let mut repo = "docs".to_owned();
    let mut branch = "main".to_owned();
    let mut files: usize = 20;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |what: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs {what}"))
        };
        match arg.as_str() {
            "--port" => {
                port = value("a port number")?
                    .parse()
                    .map_err(|_| "--port needs a port number")?;
            }
            "--owner" => owner = value("a name")?,
            "--repo" => repo = value("a name")?,
            "--branch" => branch = value("a name")?,
            "--files" => {
                files = value("a number")?
                    .parse()
                    .map_err(|_| "--files needs a number")?;
            }
            other => {
                return Err(format!(
                    "unknown argument {other}; usage: cargo xtask fake-github [--port <n>] \
                     [--owner <name>] [--repo <name>] [--branch <name>] [--files <n>]"
                ));
            }
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the runtime: {e}"))?;
    runtime.block_on(async {
        let fake = FakeGithub::start_at(&owner, &repo, port)
            .await
            .map_err(|e| format!("cannot listen on 127.0.0.1:{port}: {e}"))?;
        let mut sample: Vec<(String, Vec<u8>)> = vec![(
            "README.md".to_owned(),
            format!("# {repo}\n\nA sample repository served by cargo xtask fake-github.\n")
                .into_bytes(),
        )];
        for n in 1..=files {
            sample.push((
                format!("notes/note-{n:03}.md"),
                format!("Note {n}\n").into_bytes(),
            ));
        }
        let refs: Vec<(&str, Vec<u8>)> = sample
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.clone()))
            .collect();
        fake.commit(&branch, &refs);
        println!("fake GitHub on {}", fake.origin());
        println!(
            "repository {owner}/{repo}, branch {branch}, {} files; any token may write",
            refs.len()
        );
        println!("SHARECRAFT_GITHUB_API={}", fake.origin());
        std::future::pending::<()>().await;
        Ok::<(), String>(())
    })
}
