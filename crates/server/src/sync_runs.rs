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

use std::collections::HashMap;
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

/// The runs by (person, run id).
static RUNS: LazyLock<Mutex<HashMap<(Uuid, Uuid), Run>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The run of each queued item's latest change, by (library, node): (person, run id). Taken after
/// [`RUNS`] when both are.
static TAGS: LazyLock<Mutex<HashMap<(Uuid, Uuid), (Uuid, Uuid)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn runs() -> MutexGuard<'static, HashMap<(Uuid, Uuid), Run>> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn tags() -> MutexGuard<'static, HashMap<(Uuid, Uuid), (Uuid, Uuid)>> {
    TAGS.lock().unwrap_or_else(PoisonError::into_inner)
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
    touch_at(tag, OffsetDateTime::now_utc());
}

fn touch_at(tag: &RunTag, now: OffsetDateTime) {
    let mut all = runs();
    all.retain(|_, run| now - run.last_write < KEEP);
    tags().retain(|_, (user, run)| all.contains_key(&(*user, *run)));
    let run = all.entry((tag.user.0, tag.id)).or_insert_with(|| Run {
        device: tag.device.clone(),
        started: now,
        last_write: now,
        ended: None,
    });
    run.last_write = now;
    // One person's runs are bounded, whatever ids they send.
    let mine: Vec<(Uuid, OffsetDateTime)> = all
        .iter()
        .filter(|((user, _), _)| *user == tag.user.0)
        .map(|((_, id), run)| (*id, run.last_write))
        .collect();
    if mine.len() > MOST_PER_PERSON
        && let Some((oldest, _)) = mine.into_iter().min_by_key(|(_, at)| *at)
    {
        all.remove(&(tag.user.0, oldest));
    }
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
    let key = (library.0, node.0);
    match current() {
        Some(tag) => {
            tags().insert(key, (tag.user.0, tag.id));
        }
        None => {
            tags().remove(&key);
        }
    }
}

/// Ends the run `id` of `user`, if they have one; nothing happens for any other.
pub(crate) fn end(user: UserId, id: Uuid) {
    if let Some(run) = runs().get_mut(&(user.0, id))
        && run.ended.is_none()
    {
        run.ended = Some(OffsetDateTime::now_utc());
    }
}

/// The run `entry` belongs to, as (person, run id) and a look at the run: noted by the request
/// that queued it, by the same person, within the run's span. Never for a write with no note.
fn run_of<T>(
    runs: &HashMap<(Uuid, Uuid), Run>,
    entry: &QueueEntry,
    look: impl FnOnce(&Run) -> T,
) -> Option<T> {
    let (user, id) = *tags().get(&(entry.library.0, entry.node.0))?;
    if user != entry.by.0 {
        return None;
    }
    let run = runs.get(&(user, id))?;
    run.covers(entry.made_at).then(|| look(run))
}

/// Whether `entry` waits for its run at `now`: it belongs to a run that is open.
pub(crate) fn holds(entry: &QueueEntry, now: OffsetDateTime) -> bool {
    run_of(&runs(), entry, |run| run.open(now)).unwrap_or(false)
}

/// Whether `entry` belongs to a run that was ended: it goes at the next turn, without the quiet
/// time.
pub(crate) fn finished(entry: &QueueEntry) -> bool {
    run_of(&runs(), entry, |run| run.ended.is_some()).unwrap_or(false)
}

/// The run `entry` belongs to, if any: what the commits of one person are cut by.
pub(crate) fn id_of(entry: &QueueEntry) -> Option<Uuid> {
    let (user, id) = *tags().get(&(entry.library.0, entry.node.0))?;
    (user == entry.by.0 && runs().contains_key(&(user, id))).then_some(id)
}

/// The PC every one of `entries` was written by, if each belongs to a run and they are runs of
/// one PC: the commit of them is the run's.
pub(crate) fn device_of(entries: &[&QueueEntry]) -> Option<String> {
    let all = runs();
    let mut device: Option<String> = None;
    for entry in entries {
        let found = run_of(&all, entry, |run| run.device.clone())?;
        match &device {
            Some(seen) if *seen != found => return None,
            _ => device = Some(found),
        }
    }
    device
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

    /// Notes a change of the node as `tag`'s request would.
    async fn queued(tag: &RunTag, library: u128, node: u128) {
        with_run(Some(tag.clone()), async {
            tag_entry(
                NodeId(Uuid::from_u128(library)),
                NodeId(Uuid::from_u128(node)),
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_run_holds_until_it_ends_or_goes_quiet() {
        let a = tag(101, 1);
        touch(&a);
        queued(&a, 1, 11).await;
        let now = OffsetDateTime::now_utc();
        let e = entry(a.user, 1, 11, now);
        assert!(holds(&e, now));
        assert!(holds(&e, now + time::Duration::seconds(119)));
        assert!(!holds(&e, now + time::Duration::seconds(121)));
        end(a.user, a.id);
        assert!(!holds(&e, now));
        assert!(finished(&e));
        assert_eq!(device_of(&[&e]).as_deref(), Some("PC"));
    }

    #[tokio::test]
    async fn run_held_at_most_thirty_minutes() {
        let a = tag(104, 4);
        let start = OffsetDateTime::now_utc();
        // A write every 119 s for 40 minutes: each keeps the quiet time from ending.
        for n in 0..=20 {
            touch_at(&a, start + time::Duration::seconds(119 * n));
        }
        queued(&a, 4, 44).await;
        let e = entry(a.user, 4, 44, start + time::Duration::seconds(119 * 20));
        let last = start + time::Duration::seconds(119 * 20);
        assert!(holds(&e, start + time::Duration::minutes(29)));
        assert!(!holds(&e, start + time::Duration::minutes(31)));
        assert!(last > start + time::Duration::minutes(31), "still writing");
    }

    #[tokio::test]
    async fn another_person_cannot_end_a_run() {
        let a = tag(102, 2);
        touch(&a);
        queued(&a, 2, 22).await;
        let now = OffsetDateTime::now_utc();
        let e = entry(a.user, 2, 22, now);
        end(UserId(Uuid::from_u128(103)), a.id);
        assert!(holds(&e, now));
        assert!(!finished(&e));
        // A write of another person to the same node is not the run's.
        assert!(!holds(
            &entry(UserId(Uuid::from_u128(103)), 2, 22, now),
            now
        ));
    }

    #[tokio::test]
    async fn a_change_with_no_run_forgets_the_note() {
        let a = tag(105, 5);
        touch(&a);
        queued(&a, 5, 55).await;
        tag_entry(NodeId(Uuid::from_u128(5)), NodeId(Uuid::from_u128(55)));
        let now = OffsetDateTime::now_utc();
        assert!(!holds(&entry(a.user, 5, 55, now), now));
    }
}
