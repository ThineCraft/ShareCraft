//! The switch of a SharePoint library to read and write, and the checks before it: the
//! library's settings (check out, approval, minor versions, required columns), the room on the
//! data folder's disk (the library's size and a tenth more) and a write check in the connected
//! folder (a small file is made, written again and deleted).
//!
//! Each check is a plain refusal that changes nothing. Only an administrator switches a library
//! to read and write (the routes judge that before anything is asked); owners switch it back
//! (the records refuse while changes wait).
//!
//! No token, address or word of Graph's answer reaches an error or an event: every message
//! here is a sentence of ours.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collab_core::ids::NodeId;
use records::{NewEvent, SourceMode, User};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, recheck_below};
use crate::graph::{Graph, GraphError, StrictSetting, Target, UploadBody};

/// The start of the name of the file the write check makes.
const CHECK_PREFIX: &str = ".sharecraft-write-check-";
/// The end of that name.
const CHECK_SUFFIX: &str = ".tmp";
/// The bytes of the check file.
const CHECK_BYTES: u64 = 16;

const ROLE_SENTENCE: &str =
    "ShareCraft's app may only read this site. Run Grant access again and choose Read and write.";
const NOT_GRANTED: &str = "ShareCraft is not allowed to read this SharePoint site. \
     An administrator can check the library in the settings.";
const LIBRARY_GONE: &str = "SharePoint cannot find this library any more.";
const SIGN_IN: &str = "Microsoft 365 did not accept the app's sign-in. \
     An administrator can check the application (client) id and the client secret.";
const NO_CHECK_FILE: &str = "ShareCraft could not make the file for the write check.";
const NO_DISK: &str = "ShareCraft could not tell how much room the disk has.";

/// How the write check ended well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckDone {
    /// The check file was deleted for good.
    Clean,
    /// SharePoint would not delete for good: the check file is in the library's recycle bin.
    LeftInRecycleBin,
}

impl CheckDone {
    /// What the route's answer says: `clean` or `recycle_bin`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CheckDone::Clean => "clean",
            CheckDone::LeftInRecycleBin => "recycle_bin",
        }
    }
}

/// Why the write check stopped, with nothing left to change by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckRefused {
    /// SharePoint refused a write: the app's grant only reads.
    Role,
    /// The write was kept but left unpublished by this setting.
    Strict(StrictSetting),
    /// Any other refusal.
    Graph(GraphError),
}

/// The name of a check file.
fn check_name() -> (String, [u8; 16]) {
    let id = Uuid::new_v4();
    (format!("{CHECK_PREFIX}{id}{CHECK_SUFFIX}"), *id.as_bytes())
}

/// Whether `name` is a file the write check makes (hidden from listings as a system file, in
/// case a cut check left one behind).
#[must_use]
pub(crate) fn is_check_file(name: &str) -> bool {
    name.len() > CHECK_PREFIX.len() + CHECK_SUFFIX.len()
        && name.starts_with(CHECK_PREFIX)
        && name.ends_with(CHECK_SUFFIX)
}

/// The design's sentence for a setting that leaves a write unpublished.
#[must_use]
pub(crate) fn strict_sentence(setting: StrictSetting) -> &'static str {
    match setting {
        StrictSetting::CheckOut => {
            "This library requires files to be checked out before editing in SharePoint, so ShareCraft can only read it. A SharePoint owner can turn off Require check out in the library's versioning settings."
        }
        StrictSetting::Approval => {
            "This library requires content approval, so ShareCraft can only read it. A SharePoint owner can turn off Require content approval in the library's versioning settings."
        }
        StrictSetting::MinorVersions => {
            "This library keeps draft (minor) versions, so ShareCraft can only read it. A SharePoint owner can choose major versions only in the library's versioning settings."
        }
        StrictSetting::RequiredColumns => {
            "This library has required columns, so ShareCraft can only read it. A SharePoint owner can make the columns optional in the library settings."
        }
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
fn bytes_text(bytes: u64) -> String {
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

/// The first setting the library's list says is on; a setting Graph cannot say is not asked of
/// it here (the write check finds it out by what a write leaves).
fn known_strict(settings: &crate::graph::LibrarySettings) -> Option<StrictSetting> {
    if settings.check_out == Some(true) {
        Some(StrictSetting::CheckOut)
    } else if settings.approval == Some(true) {
        Some(StrictSetting::Approval)
    } else if settings.minor_versions == Some(true) {
        Some(StrictSetting::MinorVersions)
    } else if !settings.required_columns.is_empty() {
        Some(StrictSetting::RequiredColumns)
    } else {
        None
    }
}

fn refused(error: GraphError) -> CheckRefused {
    match error {
        GraphError::Forbidden => CheckRefused::Role,
        other => CheckRefused::Graph(other),
    }
}

/// Deletes the check file for good; when SharePoint refuses that, into the recycle bin.
async fn remove(graph: &Graph, drive: &str, id: &str) -> Result<CheckDone, GraphError> {
    match graph.delete_item(drive, id, true).await {
        Ok(()) => Ok(CheckDone::Clean),
        Err(GraphError::Forbidden) => graph
            .delete_item(drive, id, false)
            .await
            .map(|()| CheckDone::LeftInRecycleBin),
        Err(other) => Err(other),
    }
}

/// The write check: makes a file of 16 bytes in `folder`, writes it again where it is (with its
/// eTag, as a save does) and deletes it. A write that SharePoint keeps unpublished deletes the
/// file again and refuses with the setting.
///
/// # Errors
/// `Role` when SharePoint refuses a write; `Strict` when a setting leaves the file unpublished;
/// `Graph` for anything else. The file is deleted on the way out whenever it was made.
pub(crate) async fn write_check(
    graph: &Graph,
    drive: &str,
    folder: &str,
) -> Result<CheckDone, CheckRefused> {
    let (name, bytes) = check_name();
    let path = std::env::temp_dir().join(format!("sharecraft-check-{}.bin", Uuid::new_v4()));
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|_| CheckRefused::Graph(GraphError::Failed(NO_CHECK_FILE)))?;
    let body = UploadBody {
        path: path.clone(),
        size: CHECK_BYTES,
        quick_xor: crate::quickxor::hash_bytes(&bytes),
    };
    let result = check_in(graph, drive, folder, &name, &body).await;
    // A file in the temporary folder that cannot be removed is left for the system to clear.
    let _ = tokio::fs::remove_file(&path).await;
    result
}

async fn check_in(
    graph: &Graph,
    drive: &str,
    folder: &str,
    name: &str,
    body: &UploadBody,
) -> Result<CheckDone, CheckRefused> {
    let written = graph
        .put_content(
            drive,
            Target::New {
                parent: folder,
                name,
            },
            body,
            None,
        )
        .await
        .map_err(refused)?;
    let id = written.item.id.clone();
    if let Some(setting) = written.strict {
        // The file is made and unpublished: it goes again, and the library stays read-only.
        let _ = remove(graph, drive, &id).await;
        return Err(CheckRefused::Strict(setting));
    }
    if let Err(error) = graph
        .put_content(drive, Target::Item(&id), body, written.item.etag.as_deref())
        .await
    {
        let _ = remove(graph, drive, &id).await;
        return Err(refused(error));
    }
    remove(graph, drive, &id).await.map_err(refused)
}

/// What a failed read of the library (its settings, its top folder) means to the person
/// switching it.
fn read_failed(error: GraphError) -> ApiError {
    match error {
        GraphError::NotFound => ApiError::LibraryNotFound(LIBRARY_GONE),
        GraphError::Unauthorized => ApiError::TenantSignInFailed(SIGN_IN.to_owned()),
        GraphError::Forbidden => ApiError::LibraryNotFound(NOT_GRANTED),
        GraphError::Failed(sentence) => ApiError::LibraryNotFound(sentence),
        GraphError::Offline | GraphError::Throttled { .. } => ApiError::Microsoft365Unreachable,
        _ => ApiError::Unavailable,
    }
}

/// What a refused write check means to the person switching the library.
fn check_failed(refusal: CheckRefused) -> ApiError {
    match refusal {
        CheckRefused::Role => ApiError::SharePointWriteCheckFailed(ROLE_SENTENCE.to_owned()),
        CheckRefused::Strict(setting) => {
            ApiError::SharePointStrictLibrary(strict_sentence(setting))
        }
        CheckRefused::Graph(GraphError::Unauthorized) => {
            ApiError::TenantSignInFailed(SIGN_IN.to_owned())
        }
        CheckRefused::Graph(GraphError::Offline | GraphError::Throttled { .. }) => {
            ApiError::Microsoft365Unreachable
        }
        // The sentences of GraphError are ShareCraft's own, never Graph's words.
        CheckRefused::Graph(other) => ApiError::SharePointWriteCheckFailed(other.to_string()),
    }
}

/// The checks before a library is made read and write, in order, each a plain refusal that
/// changes nothing: the library's settings, the room on the disk, the write check.
///
/// `size` is what the library holds of files (what its listing counts); `None` for a library
/// not connected yet, when nothing is listed: the `size` of the connected folder (`folder`, an
/// item id) or of the library's root stands for it, and only when Graph gives none the drive's
/// `quota.used`, which counts the whole site.
///
/// # Errors
/// `SharePointStrictLibrary`, `NotEnoughDisk`, `SharePointWriteCheckFailed`, or the answer to a
/// library that cannot be read.
pub(crate) async fn check_read_write(
    state: &AppState,
    tenant: Uuid,
    graph: Arc<Graph>,
    drive: &str,
    folder: Option<&str>,
    size: Option<u64>,
) -> Result<CheckDone, ApiError> {
    let (graph, settings) = state
        .graphs()
        .with_rebuild(state, tenant, graph, |graph| {
            let drive = drive.to_owned();
            async move { graph.library_settings(&drive).await }
        })
        .await
        .map_err(read_failed)?;
    if let Some(setting) = known_strict(&settings) {
        return Err(ApiError::SharePointStrictLibrary(strict_sentence(setting)));
    }

    let size = match size {
        Some(size) => size,
        None => match graph
            .folder_size(drive, folder)
            .await
            .map_err(read_failed)?
        {
            Some(size) => size,
            None => graph
                .drive_used(drive)
                .await
                .map_err(read_failed)?
                .unwrap_or(0),
        },
    };
    // The library's files and a tenth more.
    let needed = size.saturating_add(size / 10);
    let free = state.free_bytes_of_data().await.map_err(|e| {
        eprintln!("sharecraft-server: the disk could not be asked for its free space: {e}");
        ApiError::SharePointWriteCheckFailed(NO_DISK.to_owned())
    })?;
    if needed > free {
        return Err(ApiError::NotEnoughDisk { needed, free });
    }

    let folder = match folder {
        Some(id) => id.to_owned(),
        None => graph.root(drive).await.map_err(read_failed)?.id,
    };
    write_check(&graph, drive, &folder)
        .await
        .map_err(check_failed)
}

/// The tenant, Graph client, drive and connected folder of `library`'s connection.
pub(crate) async fn connection_of(
    state: &AppState,
    library: NodeId,
) -> Result<(Uuid, Arc<Graph>, String, Option<String>), ApiError> {
    let db = state.db();
    let graph_state = db
        .graph_state(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::SharePointNotApproved)?;
    let approved = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .into_iter()
        .find(|approved| approved.id == graph_state.approval)
        .ok_or(ApiError::SharePointNotApproved)?;
    let graph = state
        .graphs()
        .for_tenant(state, approved.tenant)
        .await
        .map_err(|e| match e {
            GraphError::NotFound => ApiError::SharePointNotApproved,
            GraphError::Failed(crate::graph::NO_SECRET) => ApiError::SecretStoreUnavailable,
            _ => ApiError::Unavailable,
        })?;
    Ok((
        approved.tenant,
        graph,
        approved.drive_id,
        graph_state.folder_id,
    ))
}

/// Switches the SharePoint library `library` to read and write, after the checks. `size` is
/// what the library holds of files (`Db::holding(..).bytes`). The route has judged that
/// `actor` is an administrator.
///
/// # Errors
/// As [`check_read_write`]; `SharePointNotApproved` for a library whose approval was withdrawn.
pub(crate) async fn to_read_write(
    state: &AppState,
    actor: &User,
    library: NodeId,
    size: u64,
) -> Result<CheckDone, ApiError> {
    let (tenant, graph, drive, folder) = connection_of(state, library).await?;
    let done =
        check_read_write(state, tenant, graph, &drive, folder.as_deref(), Some(size)).await?;
    made_read_write(state, actor, library, done).await?;
    Ok(done)
}

/// Records that `library` is read and write, after its checks passed: the mode, the events,
/// the open files below rechecked.
///
/// # Errors
/// A database failure.
pub(crate) async fn made_read_write(
    state: &AppState,
    actor: &User,
    library: NodeId,
    done: CheckDone,
) -> Result<(), ApiError> {
    let changed = state
        .db()
        .set_source_mode(library, SourceMode::ReadWrite)
        .await
        .map_err(ApiError::from)?;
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
    event(
        state,
        "sharepoint.write_check",
        actor,
        library,
        json!({ "recycle_bin": done == CheckDone::LeftInRecycleBin }),
    );
    state.holder().wake(library);
    Ok(())
}

/// Switches `library` back to read-only. The records refuse while changes wait
/// (`SourceWritesPending`); so does this while a live room on a file of the library is open,
/// since its checkpoints would be refused from then on and its changes would stay in the live
/// log only (`SharePointRoomOpen`), and while a file of it has live edits after its last saved
/// checkpoint, which reach the queue only when the file opens again, as a live room
/// (`SharePointUnsavedEdits`).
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
    let Ok(_switching) = state.library_gate(library).try_write_owned() else {
        return Err(ApiError::SharePointRoomOpen);
    };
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
            return Err(ApiError::SharePointRoomOpen);
        }
    }
    if state
        .db()
        .live_behind_below(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    {
        return Err(ApiError::SharePointUnsavedEdits);
    }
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
            actor,
            library,
            json!({ "mode": SourceMode::ReadOnly.as_str() }),
        );
        recheck_below(state, library).await;
    }
    Ok(())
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

fn event(state: &AppState, kind: &'static str, actor: &User, library: NodeId, detail: Value) {
    state.events().emit(NewEvent {
        kind,
        actor: Some(actor.id),
        subject: None,
        document: None,
        node: Some(library),
        detail,
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_check_file_is_named_and_recognised() {
        let (name, bytes) = check_name();
        assert!(is_check_file(&name), "{name}");
        assert_eq!(u64::try_from(bytes.len()).unwrap(), CHECK_BYTES);
        assert!(!is_check_file(".sharecraft-write-check-.tmp"));
        assert!(!is_check_file(".sharecraft-write-check-notes.txt"));
        assert!(!is_check_file("report.tmp"));
        assert!(!is_check_file("x.sharecraft-write-check-1.tmp.bak"));
    }

    #[test]
    fn the_four_sentences_are_the_designs() {
        assert!(
            strict_sentence(StrictSetting::CheckOut)
                .starts_with("This library requires files to be checked out")
        );
        assert!(strict_sentence(StrictSetting::Approval).contains("content approval"));
        assert!(strict_sentence(StrictSetting::MinorVersions).contains("draft (minor) versions"));
        assert!(strict_sentence(StrictSetting::RequiredColumns).contains("required columns"));
    }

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

    #[test]
    fn known_settings_are_judged_in_order() {
        let none = crate::graph::LibrarySettings {
            required_columns: Vec::new(),
            check_out: None,
            approval: None,
            minor_versions: None,
        };
        assert_eq!(known_strict(&none), None);
        let columns = crate::graph::LibrarySettings {
            required_columns: vec!["Owner".to_owned()],
            ..none.clone()
        };
        assert_eq!(known_strict(&columns), Some(StrictSetting::RequiredColumns));
        let both = crate::graph::LibrarySettings {
            check_out: Some(true),
            ..columns
        };
        assert_eq!(known_strict(&both), Some(StrictSetting::CheckOut));
        let off = crate::graph::LibrarySettings {
            check_out: Some(false),
            approval: Some(false),
            minor_versions: Some(false),
            ..none
        };
        assert_eq!(known_strict(&off), None);
    }
}
