//! What switching any queued library between read-only and read and write shares, whatever its
//! store (plans/2026-12-02-writeback-shared.html, Task 4): the room on the data folder's disk
//! ([`disk_check`]), recording the switch ([`made_read_write`]), the switch back
//! ([`to_read_only`]) and the queue's part of a library's status answer ([`queue_status`]).
//!
//! Each store's own checks (SharePoint's settings and write check, a share's write check, a
//! GitHub branch's protection) stay with the store: `sharepoint_switch`, `share_switch`,
//! `github_switch`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::NodeId;
use records::{Db, DbError, NewEvent, SourceMode, User};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, recheck_below};
use crate::write_queue::QueueKind;

const NO_DISK: &str = "ShareCraft could not tell how much room the disk has.";

/// Refuses a library of `size` bytes of files unless the data folder's disk has that and a
/// tenth more free.
///
/// # Errors
/// `507 not_enough_disk {needed, free}`; `SharePointWriteCheckFailed` when the disk cannot be
/// asked.
pub(crate) async fn disk_check(state: &AppState, size: u64) -> Result<(), ApiError> {
    let needed = size.saturating_add(size / 10);
    let free = state.free_bytes_of_data().await.map_err(|e| {
        eprintln!("sharecraft-server: the disk could not be asked for its free space: {e}");
        ApiError::SharePointWriteCheckFailed(NO_DISK.to_owned())
    })?;
    if needed > free {
        return Err(ApiError::NotEnoughDisk { needed, free });
    }
    Ok(())
}

/// [`disk_check`] for the integration tests: `Err(Some((needed, free)))` for too little room,
/// `Err(None)` when the disk could not be asked.
///
/// # Errors
/// As [`disk_check`].
pub async fn disk_check_for_tests(state: &AppState, size: u64) -> Result<(), Option<(u64, u64)>> {
    match disk_check(state, size).await {
        Ok(()) => Ok(()),
        Err(ApiError::NotEnoughDisk { needed, free }) => Err(Some((needed, free))),
        Err(_) => Err(None),
    }
}

/// The sentence of `507 not_enough_disk`: how much disk is needed and how much there is.
#[must_use]
pub(crate) fn not_enough_disk_sentence(needed: u64, free: u64) -> String {
    format!(
        "This server needs {} of free disk to hold this library and has {}. Free some room, then try again.",
        bytes_text(needed),
        bytes_text(free)
    )
}

/// `bytes` in the largest binary unit that keeps the number above one.
pub(crate) fn bytes_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS.get(unit).copied().unwrap_or("PiB"))
}

/// Records that `library` is read and write, after its store's checks passed: the mode,
/// `source.mode_changed` (by `actor`; `None` when the server settled it), the open files below
/// rechecked, the store's check event `check_event` with `detail`, and the holder woken when the
/// library's kind holds its files.
///
/// # Errors
/// A database failure.
pub(crate) async fn made_read_write(
    state: &AppState,
    actor: Option<&User>,
    library: NodeId,
    check_event: &'static str,
    detail: Value,
) -> Result<(), ApiError> {
    let changed = state
        .db()
        .set_source_mode(library, SourceMode::ReadWrite)
        .await
        .map_err(ApiError::from)?;
    announce_read_write(state, actor, library, changed, check_event, detail).await;
    Ok(())
}

/// What follows a library's mode becoming read and write, once it is recorded (by
/// [`made_read_write`], or by the caller's own transaction): when `changed`,
/// `source.mode_changed` and the open files below rechecked; the check event; the holder woken
/// when the library's kind holds its files. Nothing here can fail the switch.
pub(crate) async fn announce_read_write(
    state: &AppState,
    actor: Option<&User>,
    library: NodeId,
    changed: bool,
    check_event: &'static str,
    detail: Value,
) {
    if changed {
        event(
            state,
            "source.mode_changed",
            actor,
            library,
            json!({ "mode": SourceMode::ReadWrite.as_str() }),
        );
        recheck_below(state, library).await;
    }
    event(state, check_event, actor, library, detail);
    let holds = match state.db().source_of(library).await {
        Ok(Some((config, _))) => QueueKind::of(config.kind).is_some_and(QueueKind::holds_files),
        Ok(None) => false,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's source: {e}");
            true
        }
    };
    if holds {
        state.holder().wake(library);
    }
}

/// Switches `library` back to read-only. The records refuse while changes wait
/// (`SourceWritesPending`); so does this while a live room on a file of the library is open,
/// since its checkpoints would be refused from then on and its changes would stay in the live
/// log only (`SharePointRoomOpen`), and while a file of it has live edits after its last saved
/// checkpoint, which reach the queue only when the file opens again, as a live room
/// (`SharePointUnsavedEdits`). The codes keep their names for every kind.
///
/// The library's gate is held exclusively from the look at its rooms until the mode has
/// changed; a live room being opened holds it shared until it is registered (see
/// [`AppState::library_gate`]), so none opens unseen in between. A room being opened now is
/// answered as an open one.
///
/// # Errors
/// `SourceWritesPending` while entries wait; `SharePointRoomOpen` while a live room is open or
/// being opened; `SharePointUnsavedEdits` while live edits are unsaved.
pub(crate) async fn to_read_only(
    state: &AppState,
    actor: &User,
    library: NodeId,
) -> Result<(), ApiError> {
    to_read_only_then(state, actor, library, || async { Ok(()) }).await
}

/// [`to_read_only`], with `before` run once every refusal is judged and before the mode
/// changes, under the library's gate: what it answers is held until the mode has changed (a
/// kind's own step that must not be undone by a refusal, as dropping the changes that wait).
///
/// # Errors
/// As [`to_read_only`]; what `before` answers.
pub(crate) async fn to_read_only_then<F, Fut, T>(
    state: &AppState,
    actor: &User,
    library: NodeId,
    before: F,
) -> Result<(), ApiError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    let Ok(_switching) = state.library_gate(library).try_write_owned() else {
        return Err(ApiError::SharePointRoomOpen);
    };
    if live_room_in(state, library).await? {
        return Err(ApiError::SharePointRoomOpen);
    }
    if state
        .db()
        .live_behind_below(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    {
        return Err(ApiError::SharePointUnsavedEdits);
    }
    let _held = before().await?;
    read_only_gate(library).await;
    let changed = state
        .db()
        .set_source_mode(library, SourceMode::ReadOnly)
        .await
        .map_err(ApiError::from)?;
    if changed {
        event(
            state,
            "source.mode_changed",
            Some(actor),
            library,
            json!({ "mode": SourceMode::ReadOnly.as_str() }),
        );
        recheck_below(state, library).await;
    }
    Ok(())
}

/// Whether a live room on a file of `library` is open (also one nobody is in any more that waits
/// out its grace).
///
/// # Errors
/// `503 unavailable` when the records cannot say.
pub(crate) async fn live_room_in(state: &AppState, library: NodeId) -> Result<bool, ApiError> {
    for doc in state.rooms().open_documents() {
        if state.rooms().live_link(doc).is_none() {
            continue;
        }
        let of = state
            .db()
            .source_library_of(NodeId(doc.0))
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
        if of == Some(library) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A pause of a switch to read-only: the notice given when it is reached and the one that lets
/// it go.
type Gate = (Arc<Notify>, Arc<Notify>);

/// Per library, a switch to read-only paused once it has judged the library's rooms, before the
/// mode changes (tests only).
static READ_ONLY_GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pauses the next switch of `library` to read-only once it has looked for open rooms and
/// unsaved edits, before the mode changes (tests only). Answers the notice given when it is
/// reached and the one that lets it go.
pub fn hold_next_read_only_for_tests(library: NodeId) -> (Arc<Notify>, Arc<Notify>) {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    READ_ONLY_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(library.0, gate.clone());
    gate
}

/// Waits at `library`'s read-only gate, if a test set one.
async fn read_only_gate(library: NodeId) {
    let gate = READ_ONLY_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&library.0);
    if let Some((reached, release)) = gate {
        reached.notify_one();
        release.notified().await;
    }
}

fn rfc3339(at: Option<time::OffsetDateTime>) -> Option<String> {
    at.and_then(|at| at.format(&Rfc3339).ok())
}

/// The queue's part of a queued library's status answer: `holding` (what a read-and-write
/// library holds of its files and versions; `null` read-only), `write_state` (`away` or `ok`),
/// `away_since`, `away_reason`, `away_until` (only when the store gave a retry time),
/// `write_error` (a strict SharePoint setting's own sentence) and `writes {saving, failed}`.
/// SharePoint's answer is what it was before the queue was shared.
///
/// # Errors
/// A database failure.
pub(crate) async fn queue_status(db: &Db, library: NodeId) -> Result<Map<String, Value>, DbError> {
    let config = db.source_of(library).await?.map(|(config, _)| config);
    let read_write = config
        .as_ref()
        .is_some_and(|config| config.mode == SourceMode::ReadWrite);
    let kind = config
        .as_ref()
        .and_then(|config| QueueKind::of(config.kind));
    let holding = if read_write {
        let held = db.holding(library).await?;
        json!({
            "files": held.files,
            "files_held": held.files_held,
            "bytes": held.bytes,
            "bytes_held": held.bytes_held,
            "version_bytes": held.version_bytes,
            "ready": held.files_held == held.files,
        })
    } else {
        Value::Null
    };
    let away = db.away(library).await?;
    let (saving, failed) = db.queue_counts(library).await?;
    let mut out = Map::new();
    out.insert("holding".into(), holding);
    out.insert(
        "write_state".into(),
        json!(if away.is_some() { "away" } else { "ok" }),
    );
    out.insert(
        "away_since".into(),
        json!(rfc3339(away.as_ref().map(|a| a.since))),
    );
    out.insert(
        "away_reason".into(),
        json!(away.as_ref().map(|a| a.reason.as_str())),
    );
    if let Some(until) = away.as_ref().and_then(|a| a.until) {
        out.insert("away_until".into(), json!(rfc3339(Some(until))));
    }
    let write_error = match kind {
        Some(QueueKind::SharePoint) | None => away
            .as_ref()
            .and_then(|a| crate::sharepoint_queue::away_sentence(a.reason)),
        Some(_) => None,
    };
    out.insert("write_error".into(), json!(write_error));
    out.insert(
        "writes".into(),
        json!({ "saving": saving, "failed": failed }),
    );
    Ok(out)
}

fn event(
    state: &AppState,
    kind: &'static str,
    actor: Option<&User>,
    library: NodeId,
    detail: Value,
) {
    state.events().emit(NewEvent {
        kind,
        actor: actor.map(|actor| actor.id),
        subject: None,
        document: None,
        node: Some(library),
        detail,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_said_in_plain_units() {
        assert_eq!(bytes_text(0), "0 bytes");
        assert_eq!(bytes_text(1000), "1000 bytes");
        assert_eq!(bytes_text(1024), "1.0 KiB");
        assert_eq!(bytes_text(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(
            not_enough_disk_sentence(1100, 1000),
            "This server needs 1.1 KiB of free disk to hold this library and has 1000 bytes. Free some room, then try again."
        );
    }
}
