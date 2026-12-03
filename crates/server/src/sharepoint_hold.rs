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

use collab_core::ids::{DocId, NodeId};
use records::{GraphItem, NewEvent, NewVersion, VersionReason};
use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

use crate::AppState;
use crate::external::{ExternalError, download_seen, materialise};
use crate::graph::{DownloadUrl, Graph};

/// How long the holder waits for a wake before it looks again.
const HOLD_EVERY: Duration = Duration::from_secs(60);

/// How many files of a library are taken in hand together.
const BATCH: usize = 8;

/// The holder's wake. [`HolderWake::wake`] asks it to look for files to fetch at once; a wake
/// made while it works is not lost.
#[derive(Default)]
pub struct HolderWake {
    wake: Notify,
    /// The libraries whose last pass stopped because the server's disk had no room for the
    /// next file.
    out_of_room: std::sync::Mutex<HashSet<NodeId>>,
}

impl HolderWake {
    /// Asks the holder to look at once. `library` is the one that changed; the pass looks at
    /// every read-and-write library, so it is not needed to know where to look.
    pub fn wake(&self, library: NodeId) {
        let _ = library;
        self.wake.notify_one();
    }

    /// Whether the holder's last pass over `library` stopped for want of disk.
    pub fn out_of_room(&self, library: NodeId) -> bool {
        self.out_of_room
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&library)
    }

    fn note_room(&self, library: NodeId, short: bool) {
        let mut out = self
            .out_of_room
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if short {
            out.insert(library);
        } else {
            out.remove(&library);
        }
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

/// One pass over every read-and-write library whose store holds its files (SharePoint, file
/// share) that is not away: fetches the files whose bytes are not held. Answers how many files
/// were fetched.
pub async fn hold_due(state: &AppState) -> usize {
    let libraries = match state.db().read_write_held_libraries().await {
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
    // Whether a file of this pass did not fit on the server's disk.
    let mut short = false;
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
            state.holder().note_room(library, short);
            return fetched;
        }
        // Each file must fit on the server's disk: one that would not is passed over for this
        // pass and the smaller ones are still held (O5); the library's status says the disk is
        // short (D164). Unknown free space does not stop it.
        let mut room = state.free_bytes_of_data().await.unwrap_or(u64::MAX);
        let mut set = JoinSet::new();
        for node in batch {
            tried.insert(node);
            let size = match state.db().external_item(node).await {
                Ok(item) => item.map_or(0, |item| item.size),
                Err(_) => 0,
            };
            if size > room {
                short = true;
                continue;
            }
            room -= size;
            let state = state.clone();
            set.spawn(async move { hold_one(&state, node).await });
        }
        if short {
            state.holder().note_room(library, true);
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

/// Before ShareCraft writes over a file SharePoint changed meanwhile (design section 7): fetches
/// the version it covers, `seen` (the item as Graph answered just now, with `url` its download
/// address), into the content store and keeps it as a `covered` version of `node`, marked
/// covered, pinned and held like any other kept version. Records `sharepoint.covered` on the
/// file. The write must wait when this fails: nothing SharePoint holds is written over unkept.
///
/// # Errors
/// As a read of the file: `Offline`, `Busy`, `Failed` (the bytes did not check out, or could
/// not be recorded), and so on.
pub(crate) async fn keep_covered(
    state: &AppState,
    graph: &Graph,
    library: NodeId,
    node: NodeId,
    seen: &GraphItem,
    url: &DownloadUrl,
) -> Result<(), ExternalError> {
    if seen.flagged {
        return Err(ExternalError::Flagged);
    }
    let held = download_seen(state, graph, node, seen, url).await?;
    let version = NewVersion {
        library,
        node,
        graph_version: None,
        label: None,
        size: seen.size,
        modified_ns: seen.mtime_ns,
        modified_by: seen.modified_by.as_deref(),
        by_user: None,
        blob: Some(held.blob()),
        reason: VersionReason::Covered,
        covered: true,
        now: OffsetDateTime::now_utc(),
    };
    let recorded = state.db().record_version(&version).await;
    drop(held);
    if let Err(e) = recorded {
        eprintln!("sharecraft-server: a covered SharePoint version could not be kept: {e}");
        return Err(ExternalError::Failed);
    }
    eprintln!("sharecraft-server: a SharePoint version was kept before ShareCraft wrote over it");
    state.events().emit(NewEvent {
        kind: "sharepoint.covered",
        actor: None,
        subject: None,
        document: Some(DocId(node.0)),
        node: Some(node),
        detail: serde_json::json!({
            "library": library.0.to_string(),
            "size": seen.size,
        }),
    });
    Ok(())
}

/// Reads one file into the cache, as an open would. A file a live room keeps a history of takes
/// the bytes into it when nothing is queued for it (see
/// [`crate::sharepoint_live::adopt_outside`]).
async fn hold_one(state: &AppState, node: NodeId) -> Outcome {
    match materialise(state, node).await {
        Ok(Some(ready)) => {
            // Held until the adoption is done, into the history of the library's own kind (a
            // SharePoint library or a file share).
            let kind = match state.db().external_item(node).await {
                Ok(Some(item)) => crate::write_queue::QueueKind::of(item.kind),
                _ => None,
            };
            if let Some(kind) = kind {
                crate::sharepoint_live::adopt_outside(state, DocId(node.0), kind).await;
            }
            drop(ready);
            Outcome::Held
        }
        Ok(None) => Outcome::Left,
        Err(ExternalError::Offline) => Outcome::Offline,
        // Gone, refused, too large, locked, flagged, held by the scan, changing or failed: the
        // file is left, noted by the read where it should be, and looked at in the next pass.
        Err(_) => Outcome::Left,
    }
}
