//! The holder of read-and-write SharePoint libraries: it fetches every file of such a library
//! once, so the library keeps working through an outage, and fetches again each file SharePoint
//! changes. The bytes it fetches are pinned in the cache and, because the library is read and
//! write, kept (see the `sharepoint_kept` view): eviction never takes them.
//!
//! One pass ([`hold_due`]) looks at each read-and-write library that is not away and reads, eight
//! at a time, the files whose bytes are not held (`Db::unheld_files`) through
//! [`crate::external::materialise`], whose reads wait their turn with the other reads (four at a
//! time, `SHARE_READS`). A file that fails is left for the next pass; a share that is offline
//! stops the pass. The holder is woken by the switch to read and write and after every SharePoint
//! sync that changed files, and passes on its own every minute.

use std::collections::HashSet;
use std::time::Duration;

use collab_core::ids::NodeId;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

use crate::AppState;
use crate::external::{ExternalError, materialise};

/// How long the holder waits for a wake before it looks again.
const HOLD_EVERY: Duration = Duration::from_secs(60);

/// How many files of a library are taken in hand together.
const BATCH: usize = 8;

/// The holder's wake. [`HolderWake::wake`] asks it to look for files to fetch at once; a wake
/// made while it works is not lost.
#[derive(Default)]
pub struct HolderWake {
    wake: Notify,
}

impl HolderWake {
    /// Asks the holder to look at once. `library` is the one that changed; the pass looks at
    /// every read-and-write library, so it is not needed to know where to look.
    pub fn wake(&self, library: NodeId) {
        let _ = library;
        self.wake.notify_one();
    }
}

/// The running holder; dropping it stops it.
pub(crate) struct Holder {
    task: JoinHandle<()>,
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the holder: a pass at once, then whenever it is woken and every minute.
pub(crate) fn start_holder(state: AppState) -> Holder {
    let task = tokio::spawn(async move {
        loop {
            hold_due(&state).await;
            tokio::select! {
                () = state.holder().wake.notified() => {}
                () = tokio::time::sleep(HOLD_EVERY) => {}
            }
        }
    });
    Holder { task }
}

/// One pass over every read-and-write SharePoint library that is not away: fetches the files
/// whose bytes are not held. Answers how many files were fetched.
pub async fn hold_due(state: &AppState) -> usize {
    let libraries = match state.db().read_write_sharepoint_libraries().await {
        Ok(libraries) => libraries,
        Err(e) => {
            eprintln!("sharecraft-server: cannot list the libraries to hold: {e}");
            return 0;
        }
    };
    let mut fetched = 0;
    for library in libraries {
        fetched += hold_library(state, library).await;
    }
    fetched
}

/// What became of one file in a pass.
enum Outcome {
    Held,
    /// Not held; left for the next pass.
    Left,
    /// SharePoint cannot be reached: the pass stops.
    Offline,
}

/// Fetches the unheld files of `library`, a batch at a time, until none is left that this pass
/// has not tried. Answers how many were fetched.
async fn hold_library(state: &AppState, library: NodeId) -> usize {
    let mut fetched = 0;
    let mut tried: HashSet<NodeId> = HashSet::new();
    loop {
        match state.db().away(library).await {
            Ok(None) => {}
            // Away: nothing is fetched until it is back (it wakes the holder then).
            Ok(Some(_)) => return fetched,
            Err(e) => {
                eprintln!(
                    "sharecraft-server: cannot read whether library {} is away: {e}",
                    library.0
                );
                return fetched;
            }
        }
        let limit = i64::try_from(BATCH + tried.len()).unwrap_or(i64::MAX);
        let batch: Vec<NodeId> = match state.db().unheld_files(library, limit).await {
            Ok(files) => files
                .into_iter()
                .filter(|node| !tried.contains(node))
                .take(BATCH)
                .collect(),
            Err(e) => {
                eprintln!("sharecraft-server: cannot list the files to hold: {e}");
                return fetched;
            }
        };
        if batch.is_empty() {
            return fetched;
        }
        let mut set = JoinSet::new();
        for node in batch {
            tried.insert(node);
            let state = state.clone();
            set.spawn(async move { hold_one(&state, node).await });
        }
        let mut offline = false;
        while let Some(done) = set.join_next().await {
            match done {
                Ok(Outcome::Held) => fetched += 1,
                Ok(Outcome::Left) | Err(_) => {}
                Ok(Outcome::Offline) => offline = true,
            }
        }
        if offline {
            return fetched;
        }
    }
}

/// Reads one file into the cache, as an open would.
async fn hold_one(state: &AppState, node: NodeId) -> Outcome {
    match materialise(state, node).await {
        Ok(Some(_ready)) => Outcome::Held,
        Ok(None) => Outcome::Left,
        Err(ExternalError::Offline) => Outcome::Offline,
        // Gone, refused, too large, locked, flagged, held by the scan, changing or failed: the
        // file is left, noted by the read where it should be, and looked at in the next pass.
        Err(_) => Outcome::Left,
    }
}
