//! The hub of library events: one broadcast channel per watched library, the count of
//! watchers, and the time of the last fast check.
//!
//! The hub is in memory: one server process per database. An event never says what
//! changed; a page that hears one asks the normal routes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::extract::{Request, State};
use axum::http::{Method, Uri};
use axum::middleware::Next;
use axum::response::Response;
use collab_core::ids::NodeId;
use records::Db;
use time::OffsetDateTime;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::AppState;

/// How many events a watch may fall behind before it reads [`LibraryEvent::Changed`].
const CAPACITY: usize = 16;

/// What happened to a library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryEvent {
    /// Something in the library changed.
    Changed,
    /// An update is running (`true`) or has ended (`false`).
    Updating(bool),
}

#[derive(Default)]
struct Inner {
    channels: HashMap<NodeId, Channel>,
    peeks: HashMap<NodeId, OffsetDateTime>,
}

struct Channel {
    sender: broadcast::Sender<LibraryEvent>,
    watchers: usize,
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The per-library broadcast, watcher counts and last-peek times.
#[derive(Clone, Default)]
pub struct LibraryEvents {
    inner: Arc<Mutex<Inner>>,
    lookups: Arc<AtomicUsize>,
}

impl LibraryEvents {
    /// Tells every watcher of `library` about `event`; nothing happens without watchers.
    pub fn notify(&self, library: NodeId, event: LibraryEvent) {
        let inner = lock(&self.inner);
        if let Some(channel) = inner.channels.get(&library) {
            // No receiver left is not an error: the last watch is dropping.
            let _ = channel.sender.send(event);
        }
    }

    /// Counts a watcher of `library`; the count ends when the [`Watch`] is dropped.
    #[must_use]
    pub fn watch(&self, library: NodeId) -> Watch {
        let mut inner = lock(&self.inner);
        let channel = inner.channels.entry(library).or_insert_with(|| Channel {
            sender: broadcast::channel(CAPACITY).0,
            watchers: 0,
        });
        channel.watchers += 1;
        let receiver = channel.sender.subscribe();
        Watch {
            receiver,
            library,
            hub: self.inner.clone(),
        }
    }

    /// How many watches of `library` are open.
    #[must_use]
    pub fn watchers(&self, library: NodeId) -> usize {
        lock(&self.inner)
            .channels
            .get(&library)
            .map_or(0, |channel| channel.watchers)
    }

    /// Tells the watchers of the library that holds the first of `nodes` that has one (a node
    /// may be the library itself) that something changed. The lookup runs on its own task, so
    /// the caller is never held up; nothing is looked up while nobody watches any library.
    pub fn announce(&self, db: &Db, nodes: Vec<NodeId>) {
        self.announce_from(db, nodes, None);
    }

    /// [`announce`](Self::announce), and also `before`, the library the nodes were in before
    /// the change (a move leaves one library for another; a purge leaves none to find).
    pub fn announce_from(&self, db: &Db, nodes: Vec<NodeId>, before: Option<NodeId>) {
        self.announce_libraries(db, before.into_iter().collect(), nodes);
    }

    /// Tells the watchers of every library in `before` (where the nodes were) and of every
    /// library now holding one of `nodes` that something changed, each once. The lookup runs on
    /// its own task; nothing is looked up while nobody watches any library.
    pub fn announce_libraries(&self, db: &Db, before: Vec<NodeId>, nodes: Vec<NodeId>) {
        if !self.any_watch() || (nodes.is_empty() && before.is_empty()) {
            return;
        }
        let hub = self.clone();
        let db = db.clone();
        tokio::spawn(async move {
            let mut libraries = before;
            for node in nodes {
                if let Some(library) = hub.library_of_counted(&db, node).await
                    && !libraries.contains(&library)
                {
                    libraries.push(library);
                }
            }
            for library in libraries {
                hub.notify(library, LibraryEvent::Changed);
            }
        });
    }

    /// The library holding `node`, if any; a failure is logged and reads as none. Counted by
    /// [`lookups`](Self::lookups).
    pub async fn library_of_counted(&self, db: &Db, node: NodeId) -> Option<NodeId> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        match db.library_of(node).await {
            Ok(library) => library,
            Err(error) => {
                eprintln!("sharecraft-server: cannot place a change in a library: {error}");
                None
            }
        }
    }

    /// How many library lookups changes have made so far (a test seam for the limits of
    /// [`announce_changes`]).
    #[must_use]
    pub fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }
    /// Whether any library has a watch.
    #[must_use]
    pub fn any_watch(&self) -> bool {
        !lock(&self.inner).channels.is_empty()
    }

    /// The libraries with at least one watch.
    #[must_use]
    pub fn watched(&self) -> Vec<NodeId> {
        lock(&self.inner).channels.keys().copied().collect()
    }

    /// Records when `library` was last peeked at.
    pub fn note_peek(&self, library: NodeId, at: OffsetDateTime) {
        lock(&self.inner).peeks.insert(library, at);
    }

    /// When `library` was last peeked at, if it was.
    #[must_use]
    pub fn last_peek(&self, library: NodeId) -> Option<OffsetDateTime> {
        lock(&self.inner).peeks.get(&library).copied()
    }
}

/// The most nodes one request is asked about, before and after it runs.
const MAX_NAMED: usize = 2;

/// The ids a request names that decide its library, in order: the first id in its path (a
/// document or folder is named by its id) and the value of `parent=` in its query (an upload).
/// No more than [`MAX_NAMED`], so a request cannot make the server ask the database for each
/// of hundreds of ids.
fn ids_named(uri: &Uri) -> Vec<NodeId> {
    let in_path = uri
        .path()
        .split('/')
        .find_map(|part| Uuid::parse_str(part).ok());
    let in_query = uri
        .query()
        .into_iter()
        .flat_map(|query| query.split('&'))
        .find_map(|pair| {
            pair.split_once('=')
                .filter(|(key, _)| *key == "parent")
                .and_then(|(_, v)| Uuid::parse_str(v).ok())
        });
    in_path
        .into_iter()
        .chain(in_query)
        .map(NodeId)
        .take(MAX_NAMED)
        .collect()
}

/// Middleware of `/api`: after a `2xx` answer to a `POST`, `PUT`, `PATCH` or `DELETE`, tells
/// the watchers of the library the request named that it changed (D140). The answer is never
/// held up. Asking for an update only starts a sync, which tells its own story, so it says
/// nothing here; a request naming no node of a library says nothing. A request without a
/// session cookie costs no lookup (it is refused further in), and at most [`MAX_NAMED`] nodes
/// are looked up before and after. Routes that name their nodes in the body (`/api/bulk`,
/// `POST /api/docs`, a copy's target) announce for themselves.
pub(crate) async fn announce_changes(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let changes = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && !request.uri().path().ends_with("/source/sync")
        && crate::auth::session_token(request.headers(), state.deployment().cookie_name())
            .is_some();
    let named = if changes {
        ids_named(request.uri())
    } else {
        Vec::new()
    };
    // Where the nodes are now, asked only while someone watches: a move or a purge leaves
    // nothing to find there afterwards.
    let before = if !named.is_empty() && state.library_events().any_watch() {
        library_named(&state, &named).await
    } else {
        None
    };
    let response = next.run(request).await;
    if response.status().is_success() {
        state
            .library_events()
            .announce_from(state.db(), named, before);
    }
    response
}

/// The library holding the first of `nodes` that is in one, if any.
async fn library_named(state: &AppState, nodes: &[NodeId]) -> Option<NodeId> {
    for node in nodes {
        if let Some(library) = state
            .library_events()
            .library_of_counted(state.db(), *node)
            .await
        {
            return Some(library);
        }
    }
    None
}
/// One watcher of a library's events; dropping it un-counts the watcher.
pub struct Watch {
    receiver: broadcast::Receiver<LibraryEvent>,
    library: NodeId,
    hub: Arc<Mutex<Inner>>,
}

impl Watch {
    /// The next event; a watch that fell behind reads [`LibraryEvent::Changed`].
    pub async fn next(&mut self) -> Option<LibraryEvent> {
        match self.receiver.recv().await {
            Ok(event) => Some(event),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(LibraryEvent::Changed),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut inner = lock(&self.hub);
        if let Some(channel) = inner.channels.get_mut(&self.library) {
            channel.watchers -= 1;
            if channel.watchers == 0 {
                inner.channels.remove(&self.library);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use collab_core::ids::NodeId;

    fn id() -> NodeId {
        NodeId(uuid::Uuid::new_v4())
    }

    #[tokio::test]
    async fn a_watch_receives_events_for_its_library_only() {
        let hub = LibraryEvents::default();
        let (a, b) = (id(), id());
        let mut watch_a = hub.watch(a);
        let mut watch_b = hub.watch(b);
        hub.notify(a, LibraryEvent::Changed);
        hub.notify(b, LibraryEvent::Updating(true));
        assert_eq!(watch_a.next().await, Some(LibraryEvent::Changed));
        assert_eq!(watch_b.next().await, Some(LibraryEvent::Updating(true)));
    }

    #[test]
    fn dropping_the_last_watch_unwatches() {
        let hub = LibraryEvents::default();
        let a = id();
        let first = hub.watch(a);
        let second = hub.watch(a);
        assert_eq!(hub.watchers(a), 2);
        drop(first);
        assert_eq!(hub.watchers(a), 1);
        assert_eq!(hub.watched(), vec![a]);
        drop(second);
        assert_eq!(hub.watchers(a), 0);
        assert!(hub.watched().is_empty());
    }

    #[tokio::test]
    async fn a_lagged_watch_reads_changed() {
        let hub = LibraryEvents::default();
        let a = id();
        let mut watch = hub.watch(a);
        for _ in 0..40 {
            hub.notify(a, LibraryEvent::Updating(true));
        }
        assert_eq!(watch.next().await, Some(LibraryEvent::Changed));
    }

    #[test]
    fn notify_without_watchers_is_harmless() {
        let hub = LibraryEvents::default();
        hub.notify(id(), LibraryEvent::Changed);
        assert!(hub.watched().is_empty());
    }

    #[test]
    fn peek_times_are_remembered_per_library() {
        let hub = LibraryEvents::default();
        let a = id();
        assert_eq!(hub.last_peek(a), None);
        let at = time::OffsetDateTime::UNIX_EPOCH;
        hub.note_peek(a, at);
        assert_eq!(hub.last_peek(a), Some(at));
    }
}
