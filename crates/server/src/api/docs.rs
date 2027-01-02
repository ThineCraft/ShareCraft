//! Documents: create, open, and their events. Who may access a document is served by the node
//! routes (see [`super::nodes`]).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::{DocId, NodeId};
use records::{Access, AccessError, Editor, Unavailable};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::content::{Created, create_blank_external, create_uploaded};
use super::nodes::require_reading_manager;
use super::{ApiError, JsonBody, parse_id, to_completion};
use crate::AppState;
use crate::auth::Signed;
use crate::blank_pdf::blank_pdf;
use crate::source_write::{Place, writable_place};
use crate::tree;
use crate::write_queue::QueueKind;

/// The name a document gets when the request gives none.
const DEFAULT_NAME: &str = "Untitled";

/// An RFC 3339 timestamp, or `None` when there is no time (or it cannot be written).
fn rfc3339(time: Option<OffsetDateTime>) -> Option<String> {
    time.and_then(|time| time.format(&Rfc3339).ok())
}

/// Where `doc`'s live log stands against its stored revisions, or `None` when it has never
/// been live. Best effort: the mark only decorates a document answer or a download, so a
/// database failure is reported on the console and the answer goes out without it.
pub(crate) async fn live_behind_mark(db: &records::Db, doc: DocId) -> Option<records::LiveBehind> {
    match db.live_behind(doc).await {
        Ok(live) => live,
        Err(e) => {
            eprintln!(
                "sharecraft-server: the live mark of document {} was left out: {e}",
                doc.0
            );
            None
        }
    }
}

/// The body of `POST /api/docs`.
#[derive(Deserialize)]
pub(crate) struct NewDoc {
    /// The library or folder the document goes into.
    parent: String,
    name: Option<String>,
    /// An editor id; `text` when absent.
    editor: Option<String>,
}

/// `400` with a code and a sentence saying what to do.
fn refused(code: &str, message: &str) -> Response {
    let body = Json(serde_json::json!({ "error": code, "message": message }));
    (StatusCode::BAD_REQUEST, body).into_response()
}

/// Whether `name` is more than `editor`'s extension and ends with it, in any ASCII case.
fn has_extension(name: &str, editor: Editor) -> bool {
    let extension = editor.native_extension().unwrap_or_default();
    name.len()
        .checked_sub(extension.len())
        .filter(|start| *start > 0)
        .and_then(|start| name.get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(extension))
}

fn wrong_extension(editor: Editor) -> Response {
    let message = format!(
        "the name of a {} document must end with {}",
        editor.id(),
        editor.native_extension().unwrap_or_default()
    );
    refused("wrong_extension", &message)
}

/// A new PDF named `name` in `parent` of a library stored in ShareCraft: the blank page is its
/// first revision, as if uploaded.
async fn create_pdf(
    state: AppState,
    user: records::User,
    parent: NodeId,
    name: String,
) -> Result<Response, ApiError> {
    let held = state
        .blobs()
        .write_bytes(blank_pdf())
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    to_completion(async move {
        let editor = Editor::PdfCraft;
        match create_uploaded(&state, &user, parent, &name, editor, held, false).await? {
            Created::Done { body, .. } => {
                state.library_events().announce(state.db(), vec![parent]);
                Ok((StatusCode::CREATED, Json(body)).into_response())
            }
            Created::Failed(response) => Ok(response),
        }
    })
    .await
}

/// `POST /api/docs {parent, name?, editor?}`: creates a document in the library or folder
/// `parent`, of which the caller must be an editor. The document inherits its access from
/// there. `201` with the document and the caller's access to it. Its name is checked against
/// the file policies there (`422 blocked_file_type {extension}`). An empty file no editor
/// opens (`other`) is `400 upload_required`.
///
/// A new document has no content, which its editor opens as an empty document; a PDF is instead
/// written as a blank one-page file (see [`blank_pdf`]), stored as an upload of it would be, and
/// its name must end with `.pdf` (`400 wrong_extension`).
///
/// In a read-and-write S3 library (writes not blocked) or a read-and-write SharePoint library
/// (away or not), the document is an empty file sent through the upload path (see
/// [`create_blank_external`]); a plain text document is `400 upload_required` there, and a name
/// without the editor's extension `400 wrong_extension`. `409 source_read_only` in any other
/// connected library, `409 source_action_unavailable` in a bucket whose writes are blocked.
pub(crate) async fn create(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(new): JsonBody<NewDoc>,
) -> Result<Response, ApiError> {
    let parent = NodeId(parse_id(&new.parent)?);
    let editor = match new.editor.as_deref() {
        None => Editor::Text,
        Some(text) => match Editor::from_id(text) {
            Some(editor) => editor,
            None => return Ok(refused("unknown_editor", "that editor does not exist")),
        },
    };
    if editor == Editor::Other {
        return Ok(refused(
            "upload_required",
            "a file no editor opens is not made empty: upload the file instead",
        ));
    }
    let id = DocId(Uuid::new_v4());
    let name = new.name.unwrap_or_else(|| DEFAULT_NAME.to_owned());
    let actor = signed.session.user;
    let user = actor.id;
    match writable_place(state.db(), user, parent).await {
        Ok(Place::Ordinary) => {}
        Ok(Place::External(store)) => {
            // A plain text document lives only in ShareCraft's own storage: in a store its file
            // would be a `.txt` file no editor opens.
            if editor == Editor::Text {
                return Ok(refused(
                    "upload_required",
                    "a text document is not made in a library stored outside ShareCraft: \
                     upload a text file instead",
                ));
            }
            if !has_extension(&name, editor) {
                return Ok(wrong_extension(editor));
            }
            return create_blank_external(state, actor, parent, store, name, editor).await;
        }
        // A blocked bucket refuses a new blank file as it refused it before such files were
        // made there.
        Err(ApiError::SourceWriteBlocked) => return Err(ApiError::SourceActionUnavailable),
        Err(e) => return Err(e),
    }
    if editor == Editor::PdfCraft {
        if !has_extension(&name, editor) {
            return Ok(wrong_extension(editor));
        }
        return create_pdf(state, actor, parent, name).await;
    }
    let created =
        to_completion({
            let state = state.clone();
            async move {
                Ok(tree::create_document(&state, &actor, parent, id, &name, editor, None).await)
            }
        })
        .await?;
    let document = match created {
        Ok(document) => document,
        Err(AccessError::WrongExtension) => return Ok(wrong_extension(editor)),
        Err(e) => return Err(e.into()),
    };
    let access = state
        .db()
        .doc_access(user, id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    state.library_events().announce(state.db(), vec![parent]);
    let body = Json(serde_json::json!({
        "id": document.id.0.to_string(),
        "name": document.name,
        "editor": document.editor,
        "access": access,
    }));
    Ok((StatusCode::CREATED, body).into_response())
}

/// `GET /api/docs/{id}`.
#[derive(Serialize)]
pub(crate) struct DocDetail {
    id: String,
    name: String,
    editor: Editor,
    /// The caller's access: `{perms, roles}`.
    access: Access,
    revision: Option<String>,
    /// The session kind the document answer routes to.
    session: &'static str,
    /// Whether a live log has entries beyond the newest stored revision.
    live: records::LiveBehind,
    /// `held` while the malware scanner holds the current version, `quarantined` when it is
    /// infected; absent when it is available.
    #[serde(skip_serializing_if = "Option::is_none")]
    scan: Option<&'static str>,
    /// The threat's name, when quarantined.
    #[serde(skip_serializing_if = "Option::is_none")]
    threat: Option<String>,
    /// File-share metadata for an external document.
    #[serde(skip_serializing_if = "Option::is_none")]
    external: Option<ExternalDetail>,
    /// A change to this file accepted and not yet written to its bucket.
    #[serde(skip_serializing_if = "Option::is_none")]
    writes: Option<WriteMark>,
}

/// Where a change accepted for a bucket stands.
#[derive(Serialize)]
struct WriteMark {
    /// `saving`, or `failed` when writing it failed and a retry is waited for.
    state: &'static str,
    /// Why it failed: shown only to the change's author and the library's owners.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Whether the caller may Retry or Discard it: its author, or an owner of the library.
    may_resolve: bool,
}

#[derive(Serialize)]
struct ExternalDetail {
    bytes: u64,
    modified_at: Option<String>,
    read: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable: Option<&'static str>,
    /// `true` for an S3 object in an archive storage class that has not been restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    storage_class_archived: Option<bool>,
    /// Who has a SharePoint file checked out, when someone has.
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_out_by: Option<String>,
    /// The file's page in SharePoint: for the library's owners only, as the library's address is.
    #[serde(skip_serializing_if = "Option::is_none")]
    sharepoint_url: Option<String>,
    /// For a file of a read-and-write SharePoint library with changes queued for SharePoint.
    #[serde(flatten)]
    queued: Option<QueuedMark>,
    /// `true` for a SharePoint file: it has a History (`GET /api/docs/{id}/history`).
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<bool>,
    /// `true` for a GitHub file stored with Git LFS: read-only in ShareCraft (D177).
    #[serde(skip_serializing_if = "Option::is_none")]
    lfs: Option<bool>,
}

/// Where the changes of a SharePoint file queued for SharePoint stand.
#[derive(Serialize)]
struct QueuedMark {
    /// Always `true`: a change waits to go to SharePoint.
    waiting: bool,
    /// Why it has not gone yet, when SharePoint said (who has it checked out, say).
    waiting_reason: Option<String>,
    /// Why sending it failed, for its author and the library's owners: it waits for them.
    failed: Option<String>,
    /// Whether the caller may Retry or Discard it: the author of the change it is about, or an
    /// owner of the library.
    may_resolve: bool,
    /// How many queued changes depend on it, and go with it on a Discard: for those who may.
    #[serde(skip_serializing_if = "Option::is_none")]
    dependents: Option<u64>,
    /// The store the change waits for, for a file share (`share`) or GitHub (`github`); absent
    /// for SharePoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<&'static str>,
}

/// The [`QueuedMark`] of `node` in `library`, whose content change (if any) is `pending`, as
/// `caller` sees it; `None` when nothing of it is queued for SharePoint. Its `failed` is for the
/// caller to keep from those who may not read it.
async fn queued_mark(
    state: &AppState,
    caller: &records::User,
    library: Option<NodeId>,
    node: NodeId,
    pending: Option<&records::PendingWrite>,
) -> Result<Option<QueuedMark>, ApiError> {
    let mut reasons: Vec<(bool, Option<String>)> = Vec::new();
    if let Some(write) = pending.filter(|write| write.seq.is_some()) {
        match write.state {
            records::PendingState::Failed => reasons.push((true, write.error.clone())),
            _ => reasons.push((false, write.waiting.clone())),
        }
    }
    let ops = state
        .db()
        .queued_ops_of(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    for (entry, error) in ops {
        match entry {
            records::EntryState::Failed => reasons.push((true, error)),
            records::EntryState::Waiting => reasons.push((false, error)),
            records::EntryState::Ready => reasons.push((false, None)),
        }
    }
    if reasons.is_empty() {
        return Ok(None);
    }
    let failed = reasons
        .iter()
        .find(|(failed, _)| *failed)
        .and_then(|(_, why)| why.clone());
    let waiting_reason = reasons
        .iter()
        .filter(|(failed, _)| !*failed)
        .find_map(|(_, why)| why.clone());
    let resolve = match library {
        Some(library) => crate::sharepoint_queue::resolve_mark(state, caller, library, node)
            .await
            .map_err(|e| ApiError::unavailable(&e))?,
        None => None,
    };
    let (may_resolve, dependents) = resolve.unwrap_or((false, None));
    Ok(Some(QueuedMark {
        waiting: true,
        waiting_reason,
        failed,
        may_resolve,
        dependents,
        store: None,
    }))
}

/// What a SharePoint library's walk knows of its item `remote_id` for the file details: who has
/// it checked out, and its address in SharePoint when `caller` is one of the library's owners (an
/// administrator, whoever connected it, or one who manages its access).
async fn sharepoint_facts(
    state: &AppState,
    caller: &Signed,
    item: &records::ExternalItem,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let (Some(remote_id), records::SourceKind::SharePoint) = (&item.remote_id, item.kind) else {
        return Ok((None, None));
    };
    let db = state.db();
    let Some(known) = db
        .graph_item(item.library, remote_id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok((None, None));
    };
    let user = &caller.session.user;
    let owner = user.is_admin
        || db
            .source_of(item.library)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .is_some_and(|(config, _)| config.connected_by == user.id)
        || db
            .effective_access(user.id, item.library)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .is_some_and(|access| access.can_manage_access());
    Ok((known.checked_out_by, known.web_url.filter(|_| owner)))
}

pub(crate) fn unavailable_name(unavailable: Unavailable) -> &'static str {
    match unavailable {
        Unavailable::Denied => "denied",
        Unavailable::Gone => "gone",
        Unavailable::TooLarge => "too_large",
        Unavailable::Locked => "locked",
        Unavailable::Archived => "archived",
        Unavailable::Flagged => "flagged",
    }
}

/// `GET /api/docs/{id}`: the document, if the caller has access to it. For a file no editor
/// opens, `editor` is `other`: the page shows a preview or offers a download. A document whose
/// current version the malware scanner holds is marked `scan: held`, or `scan: quarantined`
/// with `threat` when it is infected; its bytes are not handed out until it is available.
pub(crate) async fn open(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<DocDetail>, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let db = state.db();
    let access = db
        .doc_access(signed.session.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let document = db
        .document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let mark = db
        .scan_mark(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    // Best effort: a failure here leaves the mark out rather than failing the answer.
    let live = live_behind_mark(db, doc)
        .await
        .unwrap_or(records::LiveBehind {
            behind: false,
            head: collab_core::ids::Seq(0),
            stored_through: collab_core::ids::Seq(0),
        });
    let (scan, threat) = scan_fields(mark);
    // A bucket or read-only SharePoint file's session is never live; if that cannot be told,
    // nothing is answered.
    let saves = crate::source_write::saves_to(&state, doc).await?;
    let session = match crate::ws::room_kind_of(&state, doc, document.editor, saves).await? {
        crate::ws::RoomKind::Live => "live",
        crate::ws::RoomKind::File => "file",
        crate::ws::RoomKind::Text => "text",
    };
    let external = db
        .external_item(NodeId(doc.0))
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    // A change waiting to be written is the file's current revision, also of a new file the
    // store does not have yet.
    let pending = db
        .pending_write(NodeId(doc.0))
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let revision = match (&pending, &external) {
        (Some(pending), _) => Some(pending.revision.clone()),
        (None, Some(item)) => Some(item.revision.clone()),
        (None, None) => document.revision.clone(),
    };
    let writes = match &pending {
        None => None,
        Some(pending) => {
            let failed = pending.state == records::PendingState::Failed;
            let may_resolve = pending.by == signed.session.user.id
                || db
                    .effective_access(signed.session.user.id, pending.library)
                    .await
                    .map_err(|e| ApiError::unavailable(&e))?
                    .is_some_and(|held| held.can_manage_access());
            let may_see_error = failed && may_resolve;
            Some(WriteMark {
                state: if failed { "failed" } else { "saving" },
                error: pending.error.clone().filter(|_| may_see_error),
                may_resolve,
            })
        }
    };
    let staged_bytes = pending.as_ref().map(|pending| pending.blob.size);
    let (checked_out_by, sharepoint_url) = match &external {
        Some(item) => sharepoint_facts(&state, &signed, item).await?,
        None => (None, None),
    };
    // Only a file of a queued library (SharePoint, or a file share or GitHub once built) has
    // entries in a queue.
    let queue_kind = external
        .as_ref()
        .and_then(|item| QueueKind::of(item.kind))
        .filter(|kind| *kind == QueueKind::SharePoint || kind.built());
    let sharepoint =
        pending.as_ref().is_some_and(|write| write.seq.is_some()) || queue_kind.is_some();
    // A file of a read-and-write file-share or GitHub library of a built kind has a History.
    let queued_history = match (&external, queue_kind) {
        (Some(item), Some(kind)) if kind != QueueKind::SharePoint => db
            .source_of(item.library)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .is_some_and(|(config, _)| config.mode == records::SourceMode::ReadWrite),
        _ => false,
    };
    let mut queued = if sharepoint {
        let library = pending
            .as_ref()
            .map(|write| write.library)
            .or_else(|| external.as_ref().map(|item| item.library));
        queued_mark(
            &state,
            &signed.session.user,
            library,
            NodeId(doc.0),
            pending.as_ref(),
        )
        .await?
    } else {
        None
    };
    // The store a file share's or GitHub's change waits for (SharePoint's answer is unchanged).
    if let Some(mark) = queued.as_mut() {
        mark.store = match queue_kind {
            Some(QueueKind::FileShare) => Some("share"),
            Some(QueueKind::GitHub) => Some("github"),
            _ => None,
        };
    }
    // Why a change failed is for its author and the library's owners.
    if let Some(mark) = queued.as_mut()
        && mark.failed.is_some()
    {
        let may_see = mark.may_resolve
            || writes.as_ref().is_some_and(|mark| mark.may_resolve)
            || db
                .effective_access(signed.session.user.id, NodeId(doc.0))
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .is_some_and(|held| held.can_manage_access());
        if !may_see {
            mark.failed = None;
        }
    }
    // A GitHub file stored with Git LFS says so: the page notes that it stays read-only.
    let lfs = match &external {
        Some(item) if item.kind == records::SourceKind::Github => {
            crate::github_queue::refuses_save(
                &state,
                item.library,
                NodeId(doc.0),
                &item.repository_path,
            )
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .then_some(true)
        }
        _ => None,
    };
    let external = match (external, staged_bytes) {
        (None, Some(bytes)) => Some(ExternalDetail {
            bytes,
            modified_at: None,
            read: true,
            unavailable: None,
            storage_class_archived: None,
            checked_out_by: None,
            sharepoint_url: None,
            queued,
            history: None,
            lfs: None,
        }),
        (external, _) => external.map(|item| ExternalDetail {
            history: (item.kind == records::SourceKind::SharePoint || queued_history)
                .then_some(true),
            lfs,
            queued,
            checked_out_by,
            sharepoint_url,
            bytes: staged_bytes.unwrap_or(item.size),
            modified_at: OffsetDateTime::from_unix_timestamp_nanos(i128::from(item.mtime_ns))
                .ok()
                .and_then(|at| at.format(&Rfc3339).ok()),
            read: item.sha256.is_some(),
            unavailable: item.unavailable.map(unavailable_name),
            storage_class_archived: records::external_tag_parts(&item.tag, item.size)
                .is_some_and(|parts| parts.archived)
                .then_some(true),
        }),
    };
    Ok(Json(DocDetail {
        id: document.id.0.to_string(),
        name: document.name,
        editor: document.editor,
        access,
        revision,
        session,
        live,
        scan,
        threat,
        external,
        writes,
    }))
}

/// The `scan` and `threat` fields that mark a held (`held`) or infected (`quarantined`) file.
pub(crate) fn scan_fields(
    mark: Option<records::ScanMark>,
) -> (Option<&'static str>, Option<String>) {
    match mark {
        None => (None, None),
        Some(mark) if mark.quarantined() => (Some("quarantined"), mark.threat),
        Some(_) => (Some("held"), None),
    }
}

/// Most events `GET /api/docs/{id}/events` returns.
const MAX_EVENTS: i64 = 200;

/// One row of `GET /api/docs/{id}/events`.
#[derive(Serialize)]
pub(crate) struct EventRow {
    id: i64,
    at: Option<String>,
    kind: String,
    actor: Option<String>,
    subject: Option<String>,
    detail: Value,
}

/// `GET /api/docs/{id}/events`: the latest events of the document, oldest first. Only for
/// those who manage access to it. A caller's own `request.created` events are left out: a
/// request is recorded only for an item that exists, so its event must never reach the person
/// who asked.
pub(crate) async fn events(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Vec<EventRow>>, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let db = state.db();
    let caller = signed.session.user.id;
    require_reading_manager(db, caller, doc.into()).await?;
    let events = db
        .recent_events_for(doc, MAX_EVENTS)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(
        events
            .into_iter()
            .filter(|event| !(event.kind == "request.created" && event.subject == Some(caller)))
            .map(|event| EventRow {
                id: event.id,
                at: rfc3339(Some(event.at)),
                kind: event.kind,
                actor: event.actor.map(|u| u.0.to_string()),
                subject: event.subject.map(|u| u.0.to_string()),
                detail: event.detail,
            })
            .collect(),
    ))
}
