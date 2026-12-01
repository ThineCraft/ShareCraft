//! The hub of library events: one broadcast channel per watched library, the count of
//! watchers, and the time of the last fast check.
//!
//! The hub is in memory: one server process per database. An event never says what
//! changed; a page that hears one asks the normal routes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use collab_core::ids::NodeId;
use time::OffsetDateTime;
use tokio::sync::broadcast;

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
