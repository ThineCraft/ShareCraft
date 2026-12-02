//! Connecting a file-share library read and write by default, the write check and switching
//! both ways (D154, D155). Owned by the file-share track (Plan 1).

use collab_core::ids::NodeId;
use records::{NewEvent, SharePath, SourceKind, User, approved_root};
use serde_json::{Value, json};

use crate::AppState;
use crate::api::ApiError;
use crate::share_write::{ShareConn, ShareFault, write_check};
use crate::source_switch::{
    announce_read_write, disk_check, made_read_write, not_enough_disk_sentence,
};

/// Why a library that wanted read and write is read-only when ShareCraft may not change the
/// folder (D154).
pub const NOT_WRITABLE: &str =
    "Connected read-only: the server\u{2019}s account may read this folder but not change it.";

/// The share of `library` as ShareCraft writes to it: signed in with its stored login, the
/// connected folder checked inside its approved root.
///
/// # Errors
/// `ShareUnreachable` when it cannot be reached or signed in to; `ShareNotApproved` when its
/// folder is no longer approved; `NotFound` when it is not a share library.
pub(crate) async fn conn_for(state: &AppState, library: NodeId) -> Result<ShareConn, ApiError> {
    let (config, _) = state
        .db()
        .source_of(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if config.kind != SourceKind::Share {
        return Err(ApiError::NotFound);
    }
    let location = config
        .location
        .as_deref()
        .ok_or(ApiError::ShareNotApproved)?;
    let root = SharePath::parse(location).map_err(|_| ApiError::ShareNotApproved)?;
    let settings = state
        .db()
        .share_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if approved_root(&root, &settings.roots).is_none() {
        return Err(ApiError::ShareNotApproved);
    }
    crate::share::signed_in(state, &root)
        .await
        .map_err(|_| ApiError::ShareUnreachable("offline"))?;
    Ok(ShareConn {
        library,
        root: root.to_path_buf(),
        fs: state.shares().fs(),
    })
}

/// The account a refusal names: the stored login's user name, or the account the server runs
/// as; a Linux mount names "the mount". Only administrators are told it (D155).
async fn account(state: &AppState, conn: &ShareConn, admin: bool) -> Option<String> {
    if !admin {
        return None;
    }
    let root = SharePath::parse(&conn.root.to_string_lossy()).ok()?;
    if let Some(server) = root.server()
        && let Ok(Some(login)) = state.db().share_login(&server).await
    {
        return Some(login.username);
    }
    if cfg!(windows) {
        let user = std::env::var("USERNAME").ok()?;
        Some(match std::env::var("USERDOMAIN") {
            Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
            _ => user,
        })
    } else {
        None
    }
}

/// The sentence of a refused write check, the account named to administrators.
async fn not_writable_sentence(state: &AppState, conn: &ShareConn, admin: bool) -> String {
    let who = if cfg!(windows) {
        match account(state, conn, admin).await {
            Some(name) => format!("The server\u{2019}s account ({name})"),
            None => "The server\u{2019}s account".to_owned(),
        }
    } else {
        "The mount".to_owned()
    };
    format!(
        "{who} may read this folder but not change it. Give that account permission to modify the folder, or keep the library read-only."
    )
}

/// Why the checks refused, as a word for `source.write_check`.
fn reason_word(error: &ApiError) -> &'static str {
    match error {
        ApiError::NotEnoughDisk { .. } => "not_enough_disk",
        ApiError::ShareUnreachable(_) => "unreachable",
        _ => "not_writable",
    }
}

/// The write check, then the disk check for `size` bytes of files (D155).
///
/// # Errors
/// `ShareNotWritable(sentence)` when ShareCraft may not change the folder; `ShareUnreachable`
/// when it cannot be reached; `NotEnoughDisk` when the server lacks the room.
pub(crate) async fn checks(
    state: &AppState,
    library: NodeId,
    size: u64,
    admin: bool,
) -> Result<(), ApiError> {
    let conn = conn_for(state, library).await?;
    match write_check(&conn).await {
        Ok(()) => {}
        Err(ShareFault::Offline | ShareFault::Gone) => {
            return Err(ApiError::ShareUnreachable("offline"));
        }
        Err(ShareFault::Escape) => return Err(ApiError::ShareNotApproved),
        Err(_) => {
            return Err(ApiError::ShareNotWritable(
                not_writable_sentence(state, &conn, admin).await,
            ));
        }
    }
    disk_check(state, size).await
}

/// How long a settling waits for the first listing to be recorded.
const FIRST_LISTING_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// After the first listing of a library waiting to become read and write: once that listing is
/// recorded (its size is then known, and a switch no longer sets it aside), settles it.
pub(crate) async fn settle_after_first_listing(state: &AppState, library: NodeId) {
    if !state
        .db()
        .mode_state(library)
        .await
        .is_ok_and(|mode| mode.settling)
    {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        while started.elapsed() < FIRST_LISTING_WAIT {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            match state.db().source_of(library).await {
                // A listing that found nothing to change records only that it looked.
                Ok(Some((_, status)))
                    if (status.last_synced_at.is_some() || status.last_checked_at.is_some())
                        && status.state != records::SourceState::Syncing =>
                {
                    break;
                }
                Ok(None) => return,
                _ => {}
            }
        }
        settle(&state, library).await;
    });
}

/// After a listing of `library`: when it waits to become read and write (D154), runs the checks
/// with the size the listing counted and either switches it or leaves it read-only with the
/// reason. A share that cannot be reached leaves it waiting for the next listing.
pub(crate) async fn settle(state: &AppState, library: NodeId) {
    let waiting = match state.db().mode_state(library).await {
        Ok(mode) => mode.settling,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's mode: {e}");
            return;
        }
    };
    if !waiting {
        return;
    }
    let size = match state.db().source_of(library).await {
        Ok(Some((_, status))) => u64::try_from(status.bytes).unwrap_or(0),
        Ok(None) => return,
        Err(e) => {
            eprintln!("sharecraft-server: cannot read a library's source: {e}");
            return;
        }
    };
    let answer = checks(state, library, size, false).await;
    let reason = match &answer {
        Ok(()) => None,
        Err(ApiError::ShareUnreachable(_)) => return,
        Err(ApiError::NotEnoughDisk { needed, free }) => {
            Some(not_enough_disk_sentence(*needed, *free))
        }
        Err(_) => Some(NOT_WRITABLE.to_owned()),
    };
    match answer {
        Ok(()) => {
            // The names on the share, the mode and the end of the wait in one transaction (F5):
            // a failure leaves it settling, for the next listing to try again.
            let changed = match state.db().settle_read_write(library).await {
                Ok(Some(changed)) => changed,
                Ok(None) => return,
                Err(e) => {
                    eprintln!("sharecraft-server: cannot make a share library read and write: {e}");
                    return;
                }
            };
            announce_read_write(
                state,
                None,
                library,
                changed,
                "source.write_check",
                json!({ "passed": true }),
            )
            .await;
            // A listing under way when the mode changed records nothing: list again now.
            state.sources().wake(library);
        }
        Err(error) => {
            match state.db().settle_mode(library, reason.as_deref()).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    eprintln!("sharecraft-server: cannot settle a library's mode: {e}");
                    return;
                }
            }
            event(
                state,
                None,
                library,
                json!({ "passed": false, "reason": reason_word(&error) }),
            );
        }
    }
}

/// Switches `library` to read and write for an administrator, after the checks (D154, D155).
///
/// # Errors
/// `ReadWriteAdminOnly` for anyone else; the checks' refusals, recorded as a failed
/// `source.write_check`.
pub(crate) async fn to_read_write(
    state: &AppState,
    actor: &User,
    library: NodeId,
) -> Result<(), ApiError> {
    if !actor.is_admin {
        return Err(ApiError::ReadWriteAdminOnly);
    }
    let size = state
        .db()
        .source_of(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .map_or(0, |(_, status)| u64::try_from(status.bytes).unwrap_or(0));
    if let Err(error) = checks(state, library, size, true).await {
        event(
            state,
            Some(actor),
            library,
            json!({ "passed": false, "reason": reason_word(&error) }),
        );
        return Err(error);
    }
    let _ = state.db().settle_mode(library, None).await;
    state
        .db()
        .set_mode_reason(library, None)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    state
        .db()
        .adopt_share_paths(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    made_read_write(
        state,
        Some(actor),
        library,
        "source.write_check",
        json!({ "passed": true }),
    )
    .await
}

/// Switches `library` back to read-only for one of its owners; no reason is kept, since it
/// was asked for.
///
/// # Errors
/// As [`crate::source_switch::to_read_only`].
pub(crate) async fn to_read_only(
    state: &AppState,
    actor: &User,
    library: NodeId,
) -> Result<(), ApiError> {
    crate::source_switch::to_read_only(state, actor, library).await?;
    let _ = state.db().settle_mode(library, None).await;
    state
        .db()
        .forget_share_paths(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    state
        .db()
        .set_mode_reason(library, None)
        .await
        .map_err(|e| ApiError::unavailable(&e))
}

/// The mode part of a share library's status: `mode_settling` and `mode_reason`.
pub(crate) async fn mode_status(state: &AppState, library: NodeId) -> Value {
    match state.db().mode_state(library).await {
        Ok(mode) => json!({ "mode_settling": mode.settling, "mode_reason": mode.reason }),
        Err(_) => json!({ "mode_settling": false, "mode_reason": null }),
    }
}

/// Whether `mode` as asked at connect wants read and write or read-only. Read and write is the
/// default for administrators only, as for S3 and switching (O7): anyone else connects
/// read-only, and asking for read and write is refused.
pub(crate) fn wants_read_write(mode: Option<&str>, admin: bool) -> Result<bool, ApiError> {
    match mode {
        None => Ok(admin),
        Some("read_write") if admin => Ok(true),
        Some("read_write") => Err(ApiError::ReadWriteAdminOnly),
        Some("read_only") => Ok(false),
        Some(_) => Err(ApiError::InvalidRequest),
    }
}

fn event(state: &AppState, actor: Option<&User>, library: NodeId, detail: Value) {
    state.events().emit(NewEvent {
        kind: "source.write_check",
        actor: actor.map(|actor| actor.id),
        subject: None,
        document: None,
        node: Some(library),
        detail,
    });
}
