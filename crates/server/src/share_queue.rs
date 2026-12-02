//! The file-share queue's sender (D153 to D169): turns each queue entry of a read-and-write
//! file-share library into steps on the share. Owned by the file-share track (Plan 1); Plan 0
//! (the shared write queue) leaves this stub, with [`BUILT`] false, so nothing changes for a
//! file-share library until the track is built.

use collab_core::ids::NodeId;
use time::OffsetDateTime;

use crate::AppState;

/// Whether file-share write-back is built: until it is, a file-share library stays read-only
/// whatever its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = false;

/// Sends the entries of the file-share library `library` that may go at `now`; how many were
/// acted on. The track builds it on `write_queue::drive_entries`.
pub(crate) async fn send_library(state: &AppState, library: NodeId, now: OffsetDateTime) -> usize {
    let _ = (state, library, now);
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn stubs_are_not_built() {
        assert!(!super::BUILT);
    }
}