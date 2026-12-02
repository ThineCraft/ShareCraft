//! A SharePoint file's History (design section 9, D134, D136): SharePoint's versions, the versions
//! ShareCraft holds of it and the change still waiting, newest first. Any version opens read-only
//! through `GET /api/docs/{id}/content?revision=` ([`version_content`]); Restore queues its bytes
//! as a new save. No comparison.
//!
//! - **Read-and-write libraries** keep what they learn: each History opened while SharePoint can
//!   be reached stores SharePoint's version list (`replace_listed_versions`), so History shows
//!   from the table while it is away. Held versions (sent, covered, replaced, binned, opened) are
//!   matched to the listed ones by SharePoint's id, else by size and modification time
//!   ([`match_versions`]). A version opened is fetched once and kept (`opened`).
//! - **Read-only libraries** (Plan's call): the list is asked of SharePoint each time, nothing is
//!   stored or kept, and nothing is restored; away, the usual offline answer. Their versions are
//!   named by a revision made from the file and SharePoint's version id ([`listed_revision`]), so
//!   one opens all the same.
//!
//! Git history is never shown: a live room's checkpoints are internal (Task 12).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use collab_core::ids::{DocId, NodeId, UserId};
use records::{NewEvent, NewVersion, SharePointVersion, SourceKind, SourceMode, VersionReason};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::{ApiError, JsonBody, parse_id};
use crate::AppState;
use crate::api::content::external_error;
use crate::auth::Signed;
use crate::external::{ExternalError, Ready, list_versions, version_bytes};
use crate::graph::GraphVersion;
use crate::source_write::{Place, Store, writable_place};
use crate::write_queue::QueueKind;

/// Body of `POST /api/docs/{id}/history/restore`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreBody {
    revision: String,
}

/// One version as History lists it, before the people are named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryRow {
    /// ShareCraft's name for it, for `?revision=`.
    pub revision: Option<String>,
    /// SharePoint's id ("3.0") when SharePoint lists it.
    pub graph_version: Option<String>,
    pub size: u64,
    pub modified_ns: Option<i64>,
    /// When ShareCraft recorded it, for a version SharePoint gives no time for.
    pub recorded_at: Option<OffsetDateTime>,
    /// SharePoint's name for whoever made it.
    pub modified_by: Option<String>,
    /// The ShareCraft person, for a version ShareCraft sent (D136).
    pub by_user: Option<UserId>,
    pub held: bool,
    pub covered: bool,
    /// The held bytes' hash.
    pub sha256: Option<[u8; 32]>,
}

/// SharePoint's versions `listed` (newest first) joined with the versions ShareCraft records,
/// `held`: a recorded version with SharePoint's id is that listed version; one without is
/// matched to the listed version of the same size and modification time; the rest, which
/// SharePoint does not list, follow as ShareCraft's own. A listed version takes the bytes, the
/// covered mark and the ShareCraft person of what it was matched with. Newest first; a recorded
/// version that holds no bytes and that SharePoint does not list is left out (nothing could open
/// it).
pub(crate) fn match_versions(
    listed: &[GraphVersion],
    held: &[SharePointVersion],
) -> Vec<HistoryRow> {
    let mut used = vec![false; held.len()];
    let mut rows = Vec::new();
    for version in listed {
        let own = held
            .iter()
            .position(|v| v.graph_version.as_deref() == Some(version.id.as_str()));
        // Every record of the same version: sent, then replaced when SharePoint moved on, say.
        let twins: Vec<usize> = held
            .iter()
            .enumerate()
            .filter(|(at, v)| {
                !used.get(*at).copied().unwrap_or(true)
                    && Some(*at) != own
                    && v.graph_version.is_none()
                    && v.size == version.size
                    && v.modified_ns.is_some()
                    && v.modified_ns == version.modified_ns
            })
            .map(|(at, _)| at)
            .collect();
        let mut matched: Vec<&SharePointVersion> = Vec::new();
        for at in twins.into_iter().chain(own) {
            if let Some(slot) = used.get_mut(at) {
                *slot = true;
            }
            if let Some(v) = held.get(at) {
                matched.push(v);
            }
        }
        // The revision of what holds the bytes, else of SharePoint's own record of it.
        let revision = matched
            .iter()
            .find(|v| v.sha256.is_some() && v.reason == VersionReason::Sent)
            .or_else(|| matched.iter().find(|v| v.sha256.is_some()))
            .or_else(|| matched.iter().find(|v| v.graph_version.is_some()))
            .or_else(|| matched.first())
            .map(|v| v.revision.clone());
        rows.push(HistoryRow {
            revision,
            graph_version: Some(version.id.clone()),
            size: version.size,
            modified_ns: version.modified_ns,
            recorded_at: matched.iter().map(|v| v.recorded_at).min(),
            modified_by: version.modified_by.clone(),
            by_user: matched
                .iter()
                .find(|v| v.reason == VersionReason::Sent)
                .and_then(|v| v.by_user),
            held: matched.iter().any(|v| v.sha256.is_some()),
            covered: matched.iter().any(|v| v.covered),
            sha256: matched.iter().find_map(|v| v.sha256),
        });
    }
    for (at, v) in held.iter().enumerate() {
        if used.get(at).copied().unwrap_or(true) || v.sha256.is_none() {
            continue;
        }
        let by_user = (v.reason == VersionReason::Sent)
            .then_some(v.by_user)
            .flatten();
        // Two records of one version (the same bytes, size and time) are one row.
        if let Some(same) = rows.iter_mut().find(|row| {
            row.graph_version.is_none()
                && row.size == v.size
                && row.modified_ns.is_some()
                && row.modified_ns == v.modified_ns
                && row.sha256 == v.sha256
        }) {
            same.by_user = same.by_user.or(by_user);
            same.covered |= v.covered;
            continue;
        }
        rows.push(HistoryRow {
            revision: Some(v.revision.clone()),
            graph_version: None,
            size: v.size,
            modified_ns: v.modified_ns,
            recorded_at: Some(v.recorded_at),
            modified_by: v.modified_by.clone(),
            by_user,
            held: true,
            covered: v.covered,
            sha256: v.sha256,
        });
    }
    rows.sort_by(|a, b| {
        b.modified_ns
            .is_some()
            .cmp(&a.modified_ns.is_some())
            .then(b.modified_ns.cmp(&a.modified_ns))
            .then(b.recorded_at.cmp(&a.recorded_at))
    });
    rows
}

/// The revision a read-only library's version is named by: the first 40 hexadecimal digits of
/// the SHA-256 of the file and SharePoint's version id, so the same version keeps its name
/// without anything stored.
pub(crate) fn listed_revision(node: NodeId, graph_version: &str) -> String {
    let digest = Sha256::digest(format!("sharepoint-version\n{}\n{graph_version}", node.0));
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push_str(&format!("{byte:02x}"));
    }
    text.chars().take(40).collect()
}

/// A version SharePoint lists now, as a version record that is not stored (read-only
/// libraries).
fn unstored(library: NodeId, node: NodeId, version: &GraphVersion) -> SharePointVersion {
    SharePointVersion {
        id: Uuid::nil(),
        library,
        node,
        revision: listed_revision(node, &version.id),
        graph_version: Some(version.id.clone()),
        label: Some(version.id.clone()),
        size: version.size,
        modified_ns: version.modified_ns,
        modified_by: version.modified_by.clone(),
        by_user: None,
        sha256: None,
        reason: VersionReason::Listed,
        covered: false,
        recorded_at: OffsetDateTime::now_utc(),
    }
}

/// The SharePoint file `doc` is, as History needs it: its item and whether its library keeps
/// versions (read and write). `404` for anything else.
async fn sharepoint_file(
    state: &AppState,
    doc: DocId,
) -> Result<(records::ExternalItem, bool), ApiError> {
    let db = state.db();
    let item = db
        .external_item(NodeId(doc.0))
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .filter(|item| item.kind == SourceKind::SharePoint)
        .ok_or(ApiError::NotFound)?;
    let (config, _) = db
        .source_of(item.library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    Ok((item, config.mode == SourceMode::ReadWrite))
}

/// A file of a read-and-write file-share or GitHub library whose write-back is built, as History
/// needs it: its item, and that its library keeps versions. `404` for anything else.
async fn queued_file(
    state: &AppState,
    doc: DocId,
) -> Result<(records::ExternalItem, bool), ApiError> {
    let db = state.db();
    let item = db
        .external_item(NodeId(doc.0))
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .filter(|item| {
            QueueKind::of(item.kind)
                .is_some_and(|kind| kind != QueueKind::SharePoint && kind.built())
        })
        .ok_or(ApiError::NotFound)?;
    let (config, _) = db
        .source_of(item.library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if config.mode != SourceMode::ReadWrite {
        return Err(ApiError::NotFound);
    }
    Ok((item, true))
}

/// Whether a failed version list means SharePoint cannot be reached now (History then shows
/// what is stored), rather than a refusal of the file.
fn away(error: ExternalError) -> bool {
    matches!(
        error,
        ExternalError::Offline
            | ExternalError::Busy
            | ExternalError::Failed
            | ExternalError::Locked
    )
}

fn rfc3339(at: OffsetDateTime) -> Option<String> {
    at.format(&Rfc3339).ok()
}

/// `GET /api/docs/{id}/history`: the History of a SharePoint file, for anyone who can see it;
/// `404` for any other file. `{online, kept, versions: [{revision, kind, label, at, by, where,
/// size, held, covered, current, can_restore}]}`, newest first:
/// - `kind`: `waiting` (ShareCraft's change not sent yet), `sharepoint` (a version SharePoint
///   lists), `sharecraft` (one only ShareCraft holds);
/// - `where`: whose change it was, `sharecraft` (`by` the ShareCraft person) or `sharepoint`
///   (`by` SharePoint's name for the editor);
/// - `held`: ShareCraft holds its bytes; one that is not opens only while `online`.
pub(crate) async fn history(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let node = NodeId(doc.0);
    let db = state.db();
    let access = db
        .doc_access(signed.session.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let (item, kept) = match sharepoint_file(&state, doc).await {
        Err(ApiError::NotFound) => queued_file(&state, doc).await?,
        found => found?,
    };
    let (online, rows) = if item.kind != SourceKind::SharePoint {
        // A file share or GitHub: what ShareCraft recorded and the kind's own rows; the store
        // is never asked.
        let stored = db
            .versions_of(node)
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
        let mut rows = match_versions(&[], &stored);
        rows.extend(match QueueKind::of(item.kind) {
            Some(QueueKind::FileShare) => crate::share_queue::history_rows(&state, node).await?,
            Some(QueueKind::GitHub) => crate::github_queue::history_rows(&state, node).await?,
            _ => Vec::new(),
        });
        (true, rows)
    } else if kept {
        let listed = list_versions(&state, node).await;
        let online = match listed {
            Ok(listed) => {
                let now = OffsetDateTime::now_utc();
                let records: Vec<NewVersion<'_>> = listed
                    .iter()
                    .map(|v| NewVersion {
                        library: item.library,
                        node,
                        graph_version: Some(&v.id),
                        label: Some(&v.id),
                        size: v.size,
                        modified_ns: v.modified_ns,
                        modified_by: v.modified_by.as_deref(),
                        by_user: None,
                        blob: None,
                        reason: VersionReason::Listed,
                        covered: false,
                        now,
                    })
                    .collect();
                db.replace_listed_versions(node, &records)
                    .await
                    .map_err(|e| ApiError::unavailable(&e))?;
                true
            }
            Err(error) if away(error) => false,
            Err(error) => return Err(external_error(error, SourceKind::SharePoint)),
        };
        let stored = db
            .versions_of(node)
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
        // What SharePoint lists, as last stored (newest first, as `versions_of` orders it).
        let listed: Vec<GraphVersion> = stored
            .iter()
            .filter_map(|v| {
                Some(GraphVersion {
                    id: v.graph_version.clone()?,
                    modified_ns: v.modified_ns,
                    modified_by: v.modified_by.clone(),
                    size: v.size,
                })
            })
            .collect();
        (online, match_versions(&listed, &stored))
    } else {
        let listed = list_versions(&state, node)
            .await
            .map_err(|error| external_error(error, SourceKind::SharePoint))?;
        let rows = match_versions(&listed, &[])
            .into_iter()
            .map(|mut row| {
                row.revision = row
                    .graph_version
                    .as_deref()
                    .map(|id| listed_revision(node, id));
                row
            })
            .collect();
        (true, rows)
    };

    let pending = db
        .pending_write(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let mut names: HashMap<UserId, String> = HashMap::new();
    let mut name_of = async |user: UserId| -> Result<String, ApiError> {
        if let Some(name) = names.get(&user) {
            return Ok(name.clone());
        }
        let name = db
            .user(user)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .map(|found| found.name)
            .unwrap_or_default();
        names.insert(user, name.clone());
        Ok(name)
    };
    let may_restore = kept && access.can_edit();
    // The version the file is now when nothing waits: the one with the item's size and time.
    let is_item =
        |row: &HistoryRow| row.size == item.size && row.modified_ns == Some(item.mtime_ns);
    let current_at = if pending.is_some() {
        None
    } else {
        rows.iter()
            .position(is_item)
            .or_else(|| rows.iter().position(|row| row.graph_version.is_some()))
    };
    let mut versions = Vec::new();
    if let Some(pending) = &pending {
        versions.push(json!({
            "revision": pending.revision,
            "kind": "waiting",
            "label": Value::Null,
            "at": rfc3339(pending.staged_at),
            "by": name_of(pending.by).await?,
            "where": "sharecraft",
            "size": pending.blob.size,
            "held": true,
            "covered": false,
            "current": true,
            "can_restore": false,
        }));
    }
    for (at, row) in rows.iter().enumerate() {
        let current = current_at == Some(at);
        // The file's current bytes are this version's when it is the version the file is now.
        let held = row.held || (is_item(row) && item.sha256.is_some());
        let by = match row.by_user {
            Some(user) => Some(name_of(user).await?),
            None => row.modified_by.clone(),
        };
        let when = row
            .modified_ns
            .and_then(|ns| OffsetDateTime::from_unix_timestamp_nanos(i128::from(ns)).ok())
            .or(row.recorded_at);
        versions.push(json!({
            "revision": row.revision,
            "kind": if row.graph_version.is_some() { "sharepoint" } else { "sharecraft" },
            "label": row.graph_version,
            "at": when.and_then(rfc3339),
            "by": by,
            "where": if row.by_user.is_some() { "sharecraft" } else { "sharepoint" },
            "size": row.size,
            "held": held,
            "covered": row.covered,
            "current": current,
            "can_restore": may_restore && !current && row.revision.is_some() && (held || online),
        }));
    }
    Ok(Json(json!({
        "online": online,
        "kept": kept,
        "versions": versions,
    })))
}

/// The bytes of the version `revision` names of `doc`, for `GET /api/docs/{id}/content
/// ?revision=`: a version ShareCraft records (held, else fetched and kept), scanned like any
/// content. `None` when `doc` is not a SharePoint file or records no such version.
///
/// # Errors
/// As a read of the file: `423 held` while the scanner holds the bytes, the usual offline answer
/// for a version not held while SharePoint is away.
pub(crate) async fn version_content(
    state: &AppState,
    doc: DocId,
    revision: &str,
) -> Result<Option<Ready>, ApiError> {
    let node = NodeId(doc.0);
    let Some(item) = state
        .db()
        .external_item(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok(None);
    };
    if item.kind != SourceKind::SharePoint {
        return Ok(None);
    }
    let Some(version) = state
        .db()
        .version_by_revision(node, revision)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok(None);
    };
    version_bytes(state, node, &version)
        .await
        .map(Some)
        .map_err(|error| external_error(error, SourceKind::SharePoint))
}

/// The bytes of a version of a read-only library's file `doc` named by `revision` (see
/// [`listed_revision`]): SharePoint's list is asked, and the version fetched; nothing is kept.
/// `None` when `doc` is no such file, `revision` is the file's current one (served as the
/// current file is), or SharePoint lists no version of that name. Asked before the current file
/// is, so an older version opens without the current file being fetched or scanned.
///
/// # Errors
/// As a read of the file; `503` when the database cannot be read.
pub(crate) async fn listed_version_content(
    state: &AppState,
    doc: DocId,
    revision: &str,
) -> Result<Option<Ready>, ApiError> {
    let node = NodeId(doc.0);
    let (item, kept) = match sharepoint_file(state, doc).await {
        Ok(found) => found,
        Err(ApiError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    if kept || item.revision == revision {
        return Ok(None);
    }
    let listed = list_versions(state, node)
        .await
        .map_err(|error| external_error(error, SourceKind::SharePoint))?;
    let Some(version) = listed
        .iter()
        .find(|v| listed_revision(node, &v.id) == revision)
    else {
        return Ok(None);
    };
    let version = unstored(item.library, node, version);
    version_bytes(state, node, &version)
        .await
        .map(Some)
        .map_err(|error| external_error(error, SourceKind::SharePoint))
}

/// `POST /api/docs/{id}/history/restore` `{"revision"}`: queues the bytes of that version of a
/// file of a read-and-write SharePoint library as a new save, flushed (see
/// [`crate::sharepoint_live::restore_version`]); it is written when the library takes changes,
/// also after an outage, and becomes a new version. Answers `{"revision"}`, the file's new
/// revision, and records `sharepoint.version_restored`.
///
/// Refused: `404` without access, for a file that is not a SharePoint file or a version that is
/// not the file's; `403` for someone who may not edit it; `409 source_read_only` in a read-only
/// library; `409 source_item_not_held` for a version not held while SharePoint is away; `409
/// sharepoint_room_open` while a room on the file is open (a file session nobody is in is
/// ended instead); `423 held` while the scanner
/// holds its bytes.
pub(crate) async fn restore(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<RestoreBody>,
) -> Result<Json<Value>, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let node = NodeId(doc.0);
    let user = signed.session.user.id;
    let db = state.db();
    let access = db
        .doc_access(user, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if !access.can_edit() {
        return Err(access.refusal().into());
    }
    // History is SharePoint's: any other file has no such version.
    let Place::External(Store::Queued(target)) = writable_place(db, user, node).await? else {
        return Err(ApiError::NotFound);
    };
    // GitHub track: a file stored with Git LFS is read-only, its History's versions too (D177);
    // refused before anything is written.
    if target.kind == QueueKind::GitHub {
        let path = db
            .external_item(node)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .map(|item| item.repository_path)
            .unwrap_or_default();
        if crate::github_queue::refuses_save(&state, target.library, node, &path)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
        {
            return Err(ApiError::GithubLfsPath);
        }
    }
    let version = db
        .version_by_revision(node, &body.revision)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let ready = match version_bytes(&state, node, &version).await {
        Ok(ready) => ready,
        Err(ExternalError::Offline) => return Err(ApiError::SourceItemNotHeld),
        Err(error) => return Err(external_error(error, SourceKind::SharePoint)),
    };
    // Held until the stage pins the bytes.
    let revision =
        crate::sharepoint_live::restore_version(&state, doc, target.library, ready.blob, user)
            .await;
    drop(ready);
    let revision = revision?;
    state.events().emit(NewEvent {
        kind: "sharepoint.version_restored",
        actor: Some(user),
        subject: None,
        document: Some(doc),
        node: Some(node),
        detail: json!({
            "revision": version.revision,
            "library": target.library.0.to_string(),
        }),
    });
    Ok(Json(json!({ "revision": revision })))
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn version(
        graph_version: Option<&str>,
        size: u64,
        modified_ns: i64,
        reason: VersionReason,
        sha: Option<u8>,
    ) -> SharePointVersion {
        SharePointVersion {
            id: Uuid::new_v4(),
            library: NodeId(Uuid::nil()),
            node: NodeId(Uuid::nil()),
            revision: format!("{:0>40}", Uuid::new_v4().simple().to_string()),
            graph_version: graph_version.map(str::to_owned),
            label: graph_version.map(str::to_owned),
            size,
            modified_ns: Some(modified_ns),
            modified_by: Some("Sam".to_owned()),
            by_user: (reason == VersionReason::Sent).then(|| UserId(Uuid::new_v4())),
            sha256: sha.map(|byte| [byte; 32]),
            reason,
            covered: reason == VersionReason::Covered,
            recorded_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn listed(id: &str, size: u64, modified_ns: i64) -> GraphVersion {
        GraphVersion {
            id: id.to_owned(),
            modified_ns: Some(modified_ns),
            modified_by: Some("ShareCraft".to_owned()),
            size,
        }
    }

    #[test]
    fn held_versions_join_listed_ones_by_id_then_size_and_time() {
        let sent = version(None, 5, 200, VersionReason::Sent, Some(1));
        let opened = version(Some("1.0"), 3, 100, VersionReason::Opened, Some(2));
        let listed_two = version(Some("2.0"), 5, 200, VersionReason::Listed, None);
        let binned = version(None, 9, 50, VersionReason::Binned, Some(3));
        let lost = version(None, 7, 40, VersionReason::Replaced, None);
        // The sent bytes kept again when SharePoint moved on: the same version.
        let replaced = version(None, 5, 200, VersionReason::Replaced, Some(1));
        let binned_again = version(None, 9, 50, VersionReason::Binned, Some(3));
        let held = [
            replaced,
            binned_again.clone(),
            sent.clone(),
            opened.clone(),
            listed_two,
            binned.clone(),
            lost,
        ];
        let rows = match_versions(&[listed("2.0", 5, 200), listed("1.0", 3, 100)], &held);
        assert_eq!(rows.len(), 3, "{rows:?}");
        let two = &rows[0];
        assert_eq!(two.graph_version.as_deref(), Some("2.0"));
        assert_eq!(two.revision.as_deref(), Some(sent.revision.as_str()));
        assert_eq!(two.by_user, sent.by_user);
        assert!(two.held);
        assert_eq!(rows[1].revision.as_deref(), Some(opened.revision.as_str()));
        assert!(rows[1].by_user.is_none());
        assert_eq!(
            rows[2].revision.as_deref(),
            Some(binned_again.revision.as_str())
        );
        assert_ne!(binned.revision, binned_again.revision);
        assert!(rows[2].graph_version.is_none());
    }

    #[test]
    fn listed_revisions_are_forty_hex_and_stable() {
        let node = NodeId(Uuid::new_v4());
        let one = listed_revision(node, "1.0");
        assert_eq!(one.len(), 40);
        assert!(one.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(one, listed_revision(node, "1.0"));
        assert_ne!(one, listed_revision(node, "2.0"));
    }
}
