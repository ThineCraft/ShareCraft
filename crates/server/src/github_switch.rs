//! The checks before a GitHub library becomes read and write, and switching both ways (D171,
//! D172, D181, D186). Owned by the GitHub track (Plan 2).
//!
//! Before the switch ShareCraft checks, changing nothing on the branch: (1) a token is stored;
//! (2) the repository is not archived and the branch exists; (3) the token may write, proved by
//! creating one small blob, which adds nothing to any branch; (4) the branch's rules allow a
//! direct commit; (5) the paths under Git LFS are counted (marked, never a refusal). Each
//! failed check is a plain sentence and changes nothing; the check is logged as
//! `github.write_check`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::{DocId, NodeId};
use records::{NewEvent, SourceConfig, SourceKind, User};
use revisions::Content;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::github::{GithubError, RepoRef};
use crate::secrets::Secret;
use crate::source_sync::{SyncError, token_of};

pub(crate) const NO_TOKEN: &str =
    "This library has no token. Add a token that may write to the repository, then try again.";
pub(crate) const ARCHIVED: &str =
    "The repository is archived on GitHub, so ShareCraft can only read it.";
pub(crate) const BRANCH_GONE: &str = "The branch is gone from GitHub.";
pub(crate) const MAY_NOT_WRITE: &str =
    "The token may read this repository but not write to it. Give it Contents: read and write.";
const REPOSITORY_GONE: &str = "The repository is gone from GitHub, or the token cannot see it.";
const TOKEN_REFUSED: &str = "GitHub refused the token: it is wrong, expired or revoked. Enter a token that may write to the repository, then try again.";
const UNREACHABLE: &str =
    "GitHub could not be asked just now, so nothing was changed. Try again in a minute.";
const SLOW_DOWN: &str =
    "GitHub asked ShareCraft to slow down, so nothing was changed. Try again later.";

/// The sentence of `409 github_read_write`: a read-and-write library's branch and folder change
/// only while it is read-only, so the switch back runs its checks on the new branch.
pub(crate) const READ_WRITE_KEEPS_BRANCH: &str = "Make the library read-only before changing its \
     branch or folder. Making it read and write again checks the new branch first.";

/// The few bytes of the write check's blob.
const CHECK_BLOB: &[u8] = b"ShareCraft write check\n";

/// What a passed check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WriteCheck {
    /// The files of the library stored in Git LFS (read-only).
    pub lfs_paths: u64,
    /// Whether the token is a classic token, which may write to every repository its owner can.
    pub classic_token: bool,
}

/// The kind of a GitHub token, read from its prefix (never shown): `classic`, `fine_grained`, or
/// `None` for another (an app's token, say).
pub(crate) fn token_kind(token: &Secret) -> Option<&'static str> {
    let text = token.expose();
    if text.starts_with("ghp_") {
        Some("classic")
    } else if text.starts_with("github_pat_") {
        Some("fine_grained")
    } else {
        None
    }
}

/// The kind of each stored token read so far, by the id of its sealed row: a status answer opens
/// the secret store once per token, not on every request. A replaced token has a new id.
static TOKEN_KINDS: LazyLock<Mutex<HashMap<Uuid, Option<&'static str>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The kind of `config`'s stored token (sealed row `token_id`), see [`token_kind`]; `None` when it
/// cannot be opened just now (asked again next time).
pub(crate) async fn stored_token_kind(
    state: &AppState,
    config: &SourceConfig,
    token_id: Uuid,
) -> Option<&'static str> {
    if let Some(kind) = TOKEN_KINDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&token_id)
    {
        return *kind;
    }
    let token = token_of(state, config).await.ok().flatten()?;
    let kind = token_kind(&token);
    TOKEN_KINDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(token_id, kind);
    kind
}

/// The sentence for a branch rule that refuses direct commits: "The branch requires pull
/// requests, so ShareCraft can only read it."
pub(crate) fn rule_sentence(obstacle: &str) -> String {
    format!("The branch {obstacle}, so ShareCraft can only read it.")
}

/// The repository of a GitHub connection.
pub(crate) fn repo_of(config: &SourceConfig) -> Result<RepoRef, ApiError> {
    RepoRef::parse(&format!("{}/{}", config.owner, config.repo))
        .map_err(|_| ApiError::GithubWriteCheckFailed(REPOSITORY_GONE.to_owned()))
}

/// Which check failed, as `github.write_check` names it.
fn failed(
    state: &AppState,
    actor: Option<&User>,
    library: NodeId,
    check: &'static str,
    error: ApiError,
) -> ApiError {
    emit(
        state,
        actor,
        library,
        json!({ "passed": false, "check": check }),
    );
    error
}

fn emit(state: &AppState, actor: Option<&User>, library: NodeId, detail: Value) {
    state.events().emit(NewEvent {
        kind: "github.write_check",
        actor: actor.map(|actor| actor.id),
        subject: None,
        document: None,
        node: Some(library),
        detail,
    });
}

/// The checks of D171 for `library`, changing nothing on the branch; a failure is logged as
/// `github.write_check` with the check that failed.
///
/// # Errors
/// `GithubWriteCheckFailed` for (1) to (3); `GithubBranchProtected` for (4), naming the rule;
/// `SecretStoreUnavailable` when the token cannot be opened just now; a database failure.
pub(crate) async fn checks(
    state: &AppState,
    actor: Option<&User>,
    library: NodeId,
) -> Result<WriteCheck, ApiError> {
    let (config, _) = state
        .db()
        .source_of(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if config.kind != SourceKind::Github {
        return Err(ApiError::InvalidRequest);
    }
    let fail = |check, sentence: &str| {
        failed(
            state,
            actor,
            library,
            check,
            ApiError::GithubWriteCheckFailed(sentence.to_owned()),
        )
    };
    // (1) a token is stored.
    let token = match token_of(state, &config).await {
        Ok(Some(token)) => token,
        Ok(None) | Err(SyncError::NotConnected(_)) => return Err(fail("token", NO_TOKEN)),
        Err(_) => return Err(ApiError::SecretStoreUnavailable),
    };
    let repo = repo_of(&config)?;
    let github = state.github();
    let unreachable = |check, e: &GithubError| match e {
        GithubError::Unauthorized => fail(check, TOKEN_REFUSED),
        GithubError::RateLimited { .. } | GithubError::SecondaryLimit { .. } => {
            fail(check, SLOW_DOWN)
        }
        GithubError::Archived => fail(check, ARCHIVED),
        _ => fail(check, UNREACHABLE),
    };
    // (2) not archived; the branch exists.
    match github.repo(&repo, Some(&token)).await {
        Ok(info) if info.archived => return Err(fail("repository", ARCHIVED)),
        Ok(_) => {}
        Err(GithubError::NotFound) => return Err(fail("repository", REPOSITORY_GONE)),
        Err(e) => return Err(unreachable("repository", &e)),
    }
    match github.head(&repo, &config.branch, Some(&token), None).await {
        Ok(_) => {}
        Err(GithubError::NotFound) => return Err(fail("branch", BRANCH_GONE)),
        Err(e) => return Err(unreachable("branch", &e)),
    }
    // (3) the token may write: one small blob, on no branch.
    let cfg = state.config();
    let key = config.token.map_or(library.0, |id| id.0);
    if crate::github_commit::pace(key, cfg.github_pace_gap, cfg.github_pace_hourly)
        .await
        .is_err()
    {
        return Err(fail("write", SLOW_DOWN));
    }
    match github.create_blob(&repo, &token, CHECK_BLOB).await {
        Ok(_) => {}
        Err(GithubError::Forbidden | GithubError::NotFound) => {
            return Err(fail("write", MAY_NOT_WRITE));
        }
        Err(e) => return Err(unreachable("write", &e)),
    }
    // (4) the branch's rules allow a direct commit.
    match github.branch_rules(&repo, &token, &config.branch).await {
        Ok(rules) => {
            if let Some(obstacle) = rules.obstacle() {
                return Err(failed(
                    state,
                    actor,
                    library,
                    "rules",
                    ApiError::GithubBranchProtected(rule_sentence(obstacle)),
                ));
            }
        }
        Err(GithubError::NotFound) => return Err(fail("branch", BRANCH_GONE)),
        Err(e) => return Err(unreachable("rules", &e)),
    }
    // (5) LFS paths are marked by the sync; counted, never refused.
    let lfs_paths = state
        .db()
        .lfs_count(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(WriteCheck {
        lfs_paths,
        classic_token: token_kind(&token) == Some("classic"),
    })
}

/// Switches `library` to read and write after [`checks`] pass: every item takes its repository
/// path as its name on the branch, then the mode changes (`source.mode_changed`,
/// `github.write_check` passed). Nothing is committed.
///
/// # Errors
/// As [`checks`]; a database failure.
pub(crate) async fn to_read_write(
    state: &AppState,
    actor: &User,
    library: NodeId,
) -> Result<WriteCheck, ApiError> {
    let check = checks(state, Some(actor), library).await?;
    let db = state.db();
    hold_contents(state, library).await?;
    db.name_items_by_path(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    db.set_github_rule(library, None)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    crate::source_switch::made_read_write(
        state,
        Some(actor),
        library,
        "github.write_check",
        json!({
            "passed": true,
            "lfs_paths": check.lfs_paths,
            "token": if check.classic_token { "classic" } else { "fine_grained" },
        }),
    )
    .await?;
    // A sync that ran in between named items by its read-only rule: name them again.
    db.name_items_by_path(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(check)
}

/// Holds the current content of every file of `library` as ShareCraft's (see
/// [`records::Db::hold_github_content`]), from the mirrored revisions: from the switch on, a file's
/// revision and bytes are the item's, as in a SharePoint library, so an open file session keeps
/// its revision across the switch and every commit.
///
/// # Errors
/// Busy when a revision cannot be read or stored; a database failure.
pub(crate) async fn hold_contents(state: &AppState, library: NodeId) -> Result<(), ApiError> {
    let db = state.db();
    let nodes = db
        .github_files_not_held(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    for node in nodes {
        let store = Arc::clone(state.checkpointer());
        let doc = DocId(node.0);
        let stored = tokio::task::spawn_blocking(move || store.load(doc))
            .await
            .map_err(|_| ApiError::Busy)?
            .map_err(|e| {
                eprintln!("sharecraft-server: a GitHub file's revision could not be read: {e}");
                ApiError::Busy
            })?;
        let Some(stored) = stored else {
            continue;
        };
        let (blob, held) = match stored.content {
            Content::Blob(blob) => (blob, None),
            Content::Inline(bytes) => {
                let held = state.blobs().write_bytes(bytes).await.map_err(|e| {
                    eprintln!("sharecraft-server: a GitHub file could not be held: {e}");
                    ApiError::Busy
                })?;
                (held.blob(), Some(held))
            }
        };
        db.hold_github_content(
            node,
            &stored.revision.to_string(),
            &blob,
            time::OffsetDateTime::now_utc(),
        )
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
        drop(held);
    }
    Ok(())
}

/// The sentence of `409 source_writes_pending` for a GitHub library.
pub(crate) const WAITING: &str = "Changes are still waiting to go to GitHub. Send them first, or \
     switch back and keep them only in History.";

/// Switches `library` back to read-only (D185, D186): refused while a live room is open or
/// live edits are unsaved (as SharePoint); with changes waiting and `discard_waiting` false,
/// `409 source_writes_pending` with their count; with it true, each waiting change is
/// discarded (its bytes kept in History as a covered version, `source.write_discarded`). The
/// files then return to the branch's version: the held contents are let go and the branch is
/// mirrored afresh.
///
/// # Errors
/// As above; a database failure.
pub(crate) async fn to_read_only(
    state: &AppState,
    actor: &User,
    library: NodeId,
    discard_waiting: bool,
) -> Result<(), ApiError> {
    let db = state.db();
    // An open live room comes first (D186): its saves keep coming, so its waiting change is not
    // asked about or discarded while it is open. Judged again under the library's gate.
    if crate::source_switch::live_room_in(state, library).await? {
        return Err(ApiError::SharePointRoomOpen);
    }
    let queue = db
        .write_queue(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if !queue.is_empty() && !discard_waiting {
        return Err(ApiError::GithubWritesWaiting(
            u64::try_from(queue.len()).unwrap_or(u64::MAX),
        ));
    }
    // A file session opened while the library was read and write saves to its queue: one nobody
    // is in any more is ended now, so the next one opens on Git; one somebody is in refuses.
    let open = state.rooms().open_documents();
    if !open.is_empty() {
        let items = db
            .source_items(library)
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
        for item in items {
            let doc = collab_core::ids::DocId(item.node.0);
            if open.contains(&doc) && !state.rooms().end_empty_file(doc).await {
                return Err(ApiError::Busy);
            }
        }
    }
    // Every refusal is judged before anything is dropped: the changes that wait are discarded
    // only once the switch goes ahead, under the library's gate, while the sender is fenced off
    // (a turn under way finishes first, so nothing discarded lands on the branch after it).
    crate::source_switch::to_read_only_then(state, actor, library, || {
        discard_waiting_changes(state, actor, library, discard_waiting)
    })
    .await?;
    db.release_github_content(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    db.github_remirror(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    state.sources().wake(library);
    Ok(())
}

/// How long a switch back to read-only waits for a turn of the sender under way.
const SENDER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The switch's own step (see [`to_read_only`]): fences the sender off (`Busy` when a turn
/// under way does not end within [`SENDER_WAIT`]), then reads the queue afresh and, told to,
/// keeps each waiting change in History and drops it. The fence is answered, to be held until
/// the mode has changed.
async fn discard_waiting_changes(
    state: &AppState,
    actor: &User,
    library: NodeId,
    discard_waiting: bool,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ApiError> {
    let fence = crate::github_queue::sending_fence(library);
    let fenced = tokio::time::timeout(SENDER_WAIT, fence.lock_owned())
        .await
        .map_err(|_| ApiError::Busy)?;
    let db = state.db();
    let queue = db
        .write_queue(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if queue.is_empty() {
        return Ok(fenced);
    }
    if !discard_waiting {
        return Err(ApiError::GithubWritesWaiting(
            u64::try_from(queue.len()).unwrap_or(u64::MAX),
        ));
    }
    let _deciding = crate::write_queue::deciding().await;
    if queue
        .iter()
        .any(|entry| crate::write_queue::delete_in_flight(library, entry.seq))
    {
        return Err(ApiError::Busy);
    }
    let now = time::OffsetDateTime::now_utc();
    for entry in &queue {
        if let records::Queued::Content(write) = &entry.what {
            let version = records::NewVersion {
                library,
                node: entry.node,
                graph_version: None,
                label: None,
                size: write.blob.size,
                modified_ns: None,
                modified_by: None,
                by_user: Some(entry.by),
                blob: Some(write.blob),
                reason: records::VersionReason::Covered,
                covered: true,
                now,
            };
            db.record_version(&version)
                .await
                .map_err(|e| ApiError::unavailable(&e))?;
        }
        state.events().emit(NewEvent {
            kind: "source.write_discarded",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: Some(entry.node),
            detail: json!({ "library": library.0.to_string() }),
        });
    }
    let seqs: Vec<i64> = queue.iter().map(|entry| entry.seq).collect();
    db.drop_entries(&seqs)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(fenced)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_kinds_come_from_the_prefix() {
        assert_eq!(token_kind(&Secret::new("ghp_abc")), Some("classic"));
        assert_eq!(
            token_kind(&Secret::new("github_pat_abc")),
            Some("fine_grained")
        );
        assert_eq!(token_kind(&Secret::new("ghs_abc")), None);
    }

    #[test]
    fn rule_sentences_name_the_rule() {
        assert_eq!(
            rule_sentence("requires pull requests"),
            "The branch requires pull requests, so ShareCraft can only read it."
        );
    }
}
