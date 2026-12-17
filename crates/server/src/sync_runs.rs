//! Sync runs (D261, design 5.5): DriveCraft tags every write of one sync run with `X-Sync-Run:
//! <uuid>` and ends the run with `POST /api/sync/v1/runs/{id}/end`. The GitHub queue holds a run's
//! writes back until the run ends, or until two minutes have passed since its last write, and
//! then commits them together, so a run of many files is one commit and not one per file.
//!
//! The run id comes from the client and is not trusted: a run is the pair of the person and the
//! id, so another person's writes under the same id are a run of their own, and their ending it
//! never ends someone else's. Runs are kept in memory: after a restart, writes made before it go
//! by the queue's usual window.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use collab_core::ids::UserId;
use time::OffsetDateTime;
use uuid::Uuid;

/// How long a run's writes wait after its last write when it is never ended.
const QUIET: time::Duration = time::Duration::minutes(2);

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
        self.ended.is_none() && now < self.last_write + QUIET
    }

    /// Whether a write recorded at `made_at` is one of the run's.
    fn covers(&self, made_at: OffsetDateTime) -> bool {
        made_at >= self.started - SLACK && made_at <= self.last_write + SLACK
    }
}

static RUNS: LazyLock<Mutex<HashMap<(Uuid, Uuid), Run>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn runs() -> std::sync::MutexGuard<'static, HashMap<(Uuid, Uuid), Run>> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The run a request belongs to: the person's, the PC's name and the run's id.
#[derive(Clone)]
pub(crate) struct RunTag {
    pub(crate) user: UserId,
    pub(crate) device: String,
    pub(crate) id: Uuid,
}

/// Notes that a write of `tag`'s run is going on now.
pub(crate) fn touch(tag: &RunTag) {
    let now = OffsetDateTime::now_utc();
    let mut all = runs();
    all.retain(|_, run| now - run.last_write < KEEP);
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

/// Runs `work` as a write of `tag`'s run, if there is one: the run counts it as begun now and as
/// done when it finishes, however it ends, so the writes it makes are all within the run.
pub(crate) async fn around<F: std::future::Future>(tag: Option<RunTag>, work: F) -> F::Output {
    let Some(tag) = tag else {
        return work.await;
    };
    touch(&tag);
    let out = work.await;
    touch(&tag);
    out
}

/// Ends the run `id` of `user`, if they have one; nothing happens for any other.
pub(crate) fn end(user: UserId, id: Uuid) {
    if let Some(run) = runs().get_mut(&(user.0, id))
        && run.ended.is_none()
    {
        run.ended = Some(OffsetDateTime::now_utc());
    }
}

/// Whether the write of `by` recorded at `made_at` waits for a run at `now`: it is one of an open
/// run of theirs.
pub(crate) fn holds(by: UserId, made_at: OffsetDateTime, now: OffsetDateTime) -> bool {
    runs()
        .iter()
        .any(|((user, _), run)| *user == by.0 && run.open(now) && run.covers(made_at))
}

/// Whether the write of `by` recorded at `made_at` is one of a run that was ended: it goes at the
/// next turn, without the quiet time.
pub(crate) fn finished(by: UserId, made_at: OffsetDateTime) -> bool {
    runs()
        .iter()
        .any(|((user, _), run)| *user == by.0 && run.ended.is_some() && run.covers(made_at))
}

/// The PC whose run the writes of `by` recorded at `times` all belong to, if they all belong to
/// runs of one PC: the commit of them is the run's.
pub(crate) fn device_of(by: UserId, times: &[OffsetDateTime]) -> Option<String> {
    let all = runs();
    let mut device: Option<&str> = None;
    for made_at in times {
        let found = all
            .iter()
            .filter(|((user, _), run)| *user == by.0 && run.covers(*made_at))
            .map(|(_, run)| run.device.as_str())
            .next()?;
        match device {
            Some(seen) if seen != found => return None,
            _ => device = Some(found),
        }
    }
    device.map(str::to_owned)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn tag(user: u128, id: u128) -> RunTag {
        RunTag {
            user: UserId(Uuid::from_u128(user)),
            device: "PC".to_owned(),
            id: Uuid::from_u128(id),
        }
    }

    #[test]
    fn a_run_holds_until_it_ends_or_goes_quiet() {
        let a = tag(101, 1);
        touch(&a);
        let now = OffsetDateTime::now_utc();
        assert!(holds(a.user, now, now));
        assert!(holds(a.user, now, now + time::Duration::seconds(119)));
        assert!(!holds(a.user, now, now + time::Duration::seconds(121)));
        end(a.user, a.id);
        assert!(!holds(a.user, now, now));
        assert!(finished(a.user, now));
        assert_eq!(device_of(a.user, &[now]).as_deref(), Some("PC"));
    }

    #[test]
    fn another_person_cannot_end_a_run() {
        let a = tag(102, 2);
        touch(&a);
        let now = OffsetDateTime::now_utc();
        end(UserId(Uuid::from_u128(103)), a.id);
        assert!(holds(a.user, now, now));
        assert!(!finished(a.user, now));
        assert!(!holds(UserId(Uuid::from_u128(103)), now, now));
    }
}
