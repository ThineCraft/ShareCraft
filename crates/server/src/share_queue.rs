//! The file-share queue's sender (D153 to D169): turns each queue entry of a read-and-write
//! file-share library into steps on the share. Owned by the file-share track (Plan 1); Plan 0
//! (the shared write queue) leaves this stub, with [`BUILT`] false, so nothing changes for a
//! file-share library until the track is built.

use collab_core::ids::NodeId;
use time::OffsetDateTime;

use crate::AppState;
use crate::api::ApiError;
use crate::api::history::HistoryRow;
use crate::source_write::Restored;
use records::User;

/// Whether file-share write-back is built: until it is, a file-share library stays read-only
/// whatever its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = false;

/// Sends the entries of the file-share library `library` that may go at `now`; how many were
/// acted on. The track builds it on `write_queue::drive_entries`.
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
/// Restores the bin entry `entry` of a read-and-write file-share library (D162). Plan 0: refused.
///
/// # Errors
/// `409 sharepoint_action_unavailable` until the track builds it.
pub(crate) async fn restore(
    state: &AppState,
    actor: &User,
    entry: NodeId,
) -> Result<Restored, ApiError> {
    let _ = (state, actor, entry);
    Err(ApiError::SharePointActionUnavailable)
}

/// Told when the bin entry `entry` of the file-share library `library` is purged. Plan 0: nothing.
#[expect(dead_code, reason = "the file-share track calls it from the purge")]
pub(crate) async fn purged(state: &AppState, library: NodeId, entry: NodeId) {
    let _ = (state, library, entry);
}
#[cfg(test)]
mod tests {
    #[test]
    fn stubs_are_not_built() {
        assert!(!crate::write_queue::QueueKind::FileShare.built());
    }
}
