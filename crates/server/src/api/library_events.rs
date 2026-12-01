//! `GET /api/libraries/{id}/events`: the server-sent event stream a library page holds open
//! (D138, D138a, D139). It says that something changed, never what: the page asks the normal
//! routes, so the access rules stay in one place.
//!
//! The wire format is exactly
//!
//! ```text
//! event: changed
//! data: {"library":"<uuid>"}
//!
//! event: updating
//! data: {"library":"<uuid>","on":true}
//!
//! : keep-alive
//! ```

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, HeaderName};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use collab_core::ids::NodeId;
use futures_util::{Stream, stream};
use records::SessionToken;
use serde_json::json;
use tokio::time::Instant;

use super::{ApiError, nodes::node_id};
use crate::AppState;
use crate::auth::{Signed, session_token};
use crate::libraries;
use crate::library_events::{LibraryEvent, Watch};

/// At most one `changed` event a second per library.
const CHANGED_SPACING: Duration = Duration::from_secs(1);

/// `GET /api/libraries/{id}/events`: answers like `GET /api/libraries/{id}` for anyone who may
/// not open the library, otherwise holds a `text/event-stream` open.
pub(crate) async fn events(
    State(state): State<AppState>,
    signed: Signed,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let library = node_id(&id)?;
    let token =
        session_token(&headers, state.deployment().cookie_name()).ok_or(ApiError::NotSignedIn)?;
    libraries::show(&state, &signed.session.user, library)
        .await
        .map_err(ApiError::from)?;
    let watch = state.library_events().watch(library);
    let keepalive = state.config().library_keepalive;
    let stream = event_stream(Open {
        state,
        token,
        library,
        watch,
        keepalive,
        last_changed: None,
        pending_since: None,
        next_keepalive: Instant::now() + keepalive,
    });
    Ok((
        [
            (CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                HeaderName::from_static("x-accel-buffering"),
                HeaderValue::from_static("no"),
            ),
        ],
        Sse::new(stream),
    ))
}

/// Everything a held-open stream keeps between events.
struct Open {
    state: AppState,
    token: SessionToken,
    library: NodeId,
    /// Dropping it un-counts the watcher.
    watch: Watch,
    keepalive: Duration,
    /// When the last `changed` was sent.
    last_changed: Option<Instant>,
    /// Set while a `changed` waits for the end of the second since the last one.
    pending_since: Option<Instant>,
    next_keepalive: Instant,
}

impl Open {
    /// Whether the session is still signed in and may still open the library. Anything doubtful,
    /// such as a database error, closes the stream: the page's next request meets the answer.
    async fn allowed(&self) -> bool {
        let Ok(Some(session)) = self.state.db().session(&self.token).await else {
            return false;
        };
        libraries::show(&self.state, &session.user, self.library)
            .await
            .is_ok()
    }

    fn changed(&self) -> Event {
        Event::default()
            .event("changed")
            .data(json!({ "library": self.library.0 }).to_string())
    }

    fn updating(&self, on: bool) -> Event {
        Event::default()
            .event("updating")
            .data(json!({ "library": self.library.0, "on": on }).to_string())
    }
}

/// The events of `open`, ending when access ends or the hub closes.
fn event_stream(open: Open) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(open, |mut open| async move {
        loop {
            let due = open.pending_since.map(|since| since + CHANGED_SPACING);
            let event = tokio::select! {
                next = open.watch.next() => match next {
                    None => return None,
                    Some(LibraryEvent::Updating(on)) => Some((open.updating(on), false)),
                    Some(LibraryEvent::Changed) => {
                        let now = Instant::now();
                        match open.last_changed {
                            Some(last) if now.duration_since(last) < CHANGED_SPACING => {
                                // Once, at the end of that second.
                                open.pending_since.get_or_insert(last);
                                None
                            }
                            _ => Some((open.changed(), true)),
                        }
                    }
                },
                () = sleep_until(due), if due.is_some() => Some((open.changed(), true)),
                () = tokio::time::sleep_until(open.next_keepalive) => {
                    if !open.allowed().await {
                        return None;
                    }
                    open.next_keepalive = Instant::now() + open.keepalive;
                    return Some((Ok(Event::default().comment("keep-alive")), open));
                }
            };
            let Some((event, is_changed)) = event else {
                continue;
            };
            // Spacing counts from before the check: one second, not one plus the check.
            let decided = Instant::now();
            if !open.allowed().await {
                return None;
            }
            if is_changed {
                open.last_changed = Some(decided);
                open.pending_since = None;
            }
            open.next_keepalive = Instant::now() + open.keepalive;
            return Some((Ok(event), open));
        }
    })
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
