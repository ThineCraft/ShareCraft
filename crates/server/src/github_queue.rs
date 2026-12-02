//! The GitHub queue's sender (D170 to D190): the commit window, and the sender that turns runs
//! of queue entries into commits on the mirrored branch. Owned by the GitHub track (Plan 2);
//! Plan 0 (the shared write queue) leaves this stub, with [`BUILT`] false, so nothing changes for
//! a GitHub library until the track is built.

use collab_core::ids::NodeId;
use time::OffsetDateTime;

use crate::AppState;
use crate::api::ApiError;
use crate::api::history::HistoryRow;

/// Whether GitHub write-back is built: until it is, a GitHub library stays read-only whatever
/// its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = false;

/// The sentence of `409 github_lfs_path` (D177).
pub(crate) const LFS_SENTENCE: &str =
    "This file is stored with Git LFS, so ShareCraft can only read it.";

/// Sends what waits in the GitHub library `library` at `now`, as commits; how many entries were
/// acted on. The track builds it on `write_queue`'s runnable, claims and away helpers.
pub(crate) async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    let _ = (state, library, now);
    0
}

/// The largest file a change to a library of this kind may be. Plan 0: the organisation's
/// largest file.
///
/// # Errors
/// A database failure.
pub(crate) async fn write_limit(state: &AppState) -> Result<u64, records::DbError> {
    Ok(state.config().max_file_bytes)
}

/// This kind's own rules on a change that puts an item at `path` (library-relative) under `name`,
/// after ShareCraft's own (see `write_queue::check_change`). Plan 0: none.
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

/// The rows this kind adds to a file's History, besides `source_versions`. Plan 0: none.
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
mod tests {
    #[test]
    fn stubs_are_not_built() {
        assert!(!crate::write_queue::QueueKind::GitHub.built());
    }
}
