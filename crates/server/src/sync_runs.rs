//! Sync runs (D261, design 5.5): DriveCraft tags every write of one sync run with `X-Sync-Run:
//! <uuid>` and ends the run with `POST /api/sync/v1/runs/{id}/end`. The GitHub queue holds a run's
//! writes back until the run ends, or until two minutes have passed since its last write (and at
//! most thirty minutes from its first), and then commits them together, so a run of many files
//! is one commit and not one per file.
//!
//! The run id comes from the client and is not trusted: a run is the pair of the person and the
//! id, so another person's writes under the same id are a run of their own, and their ending it
//! never ends someone else's. A queued write belongs to a run only if the request that queued it
//! carried the run's id: the places that queue a change call [`tag_entry`], which notes the run of
//! the request being served (or forgets an older note when there is none), so a browser edit, or
//! a write of another PC, made while a run is open is never held for it. Runs and notes are kept
//! in memory: after a restart, writes made before it go by the queue's usual window.
//!
//! Every call is constant time: each run keeps the keys it has noted, and the registry is swept
//! (finished runs forgotten with their notes) at most once a minute, never per call.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use collab_core::ids::{NodeId, UserId};
use records::QueueEntry;
use time::OffsetDateTime;
use uuid::Uuid;

/// How long a run's writes wait after its last write when it is never ended.
const QUIET: time::Duration = time::Duration::minutes(2);

/// The longest a run holds its writes, from its first write, however often it writes.
const MOST_HELD: time::Duration = time::Duration::minutes(30);

/// How far a clock may differ between a write's record and the run's own times.
const SLACK: time::Duration = time::Duration::seconds(5);

/// How long a finished run is remembered, for naming the commit of its writes.
const KEEP: time::Duration = time::Duration::DAY;

/// The most runs one person has at once; the oldest are forgotten past it.
const MOST_PER_PERSON: usize = 64;

/// How often the registry is swept of runs gone past [`KEEP`].
const SWEEP_EVERY: time::Duration = time::Duration::minutes(1);

/// A noted item: (library, node).
type Key = (Uuid, Uuid);

/// One run of one person.
struct Run {
    /// The PC the run's writes come from.
    device: String,
    /// When its first write began.
    started: OffsetDateTime,
    /// When its latest write began or ended.
    last_write: OffsetDateTime,
    /// When the run was ended, if it was.
    ended: Option<OffsetDateTime>,
    /// The items noted for it.
    keys: HashSet<Key>,
}

impl Run {
    /// Whether the run still holds its writes back at `now`.
    fn open(&self, now: OffsetDateTime) -> bool {
        self.ended.is_none() && now < self.last_write + QUIET && now < self.started + MOST_HELD
    }

    /// Whether a write recorded at `made_at` can be one of the run's.
    fn covers(&self, made_at: OffsetDateTime) -> bool {
        made_at >= self.started - SLACK && made_at <= self.last_write + SLACK
    }
}

/// The runs and the notes of which run each item's latest change belongs to.
#[derive(Default)]
struct Registry {
    /// Runs by person, then run id.
    runs: HashMap<Uuid, HashMap<Uuid, Run>>,
    /// The run of each item's latest change: (person, run id).
    notes: HashMap<Key, (Uuid, Uuid)>,
    /// When the registry was last swept.
    swept: Option<OffsetDateTime>,
}

impl Registry {
    /// Notes that a write of `tag`'s run is going on at `now`.
    fn touch(&mut self, tag: &RunTag, now: OffsetDateTime) {
        self.sweep_if_due(now);
        let mine = self.runs.entry(tag.user.0).or_default();
        let run = mine.entry(tag.id).or_insert_with(|| Run {
            device: tag.device.clone(),
            started: now,
            last_write: now,
            ended: None,
            keys: HashSet::new(),
        });
        run.last_write = now;
        // One person's runs are bounded, whatever ids they send.
        if mine.len() > MOST_PER_PERSON
            && let Some(oldest) = mine
                .iter()
                .filter(|(id, _)| **id != tag.id)
                .min_by_key(|(_, run)| run.last_write)
                .map(|(id, _)| *id)
            && let Some(gone) = mine.remove(&oldest)
        {
            for key in gone.keys {
                self.notes.remove(&key);
            }
        }
    }

    /// Forgets the runs gone past [`KEEP`] and their notes, if a minute has passed since the last
    /// sweep.
    fn sweep_if_due(&mut self, now: OffsetDateTime) {
        if self.swept.is_some_and(|at| now - at < SWEEP_EVERY) {
            return;
        }
        self.swept = Some(now);
        let notes = &mut self.notes;
        self.runs.retain(|_, mine| {
            mine.retain(|_, run| {
                let keep = now - run.last_write < KEEP;
                if !keep {
                    for key in &run.keys {
                        notes.remove(key);
                    }
                }
                keep
            });
            !mine.is_empty()
        });
    }

    /// A change to the item `key` is queued by a request of `current`'s run, if it has one:
    /// the item belongs to that run from now; otherwise to none.
    fn note(&mut self, key: Key, current: Option<(Uuid, Uuid)>) {
        if let Some((user, id)) = self.notes.remove(&key)
            && let Some(run) = self.runs.get_mut(&user).and_then(|mine| mine.get_mut(&id))
        {
            run.keys.remove(&key);
        }
        if let Some((user, id)) = current
            && let Some(run) = self.runs.get_mut(&user).and_then(|mine| mine.get_mut(&id))
        {
            run.keys.insert(key);
            self.notes.insert(key, (user, id));
        }
    }

    fn end(&mut self, user: Uuid, id: Uuid, now: OffsetDateTime) {
        if let Some(run) = self.runs.get_mut(&user).and_then(|mine| mine.get_mut(&id))
            && run.ended.is_none()
        {
            run.ended = Some(now);
        }
    }

    /// The run `entry` belongs to, as (person, run id) with a look at the run: noted by the
    /// request that queued it, by the same person, within the run's span. Never for a write with
    /// no note.
    fn run_of<T>(&self, entry: &QueueEntry, look: impl FnOnce(&Run) -> T) -> Option<T> {
        let (user, id) = *self.notes.get(&(entry.library.0, entry.node.0))?;
        if user != entry.by.0 {
            return None;
        }
        let run = self.runs.get(&user)?.get(&id)?;
        run.covers(entry.made_at).then(|| look(run))
    }

    fn holds(&self, entry: &QueueEntry, now: OffsetDateTime) -> bool {
        self.run_of(entry, |run| run.open(now)).unwrap_or(false)
    }

    fn finished(&self, entry: &QueueEntry) -> bool {
        self.run_of(entry, |run| run.ended.is_some())
            .unwrap_or(false)
    }

    fn id_of(&self, entry: &QueueEntry) -> Option<Uuid> {
        let (user, id) = *self.notes.get(&(entry.library.0, entry.node.0))?;
        (user == entry.by.0 && self.runs.get(&user)?.contains_key(&id)).then_some(id)
    }

    fn device_of(&self, entries: &[&QueueEntry]) -> Option<String> {
        let mut device: Option<String> = None;
        for entry in entries {
            let found = self.run_of(entry, |run| run.device.clone())?;
            match &device {
                Some(seen) if *seen != found => return None,
                _ => device = Some(found),
            }
        }
        device
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The run a request belongs to: the person's, the PC's name and the run's id.
#[derive(Clone)]
pub(crate) struct RunTag {
    pub(crate) user: UserId,
    pub(crate) device: String,
    pub(crate) id: Uuid,
}

tokio::task_local! {
    /// The run of the request being served, while a write of the sync interface runs.
    static CURRENT: RunTag;
}

/// Notes that a write of `tag`'s run is going on now.
pub(crate) fn touch(tag: &RunTag) {
    registry().touch(tag, OffsetDateTime::now_utc());
}

/// Runs `work` as a request of `tag`'s run, if there is one: what it queues is noted for the run
/// (see [`tag_entry`]).
pub(crate) async fn with_run<F: std::future::Future>(tag: Option<RunTag>, work: F) -> F::Output {
    match tag {
        Some(tag) => CURRENT.scope(tag, work).await,
        None => work.await,
    }
}

/// The run of the request being served, if it has one.
pub(crate) fn current() -> Option<RunTag> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Runs `work` as a write of `tag`'s run, if there is one: the run counts it as begun now and as
/// done when it finishes, however it ends, so the writes it makes are all within the run.
pub(crate) async fn around<F: std::future::Future>(tag: Option<RunTag>, work: F) -> F::Output {
    let Some(run) = tag.clone() else {
        return work.await;
    };
    touch(&run);
    let out = with_run(tag, work).await;
    touch(&run);
    out
}

/// A change to `node` of `library` is being queued: it belongs to the run of the request being
/// served, if there is one; otherwise the item is no run's (an older note is forgotten).
pub(crate) fn tag_entry(library: NodeId, node: NodeId) {
    let current = current().map(|tag| (tag.user.0, tag.id));
    registry().note((library.0, node.0), current);
}

/// Ends the run `id` of `user`, if they have one; nothing happens for any other.
pub(crate) fn end(user: UserId, id: Uuid) {
    registry().end(user.0, id, OffsetDateTime::now_utc());
}

/// Whether `entry` waits for its run at `now`: it belongs to a run that is open.
pub(crate) fn holds(entry: &QueueEntry, now: OffsetDateTime) -> bool {
    registry().holds(entry, now)
}

/// Whether `entry` belongs to a run that was ended: it goes at the next turn, without the quiet
/// time.
pub(crate) fn finished(entry: &QueueEntry) -> bool {
    registry().finished(entry)
}

/// The run `entry` belongs to, if any: what the commits of one person are cut by.
pub(crate) fn id_of(entry: &QueueEntry) -> Option<Uuid> {
    registry().id_of(entry)
}

/// The PC every one of `entries` was written by, if each belongs to a run and they are runs of
/// one PC: the commit of them is the run's.
pub(crate) fn device_of(entries: &[&QueueEntry]) -> Option<String> {
    registry().device_of(entries)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use records::{EntryState, OpKind, Queued};

    use super::*;

    fn tag(user: u128, id: u128) -> RunTag {
        RunTag {
            user: UserId(Uuid::from_u128(user)),
            device: "PC".to_owned(),
            id: Uuid::from_u128(id),
        }
    }

    fn entry(by: UserId, library: u128, node: u128, made_at: OffsetDateTime) -> QueueEntry {
        QueueEntry {
            seq: 1,
            library: NodeId(Uuid::from_u128(library)),
            node: NodeId(Uuid::from_u128(node)),
            by,
            made_at,
            what: Queued::Op {
                kind: OpKind::Delete,
                name: None,
                parent: None,
                old_name: None,
                old_parent: None,
                base_tag: None,
                state: EntryState::Ready,
                error: None,
                attempts: 0,
                next_try_at: None,
            },
        }
    }

    fn key(library: u128, node: u128) -> Key {
        (Uuid::from_u128(library), Uuid::from_u128(node))
    }

    /// Notes a change of the node as `tag`'s request would.
    fn queued(reg: &mut Registry, tag: &RunTag, library: u128, node: u128) {
        reg.note(key(library, node), Some((tag.user.0, tag.id)));
    }

    #[test]
    fn a_run_holds_until_it_ends_or_goes_quiet() {
        let mut reg = Registry::default();
        let a = tag(101, 1);
        let now = OffsetDateTime::now_utc();
        reg.touch(&a, now);
        queued(&mut reg, &a, 1, 11);
        let e = entry(a.user, 1, 11, now);
        assert!(reg.holds(&e, now));
        assert!(reg.holds(&e, now + time::Duration::seconds(119)));
        assert!(!reg.holds(&e, now + time::Duration::seconds(121)));
        reg.end(a.user.0, a.id, now);
        assert!(!reg.holds(&e, now));
        assert!(reg.finished(&e));
        assert_eq!(reg.device_of(&[&e]).as_deref(), Some("PC"));
    }

    #[test]
    fn run_held_at_most_thirty_minutes() {
        let mut reg = Registry::default();
        let a = tag(104, 4);
        let start = OffsetDateTime::now_utc();
        // A write every 119 s for 40 minutes: each keeps the quiet time from ending.
        for n in 0..=20 {
            reg.touch(&a, start + time::Duration::seconds(119 * n));
        }
        queued(&mut reg, &a, 4, 44);
        let e = entry(a.user, 4, 44, start + time::Duration::seconds(119 * 20));
        assert!(reg.holds(&e, start + time::Duration::minutes(29)));
        assert!(!reg.holds(&e, start + time::Duration::minutes(31)));
    }

    #[test]
    fn another_person_cannot_end_a_run() {
        let mut reg = Registry::default();
        let a = tag(102, 2);
        let now = OffsetDateTime::now_utc();
        reg.touch(&a, now);
        queued(&mut reg, &a, 2, 22);
        let e = entry(a.user, 2, 22, now);
        reg.end(Uuid::from_u128(103), a.id, now);
        assert!(reg.holds(&e, now));
        assert!(!reg.finished(&e));
        // A write of another person to the same node is not the run's.
        assert!(!reg.holds(&entry(UserId(Uuid::from_u128(103)), 2, 22, now), now));
    }

    #[test]
    fn a_change_with_no_run_forgets_the_note() {
        let mut reg = Registry::default();
        let a = tag(105, 5);
        let now = OffsetDateTime::now_utc();
        reg.touch(&a, now);
        queued(&mut reg, &a, 5, 55);
        reg.note(key(5, 55), None);
        assert!(!reg.holds(&entry(a.user, 5, 55, now), now));
        assert!(reg.runs[&a.user.0][&a.id].keys.is_empty());
    }

    #[test]
    fn a_hundred_thousand_touches_and_notes_stay_fast_and_expired_notes_are_dropped() {
        let mut reg = Registry::default();
        let a = tag(106, 6);
        let start = OffsetDateTime::now_utc();
        let began = std::time::Instant::now();
        for n in 0..100_000_u128 {
            reg.touch(&a, start);
            queued(&mut reg, &a, 6, n);
        }
        assert!(
            began.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(reg.notes.len(), 100_000);
        // Long after: the next touch (of another run) sweeps the finished one and its notes.
        reg.touch(&tag(107, 7), start + KEEP + time::Duration::minutes(2));
        assert!(reg.notes.is_empty(), "{} notes left", reg.notes.len());
        assert!(!reg.runs.contains_key(&a.user.0));
    }
}
