//! Fast checks of watched SharePoint libraries (design D143 to D147).
//!
//! While a page holds an event stream open, its library is watched (see [`crate::library_events`]).
//! The task started by [`spawn_fast_checks`] peeks at the change feed of each watched SharePoint
//! library every [`Config::fast_check_every`](crate::config::Config), with the library's stored
//! delta link ([`peek`]), and starts a normal sync (a wake) only when the feed holds something.
//! A peek never moves the stored link and, when quiet, writes nothing to the database: its time is
//! kept in memory (it is what the library's source status shows) and reaches the database at most
//! once a minute for each library.
//!
//! Peeks of one tenant are spaced at least [`Config::fast_check_tenant_gap`](crate::config::Config)
//! apart (from the end of one to the start of the next), so a tenant with many watched libraries
//! has each checked less often instead of being flooded; a tenant SharePoint throttled is left
//! alone for the wait it asked for. No link, token or answer of Graph's reaches a log line.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use time::OffsetDateTime;
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::AppState;
use crate::graph::GraphError;

/// How often the task looks at what is due, at most (it is shorter when checks are more frequent).
const TICK: Duration = Duration::from_millis(250);

/// The least time between two writes of a library's peek time to the database (D145).
const WRITE_EVERY: Duration = Duration::from_secs(60);

/// What a peek found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peeked {
    /// The change feed holds something the library has not read yet.
    Changed,
    /// The change feed is empty.
    Quiet,
    /// No peek was made: the library is not a SharePoint one that can be peeked at now.
    Skipped,
}

/// What a peek needs: whose Graph client asks, and where the library's feed stands.
struct Target {
    tenant: Uuid,
    link: String,
}

/// Whether and how a library can be peeked at.
enum Planned {
    Skip,
    Peek(Target),
}

/// Reads what a peek of `library` needs, or says why there is none: the library is not a
/// SharePoint one, is being synced or woken for a sync, is being disconnected, is away
/// (SharePoint unreachable, D147), or its feed has no resting place (a walk is under way, or
/// none has ended yet).
async fn plan(state: &AppState, library: NodeId) -> Planned {
    let sources = state.sources();
    if sources.is_running(library) || sources.is_stopping(library) {
        return Planned::Skip;
    }
    let db = state.db();
    let (graph, approved, away) = tokio::join!(
        db.graph_state(library),
        db.graph_libraries(),
        db.away(library)
    );
    let (Ok(Some(graph)), Ok(approved), Ok(None)) = (graph, approved, away) else {
        return Planned::Skip;
    };
    if graph.cursor.is_some() || graph.resyncing {
        return Planned::Skip;
    }
    let Some(link) = graph.delta_link else {
        return Planned::Skip;
    };
    let Some(approval) = approved.into_iter().find(|a| a.id == graph.approval) else {
        return Planned::Skip;
    };
    Planned::Peek(Target {
        tenant: approval.tenant,
        link,
    })
}

/// Asks the library's change feed whether anything is new, with the stored link; the link in
/// the answer is thrown away.
async fn look(state: &AppState, target: &Target) -> Result<Peeked, GraphError> {
    let graph = state.graphs().for_tenant(state, target.tenant).await?;
    let page = graph.peek_delta(&target.link).await?;
    if page.items.is_empty() && page.shared_changed.is_empty() && page.next_link.is_none() {
        Ok(Peeked::Quiet)
    } else {
        Ok(Peeked::Changed)
    }
}

/// One peek at the change feed of `library`: `Skipped` unless it is a SharePoint library that is
/// not away, not being synced, and has a delta link and no cursor; otherwise one change-feed
/// request with the stored link, `Changed` when the answer holds an item, a shared change or a
/// next link. It starts nothing and records nothing.
///
/// # Errors
/// As the request: `Throttled` when SharePoint asked for a wait (or one is already in force for
/// the tenant's client), and so on.
pub async fn peek(state: &AppState, library: NodeId) -> Result<Peeked, GraphError> {
    match plan(state, library).await {
        Planned::Skip => Ok(Peeked::Skipped),
        Planned::Peek(target) => look(state, &target).await,
    }
}

/// When each watched library and each tenant may next be peeked at.
struct Pacing {
    every: Duration,
    gap: Duration,
    /// When each library was last tried (a peek made or skipped); a time later than now holds a
    /// library back after a failure.
    tried: HashMap<NodeId, Instant>,
    /// Which tenant each library was last seen to belong to.
    tenants: HashMap<NodeId, Uuid>,
    /// Peeks in flight.
    flying: HashSet<NodeId>,
    /// Tenants with a peek in flight, or not to be peeked at before a time.
    held: HashMap<Uuid, Held>,
    /// When each library's peek time was last written to the database (or first noted).
    written: HashMap<NodeId, Instant>,
}

#[derive(Clone, Copy)]
struct Held {
    busy: bool,
    until: Instant,
}

impl Pacing {
    fn new(every: Duration, gap: Duration) -> Pacing {
        Pacing {
            every,
            gap,
            tried: HashMap::new(),
            tenants: HashMap::new(),
            flying: HashSet::new(),
            held: HashMap::new(),
            written: HashMap::new(),
        }
    }

    /// Forgets the libraries nobody watches any more: they start over when watched again.
    fn forget_unwatched(&mut self, watched: &[NodeId]) {
        let watched: HashSet<NodeId> = watched.iter().copied().collect();
        self.tried.retain(|library, _| watched.contains(library));
        self.tenants.retain(|library, _| watched.contains(library));
        self.written.retain(|library, _| watched.contains(library));
    }

    /// Whether `library` is to be looked at again: not in flight, and tried at least `every` ago
    /// (never tried: at once).
    fn library_due(&self, library: NodeId, now: Instant) -> bool {
        !self.flying.contains(&library)
            && self
                .tried
                .get(&library)
                .is_none_or(|at| now.saturating_duration_since(*at) >= self.every)
    }

    /// When `library` was last tried, `None` first, to take the library that waited longest.
    fn last_tried(&self, library: NodeId) -> Option<Instant> {
        self.tried.get(&library).copied()
    }

    /// Whether `tenant` may be peeked at: no peek of it in flight and its wait is over.
    fn tenant_ready(&self, tenant: Uuid, now: Instant) -> bool {
        self.held
            .get(&tenant)
            .is_none_or(|held| !held.busy && now >= held.until)
    }

    /// Whether `library`'s tenant is known to be held back (a library not seen yet is not).
    fn held_back(&self, library: NodeId, now: Instant) -> bool {
        self.tenants
            .get(&library)
            .is_some_and(|tenant| !self.tenant_ready(*tenant, now))
    }

    fn belongs_to(&mut self, library: NodeId, tenant: Uuid) {
        self.tenants.insert(library, tenant);
    }

    /// `library` could not be peeked at: it is looked at again after `every`.
    fn skipped(&mut self, library: NodeId, now: Instant) {
        self.tried.insert(library, now);
    }

    /// A peek of `library` of `tenant` begins.
    fn begin(&mut self, library: NodeId, tenant: Uuid, now: Instant) {
        self.tried.insert(library, now);
        self.flying.insert(library);
        self.held.insert(
            tenant,
            Held {
                busy: true,
                until: now,
            },
        );
    }

    /// The peek of `library` of `tenant` ended: the tenant is left alone for the gap, or for
    /// `pause` when SharePoint asked for a longer wait. A peek that failed holds the library back
    /// for ten intervals: the normal sync looks into it.
    fn end(
        &mut self,
        library: NodeId,
        tenant: Uuid,
        now: Instant,
        pause: Option<Duration>,
        failed: bool,
    ) {
        self.flying.remove(&library);
        let wait = pause.map_or(self.gap, |pause| pause.max(self.gap));
        self.held.insert(
            tenant,
            Held {
                busy: false,
                until: now + wait,
            },
        );
        if failed {
            self.tried.insert(library, now + self.every * 9);
        }
    }

    /// Whether the peek time of `library`, noted at `now`, is to be written to the database: not
    /// the first time (that is when it was last looked at in full), then once a minute.
    fn write_due(&mut self, library: NodeId, now: Instant) -> bool {
        match self.written.get(&library) {
            None => {
                self.written.insert(library, now);
                false
            }
            Some(at) if now.saturating_duration_since(*at) >= WRITE_EVERY => {
                self.written.insert(library, now);
                true
            }
            Some(_) => false,
        }
    }

    /// A peek task was lost: nothing is known to be in flight any more.
    fn recover(&mut self) {
        self.flying.clear();
        self.held.clear();
    }
}

/// How a peek in flight ended.
struct Flown {
    library: NodeId,
    tenant: Uuid,
    result: Result<Peeked, GraphError>,
}

/// Starts the peeks that are due: at most one for each tenant, the library that waited longest
/// first.
async fn start_due(state: &AppState, pacing: &mut Pacing, flying: &mut JoinSet<Flown>) {
    let watched = state.library_events().watched();
    pacing.forget_unwatched(&watched);
    let now = Instant::now();
    let mut due: Vec<NodeId> = watched
        .into_iter()
        .filter(|library| pacing.library_due(*library, now) && !pacing.held_back(*library, now))
        .collect();
    due.sort_by_key(|library| pacing.last_tried(*library));
    for library in due {
        let Planned::Peek(target) = plan(state, library).await else {
            pacing.skipped(library, Instant::now());
            continue;
        };
        let tenant = target.tenant;
        pacing.belongs_to(library, tenant);
        let now = Instant::now();
        if !pacing.tenant_ready(tenant, now) {
            continue;
        }
        pacing.begin(library, tenant, now);
        let state = state.clone();
        flying.spawn(async move {
            let result = look(&state, &target).await;
            Flown {
                library,
                tenant,
                result,
            }
        });
    }
}

/// Takes in how a peek ended: tells the hub, writes the time when it is due, wakes the library
/// when it changed, pauses the tenant when it was throttled.
async fn settle(state: &AppState, pacing: &mut Pacing, flown: Flown) {
    let Flown {
        library,
        tenant,
        result,
    } = flown;
    let now = Instant::now();
    match result {
        Ok(found) => {
            pacing.end(library, tenant, now, None, false);
            let at = OffsetDateTime::now_utc();
            state.library_events().note_peek(library, at);
            if pacing.write_due(library, now)
                && let Err(e) = state.db().note_source_peeked(library, at).await
            {
                eprintln!("sharecraft-server: cannot record a fast check: {e}");
            }
            if found == Peeked::Changed {
                state.sources().wake(library);
            }
        }
        Err(GraphError::Throttled { retry_after }) => {
            pacing.end(library, tenant, now, Some(retry_after), false);
        }
        // The delta link is no longer good (410): only a sync can start the library over, so
        // it is woken once (it is held back from peeks, as for any failure, until it has run).
        Err(GraphError::Resync) => {
            pacing.end(library, tenant, now, None, true);
            state.sources().wake(library);
        }
        // Whatever else went wrong, the normal sync meets it in its own time.
        Err(_) => pacing.end(library, tenant, now, None, true),
    }
}

/// The running fast-check task; dropping it stops it, and its peeks in flight.
pub struct FastChecks {
    task: JoinHandle<()>,
}

impl Drop for FastChecks {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the task that peeks at watched SharePoint libraries (D143 to D147).
#[must_use]
pub fn spawn_fast_checks(state: AppState) -> FastChecks {
    let config = state.config();
    let (every, gap) = (config.fast_check_every, config.fast_check_tenant_gap);
    // A sixth of an interval, so a check is late by a small part of it, and 250 ms at most.
    let tick = TICK.min(every / 6).max(Duration::from_millis(1));
    let task = tokio::spawn(async move {
        let mut pacing = Pacing::new(every, gap);
        let mut flying: JoinSet<Flown> = JoinSet::new();
        let mut ticker = tokio::time::interval(tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => start_due(&state, &mut pacing, &mut flying).await,
                Some(done) = flying.join_next(), if !flying.is_empty() => match done {
                    Ok(flown) => settle(&state, &mut pacing, flown).await,
                    Err(_) => pacing.recover(),
                },
            }
        }
    });
    FastChecks { task }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> NodeId {
        NodeId(Uuid::new_v4())
    }

    fn pacing() -> (Pacing, Instant) {
        (
            Pacing::new(Duration::from_secs(3), Duration::from_secs(1)),
            Instant::now(),
        )
    }

    #[test]
    fn a_library_is_due_at_once_then_every_interval() {
        let (mut pacing, t0) = pacing();
        let (library, tenant) = (id(), Uuid::new_v4());
        assert!(pacing.library_due(library, t0));
        pacing.begin(library, tenant, t0);
        assert!(
            !pacing.library_due(library, t0 + Duration::from_secs(10)),
            "in flight"
        );
        pacing.end(library, tenant, t0, None, false);
        assert!(!pacing.library_due(library, t0 + Duration::from_millis(2999)));
        assert!(pacing.library_due(library, t0 + Duration::from_secs(3)));
    }

    #[test]
    fn a_tenant_is_peeked_one_at_a_time_a_gap_apart() {
        let (mut pacing, t0) = pacing();
        let tenant = Uuid::new_v4();
        let (a, b) = (id(), id());
        pacing.begin(a, tenant, t0);
        assert!(
            !pacing.tenant_ready(tenant, t0 + Duration::from_secs(5)),
            "busy"
        );
        let done = t0 + Duration::from_millis(80);
        pacing.end(a, tenant, done, None, false);
        assert!(!pacing.tenant_ready(tenant, done + Duration::from_millis(999)));
        assert!(pacing.tenant_ready(tenant, done + Duration::from_secs(1)));
        pacing.begin(b, tenant, done + Duration::from_secs(1));
        assert!(!pacing.tenant_ready(tenant, done + Duration::from_secs(1)));
    }

    #[test]
    fn a_throttled_tenant_waits_and_others_carry_on() {
        let (mut pacing, t0) = pacing();
        let (slow, quick) = (Uuid::new_v4(), Uuid::new_v4());
        let (a, b) = (id(), id());
        pacing.begin(a, slow, t0);
        pacing.end(a, slow, t0, Some(Duration::from_secs(30)), false);
        pacing.belongs_to(a, slow);
        pacing.belongs_to(b, quick);
        let later = t0 + Duration::from_secs(29);
        assert!(!pacing.tenant_ready(slow, later));
        assert!(pacing.held_back(a, later));
        assert!(
            pacing.tenant_ready(quick, later),
            "another tenant is not held"
        );
        assert!(!pacing.held_back(b, later));
        assert!(pacing.tenant_ready(slow, t0 + Duration::from_secs(30)));
        // A wait shorter than the gap does not shorten it.
        pacing.begin(a, slow, t0 + Duration::from_secs(30));
        let end = t0 + Duration::from_secs(31);
        pacing.end(a, slow, end, Some(Duration::from_millis(10)), false);
        assert!(!pacing.tenant_ready(slow, end + Duration::from_millis(500)));
    }

    #[test]
    fn a_failed_peek_holds_its_library_back() {
        let (mut pacing, t0) = pacing();
        let (library, tenant) = (id(), Uuid::new_v4());
        pacing.begin(library, tenant, t0);
        pacing.end(library, tenant, t0, None, true);
        assert!(!pacing.library_due(library, t0 + Duration::from_secs(29)));
        assert!(pacing.library_due(library, t0 + Duration::from_secs(30)));
    }

    #[test]
    fn the_peek_time_reaches_the_database_once_a_minute() {
        let (mut pacing, t0) = pacing();
        let library = id();
        assert!(
            !pacing.write_due(library, t0),
            "the first peek writes nothing"
        );
        assert!(!pacing.write_due(library, t0 + Duration::from_secs(59)));
        assert!(pacing.write_due(library, t0 + Duration::from_secs(60)));
        assert!(!pacing.write_due(library, t0 + Duration::from_secs(61)));
        assert!(!pacing.write_due(library, t0 + Duration::from_secs(119)));
        assert!(pacing.write_due(library, t0 + Duration::from_secs(120)));
    }

    #[test]
    fn an_unwatched_library_starts_over() {
        let (mut pacing, t0) = pacing();
        let (library, other) = (id(), id());
        pacing.skipped(library, t0);
        pacing.skipped(other, t0);
        assert!(!pacing.write_due(library, t0));
        pacing.forget_unwatched(&[other]);
        assert!(
            pacing.library_due(library, t0),
            "tried again at once when watched again"
        );
        assert!(!pacing.library_due(other, t0));
        assert!(
            !pacing.write_due(library, t0 + Duration::from_secs(61)),
            "first again"
        );
    }

    #[test]
    fn the_library_that_waited_longest_goes_first() {
        let (mut pacing, t0) = pacing();
        let (old, new, never) = (id(), id(), id());
        pacing.skipped(old, t0);
        pacing.skipped(new, t0 + Duration::from_secs(1));
        let mut order = vec![new, never, old];
        order.sort_by_key(|library| pacing.last_tried(*library));
        assert_eq!(order, vec![never, old, new]);
    }
}
