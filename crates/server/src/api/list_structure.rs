//! HTTP routes for the progress of a type update that converts its lists one after another, and
//! for trying a failed list again.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::NodeId;
use records::JobListState;
use serde_json::{Value, json};

use super::list_schema::authorize_level_read;
use super::{ApiError, parse_id};
use crate::AppState;
use crate::auth::Signed;
use crate::lists::schema;

/// `GET /api/types/{id}/progress`: the newest type update of a type, list by list.
///
/// `{job, type_version, done, of, lists: [{id, name, site, state, copied, total, unconverted,
/// error}]}`. `done` counts the lists that finished, `of` all of them. A type with no update
/// answers `job: null` and no lists. Needs the right to see the type.
pub(crate) async fn progress(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let record = schema::type_record(&state, id)
        .await
        .map_err(ApiError::from)?;
    authorize_level_read(&state, &signed.session.user, &record.level).await?;
    let job = state
        .db()
        .job_progress(id)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    let Some(job) = job else {
        return Ok(Json(json!({
            "job": null,
            "type_version": record.version,
            "done": 0,
            "of": 0,
            "lists": [],
        })));
    };
    let done = job
        .lists
        .iter()
        .filter(|list| list.state == JobListState::Done)
        .count();
    // Counts cover every list of the job; the lists themselves (names, sites) are shown only to
    // someone who can see them, as `GET /api/lists/{id}` would.
    let mut visible = Vec::new();
    for list in &job.lists {
        let seen = crate::tree::visible(state.db(), &signed.session.user, NodeId(list.list)).await;
        if seen.is_ok_and(|(node, _)| !node.deleted) {
            visible.push(list);
        }
    }
    let lists: Vec<Value> = visible
        .into_iter()
        .map(|list| {
            // Rows saved while the copy ran can take `copied` a little past `total`.
            json!({
                "id": list.list,
                "name": list.name,
                "site": list.site,
                "state": list.state.as_str(),
                "copied": list.copied.min(list.total),
                "total": list.total,
                "unconverted": list.unconverted,
                "error": list.error,
            })
        })
        .collect();
    Ok(Json(json!({
        "job": job.job,
        "type_version": job.type_version,
        "done": done,
        "of": job.lists.len(),
        "lists": lists,
    })))
}

/// `POST /api/types/{id}/progress/{list}/retry`: puts a failed list of the type's newest update
/// back to waiting, to be converted again when its turn comes. Needs the right to manage the
/// type; answers `204`.
pub(crate) async fn retry(
    State(state): State<AppState>,
    signed: Signed,
    Path((id, list)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    let list = parse_id(&list)?;
    schema::authorize_type_edit(&state, &signed.session.user, id)
        .await
        .map_err(ApiError::from)?;
    let db = state.db();
    let job = db
        .job_progress(id)
        .await
        .map_err(|error| ApiError::unavailable(&error))?
        .filter(|job| job.lists.iter().any(|entry| entry.list == list))
        .ok_or(ApiError::NotFound)?;
    let reset = db
        .retry_job_list(job.job, list)
        .await
        .map_err(|error| ApiError::unavailable(&error))?;
    if !reset {
        // Only a list that failed can be tried again.
        return Err(ApiError::InvalidRequest);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
