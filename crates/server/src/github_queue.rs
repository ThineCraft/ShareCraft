//! The GitHub queue's sender (D170 to D190): the commit window, and the sender that turns runs
//! of queue entries into commits on the mirrored branch. Owned by the GitHub track (Plan 2);
//! Plan 0 (the shared write queue) leaves this stub, with [`BUILT`] false, so nothing changes for
//! a GitHub library until the track is built.

use collab_core::ids::NodeId;
use time::OffsetDateTime;

use crate::AppState;

/// Whether GitHub write-back is built: until it is, a GitHub library stays read-only whatever
/// its records say, and the queue sends nothing for it.
pub(crate) const BUILT: bool = false;

/// Sends what waits in the GitHub library `library` at `now`, as commits; how many entries were
/// acted on. The track builds it on `write_queue`'s runnable, claims and away helpers.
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