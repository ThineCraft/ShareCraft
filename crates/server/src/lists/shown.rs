//! Lookup shown text kept up to date (D220).
//!
//! A lookup value stores the id of the item it looks up and the text shown for it when the value
//! was saved. When the looked-up list's shown column changes for an item (a save, a delete or a
//! restore) or for the whole list (a migration switched the column), a job is queued in
//! `shown_text_jobs`, and the worker rewrites `c_<k>_shown` in every list whose lookup column
//! points at that list, `COPY_BATCH` rows at a time with `COPY_PAUSE` between batches. A job that
//! cannot finish within one tick stays queued and goes on at the next; rows already rewritten no
//! longer differ, so no work is repeated. Items in Git keep the text they were saved with.
//!
//! Events carry nothing of this: no value or name leaves the tables.

use std::time::{Duration, Instant};

use revisions::ItemRecord;
use uuid::Uuid;

use super::migrate::COPY_PAUSE;
use super::{ListError, ResolvedType};
use crate::AppState;

/// The most work one worker tick does before leaving the rest to the next tick.
const WORK_PER_TICK: Duration = Duration::from_secs(20);
/// How far a shown column is followed through its replacements.
const REPLACEMENT_HOPS: usize = 16;

/// The column that now stands for `column` in the type: the end of its chain of replacements.
fn current_column(resolved: &ResolvedType, column: Uuid) -> Uuid {
    let mut current = column;
    for _ in 0..REPLACEMENT_HOPS {
        match resolved
            .replaced
            .iter()
            .find(|replacement| replacement.old == current)
        {
            Some(replacement) => current = replacement.new,
            None => break,
        }
    }
    current
}

/// Queues a refresh after an item of `list` was saved over `before`, when some lookup shows a
/// column whose value in the item changed. A failure to queue is logged, not the save's.
pub async fn after_save(
    state: &AppState,
    list: Uuid,
    item: Uuid,
    resolved: &ResolvedType,
    before: Option<&ItemRecord>,
    after: &ItemRecord,
) {
    // A new item has no lookups pointing at it yet.
    let Some(before) = before else {
        return;
    };
    let shown = match state.db().lookup_shown_ids(list).await {
        Ok(shown) => shown,
        Err(error) => {
            eprintln!("sharecraft-server: shown text of list {list} not checked: {error}");
            return;
        }
    };
    let changed = shown.into_iter().any(|column| {
        let key = current_column(resolved, column).to_string();
        before.values.get(&key) != after.values.get(&key)
    });
    if changed {
        queue(state, list, Some(item)).await;
    }
}

/// Queues a refresh of one item's shown text (a delete or a restore), when any lookup points at
/// its list. A failure to queue is logged.
pub async fn queue(state: &AppState, list: Uuid, item: Option<Uuid>) {
    if let Err(error) = state.db().queue_shown_job(list, item).await {
        eprintln!("sharecraft-server: shown text of list {list} not queued: {error}");
    }
}

/// The worker's tick: runs queued jobs, oldest first, for at most [`WORK_PER_TICK`].
pub async fn run_cycle(state: &AppState) {
    let deadline = Instant::now() + WORK_PER_TICK;
    loop {
        match advance(state, deadline).await {
            Ok(true) if Instant::now() < deadline => {}
            Ok(_) => break,
            Err(error) => {
                eprintln!("sharecraft-server: shown text refresh failed: {error}");
                break;
            }
        }
    }
}

/// Runs the oldest job as far as the deadline allows. Returns whether a job was finished (so
/// another may follow).
///
/// # Errors
/// Returns the database error that stopped the pass.
pub async fn advance(state: &AppState, deadline: Instant) -> Result<bool, ListError> {
    let db = state.db();
    let Some(job) = db.next_shown_job().await? else {
        return Ok(false);
    };
    let limit = i64::try_from(state.config().list_migration.copy_batch.max(1)).unwrap_or(i64::MAX);
    for using in db.lookup_uses(job.target_list).await? {
        let Some(source) = db.shown_source(job.target_list, using.shown).await? else {
            eprintln!(
                "sharecraft-server: warning: the shown column of a lookup in list {} is not in \
                 list {}; its shown text is left as it is",
                using.list, job.target_list
            );
            continue;
        };
        loop {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            match db
                .refresh_shown_batch(&using, &source, job.target_item, limit)
                .await
            {
                Ok(rewritten) => {
                    // A batch that rewrote less than the limit is not the last: a row a save
                    // changed meanwhile is skipped by the guard, and the rows past the batch
                    // still differ. Only a batch that rewrote nothing ends the lookup.
                    if rewritten == 0 {
                        break;
                    }
                    tokio::time::sleep(COPY_PAUSE).await;
                }
                // A lock was not to be had in time: the job stays and runs again at the next tick.
                Err(error) if error.is_transient() => return Ok(false),
                // This lookup cannot be refreshed (its table is gone, say); the others still are.
                Err(error) => {
                    eprintln!(
                        "sharecraft-server: shown text of a lookup in list {} not refreshed: \
                         {error}",
                        using.list
                    );
                    break;
                }
            }
        }
    }
    db.finish_shown_job(job.id).await?;
    Ok(true)
}
